use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
}

impl ToolInfo {
    pub(crate) fn effect_selector(&self) -> Option<crate::tool::effects::EffectSelector> {
        (self.annotations.as_ref()?.read_only_hint == Some(true)).then(|| {
            crate::tool::effects::EffectSelector {
                effect_class: crate::tool::effects::EffectClass::ReadOnly,
                exclusivity: None,
                read_set: Vec::new(),
                write_set: Vec::new(),
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsListResult {
    pub tools: Vec<ToolInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallResult {
    pub content: Value,
    #[serde(default)]
    pub is_error: bool,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn only_true_read_only_hint_declares_read_only_effects() {
        for (hint, read_only) in [
            (serde_json::json!(true), true),
            (serde_json::json!(false), false),
            (Value::Null, false),
        ] {
            let tool: ToolInfo = serde_json::from_value(serde_json::json!({
                "name": "inspect",
                "inputSchema": {"type": "object"},
                "annotations": {"readOnlyHint": hint, "openWorldHint": true},
            }))
            .unwrap();
            assert_eq!(tool.effect_selector().is_some(), read_only);
        }
    }

    fn tools_list_round_trips_mcp_shape() {
        let result = ToolsListResult {
            tools: vec![ToolInfo {
                annotations: None,
                name: "ping".to_string(),
                description: "Ping".to_string(),
                input_schema: json!({ "type": "object", "properties": {} }),
            }],
        };

        let encoded = serde_json::to_string(&result).expect("serialize tools list");
        assert!(encoded.contains("inputSchema"));
        let decoded: ToolsListResult = serde_json::from_str(&encoded).expect("decode tools list");
        assert_eq!(decoded, result);
    }

    #[test]
    fn tools_list_roundtrip_and_read_only_effects() {
        tools_list_round_trips_mcp_shape();
        only_true_read_only_hint_declares_read_only_effects();
    }
}
