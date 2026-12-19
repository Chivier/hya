//! Scoped tool inputs and dynamic permission checks.

use async_trait::async_trait;
use hya_bus::dispatch::host::tool_host;
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{
    ActorClaim, CallContext, Packet, PermissionError, SessionId, ToolCallId, ToolError, ToolName,
    ToolSchema,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) use b::{RosterEntry as AgentDef, ToolResultPolicy};
pub(crate) use w::NoticesPolicy as Notices;

pub(crate) struct ToolCtx<'a> {
    pub host: &'a CallContext<'a>,
    pub session: Option<SessionId>,
    pub roster: Vec<AgentDef>,
    pub call: ToolCallId,
    pub actor_claim: Option<ActorClaim>,
    pub guidance: Option<String>,
    pub cancel: CancellationToken,
}

impl ToolCtx<'_> {
    pub(crate) async fn authorize_task(&self, agent: &str) -> Result<(), ToolError> {
        use h::effect_completion::Outcome;
        let reply = self
            .host
            .host()
            .call(
                tool_host::APPLY_EFFECTS,
                Packet::new(h::ApplyEffectsRequest {
                    effects: vec![h::ToolEffect {
                        effect_id: 1,
                        effect: Some(h::tool_effect::Effect::Permission(h::CheckPermission {
                            action: Some(w::PermissionAction {
                                name: "task".into(),
                            }),
                            resource: Some(w::PermissionResource {
                                kind: "agent".into(),
                                identifier: Some(agent.into()),
                                path: None,
                            }),
                            interactive: true,
                        })),
                    }],
                }),
            )
            .await
            .map_err(|error| ToolError::Other(error.to_string()))?;
        match reply
            .message
            .completions
            .into_iter()
            .next()
            .and_then(|item| item.outcome)
        {
            Some(Outcome::Permission(permission)) => match permission.decision() {
                w::PermissionDecision::AllowOnce | w::PermissionDecision::AllowAlways => Ok(()),
                _ => Err(ToolError::Permission(PermissionError::Denied {
                    action: hya_bus::Action::Task,
                    resource: hya_bus::Resource::Agent(agent.into()),
                    reason: None,
                    feedback: permission.feedback,
                })),
            },
            Some(Outcome::Error(err)) => Err(ToolError::Other(err.message)),
            _ => Err(ToolError::Other("missing task permission decision".into())),
        }
    }
}

#[async_trait]
pub(crate) trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn schema(&self) -> ToolSchema;
    fn result_policy(&self) -> ToolResultPolicy {
        ToolResultPolicy::Default
    }
    fn ends_turn(&self) -> bool {
        false
    }
    fn notices(&self, _: &Value) -> Notices {
        Notices::Unspecified
    }
    async fn execute(&self, ctx: &ToolCtx<'_>, input: Value) -> Result<Value, ToolError>;
}

pub(crate) fn obj_schema(
    name: &str,
    description: &str,
    props: Value,
    required: &[&str],
) -> ToolSchema {
    ToolSchema {
        name: ToolName::new(name),
        description: description.into(),
        input_schema: json!({ "type": "object", "properties": props, "required": required }),
        output_schema: None,
    }
}

/// Use the monotonic clock shared by the native call header. Leave the same
/// time for the headless turn to handle its wait result as a v2 tool call.
pub(crate) fn cap_wait_timeout(
    host: &CallContext<'_>,
    requested: std::time::Duration,
) -> Result<std::time::Duration, ToolError> {
    use std::time::Duration;

    if host.deadline_mono_ns() == 0 || host.budget_ns() == 0 {
        return Ok(requested);
    }
    let mut raw = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the writable timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, raw.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: clock_gettime returned success.
    let raw = unsafe { raw.assume_init() };
    let now = (raw.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(raw.tv_nsec as u64);
    let remaining = Duration::from_nanos(host.deadline_mono_ns().saturating_sub(now));
    let budget = Duration::from_nanos(host.budget_ns());
    let grace = Duration::from_secs_f64((budget.as_secs_f64() * 0.05).clamp(30.0, 120.0));
    let limit = remaining
        .saturating_sub(grace.min(remaining / 2))
        .max(Duration::from_secs(5));
    Ok(requested.min(limit))
}
