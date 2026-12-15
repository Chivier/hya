//! A model stream that has shown only reasoning is stopped at the run's next
//! deadline stage, and the kernel continues with a notice (`docs/kernel.md`).
//!
//! Runs in-process with Tokio's paused clock and thread-scoped deadlines
//! (`deadline::install_scoped`), eliminating per-case child process spawns.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use hya_backend::core_kernel::kernel;
use hya_backend::engine::{AgentSpec, BARE_AGENT_ID};
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_backend::store::SessionStore;
use hya_backend::tool::PermissionPlane;
use hya_backend::tool::deadline::{self, Stage};
use hya_native_v3_wire::domain::context::REASONING_DEADLINE_NOTICE_PREFIX;
use hya_native_v3_wire::domain::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Role, SessionId,
    SessionKind, TokenUsage, UsagePurpose,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::deadline_stream::{BUDGET, FINAL, Turn, WRAP_UP, secs};

/// Hold off Tokio's auto-advance while SQLite runs on its blocking thread.
fn hold_paused_clock() -> tokio::sync::oneshot::Sender<()> {
    let (hold, held) = tokio::sync::oneshot::channel::<()>();
    tokio::task::spawn_blocking(move || held.blocking_recv());
    hold
}

/// `events`, each once the clock is moved to its time since the run started.
fn paced(events: impl Iterator<Item = (Duration, Event)> + Send + 'static) -> EventStream {
    let start = Instant::now() - deadline::current().unwrap().elapsed();
    stream::iter(events)
        .then(move |(at, event)| async move {
            tokio::time::advance((start + at).saturating_duration_since(Instant::now())).await;
            Ok(event)
        })
        .boxed()
}

type Script = Box<dyn Fn(Turn) -> EventStream + Send + Sync>;

struct Paced {
    scripts: Mutex<std::vec::IntoIter<Script>>,
    requests: Mutex<Vec<CompletionRequest>>,
    max_context: u32,
}

#[async_trait]
impl Provider for Paced {
    fn id(&self) -> &str {
        "paced"
    }

    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            max_context: self.max_context,
            streaming_tool_calls: true,
            ..Capabilities::default()
        })
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        if req.tools.is_empty() {
            // Side summarization call during auto-rewrite: reply immediately
            // without consuming a paced turn script or advancing the clock.
            let part = PartId::new();
            let events = vec![
                Ok(Event::TextStart {
                    session,
                    message,
                    part,
                }),
                Ok(Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: "## Changes made\n(none)".to_string(),
                }),
                Ok(Event::TextEnd {
                    session,
                    message,
                    part,
                }),
                Ok(Event::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: None,
                    cause: None,
                }),
            ];
            return Ok(stream::iter(events).boxed());
        }
        self.requests.lock().unwrap().push(req);
        let script = self
            .scripts
            .lock()
            .unwrap()
            .next()
            .expect("a scripted round");
        Ok(script(Turn { session, message }))
    }
}

struct Run {
    provider: Arc<Paced>,
    log: Vec<Event>,
    finish: FinishReason,
    messages: Vec<Message>,
}

async fn engine_turn(session: SessionId, max_context: u32, scripts: Vec<Script>) -> Run {
    let store = SessionStore::connect_memory().await.unwrap();
    let dir = std::env::temp_dir();
    let model = ModelRef::new("paced/model");
    store
        .append_events(
            session,
            vec![Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new(BARE_AGENT_ID),
                model: model.clone(),
                workdir: dir.display().to_string(),
                project: None,
                kind: SessionKind::Project,
            }],
        )
        .await
        .unwrap();
    let provider = Arc::new(Paced {
        scripts: Mutex::new(scripts.into_iter()),
        requests: Mutex::default(),
        max_context,
    });
    let router = Arc::new(ProviderRouter::new().with(provider.clone()));
    let permission = PermissionPlane::new(crate::common::policy(&["Read"], &[])).0;
    let agent = AgentSpec {
        name: AgentName::new(BARE_AGENT_ID),
        model: model.clone(),
        system_prompt: String::new(),
        workdir: dir,
        reasoning: None,
    };
    let engine = super::support::kernel_engine(store.clone(), router, permission, &[]);
    engine
        .admit_user_prompt(session, "write the report".into())
        .await
        .unwrap();
    let finish = engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    let log = store
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .map(|envelope| envelope.event)
        .collect();
    let messages = kernel::request::projection_to_messages(
        &AgentName::new(BARE_AGENT_ID),
        &store.read_projection_shared(session).await.unwrap(),
        &model,
        &kernel::request::AttachmentData::new(),
    );
    Run {
        provider,
        log,
        finish,
        messages,
    }
}

fn thinks(from: Duration, text: &'static str) -> Script {
    Box::new(move |turn| {
        let part = PartId::new();
        paced(
            turn.reasoning(from, part, text, false)
                .into_iter()
                .chain(turn.think_on(from, part, " more")),
        )
    })
}

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::User { parts, .. } => Some(
                parts
                    .iter()
                    .filter_map(|part| match part {
                        Part::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

fn cut_notices(log: &[Event]) -> Vec<&str> {
    log.iter()
        .filter_map(|event| match event {
            Event::TextDelta { delta, .. }
                if delta.starts_with(REASONING_DEADLINE_NOTICE_PREFIX) =>
            {
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn engine_turn_reasoning_cut_wrap_up_and_final() {
    let _hold = hold_paused_clock();

    // Scenario A: WrapUp cut then answer.
    {
        let _d = deadline::install_scoped(BUDGET);
        let run = engine_turn(
            SessionId::new(),
            200_000,
            vec![
                thinks(secs(500), "the schema needs a version field"),
                Box::new(|turn| paced(turn.text(WRAP_UP, "done").into_iter())),
            ],
        )
        .await;
        assert_eq!(run.finish, FinishReason::Stop);
        let requests = run.provider.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        let texts = user_texts(&requests[1].messages);
        let notice = texts.last().unwrap();
        assert!(
            notice.starts_with(REASONING_DEADLINE_NOTICE_PREFIX),
            "{notice}"
        );
        assert!(notice.contains("\n\nHEADLESS RUN — TIME: 5"), "{notice}");
        assert!(
            notice.contains("the schema needs a version field more more")
                && notice.ends_with(" more"),
            "{notice}"
        );
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.contains("HEADLESS RUN"))
                .count(),
            1,
            "{texts:?}"
        );
        assert_eq!(cut_notices(&run.log), vec![notice.as_str()]);
        let steps: Vec<_> = run
            .log
            .iter()
            .filter_map(|event| match event {
                Event::StepFinished { step, finish, .. } => Some((*step, *finish)),
                _ => None,
            })
            .collect();
        assert_eq!(
            steps,
            vec![(0, FinishReason::Stop), (1, FinishReason::Stop)]
        );
        assert!(run.log.iter().any(|event| matches!(
            event,
            Event::TextReplace { text, .. } if text == "done"
        )));
    }

    // Scenario B: already told of WrapUp -> cut at Final, follow-up reasons unhindered.
    {
        let _d = deadline::install_scoped(BUDGET);
        let session = SessionId::new();
        deadline::current()
            .unwrap()
            .mark_notified(session, Stage::WrapUp);
        let run = engine_turn(
            session,
            200_000,
            vec![
                thinks(secs(730), "checking the last case"),
                Box::new(|turn| {
                    let part = PartId::new();
                    let mut events = turn.reasoning(FINAL, part, "one more check", false);
                    events.extend(turn.think_on(FINAL, part, ".").take(8));
                    events.extend(turn.text(FINAL + secs(45), "final answer"));
                    paced(events.into_iter())
                }),
            ],
        )
        .await;
        assert_eq!(run.finish, FinishReason::Stop);
        assert!(deadline::current().unwrap().elapsed() >= FINAL + secs(45));
        let requests = run.provider.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        let texts = user_texts(&requests[1].messages);
        let notice = texts.last().unwrap();
        assert!(
            notice.starts_with(REASONING_DEADLINE_NOTICE_PREFIX),
            "{notice}"
        );
        assert!(notice.contains("\n\nHEADLESS RUN — FINAL 10"), "{notice}");
        assert_eq!(cut_notices(&run.log), vec![notice.as_str()]);
        assert!(run.log.iter().any(|event| matches!(
            event,
            Event::TextReplace { text, .. } if text == "final answer"
        )));
    }
}

/// Compaction after a cut keeps its notice, and cut reasoning's replay item is
/// stripped before a later tool or text step.
#[tokio::test(start_paused = true)]
async fn engine_turn_reasoning_cut_compaction_and_replay() {
    let _hold = hold_paused_clock();

    // Scenario C: compaction after a cut still delivers the cut notice to the next request.
    {
        let _d = deadline::install_scoped(BUDGET);
        let run = engine_turn(
            SessionId::new(),
            8_000,
            vec![
                Box::new(|turn| {
                    let Turn { session, message } = turn;
                    let mut events = turn.tool_call(secs(0), secs(0));
                    events.pop();
                    events.push((
                        secs(0),
                        Event::MessageFinished {
                            session,
                            message,
                            role: Role::Assistant,
                            finish: FinishReason::ToolCalls,
                            tokens: Some(TokenUsage {
                                input: 7_000,
                                output: 10,
                                ..TokenUsage::default()
                            }),
                            cause: None,
                        },
                    ));
                    paced(events.into_iter())
                }),
                Box::new(|turn| {
                    let part = PartId::new();
                    // The first compaction invalidates step 0's usage. Record fresh
                    // usage for this step so the deadline cut triggers compaction.
                    let usage = Event::UsageRecorded {
                        session: turn.session,
                        message: Some(turn.message),
                        step: Some(1),
                        model: ModelRef::new("paced/model"),
                        cost: None,
                        purpose: UsagePurpose::Turn,
                        tokens: TokenUsage {
                            input: 7_000,
                            ..TokenUsage::default()
                        },
                    };
                    paced(
                        turn.reasoning(secs(0), part, "plan the next file", false)
                            .into_iter()
                            .chain(std::iter::once((secs(0), usage)))
                            .chain(turn.think_on(secs(0), part, " more")),
                    )
                }),
                Box::new(|turn| paced(turn.text(WRAP_UP, "done").into_iter())),
            ],
        )
        .await;
        assert_eq!(run.finish, FinishReason::Stop);
        let after = |from: usize, found: &dyn Fn(&Event) -> bool| {
            from + run.log[from..].iter().position(found).unwrap()
        };
        let cut = after(0, &|event| {
            matches!(
                event,
                Event::StepFinished {
                    step: 1,
                    finish: FinishReason::Stop,
                    ..
                }
            )
        });
        let compacted = after(cut, &|event| {
            matches!(
                event,
                Event::ContextCompacted {
                    step_cut: Some(_),
                    ..
                }
            )
        });
        let notice = after(
            compacted,
            &|event| matches!(event, Event::TextDelta { delta, .. } if delta.starts_with(REASONING_DEADLINE_NOTICE_PREFIX)),
        );
        after(notice, &|event| {
            matches!(event, Event::StepStarted { step: 2, .. })
        });
        let requests = run.provider.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        let Some(Message::User { parts, .. }) = requests[2].messages.last() else {
            panic!("{:?}", requests[2].messages);
        };
        assert!(
            matches!(parts.as_slice(), [Part::Text { text, .. }] if text.starts_with(REASONING_DEADLINE_NOTICE_PREFIX)),
            "{parts:?}"
        );
    }

    // Cut reasoning with Responses provider_data is kept as text but never replayed.
    for answer in [false, true] {
        let _d = deadline::install_scoped(BUDGET);
        let next: Script = if answer {
            Box::new(|turn| paced(turn.text(WRAP_UP, "the answer").into_iter()))
        } else {
            Box::new(|turn| paced(turn.tool_call(WRAP_UP, WRAP_UP).into_iter()))
        };
        let mut scripts = vec![
            Box::new(|turn: Turn| {
                let Turn { session, message } = turn;
                let part = PartId::new();
                let mut events = turn.reasoning(secs(0), part, "need the schema", false);
                events.push((
                    secs(0),
                    Event::ReasoningEnd {
                        session,
                        message,
                        part,
                        provider_data: Some(serde_json::json!({
                            "type": "reasoning",
                            "id": "rs_cut",
                            "encrypted_content": "enc_cut",
                        })),
                    },
                ));
                paced(events.into_iter().chain(turn.think_on(secs(0), part, "")))
            }) as Script,
            next,
        ];
        if !answer {
            scripts.push(Box::new(|turn| {
                paced(turn.text(WRAP_UP, "done").into_iter())
            }));
        }
        let run = engine_turn(SessionId::new(), 200_000, scripts).await;
        assert_eq!(run.finish, FinishReason::Stop);
        assert_eq!(cut_notices(&run.log).len(), 1);
        let Some(Message::Assistant { parts, .. }) = run
            .messages
            .iter()
            .find(|message| matches!(message, Message::Assistant { .. }))
        else {
            panic!("{:?}", run.messages);
        };
        assert!(
            parts.iter().any(|part| matches!(
                part,
                Part::Reasoning { text, provider_data: None, .. } if text == "need the schema"
            )),
            "{parts:?}"
        );
    }
}
