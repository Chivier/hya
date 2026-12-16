#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use async_trait::async_trait;
use futures::stream;
use hya_domain::domain::*;
use hya_model::provider::*;
use serde_json::Value;
use std::sync::{Arc, Mutex, atomic::*};

#[derive(Clone, Debug)]
pub enum FakeStep {
    Text(String),
    Reasoning(String),
    ToolCall { name: String, input: Value },
    Usage(TokenUsage),
    Finish(FinishReason),
}

impl FakeStep {
    pub fn tool(name: impl Into<String>, input: Value) -> Self {
        Self::ToolCall {
            name: name.into(),
            input,
        }
    }

    /// One tool call followed by an explicit tool-calls finish.
    pub fn tool_round(name: impl Into<String>, input: Value) -> Vec<Self> {
        vec![
            Self::tool(name, input),
            Self::Finish(FinishReason::ToolCalls),
        ]
    }

    /// A complete text reply. Use separate steps for interrupted streams.
    pub fn text_round(text: impl Into<String>) -> Vec<Self> {
        vec![Self::Text(text.into()), Self::Finish(FinishReason::Stop)]
    }
}

#[derive(Default)]
pub struct FakeProvider {
    scripts: Vec<Vec<FakeStep>>,
    turn: AtomicUsize,
    max_context: u32,
    tool_images: bool,
    priced_model: Option<(ModelRef, ModelCost)>,
    reasoning_default: Option<ReasoningEffort>,
    requests: Mutex<Vec<CompletionRequest>>,
}

macro_rules! ev {
    ($o:expr, $s:expr, $m:expr; $($v:ident { $($f:ident $(: $e:expr)?),* }),*) => {{
        $($o.push(Event::$v { session: $s, message: $m, $($f $(: $e)?),* });)*
    }};
}

impl FakeProvider {
    pub fn router(self) -> Arc<ProviderRouter> {
        Arc::new(ProviderRouter::new().with(Arc::new(self)))
    }

    pub fn scripted(script: Vec<FakeStep>) -> Self {
        Self::scripted_turns(vec![script])
    }
    pub fn scripted_turns(scripts: Vec<Vec<FakeStep>>) -> Self {
        Self {
            scripts,
            max_context: 200_000,
            ..Self::default()
        }
    }
    pub fn with_price(mut self, model: ModelRef, cost: ModelCost) -> Self {
        self.priced_model = Some((model, cost));
        self
    }
    pub fn with_max_context(mut self, n: u32) -> Self {
        self.max_context = n;
        self
    }
    pub fn with_tool_images(mut self) -> Self {
        self.tool_images = true;
        self
    }
    pub fn with_reasoning_default(mut self, e: ReasoningEffort) -> Self {
        self.reasoning_default = Some(e);
        self
    }
    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn materialize(script: &[FakeStep], s: SessionId, m: MessageId) -> Vec<Event> {
        let (mut out, mut tokens) = (Vec::new(), None::<TokenUsage>);
        for step in script {
            let p = PartId::new();
            match step {
                FakeStep::Text(t) => {
                    ev!(out, s, m; TextStart { part: p }, TextDelta { part: p, delta: t.clone() }, TextEnd { part: p })
                }
                FakeStep::Reasoning(t) => {
                    ev!(out, s, m; ReasoningStart { part: p, reason: None }, ReasoningDelta { part: p, delta: t.clone() }, ReasoningEnd { part: p, provider_data: None })
                }
                FakeStep::ToolCall { name, input } => {
                    let (call, name) = (ToolCallId::new(), ToolName::new(name.clone()));
                    ev!(out, s, m; ToolInputStart { part: p, call, name: name.clone() }, ToolInputDelta { part: p, call, name: name.clone(), delta: input.to_string() }, ToolCallRequested { part: p, call, name, input: input.clone(), provider_data: None });
                }
                FakeStep::Usage(u) => tokens.get_or_insert_with(TokenUsage::default).merge(*u),
                FakeStep::Finish(finish) => {
                    ev!(out, s, m; MessageFinished { role: Role::Assistant, finish: *finish, tokens, cause: None })
                }
            }
        }
        out
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn id(&self) -> &str {
        "fake"
    }
    fn reasoning_default(&self, _: &ModelRef) -> Option<ReasoningEffort> {
        self.reasoning_default
    }
    fn sends_tool_images(&self, c: &Capabilities) -> bool {
        c.image_input == Some(true)
    }
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        let mut c = Capabilities {
            cost: self
                .priced_model
                .as_ref()
                .filter(|(id, _)| id == model)
                .map(|(_, cost)| *cost),
            streaming_tool_calls: true,
            usage_reporting: true,
            max_context: self.max_context,
            ..Capabilities::default()
        };
        c.image_input = self.tool_images.then_some(true);
        c.reasoning_request = self.reasoning_default.is_some();
        Some(c)
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        s_id: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.requests.lock().unwrap().push(req);
        let i = self.turn.fetch_add(1, Ordering::Relaxed);
        let s = self
            .scripts
            .get(i)
            .map_or(&[FakeStep::Finish(FinishReason::Stop)][..], Vec::as_slice);
        let it = Self::materialize(s, s_id, m).into_iter().map(Ok);
        Ok(Box::pin(stream::iter(it)))
    }
}
