#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
    Persistent,
}

impl ReasoningEffort {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" | "med" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::XHigh,
            "max" => Self::Max,
            "ultra" => Self::Ultra,
            "persistent" | "persist" | "presist" => Self::Persistent,
            _ => return None,
        })
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Persistent => "persistent",
        }
    }

    #[must_use]
    pub fn openai_label(self, _: &str) -> Option<&'static str> {
        match self {
            Self::Off | Self::Ultra | Self::Persistent => None,
            Self::XHigh | Self::Max => Some("xhigh"),
            o => Some(o.as_str()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReasoningEffort as E;

    #[test]
    fn parses_and_labels_ultra_and_persistent_aliases() {
        assert_eq!(E::parse("ultra"), Some(E::Ultra));
        assert_eq!(E::parse("persistent"), Some(E::Persistent));
        assert_eq!(E::parse("persist"), Some(E::Persistent));
        assert_eq!(E::parse("presist"), Some(E::Persistent));
        assert_eq!(E::Ultra.as_str(), "ultra");
        assert_eq!(E::Persistent.as_str(), "persistent");
        assert_eq!(E::Ultra.openai_label("gpt-6.2-sol"), None);
        assert_eq!(E::Persistent.openai_label("gpt-6.3-astra"), None);
    }
}
