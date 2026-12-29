//! A fixed policy, roots and grants for one consistent permission check.
use super::{
    Action, ExactSubject, Invocation, InvocationDecision, Mode, PermissionModel, PermissionPolicy,
    PermissionRules, ProjectTrust, Resource, Rule,
    policy::{
        ParsedRule, PathResolver, Pattern, Subject, Target, resolve_once,
        resolved_invocation_subjects,
    },
    saved_subject,
};
use crate::tool::project_scope::{ProjectScope, Unresolved};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) type Canonicalize = dyn Fn(&Path) -> Result<PathBuf, Unresolved> + Send + Sync;
pub(super) struct ResolvedSubject {
    pub(super) subjects: Vec<Subject>,
    pub(super) action: Action,
    pub(super) resource: Resource,
    pub(super) exact: Option<ExactSubject>,
    pub(super) read_only: bool,
    pub(super) file_edit: bool,
    pub(super) own_call: bool,
}
#[derive(Default)]
pub(super) struct SavedGrants {
    pub(super) exact: HashSet<ExactSubject>,
    pub(super) global: PermissionRules,
    pub(super) scoped: PermissionRules,
    pub(super) session: PermissionRules,
    pub(super) selectors: [PermissionRules; 4],
}
pub(crate) struct CompiledPermissionSnapshot {
    pub(crate) generation: u64,
    pub(crate) mode: PermissionModel,
    pub(super) bypass_ignores_deny: bool,
    pub(super) trust: ProjectTrust,
    pub(crate) policy: Arc<PermissionPolicy>,
    pub(super) canonicalize: Arc<Canonicalize>,
    pub(super) scope: Arc<ProjectScope>,
    pub(crate) external_dirs: Arc<[PathBuf]>,
    pub(super) saved: Arc<SavedGrants>,
}
impl ResolvedSubject {
    pub(super) fn resource(
        a: &Action,
        r: &Resource,
        wd: Option<&Path>,
        res: &mut PathResolver<'_>,
    ) -> Self {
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
    pub(super) fn canonical_directory(r: Resource, dir: &Path) -> Self {
        Self::resource(&Action::ExternalDirectory, &r, None, &mut |_| {
            Ok(dir.to_path_buf())
        })
    }
    pub(super) fn invocation(
        inv: &Invocation,
        wd: Option<&Path>,
        res: &mut PathResolver<'_>,
    ) -> Self {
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
    pub(super) fn allows(&self, s: &ResolvedSubject, matched: &mut impl FnMut(&str, &str)) -> bool {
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
    pub(super) fn approved(&self, s: &ResolvedSubject) -> Option<&Rule> {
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
    pub(super) fn resolve<R>(&self, f: impl FnOnce(&mut PathResolver<'_>) -> R) -> R {
        let mut p = HashMap::new();
        f(&mut |x| resolve_once(&mut p, x, self.canonicalize.as_ref()))
    }
    pub(super) fn decide(&self, s: &ResolvedSubject) -> Mode {
        self.decide_with_rules(s, |_, _| {})
    }
    pub(super) fn decide_with_rules(
        &self,
        s: &ResolvedSubject,
        mut matched: impl FnMut(&str, &str),
    ) -> Mode {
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
    pub(super) fn exact_toml_allow(&self, s: &ResolvedSubject) -> Option<&ParsedRule> {
        matches!(s.action, Action::Tool | Action::Skill | Action::Mcp)
            .then(|| {
                self.policy.allow.for_action(&s.action).iter().find(|r| {
                    matches!(&r.pattern, Pattern::Glob(g) if g.is_exact())
                        && s.subjects.iter().any(|c| r.matches_subject(c))
                })
            })
            .flatten()
    }
    pub(super) fn grantable(&self, s: &ResolvedSubject, d: Mode) -> bool {
        d == Mode::Ask
            || (d == Mode::Deny
                && self.mode == PermissionModel::DontAsk
                && self.trust != ProjectTrust::None
                && !self.policy.deny.matches(&s.subjects)
                && self.policy.denied_file(&s.subjects).is_none())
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
}
fn own_decision(s: &ResolvedSubject, d: Mode) -> Mode {
    if d == Mode::Ask && s.own_call && matches!(s.action, Action::Bash | Action::Tool) {
        Mode::Allow
    } else {
        d
    }
}

pub(super) fn web_origin(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw).ok()?;
    matches!(u.scheme(), "http" | "https")
        .then(|| format!("{}/*", u.origin().ascii_serialization()))
}
