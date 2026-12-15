use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::plugin::client::HostCapabilityHandler;
use crate::plugin::protocol::{JsonRpcError, codes};
use crate::tool::{Action, Resource, ToolCtx, ToolError};
use async_trait::async_trait;
use hya_native_v3_wire::domain::{SessionId, ToolCallId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_TOOL_CALL_RESULT_BYTES: usize = 768 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionUsageScope {
    Session,
    #[default]
    Tree,
    Root,
}

pub type SessionUsageReader = Arc<
    dyn Fn(
            SessionId,
            SessionUsageScope,
        ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>
        + Send
        + Sync,
>;

enum Grant {
    ToolCall(Box<ToolCtx>),
    Api {
        api: String,
        session: Option<SessionId>,
        call: ToolCallId,
    },
}

pub(crate) struct BundleCapability {
    grant: Grant,
    reads: Option<SessionUsageReader>,
}

impl BundleCapability {
    pub(crate) fn tool_call(ctx: &ToolCtx, reads: Option<SessionUsageReader>) -> Self {
        Self {
            grant: Grant::ToolCall(Box::new(ctx.clone())),
            reads,
        }
    }
    pub(crate) fn api(
        api: &str,
        session: Option<SessionId>,
        call: ToolCallId,
        reads: Option<SessionUsageReader>,
    ) -> Self {
        Self {
            grant: Grant::Api {
                api: api.into(),
                session,
                call,
            },
            reads,
        }
    }
    fn tool_ctx(&self, m: &str) -> Result<&ToolCtx, JsonRpcError> {
        match &self.grant {
            Grant::ToolCall(ctx) => Ok(ctx),
            Grant::Api { .. } => Err(err(
                codes::CAPABILITY_DENIED,
                format!("{m} is available only to tool calls"),
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum NativeResource {
    Tool(String),
    Path(String),
    Glob(String),
    Command(String),
    #[serde(rename = "subagent")]
    Agent(String),
    Url(String),
    WebSearch(String),
    Skill(String),
    Any,
}

macro_rules! map_native_res {
    ($v:expr; $($k:ident),*) => {
        match $v { $(NativeResource::$k(s) => Self::$k(s),)* NativeResource::Any => Self::Any }
    };
}
impl From<NativeResource> for Resource {
    fn from(v: NativeResource) -> Self {
        map_native_res!(v; Tool, Path, Glob, Command, Agent, Url, WebSearch, Skill)
    }
}

fn err(code: i64, msg: impl ToString) -> JsonRpcError {
    JsonRpcError {
        code,
        message: msg.to_string(),
        data: None,
    }
}
fn parse<T: serde::de::DeserializeOwned>(p: Value) -> Result<T, JsonRpcError> {
    serde_json::from_value(p).map_err(|e| err(codes::INVALID_PARAMS, e))
}
fn empty(p: &Value) -> Result<(), JsonRpcError> {
    (*p == json!({}))
        .then_some(())
        .ok_or_else(|| err(codes::INVALID_PARAMS, "expected empty params"))
}

#[async_trait]
impl HostCapabilityHandler for BundleCapability {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, JsonRpcError> {
        if let Grant::ToolCall(ctx) = &self.grant
            && ctx.cancel.is_cancelled()
        {
            return Err(err(codes::CAPABILITY_DENIED, "tool call cancelled"));
        }
        match method {
            "context.describe" => {
                empty(&params)?;
                Ok(match &self.grant {
                    Grant::ToolCall(ctx) => json!({
                        "request": "tool_call", "session": ctx.session, "parent_session": ctx.parent_session,
                        "workdir": ctx.workdir, "source_tool_call_id": ctx.operation.source_tool_call_id(),
                        "operation_id": ctx.operation.operation_id(),
                    }),
                    Grant::Api { api, session, call } => {
                        let mut d = json!({ "request": "api", "api": api, "call": call, "scope": if session.is_some() { "session" } else { "global" } });
                        if let (Some(s), Some(o)) = (session, d.as_object_mut()) {
                            o.insert("session".into(), json!(s));
                        }
                        d
                    }
                })
            }
            "permission.assert" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct P {
                    action: Action,
                    resource: NativeResource,
                }
                let (ctx, req) = (self.tool_ctx(method)?, parse::<P>(params)?);
                ctx.permission
                    .assert(req.action, req.resource.into())
                    .await
                    .map_err(|e| err(codes::PERMISSION_DENIED, e))?;
                Ok(json!({}))
            }
            "session.usage" => {
                if let Grant::Api { session: None, .. } = &self.grant {
                    return Err(err(
                        codes::CAPABILITY_DENIED,
                        "session.usage is unavailable to a global API request (it has no session)",
                    ));
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct P {
                    #[serde(default)]
                    scope: SessionUsageScope,
                }
                let scope = parse::<P>(params)?.scope;
                let session = match &self.grant {
                    Grant::ToolCall(ctx) => ctx.session.ok_or_else(|| {
                        err(
                            codes::CAPABILITY_DENIED,
                            "session.usage requires a session-bound tool call",
                        )
                    })?,
                    Grant::Api { session, .. } => {
                        if scope == SessionUsageScope::Root {
                            return Err(err(
                                codes::INVALID_PARAMS,
                                "an API request may read only its session: scope `root` is not available",
                            ));
                        }
                        session.ok_or_else(|| {
                            err(
                                codes::CAPABILITY_DENIED,
                                "session.usage is unavailable to a global API request",
                            )
                        })?
                    }
                };
                let reads = self.reads.as_ref().ok_or_else(|| {
                    err(
                        codes::CAPABILITY_DENIED,
                        "session.usage is unavailable in this host",
                    )
                })?;
                reads(session, scope)
                    .await
                    .map_err(|e| err(codes::INTERNAL_ERROR, e))
            }
            "workspace.state" => {
                let ctx = self.tool_ctx(method)?;
                empty(&params)?;
                Ok(
                    json!({ "state": ctx.nested.workspace_state().await.map_err(|e| err(codes::INTERNAL_ERROR, e))? }),
                )
            }
            "tools.list" => {
                let ctx = self.tool_ctx(method)?;
                empty(&params)?;
                let tools: Vec<Value> = ctx.nested.list().into_iter().map(|s| json!({ "name": s.name, "description": s.description, "input_schema": s.input_schema })).collect();
                Ok(json!({ "tools": tools }))
            }
            "tool.call" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct P {
                    name: String,
                    input: serde_json::Map<String, Value>,
                }
                let (ctx, req) = (self.tool_ctx(method)?, parse::<P>(params)?);
                let output = ctx
                    .nested
                    .call(&req.name, Value::Object(req.input))
                    .await
                    .map_err(|e| {
                        use hya_native_v3_wire::domain::tool_error::FailureKind;
                        let failure = e.failure();
                        let code = if failure.kind() == FailureKind::Permission {
                            codes::PERMISSION_DENIED
                        } else {
                            codes::TOOL_FAILED
                        };
                        JsonRpcError {
                            code,
                            message: failure.to_string(),
                            data: Some(failure.value(&req.name)),
                        }
                    })?;
                let res = json!({ "output": output });
                let sz = serde_json::to_vec(&res)
                    .map_err(|e| err(codes::INTERNAL_ERROR, e))?
                    .len();
                if sz > MAX_TOOL_CALL_RESULT_BYTES {
                    return Err(err(
                        codes::TOOL_FAILED,
                        format!(
                            "result of `{}` is too large ({sz} bytes, limit {MAX_TOOL_CALL_RESULT_BYTES}); narrow the call",
                            req.name
                        ),
                    ));
                }
                Ok(res)
            }
            "agent.run" => {
                let ctx = self.tool_ctx(method)?;
                let out = ctx
                    .nested
                    .run_agent(parse(params)?)
                    .await
                    .map_err(|e| match e {
                        ToolError::Permission(_) => err(codes::PERMISSION_DENIED, e),
                        ToolError::Input(_) => err(codes::INVALID_PARAMS, e),
                        o => err(codes::INTERNAL_ERROR, o),
                    })?;
                serde_json::to_value(out).map_err(|e| err(codes::INTERNAL_ERROR, e))
            }
            _ => Err(err(codes::METHOD_NOT_FOUND, "unknown host capability")),
        }
    }
}
