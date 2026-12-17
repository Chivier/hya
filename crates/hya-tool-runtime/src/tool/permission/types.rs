//! Permission vocabulary and grant matching independent of policy evaluation.
use super::{Action, Resource, glob_match};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermission {
    ReadOnly,
    Task,
    Tool,
    Command,
    Mcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Allow = 0,
    Ask = 1,
    Deny = 2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum PermissionModel {
    #[default]
    #[serde(alias = "manual")]
    Default = 1,
    #[serde(alias = "acceptEdits", alias = "auto_edits")]
    AcceptEdits = 4,
    Plan = 5,
    #[serde(alias = "dontAsk")]
    DontAsk = 6,
    #[serde(alias = "bypassPermissions", alias = "yolo", alias = "danger")]
    Bypass = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionTarget {
    Tool,
    Mcp,
    Command,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExactSubject {
    pub target: PermissionTarget,
    pub value: String,
}
#[derive(Clone, Debug)]
pub struct Invocation {
    pub(crate) subjects: Vec<ExactSubject>,
    pub(crate) primary: ExactSubject,
    pub(crate) fallback: Mode,
    pub(crate) resource: Option<(Action, Resource)>,
    /// Text typed into a job's terminal rather than run by `bash -c`.
    pub(crate) terminal: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationDecision {
    pub mode: Mode,
    pub subject: ExactSubject,
}
#[derive(Clone, Debug)]
pub struct Rule {
    pub action: Action,
    pub resource_pattern: String,
    pub mode: Mode,
}
#[derive(Clone, Debug, Default)]
pub struct PermissionRules {
    pub rules: Vec<Rule>,
}
impl PermissionModel {
    /// The five built-in modes, in the order clients cycle through them.
    pub const ALL: [Self; 5] = [
        Self::Default,
        Self::AcceptEdits,
        Self::Plan,
        Self::DontAsk,
        Self::Bypass,
    ];
    /// Parse a canonical id or one of its accepted aliases (`manual`, `yolo`,
    /// `danger`, and the Claude Code spellings).
    pub fn from_label(l: &str) -> Option<Self> {
        Some(match l {
            "default" | "manual" => Self::Default,
            "accept_edits" | "acceptEdits" | "auto_edits" => Self::AcceptEdits,
            "plan" => Self::Plan,
            "dont_ask" | "dontAsk" => Self::DontAsk,
            "bypass" | "bypassPermissions" | "yolo" | "danger" => Self::Bypass,
            _ => return None,
        })
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AcceptEdits => "accept_edits",
            Self::Plan => "plan",
            Self::DontAsk => "dont_ask",
            Self::Bypass => "bypass",
        }
    }
    /// How an action that would prompt resolves in this mode.
    pub(crate) fn resolve_ask(self) -> Mode {
        match self {
            Self::Bypass => Mode::Allow,
            Self::DontAsk => Mode::Deny,
            Self::Default | Self::AcceptEdits | Self::Plan => Mode::Ask,
        }
    }
    /// Decision for an action no explicit rule matched.
    pub(crate) fn fallback(self, read_only: bool, file_edit: bool) -> Mode {
        if read_only || (self == Self::AcceptEdits && file_edit) {
            Mode::Allow
        } else {
            self.resolve_ask()
        }
    }
}

impl ExactSubject {
    pub fn new(target: PermissionTarget, value: impl Into<String>) -> Self {
        Self {
            target,
            value: value.into(),
        }
    }
    pub(crate) fn permission(&self) -> (Action, Resource) {
        match self.target {
            PermissionTarget::Tool => (Action::Tool, Resource::Tool(self.value.clone())),
            PermissionTarget::Mcp => (Action::Mcp, Resource::Command(self.value.clone())),
            PermissionTarget::Command => (Action::Bash, Resource::Command(self.value.clone())),
        }
    }
}

impl Invocation {
    pub fn tool(name: impl Into<String>, fallback: Mode) -> Self {
        let primary = ExactSubject::new(PermissionTarget::Tool, name);
        Self {
            subjects: vec![primary.clone()],
            primary,
            fallback,
            resource: None,
            terminal: false,
        }
    }
    pub fn mcp(name: impl Into<String>) -> Self {
        let primary = ExactSubject::new(PermissionTarget::Mcp, name);
        Self {
            subjects: vec![primary.clone()],
            primary,
            fallback: Mode::Ask,
            resource: None,
            terminal: false,
        }
    }
    pub fn command(tool: impl Into<String>, cmd: impl Into<String>) -> Self {
        let primary = ExactSubject::new(PermissionTarget::Command, cmd);
        Self {
            subjects: vec![
                ExactSubject::new(PermissionTarget::Tool, tool),
                primary.clone(),
            ],
            primary,
            fallback: Mode::Ask,
            resource: None,
            terminal: false,
        }
    }
    /// Text typed into a job's terminal. An interactive shell reads it with
    /// line editing and history expansion, so prefix allow rules, which vouch
    /// for `bash -c` commands, do not apply; deny rules and exact allow rules do.
    pub fn terminal_input(tool: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            terminal: true,
            ..Self::command(tool, text)
        }
    }
    pub fn with_resource(mut self, a: Action, r: Resource) -> Self {
        self.resource = Some((a, r));
        self
    }
    pub(crate) fn permission(&self) -> (Action, Resource) {
        self.resource
            .clone()
            .unwrap_or_else(|| self.primary.permission())
    }
    pub(crate) fn operation(&self) -> Option<Action> {
        if let Some((a, _)) = &self.resource {
            return Some(a.clone());
        }
        if self.primary.target != PermissionTarget::Tool {
            return Some(self.primary.permission().0);
        }
        Some(match self.primary.value.as_str() {
            "bash" => Action::Bash,
            "read" => Action::Read,
            "grep" => Action::Grep,
            "edit" => Action::Edit,
            "write" => Action::custom("write"),
            "skill" => Action::Skill,
            "webfetch" => Action::WebFetch,
            "websearch" => Action::WebSearch,
            _ => return None,
        })
    }
}

impl Rule {
    pub fn new(action: Action, resource_pattern: impl Into<String>, mode: Mode) -> Self {
        Self {
            action,
            resource_pattern: resource_pattern.into(),
            mode,
        }
    }
}

impl PermissionRules {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }
    pub(crate) fn matching_grant(&self, a: &Action, r: &Resource) -> Option<&Rule> {
        let t = r.pattern();
        self.rules.iter().find(|x| {
            &x.action == a
                && x.mode == Mode::Allow
                && if *a == Action::ExternalDirectory {
                    external_directory_grant_matches(&x.resource_pattern, &t)
                } else {
                    glob_match(&x.resource_pattern, &t)
                }
        })
    }
}

pub fn external_directory_grant_matches(p: &str, t: &str) -> bool {
    p == "*" || grant_directory(p) == grant_directory(t)
}
pub(crate) fn grant_directory(p: &str) -> &str {
    match p.strip_suffix("/*") {
        Some("") => "/",
        Some(d) => d,
        None => p,
    }
}

pub(crate) fn saved_subject(a: &Action, pat: &str) -> Option<ExactSubject> {
    if pat == "*" {
        return None;
    }
    let t = match a {
        Action::Tool => PermissionTarget::Tool,
        Action::Mcp => PermissionTarget::Mcp,
        Action::Bash => PermissionTarget::Command,
        _ => return None,
    };
    Some(ExactSubject::new(t, pat))
}
