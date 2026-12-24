//! Unified bus access & mount policy combining:
//! 1. Administrator environment lock (`$HYA_BUS_POLICY`, highest precedence, fail-closed if set and invalid)
//! 2. Layered `[bus]` configuration (`config.toml` -> `profiles/*.toml` -> trusted `.hya/config.toml`)
//! 3. Trusted-scope default-allow for pre-declared `mounts.consumes` (undeclared probing denied unless allowed)
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use arc_swap::ArcSwap;
use serde::Deserialize;

use crate::app::config::bus_policy::EnforcedRoute;
use crate::app::config::{BusConfigFile, BusRouteAction, BusRouteRuleFile};
use crate::engine::hya_bus::{Access, Spec};
use crate::engine::mount_table::MountPolicyOverride;
use hya_domain::domain::SessionId;
use hya_domain::domain::hook_matcher::glob_match;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminPolicyFile {
    #[serde(default)]
    discover_only: bool,
    #[serde(default)]
    rules: Vec<Rule>,
    #[serde(default)]
    mounts: BTreeMap<String, AdminMountLock>,
    #[serde(default)]
    routes: Vec<BusRouteRuleFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdminMountLock {
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    disable: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    caller: String,
    provider: String,
    namespace: String,
    operation: String,
    major: u32,
    revision: u32,
    schema_sha256: String,
    #[serde(default)]
    session: Option<SessionId>,
}

type SessionGrants = HashMap<Spec, HashSet<Option<SessionId>>>;
type Providers = HashMap<String, SessionGrants>;

const MAX_POLICY_BYTES: u64 = 1024 * 1024;

/// Authorization decision for a bus route check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum RouteDecision {
    Allow,
    DiscoverOnly,
    Deny,
}

/// One provider about to be called.
#[derive(Clone, Copy)]
pub(in crate::app) struct Dispatch<'a> {
    pub(in crate::app) access: Access,
    pub(in crate::app) caller: &'a str,
    pub(in crate::app) provider: &'a str,
    pub(in crate::app) point: Option<&'a str>,
    pub(in crate::app) session: SessionId,
}

fn read_policy(path: &Path) -> anyhow::Result<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // A FIFO or device must not block the reload or feed unbounded data.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "policy path must be a regular file");
    anyhow::ensure!(
        meta.len() <= MAX_POLICY_BYTES,
        "policy file exceeds {MAX_POLICY_BYTES} bytes"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_POLICY_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_POLICY_BYTES,
        "policy file exceeds {MAX_POLICY_BYTES} bytes"
    );
    Ok(bytes)
}

#[derive(Default)]
pub(in crate::app) struct Rules {
    pub(in crate::app) discover_only: bool,
    /// True when `$HYA_BUS_POLICY` is set and failed to parse/load (fail closed).
    admin_failed_closed: bool,
    /// True when `$HYA_BUS_POLICY` is explicitly configured (enforces admin rule list).
    admin_active: bool,
    grants: HashMap<String, Providers>,
    admin_routes: Vec<BusRouteRuleFile>,
    admin_mounts: BTreeMap<String, (Option<String>, BTreeSet<String>)>,
    config_routes: Vec<BusRouteRuleFile>,
    config_mounts: BTreeMap<String, MountPolicyOverride>,
    /// Pre-declared `mounts.consumes` per caller bundle ID (mount points or `<ns>/<op>`).
    declared_consumes: HashMap<String, HashSet<String>>,
}

impl Rules {
    fn parse_admin(bytes: &[u8]) -> anyhow::Result<Self> {
        let file: AdminPolicyFile = serde_json::from_slice(bytes)?;
        let mut rules = Self {
            discover_only: file.discover_only,
            admin_failed_closed: false,
            admin_active: true,
            grants: HashMap::new(),
            admin_routes: file.routes,
            admin_mounts: file
                .mounts
                .into_iter()
                .map(|(point, lock)| (point, (lock.owner, lock.disable.into_iter().collect())))
                .collect(),
            config_routes: Vec::new(),
            config_mounts: BTreeMap::new(),
            declared_consumes: HashMap::new(),
        };
        for rule in file.rules {
            let mut digest = [0; 32];
            hex::decode_to_slice(rule.schema_sha256, &mut digest)?;
            anyhow::ensure!(
                rule.caller != rule.provider
                    && [&rule.caller, &rule.provider]
                        .into_iter()
                        .all(|s| !s.is_empty() && s.len() <= 128 && !s.contains('*')),
                "invalid hya-bus identities"
            );
            let spec = Spec {
                namespace: rule.namespace,
                operation: rule.operation,
                major: rule.major,
                revision: rule.revision,
                schema_sha256: digest,
            };
            spec.validate()?;
            rules
                .grants
                .entry(rule.caller)
                .or_default()
                .entry(rule.provider)
                .or_default()
                .entry(spec)
                .or_default()
                .insert(rule.session);
        }
        Ok(rules)
    }

    fn route_match(
        rules: &[BusRouteRuleFile],
        caller: &str,
        target: &str,
    ) -> Option<BusRouteAction> {
        // Last matching rule wins; explicit Deny always pierces if any deny matches.
        let mut matched = None;
        for rule in rules {
            if glob_match(&rule.caller, caller) && glob_match(&rule.target, target) {
                if rule.action == BusRouteAction::Deny {
                    return Some(BusRouteAction::Deny);
                }
                matched = Some(rule.action);
            }
        }
        matched
    }

    /// Whether a `deny` route in either source covers the target.
    fn denied(&self, caller: &str, target: &str) -> bool {
        [&self.admin_routes, &self.config_routes]
            .into_iter()
            .any(|rules| Self::route_match(rules, caller, target) == Some(BusRouteAction::Deny))
    }

    /// The rules as [`Self::permits`] and [`Self::route_decision`] apply them:
    /// the first match decides, and a `config_limit` match can only narrow it.
    /// Declared `mounts.consumes` apply after these and are not listed.
    pub(in crate::app) fn routes(&self) -> Vec<EnforcedRoute> {
        use BusRouteAction::{Allow, Deny, DiscoverOnly};
        let route = |caller: &str, target: &str, action, source| EnforcedRoute {
            caller: caller.to_owned(),
            target: target.to_owned(),
            action: match action {
                Allow if self.discover_only => DiscoverOnly,
                action => action,
            },
            source,
        };
        if self.admin_failed_closed {
            return vec![route("*", "*", Deny, "admin_env")];
        }
        let config = if self.admin_active {
            "config_limit"
        } else {
            "config"
        };
        // The last match wins within a layer, and any deny wins over all.
        let pick = |rules: &[BusRouteRuleFile], source, deny| -> Vec<_> {
            rules
                .iter()
                .rev()
                .filter(|r| (r.action == Deny) == deny)
                .map(|r| route(&r.caller, &r.target, r.action, source))
                .collect()
        };
        let exact: BTreeSet<_> = self
            .grants
            .iter()
            .flat_map(|(caller, providers)| {
                let specs = providers.values().flat_map(HashMap::keys);
                specs.map(move |s| (caller, format!("{}/{}", s.namespace, s.operation)))
            })
            .collect();
        let mut out = pick(&self.admin_routes, "admin_env", true);
        out.extend(pick(&self.config_routes, config, true));
        out.extend(
            exact
                .iter()
                .map(|(caller, target)| route(caller, target, Allow, "admin_rule")),
        );
        out.extend(pick(&self.admin_routes, "admin_env", false));
        if self.admin_active {
            out.push(route("*", "*", Deny, "admin_env"));
        }
        out.extend(pick(&self.config_routes, config, false));
        out
    }

    /// Whether an administrator rule names exactly this call.
    fn granted(&self, caller: &str, provider: &str, spec: &Spec, session: SessionId) -> bool {
        self.grants
            .get(caller)
            .and_then(|providers| providers.get(provider))
            .and_then(|specs| specs.get(spec))
            .is_some_and(|sessions| sessions.contains(&None) || sessions.contains(&Some(session)))
    }

    /// Evaluate live route decision for a mount point or contract target.
    ///
    /// Live `deny` rules (from `$HYA_BUS_POLICY` or `[bus.routes]`) pierce
    /// immediately on every dispatch. While `$HYA_BUS_POLICY` is set, only its
    /// own routes grant access. `[bus.routes]` can then only narrow them.
    pub(in crate::app) fn route_decision(
        &self,
        caller: &str,
        target_point: &str,
        declared_consume: bool,
    ) -> RouteDecision {
        if self.admin_failed_closed || self.denied(caller, target_point) {
            return RouteDecision::Deny;
        }
        let config = Self::route_match(&self.config_routes, caller, target_point);
        let action = if self.admin_active {
            match Self::route_match(&self.admin_routes, caller, target_point) {
                Some(BusRouteAction::Allow) => config.or(Some(BusRouteAction::Allow)),
                other => other,
            }
        } else {
            config.or_else(|| {
                let predeclared = declared_consume
                    || self
                        .declared_consumes
                        .get(caller)
                        .is_some_and(|targets| targets.contains(target_point));
                predeclared.then_some(BusRouteAction::Allow)
            })
        };
        match action {
            Some(BusRouteAction::Allow) if !self.discover_only => RouteDecision::Allow,
            Some(BusRouteAction::Allow | BusRouteAction::DiscoverOnly) => {
                RouteDecision::DiscoverOnly
            }
            Some(BusRouteAction::Deny) | None => RouteDecision::Deny,
        }
    }

    /// Whether the caller may discover this contract of `provider`.
    /// Use [`Self::permits`] to authorize a call.
    pub(in crate::app) fn allows(
        &self,
        caller: &str,
        provider: &str,
        spec: &Spec,
        session: SessionId,
    ) -> bool {
        let target = format!("{}/{}", spec.namespace, spec.operation);
        // Live deny rules pierce immediately even when an explicit grant exists.
        !self.admin_failed_closed
            && !self.denied(caller, &target)
            && (self.granted(caller, provider, spec, session)
                || self.route_decision(caller, &target, false) != RouteDecision::Deny)
    }

    /// Authorize one dispatch, by how the caller addressed the provider.
    /// The owner of a layer may delegate below it without declaring the
    /// mount in `mounts.consumes`, but no route may deny it. An exact grant
    /// stands in for a route to its contract, and outranks `discover_only`.
    pub(in crate::app) fn permits(&self, call: Dispatch<'_>, spec: Option<&Spec>) -> bool {
        if self.discover_only || self.admin_failed_closed {
            return false;
        }
        let contract = || spec.map(|s| format!("{}/{}", s.namespace, s.operation));
        let target = match (call.access, call.point) {
            (Access::Point | Access::Next, Some(point)) => Some(point.to_owned()),
            _ => contract(),
        };
        let Some(target) = target else {
            return false;
        };
        !self.denied(call.caller, &target)
            && (spec.is_some_and(|s| self.granted(call.caller, call.provider, s, call.session))
                || self.route_decision(call.caller, &target, call.access == Access::Next)
                    == RouteDecision::Allow)
    }

    /// Build effective `BusMountTable` policy overrides combining `[bus.mounts]`
    /// with highest-precedence `$HYA_BUS_POLICY` admin locks.
    /// An invalid policy file keeps the locks of the last valid one.
    pub(in crate::app) fn mount_policies(&self) -> BTreeMap<String, MountPolicyOverride> {
        let mut merged = self.config_mounts.clone();
        for (point, (admin_owner, admin_disable)) in &self.admin_mounts {
            let entry = merged.entry(point.clone()).or_default();
            if admin_owner.is_some() {
                entry.admin_owner = admin_owner.clone();
            }
            entry.disable.extend(admin_disable.iter().cloned());
        }
        merged
    }

    /// Whether `$HYA_BUS_POLICY` is set but could not be read or parsed.
    pub(in crate::app) fn failed_closed(&self) -> bool {
        self.admin_failed_closed
    }
}

pub(in crate::app) struct Policy {
    path: Option<PathBuf>,
    config: std::sync::Mutex<BusConfigFile>,
    consumes: std::sync::Mutex<HashMap<String, HashSet<String>>>,
    rules: ArcSwap<Rules>,
}

impl Policy {
    /// Unified `hya-bus` is always offered to runtime bundles.
    pub(in crate::app) fn enabled(&self) -> bool {
        true
    }

    /// Always true for runtime hosts: `CapabilityDirectory (16@2)` is always-on.
    pub(in crate::app) fn configured() -> bool {
        true
    }

    pub(in crate::app) fn from_env() -> Self {
        let path = std::env::var_os("HYA_BUS_POLICY")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self::from_path(path)
    }

    pub(in crate::app) fn from_path(path: Option<PathBuf>) -> Self {
        let policy = Self {
            path,
            config: std::sync::Mutex::default(),
            consumes: std::sync::Mutex::default(),
            rules: ArcSwap::default(),
        };
        policy.reload();
        policy
    }

    /// Apply merged `[bus]` config from `config.toml`/profiles/project layers
    /// and rebuild the live policy snapshot without dropping `$HYA_BUS_POLICY` locks.
    pub(in crate::app) fn apply_config(&self, config: BusConfigFile) {
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
        self.reload();
    }

    /// Register pre-declared `mounts.consumes` targets for all trusted callers.
    #[allow(dead_code)]
    pub(in crate::app) fn set_declared_consumes(&self, consumes: HashMap<String, HashSet<String>>) {
        *self
            .consumes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = consumes;
        self.reload();
    }

    /// Update pre-declared `mounts.consumes` targets for a single loaded bundle.
    pub(in crate::app) fn register_declared_consumes(
        &self,
        caller: &str,
        targets: HashSet<String>,
    ) {
        let mut map = self
            .consumes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if targets.is_empty() {
            map.remove(caller);
        } else {
            map.insert(caller.to_owned(), targets);
        }
        drop(map);
        self.reload();
    }

    pub(in crate::app) fn reload(&self) {
        let mut rules = match &self.path {
            Some(path) => {
                let parsed = (|| -> anyhow::Result<Rules> {
                    anyhow::ensure!(path.is_absolute(), "expected an absolute policy path");
                    let bytes = read_policy(path)?;
                    Rules::parse_admin(&bytes)
                })();
                parsed.unwrap_or_else(|_| {
                    tracing::warn!(
                        "invalid or unreadable HYA_BUS_POLICY, all hya-bus routes disabled"
                    );
                    Rules {
                        admin_failed_closed: true,
                        admin_active: true,
                        // A disabled provider must not return with a broken file.
                        admin_mounts: self.rules.load().admin_mounts.clone(),
                        ..Rules::default()
                    }
                })
            }
            None => Rules::default(),
        };
        let cfg = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        rules.config_routes = cfg.routes;
        rules.config_mounts = cfg
            .mounts
            .into_iter()
            .map(|(point, file)| {
                (
                    point,
                    MountPolicyOverride {
                        admin_owner: None,
                        owner: file.owner,
                        priority: file.priority,
                        order: file.order,
                        disable: file.disable.into_iter().collect(),
                    },
                )
            })
            .collect();
        rules.declared_consumes = self
            .consumes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.rules.store(rules.into());
    }

    pub(in crate::app) fn snapshot(&self) -> std::sync::Arc<Rules> {
        self.rules.load_full()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::config::BusMountPolicyFile;
    use serde_json::json;

    #[test]
    fn policy_reload_is_exact_and_fails_closed() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let session = SessionId::new();
        let spec = Spec {
            namespace: "demo/text".into(),
            operation: "normalize".into(),
            major: 1,
            revision: 2,
            schema_sha256: [1; 32],
        };
        let rule = json!({"caller":"demo/client","provider":"demo/server","namespace":spec.namespace,
            "operation":spec.operation,"major":1,"revision":2,"schema_sha256":hex::encode(spec.schema_sha256),
            "session":session});
        let policy = Policy::from_path(Some(file.path().to_owned()));
        std::fs::write(file.path(), json!({"rules":[rule]}).to_string())?;
        policy.reload();
        let initial = policy.snapshot();
        let check = |r: &Rules| r.allows("demo/client", "demo/server", &spec, session);
        assert!(check(&initial));
        assert!(!initial.allows("demo/client", "demo/server", &spec, SessionId::new()));
        assert!(!initial.allows("demo/other", "demo/server", &spec, session));
        assert!(!initial.allows("demo/client", "demo/shadow", &spec, session));
        assert!(!initial.allows(
            "demo/client",
            "demo/server",
            &Spec {
                schema_sha256: [2; 32],
                ..spec.clone()
            },
            session
        ));
        std::fs::write(file.path(), b"invalid")?;
        policy.reload();
        assert!(!check(&policy.snapshot()));
        assert!(check(&initial));
        Ok(())
    }

    #[test]
    fn a_broken_policy_file_keeps_the_last_mount_locks() -> anyhow::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let lock = |owner: &str| {
            let locks = json!({"hya.tool/read": {"owner": owner, "disable": ["acme/read"]}});
            std::fs::write(file.path(), json!({ "mounts": locks }).to_string())
        };
        lock("builtin")?;
        let policy = Policy::from_path(Some(file.path().to_owned()));
        let locked = |owner: &str, failed: bool| {
            // As a configuration reload does it.
            policy.apply_config(BusConfigFile::default());
            let rules = policy.snapshot();
            let read = &rules.mount_policies()["hya.tool/read"];
            assert_eq!(read.admin_owner.as_deref(), Some(owner));
            assert!(read.disable.contains("acme/read"));
            assert_eq!(rules.failed_closed(), failed);
        };
        locked("builtin", false);
        std::fs::write(file.path(), "{")?;
        locked("builtin", true);
        locked("builtin", true);
        lock("acme/other")?;
        locked("acme/other", false);
        // A valid file without locks lifts them.
        std::fs::write(file.path(), "{}")?;
        policy.reload();
        assert!(policy.snapshot().mount_policies().is_empty());
        Ok(())
    }

    #[test]
    fn predeclared_consumes_allowed_by_default_and_live_deny_pierces() {
        let policy = Policy::from_path(None);
        policy.set_declared_consumes(HashMap::from([(
            "hya/multi-agent".into(),
            HashSet::from(["hya.api/agent-channels".into()]),
        )]));
        let snap = policy.snapshot();
        assert_eq!(
            snap.route_decision("hya/multi-agent", "hya.api/agent-channels", false),
            RouteDecision::Allow
        );
        // Undeclared probing is denied by default.
        assert_eq!(
            snap.route_decision("hya/multi-agent", "hya.api/workspace-files", false),
            RouteDecision::Deny
        );
        // Live deny rule pierces immediately even for predeclared consumes.
        policy.apply_config(BusConfigFile {
            mounts: BTreeMap::from([(
                "hya.tool/read".into(),
                BusMountPolicyFile {
                    owner: Some("acme/read".into()),
                    ..BusMountPolicyFile::default()
                },
            )]),
            routes: vec![
                BusRouteRuleFile {
                    caller: "hya/multi-agent".into(),
                    target: "hya.api/agent-channels".into(),
                    action: BusRouteAction::Deny,
                },
                BusRouteRuleFile {
                    caller: "acme/inspector".into(),
                    target: "hya.api/workspace-files".into(),
                    action: BusRouteAction::Allow,
                },
            ],
        });
        let snap2 = policy.snapshot();
        assert_eq!(
            snap2.route_decision("hya/multi-agent", "hya.api/agent-channels", true),
            RouteDecision::Deny
        );
        assert_eq!(
            snap2.route_decision("acme/inspector", "hya.api/workspace-files", false),
            RouteDecision::Allow
        );
        assert_eq!(
            snap2.mount_policies()["hya.tool/read"].owner.as_deref(),
            Some("acme/read")
        );
    }

    /// Every hook that a built-in driver offers must be declared in its
    /// manifest, or the default policy hides it without an error.
    #[test]
    fn built_in_drivers_may_reach_the_hooks_they_offer() -> anyhow::Result<()> {
        use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};
        let policy = Policy::from_path(None);
        for (id, manifest, hooks) in [
            (
                "hya/goal",
                include_str!("../../../../../../bundle/builtin/goal/bundle.yaml"),
                &["evaluate"][..],
            ),
            (
                "hya/loop",
                include_str!("../../../../../../bundle/builtin/loop/bundle.yaml"),
                &["verifier", "planner", "should_stop"],
            ),
        ] {
            // The rest of the manifest needs the bundle's files.
            let consumes = manifest
                .split_once("\n  consumes:\n")
                .map_or("", |(_, s)| s);
            let manifest = format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: 1.0.0, \
                 publisher: hya }}\nmounts:\n  consumes:\n{consumes}"
            );
            let files = vec![SourceFile::new("bundle.yaml", manifest)];
            let catalog = prepare_package(BundleSource::new("manifest", files))?;
            let mounts = crate::bundle::effective_mounts(&catalog.bundles()[0]);
            let mut targets = HashSet::new();
            for consume in &mounts.consumes {
                targets.insert(consume.effective_point()?.canonical());
            }
            policy.register_declared_consumes(id, targets);
            for hook in hooks {
                let point = format!("hya.hook/{id}:{hook}");
                let decision = policy.snapshot().route_decision(id, &point, false);
                assert_eq!(decision, RouteDecision::Allow, "{point}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_layer_owner_delegates_without_consumes_until_a_policy_denies() -> anyhow::Result<()> {
        let session = SessionId::new();
        let policy = Policy::from_path(None);
        let point = "hya.api/files";
        let permits = |access| {
            policy.snapshot().permits(
                Dispatch {
                    access,
                    caller: "acme/top",
                    provider: "acme/base",
                    point: Some(point),
                    session,
                },
                None,
            )
        };
        assert!(permits(Access::Next));
        assert!(!permits(Access::Point), "probing needs a declared mount");
        let route = |action| {
            policy.apply_config(BusConfigFile {
                mounts: BTreeMap::new(),
                routes: vec![BusRouteRuleFile {
                    caller: "acme/top".into(),
                    target: point.into(),
                    action,
                }],
            });
        };
        route(BusRouteAction::Allow);
        assert!(permits(Access::Point));
        for action in [BusRouteAction::Deny, BusRouteAction::DiscoverOnly] {
            route(action);
            assert!(!permits(Access::Next));
        }
        let file = tempfile::NamedTempFile::new()?;
        let admin = |routes: serde_json::Value| -> anyhow::Result<bool> {
            std::fs::write(file.path(), json!({ "routes": routes }).to_string())?;
            Ok(Policy::from_path(Some(file.path().to_owned()))
                .snapshot()
                .permits(
                    Dispatch {
                        access: Access::Next,
                        caller: "acme/top",
                        provider: "acme/base",
                        point: Some(point),
                        session,
                    },
                    None,
                ))
        };
        assert!(!admin(json!([]))?, "an administrator list is exhaustive");
        assert!(admin(json!([
            {"caller": "acme/top", "target": point, "action": "allow"}
        ]))?);
        Ok(())
    }

    fn routes(rules: &[(&str, &str, BusRouteAction)]) -> BusConfigFile {
        BusConfigFile {
            mounts: BTreeMap::new(),
            routes: rules
                .iter()
                .map(|&(caller, target, action)| BusRouteRuleFile {
                    caller: caller.into(),
                    target: target.into(),
                    action,
                })
                .collect(),
        }
    }

    const POINT: &str = "demo/text/normalize";

    fn spec() -> Spec {
        Spec {
            namespace: "demo/text".into(),
            operation: "normalize".into(),
            major: 1,
            revision: 2,
            schema_sha256: [1; 32],
        }
    }

    fn executes(rules: &Rules, access: Access) -> bool {
        let call = Dispatch {
            access,
            caller: "demo/client",
            provider: "demo/server",
            point: Some(POINT),
            session: SessionId::new(),
        };
        rules.permits(call, Some(&spec()))
    }

    fn discovers(rules: &Rules) -> bool {
        rules.allows("demo/client", "demo/server", &spec(), SessionId::new())
    }

    const ACCESSES: [Access; 3] = [Access::Contract, Access::Point, Access::Next];

    #[test]
    fn config_routes_narrow_an_admin_policy_but_never_widen_it() -> anyhow::Result<()> {
        use BusRouteAction::{Allow, Deny, DiscoverOnly};
        let file = tempfile::NamedTempFile::new()?;
        let load = |admin: serde_json::Value, config| -> anyhow::Result<_> {
            std::fs::write(file.path(), admin.to_string())?;
            let policy = Policy::from_path(Some(file.path().to_owned()));
            policy.apply_config(routes(&[("*", "*", config)]));
            Ok(policy.snapshot())
        };
        let points = [POINT, "hya.api/files", "hya.hook/tool.execute.before"];
        for config in [Allow, DiscoverOnly] {
            let rules = load(json!({"rules": []}), config)?;
            for access in ACCESSES {
                assert!(!executes(&rules, access), "{access:?} {config:?}");
            }
            assert!(!discovers(&rules));
            for point in points {
                assert_eq!(
                    rules.route_decision("demo/client", point, false),
                    RouteDecision::Deny,
                    "{point} {config:?}"
                );
            }
        }
        let allow =
            json!({"routes": [{"caller": "demo/client", "target": "*", "action": "allow"}]});
        for (config, decision) in [
            (Allow, RouteDecision::Allow),
            (DiscoverOnly, RouteDecision::DiscoverOnly),
            (Deny, RouteDecision::Deny),
        ] {
            let rules = load(allow.clone(), config)?;
            for point in points {
                assert_eq!(rules.route_decision("demo/client", point, false), decision);
            }
            for access in ACCESSES {
                assert_eq!(executes(&rules, access), config == Allow, "{access:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn listed_routes_follow_the_enforced_precedence() -> anyhow::Result<()> {
        use BusRouteAction::{Allow, Deny, DiscoverOnly};
        let listed = |policy: &Policy| {
            let rows = policy.snapshot().routes();
            rows.into_iter()
                .map(|r| (r.caller, r.target, r.action, r.source))
                .collect::<Vec<_>>()
        };
        let row = |caller: &str, target: &str, action, source| {
            (caller.to_owned(), target.to_owned(), action, source)
        };
        let config = routes(&[
            ("demo/*", "demo/*", DiscoverOnly),
            ("*", "hya.api/*", Deny),
            ("demo/client", POINT, Allow),
        ]);
        let policy = Policy::from_path(None);
        policy.apply_config(config.clone());
        assert_eq!(
            listed(&policy),
            [
                row("*", "hya.api/*", Deny, "config"),
                row("demo/client", POINT, Allow, "config"),
                row("demo/*", "demo/*", DiscoverOnly, "config"),
            ]
        );

        // An administrator policy ends in a deny, so config rows grant nothing.
        let file = tempfile::NamedTempFile::new()?;
        let load = |admin: &str| -> anyhow::Result<_> {
            std::fs::write(file.path(), admin)?;
            let policy = Policy::from_path(Some(file.path().to_owned()));
            policy.apply_config(config.clone());
            Ok(listed(&policy))
        };
        assert_eq!(
            load("{}")?,
            [
                row("*", "hya.api/*", Deny, "config_limit"),
                row("*", "*", Deny, "admin_env"),
                row("demo/client", POINT, Allow, "config_limit"),
                row("demo/*", "demo/*", DiscoverOnly, "config_limit"),
            ]
        );
        let admin = json!({
            "discover_only": true,
            "rules": [{
                "caller": "demo/client", "provider": "demo/server", "namespace": "demo/text",
                "operation": "normalize", "major": 1, "revision": 2,
                "schema_sha256": hex::encode([1; 32]),
            }],
            "routes": [{"caller": "acme/*", "target": "*", "action": "allow"}],
        });
        assert_eq!(
            load(&admin.to_string())?,
            [
                row("*", "hya.api/*", Deny, "config_limit"),
                row("demo/client", POINT, DiscoverOnly, "admin_rule"),
                row("acme/*", "*", DiscoverOnly, "admin_env"),
                row("*", "*", Deny, "admin_env"),
                row("demo/client", POINT, DiscoverOnly, "config_limit"),
                row("demo/*", "demo/*", DiscoverOnly, "config_limit"),
            ]
        );
        assert_eq!(load("invalid")?, [row("*", "*", Deny, "admin_env")]);
        Ok(())
    }

    #[test]
    fn a_discover_only_route_blocks_calls_without_an_exact_grant() -> anyhow::Result<()> {
        use BusRouteAction::{Deny, DiscoverOnly};
        let policy = Policy::from_path(None);
        policy.apply_config(routes(&[("demo/client", POINT, DiscoverOnly)]));
        let rules = policy.snapshot();
        assert!(discovers(&rules));
        for access in ACCESSES {
            assert!(!executes(&rules, access), "{access:?}");
        }

        let file = tempfile::NamedTempFile::new()?;
        let route = json!([{"caller": "demo/client", "target": POINT, "action": "discover_only"}]);
        let grant = json!([{
            "caller": "demo/client", "provider": "demo/server", "namespace": "demo/text",
            "operation": "normalize", "major": 1, "revision": 2,
            "schema_sha256": hex::encode([1; 32]),
        }]);
        for (grants, executed) in [(json!([]), false), (grant, true)] {
            let admin = json!({"rules": grants, "routes": route});
            std::fs::write(file.path(), admin.to_string())?;
            let policy = Policy::from_path(Some(file.path().to_owned()));
            assert!(discovers(&policy.snapshot()));
            for access in ACCESSES {
                assert_eq!(executes(&policy.snapshot(), access), executed, "{access:?}");
            }
            policy.apply_config(routes(&[("demo/client", POINT, Deny)]));
            assert!(!discovers(&policy.snapshot()));
            for access in ACCESSES {
                assert!(!executes(&policy.snapshot(), access), "{access:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn routes_match_glob_patterns_of_callers_and_targets() {
        use BusRouteAction::{Allow, Deny};
        let policy = Policy::from_path(None);
        policy.apply_config(routes(&[
            ("acme/*", "hya.api/*", Allow),
            ("acme/*", "demo/*/normalize", Allow),
            ("*/guest", "hya.api/*", Deny),
        ]));
        let rules = policy.snapshot();
        for (caller, target, want) in [
            ("acme/a", "hya.api/files", RouteDecision::Allow),
            ("acme/a", "demo/text/normalize", RouteDecision::Allow),
            ("acme/guest", "hya.api/files", RouteDecision::Deny),
            ("acme/a", "hya.apis/files", RouteDecision::Deny),
            ("acme/a", "hya.hook/files", RouteDecision::Deny),
            ("acmes/a", "hya.api/files", RouteDecision::Deny),
        ] {
            assert_eq!(
                rules.route_decision(caller, target, false),
                want,
                "{caller} {target}"
            );
        }
    }

    #[test]
    fn policy_rejects_non_regular_and_oversized_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let oversized = dir.path().join("oversized.json");
        let file = std::fs::File::create(&oversized)?;
        file.set_len(MAX_POLICY_BYTES)?;
        assert_eq!(read_policy(&oversized)?.len() as u64, MAX_POLICY_BYTES);
        file.set_len(MAX_POLICY_BYTES + 1)?;
        assert!(read_policy(&oversized).is_err());
        drop(file);
        let policy = Policy::from_path(Some(oversized));
        assert!(policy.snapshot().grants.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let fifo = dir.path().join("policy.fifo");
            let raw = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
            // SAFETY: mkfifo reads the NUL-terminated path provided above.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
            let policy = Policy::from_path(Some(fifo));
            assert!(policy.snapshot().grants.is_empty());
        }
        Ok(())
    }
}
