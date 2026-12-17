//! Stable reason codes and bounded messages for failed turns.
use crate::core_kernel::CoreError;
use hya_domain::domain::FinishCause;
const MAX_ERROR_TEXT: usize = 2_000;

pub(crate) fn error_cause(e: &CoreError) -> Option<FinishCause> {
    matches!(e, CoreError::Provider(_)).then_some(FinishCause::ProviderError)
}

pub(crate) fn error_code(e: &CoreError) -> &'static str {
    use crate::engine::ModelFailureClass as C;
    match e {
        CoreError::ProjectUntrusted(_) => "project_untrusted",
        CoreError::Provider(p) if C::of(p) == C::Auth => "provider_auth",
        CoreError::Provider(_) => "provider_error",
        CoreError::Tool(t) if matches!(&**t, crate::tool::ToolError::Overloaded(_)) => "overloaded",
        CoreError::Tool(_) => "tool_error",
        CoreError::Store(_) => "store_error",
        CoreError::Bundle(_) => "bundle_error",
        CoreError::RuntimeRefresh(_) => "runtime_refresh_error",
        CoreError::Cancelled => "cancelled",
        CoreError::AgentDefinitionMissing { .. } => "agent_definition_missing",
        CoreError::Invalid(_) | CoreError::BundleRefresh(_) => "invalid",
        CoreError::TurnAlreadyActive { .. } => "turn_already_active",
        CoreError::BundleRuntime { source, .. } => error_code(source),
    }
}

pub(crate) fn error_text(e: &CoreError) -> String {
    let t = e.to_string();
    if t.len() <= MAX_ERROR_TEXT {
        return t;
    }
    let end = (0..=MAX_ERROR_TEXT)
        .rev()
        .find(|&i| t.is_char_boundary(i))
        .unwrap_or(0);
    format!("{}…", &t[..end])
}
