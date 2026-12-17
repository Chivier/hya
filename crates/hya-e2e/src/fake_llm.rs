//! Scripted OpenAI-compatible SSE model server for process E2E tests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, http::StatusCode, response::*, routing::post};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::error::E2eError;

const TITLE_MARKER: &str = "You are a title generator.";

/// One model turn produced by [`FakeLlm`].
#[derive(Clone, Debug)]
pub enum ScriptStep {
    /// Stream assistant text then finish `stop`.
    Text(String),
    /// Stream refusal text fragments then finish `content_filter`.
    Refusal(Vec<String>),
    /// Stream `(name, arguments)` tool calls then finish `tool_calls`.
    ToolCalls(Vec<(String, Value)>),
    /// Return a non-success HTTP status before opening a stream.
    HttpError(u16),
}

/// Per-agent or per-session route: `(marker, match_opening_user_prompt, steps, requests)`.
pub type Route = (String, bool, VecDeque<ScriptStep>, Vec<Value>);

/// Mutable state shared with the [`FakeLlm`] HTTP handler.
#[derive(Clone, Debug, Default)]
pub struct FakeState {
    /// Default unrouted script queue.
    pub scripts: VecDeque<ScriptStep>,
    /// Recorded non-title requests in arrival order.
    pub requests: Vec<Value>,
    /// Registered routes.
    pub routes: Vec<Route>,
    /// Background `hya-title` requests.
    pub title_requests: Vec<Value>,
    /// Optional reply for `hya-title` requests.
    pub title_reply: Option<String>,
    /// Optional OpenAI `usage` object attached to every finish chunk.
    pub usage: Option<Value>,
}

/// Running scripted OpenAI-compatible SSE server.
pub struct FakeLlm {
    /// OpenAI-compatible base URL including `/v1`.
    pub base_url: String,
    /// Shared script queue, routes, and recorded requests.
    pub state: Arc<Mutex<FakeState>>,
    join: tokio::task::JoinHandle<()>,
}

impl FakeLlm {
    /// Bind `127.0.0.1:0` and serve `/v1/chat/completions`.
    pub async fn start(scripts: Vec<ScriptStep>) -> Result<Self, E2eError> {
        let state = Arc::new(Mutex::new(FakeState {
            scripts: scripts.into(),
            ..Default::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}/v1", listener.local_addr()?);
        let app = Router::new()
            .route("/v1/chat/completions", post(chat))
            .with_state(Arc::clone(&state));
        let join = tokio::spawn(async move { drop(axum::serve(listener, app).await) });
        Ok(Self {
            base_url,
            state,
            join,
        })
    }
}

impl Drop for FakeLlm {
    fn drop(&mut self) {
        self.join.abort();
    }
}

async fn chat(State(shared): State<Arc<Mutex<FakeState>>>, Json(body): Json<Value>) -> Response {
    let (step, usage) = {
        let Ok(mut g) = shared.lock() else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let (sys, user) = prompts(&body);
        let is_title = sys.contains(TITLE_MARKER);
        let hits = |r: &Route| {
            (r.1 && !is_title && user == Some(r.0.as_str())) || (!r.1 && sys.contains(&r.0))
        };
        if is_title && !g.routes.iter().any(hits) {
            g.title_requests.push(body);
            let t = g.title_reply.clone().unwrap_or_default();
            return sse(&[json!({"role":"assistant","content":t})], "stop", None);
        }
        g.requests.push(body.clone());
        let usage = g.usage.clone();
        let idx = g
            .routes
            .iter()
            .position(|r| r.1 && hits(r))
            .or_else(|| g.routes.iter().position(hits));
        let step = match idx {
            Some(i) => {
                g.routes[i].3.push(body);
                g.routes[i].2.pop_front()
            }
            None => g.scripts.pop_front(),
        };
        (step, usage)
    };
    match step {
        None => sse(&[json!({"content":""})], "stop", usage),
        Some(ScriptStep::HttpError(c)) => {
            let st = StatusCode::from_u16(c).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (st, "scripted error").into_response()
        }
        Some(ScriptStep::Text(t)) => sse(
            &[
                json!({"role":"assistant","content":""}),
                json!({"content":t}),
            ],
            "stop",
            usage,
        ),
        Some(ScriptStep::Refusal(fragments)) => {
            let mut deltas = vec![json!({"role":"assistant"})];
            deltas.extend(fragments.into_iter().map(|text| json!({"refusal":text})));
            sse(&deltas, "content_filter", usage)
        }
        Some(ScriptStep::ToolCalls(calls)) => {
            let mut deltas = Vec::with_capacity(calls.len() * 2);
            for (i, (n, a)) in calls.iter().enumerate() {
                deltas.push(json!({"tool_calls":[{"index":i,"id":format!("call_{i}"),"type":"function","function":{"name":n,"arguments":""}}]}));
                deltas.push(
                    json!({"tool_calls":[{"index":i,"function":{"arguments":a.to_string()}}]}),
                );
            }
            sse(&deltas, "tool_calls", usage)
        }
    }
}

fn sse(deltas: &[Value], finish: &str, usage: Option<Value>) -> Response {
    let mut body = String::new();
    for d in deltas {
        body.push_str(&format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":d,"finish_reason":null}]})
        ));
    }
    let mut end = json!({"choices":[{"delta":{},"finish_reason":finish}]});
    if let Some(u) = usage {
        end["usage"] = u;
    }
    body.push_str(&format!("data: {end}\n\ndata: [DONE]\n\n"));
    let hdrs = [
        ("content-type", "text/event-stream"),
        ("cache-control", "no-cache"),
    ];
    (StatusCode::OK, hdrs, body).into_response()
}

fn prompts(body: &Value) -> (String, Option<&str>) {
    let (mut sys, mut user) = (Vec::new(), None);
    for m in body["messages"].as_array().into_iter().flatten() {
        let c = &m["content"];
        if m["role"] == "system" {
            sys.extend(c.as_str());
            for b in c.as_array().into_iter().flatten() {
                sys.extend(b["text"].as_str());
            }
        } else if m["role"] == "user" && user.is_none() {
            user = c.as_str().or_else(|| c.pointer("/0/text")?.as_str());
        }
    }
    (sys.join("\n"), user)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    async fn ask(base: &str, system: &str, user: &str) -> String {
        let body = json!({
            "model": "fake/model",
            "messages": [{"role": "system", "content": system}, {"role": "user", "content": user}],
            "stream": true,
        });
        reqwest::Client::new()
            .post(format!("{base}/chat/completions"))
            .json(&body)
            .send()
            .await
            .expect("post")
            .text()
            .await
            .expect("body")
    }

    #[tokio::test]
    async fn routes_isolate_agents_and_do_not_fall_back() {
        let fake = FakeLlm::start(vec![
            ScriptStep::Text("DEFAULT_ONLY".into()),
            ScriptStep::Text("MAIN_STEP".into()),
        ])
        .await
        .expect("start");
        {
            let mut g = fake.state.lock().unwrap();
            g.routes.push((
                "SYS_ALPHA".into(),
                false,
                [
                    ScriptStep::Text("ALPHA_1".into()),
                    ScriptStep::Text("ALPHA_2".into()),
                ]
                .into(),
                Vec::new(),
            ));
            g.routes.push((
                "SYS_BETA".into(),
                false,
                [ScriptStep::Text("BETA_1".into())].into(),
                Vec::new(),
            ));
        }
        let base = &fake.base_url;

        assert!(
            ask(base, "SYS_MAIN", "spawn SYS_ALPHA and SYS_BETA")
                .await
                .contains("DEFAULT_ONLY")
        );
        assert!(
            ask(base, "SYS_ALPHA prompt", "go")
                .await
                .contains("ALPHA_1")
        );
        assert!(ask(base, "SYS_BETA prompt", "go").await.contains("BETA_1"));
        assert!(
            ask(base, "SYS_ALPHA prompt", "again")
                .await
                .contains("ALPHA_2")
        );
        {
            let g = fake.state.lock().unwrap();
            assert_eq!(g.routes[0].2.len(), 0);
            assert_eq!(g.routes[1].2.len(), 0);
            assert_eq!(g.scripts.len(), 1);
            let alpha_dump: String = g.routes[0].3.iter().map(Value::to_string).collect();
            assert!(alpha_dump.contains("again") && !alpha_dump.contains("spawn SYS_ALPHA"));
        }

        let exhausted = ask(base, "SYS_ALPHA prompt", "extra").await;
        assert!(!exhausted.contains("MAIN_STEP"), "body={exhausted}");
        assert_eq!(fake.state.lock().unwrap().scripts.len(), 1);
        assert!(ask(base, "SYS_MAIN", "go").await.contains("MAIN_STEP"));
    }
}
