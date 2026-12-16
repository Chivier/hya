use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, RwLock},
};

use futures::future::BoxFuture;
pub use hya_domain::domain::hook_matcher::glob_match;
pub use hya_domain::domain::tool_error::{Action, PermissionError, Resource};
use hya_domain::domain::{MessageId, PermissionRequestId, SessionId, ToolCallId};
use policy::{Subject, invocation_subjects};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use smallvec::SmallVec;
use tokio::sync::{Mutex, mpsc, oneshot};

#[doc(hidden)]
pub mod batch;
mod policy;
mod shell_ast;
pub use policy::{
    ParsedRule, PermissionPolicy, PermissionRuleError, PermissionRuleSpec, ProjectTrust,
    ProjectTrustStatus, format_rule_for_grant,
};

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
pub struct AskRequest {
    /// Requested duration for the pending approval, if one was supplied.
    pub expires_after: Option<std::time::Duration>,
    pub id: PermissionRequestId,
    pub session: Option<SessionId>,
    pub message_id: Option<MessageId>,
    pub call_id: Option<ToolCallId>,
    pub action: Action,
    pub resource: Resource,
    pub remember: RememberScope,
    pub reply: oneshot::Sender<Decision>,
}
/// The tool call a permission check belongs to, with its effective input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionToolCall {
    pub call_id: ToolCallId,
    pub tool: String,
    pub input: serde_json::Value,
}
#[derive(Clone)]
pub struct PermissionPlane {
    pub(crate) persistent: Arc<Mutex<PermissionRules>>,
    pub(crate) policy: Arc<RwLock<Arc<PolicyBackend>>>,
    policy_model: Option<PermissionModel>,
    pub(crate) permission_workdir: Option<PathBuf>,
    pub(crate) approved_resource: Option<(Arc<PolicyBackend>, Action, Resource)>,
    pub(crate) invoked_operation: Option<Action>,
    pub(crate) native_grants: Arc<Mutex<HashSet<ExactSubject>>>,
    pub(crate) scoped: Arc<Mutex<HashMap<GrantScope, PermissionRules>>>,
    grant_scope: Option<GrantScope>,
    session_root_scopes: Option<Arc<SessionRootScopes>>,
    pub(crate) asks: mpsc::UnboundedSender<AskRequest>,
    pub(crate) session: Option<SessionId>,
    pub(crate) message_id: Option<MessageId>,
    pub(crate) tool_call: Option<Arc<PermissionToolCall>>,
    own_call: bool,
    pub(crate) interceptor: Option<Arc<dyn PermissionInterceptor>>,
}

/// An intercept decision, or a deferral with an optional expiry.
pub type AskOutcome = (Option<Decision>, Option<std::time::Duration>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    AllowOnce,
    AllowAlways,
    Reject { feedback: Option<String> },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RememberScope {
    pub pattern: String,
    pub scope: Option<GrantScope>,
    pub session_root: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GrantScope {
    Project(String),
    Session(SessionId),
}
struct SessionRootScopes {
    additional: crate::tool::ProjectScope,
    base: crate::tool::ProjectScope,
}
pub(crate) enum PolicyBackend {
    Static(Arc<PermissionPolicy>),
    Snapshot(Arc<batch::CompiledPermissionSnapshot>),
    Live {
        current: batch::PolicyView,
        generation: u64,
        resources: SmallVec<[(Action, Resource); 2]>,
    },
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

impl RememberScope {
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

pub trait PermissionInterceptor: Send + Sync {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        None
    }
    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>>;
    /// Intercept or defer, optionally setting an expiry on a deferred request.
    fn intercept_with_expiry<'a>(
        &'a self,
        session: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, AskOutcome> {
        Box::pin(async move { (self.intercept(session, call, action, resource).await, None) })
    }
}

impl PolicyBackend {
    fn default_mode(&self) -> PermissionModel {
        match self {
            Self::Static(p) => p.default_mode(),
            Self::Snapshot(s) => s.mode,
            Self::Live { current, .. } => current().1.invocation_model(),
        }
    }
    fn invocation_decision(
        &self,
        m: PermissionModel,
        inv: &Invocation,
        wd: Option<&Path>,
    ) -> InvocationDecision {
        match self {
            Self::Static(p) => p.invocation_decision(m, inv, wd),
            Self::Snapshot(s) => s.invocation_decision(inv, wd),
            Self::Live { current, .. } => current().1.evaluate_invocation(inv),
        }
    }
    fn resource_rule(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        wd: Option<&Path>,
        terminal: bool,
    ) -> Option<Mode> {
        match self {
            Self::Static(p) => p.resource_rule(m, a, r, wd, terminal),
            Self::Snapshot(s) => Some(s.resource_decision(a, r, wd, terminal)),
            Self::Live {
                current,
                generation,
                resources,
            } => batch::live_resource_rule(current, *generation, resources, a, r, wd, terminal),
        }
    }
    fn resource_fallback(&self, m: PermissionModel, a: &Action, r: &Resource) -> Mode {
        match self {
            Self::Static(p) => p.resource_fallback(m, a, r),
            Self::Snapshot(_) => m.fallback(
                matches!(a, Action::Read | Action::Grep | Action::Glob),
                *a == Action::Edit || a.as_str() == "write",
            ),
            Self::Live { current, .. } => {
                let (_, pl) = current();
                let b = pl.current_policy();
                b.resource_fallback(pl.active_model(&b), a, r)
            }
        }
    }
    fn combined_resource(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        inv: Option<&Invocation>,
        wd: Option<&Path>,
    ) -> Mode {
        match self {
            Self::Static(p) => p.combined_resource(m, a, r, inv, wd),
            Self::Snapshot(s) => s.combined_resource(a, r, inv, wd),
            Self::Live { current, .. } => batch::live_combined_resource(current, a, r, inv, wd),
        }
    }
    fn deny_reason(&self, m: PermissionModel, subjects: &[Subject]) -> Option<String> {
        match self {
            Self::Static(p) => p.deny_reason(m, subjects),
            Self::Snapshot(s) => s.deny_reason(subjects),
            Self::Live { current, .. } => {
                let (_, plane) = current();
                let policy = plane.current_policy();
                policy.deny_reason(plane.active_model(&policy), subjects)
            }
        }
    }
    fn semantic_spec_json(&self) -> Option<Vec<u8>> {
        match self {
            Self::Static(p) => serde_json::to_vec(&p.spec).ok(),
            Self::Snapshot(s) => serde_json::to_vec(&s.policy.spec).ok(),
            Self::Live { current, .. } => current().1.current_policy().semantic_spec_json(),
        }
    }
    fn additional_directories(&self) -> &[PathBuf] {
        match self {
            Self::Static(p) => &p.additional_directories,
            Self::Snapshot(s) => &s.external_dirs,
            Self::Live { .. } => &[],
        }
    }
}

struct ChainInterceptor(
    Arc<dyn PermissionInterceptor>,
    Arc<dyn PermissionInterceptor>,
);
impl PermissionInterceptor for ChainInterceptor {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut b = b"hya.permission.interceptor-chain/v1".to_vec();
        append_bytes(&mut b, &self.0.semantic_identity_v1()?)?;
        append_bytes(&mut b, &self.1.semantic_identity_v1()?)?;
        Some(Sha256::digest(b).into())
    }
    fn intercept<'a>(
        &'a self,
        s: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            match self.0.intercept(s, c, a.clone(), r).await {
                Some(d) => Some(d),
                None => self.1.intercept(s, c, a, r).await,
            }
        })
    }
    fn intercept_with_expiry<'a>(
        &'a self,
        s: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, AskOutcome> {
        Box::pin(async move {
            let (decision, first) = self.0.intercept_with_expiry(s, c, a.clone(), r).await;
            if decision.is_some() {
                return (decision, None);
            }
            let (decision, second) = self.1.intercept_with_expiry(s, c, a, r).await;
            let expires_after = first
                .into_iter()
                .chain(second)
                .filter(|duration| !duration.is_zero())
                .min();
            (decision, expires_after)
        })
    }
}

impl PermissionPlane {
    pub fn new(policy: PermissionPolicy) -> (Self, mpsc::UnboundedReceiver<AskRequest>) {
        let (asks, rx) = mpsc::unbounded_channel();
        let plane = Self {
            persistent: Arc::default(),
            policy: Arc::new(RwLock::new(Arc::new(PolicyBackend::Static(Arc::new(
                policy,
            ))))),
            policy_model: None,
            permission_workdir: None,
            approved_resource: None,
            invoked_operation: None,
            native_grants: Arc::default(),
            scoped: Arc::default(),
            grant_scope: None,
            session_root_scopes: None,
            asks,
            session: None,
            message_id: None,
            tool_call: None,
            own_call: false,
            interceptor: None,
        };
        (plane, rx)
    }
    clone_setters! {
        pub(crate) fn with_backend(b: Arc<PolicyBackend>) { policy = Arc::new(RwLock::new(b)); policy_model = None; approved_resource = None; invoked_operation = None; }
        pub fn with_permission_workdir(wd: PathBuf) { permission_workdir = Some(wd); }
        pub fn for_session(s: SessionId) { session = Some(s); }
        pub fn with_grant_scope(s: GrantScope) { grant_scope = Some(s); }
        pub fn approving_own_call() { own_call = true; }
        pub fn for_tool_call(m: MessageId, c: Arc<PermissionToolCall>) { message_id = Some(m); tool_call = Some(c); }
    }
    getters! {
        pub(crate) fn current_policy -> Arc<PolicyBackend>: |s| s.policy.read().unwrap_or_else(PoisonError::into_inner).clone();
        pub fn invocation_model -> PermissionModel: |s| s.active_model(&s.current_policy());
        pub fn grant_scope -> Option<GrantScope>: |s| s.grant_scope.clone().or_else(|| s.session.map(GrantScope::Session));
    }
    /// Set the paths for which approvals belong only to the current session.
    pub fn with_session_root_scopes(
        mut self,
        workdir: &Path,
        base: &[PathBuf],
        additional: &[PathBuf],
    ) -> Self {
        self.session_root_scopes = (!additional.is_empty()).then(|| {
            Arc::new(SessionRootScopes {
                additional: crate::tool::ProjectScope::new(workdir, additional),
                base: crate::tool::ProjectScope::new(workdir, base),
            })
        });
        self
    }
    pub fn is_session_root_path(&self, path: &Path) -> bool {
        self.session.is_some()
            && self.session_root_scopes.as_ref().is_some_and(|scopes| {
                scopes.additional.contains(path) && !scopes.base.contains(path)
            })
    }
    fn remember_scope(&self, resource: &Resource, resolved: Option<&Path>) -> RememberScope {
        let session_root = resolved.map_or_else(
            || match resource {
                Resource::Path(path) if !path.contains("://") => {
                    self.is_session_root_path(Path::new(path))
                }
                _ => false,
            },
            |path| self.is_session_root_path(path),
        );
        let scope = if session_root {
            self.session.map(GrantScope::Session)
        } else {
            self.grant_scope()
        };
        RememberScope {
            pattern: resource.pattern(),
            scope,
            session_root,
        }
    }
    pub fn with_policy(&self, policy: PermissionPolicy) -> Self {
        self.with_backend(Arc::new(PolicyBackend::Static(Arc::new(policy))))
    }
    pub fn replace_policy(&self, policy: PermissionPolicy) {
        *self.policy.write().unwrap_or_else(PoisonError::into_inner) =
            Arc::new(PolicyBackend::Static(Arc::new(policy)));
    }
    pub(crate) fn active_model(&self, b: &PolicyBackend) -> PermissionModel {
        self.policy_model.unwrap_or_else(|| b.default_mode())
    }
    pub fn evaluate_invocation(&self, inv: &Invocation) -> InvocationDecision {
        let p = self.current_policy();
        p.invocation_decision(
            self.active_model(&p),
            inv,
            self.permission_workdir.as_deref(),
        )
    }
    pub fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let mut b = b"hya.permission.semantic-identity/v2".to_vec();
        let p = self.current_policy();
        append_bytes(&mut b, &p.semantic_spec_json()?)?;
        b.push(self.active_model(&p) as u8);
        let dirs = p.additional_directories();
        append_count(&mut b, dirs.len())?;
        for d in dirs {
            append_bytes(&mut b, d.as_os_str().as_encoded_bytes())?;
        }
        append_bytes(
            &mut b,
            self.permission_workdir
                .as_deref()
                .map_or(b"", |d| d.as_os_str().as_encoded_bytes()),
        )?;
        match self.interceptor.as_deref() {
            None => b.push(0),
            Some(i) => {
                b.push(1);
                append_bytes(&mut b, &i.semantic_identity_v1()?)?;
            }
        }
        Some(Sha256::digest(b).into())
    }
    pub fn with_interceptor(mut self, i: Arc<dyn PermissionInterceptor>) -> Self {
        self.interceptor = Some(i);
        self
    }
    pub fn prepend_interceptor(mut self, first: Arc<dyn PermissionInterceptor>) -> Self {
        self.interceptor = Some(self.interceptor.take().map_or(first.clone(), |next| {
            Arc::new(ChainInterceptor(first, next))
        }));
        self
    }
    pub fn append_interceptor(mut self, next: Arc<dyn PermissionInterceptor>) -> Self {
        self.interceptor = Some(self.interceptor.take().map_or(next.clone(), |first| {
            Arc::new(ChainInterceptor(first, next))
        }));
        self
    }
    pub fn with_invocation_model(&self, model: PermissionModel) -> Self {
        let mut p = self.clone();
        p.policy_model = Some(model);
        p
    }
    pub async fn grant_scoped(&self, scope: GrantScope, action: Action, pattern: &str) {
        push_allow(
            &mut self.scoped.lock().await.entry(scope).or_default().rules,
            action,
            pattern,
        );
    }
    pub async fn revoke_scoped(&self, scope: &GrantScope, action: Action, pattern: &str) {
        let mut sc = self.scoped.lock().await;
        if let Some(r) = sc.get_mut(scope) {
            remove_allow(&mut r.rules, &action, pattern);
            if r.rules.is_empty() {
                sc.remove(scope);
            }
        }
    }
    pub(crate) fn approves_own(&self, a: &Action) -> bool {
        self.own_call && matches!(a, Action::Bash | Action::Tool)
    }
    pub async fn authorize(&self, inv: &Invocation) -> Result<Self, PermissionError> {
        let policy = self.current_policy();
        let (m, (a, r)) = (self.active_model(&policy), inv.permission());
        let d = policy.invocation_decision(m, inv, self.permission_workdir.as_deref());
        let reason = if d.mode == Mode::Deny {
            policy.deny_reason(
                m,
                &invocation_subjects(inv, self.permission_workdir.as_deref()),
            )
        } else {
            None
        };
        self.enforce_policy_decision(m, d.mode, a.clone(), r.clone(), reason)
            .await?;
        let mut p = self.clone();
        p.invoked_operation = inv.operation();
        p.approved_resource = Some((policy, a, r));
        Ok(p)
    }
    pub async fn grant_saved(&self, a: Action, pat: &str) {
        match saved_subject(&a, pat) {
            Some(s) => {
                self.native_grants.lock().await.insert(s);
            }
            None => push_allow(&mut self.persistent.lock().await.rules, a, pat),
        }
    }
    pub async fn revoke_saved(&self, a: Action, pat: &str) {
        match saved_subject(&a, pat) {
            Some(s) => {
                self.native_grants.lock().await.remove(&s);
            }
            None => remove_allow(&mut self.persistent.lock().await.rules, &a, pat),
        }
    }
    pub(crate) async fn enforce_policy_decision(
        &self,
        m: PermissionModel,
        mode: Mode,
        a: Action,
        r: Resource,
        reason: Option<String>,
    ) -> Result<(), PermissionError> {
        match mode {
            Mode::Allow => Ok(()),
            Mode::Deny => Err(denied_with_reason(a, r, reason)),
            Mode::Ask if self.approves_own(&a) && m != PermissionModel::DontAsk => Ok(()),
            Mode::Ask => {
                let rem = self.remember_scope(&r, None);
                self.intercept_or_ask(a, r, rem).await
            }
        }
    }
    pub(crate) fn call_id(&self) -> Option<ToolCallId> {
        self.tool_call.as_ref().map(|c| c.call_id)
    }
    async fn intercept_check(&self, action: Action, resource: &Resource) -> AskOutcome {
        match &self.interceptor {
            Some(i) => {
                i.intercept_with_expiry(self.session, self.tool_call.as_ref(), action, resource)
                    .await
            }
            None => (None, None),
        }
    }
    async fn intercept_or_ask(
        &self,
        a: Action,
        r: Resource,
        rem: RememberScope,
    ) -> Result<(), PermissionError> {
        let (decision, expires_after) = self.intercept_check(a.clone(), &r).await;
        if let Some(d) = decision {
            return self.apply_decision(a, r, d);
        }
        let (reply, rx) = oneshot::channel();
        let req = AskRequest {
            id: PermissionRequestId::new(),
            session: self.session,
            message_id: self.message_id,
            call_id: self.call_id(),
            action: a.clone(),
            resource: r.clone(),
            remember: rem,
            expires_after,
            reply,
        };
        self.asks
            .send(req)
            .map_err(|_| PermissionError::Unavailable)?;
        let d = rx.await.map_err(|_| PermissionError::Unavailable)?;
        self.apply_decision(a, r, d)
    }
    pub(crate) fn resource_mode_with_policy(
        &self,
        policy: &Arc<PolicyBackend>,
        a: &Action,
        r: &Resource,
        check_own: bool,
        terminal: bool,
    ) -> Mode {
        let (m, wd) = (
            self.active_model(policy),
            self.permission_workdir.as_deref(),
        );
        let app = self.approved_resource.as_ref().is_some_and(|(ap, aa, ar)| {
            Arc::ptr_eq(ap, policy) && aa == a && same_resource(ar, r, wd)
        });
        let own = check_own && self.approves_own(a) && m != PermissionModel::DontAsk;
        match policy.resource_rule(m, a, r, wd, terminal) {
            Some(Mode::Ask) if app || own => Mode::Allow,
            Some(mode) => mode,
            None if app || own => Mode::Allow,
            None => policy.resource_fallback(m, a, r),
        }
    }
    fn resource_action(&self, a: Action) -> Action {
        if a == Action::Edit
            && self
                .invoked_operation
                .as_ref()
                .is_some_and(|x| x.as_str() == "write")
        {
            Action::custom("write")
        } else {
            a
        }
    }
    fn resource_mode(&self, a: &Action, r: &Resource) -> Mode {
        self.resource_mode_with_policy(&self.current_policy(), a, r, true, false)
    }
    pub async fn is_resource_allowed(&self, a: Action, r: &Resource) -> bool {
        self.resource_mode(&self.resource_action(a), r) == Mode::Allow
    }
    pub async fn assert(&self, a: Action, r: Resource) -> Result<(), PermissionError> {
        let a = self.resource_action(a);
        self.assert_with(a, r, false).await
    }
    /// Checks text typed into a job's terminal like a Bash command, except
    /// that prefix allow rules do not approve it (`Invocation::terminal_input`).
    pub async fn assert_terminal_input(&self, text: String) -> Result<(), PermissionError> {
        self.assert_with(Action::Bash, Resource::Command(text), true)
            .await
    }
    async fn assert_with(
        &self,
        a: Action,
        r: Resource,
        terminal: bool,
    ) -> Result<(), PermissionError> {
        let p = self.current_policy();
        let mode = self.resource_mode_with_policy(&p, &a, &r, true, terminal);
        let m = self.active_model(&p);
        let reason = if mode == Mode::Deny {
            p.deny_reason(
                m,
                &[Subject::new(
                    a.clone(),
                    &r,
                    self.permission_workdir.as_deref(),
                )],
            )
        } else {
            None
        };
        self.enforce_policy_decision(m, mode, a, r, reason).await
    }
    pub async fn check_non_interactive(
        &self,
        a: Action,
        r: &Resource,
        inv: Option<&Invocation>,
    ) -> Result<(), PermissionError> {
        let p = self.current_policy();
        let m = self.active_model(&p);
        let wd = self.permission_workdir.as_deref();
        match p.combined_resource(m, &a, r, inv, wd) {
            Mode::Allow => Ok(()),
            Mode::Ask => Err(denied(a, r.clone(), None)),
            Mode::Deny => {
                let mut subjects = vec![Subject::new(a.clone(), r, wd)];
                if let Some(inv) = inv {
                    subjects.extend(invocation_subjects(inv, wd));
                }
                Err(denied_with_reason(
                    a,
                    r.clone(),
                    p.deny_reason(m, &subjects),
                ))
            }
        }
    }
    /// Apply a prompt answer to this call. Remembered approvals are persisted
    /// by the interaction plane, not here.
    pub(crate) fn apply_decision(
        &self,
        a: Action,
        r: Resource,
        d: Decision,
    ) -> Result<(), PermissionError> {
        match d {
            Decision::AllowOnce | Decision::AllowAlways => Ok(()),
            Decision::Reject { feedback } => Err(denied(a, r, feedback)),
        }
    }
}

pub(crate) fn same_resource(a: &Resource, b: &Resource, wd: Option<&Path>) -> bool {
    a == b
        || matches!((a, b, wd), (Resource::Path(x), Resource::Path(y), Some(w)) if crate::tool::path::resolve_file(w, x) == crate::tool::path::resolve_file(w, y))
}
pub fn denied(action: Action, resource: Resource, feedback: Option<String>) -> PermissionError {
    PermissionError::Denied {
        action,
        resource,
        reason: None,
        feedback,
    }
}
fn denied_with_reason(
    action: Action,
    resource: Resource,
    reason: Option<String>,
) -> PermissionError {
    PermissionError::Denied {
        action,
        resource,
        reason,
        feedback: None,
    }
}
fn push_allow(rules: &mut Vec<Rule>, a: Action, pat: &str) {
    if !rules
        .iter()
        .any(|r| r.action == a && r.resource_pattern == pat && r.mode == Mode::Allow)
    {
        rules.push(Rule::new(a, pat, Mode::Allow));
    }
}
fn remove_allow(rules: &mut Vec<Rule>, a: &Action, pat: &str) {
    rules.retain(|r| !(r.action == *a && r.resource_pattern == pat && r.mode == Mode::Allow));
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
fn append_count(b: &mut Vec<u8>, n: usize) -> Option<()> {
    b.extend_from_slice(&u64::try_from(n).ok()?.to_be_bytes());
    Some(())
}
fn append_bytes(b: &mut Vec<u8>, v: &[u8]) -> Option<()> {
    append_count(b, v.len())?;
    b.extend_from_slice(v);
    Some(())
}
