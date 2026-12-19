//! Independent goal evaluators (`ModelGoalEvaluator` and `PluginGoalEvaluator`)
//! built over the host's [`CallContext`].

#[cfg(hya_bus)]
mod via_bus;
#[cfg(hya_binary_driver)]
pub(crate) use via_bus::register_binary;

use std::sync::Arc;

use async_trait::async_trait;
use hya_bundle_native_v3::session::{complete_prompt, invoke_hook};
use hya_bus::{CallContext, CallError, ModelRef, SessionId, wire::UsagePurpose};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Default verifier system prompt when no `evaluator-prompt` skill is loaded.
pub const DEFAULT_EVALUATOR_SYSTEM_PROMPT: &str = "You are an independent goal verifier. No tools.";

/// Reason recorded when an evaluator returns non-verdict or unparseable output.
pub const MALFORMED_VERDICT_REASON: &str = "evaluator returned malformed output";

/// Reason recorded when the `hya/goal:evaluate` hook provider chain fails outright.
pub const PLUGIN_HOOK_ERROR_REASON: &str = "hya/goal:evaluate hook error";

/// Local name of the hook point `hya/goal` declares for custom evaluators.
pub const EVALUATE_HOOK_POINT: &str = hya_bundle_goal_evaluation::OPERATION;

/// Full name other bundles implement: `hya/goal:evaluate`.
pub const EVALUATE_HOOK: &str = "hya/goal:evaluate";

/// Input of the `hya/goal:evaluate` hook point.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EvaluateHookInput<'a> {
    /// Goal condition under evaluation.
    pub condition: &'a str,
    /// Rendered iteration transcript.
    pub transcript: &'a str,
}

/// Reply of the `hya/goal:evaluate` hook point: `{met, reason}`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EvaluateHookReply {
    /// Whether the goal is met.
    pub met: bool,
    /// Short reason.
    #[serde(default)]
    pub reason: String,
}

/// Result of an independent goal evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Whether the goal condition is satisfied by the transcript.
    pub met: bool,
    /// Short reason for the model and logs.
    pub reason: String,
}

/// Independent goal judge (must not be the worker that claims success).
///
/// **Contract:** Evaluate only the provided condition + transcript. No tools.
/// Malformed model output maps to `met = false` (never a hard error) when using
/// [`ModelGoalEvaluator`] so broken evals consume budget instead of looping.
#[async_trait]
pub trait GoalEvaluator: Send + Sync {
    /// Return whether the goal is met.
    ///
    /// # Errors
    /// Propagates host/provider failures or cancellation.
    async fn evaluate(
        &self,
        condition: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<Verdict, CallError>;
}

/// Production evaluator: a separate tool-free model call routed through
/// [`HostRuntime::model_caller`] that judges the transcript and returns strict
/// `{ "met": bool, "reason": str }`. Malformed output degrades to not-met.
pub struct ModelGoalEvaluator<'a> {
    runtime: &'a CallContext<'a>,
    model: Option<ModelRef>,
    system_prompt: String,
}

impl<'a> ModelGoalEvaluator<'a> {
    /// Build an evaluator that routes to `model` (or the host default when `None`)
    /// through `runtime.model_caller()`.
    #[must_use]
    pub fn new(runtime: &'a CallContext<'a>, model: Option<ModelRef>) -> Self {
        Self {
            runtime,
            model,
            system_prompt: DEFAULT_EVALUATOR_SYSTEM_PROMPT.to_string(),
        }
    }

    /// Replace the built-in verifier instructions with a bundle-owned prompt.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    /// Effective system prompt sent to the verifier model.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Configured evaluator model override, if any.
    #[must_use]
    pub fn model(&self) -> Option<&ModelRef> {
        self.model.as_ref()
    }
}

/// Output budget of one verdict. A reasoning model spends part of it before
/// the JSON, and a reply cut short counts as "not met".
const VERDICT_MAX_TOKENS: u32 = 1024;

#[derive(Deserialize)]
struct VerdictJson {
    met: bool,
    #[serde(default)]
    reason: String,
}

#[async_trait]
impl GoalEvaluator for ModelGoalEvaluator<'_> {
    async fn evaluate(
        &self,
        condition: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<Verdict, CallError> {
        if cancel.is_cancelled() {
            return Err(hya_bus::status::STATUS_CANCELLED.into());
        }
        let prompt = format!(
            "## CONDITION\n{condition}\n\n## TRANSCRIPT\n{transcript}\n\nReply with ONLY \
             a JSON object: {{\"met\": true|false, \"reason\": \"...\"}}. Judge only from the \
             transcript; if you cannot see evidence the work was done, answer met=false."
        );
        let response = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            reply = complete_prompt(self.runtime, self.model.as_ref(), &self.system_prompt, prompt, VERDICT_MAX_TOKENS, UsagePurpose::Unspecified) => reply?,
        };
        match serde_json::from_str::<VerdictJson>(response.0.trim()) {
            Ok(v) => Ok(Verdict {
                met: v.met,
                reason: v.reason,
            }),
            Err(_) => Ok(Verdict {
                met: false,
                reason: MALFORMED_VERDICT_REASON.to_string(),
            }),
        }
    }
}

/// Prefer a single authorized hya-bus evaluator for the current session.
///
/// When no bus evaluator is visible, keep the existing ordered hook chain and
/// its model fallback. Once a bus target is selected, errors propagate because
/// another evaluator could repeat work or see the transcript unexpectedly.
pub struct PluginGoalEvaluator<'a> {
    runtime: &'a CallContext<'a>,
    session: Option<SessionId>,
    hook_enabled: bool,
    fallback: Option<Arc<dyn GoalEvaluator + 'a>>,
}

impl<'a> PluginGoalEvaluator<'a> {
    /// Build an evaluator. Sessionless calls use the legacy hook chain.
    #[must_use]
    pub fn new(runtime: &'a CallContext<'a>, session: Option<SessionId>) -> Self {
        Self {
            runtime,
            session,
            hook_enabled: true,
            fallback: None,
        }
    }

    pub(crate) fn with_hook_enabled(mut self, enabled: bool) -> Self {
        self.hook_enabled = enabled;
        self
    }

    /// Fall back to another [`GoalEvaluator`] (typically [`ModelGoalEvaluator`])
    /// when the hook provider fails, is absent, or returns a malformed verdict.
    #[must_use]
    pub fn with_fallback(mut self, fallback: Arc<dyn GoalEvaluator + 'a>) -> Self {
        self.fallback = Some(fallback);
        self
    }
}

#[async_trait]
impl GoalEvaluator for PluginGoalEvaluator<'_> {
    async fn evaluate(
        &self,
        condition: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<Verdict, CallError> {
        if cancel.is_cancelled() {
            return Err(hya_bus::status::STATUS_CANCELLED.into());
        }
        let input = EvaluateHookInput {
            condition,
            transcript,
        };
        #[cfg(hya_bus)]
        if self.session.is_some() {
            let verdict = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
                result = via_bus::evaluate(self.runtime, &input) => result?,
            };
            if let Some(verdict) = verdict {
                return Ok(verdict);
            }
        }
        let hook_result = if self.hook_enabled {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
                res = invoke_hook(self.runtime, self.session, EVALUATE_HOOK, serde_json::json!(input)) => res,
            }
        } else {
            Ok(None)
        };
        let hook_result = hook_result.map(|reply| {
            reply.and_then(|value| serde_json::from_value::<EvaluateHookReply>(value).ok())
        });
        match hook_result {
            Ok(Some(EvaluateHookReply { met, reason })) => Ok(Verdict { met, reason }),
            Ok(None) => match &self.fallback {
                Some(fallback) => fallback.evaluate(condition, transcript, cancel).await,
                None => Ok(Verdict {
                    met: false,
                    reason: MALFORMED_VERDICT_REASON.to_string(),
                }),
            },
            Err(err) if err.code == hya_bus::status::STATUS_CANCELLED => {
                Err(hya_bus::status::STATUS_CANCELLED.into())
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "hya/goal:evaluate hook failed; degrading to not-met so the run stays cappable"
                );
                match &self.fallback {
                    Some(fallback) => fallback.evaluate(condition, transcript, cancel).await,
                    None => Ok(Verdict {
                        met: false,
                        reason: PLUGIN_HOOK_ERROR_REASON.to_string(),
                    }),
                }
            }
        }
    }
}

pub use hya_bundle_iteration_driver::skill_prompt_body;

/// Extract a non-empty trimmed string from `value` at a single key or nested
/// `goal.<key>` section.
#[must_use]
pub(crate) fn extract_config_string(value: &Value, key: &str) -> Option<String> {
    value
        .get("goal")
        .and_then(|section| section.get(key))
        .or_else(|| value.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve the goal evaluator model following precedence:
/// explicit CLI/request override > bundle `config.yml` `goal.evaluator_model`
/// > worker/default model.
#[must_use]
pub fn resolve_evaluator_model<'a>(
    cli_flag: Option<&'a str>,
    config_value: Option<&'a str>,
    worker_current: Option<&'a str>,
) -> Option<&'a str> {
    let non_empty = |value: Option<&'a str>| value.map(str::trim).filter(|m| !m.is_empty());
    non_empty(cli_flag)
        .or_else(|| non_empty(config_value))
        .or_else(|| non_empty(worker_current))
}
