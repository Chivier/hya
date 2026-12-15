use crate::provider::ProviderError;
use hya_native_v3_wire::domain::context::TODO_LIST_HEADER;
pub use hya_native_v3_wire::domain::context::{
    COMPACT_CONTEXT_MARKER, RESPONSES_COMPACT_ITEMS_MARKER,
};
use serde_json::{Value, json};

#[must_use]
pub fn format_responses_compact_system(items: &[Value]) -> String {
    format!(
        "{COMPACT_CONTEXT_MARKER}\n{RESPONSES_COMPACT_ITEMS_MARKER}\n{}",
        Value::Array(items.to_vec())
    )
}

pub fn parse_responses_compact_items(content: &str) -> Result<Option<Vec<Value>>, ProviderError> {
    let Some(rest) = content
        .strip_prefix(COMPACT_CONTEXT_MARKER)
        .and_then(|s| s.trim_start().strip_prefix(RESPONSES_COMPACT_ITEMS_MARKER))
        .map(str::trim_start)
    else {
        return Ok(None);
    };
    let (json_text, todos) = match rest.split_once("\n\n") {
        Some((j, t)) if t.starts_with(TODO_LIST_HEADER) => (j, Some(t)),
        _ => (rest, None),
    };
    match serde_json::from_slice::<Value>(json_text.as_bytes()).map_err(|e| {
        ProviderError::Decode(format!("invalid responses compact window payload: {e}"))
    })? {
        Value::Array(mut items) => {
            if let Some(t) = todos {
                items.push(json!({"role": "system", "content": t}));
            }
            Ok(Some(items))
        }
        o => {
            let kind = match o {
                Value::Null => "null",
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            Err(ProviderError::Decode(format!(
                "responses compact window must be a JSON array, got {kind}"
            )))
        }
    }
}
