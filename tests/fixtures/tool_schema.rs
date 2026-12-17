#![allow(dead_code)]
use hya_domain::domain::{ToolName, ToolSchema};
pub(crate) fn tool(
    name: impl Into<ToolName>,
    description: impl Into<String>,
    input_schema: serde_json::Value,
) -> ToolSchema {
    ToolSchema {
        name: name.into(),
        description: description.into(),
        input_schema,
        output_schema: None,
    }
}

pub(crate) fn object_tool(name: impl Into<ToolName>, description: impl Into<String>) -> ToolSchema {
    tool(name, description, serde_json::json!({"type": "object"}))
}
