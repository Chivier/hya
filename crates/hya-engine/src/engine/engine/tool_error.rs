use hya_native_v3_wire::domain::tool_error::{FailureKind, ToolFailure};

pub(super) fn unknown_tool(name: &str) -> ToolFailure {
    ToolFailure::new(
        FailureKind::Input,
        "UNKNOWN_TOOL",
        format!("unknown tool: {name}"),
    )
    .hint("Choose a tool from the offered list.")
    .retryable(false)
}

pub(super) fn plugin_blocked(reason: &str) -> ToolFailure {
    ToolFailure::new(
        FailureKind::Permission,
        "PLUGIN_BLOCKED",
        format!("blocked by plugin: {reason}"),
    )
    .retryable(false)
}
