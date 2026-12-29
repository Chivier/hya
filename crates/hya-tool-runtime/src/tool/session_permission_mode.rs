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
        // Keep the published bundle ID in events and check installation as for
        // any other bundle mode. The short name is only an input alias.
        let text = match text {
            "Auto" | "auto" => "hya/auto-review/auto",
            other => other,
        };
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

#[cfg(test)]
mod tests {
    use super::SessionPermissionMode;

    #[test]
    fn auto_selects_the_installed_bundle_and_preserves_wire_ids() {
        let mode = SessionPermissionMode::from_recorded("auto");
        assert_eq!(mode, SessionPermissionMode::from_recorded("Auto"));
        assert_eq!(mode.as_wire(), "hya/auto-review/auto");
        assert_eq!(
            mode,
            SessionPermissionMode::from_recorded("hya/auto-review/auto")
        );
        assert_ne!(
            mode,
            SessionPermissionMode::from_recorded("other/plugin/auto")
        );
    }
}
