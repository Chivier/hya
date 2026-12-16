//! Tool hook declarations shared by bundle preparation, plugin loading and the host.

use serde::{
    Deserialize,
    de::value::{Error, StrDeserializer},
};

use super::effects::EffectClass;

/// Whether the host awaits a tool hook's outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookMode {
    /// Deliver telemetry asynchronously.
    Observe,
    /// Await the hook and apply its outcome.
    #[default]
    Intercept,
}

/// Compiled conjunction of tool name, effect, and metadata selectors.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HookMatcher {
    tools: Vec<String>,
    effect: Option<EffectClass>,
    notices: Option<bool>,
}

impl HookMatcher {
    /// Parse a name glob/set optionally joined with `effect == ...` or `notices == ...` using `&&`.
    pub fn parse(expression: &str, after: bool) -> Result<Self, &'static str> {
        let (mut m, mut has_tools) = (Self::default(), false);
        for clause in expression.split("&&").map(str::trim) {
            if let Some((key, value)) = clause.split_once("==") {
                match key.trim() {
                    "effect" if m.effect.is_none() => {
                        m.effect = Some(
                            EffectClass::deserialize(StrDeserializer::<Error>::new(value.trim()))
                                .map_err(|_| "unknown hook effect class")?,
                        );
                    }
                    "notices" if after && m.notices.is_none() => {
                        m.notices = Some(match value.trim() {
                            "true" => true,
                            "false" => false,
                            _ => return Err("notices must equal true or false"),
                        });
                    }
                    _ => return Err("unsupported or repeated hook matcher predicate"),
                }
            } else if !has_tools {
                has_tools = true;
                for tool in clause.split('|').map(str::trim) {
                    if tool.is_empty()
                        || !tool
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_-.*:/".contains(&b))
                    {
                        return Err("invalid tool name or glob in hook matcher");
                    }
                    m.tools.push(tool.to_owned());
                }
                m.tools.sort_unstable();
                m.tools.dedup();
                if m.tools.iter().any(|t| t == "*") {
                    m.tools.clear();
                }
            } else {
                return Err("hook matcher accepts one tool name set");
            }
        }
        Ok(m)
    }

    /// Test the selectors known before the body completes.
    pub fn matches_tool(&self, tool: &str, effect: Option<EffectClass>) -> bool {
        self.effect.is_none_or(|e| Some(e) == effect) && self.matches_name(tool)
    }
    /// Match the name independently of the call's effect.
    pub fn matches_name(&self, tool: &str) -> bool {
        self.tools.is_empty() || self.tools.iter().any(|p| glob_match(p, tool))
    }
    /// Whether before dispatch needs an effect classification.
    pub fn uses_effect(&self) -> bool {
        self.effect.is_some()
    }
    /// Whether dispatch needs the committed round's notice state.
    pub fn uses_notices(&self) -> bool {
        self.notices.is_some()
    }
    /// Test after-hook metadata.
    pub fn matches_notices(&self, notices: bool) -> bool {
        self.notices.is_none_or(|e| e == notices)
    }
}

/// `*` wildcard match (two-pointer, greedy backtrack).
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] == b'*' {
            (star, mark, pi) = (Some(pi), ti, pi + 1);
        } else if pi < p.len() && p[pi] == t[ti] {
            (pi, ti) = (pi + 1, ti + 1);
        } else if let Some(s) = star {
            (pi, mark, ti) = (s + 1, mark + 1, mark + 1);
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&b| b == b'*')
}
