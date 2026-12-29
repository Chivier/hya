use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{
    Action, Invocation, InvocationDecision, Mode, PermissionModel, PermissionTarget, Resource,
    glob_match, grant_directory, shell_ast,
};
use crate::tool::{
    path::{absolutize, normalize},
    project_scope::{Unresolved, resolve_path},
};

pub(crate) type PathResolver<'a> = dyn FnMut(&Path) -> Result<PathBuf, Unresolved> + 'a;
pub type ProjectTrustStatus = Option<ProjectTrust>;

str_enum! { #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub enum ProjectTrust { None => "none", Limited => "limited", All => "all" } }

#[derive(Debug, thiserror::Error)]
pub enum PermissionRuleError {
    #[error("invalid permission rule {0:?}: {1}")]
    Syntax(String, &'static str),
    #[error("invalid Bash regex in {0:?}: {1}")]
    Regex(String, #[source] regex::Error),
    #[error("invalid additional directory {0:?}: {1}")]
    Directory(PathBuf, #[source] std::io::Error),
}
#[derive(Clone, Debug)]
pub(crate) enum Pattern {
    Any,
    Glob(Glob),
    Regex(Regex),
    Domain(String),
    Directory {
        raw: PathBuf,
        lexical: PathBuf,
        canonical: Option<PathBuf>,
    },
}
pub(crate) enum Target {
    Shell(ShellCommand),
    Paths {
        spellings: Vec<(bool, String)>,
        canonical: Result<PathBuf, Unresolved>,
    },
    Text(String),
    Url {
        raw: String,
        host: Option<String>,
    },
    Directory {
        lexical: PathBuf,
        canonical: Option<PathBuf>,
    },
    Unspecified,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionRuleSpec {
    pub default_mode: PermissionModel,
    /// The bundle mode, as `<bundle-id>/<mode-id>`, in which new sessions start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_bundle_mode: Option<String>,
    pub bypass_ignores_deny: bool,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
    pub additional_directories: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_trust: Option<ProjectTrust>,
}
#[derive(Clone, Debug)]
pub(crate) struct Glob {
    pub(crate) pattern: String,
    prefix_len: usize,
    pub(crate) absolute: bool,
    arg_prefix: bool,
}
#[derive(Clone, Debug)]
pub struct ParsedRule {
    pub(crate) selector: Arc<str>,
    action: Action,
    pub(crate) pattern: Pattern,
}
pub(crate) struct Subject {
    pub(crate) action: Action,
    pub(crate) target: Target,
}
pub(crate) struct ShellCommand {
    pub(crate) full: String,
    pub(crate) units: Vec<String>,
    inner_units: Vec<String>,
    /// Literal arguments and redirection targets, for `Read`, `Edit` and `Write` denies.
    files: Vec<shell_ast::FileWord>,
    workdir: Option<PathBuf>,
    requires_explicit_allow: bool,
    unanalyzable: bool,
}
#[derive(Clone, Debug)]
pub struct PermissionPolicy {
    pub(crate) spec: PermissionRuleSpec,
    pub(crate) deny: RuleTier,
    pub(crate) ask: RuleTier,
    pub(crate) allow: RuleTier,
    pub(crate) additional_directories: Vec<PathBuf>,
}

impl std::fmt::Display for ProjectTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Glob {
    fn new(pat: &str, a: &Action) -> Self {
        let mut g = Self::plain(if is_file_action(a) {
            pat.trim_start_matches("./")
        } else {
            pat
        });
        g.arg_prefix = *a == Action::Bash && g.pattern.ends_with(" *");
        g
    }
    fn plain(p: &str) -> Self {
        Self {
            pattern: p.into(),
            prefix_len: p.find('*').unwrap_or(p.len()),
            absolute: Path::new(p).is_absolute(),
            arg_prefix: false,
        }
    }
    getters! { pub(crate) fn is_exact -> bool: |s| s.prefix_len == s.pattern.len(); }
    fn matches(&self, t: &str) -> bool {
        match_glob(&self.pattern, self.prefix_len, t)
    }
    fn matches_command(&self, c: &str) -> bool {
        if self.matches(c) {
            return true;
        }
        if !self.arg_prefix {
            return false;
        }
        let pre = &self.pattern[..self.pattern.len() - 2];
        let pl = pre.find('*').unwrap_or(pre.len());
        match_glob(pre, pl, c)
            || if pl == pre.len() {
                c.starts_with(pre) && c.as_bytes().get(pre.len()) == Some(&b'\t')
            } else {
                glob_match(&format!("{pre}\t*"), c)
            }
    }
}

fn match_glob(pat: &str, pl: usize, t: &str) -> bool {
    if pl == pat.len() {
        pat == t
    } else {
        t.starts_with(&pat[..pl]) && glob_match(&pat[pl..], &t[pl..])
    }
}

impl ParsedRule {
    pub fn parse(rule: &str) -> Result<Self, PermissionRuleError> {
        let rule = rule.trim();
        let bad = |m| PermissionRuleError::Syntax(rule.into(), m);
        let (name, sel) = match rule.split_once('(') {
            Some((n, t)) => (
                n.trim(),
                Some(
                    t.strip_suffix(')')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            bad("expected a nonempty pattern and closing parenthesis")
                        })?,
                ),
            ),
            None => (rule, None),
        };
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.*".contains(&b))
            || (name.contains('*') && !name.starts_with("mcp__"))
        {
            return Err(bad("invalid tool name"));
        }
        let action = match name.to_ascii_lowercase().as_str() {
            "bash" => Action::Bash,
            "read" => Action::Read,
            "edit" => Action::Edit,
            "write" => Action::custom("write"),
            "webfetch" => Action::WebFetch,
            "websearch" => Action::WebSearch,
            "mcp" => Action::Mcp,
            "skill" => Action::Skill,
            "externaldir" => Action::ExternalDirectory,
            // Older rules and saved grants name the tool.
            "tool" if sel == Some(TASK_TOOL) => {
                return Ok(Self {
                    selector: Arc::from(rule),
                    action: Action::Task,
                    pattern: Pattern::Any,
                });
            }
            "tool" => Action::Tool,
            "task" => Action::Task,
            _ => {
                let mcp = name.starts_with("mcp__");
                if sel.is_some() {
                    return Err(bad(if mcp {
                        "use Mcp(pattern) for an MCP selector"
                    } else {
                        "use Tool(pattern) for custom tool names"
                    }));
                }
                return Ok(Self {
                    selector: Arc::from(rule),
                    action: if mcp { Action::Mcp } else { Action::Tool },
                    pattern: Pattern::Glob(Glob::plain(name)),
                });
            }
        };
        let pattern = match (&action, sel) {
            (Action::ExternalDirectory, Some(p))
                if clean_absolute(Path::new(p)) && !p.contains('*') =>
            {
                let path = Path::new(p);
                Pattern::Directory {
                    raw: path.into(),
                    lexical: normalize(path),
                    canonical: resolve_path(path).ok(),
                }
            }
            (Action::ExternalDirectory, _) => {
                return Err(bad("expected an exact absolute directory"));
            }
            (_, None) => Pattern::Any,
            (Action::Bash, Some(re)) if re.starts_with("re:") => Pattern::Regex(
                Regex::new(&re["re:".len()..])
                    .map_err(|e| PermissionRuleError::Regex(rule.into(), e))?,
            ),
            (Action::WebFetch, Some(d)) if d.starts_with("domain:") => {
                let dom = &d["domain:".len()..];
                if !dns_name(dom.strip_prefix("*.").unwrap_or(dom)) {
                    return Err(bad("expected a DNS host or *.host after domain:"));
                }
                Pattern::Domain(dom.to_ascii_lowercase())
            }
            (Action::Mcp, Some(p)) => Pattern::Glob(Glob::plain(&normalize_mcp(p))),
            (_, Some(p)) => Pattern::Glob(Glob::new(p, &action)),
        };
        Ok(Self {
            selector: Arc::from(rule),
            action,
            pattern,
        })
    }
    pub fn matches(&self, a: &Action, r: &Resource, wd: Option<&Path>) -> bool {
        let sub = Subject::new(a.clone(), r, wd);
        if let Pattern::Directory { raw, lexical, .. } = &self.pattern {
            return self.covers(&sub.action)
                && matches!(
                    &sub.target,
                    Target::Directory { lexical: t, canonical: res }
                        if t.is_absolute()
                            && (t.starts_with(lexical)
                                || resolve_path(raw)
                                    .ok()
                                    .as_ref()
                                    .zip(res.as_ref())
                                    .is_some_and(|(r, c)| c.starts_with(r)))
                );
        }
        self.matches_subject(&sub)
    }
    fn covers(&self, a: &Action) -> bool {
        self.action == *a
            || (self.action == Action::Read && *a == Action::Grep)
            || (self.action == Action::Edit && a.as_str() == "write")
    }
    pub(crate) fn matches_subject(&self, s: &Subject) -> bool {
        self.covers(&s.action) && self.matches_target(&s.target)
    }
    fn matches_target(&self, target: &Target) -> bool {
        if let Target::Shell(sh) = target {
            return sh.targets().any(|u| self.matches_command(u));
        }
        match (&self.pattern, target) {
            (Pattern::Any, _) => true,
            (Pattern::Glob(g), Target::Paths { spellings, .. }) => spellings
                .iter()
                .any(|(abs, p)| *abs == g.absolute && g.matches(p)),
            (Pattern::Glob(g), Target::Text(t)) => {
                g.matches(t)
                    || self.action == Action::Tool
                        && former_tool_name(t).is_some_and(|old| g.matches(old))
            }
            (Pattern::Glob(g), Target::Url { raw, .. }) => g.matches(raw),
            (Pattern::Domain(dom), Target::Url { host: Some(h), .. }) => {
                dom.strip_prefix("*.").map_or_else(
                    || h == dom,
                    |suf| h.strip_suffix(suf).is_some_and(|pre| pre.ends_with('.')),
                )
            }
            (
                Pattern::Directory {
                    lexical, canonical, ..
                },
                Target::Directory {
                    lexical: t,
                    canonical: res,
                },
            ) => {
                t.is_absolute()
                    && (t.starts_with(lexical)
                        || canonical
                            .as_ref()
                            .zip(res.as_ref())
                            .is_some_and(|(r, c)| c.starts_with(r)))
            }
            _ => false,
        }
    }
    fn matches_command(&self, c: &str) -> bool {
        self.action == Action::Bash
            && match &self.pattern {
                Pattern::Any => true,
                Pattern::Glob(g) => g.matches_command(c),
                Pattern::Regex(re) => re.is_match(c),
                _ => false,
            }
    }
    fn explicitly_allows_command(&self, c: &str) -> bool {
        self.action == Action::Bash
            && match &self.pattern {
                Pattern::Glob(g) => g.is_exact() && g.pattern == c,
                Pattern::Regex(re) => re.is_match(c),
                _ => false,
            }
    }
}

impl Subject {
    /// Marks a shell command as text typed into a terminal, which prefix
    /// allow rules do not approve (`Invocation::terminal_input`).
    pub(crate) fn mark_terminal(&mut self, terminal: bool) {
        if let Target::Shell(sh) = &mut self.target {
            sh.requires_explicit_allow |= terminal;
        }
    }
    pub(super) fn new(a: Action, r: &Resource, wd: Option<&Path>) -> Self {
        Self::resolve(a, r, wd, &mut resolve_path)
    }
    pub(crate) fn resolve(
        action: Action,
        resource: &Resource,
        wd: Option<&Path>,
        resolve: &mut PathResolver<'_>,
    ) -> Self {
        let target = match (&action, resource) {
            (Action::Bash, Resource::Command(c)) => Target::Shell(ShellCommand::new(c, wd)),
            (_, Resource::Path(p)) if is_file_action(&action) => {
                path_candidates(Path::new(p), wd, resolve)
            }
            (Action::ExternalDirectory, _) => {
                let p = PathBuf::from(grant_directory(&resource.pattern()));
                Target::Directory {
                    lexical: normalize(&p),
                    canonical: p.is_absolute().then(|| resolve(&p).ok()).flatten(),
                }
            }
            (Action::Mcp, _) => Target::Text(normalize_mcp(&resource.pattern())),
            (Action::WebFetch, _) => {
                let raw = resource.pattern();
                let host = http_host(&raw).map(str::to_ascii_lowercase);
                Target::Url { raw, host }
            }
            _ if is_file_action(&action) => Target::Unspecified,
            _ => Target::Text(resource.pattern()),
        };
        Self { action, target }
    }
}

/// Actions every mode allows unless a rule says otherwise. Starting a subagent changes nothing
/// itself: what the subagent does is checked call by call.
pub(crate) fn runs_unasked(a: &Action) -> bool {
    matches!(a, Action::Read | Action::Grep | Action::Glob | Action::Task)
}

pub(crate) fn is_file_action(a: &Action) -> bool {
    matches!(a, Action::Read | Action::Grep | Action::Glob | Action::Edit) || a.as_str() == "write"
}

pub(crate) fn resolve_once(
    paths: &mut HashMap<OsString, Result<PathBuf, Unresolved>>,
    p: &Path,
    can: &dyn Fn(&Path) -> Result<PathBuf, Unresolved>,
) -> Result<PathBuf, Unresolved> {
    if let Some(r) = paths.get(p.as_os_str()) {
        return r.clone();
    }
    let r = can(p);
    paths.insert(p.as_os_str().to_owned(), r.clone());
    r
}

fn clean_absolute(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| c == Component::ParentDir)
}

fn path_candidates(path: &Path, wd: Option<&Path>, resolve: &mut PathResolver<'_>) -> Target {
    let base = wd.map(|w| {
        if w.is_absolute() {
            Cow::Borrowed(w)
        } else {
            Cow::Owned(absolutize(w))
        }
    });
    let absolute = base
        .as_ref()
        .map_or_else(|| absolutize(path), |b| b.join(path));
    let (lexical, mut spellings) = (normalize(&absolute), Vec::with_capacity(4));
    let mut push = |p: &Path| {
        let (abs, txt) = (p.is_absolute(), p.to_string_lossy());
        if !spellings
            .iter()
            .any(|(a, t)| *a == abs && t == txt.as_ref())
        {
            spellings.push((abs, txt.into_owned()));
        }
    };
    if let Some(b) = &base {
        let rel = if clean_absolute(b) {
            lexical.strip_prefix(b.as_ref())
        } else {
            lexical.strip_prefix(normalize(b))
        };
        if let Ok(r) = rel {
            push(r);
        }
    } else if path.is_relative() {
        push(&normalize(path));
    }
    push(&lexical);
    let mut canonical = resolve(&absolute);
    if lexical != absolute {
        if let Ok(raw) = &canonical {
            if let Some(b) = &base
                && let Ok(cb) = resolve(b)
                && let Ok(r) = raw.strip_prefix(cb)
            {
                push(r);
            }
            push(raw);
        }
        canonical = resolve(&lexical);
    }
    if let Ok(cp) = &canonical {
        let cbase = match base {
            Some(b) => resolve(&b).ok(),
            None if path.is_relative() => std::env::current_dir().ok(),
            None => None,
        };
        if let Some(b) = cbase
            && let Ok(r) = cp.strip_prefix(b)
        {
            push(r);
        }
        push(cp);
    }
    Target::Paths {
        spellings,
        canonical,
    }
}

impl ShellCommand {
    fn new(cmd: &str, wd: Option<&Path>) -> Self {
        // Bash reads `\r` and a blank after a here-document delimiter, so
        // the analysis sees the command untrimmed.
        let full = cmd.trim();
        let a = shell_ast::analyze(cmd);
        Self {
            full: full.into(),
            units: a.units,
            inner_units: a.inner,
            files: a.files,
            workdir: wd.map(Path::to_path_buf),
            requires_explicit_allow: !a.literal,
            unanalyzable: a.unanalyzable,
        }
    }
    fn targets(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.full.as_str())
            .chain(self.units.iter().map(String::as_str))
            .chain(self.inner_units.iter().map(String::as_str))
    }
    /// The rule on files that a literal word of this command names. A `Read` rule covers every
    /// argument, since most programs read what they are given; the rules on changes cover what
    /// the shell itself writes. This stops plain `cat .env`; a path that is built at run time,
    /// or opened by a script, passes.
    fn named_file<'a>(&self, tier: &'a RuleTier) -> Option<&'a ParsedRule> {
        let [read, edit, write] = [Action::Read, Action::Edit, Action::custom("write")].map(|a| {
            let rules = tier.for_action(&a).iter();
            // A rule on every file is about the file tools, not about every command.
            rules
                .filter(|r| {
                    matches!(&r.pattern, Pattern::Glob(g)
                        if g.pattern.contains(|c| !matches!(c, '*' | '/')))
                })
                .collect::<Vec<_>>()
        });
        if read.is_empty() && edit.is_empty() && write.is_empty() {
            return None;
        }
        self.files.iter().find_map(|word| {
            let mut rules = if word.written {
                edit.iter().chain(&write)
            } else {
                read.iter().chain(&[])
            }
            .peekable();
            rules.peek()?;
            // `--file=.env` names `.env`, `of=.env` too.
            let texts = [
                Some(word.text.as_str()),
                word.text.split_once('=').map(|x| x.1),
            ];
            let targets: Vec<_> = texts
                .into_iter()
                .flatten()
                .filter(|t| !t.is_empty())
                .map(|t| {
                    let path = match (t.strip_prefix("~/"), std::env::var_os("HOME")) {
                        (Some(rest), Some(home)) => Path::new(&home).join(rest),
                        _ => PathBuf::from(t),
                    };
                    path_candidates(&path, self.workdir.as_deref(), &mut resolve_path)
                })
                .collect();
            rules
                .find(|r| targets.iter().any(|t| r.matches_target(t)))
                .copied()
        })
    }
    fn is_compound(&self) -> bool {
        self.requires_explicit_allow || self.units.len() > 1 || !self.inner_units.is_empty()
    }
    fn allowed_by(&self, rules: &[ParsedRule]) -> bool {
        rules
            .iter()
            .any(|r| r.explicitly_allows_command(&self.full))
            || (!self.requires_explicit_allow
                && !self.units.is_empty()
                && self
                    .units
                    .iter()
                    .all(|u| rules.iter().any(|r| r.matches_command(u))))
    }
    pub(crate) fn group_prefix(&self) -> Option<String> {
        if self.is_compound()
            || self.units.as_slice() != [self.full.as_str()]
            || self.full.contains([
                '`', '$', '<', '>', '|', ';', '&', '\n', '\r', '\\', '\'', '"', '(', ')', '#', '*',
                '?', '[', ']', '{', '}',
            ])
        {
            return None;
        }
        let mut w = self.full.split_ascii_whitespace();
        let exe = w.next().filter(|x| !x.contains('='))?;
        let sub = w.next().filter(|x| {
            x.starts_with(|c: char| c.is_ascii_alphabetic())
                && x.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
        Some(sub.map_or_else(|| format!("{exe} *"), |s| format!("{exe} {s} *")))
    }
}

fn dns_name(host: &str) -> bool {
    host.split('.').all(|l| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn http_host(url: &str) -> Option<&str> {
    let (scheme, tail) = url.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || url.contains('\\')
        || url.bytes().any(|b| b.is_ascii_control())
    {
        return None;
    }
    let auth = tail.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    let host = match auth.split_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        Some(_) => return None,
        None => auth,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    dns_name(host).then_some(host)
}

fn normalize_mcp(n: &str) -> String {
    if n == "*" || n.starts_with("mcp__") {
        n.into()
    } else {
        format!("mcp__{}", n.replace(':', "__"))
    }
}

pub fn format_rule_for_grant(action: Action, pattern: &str) -> String {
    let name = match action {
        Action::Bash => "Bash",
        Action::Read | Action::Grep => "Read",
        Action::Edit => "Edit",
        Action::WebFetch => "WebFetch",
        Action::WebSearch => "WebSearch",
        Action::Skill => "Skill",
        Action::Mcp if pattern != "*" => return normalize_mcp(pattern),
        Action::Mcp => "Mcp",
        Action::ExternalDirectory => return format!("ExternalDir({})", grant_directory(pattern)),
        Action::Tool => "Tool",
        Action::Task => "Task",
        _ if action.as_str() == "write" => "Write",
        _ => return format!("Tool({})", action.as_str()),
    };
    format!("{name}({pattern})")
}

/// The tool that starts subagents.
const TASK_TOOL: &str = "task";

/// The name that rules written before a tool was renamed use for it.
fn former_tool_name(name: &str) -> Option<&'static str> {
    (name == "repl-mode__run").then_some("code-mode__run")
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RuleTier(pub(crate) HashMap<Action, Vec<ParsedRule>>);

impl RuleTier {
    fn compile(sels: &[String]) -> Result<Self, PermissionRuleError> {
        let mut t = Self::default();
        for s in sels {
            let r = ParsedRule::parse(s)?;
            t.0.entry(r.action.clone()).or_default().push(r);
        }
        Ok(t)
    }
    pub(crate) fn for_action(&self, a: &Action) -> &[ParsedRule] {
        self.0.get(a).map_or(&[], Vec::as_slice)
    }
    pub(crate) fn matches(&self, subs: &[Subject]) -> bool {
        self.matching(subs, true).is_some()
    }
    fn matching(&self, subs: &[Subject], restrictive: bool) -> Option<&ParsedRule> {
        subs.iter().find_map(|s| {
            let aliased = match &s.action {
                Action::Grep | Action::Glob => self.for_action(&Action::Read),
                a if a.as_str() == "write" => self.for_action(&Action::Edit),
                // A rule on every subagent also covers the call of the tool that starts them.
                Action::Tool if matches!(&s.target, Target::Text(t) if t == TASK_TOOL) => {
                    self.for_action(&Action::Task)
                }
                _ => &[],
            };
            self.for_action(&s.action).iter().chain(aliased).find(|r| {
                (restrictive
                    && r.action == Action::Bash
                    && matches!(&s.target, Target::Shell(sh) if sh.unanalyzable))
                    || r.matches_target(&s.target)
            })
        })
    }
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self::with_mode(PermissionModel::Default)
    }
}
impl PermissionPolicy {
    pub fn compile(spec: PermissionRuleSpec) -> Result<Self, PermissionRuleError> {
        let dirs = spec
            .additional_directories
            .iter()
            .map(|p| {
                if !p.is_absolute() {
                    return Err(PermissionRuleError::Directory(
                        p.clone(),
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "expected an absolute path",
                        ),
                    ));
                }
                p.canonicalize()
                    .map_err(|e| PermissionRuleError::Directory(p.clone(), e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            deny: RuleTier::compile(&spec.deny)?,
            ask: RuleTier::compile(&spec.ask)?,
            allow: RuleTier::compile(&spec.allow)?,
            spec,
            additional_directories: dirs,
        })
    }
    getters! { pub fn default_mode -> PermissionModel: |s| s.spec.default_mode; }
    /// A policy without rules that runs in mode `m`.
    pub fn with_mode(m: PermissionModel) -> Self {
        Self::compile(PermissionRuleSpec {
            default_mode: m,
            ..Default::default()
        })
        .unwrap_or_else(|e| unreachable!("an empty permission spec compiles: {e}"))
    }
    pub fn resolve_subject_path(p: &Path) -> Option<PathBuf> {
        resolve_path(p).ok()
    }
    pub(crate) fn decision(&self, m: PermissionModel, subs: &[Subject]) -> Option<Mode> {
        self.decision_with_rules(m, subs, |_, _| {})
    }
    fn deny_rule(&self, m: PermissionModel, subs: &[Subject]) -> Option<(&ParsedRule, bool)> {
        if m == PermissionModel::Bypass && self.spec.bypass_ignores_deny {
            return None;
        }
        self.deny
            .matching(subs, false)
            .map(|rule| (rule, false))
            .or_else(|| self.deny.matching(subs, true).map(|rule| (rule, true)))
            .or_else(|| self.denied_file(subs).map(|rule| (rule, false)))
    }
    /// The deny rule on a file that a shell command among `subs` names.
    pub(crate) fn denied_file(&self, subs: &[Subject]) -> Option<&ParsedRule> {
        subs.iter().find_map(|s| match &s.target {
            Target::Shell(sh) => sh.named_file(&self.deny),
            _ => None,
        })
    }
    pub(super) fn deny_reason(&self, m: PermissionModel, subs: &[Subject]) -> Option<String> {
        let (rule, analysis_failed) = self.deny_rule(m, subs)?;
        let detail = if analysis_failed {
            " because static shell analysis failed (syntax error or unsupported shell construct)"
        } else {
            ""
        };
        Some(format!("blocked by deny rule {}{detail}", rule.selector))
    }
    pub(crate) fn decision_with_rules(
        &self,
        m: PermissionModel,
        subs: &[Subject],
        mut matched: impl FnMut(&str, &str),
    ) -> Option<Mode> {
        if let Some((r, _)) = self.deny_rule(m, subs) {
            matched("deny", &r.selector);
            return Some(Mode::Deny);
        }
        if let Some(r) = self.ask.matching(subs, true) {
            matched("ask", &r.selector);
            return Some(m.resolve_ask());
        }
        if subs
            .iter()
            .any(|s| matches!(&s.target, Target::Shell(sh) if sh.unanalyzable))
        {
            return Some(m.resolve_ask());
        }
        let compound = || {
            subs.iter().filter_map(|s| match &s.target {
                Target::Shell(sh) if sh.is_compound() => Some(sh),
                _ => None,
            })
        };
        let rules = self.allow.for_action(&Action::Bash);
        if compound().next().is_some() {
            if !compound().all(|sh| sh.allowed_by(rules)) {
                return None;
            }
            for sh in compound() {
                if let Some(r) = rules.iter().find(|r| r.explicitly_allows_command(&sh.full)) {
                    matched("allow", &r.selector);
                } else {
                    for u in &sh.units {
                        if let Some(r) = rules.iter().find(|r| r.matches_command(u)) {
                            matched("allow", &r.selector);
                        }
                    }
                }
            }
            Some(Mode::Allow)
        } else {
            let r = self.allow.matching(subs, false)?;
            matched("allow", &r.selector);
            Some(Mode::Allow)
        }
    }
    fn live_decision(&self, m: PermissionModel, subs: &[Subject]) -> Option<Mode> {
        if subs
            .iter()
            .any(|s| matches!(s.target, Target::Directory { .. }))
            && let Some(p) = self.refresh_selectors(&mut resolve_path)
        {
            return p.decision(m, subs);
        }
        self.decision(m, subs)
    }
    pub(crate) fn refresh_selectors(&self, resolve: &mut PathResolver<'_>) -> Option<Self> {
        let mut upd: Option<Self> = None;
        for (idx, tier) in [&self.deny, &self.ask, &self.allow].into_iter().enumerate() {
            for (pos, r) in tier
                .for_action(&Action::ExternalDirectory)
                .iter()
                .enumerate()
            {
                let Pattern::Directory { raw, canonical, .. } = &r.pattern else {
                    continue;
                };
                let res = resolve(raw).ok();
                if *canonical != res {
                    let next = upd.get_or_insert_with(|| self.clone());
                    if let Some(Pattern::Directory { canonical: c, .. }) =
                        [&mut next.deny, &mut next.ask, &mut next.allow][idx]
                            .0
                            .get_mut(&Action::ExternalDirectory)
                            .and_then(|v| v.get_mut(pos))
                            .map(|r| &mut r.pattern)
                    {
                        *c = res;
                    }
                }
            }
        }
        upd
    }
    pub(crate) fn resource_rule(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        wd: Option<&Path>,
        terminal: bool,
    ) -> Option<Mode> {
        let mut sub = Subject::new(a.clone(), r, wd);
        sub.mark_terminal(terminal);
        self.live_decision(m, &[sub])
    }
    pub(crate) fn resource_fallback(&self, m: PermissionModel, a: &Action, r: &Resource) -> Mode {
        if *a == Action::ExternalDirectory
            && let Resource::Path(t) = r
            && let p = Path::new(grant_directory(t))
            && clean_absolute(p)
            && resolve_path(p).is_ok_and(|res| {
                self.spec
                    .additional_directories
                    .iter()
                    .filter_map(|d| resolve_path(d).ok())
                    .any(|d| res.starts_with(d))
            })
        {
            return Mode::Allow;
        }
        m.fallback(runs_unasked(a), *a == Action::Edit || a.as_str() == "write")
    }
    pub fn evaluate_resource(&self, a: &Action, r: &Resource, wd: Option<&Path>) -> Mode {
        let m = self.default_mode();
        self.resource_rule(m, a, r, wd, false)
            .unwrap_or_else(|| self.resource_fallback(m, a, r))
    }
    pub fn evaluate_invocation(&self, inv: &Invocation, wd: Option<&Path>) -> InvocationDecision {
        self.invocation_decision(self.default_mode(), inv, wd)
    }
    pub(crate) fn invocation_decision(
        &self,
        m: PermissionModel,
        inv: &Invocation,
        wd: Option<&Path>,
    ) -> InvocationDecision {
        let (a, r) = inv.permission();
        let mode = self
            .live_decision(m, &invocation_subjects(inv, wd))
            .unwrap_or_else(|| {
                if a == Action::Tool {
                    m.fallback(
                        inv.fallback == Mode::Allow,
                        inv.operation()
                            .is_some_and(|op| op == Action::Edit || op.as_str() == "write"),
                    )
                } else {
                    self.resource_fallback(m, &a, &r)
                }
            });
        InvocationDecision {
            mode,
            subject: inv.primary.clone(),
        }
    }
    pub(crate) fn combined_resource(
        &self,
        m: PermissionModel,
        a: &Action,
        r: &Resource,
        inv: Option<&Invocation>,
        wd: Option<&Path>,
    ) -> Mode {
        let mut subs = vec![Subject::new(a.clone(), r, wd)];
        if let Some(i) = inv {
            subs.extend(invocation_subjects(i, wd));
        }
        self.live_decision(m, &subs).unwrap_or_else(|| {
            if let Some(i) = inv
                && matches!(a, Action::Custom(_))
                && i.fallback == Mode::Allow
            {
                m.fallback(true, false)
            } else {
                self.resource_fallback(m, a, r)
            }
        })
    }
}

pub(super) fn invocation_subjects(inv: &Invocation, wd: Option<&Path>) -> Vec<Subject> {
    let mut p = HashMap::new();
    resolved_invocation_subjects(inv, wd, &mut |x| resolve_once(&mut p, x, &resolve_path))
}

pub(crate) fn resolved_invocation_subjects(
    inv: &Invocation,
    wd: Option<&Path>,
    resolve: &mut PathResolver<'_>,
) -> Vec<Subject> {
    let mut subs: Vec<_> = inv
        .subjects
        .iter()
        .map(|s| {
            let (a, r) = s.permission();
            let mut sub = Subject::resolve(a, &r, wd, resolve);
            sub.mark_terminal(inv.terminal);
            sub
        })
        .collect();
    if let Some((a, r)) = &inv.resource {
        subs.push(Subject::resolve(a.clone(), r, wd, resolve));
    } else if inv.primary.target == PermissionTarget::Tool
        && let Some(action) = inv.operation()
    {
        subs.push(Subject {
            action,
            target: Target::Unspecified,
        });
    }
    subs
}

#[cfg(test)]
mod tests {
    use super::{Action, ParsedRule, ShellCommand};
    use hya_domain::domain::Resource;

    #[test]
    fn rules_with_the_former_name_of_a_tool_still_match() {
        let matches = |rule: &str, tool: &str| {
            ParsedRule::parse(rule)
                .is_ok_and(|r| r.matches(&Action::Tool, &Resource::Tool(tool.into()), None))
        };
        for rule in [
            "code-mode__run",
            "Tool(code-mode__*)",
            "Tool(repl-mode__run)",
        ] {
            assert!(matches(rule, "repl-mode__run"), "{rule}");
        }
        assert!(!matches("Tool(repl-mode__run)", "code-mode__run"));
        assert!(!matches("Tool(code-mode__run)", "other__run"));
    }

    #[test]
    fn literal_command_keeps_the_shell_command_contract() {
        for cmd in [
            "git diff --stat",
            "git diff --stat\n",
            "  git diff --stat  ",
        ] {
            let sh = ShellCommand::new(cmd, None);
            assert_eq!(sh.full, "git diff --stat", "{cmd:?}");
            assert_eq!(sh.units, ["git diff --stat"], "{cmd:?}");
            assert!(sh.inner_units.is_empty(), "{cmd:?}");
            assert!(!sh.requires_explicit_allow && !sh.unanalyzable, "{cmd:?}");
            assert_eq!(sh.group_prefix().as_deref(), Some("git diff *"), "{cmd:?}");
        }

        let chain = ShellCommand::new("git diff a && git status", None);
        assert_eq!(chain.units, ["git diff a", "git status"]);
        assert!(chain.is_compound() && !chain.requires_explicit_allow);
        assert_eq!(chain.group_prefix(), None);

        let dynamic = ShellCommand::new("git diff $(git rev-parse HEAD)", None);
        assert!(dynamic.requires_explicit_allow && !dynamic.unanalyzable);
        assert!(
            dynamic
                .inner_units
                .iter()
                .any(|u| u == "git rev-parse HEAD")
        );
        assert_eq!(dynamic.group_prefix(), None);
    }
}
