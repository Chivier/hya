use crate::engine::hooks::{HookChain, NativePermissionApproveInput};
use crate::tool::{
    Action, Decision, PermissionInterceptor, PermissionModel, PermissionPlane, PermissionToolCall,
    Resource,
};
use futures::future::BoxFuture;
use hya_domain::domain::{AgentName, SessionId};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub(crate) const BUILTIN_SOURCE: &str = "builtin";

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

macro_rules! mode_dto {
    ($(pub struct $n:ident { $(pub $f:ident: $t:ty),* $(,)? })*) => {
        $(#[derive(Clone, Debug, PartialEq, Eq)] pub struct $n { $(pub $f: $t),* })*
    };
}
mode_dto! {
    pub struct RuntimePermissionMode { pub id: String, pub title: String, pub description: String }
    pub struct PublishedPermissionMode { pub id: String, pub title: String, pub description: String, pub source: String }
}

pub fn builtin_permission_modes() -> Vec<PublishedPermissionMode> {
    PermissionModel::ALL
        .into_iter()
        .map(|m| {
            let (title, description) = match m {
                PermissionModel::Default => (
                    "Default",
                    "Allow workspace reads and ask for other actions.",
                ),
                PermissionModel::AcceptEdits => {
                    ("Accept edits", "Allow workspace reads, edits, and writes.")
                }
                PermissionModel::Plan => (
                    "Plan",
                    "Allow read-only analysis and require approval for mutations.",
                ),
                PermissionModel::DontAsk => ("Don't ask", "Reject actions that require prompting."),
                PermissionModel::Bypass => (
                    "Bypass",
                    "Skip permission prompts. Policy controls explicit denials.",
                ),
            };
            PublishedPermissionMode {
                id: m.as_str().into(),
                title: title.into(),
                description: description.into(),
                source: BUILTIN_SOURCE.into(),
            }
        })
        .collect()
}

/// The built-in model a session runs on. A bundle mode keeps the process
/// model, except that `bypass` drops to `default` so actions that need
/// approval still reach the bundle approver.
pub(crate) fn effective_model(
    process: PermissionModel,
    mode: Option<&SessionPermissionMode>,
) -> PermissionModel {
    match mode {
        Some(SessionPermissionMode::Builtin(m)) => *m,
        Some(SessionPermissionMode::Bundle { .. }) if process == PermissionModel::Bypass => {
            PermissionModel::Default
        }
        Some(SessionPermissionMode::Bundle { .. }) | None => process,
    }
}

/// Apply a session mode to a process plane.
pub(crate) fn derive_plane(
    process: &PermissionPlane,
    mode: &SessionPermissionMode,
    approver: Option<Arc<dyn PermissionInterceptor>>,
) -> PermissionPlane {
    let p = process.with_invocation_model(effective_model(process.invocation_model(), Some(mode)));
    approver.map_or(p.clone(), |a| p.append_interceptor(a))
}

pub(crate) struct ModeApprover {
    hooks: Arc<HookChain>,
    root: SessionId,
    agent: Option<AgentName>,
    bundle: String,
    mode: String,
}
impl ModeApprover {
    pub(crate) fn new(
        hooks: Arc<HookChain>,
        root: SessionId,
        agent: Option<AgentName>,
        bundle: String,
        mode: String,
    ) -> Self {
        Self {
            hooks,
            root,
            agent,
            bundle,
            mode,
        }
    }
}
impl PermissionInterceptor for ModeApprover {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut bytes = b"hya.permission.mode-approver/v1".to_vec();
        for part in [self.bundle.as_bytes(), self.mode.as_bytes()] {
            bytes.extend_from_slice(&u64::try_from(part.len()).ok()?.to_be_bytes());
            bytes.extend_from_slice(part);
        }
        Some(Sha256::digest(bytes).into())
    }
    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            self.hooks
                .permission_approve(NativePermissionApproveInput {
                    session: session.unwrap_or(self.root),
                    root_session: self.root,
                    agent: self.agent.clone(),
                    mode: self.mode.clone(),
                    action,
                    resource: resource.clone(),
                    tool_call: call.cloned(),
                })
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{Invocation, Mode, PermissionPolicy, PermissionRuleSpec};

    #[test]
    fn session_modes_are_the_five_builtins_or_bundle_modes() {
        let ids: Vec<_> = builtin_permission_modes()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            ["default", "accept_edits", "plan", "dont_ask", "bypass"]
        );
        for (label, m) in [
            ("manual", PermissionModel::Default),
            ("yolo", PermissionModel::Bypass),
            ("bypass", PermissionModel::Bypass),
            ("accept_edits", PermissionModel::AcceptEdits),
        ] {
            let parsed = SessionPermissionMode::parse(label);
            assert_eq!(parsed, Some(SessionPermissionMode::Builtin(m)), "{label}");
            assert_eq!(parsed.map(|p| p.as_wire()).as_deref(), Some(m.as_str()));
        }
        let b = SessionPermissionMode::parse("acme/approver/careful");
        assert_eq!(
            b,
            Some(SessionPermissionMode::Bundle {
                bundle: "acme/approver".into(),
                mode: "careful".into()
            })
        );
        assert_eq!(
            b.map(|m| m.as_wire()).as_deref(),
            Some("acme/approver/careful")
        );
        for bad in [
            "",
            "strict",
            "allow",
            "careful",
            "acme/",
            "acme/approver/",
            "/x/y",
        ] {
            assert_eq!(SessionPermissionMode::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn derived_modes_follow_the_session_and_bypass_honors_denies() {
        let (base, _) = PermissionPlane::new(PermissionPolicy::default());
        let bypass = base.with_invocation_model(PermissionModel::Bypass);
        for m in PermissionModel::ALL {
            let mode = SessionPermissionMode::Builtin(m);
            assert_eq!(derive_plane(&bypass, &mode, None).invocation_model(), m);
        }
        let bundle = SessionPermissionMode::parse("acme/approver/careful")
            .unwrap_or_else(|| unreachable!("valid bundle mode"));
        assert_eq!(
            derive_plane(&bypass, &bundle, None).invocation_model(),
            PermissionModel::Default
        );
        let plan = base.with_invocation_model(PermissionModel::Plan);
        assert_eq!(
            derive_plane(&plan, &bundle, None).invocation_model(),
            PermissionModel::Plan
        );
        for (ignore_deny, expected_rm) in [(false, Mode::Deny), (true, Mode::Allow)] {
            let policy = PermissionPolicy::compile(PermissionRuleSpec {
                bypass_ignores_deny: ignore_deny,
                deny: vec!["Bash(rm -rf *)".into()],
                ..Default::default()
            })
            .unwrap_or_else(|e| panic!("compile policy: {e}"));
            let p = derive_plane(
                &base.with_policy(policy),
                &SessionPermissionMode::Builtin(PermissionModel::Bypass),
                None,
            );
            assert_eq!(p.invocation_model(), PermissionModel::Bypass);
            assert_eq!(
                p.evaluate_invocation(&Invocation::command("bash", "rm -rf /"))
                    .mode,
                expected_rm
            );
            assert_eq!(
                p.evaluate_invocation(&Invocation::command("bash", "git status"))
                    .mode,
                Mode::Allow
            );
        }
    }
}
