use serde::Serialize;
use thiserror::Error;

pub const NAMESPACE_SEPARATOR: &str = "__";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolNamespace {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}
#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error(
    "invalid namespaced tool name `{namespace}__{local}`: tokens must be non-empty, use only [a-zA-Z0-9_-], and not contain `{NAMESPACE_SEPARATOR}`"
)]
pub struct InvalidNamespacedName {
    pub namespace: String,
    pub local: String,
}

pub fn namespaced_name(ns: &str, local: &str) -> Result<String, InvalidNamespacedName> {
    let ok = |t: &str| {
        !t.is_empty()
            && !t.contains(NAMESPACE_SEPARATOR)
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    };
    if ok(ns) && ok(local) {
        Ok(format!("{ns}{NAMESPACE_SEPARATOR}{local}"))
    } else {
        Err(InvalidNamespacedName {
            namespace: ns.into(),
            local: local.into(),
        })
    }
}

pub fn namespace_of(name: &str) -> Option<&str> {
    let (ns, local) = name.split_once(NAMESPACE_SEPARATOR)?;
    (!ns.is_empty() && !local.is_empty()).then_some(ns)
}
