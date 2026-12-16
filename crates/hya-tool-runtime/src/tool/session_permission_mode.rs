use super::PermissionModel;

/// A session's selected permission mode: one of the five built-in modes, or a
/// mode a bundle publishes as `<bundle-id>/<mode-id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionPermissionMode {
    Builtin(PermissionModel),
    Bundle { bundle: String, mode: String },
}

impl SessionPermissionMode {
    /// Parse a requested or recorded mode id. Built-in ids also accept the
    /// labels older releases recorded, such as `manual` and `yolo`.
    pub fn parse(text: &str) -> Option<Self> {
        if let Some(m) = PermissionModel::from_label(text) {
            return Some(Self::Builtin(m));
        }
        let (b, m) = text.rsplit_once('/')?;
        if m.is_empty() || !b.contains('/') || b.starts_with('/') {
            return None;
        }
        Some(Self::Bundle {
            bundle: b.into(),
            mode: m.into(),
        })
    }
    /// A recorded mode; labels from older releases resolve to their canonical mode.
    pub fn from_recorded(text: &str) -> Self {
        Self::parse(text).unwrap_or(Self::Builtin(PermissionModel::Default))
    }
    pub fn as_wire(&self) -> String {
        match self {
            Self::Builtin(m) => m.as_str().into(),
            Self::Bundle { bundle, mode } => format!("{bundle}/{mode}"),
        }
    }
}
