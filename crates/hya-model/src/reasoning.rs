#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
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
        }
    }

    #[must_use]
    pub fn openai_label(self, _: &str) -> Option<&'static str> {
        match self {
            Self::Off => None,
            o => Some(o.as_str()),
        }
    }

    /// Next step in the downward reasoning effort fallback chain
    /// (`max -> xhigh -> high -> medium -> low`).
    #[must_use]
    pub const fn fallback_next(self) -> Option<Self> {
        match self {
            Self::Max => Some(Self::XHigh),
            Self::XHigh => Some(Self::High),
            Self::High => Some(Self::Medium),
            Self::Medium => Some(Self::Low),
            Self::Low | Self::Minimal | Self::Off => None,
        }
    }

    /// Resolve `self` against `supports`, walking `max -> xhigh -> high -> medium -> low`
    /// when `self` is unsupported.
    #[must_use]
    pub fn fallback_for(self, mut supports: impl FnMut(Self) -> bool) -> Option<Self> {
        if self == Self::Off {
            return Some(Self::Off);
        }
        let mut cur = Some(self);
        while let Some(e) = cur {
            if supports(e) {
                return Some(e);
            }
            cur = e.fallback_next();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::ReasoningEffort as E;

    #[test]
    fn openai_label_passes_every_active_effort_through_verbatim() {
        assert_eq!(E::Off.openai_label("gpt-5"), None);
        assert_eq!(E::Minimal.openai_label("gpt-5"), Some("minimal"));
        assert_eq!(E::Low.openai_label("gpt-5"), Some("low"));
        assert_eq!(E::Medium.openai_label("gpt-5"), Some("medium"));
        assert_eq!(E::High.openai_label("gpt-5"), Some("high"));
        assert_eq!(E::XHigh.openai_label("gpt-5"), Some("xhigh"));
        assert_eq!(E::Max.openai_label("gpt-5"), Some("max"));
        assert_eq!(E::Max.openai_label("deepseek-reasoner"), Some("max"));
    }

    #[test]
    fn fallback_chain_steps_strictly_down_from_max_to_low() {
        let mut chain = Vec::new();
        let mut cur = Some(E::Max);
        while let Some(e) = cur {
            chain.push(e);
            cur = e.fallback_next();
        }
        assert_eq!(chain, vec![E::Max, E::XHigh, E::High, E::Medium, E::Low]);
        assert_eq!(E::Minimal.fallback_next(), None);
        assert_eq!(E::Off.fallback_next(), None);

        assert_eq!(
            E::Max.fallback_for(|e| matches!(e, E::Low | E::Medium | E::High)),
            Some(E::High)
        );
        assert_eq!(
            E::Medium.fallback_for(|e| matches!(e, E::Low | E::High)),
            Some(E::Low)
        );
        assert_eq!(E::Max.fallback_for(|_| false), None);
        assert_eq!(E::Minimal.fallback_for(|e| e == E::Low), None);
        assert_eq!(E::Off.fallback_for(|_| false), Some(E::Off));
    }
}
