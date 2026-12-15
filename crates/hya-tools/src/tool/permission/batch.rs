use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    future::{Future, poll_fn},
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
};

use hya_native_v3_wire::domain::{PermissionRequestId, ToolCallId};
use smallvec::SmallVec;
use tokio::sync::oneshot;

pub use crate::tool::effects::EffectClass;
use crate::tool::{
    ToolPermission,
    permission::{
        Action, AskRequest, Decision, ExactSubject, GrantScope, Invocation, InvocationDecision,
        Mode, PermissionError, PermissionModel, PermissionPlane, PermissionPolicy, PermissionRules,
        PolicyBackend, ProjectTrust, Resource, Rule, denied, denied_with_reason, grant_directory,
        policy::{
            ParsedRule, PathResolver, Pattern, Subject, Target, is_file_action, resolve_once,
            resolved_invocation_subjects,
        },
        same_resource, saved_subject,
    },
    project_scope::{ProjectScope, Unresolved, resolve_path},
};

pub(crate) type PolicyView = Arc<dyn Fn() -> (u64, PermissionPlane) + Send + Sync>;
type BatchView = Arc<dyn Fn() -> (Arc<dyn BatchSnapshot>, PermissionPlane) + Send + Sync>;
type ScanView = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;
type Canonicalize = dyn Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync;
type EffectiveMode =
    dyn Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>) + Send + Sync;
type CachedPolicy = (Arc<PolicyBackend>, u64, Arc<CompiledPermissionSnapshot>);

fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct GrantId(pub u64);
#[derive(Clone)]
pub struct CallApproval(SmallVec<[Check; 2]>);
#[derive(Default)]
pub struct CallConsent(SmallVec<[Check; 2]>);
pub struct ParkedApproval(Vec<(Vec<Check>, oneshot::Receiver<Decision>, Arc<AtomicBool>)>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalScope {
    Call,
    Step,
    Turn,
    Session,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchMode {
    Key,
    ExactDirectory,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct ApprovalGroupKey {
    pub tool: String,
    pub pattern: String,
    pub(crate) effect: EffectClass,
    pub(crate) shell_prefix: bool,
    pub(crate) operation: Option<String>,
    pub(crate) directory: Option<OsString>,
}
#[derive(Clone, Debug)]
pub struct ScopedGrant {
    pub tool_or_effect: String,
    pub pattern: String,
    pub match_mode: MatchMode,
    pub scope: ApprovalScope,
    pub remaining_budget: Option<u32>,
    pub issued_at_generation: u64,
    key: ApprovalGroupKey,
}
pub struct GroupedAsk {
    pub key: ApprovalGroupKey,
    pub request: AskRequest,
    direct: Arc<AtomicBool>,
}
pub struct BatchInvocation<'a> {
    pub call: ToolCallId,
    pub invocation: &'a Invocation,
    pub tool: &'a str,
    pub permission: ToolPermission,
    pub own_call: bool,
    pub input: Option<&'a serde_json::Value>,
}
#[derive(Clone)]
struct Check {
    action: Action,
    resource: Resource,
    mode: Mode,
    resolved_path: Option<PathBuf>,
    key: Option<ApprovalGroupKey>,
    grant: Option<GrantId>,
    rules: SmallVec<[(String, Arc<str>); 1]>,
    deny_reason: Option<Arc<str>>,
}
struct ResolvedSubject {
    subjects: Vec<Subject>,
    action: Action,
    resource: Resource,
    exact: Option<ExactSubject>,
    read_only: bool,
    file_edit: bool,
    own_call: bool,
}
#[derive(Default)]
struct SavedGrants {
    exact: HashSet<ExactSubject>,
    global: PermissionRules,
    scoped: PermissionRules,
    session: PermissionRules,
    selectors: [PermissionRules; 4],
}
pub(crate) struct CompiledPermissionSnapshot {
    pub(crate) generation: u64,
    pub(crate) mode: PermissionModel,
    bypass_ignores_deny: bool,
    trust: ProjectTrust,
    pub(crate) policy: Arc<PermissionPolicy>,
    canonicalize: Arc<Canonicalize>,
    scope: Arc<ProjectScope>,
    pub(crate) external_dirs: Arc<[PathBuf]>,
    saved: Arc<SavedGrants>,
}
struct SessionPolicy {
    source: PermissionPlane,
    mode: Box<EffectiveMode>,
    state: Mutex<Option<CachedPolicy>>,
    scope: Arc<ProjectScope>,
    attachments: Vec<PathBuf>,
    canonicalize: Arc<Canonicalize>,
}

impl ApprovalGroupKey {
    pub fn id(&self) -> String {
        static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        format!("{:016x}", KEYS.hash_one(self))
    }
    pub fn exact(a: &Action, r: &Resource) -> Self {
        let mut k = Self::new(a.as_str(), r.pattern(), EffectClass::ProcessExec);
        k.operation = Some("legacy".into());
        k
    }
    getters! {
        pub fn is_legacy -> bool: |s| s.operation.as_deref() == Some("legacy");
        pub fn is_shell_prefix -> bool: |s| s.shell_prefix;
        pub fn effect -> EffectClass: |s| s.effect;
        pub fn canonical_directory -> Option<&Path>: |s| (s.tool == "ExternalDir").then(|| s.directory.as_deref().map(Path::new)).flatten();
        pub fn is_web_origin -> bool: |s| s.tool == "WebFetch" && web_origin(&s.pattern).as_deref() == Some(s.pattern.as_str());
        pub fn file_target -> Option<&Path>: |s| s.directory.as_deref().map(Path::new).or_else(|| s.is_legacy().then(|| Path::new(&s.pattern)));
        pub fn is_file_directory -> bool: |s| s.tool != "ExternalDir" && s.directory.is_some();
    }
    fn new(tool: &str, pattern: String, effect: EffectClass) -> Self {
        Self {
            tool: tool.into(),
            pattern,
            effect,
            shell_prefix: false,
            operation: None,
            directory: None,
        }
    }
}

impl ScopedGrant {
    pub fn new(
        key: ApprovalGroupKey,
        scope: ApprovalScope,
        remaining_budget: Option<u32>,
        issued_at_generation: u64,
    ) -> Self {
        Self {
            tool_or_effect: key.tool.clone(),
            pattern: key.pattern.clone(),
            match_mode: if key.tool == "ExternalDir" {
                MatchMode::ExactDirectory
            } else {
                MatchMode::Key
            },
            scope,
            remaining_budget,
            issued_at_generation,
            key,
        }
    }
    getters! {
        pub fn selector -> &ApprovalGroupKey: |s| &s.key;
        pub fn directory -> Option<&Path>: |s| s.key.canonical_directory();
    }
    pub fn matches(&self, key: &ApprovalGroupKey) -> bool {
        if self.remaining_budget == Some(0) || self.key.effect != key.effect {
            return false;
        }
        if self.match_mode == MatchMode::ExactDirectory || key.tool == "ExternalDir" {
            return self
                .key
                .canonical_directory()
                .is_some_and(|d| key.canonical_directory() == Some(d));
        }
        self.key == *key
    }
}

pub fn saved_selector_scope(project: &str, norm: bool) -> GrantScope {
    GrantScope::Project(format!(
        "hya:approval:{}:{project}",
        if norm { "normalized" } else { "exact" }
    ))
}

pub trait BatchSnapshot: Send + Sync {
    fn generation(&self) -> u64;
    fn mode(&self) -> PermissionModel;
    fn decide_step(
        &self,
        calls: &[BatchInvocation<'_>],
        workdir: &Path,
    ) -> Vec<(ToolCallId, CallApproval)>;
    fn grep_path_mode(
        &self,
        path: &Path,
        canonical: Option<&Path>,
        workdir: &Path,
        canonical_workdir: Option<&Path>,
    ) -> Mode;
    fn external_directory_mode(&self, directory: &Path) -> Mode;
    fn denies_grep_subtree(&self, directory: &Path, workdir: &Path) -> bool;
}

impl ResolvedSubject {
    fn resource(a: &Action, r: &Resource, wd: Option<&Path>, res: &mut PathResolver<'_>) -> Self {
        Self {
            subjects: vec![Subject::resolve(a.clone(), r, wd, res)],
            action: a.clone(),
            resource: r.clone(),
            exact: saved_subject(a, &r.pattern()),
            read_only: matches!(a, Action::Read | Action::Grep | Action::Glob),
            file_edit: *a == Action::Edit || a.as_str() == "write",
            own_call: false,
        }
    }
    fn canonical_directory(r: Resource, dir: &Path) -> Self {
        Self::resource(&Action::ExternalDirectory, &r, None, &mut |_| {
            Ok(dir.to_path_buf())
        })
    }
    fn invocation(inv: &Invocation, wd: Option<&Path>, res: &mut PathResolver<'_>) -> Self {
        let (action, resource) = inv.permission();
        Self {
            subjects: resolved_invocation_subjects(inv, wd, res),
            read_only: matches!(action, Action::Read | Action::Grep | Action::Glob)
                || (action == Action::Tool && inv.fallback == Mode::Allow),
            file_edit: inv
                .operation()
                .is_some_and(|op| op == Action::Edit || op.as_str() == "write"),
            exact: Some(inv.primary.clone()),
            action,
            resource,
            own_call: false,
        }
    }
}

impl SavedGrants {
    fn allows(&self, s: &ResolvedSubject, matched: &mut impl FnMut(&str, &str)) -> bool {
        if s.exact.as_ref().is_some_and(|k| self.exact.contains(k)) {
            matched(
                "saved",
                &format!("{}({})", s.action.as_str(), s.resource.pattern()),
            );
            return true;
        }
        if let Some(r) = self
            .global
            .matching_grant(&s.action, &s.resource)
            .or_else(|| self.scoped.matching_grant(&s.action, &s.resource))
            .or_else(|| self.session.matching_grant(&s.action, &s.resource))
            .or_else(|| self.approved(s))
        {
            report_rule("saved", r, matched);
            return true;
        }
        false
    }
    fn approved(&self, s: &ResolvedSubject) -> Option<&Rule> {
        let (exact, norm) = self.selectors.split_at(2);
        if let Some(r) = exact
            .iter()
            .find_map(|rs| rs.matching_grant(&s.action, &s.resource))
        {
            return Some(r);
        }
        if norm.iter().all(|rs| rs.rules.is_empty()) {
            return None;
        }
        let (act, pat) = match s.action {
            Action::Bash => s.subjects.iter().find_map(|sub| match &sub.target {
                Target::Shell(sh) => Some(
                    sh.group_prefix()
                        .map_or_else(|| ("bash_exact", sh.full.clone()), |p| ("bash_simple", p)),
                ),
                _ => None,
            })?,
            Action::WebFetch => ("webfetch_origin", web_origin(&s.resource.pattern())?),
            Action::WebSearch => ("websearch_exact", s.resource.pattern().trim().into()),
            _ => return None,
        };
        norm.iter()
            .flat_map(|rs| &rs.rules)
            .find(|r| r.action.as_str() == act && r.resource_pattern == pat)
    }
}

fn report_rule(tier: &str, r: &Rule, matched: &mut impl FnMut(&str, &str)) {
    matched(
        tier,
        &format!("{}({})", r.action.as_str(), r.resource_pattern),
    );
}

impl CompiledPermissionSnapshot {
    fn resolve<R>(&self, f: impl FnOnce(&mut PathResolver<'_>) -> R) -> R {
        let mut p = HashMap::new();
        f(&mut |x| resolve_once(&mut p, x, self.canonicalize.as_ref()))
    }
    fn decide(&self, s: &ResolvedSubject) -> Mode {
        self.decide_with_rules(s, |_, _| {})
    }
    fn decide_with_rules(&self, s: &ResolvedSubject, mut matched: impl FnMut(&str, &str)) -> Mode {
        if self.trust == ProjectTrust::None {
            return Mode::Deny;
        }
        if let Some(d) = self
            .policy
            .decision_with_rules(self.mode, &s.subjects, &mut matched)
        {
            if self.grantable(s, d) {
                if let Some(r) = self.saved.approved(s) {
                    report_rule("saved", r, &mut matched);
                    return Mode::Allow;
                }
                if let Some(r) = self.exact_toml_allow(s) {
                    matched("allow", &r.selector);
                    return Mode::Allow;
                }
            }
            return own_decision(s, d);
        }
        let fb = self.mode.fallback(s.read_only, s.file_edit);
        if fb == Mode::Allow || self.saved.allows(s, &mut matched) {
            return Mode::Allow;
        }
        for c in &s.subjects {
            if let Target::Directory {
                canonical: Some(p), ..
            } = &c.target
                && let Some(dir) = self.external_dirs.iter().find(|d| p.starts_with(d))
            {
                matched("additional_directory", &dir.to_string_lossy());
                return Mode::Allow;
            }
        }
        own_decision(s, fb)
    }
    fn exact_toml_allow(&self, s: &ResolvedSubject) -> Option<&ParsedRule> {
        matches!(s.action, Action::Tool | Action::Skill | Action::Mcp)
            .then(|| {
                self.policy.allow.for_action(&s.action).iter().find(|r| {
                    matches!(&r.pattern, Pattern::Glob(g) if g.is_exact())
                        && s.subjects.iter().any(|c| r.matches_subject(c))
                })
            })
            .flatten()
    }
    fn grantable(&self, s: &ResolvedSubject, d: Mode) -> bool {
        d == Mode::Ask
            || (d == Mode::Deny
                && self.mode == PermissionModel::DontAsk
                && self.trust != ProjectTrust::None
                && !self.policy.deny.matches(&s.subjects))
    }
    pub(crate) fn invocation_decision(
        &self,
        inv: &Invocation,
        wd: Option<&Path>,
    ) -> InvocationDecision {
        let mut s = self.resolve(|r| ResolvedSubject::invocation(inv, wd, r));
        if s.file_edit
            && self.mode == PermissionModel::AcceptEdits
            && let (Some(w), Resource::Path(raw)) = (wd, &s.resource)
            && !raw.contains("://")
            && let Some(can) = s.subjects.iter().find_map(|sub| match &sub.target {
                Target::Paths { canonical, .. } => Some(canonical),
                _ => None,
            })
        {
            s.file_edit = self
                .scope
                .contains_resolved(&crate::tool::path::resolve_file(w, raw), can.as_deref());
        }
        InvocationDecision {
            mode: self.decide(&s),
            subject: inv.primary.clone(),
        }
    }
    pub(crate) fn resource_decision(
        &self,
        a: &Action,
        r: &Resource,
        wd: Option<&Path>,
        terminal: bool,
    ) -> Mode {
        // A standalone Read has no action aliases. With no Read selectors
        // there is no rule that can inspect its path, and read-only fallback
        // needs no saved grants. Scope checks are separate from this decision.
        if *a == Action::Read
            && [&self.policy.deny, &self.policy.ask, &self.policy.allow]
                .iter()
                .all(|tier| tier.for_action(a).is_empty())
        {
            return if self.trust == ProjectTrust::None {
                Mode::Deny
            } else {
                self.mode.fallback(true, false)
            };
        }
        self.decide(&self.resolve(|res| {
            let mut s = ResolvedSubject::resource(a, r, wd, res);
            for sub in &mut s.subjects {
                sub.mark_terminal(terminal);
            }
            s
        }))
    }
    pub(crate) fn combined_resource(
        &self,
        a: &Action,
        r: &Resource,
        inv: Option<&Invocation>,
        wd: Option<&Path>,
    ) -> Mode {
        let s = self.resolve(|res| {
            let mut s = ResolvedSubject::resource(a, r, wd, res);
            if let Some(inv) = inv {
                s.subjects
                    .extend(resolved_invocation_subjects(inv, wd, res));
                s.read_only |= matches!(a, Action::Custom(_)) && inv.fallback == Mode::Allow;
            }
            s
        });
        self.decide(&s)
    }
    pub(super) fn deny_reason(&self, subjects: &[Subject]) -> Option<String> {
        if self.trust == ProjectTrust::None {
            return Some("project trust is set to none".into());
        }
        self.policy.deny_reason(self.mode, subjects)
    }
    fn record_check(
        &self,
        checks: &mut SmallVec<[Check; 2]>,
        s: ResolvedSubject,
        rp: Option<PathBuf>,
        make_key: impl FnOnce(&ResolvedSubject) -> ApprovalGroupKey,
        bridge_relax: bool,
    ) {
        let mut rules = SmallVec::new();
        let mut mode = self.decide_with_rules(&s, |t, r| rules.push((t.into(), Arc::from(r))));
        if bridge_relax
            && mode == Mode::Ask
            && self.policy.decision(self.mode, &s.subjects) != Some(Mode::Ask)
        {
            mode = Mode::Allow;
        }
        let key = self.grantable(&s, mode).then(|| make_key(&s));
        let deny_reason = if mode == Mode::Deny {
            self.deny_reason(&s.subjects).map(Arc::from)
        } else {
            None
        };
        checks.push(Check {
            action: s.action,
            resource: s.resource,
            mode,
            resolved_path: rp,
            key,
            grant: None,
            rules,
            deny_reason,
        });
    }
    fn decide_invocation(
        &self,
        call: &BatchInvocation<'_>,
        inv: &Invocation,
        wd: &Path,
        resolve: &mut PathResolver<'_>,
        checks: &mut SmallVec<[Check; 2]>,
    ) {
        let mut primary = ResolvedSubject::invocation(inv, Some(wd), resolve);
        primary.own_call = call.own_call;
        let (effect, mut external, mut resolved_path) =
            (call_effect(call.tool, call.permission), None, None);
        let directory = match &primary.resource {
            Resource::Path(raw) if is_file_action(&primary.action) && !raw.contains("://") => {
                let can = primary
                    .subjects
                    .iter_mut()
                    .find_map(|sub| match &mut sub.target {
                        Target::Paths { canonical, .. } => {
                            Some(std::mem::replace(canonical, Err(Unresolved::Other)))
                        }
                        _ => None,
                    })
                    .unwrap_or(Err(Unresolved::Other));
                let lex;
                let cand = match &can {
                    Ok(p) => p,
                    Err(_) => {
                        lex = crate::tool::path::resolve_file(wd, raw);
                        &lex
                    }
                };
                let (inside, parent) = (
                    self.scope.contains_resolved(cand, can.as_deref()),
                    cand.parent().unwrap_or(Path::new("/")).to_path_buf(),
                );
                resolved_path = can.ok();
                if !inside {
                    primary.file_edit = false;
                    external = Some(ResolvedSubject::canonical_directory(
                        Resource::Path(dir_pattern(&parent)),
                        &parent,
                    ));
                }
                Some(parent)
            }
            _ => None,
        };
        let bridge = (primary.action == Action::Mcp)
            .then(|| match &primary.resource {
                Resource::Command(n) if !n.starts_with("mcp__") => {
                    let (ns, local) = n.split_once("__mcp__")?;
                    let (srv, tool) = local.split_once("__")?;
                    Some(ResolvedSubject::resource(
                        &Action::Mcp,
                        &Resource::Command(format!("mcp__{ns}_{srv}__{tool}")),
                        Some(wd),
                        resolve,
                    ))
                }
                _ => None,
            })
            .flatten();
        let (tool_name, can_dir) = (
            if primary.action == Action::Tool {
                call.tool
            } else {
                ""
            },
            resolved_path.as_ref().and(directory.as_ref()).cloned(),
        );
        self.record_check(
            checks,
            primary,
            resolved_path,
            |s| group_key(tool_name, s, directory.clone(), effect),
            false,
        );
        if let Some(ext) = external {
            self.record_check(
                checks,
                ext,
                directory,
                |s| {
                    let mut k = ApprovalGroupKey::new(
                        "ExternalDir",
                        grant_directory(&s.resource.pattern()).into(),
                        effect,
                    );
                    k.directory = can_dir.map(PathBuf::into_os_string);
                    k
                },
                false,
            );
        }
        if let Some(br) = bridge {
            self.record_check(checks, br, None, |s| group_key("", s, None, effect), true);
        }
    }
}

fn own_decision(s: &ResolvedSubject, d: Mode) -> Mode {
    if d == Mode::Ask && s.own_call && matches!(s.action, Action::Bash | Action::Tool) {
        Mode::Allow
    } else {
        d
    }
}

impl BatchSnapshot for CompiledPermissionSnapshot {
    fn generation(&self) -> u64 {
        self.generation
    }
    fn mode(&self) -> PermissionModel {
        self.mode
    }
    fn grep_path_mode(
        &self,
        path: &Path,
        can: Option<&Path>,
        wd: &Path,
        can_wd: Option<&Path>,
    ) -> Mode {
        let res = Resource::Path(path.to_string_lossy().into_owned());
        self.decide(&ResolvedSubject::resource(
            &Action::Grep,
            &res,
            Some(wd),
            &mut |c| {
                (if c == wd { can_wd } else { can })
                    .map(Path::to_path_buf)
                    .ok_or(Unresolved::Other)
            },
        ))
    }
    fn external_directory_mode(&self, dir: &Path) -> Mode {
        self.decide(&ResolvedSubject::canonical_directory(
            Resource::Path(dir_pattern(dir)),
            dir,
        ))
    }
    fn denies_grep_subtree(&self, dir: &Path, wd: &Path) -> bool {
        if self.mode == PermissionModel::Bypass && self.bypass_ignores_deny {
            return false;
        }
        self.policy
            .deny
            .for_action(&Action::Read)
            .iter()
            .chain(self.policy.deny.for_action(&Action::Grep))
            .any(|r| {
                let Pattern::Glob(g) = &r.pattern else {
                    return false;
                };
                let Some(pre) = g
                    .pattern
                    .strip_suffix("/**")
                    .filter(|p| !p.is_empty() && !p.contains('*'))
                else {
                    return false;
                };
                let target = if g.absolute {
                    dir
                } else if let Ok(rel) = dir.strip_prefix(wd) {
                    rel
                } else {
                    return false;
                };
                let t = target.to_string_lossy();
                t == pre || t.strip_prefix(pre).is_some_and(|s| s.starts_with('/'))
            })
    }
    fn decide_step(
        &self,
        calls: &[BatchInvocation<'_>],
        wd: &Path,
    ) -> Vec<(ToolCallId, CallApproval)> {
        let mut paths = HashMap::with_capacity(calls.len());
        let mut resolve = |p: &Path| resolve_once(&mut paths, p, &resolve_path);
        calls
            .iter()
            .map(|call| {
                let (mut checks, mut ran_patch) = (SmallVec::new(), false);
                if call.tool == "apply_patch"
                    && let Some(input) = call.input
                {
                    for p in crate::tool::path::patch_input_paths(input) {
                        ran_patch = true;
                        self.decide_invocation(
                            call,
                            &call
                                .invocation
                                .clone()
                                .with_resource(Action::Edit, Resource::Path(p.into())),
                            wd,
                            &mut resolve,
                            &mut checks,
                        );
                    }
                }
                if !ran_patch {
                    self.decide_invocation(call, call.invocation, wd, &mut resolve, &mut checks);
                }
                (call.call, CallApproval(checks))
            })
            .collect()
    }
}

impl CallApproval {
    pub fn apply_grants(
        &mut self,
        grant_for: impl Fn(&ApprovalGroupKey, Option<&Path>) -> Option<GrantId>,
    ) {
        for c in &mut self.0 {
            if let Some(k) = &c.key
                && let Some(id) = grant_for(k, c.resolved_path.as_deref())
            {
                c.mode = Mode::Allow;
                c.grant = Some(id);
            }
        }
    }
    getters! { pub fn is_denied -> bool: |s| s.0.iter().any(|c| c.mode == Mode::Deny); }
    pub fn rule_ids(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.0
            .iter()
            .flat_map(|c| c.rules.iter().map(|(t, s)| (t.as_str(), s.as_ref())))
    }
    pub fn grants(&self) -> impl Iterator<Item = GrantId> + '_ {
        self.0.iter().filter_map(|c| c.grant)
    }
    pub async fn park(
        &self,
        plane: &PermissionPlane,
    ) -> Result<(Vec<GroupedAsk>, ParkedApproval, CallConsent), PermissionError> {
        self.park_with_consent(plane, CallConsent::default()).await
    }
    pub async fn park_with_consent(
        &self,
        plane: &PermissionPlane,
        mut consent: CallConsent,
    ) -> Result<(Vec<GroupedAsk>, ParkedApproval, CallConsent), PermissionError> {
        if self.is_denied() {
            return Ok((Vec::new(), ParkedApproval(Vec::new()), consent));
        }
        let (mut asks, mut waiting): (Vec<GroupedAsk>, Vec<(Vec<Check>, _, _)>) =
            (Vec::new(), Vec::new());
        for c in &self.0 {
            if c.mode != Mode::Ask || consent.covers(c) {
                continue;
            }
            let Some(key) = c.key.as_ref() else { continue };
            let (decision, expires_after) =
                plane.intercept_check(c.action.clone(), &c.resource).await;
            if let Some(d) = decision {
                accept(
                    c,
                    if d == Decision::AllowAlways {
                        Decision::AllowOnce
                    } else {
                        d
                    },
                    &mut consent,
                )?;
                continue;
            }
            if let Some(idx) = asks.iter().position(|a| a.key == *key) {
                waiting[idx].0.push(c.clone());
                let expiry = &mut asks[idx].request.expires_after;
                *expiry = expiry.iter().copied().chain(expires_after).min();
                continue;
            }
            let ((reply, rx), direct) = (oneshot::channel(), Arc::new(AtomicBool::new(false)));
            asks.push(GroupedAsk {
                key: key.clone(),
                direct: direct.clone(),
                request: AskRequest {
                    id: PermissionRequestId::new(),
                    session: plane.session,
                    message_id: plane.message_id,
                    call_id: plane.call_id(),
                    action: c.action.clone(),
                    resource: c.resource.clone(),
                    remember: plane.remember_scope(&c.resource, c.resolved_path.as_deref()),
                    expires_after,
                    reply,
                },
            });
            waiting.push((vec![c.clone()], rx, direct));
        }
        Ok((asks, ParkedApproval(waiting), consent))
    }
    pub fn watched_paths(&self, workdir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        let wd = workdir.to_path_buf();
        self.0.iter().flat_map(move |c| {
            let lex = match &c.resource {
                Resource::Path(p)
                    if c.action != Action::ExternalDirectory && !p.contains("://") =>
                {
                    Some(crate::tool::path::resolve_file(&wd, p))
                }
                _ => None,
            };
            lex.clone().into_iter().chain(
                c.resolved_path
                    .as_ref()
                    .filter(|p| Some(p.as_path()) != lex.as_deref())
                    .cloned(),
            )
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn authorize_next(
        &mut self,
        plane: PermissionPlane,
        inv: &Invocation,
        model: PermissionModel,
        generation: u64,
        current: PolicyView,
        consent: &mut CallConsent,
        parked: bool,
    ) -> Result<Option<PermissionPlane>, PermissionError> {
        if parked && let Some(c) = self.0.iter().find(|c| c.mode == Mode::Deny) {
            return Err(denied_with_reason(
                c.action.clone(),
                c.resource.clone(),
                c.deny_reason.as_deref().map(str::to_owned),
            ));
        }
        for c in &self.0 {
            if c.mode == Mode::Ask && consent.covers(c) {
                continue;
            }
            if parked && c.mode == Mode::Ask {
                return Err(denied(
                    c.action.clone(),
                    c.resource.clone(),
                    Some(
                        "The approval no longer covers this call. Submit the request again for review."
                            .into(),
                    ),
                ));
            }
            plane
                .enforce_policy_decision(
                    model,
                    c.mode,
                    c.action.clone(),
                    c.resource.clone(),
                    c.deny_reason.as_deref().map(str::to_owned),
                )
                .await?;
            if c.mode == Mode::Ask {
                consent.0.push(c.clone());
                return Ok(None);
            }
        }
        let approved = std::mem::take(&mut self.0)
            .into_iter()
            .map(|c| (c.action, c.resource))
            .collect();
        let mut p = plane.clone();
        p.invoked_operation = inv.operation();
        Ok(Some(p.follow_session_checks(generation, current, approved)))
    }
}

impl CallConsent {
    getters! { pub fn is_empty -> bool: |s| s.0.is_empty(); }
    fn covers(&self, c: &Check) -> bool {
        self.0.iter().any(|p| {
            p.action == c.action && p.resource == c.resource && p.resolved_path == c.resolved_path
        })
    }
}

impl ParkedApproval {
    getters! { pub fn is_empty -> bool: |s| s.0.is_empty(); }
    pub async fn wait_until(
        self,
        consent: CallConsent,
        deadline: tokio::time::Instant,
    ) -> Result<CallConsent, PermissionError> {
        let Some(exp) = self.0.first().and_then(|e| e.0.first()).map(|c| {
            denied(
                c.action.clone(),
                c.resource.clone(),
                Some("Approval expired at the run deadline.".into()),
            )
        }) else {
            return self.wait(consent).await;
        };
        tokio::time::timeout_at(deadline, self.wait(consent))
            .await
            .unwrap_or(Err(exp))
    }
    pub async fn wait(self, mut consent: CallConsent) -> Result<CallConsent, PermissionError> {
        let mut waiting = self.0;
        poll_fn(|cx| {
            let mut i = 0;
            while i < waiting.len() {
                if let Poll::Ready(reply) = Pin::new(&mut waiting[i].1).poll(cx) {
                    let (checks, _, direct) = waiting.swap_remove(i);
                    let d = match reply.map_err(|_| PermissionError::Unavailable)? {
                        Decision::AllowAlways if direct.load(Ordering::Relaxed) => {
                            Decision::AllowOnce
                        }
                        d => d,
                    };
                    for c in checks {
                        accept(&c, d.clone(), &mut consent)?;
                    }
                } else {
                    i += 1;
                }
            }
            if waiting.is_empty() {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        })
        .await?;
        Ok(consent)
    }
}

fn accept(c: &Check, d: Decision, consent: &mut CallConsent) -> Result<(), PermissionError> {
    match d {
        Decision::AllowOnce => consent.0.push(c.clone()),
        Decision::AllowAlways => {}
        Decision::Reject { feedback } => {
            return Err(denied(c.action.clone(), c.resource.clone(), feedback));
        }
    }
    Ok(())
}

impl SessionPolicy {
    fn snapshot(&self, scan: bool) -> Arc<CompiledPermissionSnapshot> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let source = self.source.current_policy();
        let ((rev, mode, _), saved) = (
            (self.mode)(self.source.active_model(&source)),
            read_grants(&self.source, st.as_ref().map(|c| &c.2.saved)),
        );
        let same_base = |c: &CachedPolicy| {
            Arc::ptr_eq(&c.0, &source) && c.1 == rev && Arc::ptr_eq(&c.2.saved, &saved)
        };
        if scan && let Some(cur) = st.as_ref().filter(|c| same_base(c)) {
            return Arc::clone(&cur.2);
        }
        let policy = match source.as_ref() {
            PolicyBackend::Static(p) => Arc::clone(p),
            PolicyBackend::Snapshot(s) => Arc::clone(&s.policy),
            PolicyBackend::Live { .. } => st
                .as_ref()
                .filter(|c| Arc::ptr_eq(&c.0, &source))
                .map(|c| Arc::clone(&c.2.policy))
                .unwrap_or_else(|| unreachable!("session source is a compiled policy")),
        };
        let mut paths = HashMap::new();
        let mut resolve = |p: &Path| resolve_once(&mut paths, p, self.canonicalize.as_ref());
        let policy = policy
            .refresh_selectors(&mut resolve)
            .map_or(policy, Arc::new);
        let external_dirs: Arc<[PathBuf]> = policy
            .spec
            .additional_directories
            .iter()
            .chain(&self.attachments)
            .filter_map(|p| resolve(p).ok())
            .collect();
        if let Some(cur) = st.as_ref().filter(|c| {
            same_base(c) && Arc::ptr_eq(&c.2.policy, &policy) && c.2.external_dirs == external_dirs
        }) {
            return Arc::clone(&cur.2);
        }
        let snap = Arc::new(CompiledPermissionSnapshot {
            generation: next_generation(),
            mode,
            trust: policy.spec.project_trust.unwrap_or(ProjectTrust::All),
            bypass_ignores_deny: policy.spec.bypass_ignores_deny,
            policy,
            canonicalize: Arc::clone(&self.canonicalize),
            scope: Arc::clone(&self.scope),
            external_dirs,
            saved,
        });
        *st = Some((source, rev, Arc::clone(&snap)));
        snap
    }
}

fn read_grants(plane: &PermissionPlane, prev: Option<&Arc<SavedGrants>>) -> Arc<SavedGrants> {
    let (exact, global, scoped, scope) = (
        plane.native_grants.try_lock(),
        plane.persistent.try_lock(),
        plane.scoped.try_lock(),
        plane.grant_scope(),
    );
    let lk = |s: &GrantScope| scoped.as_ref().ok().and_then(|m| m.get(s));
    let prj = |n| match scope.as_ref() {
        Some(GrantScope::Project(p)) => Some(saved_selector_scope(p, n)),
        _ => None,
    };
    let selectors = [
        lk(&saved_selector_scope("global", false)),
        prj(false).as_ref().and_then(lk),
        lk(&saved_selector_scope("global", true)),
        prj(true).as_ref().and_then(lk),
    ];
    let (sc, ss, gl, ex) = (
        scope.as_ref().and_then(lk),
        plane
            .session
            .filter(|_| matches!(scope, Some(GrantScope::Project(_))))
            .and_then(|s| lk(&GrantScope::Session(s))),
        global.as_deref().ok(),
        exact.as_deref().ok(),
    );
    let same = |a: &PermissionRules, b: Option<&PermissionRules>| {
        let b = b.map_or(&[][..], |r| r.rules.as_slice());
        a.rules.len() == b.len()
            && a.rules.iter().zip(b).all(|(x, y)| {
                x.action == y.action && x.mode == y.mode && x.resource_pattern == y.resource_pattern
            })
    };
    if let Some(p) = prev
        && ex.map_or(p.exact.is_empty(), |e| *e == p.exact)
        && same(&p.global, gl)
        && same(&p.scoped, sc)
        && same(&p.session, ss)
        && p.selectors.iter().zip(selectors).all(|(a, b)| same(a, b))
    {
        return Arc::clone(p);
    }
    Arc::new(SavedGrants {
        exact: ex.cloned().unwrap_or_default(),
        global: gl.cloned().unwrap_or_default(),
        scoped: sc.cloned().unwrap_or_default(),
        session: ss.cloned().unwrap_or_default(),
        selectors: selectors.map(|r| r.cloned().unwrap_or_default()),
    })
}

pub(crate) fn live_resource_rule(
    current: &PolicyView,
    generation: u64,
    resources: &[(Action, Resource)],
    a: &Action,
    r: &Resource,
    wd: Option<&Path>,
    terminal: bool,
) -> Option<Mode> {
    let (cur_gen, plane) = current();
    let policy = plane.current_policy();
    let res = policy.resource_rule(plane.active_model(&policy), a, r, wd, terminal);
    if matches!(res, None | Some(Mode::Ask))
        && cur_gen == generation
        && resources
            .iter()
            .any(|(aa, ar)| aa == a && same_resource(ar, r, wd))
    {
        Some(Mode::Allow)
    } else {
        res
    }
}

pub(crate) fn live_combined_resource(
    current: &PolicyView,
    a: &Action,
    r: &Resource,
    inv: Option<&Invocation>,
    wd: Option<&Path>,
) -> Mode {
    let (_, plane) = current();
    let p = plane.current_policy();
    p.combined_resource(plane.active_model(&p), a, r, inv, wd)
}

impl PermissionPlane {
    #[doc(hidden)]
    pub fn grep_resource_check(&self) -> impl Fn(&Resource) -> Mode + Send + Sync + 'static {
        let plane = self.clone();
        move |res| {
            plane.resource_mode_with_policy(
                &plane.current_policy(),
                &Action::Grep,
                res,
                false,
                false,
            )
        }
    }
    pub fn compile_batch_with_scan(
        &self,
        roots: &[PathBuf],
        attachments: &[PathBuf],
        mode: impl Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>)
        + Send
        + Sync
        + 'static,
        canonicalize: impl Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync + 'static,
    ) -> (BatchView, ScanView) {
        let wd = self
            .permission_workdir
            .as_deref()
            .unwrap_or_else(|| unreachable!("session permission planes carry a workdir"));
        let policy = Arc::new(SessionPolicy {
            source: self.clone(),
            mode: Box::new(mode),
            state: Mutex::default(),
            scope: Arc::new(ProjectScope::new(wd, roots)),
            attachments: attachments.to_vec(),
            canonicalize: Arc::new(canonicalize),
        });
        let p2 = policy.clone();
        (
            Arc::new(move || {
                let s = policy.snapshot(false);
                let p = policy
                    .source
                    .with_backend(Arc::new(PolicyBackend::Snapshot(s.clone())));
                (s, p)
            }),
            Arc::new(move || p2.snapshot(true)),
        )
    }
    pub fn compile_batch_for_session(
        &self,
        roots: &[PathBuf],
        attachments: &[PathBuf],
        mode: impl Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>)
        + Send
        + Sync
        + 'static,
        canonicalize: impl Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync + 'static,
    ) -> BatchView {
        self.compile_batch_with_scan(roots, attachments, mode, canonicalize)
            .0
    }
    pub fn compile_for_session(
        &self,
        roots: &[PathBuf],
        attachments: &[PathBuf],
        mode: impl Fn(PermissionModel) -> (u64, PermissionModel, Option<(String, String)>)
        + Send
        + Sync
        + 'static,
        canonicalize: impl Fn(&Path) -> Option<PathBuf> + Send + Sync + 'static,
    ) -> PolicyView {
        let v = self.compile_batch_for_session(roots, attachments, mode, move |p| {
            canonicalize(p).ok_or(Unresolved::Other)
        });
        Arc::new(move || {
            let (s, p) = v();
            (s.generation(), p)
        })
    }
    #[doc(hidden)]
    pub fn follow_session_approval(mut self, generation: u64, current: PolicyView) -> Self {
        let res = self
            .approved_resource
            .take()
            .into_iter()
            .map(|(_, a, r)| (a, r))
            .collect();
        self.follow_session_checks(generation, current, res)
    }
    fn follow_session_checks(
        mut self,
        generation: u64,
        current: PolicyView,
        resources: SmallVec<[(Action, Resource); 2]>,
    ) -> Self {
        self.policy = Arc::new(std::sync::RwLock::new(Arc::new(PolicyBackend::Live {
            current,
            generation,
            resources,
        })));
        self
    }
    pub fn send_grouped_ask(&self, ask: GroupedAsk) {
        ask.direct.store(true, Ordering::Relaxed);
        let _ = self.asks.send(ask.request);
    }
}

fn call_effect(tool: &str, perm: ToolPermission) -> EffectClass {
    match (tool, perm) {
        ("edit" | "write" | "apply_patch", _) => EffectClass::WorkspaceWrite,
        ("webfetch" | "websearch", _) | (_, ToolPermission::Mcp) => EffectClass::NetworkExternal,
        (_, ToolPermission::ReadOnly) => EffectClass::ReadOnly,
        (_, ToolPermission::Task) => EffectClass::SessionControl,
        _ => EffectClass::ProcessExec,
    }
}

fn dir_pattern(dir: &Path) -> String {
    let d = dir.to_string_lossy();
    if d.contains('\\') {
        crate::tool::path::display_path(&dir.join("*"))
    } else if d.ends_with('/') {
        format!("{d}*")
    } else {
        format!("{d}/*")
    }
}

fn group_key(
    tool: &str,
    primary: &ResolvedSubject,
    dir: Option<PathBuf>,
    effect: EffectClass,
) -> ApprovalGroupKey {
    let pat = || primary.resource.pattern();
    let fk = |l: &str| {
        let mut k = ApprovalGroupKey::new(l, dir.as_deref().map_or_else(pat, dir_pattern), effect);
        k.directory = dir.map(PathBuf::into_os_string);
        k
    };
    match &primary.action {
        Action::Bash => {
            let mut k = ApprovalGroupKey::new("Bash", pat().trim().into(), effect);
            if let Some(p) = primary.subjects.iter().find_map(|s| match &s.target {
                Target::Shell(sh) => sh.group_prefix(),
                _ => None,
            }) {
                k.pattern = p;
                k.shell_prefix = true;
            }
            k
        }
        Action::Read | Action::Grep | Action::Glob => fk("Read"),
        Action::Edit => fk("Edit"),
        a if a.as_str() == "write" => fk("Write"),
        Action::WebFetch => {
            let p = pat();
            ApprovalGroupKey::new("WebFetch", web_origin(&p).unwrap_or(p), effect)
        }
        Action::WebSearch => ApprovalGroupKey::new("WebSearch", pat().trim().into(), effect),
        Action::Skill => ApprovalGroupKey::new("Skill", pat(), effect),
        Action::Mcp => ApprovalGroupKey::new(&pat(), String::new(), effect),
        _ => {
            let prov = tool
                .strip_prefix("bundle:")
                .and_then(|t| t.split_once("/tool/"))
                .or_else(|| tool.split_once("__"));
            let mut k = ApprovalGroupKey::new(
                "Tool",
                prov.map_or_else(pat, |(p, t)| format!("{p}:{t}")),
                effect,
            );
            k.operation = prov.map(|_| tool.into());
            k
        }
    }
}

fn web_origin(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw).ok()?;
    matches!(u.scheme(), "http" | "https")
        .then(|| format!("{}/*", u.origin().ascii_serialization()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tool::permission::PermissionRuleSpec;

    #[test]
    fn standalone_read_matches_full_resolution_for_each_mode_and_trust() {
        let wd = std::env::current_dir().unwrap();
        let resource = Resource::Path("file.txt".into());
        for trust in [ProjectTrust::All, ProjectTrust::Limited, ProjectTrust::None] {
            for mode in [
                PermissionModel::Default,
                PermissionModel::DontAsk,
                PermissionModel::AcceptEdits,
                PermissionModel::Plan,
                PermissionModel::Bypass,
            ] {
                for rule in ["", "deny", "ask", "allow"] {
                    let selectors = |tier: &str| {
                        if rule == tier {
                            vec!["Read(file.txt)".into()]
                        } else {
                            vec![]
                        }
                    };
                    let policy = PermissionPolicy::compile(PermissionRuleSpec {
                        project_trust: Some(trust),
                        default_mode: mode,
                        deny: selectors("deny"),
                        ask: selectors("ask"),
                        allow: selectors("allow"),
                        ..Default::default()
                    })
                    .unwrap();
                    let plane = PermissionPlane::new(policy)
                        .0
                        .with_permission_workdir(wd.clone());
                    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let seen = count.clone();
                    let (view, _) = plane.compile_batch_with_scan(
                        &[],
                        &[],
                        |m| (0, m, None),
                        move |p| {
                            seen.fetch_add(1, Ordering::Relaxed);
                            Ok(p.to_path_buf())
                        },
                    );
                    let (_, plane) = view();
                    let policy = plane.current_policy();
                    let PolicyBackend::Snapshot(s) = policy.as_ref() else {
                        unreachable!()
                    };
                    count.store(0, Ordering::Relaxed);
                    let actual = s.resource_decision(&Action::Read, &resource, Some(&wd), false);
                    assert_eq!(count.load(Ordering::Relaxed) == 0, rule.is_empty());
                    assert_eq!(
                        actual,
                        s.combined_resource(&Action::Read, &resource, None, Some(&wd)),
                        "trust={trust:?} mode={mode:?} rule={rule}"
                    );
                }
            }
        }
    }
}
