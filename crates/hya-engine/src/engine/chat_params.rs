pub use crate::bundle::ChatParamsScope;
use crate::provider::{CompletionRequest, ReasoningEffort};
use crate::tool::host_runtime::HostError;
use futures::future::BoxFuture;
use hya_domain::domain::{AgentName, Message, MessageId, ModelRef, SessionId, ToolSchema};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub struct ChatParamsContext {
    pub session: SessionId,
    pub root_session: SessionId,
    pub agent: Option<AgentName>,
    pub message: MessageId,
}
#[derive(Default)]
pub struct ChatParamsScalarPatch {
    pub model: Option<ModelRef>,
    pub system: Option<Option<String>>,
    pub temperature: Option<Option<f32>>,
    pub max_output_tokens: Option<Option<u32>>,
    pub reasoning: Option<Option<ReasoningEffort>>,
    pub headers: Option<BTreeMap<String, String>>,
}

pub struct ChatParamsState<'a> {
    request: &'a mut CompletionRequest,
    edits: ChatParamsEdits,
}
#[derive(Default)]
pub(crate) struct ChatParamsEdits {
    history: Option<Vec<Message>>,
    last: Vec<(usize, Option<Message>)>,
    pub(crate) tools: Option<Vec<ToolSchema>>,
    pub(crate) untracked: bool,
}
impl ChatParamsEdits {
    pub(crate) fn unchanged_messages(&self, len: usize) -> Option<usize> {
        (!(self.untracked || self.history.is_some()))
            .then(|| self.last.iter().map(|(p, _)| *p).min().unwrap_or(len))
    }
    pub(crate) fn restore_messages(self, patched: Vec<Message>) -> Vec<Message> {
        let mut msgs = self.history.unwrap_or(patched);
        for (prefix, last) in self.last.into_iter().rev() {
            msgs.truncate(prefix);
            msgs.extend(last);
        }
        msgs
    }
}
pub trait ChatParamsHook: Send + Sync {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        ctx: &'a ChatParamsContext,
        st: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()>;
}
impl<'a> ChatParamsState<'a> {
    pub fn new(request: &'a mut CompletionRequest) -> Self {
        Self {
            request,
            edits: ChatParamsEdits::default(),
        }
    }
    pub fn request(&self) -> &CompletionRequest {
        self.request
    }
    pub fn replace_messages(&mut self, scope: ChatParamsScope, repl: Vec<Message>) {
        let msgs = &mut self.request.messages;
        match scope {
            ChatParamsScope::ParamsOnly => {}
            ChatParamsScope::LastMessage => {
                let last = msgs.pop();
                if self.edits.history.is_none() {
                    self.edits.last.push((msgs.len(), last));
                }
                msgs.extend(repl);
            }
            ChatParamsScope::FullHistory => {
                self.edits
                    .history
                    .get_or_insert(std::mem::replace(msgs, repl));
            }
        }
    }
    pub fn replace_tools(&mut self, repl: Vec<ToolSchema>) {
        self.edits
            .tools
            .get_or_insert(std::mem::replace(&mut self.request.tools, repl));
    }
    pub fn patch_scalars(&mut self, p: ChatParamsScalarPatch) {
        let r = &mut self.request;
        if let Some(v) = p.model {
            r.model = v;
        }
        if let Some(v) = p.system {
            r.system = v;
        }
        if let Some(v) = p.headers {
            r.headers = v;
        }
        r.temperature = p.temperature.unwrap_or(r.temperature);
        r.max_output_tokens = p.max_output_tokens.unwrap_or(r.max_output_tokens);
        r.reasoning = p.reasoning.unwrap_or(r.reasoning);
    }
    pub fn project(&self, scope: ChatParamsScope, fields: &[String]) -> Value {
        let mut m = self.scalar_params();
        self.add_history_if(scope, &mut m, |k| {
            fields.is_empty() || fields.iter().any(|f| f == k)
        });
        m.retain(|k, _| fields.is_empty() || fields.contains(k));
        Value::Object(m)
    }
    pub fn apply_patch(&mut self, scope: ChatParamsScope, patch: Value) -> Result<(), HostError> {
        self.apply_native_patch(scope, &Map::new(), patch)
    }
    pub(super) fn finish(self) -> ChatParamsEdits {
        self.edits
    }
    pub(super) fn scalar_params(&self) -> Map<String, Value> {
        let r = &self.request;
        let Value::Object(m) = json!({ "model": r.model, "system": r.system, "temperature": r.temperature, "max_output_tokens": r.max_output_tokens, "reasoning_effort": r.reasoning.map(ReasoningEffort::as_str), "extra": r.headers })
        else {
            unreachable!()
        };
        m
    }
    pub(super) fn add_history_if(
        &self,
        scope: ChatParamsScope,
        m: &mut Map<String, Value>,
        wants: impl Fn(&str) -> bool,
    ) {
        if wants("messages")
            && let Some(v) = scope.messages(&self.request.messages)
        {
            m.insert("messages".into(), json!(v));
        }
        if wants("tools")
            && let Some(v) = scope.tools(&self.request.tools)
        {
            m.insert("tools".into(), json!(v));
        }
    }
    pub(super) fn apply_native_patch(
        &mut self,
        scope: ChatParamsScope,
        prev: &Map<String, Value>,
        outcome: Value,
    ) -> Result<(), HostError> {
        let Value::Object(mut p) = outcome else {
            return Err(HostError::InvalidInput(
                "chat.params outcome must be an object".into(),
            ));
        };
        p.retain(|k, v| prev.get(k) != Some(v));
        if p.contains_key("top_p") {
            return Err(HostError::InvalidInput(
                "chat.params top_p is not supported".into(),
            ));
        }
        if scope
            .messages(&self.request.messages)
            .is_none_or(|m| same_slice(p.get("messages"), m))
        {
            p.remove("messages");
        }
        if scope
            .tools(&self.request.tools)
            .is_none_or(|t| same_slice(p.get("tools"), t))
        {
            p.remove("tools");
        }
        let reasoning = take::<Option<String>>(&mut p, "reasoning_effort")?
            .map(|o| {
                o.map(|l| {
                    ReasoningEffort::parse(&l).ok_or_else(|| {
                        HostError::InvalidInput(format!(
                            "invalid chat.params reasoning_effort: {l}"
                        ))
                    })
                })
                .transpose()
            })
            .transpose()?;
        let scalar = ChatParamsScalarPatch {
            model: take(&mut p, "model")?,
            system: take(&mut p, "system")?,
            temperature: take(&mut p, "temperature")?,
            max_output_tokens: take(&mut p, "max_output_tokens")?,
            reasoning,
            headers: take(&mut p, "extra")?,
        };
        let (messages, tools): (Option<Vec<Message>>, Option<Vec<ToolSchema>>) =
            (take(&mut p, "messages")?, take(&mut p, "tools")?);
        if scope == ChatParamsScope::LastMessage && messages.as_ref().is_some_and(|m| m.len() > 1) {
            return Err(HostError::InvalidInput(
                "last_message patch exceeds one message".into(),
            ));
        }
        self.patch_scalars(scalar);
        if let Some(m) = messages {
            self.replace_messages(scope, m);
        }
        if let Some(t) = tools {
            self.replace_tools(t);
        }
        Ok(())
    }
}
fn same_slice<T: Serialize>(v: Option<&Value>, orig: &[T]) -> bool {
    v.and_then(Value::as_array).is_some_and(|xs| {
        xs.len() == orig.len() && xs.iter().zip(orig).all(|(a, b)| *a == json!(b))
    })
}
fn take<T: serde::de::DeserializeOwned>(
    p: &mut Map<String, Value>,
    k: &str,
) -> Result<Option<T>, HostError> {
    p.remove(k)
        .map(|v| {
            T::deserialize(v).map_err(|e| HostError::InvalidInput(format!("chat.params {k}: {e}")))
        })
        .transpose()
}
