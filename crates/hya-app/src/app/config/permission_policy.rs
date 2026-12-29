//! User-local permission rules and Project trust.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Deserializer};
use sha2::{Digest as _, Sha256};

use crate::tool::{
    Action, ParsedRule, PermissionModel as PM, PermissionPolicy, PermissionRuleSpec,
    SessionPermissionMode as SM,
};

pub(crate) use crate::engine::catalog_scope::canonical_project_path as canonical_path;
pub use crate::tool::{ProjectTrust, ProjectTrustStatus};
use ProjectTrust as PT;

super::str_enum!(pub enum RuleBucket { Deny => "deny", Ask => "ask", Allow => "allow" });

pub(crate) const DEFAULT_PERMISSIONS_TOML: &str =
    "#:schema https://hya.ed-aisys.com/schema/v3/permissions.json\nschema_version = 1\n";

fn parse_mode<'de, D: Deserializer<'de>>(d: D) -> Result<SM, D::Error> {
    let s = String::deserialize(d)?;
    SM::parse(&s).ok_or_else(|| {
        serde::de::Error::custom(format!(
            "invalid permission mode {s:?}; expected default, accept_edits, plan, dont_ask, bypass, Auto, or a bundle mode <bundle-id>/<mode-id>"
        ))
    })
}
fn opt_mode<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SM>, D::Error> {
    parse_mode(d).map(Some)
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsFile {
    /// Attached only to a launch-local snapshot. Never accepted from the file.
    #[serde(skip)]
    launch_trust: ProjectTrustStatus,
    pub schema_version: u32,
    // An explicit "default" must win over a non-interactive fallback.
    #[serde(default, deserialize_with = "opt_mode")]
    pub default_mode: Option<SM>,
    #[serde(default)]
    pub bypass_ignores_deny: bool,
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub(super) remembered: Vec<RememberedRule>,
    #[serde(default)]
    pub additional_directories: Vec<PathBuf>,
    #[serde(default)]
    pub(crate) presets: BTreeMap<String, PermissionPresetConfig>,
    #[serde(default)]
    pub projects: BTreeMap<String, ProjectPermissionsConfig>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PermissionPresetConfig {
    #[serde(deserialize_with = "opt_mode")]
    pub default_mode: Option<SM>,
    pub bypass_ignores_deny: Option<bool>,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
    pub additional_directories: Vec<PathBuf>,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectPermissionsConfig {
    pub trust: ProjectTrustStatus,
    pub updated_at: Option<String>,
    #[serde(deserialize_with = "opt_mode")]
    pub default_mode: Option<SM>,
    pub bypass_ignores_deny: Option<bool>,
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
    pub(super) remembered: Vec<RememberedRule>,
    pub additional_directories: Vec<PathBuf>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RememberedRule {
    pub(super) rule: String,
    pub(crate) action: Action,
    pattern: Option<String>,
}
#[derive(Debug)]
pub struct ProjectTrustSnapshot {
    pub canonical_path: PathBuf,
    pub trust: ProjectTrustStatus,
    pub detected_artifacts: Vec<String>,
}
#[derive(Debug, Default)]
pub struct RootsTrust {
    pub has_blocked: bool,
    pub trusted_all_roots: Vec<PathBuf>,
    pub undecided_roots: Vec<PathBuf>,
}
pub(super) fn rem_pat(rule: &str) -> Option<(&str, &str)> {
    rule.strip_suffix(')')?
        .split_once('(')
        .filter(|(t, p)| !t.is_empty() && !p.is_empty())
}

impl RememberedRule {
    pub(crate) fn selector(&self) -> anyhow::Result<(&str, bool)> {
        let (tool, pat) = rem_pat(&self.rule)
            .with_context(|| format!("invalid remembered permission rule {}", self.rule))?;
        let (sel, a) = (self.pattern.as_deref().unwrap_or(pat), self.action.as_str());
        ensure!(
            self.pattern.is_none() || matches!(self.action, Action::Tool | Action::Mcp),
            "alternate selector requires a Tool or Mcp rule"
        );
        let norm = (a == "bash_simple" && tool == "Bash" && pat.ends_with(" *"))
            || matches!(
                (a, tool),
                ("bash_exact", "Bash") | ("websearch_exact", "WebSearch")
            )
            || (a == "webfetch_origin" && tool == "WebFetch" && pat.ends_with("/*"));
        let exact = if self.action == Action::ExternalDirectory {
            !pat.contains('\\')
                && ParsedRule::parse(&crate::tool::format_rule_for_grant(
                    Action::ExternalDirectory,
                    pat,
                ))
                .is_ok()
        } else {
            !sel.is_empty() && !sel.contains('*')
        };
        ensure!(
            norm || exact,
            "invalid remembered permission rule {}",
            self.rule
        );
        Ok((sel, norm))
    }
}

impl PermissionsFile {
    pub(crate) fn remembered<'a>(
        &'a self,
        roots: &[PathBuf],
    ) -> anyhow::Result<Vec<&'a RememberedRule>> {
        if roots.is_empty() {
            return Ok(self.remembered.iter().collect());
        }
        let mut out = Vec::new();
        for r in roots {
            if let Some(p) = self.projects.get(&project_key(r)?) {
                out.extend(&p.remembered);
            }
        }
        Ok(out)
    }
}

pub(super) fn project_key(path: &Path) -> anyhow::Result<String> {
    canonical_path(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("Project root is not a UTF-8 path: {}", path.display()))
}

pub(super) fn parse(raw: &str) -> anyhow::Result<PermissionsFile> {
    let mut f: PermissionsFile = super::toml_input::parse_toml_err(raw, "permissions.toml")?;
    ensure!(
        f.schema_version == 1,
        "permissions.toml requires schema_version = 1"
    );
    let mut entries = Vec::new();
    for (k, v) in std::mem::take(&mut f.projects) {
        ensure!(
            Path::new(&k).is_absolute(),
            "expected an absolute Project root: {k}"
        );
        // A stale recorded root must not make the whole file unusable; it stays inert.
        let c = project_key(Path::new(&k)).unwrap_or_else(|e| {
            tracing::warn!(project = %k, "keeping unresolvable Project root as recorded: {e:#}");
            k.clone()
        });
        entries.push((k, c, v));
    }
    // An exact canonical key wins over other keys that now resolve to the same root.
    entries.sort_by_key(|(k, c, _)| k != c);
    for (k, c, v) in entries {
        let key = if f.projects.contains_key(&c) {
            tracing::warn!(project = %k, root = %c, "ignoring permissions table that resolves to an already recorded Project root");
            k
        } else {
            c
        };
        ensure!(
            f.projects.insert(key.clone(), v).is_none(),
            "multiple permissions tables use Project key {key}"
        );
    }
    Ok(f)
}

pub(super) fn read(path: &Path) -> anyhow::Result<(Option<fs::Metadata>, String)> {
    use std::io::Read as _;
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, DEFAULT_PERMISSIONS_TOML.into()));
        }
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let (meta, mut raw) = (f.metadata()?, String::new());
    f.read_to_string(&mut raw)
        .with_context(|| format!("read {}", path.display()))?;
    Ok((Some(meta), raw))
}

fn recorded_trust(f: &PermissionsFile, canon: &Path) -> ProjectTrustStatus {
    let at = |p: &Path| p.to_str().and_then(|k| f.projects.get(k))?.trust;
    if canon.ancestors().any(|p| at(p) == Some(PT::None)) {
        Some(PT::None)
    } else {
        at(canon)
    }
}

pub(crate) fn inspect_trust_snapshot(
    f: &PermissionsFile,
    dir: &Path,
) -> anyhow::Result<ProjectTrustSnapshot> {
    let (canon, mut detected_artifacts) = (canonical_path(dir)?, Vec::new());
    for a in [
        ".hya/config.toml",
        ".hya/config.local.toml",
        ".hya/tool-priority.toml",
        ".hya/bundles",
        ".hya/plugins",
        ".hya/commands",
        ".hya/skills",
        ".agents/skills",
    ] {
        if canon.join(a).try_exists()? {
            detected_artifacts.push(a.into());
        }
    }
    Ok(ProjectTrustSnapshot {
        trust: recorded_trust(f, &canon),
        canonical_path: canon,
        detected_artifacts,
    })
}

pub fn effective_roots_trust(f: &PermissionsFile, roots: &[PathBuf]) -> RootsTrust {
    roots_trust(f, roots, None)
}
pub fn runtime_roots_trust(f: &PermissionsFile, roots: &[PathBuf]) -> RootsTrust {
    roots_trust(f, roots, f.launch_trust)
}

fn roots_trust(f: &PermissionsFile, roots: &[PathBuf], ov: ProjectTrustStatus) -> RootsTrust {
    let mut res = RootsTrust::default();
    for root in roots {
        let Ok(canon) = canonical_path(root) else {
            res.has_blocked = true;
            continue;
        };
        let rec = recorded_trust(f, &canon);
        if rec.is_none() {
            res.undecided_roots.push(root.clone());
        }
        match if rec == Some(PT::None) {
            rec
        } else {
            ov.or(rec)
        } {
            Some(PT::None) => res.has_blocked = true,
            Some(PT::All) => res.trusted_all_roots.push(root.clone()),
            _ => {}
        }
    }
    res
}

pub(crate) fn path_is_blocked(f: &PermissionsFile, path: &Path) -> anyhow::Result<bool> {
    Ok(f.launch_trust == Some(PT::None)
        || recorded_trust(f, &canonical_path(path)?) == Some(PT::None))
}

/// Restrictiveness order used when Project roots select different modes.
fn mode_rank(m: &SM) -> u8 {
    match m {
        SM::Builtin(PM::DontAsk) => 0,
        SM::Builtin(PM::Plan) => 1,
        SM::Builtin(PM::Default) => 2,
        SM::Builtin(PM::AcceptEdits) => 3,
        // A bundle may approve anything that would prompt.
        SM::Bundle { .. } => 4,
        SM::Builtin(PM::Bypass) => 5,
    }
}

macro_rules! ext {
    ($s:expr, $x:expr) => {{
        $s.deny.extend_from_slice(&$x.deny);
        $s.ask.extend_from_slice(&$x.ask);
        $s.allow.extend_from_slice(&$x.allow);
        $s.additional_directories
            .extend_from_slice(&$x.additional_directories);
    }};
}

fn compile(mut spec: PermissionRuleSpec) -> anyhow::Result<PermissionPolicy> {
    let mut existing = Vec::new();
    for dir in spec.additional_directories {
        ensure!(
            dir.is_absolute(),
            "expected an absolute additional directory: {}",
            dir.display()
        );
        match fs::metadata(&dir) {
            Ok(m) => {
                ensure!(
                    m.is_dir(),
                    "additional directory is not a directory: {}",
                    dir.display()
                );
                existing.push(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(directory = %dir.display(), "skipping missing additional permission directory");
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("inspect additional directory {}", dir.display()));
            }
        }
    }
    spec.additional_directories = existing;
    Ok(PermissionPolicy::compile(spec)?)
}

/// Process-local mode selection. Resolve the fallback with each policy snapshot
/// so a preset, project or reload can still narrow an unattended run.
#[derive(Debug, Default, Clone, Copy)]
pub enum RuntimePermissionMode {
    #[default]
    Configured,
    Headless,
    Override(PM),
}

impl RuntimePermissionMode {
    pub(crate) fn compile(
        self,
        file: &PermissionsFile,
        preset: Option<&str>,
        roots: &[PathBuf],
    ) -> anyhow::Result<PermissionPolicy> {
        compile(permission_spec(file, preset, roots, self)?)
    }
}

pub(crate) fn compile_effective_policy(
    f: &PermissionsFile,
    preset: Option<&str>,
    roots: &[PathBuf],
    cli: Option<PM>,
) -> anyhow::Result<PermissionPolicy> {
    compile(effective_permission_spec(f, preset, roots, cli)?)
}

pub fn effective_permission_spec(
    f: &PermissionsFile,
    preset: Option<&str>,
    roots: &[PathBuf],
    cli: Option<PM>,
) -> anyhow::Result<PermissionRuleSpec> {
    permission_spec(
        f,
        preset,
        roots,
        cli.map_or(
            RuntimePermissionMode::Configured,
            RuntimePermissionMode::Override,
        ),
    )
}

fn permission_spec(
    f: &PermissionsFile,
    preset: Option<&str>,
    roots: &[PathBuf],
    mode: RuntimePermissionMode,
) -> anyhow::Result<PermissionRuleSpec> {
    let project_trust = (!roots.is_empty()).then(|| {
        let t = runtime_roots_trust(f, roots);
        if t.has_blocked {
            PT::None
        } else if t.trusted_all_roots.len() == roots.len() {
            PT::All
        } else {
            PT::Limited
        }
    });
    let mut configured = f.default_mode.as_ref();
    let mut spec = PermissionRuleSpec {
        bypass_ignores_deny: f.bypass_ignores_deny,
        project_trust,
        ..Default::default()
    };
    ext!(spec, f);
    if let Some(name) = preset {
        let p = f
            .presets
            .get(name)
            .with_context(|| format!("unknown permission preset {name:?}"))?;
        configured = p.default_mode.as_ref().or(configured);
        spec.bypass_ignores_deny = p.bypass_ignores_deny.unwrap_or(spec.bypass_ignores_deny);
        ext!(spec, p);
    }
    let (mut p_mode, mut bypass) = (None, None);
    for root in roots {
        let proj = f.projects.get(&project_key(root)?);
        let rb = proj
            .and_then(|p| p.bypass_ignores_deny)
            .unwrap_or(spec.bypass_ignores_deny);
        bypass = Some(bypass.unwrap_or(true) && rb);
        if let Some(p) = proj {
            if let Some(m) = &p.default_mode {
                p_mode = Some(p_mode.map_or(m, |prev| {
                    if mode_rank(m) < mode_rank(prev) {
                        m
                    } else {
                        prev
                    }
                }));
            }
            ext!(spec, p);
        }
    }
    spec.bypass_ignores_deny = bypass.unwrap_or(spec.bypass_ignores_deny);
    spec.default_mode = match (mode, p_mode.or(configured)) {
        (RuntimePermissionMode::Override(m), _) | (_, Some(&SM::Builtin(m))) => m,
        // Without its bundle such a session asks, as in the default mode.
        (_, Some(m @ SM::Bundle { .. })) => {
            spec.default_bundle_mode = Some(m.as_wire());
            PM::Default
        }
        // A rule-only allowlist or approval policy relies on the ordinary
        // fallback. Never turn an explicit ask into an implicit approval.
        (RuntimePermissionMode::Headless, None) if spec.ask.is_empty() && spec.allow.is_empty() => {
            spec.bypass_ignores_deny = false;
            PM::Bypass
        }
        _ => PM::Default,
    };
    Ok(spec)
}

pub(super) fn validate(f: &PermissionsFile) -> anyhow::Result<()> {
    let mut spec = PermissionRuleSpec::default();
    ext!(spec, f);
    for p in f.presets.values() {
        ext!(spec, p);
    }
    for p in f.projects.values() {
        ext!(spec, p);
    }
    for r in f
        .remembered
        .iter()
        .chain(f.projects.values().flat_map(|p| &p.remembered))
    {
        r.selector()?;
    }
    compile(spec).map(|_| ())
}

#[derive(Clone, Debug, PartialEq)]
struct Stamp(Option<SystemTime>, [u8; 32]);
fn stamp(meta: Option<fs::Metadata>, raw: &str) -> Stamp {
    Stamp(
        meta.and_then(|m| m.modified().ok()),
        Sha256::digest(raw.as_bytes()).into(),
    )
}

#[derive(Debug)]
pub struct PermissionsStore {
    path: PathBuf,
    preset: Option<String>,
    /// Last load error; the snapshot then stays at the last valid file.
    state: Mutex<(Option<Stamp>, Arc<PermissionsFile>, Option<String>)>,
}

pub(super) fn parse_validated(
    raw: &str,
    path: &Path,
    preset: Option<&str>,
) -> anyhow::Result<PermissionsFile> {
    let f = parse(raw).with_context(|| format!("load {}", path.display()))?;
    validate(&f)
        .and_then(|()| compile_effective_policy(&f, preset, &[], None))
        .with_context(|| format!("validate {}", path.display()))?;
    Ok(f)
}

impl PermissionsStore {
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, (Option<Stamp>, Arc<PermissionsFile>, Option<String>)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn preset(&self) -> Option<&str> {
        self.preset.as_deref()
    }
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        Self::with_preset(path, None)
    }
    pub(crate) fn with_preset(path: PathBuf, preset: Option<String>) -> anyhow::Result<Self> {
        let (meta, raw) = read(&path)?;
        let snap = parse_validated(&raw, &path, preset.as_deref())?;
        Ok(Self {
            path,
            preset,
            state: Mutex::new((Some(stamp(meta, &raw)), Arc::new(snap), None)),
        })
    }
    /// Fork the active snapshot only for a different launch decision. Keep
    /// the last valid rules even when the file currently has a parse error.
    pub(crate) fn for_launch(self: &Arc<Self>, trust: ProjectTrustStatus) -> Arc<Self> {
        let state = self.lock();
        if state.1.launch_trust == trust {
            return Arc::clone(self);
        }
        let mut snapshot = (*state.1).clone();
        snapshot.launch_trust = trust;
        Arc::new(Self {
            path: self.path.clone(),
            preset: self.preset.clone(),
            state: Mutex::new((state.0.clone(), Arc::new(snapshot), state.2.clone())),
        })
    }
    pub fn snapshot(&self) -> Arc<PermissionsFile> {
        self.lock().1.clone()
    }
    pub(crate) fn load_error(&self) -> Option<String> {
        self.lock().2.clone()
    }
    pub(crate) fn reload_if_changed(&self) -> anyhow::Result<bool> {
        let mut st = self.lock();
        let (meta, raw) = read(&self.path).inspect_err(|e| {
            // Revalidate after a read failure even if the same contents return.
            st.0 = None;
            st.2 = Some(format!("{e:#}"));
        })?;
        let cur = stamp(meta, &raw);
        if st.0.as_ref() == Some(&cur) {
            return Ok(false);
        }
        let same = st.0.as_ref().is_some_and(|last| last.1 == cur.1);
        st.0 = Some(cur);
        if same {
            return Ok(false);
        }
        match parse_validated(&raw, &self.path, self.preset.as_deref()) {
            Ok(mut f) => {
                f.launch_trust = st.1.launch_trust;
                (st.1, st.2) = (Arc::new(f), None);
                Ok(true)
            }
            Err(e) => {
                st.2 = Some(format!("{e:#}"));
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_is_a_fallback_below_explicit_modes_and_rules() -> anyhow::Result<()> {
        use RuntimePermissionMode::{Configured, Headless, Override};
        for (config, expected) in [
            ("", PM::Bypass),
            ("default_mode = 'default'", PM::Default),
            ("default_mode = 'dont_ask'", PM::DontAsk),
            ("default_mode = 'plan'", PM::Plan),
            ("default_mode = 'accept_edits'", PM::AcceptEdits),
            ("default_mode = 'bypass'", PM::Bypass),
            ("ask = ['Bash(*)']", PM::Default),
            ("allow = ['Bash(git status *)']", PM::Default),
        ] {
            let f = parse(&format!("schema_version = 1\n{config}"))?;
            assert_eq!(
                Headless.compile(&f, None, &[])?.default_mode(),
                expected,
                "{config}"
            );
            assert_eq!(
                Override(PM::Bypass).compile(&f, None, &[])?.default_mode(),
                PM::Bypass
            );
        }
        let f =
            parse("schema_version = 1\nbypass_ignores_deny = true\ndeny = ['Bash(git push *)']")?;
        let spec = permission_spec(&f, None, &[], Headless)?;
        assert_eq!(spec.default_mode, PM::Bypass);
        assert!(!spec.bypass_ignores_deny);
        assert_eq!(spec.deny, ["Bash(git push *)"]);
        assert_eq!(
            Configured.compile(&f, None, &[])?.default_mode(),
            PM::Default
        );
        assert!(permission_spec(&f, None, &[], Override(PM::Bypass))?.bypass_ignores_deny);
        Ok(())
    }

    #[test]
    fn a_bundle_mode_can_be_the_default() -> anyhow::Result<()> {
        use RuntimePermissionMode::{Configured, Headless, Override};
        let f = parse(
            "schema_version = 1\ndefault_mode = 'Auto'\n[presets.own]\ndefault_mode = 'acme/policy/strict'\n[presets.plain]\ndefault_mode = 'dont_ask'\n",
        )?;
        for (preset, mode, bundle, builtin) in [
            (None, Configured, Some("hya/auto-review/auto"), PM::Default),
            // An explicit mode, so an unattended run does not fall back to bypass.
            (None, Headless, Some("hya/auto-review/auto"), PM::Default),
            (
                Some("own"),
                Headless,
                Some("acme/policy/strict"),
                PM::Default,
            ),
            (Some("plain"), Configured, None, PM::DontAsk),
            (None, Override(PM::Bypass), None, PM::Bypass),
        ] {
            let spec = permission_spec(&f, preset, &[], mode)?;
            assert_eq!(spec.default_bundle_mode.as_deref(), bundle, "{preset:?}");
            assert_eq!(spec.default_mode, builtin, "{preset:?}");
        }
        assert!(parse("schema_version = 1\ndefault_mode = 'automatic'\n").is_err());
        Ok(())
    }

    #[test]
    fn headless_resolves_project_and_preset_modes_on_reload() -> anyhow::Result<()> {
        use RuntimePermissionMode::Headless;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("permissions.toml");
        let store = PermissionsStore::open(path.clone())?;
        assert_eq!(
            Headless
                .compile(&store.snapshot(), None, &[])?
                .default_mode(),
            PM::Bypass
        );
        fs::write(
            &path,
            format!(
                "schema_version = 1\n[presets.review]\ndefault_mode = 'dont_ask'\n[projects.{:?}]\ndefault_mode = 'default'\ntrust = 'limited'\n",
                root.display().to_string()
            ),
        )?;
        store.reload_if_changed()?;
        let snap = store.snapshot();
        assert_eq!(
            Headless.compile(&snap, Some("review"), &[])?.default_mode(),
            PM::DontAsk
        );
        let spec = permission_spec(&snap, Some("review"), &[root], Headless)?;
        assert_eq!(spec.default_mode, PM::Default);
        assert_eq!(spec.project_trust, Some(PT::Limited));
        Ok(())
    }

    #[test]
    fn trust_and_effective_policy_rules() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let canon = dir.path().canonicalize()?;
        let f = parse(&format!(
            "schema_version = 1\ndeny = ['Bash(git push *)']\nallow = ['Bash(git status *)']\n[presets.review]\ndefault_mode = 'dont_ask'\n[projects.\"{}\"]\ntrust = 'all'\n",
            canon.display()
        ))?;
        let spec = effective_permission_spec(&f, Some("review"), &[canon], None)?;
        assert_eq!(spec.default_mode, PM::DontAsk);
        assert_eq!(spec.project_trust, Some(PT::All));
        Ok(())
    }

    #[test]
    fn unreadable_reload_reports_error_until_original_contents_return() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let perms = tmp.path().join("permissions.toml");
        let valid = "schema_version = 1\ndeny = ['Read(.env)']\n";
        fs::write(&perms, valid)?;
        let store = PermissionsStore::open(perms.clone())?;

        fs::write(&perms, b"schema_version = 1\n# caf\xe9\n")?;
        assert!(store.reload_if_changed().is_err());
        assert_eq!(store.snapshot().deny, ["Read(.env)"]);
        assert!(store.load_error().is_some_and(|e| e.contains("UTF-8")));

        fs::write(&perms, valid)?;
        store.reload_if_changed()?;
        assert_eq!(store.load_error(), None);
        assert_eq!(store.snapshot().deny, ["Read(.env)"]);
        Ok(())
    }

    #[test]
    fn invalid_reload_keeps_reporting_until_fixed() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let perms = tmp.path().join("permissions.toml");
        fs::write(&perms, "schema_version = 1\n")?;
        let store = PermissionsStore::open(perms.clone())?;
        fs::write(
            &perms,
            "schema_version = 1\ndeny = ['Bash(rm *)']\ndefualt_mode = 'ask'\n",
        )?;
        assert!(store.reload_if_changed().is_err());
        assert!(!store.reload_if_changed()?);
        assert!(
            store
                .load_error()
                .is_some_and(|e| e.contains("defualt_mode"))
        );
        assert!(store.snapshot().deny.is_empty());
        fs::write(&perms, "schema_version = 1\ndeny = ['Bash(rm *)']\n")?;
        assert!(store.reload_if_changed()?);
        assert_eq!(store.load_error(), None);
        assert_eq!(store.snapshot().deny, ["Bash(rm *)"]);
        Ok(())
    }
}
