//! Read session metadata and projected text without starting a session service.
use hya_domain::domain::projection::PartProjection;
use serde_json::Value;

pub(super) const TEMP_CHAT: &str = "tempChat";
pub fn is_temp_chat(meta: Option<&Value>) -> bool {
    meta.and_then(|m| m.get(TEMP_CHAT)) == Some(&Value::Bool(true))
}

pub fn message_text(parts: &[PartProjection]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}
