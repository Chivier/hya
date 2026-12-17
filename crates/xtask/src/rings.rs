//! Core rings (ADR-0040) and the dependency directions within the host.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, bail};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rings {
    r0: Vec<String>,
    r1: Vec<String>,
    r2: Vec<String>,
    entry: Vec<String>,
    #[serde(default)]
    host: BTreeMap<Host, Vec<String>>,
    clients: Vec<String>,
    bundle_sdk: Vec<String>,
    repo_tooling: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Host {
    Base,
    Contracts,
    Package,
    Catalog,
    Engine,
    Adapters,
    Support,
    Services,
    Handoff,
    Relay,
    Transport,
    Application,
}

impl Host {
    /// Only direct dependencies between different roles are permitted.
    fn may_depend_on(self, dependency: Self) -> bool {
        use Host::*;
        match self {
            Base | Support => false,
            Contracts => dependency == Base,
            Package | Catalog | Adapters => matches!(dependency, Base | Contracts),
            Engine => matches!(dependency, Base | Contracts | Catalog),
            Handoff | Relay => matches!(dependency, Base | Support),
            Transport => matches!(
                dependency,
                Base | Contracts | Engine | Support | Relay | Application
            ),
            Services => matches!(dependency, Base | Support | Package),
            Application => matches!(dependency, Base | Contracts | Package | Engine | Adapters),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Ring(u8),
    Host(Host),
    Entry,
    Client,
    BundleSdk,
    BusFacade,
    Domain,
    Protocol,
    NativeWire,
    Conformance,
    RepoTooling,
}

impl Place {
    fn may_depend_on(self, dep: Place) -> bool {
        match (self, dep) {
            (Place::BusFacade, dep) => dep == Place::BundleSdk,
            (Place::Domain | Place::Protocol, _) => false,
            (Place::NativeWire, Place::Domain | Place::Protocol) => true,
            (Place::BundleSdk, Place::NativeWire) | (Place::RepoTooling, _) => true,
            (
                Place::Entry,
                Place::Host(_)
                | Place::Ring(_)
                | Place::NativeWire
                | Place::Conformance
                | Place::Domain
                | Place::Protocol,
            ) => true,
            (Place::Entry, _) => false,
            (Place::Host(a), Place::Host(b)) => a.may_depend_on(b),
            (Place::Host(_), Place::Domain) => true,
            (Place::Host(Host::Support), Place::Protocol) => true,
            (Place::Host(Host::Adapters), Place::NativeWire | Place::Ring(1)) => true,
            (Place::Conformance, Place::NativeWire | Place::Ring(1)) => true,
            (Place::Conformance, _) | (_, Place::Conformance) => false,
            (Place::Host(Host::Relay | Host::Transport), Place::Ring(2)) => true,
            (Place::Host(Host::Application), Place::NativeWire | Place::Ring(2)) => true,
            (Place::Host(_), _) => false,
            (Place::BundleSdk | Place::NativeWire, _)
            | (_, Place::BundleSdk | Place::BusFacade) => false,
            (_, Place::NativeWire | Place::Protocol) => true,
            (Place::Ring(own), Place::Ring(other)) => other <= own,
            (Place::Ring(_), _) => false,
            (Place::Client, Place::Ring(_) | Place::Client) => true,
            (Place::Client, _) => false,
        }
    }
}

impl Rings {
    fn groups(&self) -> impl Iterator<Item = (&Vec<String>, Place)> {
        [
            (&self.r0, Place::Ring(0)),
            (&self.r1, Place::Ring(1)),
            (&self.r2, Place::Ring(2)),
            (&self.entry, Place::Entry),
            (&self.clients, Place::Client),
            (&self.bundle_sdk, Place::BundleSdk),
            (&self.repo_tooling, Place::RepoTooling),
        ]
        .into_iter()
        .chain(
            self.host
                .iter()
                .map(|(&role, dirs)| (dirs, Place::Host(role))),
        )
    }

    fn places(&self) -> BTreeMap<&str, Place> {
        self.groups()
            .flat_map(|(dirs, place)| {
                dirs.iter().map(move |d| {
                    (
                        d.as_str(),
                        if d == "crates/hya-bus" {
                            Place::BusFacade
                        } else if d == "crates/hya-domain" {
                            Place::Domain
                        } else if matches!(
                            d.as_str(),
                            "crates/hya-proto-build" | "crates/hya-protojson"
                        ) {
                            Place::Protocol
                        } else if d == "crates/hya-native-v3-wire" {
                            Place::NativeWire
                        } else if d == "crates/hya-abi-v3-conformance" {
                            Place::Conformance
                        } else {
                            place
                        },
                    )
                })
            })
            .collect()
    }
}

pub fn violations(
    root: &Path,
    rings: &Rings,
) -> anyhow::Result<BTreeMap<String, BTreeSet<String>>> {
    let places = rings.places();
    let mapped: usize = rings.groups().map(|(dirs, _)| dirs.len()).sum();
    if mapped != places.len() {
        bail!("a directory is mapped to more than one ring in [rings]");
    }
    let missing: Vec<_> = places
        .keys()
        .copied()
        .filter(|d| !root.join(d).is_dir())
        .collect();
    if !missing.is_empty() {
        bail!("mapped [rings] directories do not exist on disk: {missing:?}");
    }

    let mut dirs = Vec::new();
    for parent in ["crates", "packages"] {
        let pd = root.join(parent);
        if !pd.is_dir() {
            continue;
        }
        for e in std::fs::read_dir(&pd)? {
            let e = e?;
            if e.file_type()?.is_dir() {
                dirs.push(format!("{parent}/{}", e.file_name().to_string_lossy()));
            }
        }
    }
    let unmapped: Vec<_> = dirs
        .iter()
        .filter(|d| !places.contains_key(d.as_str()))
        .collect();
    if !unmapped.is_empty() {
        bail!("not in any [rings] group: {unmapped:?}");
    }

    let (mut by_crate, mut manifests) = (BTreeMap::new(), Vec::new());
    for dir in dirs.iter().filter(|d| d.starts_with("crates/")) {
        let m = root.join(dir).join("Cargo.toml");
        if !m.is_file() {
            continue;
        }
        let v: toml::Value = toml::from_str(&std::fs::read_to_string(&m)?)
            .with_context(|| format!("parse {}", m.display()))?;
        if let Some(n) = v
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            by_crate.insert(n.to_owned(), places[dir.as_str()]);
        }
        manifests.push((dir.clone(), v));
    }
    let workspace = root.join("Cargo.toml");
    let inherited = if workspace.is_file() {
        let manifest: toml::Value = toml::from_str(&std::fs::read_to_string(&workspace)?)?;
        manifest
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default()
    } else {
        toml::Table::new()
    };
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (dir, v) in manifests {
        let own = places[dir.as_str()];
        let dep_keys: &[&str] = if own == Place::BundleSdk {
            &["dependencies", "build-dependencies", "dev-dependencies"]
        } else {
            &["dependencies", "build-dependencies"]
        };
        let mut tables: Vec<&toml::Table> = dep_keys
            .iter()
            .filter_map(|k| v.get(*k).and_then(toml::Value::as_table))
            .collect();
        if let Some(tgts) = v.get("target").and_then(toml::Value::as_table) {
            for tgt in tgts.values() {
                tables.extend(
                    dep_keys
                        .iter()
                        .filter_map(|k| tgt.get(*k).and_then(toml::Value::as_table)),
                );
            }
        }
        let mut bad = BTreeSet::new();
        for table in tables {
            for (k, spec) in table {
                let spec = if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                    inherited.get(k).unwrap_or(spec)
                } else {
                    spec
                };
                let name = spec
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(k);
                if let Some(&dep) = by_crate.get(name)
                    && !own.may_depend_on(dep)
                {
                    bad.insert(name.to_owned());
                }
            }
        }
        if !bad.is_empty() {
            found.insert(dir, bad);
        }
    }

    let (mut by_pkg, mut pkgs) = (BTreeMap::new(), Vec::new());
    for dir in dirs.iter().filter(|d| d.starts_with("packages/")) {
        let m = root.join(dir).join("package.json");
        if !m.is_file() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&m)?)?;
        if let Some(n) = v.get("name").and_then(serde_json::Value::as_str) {
            by_pkg.insert(n.to_owned(), places[dir.as_str()]);
        }
        pkgs.push((dir.clone(), v));
    }
    for (dir, v) in pkgs {
        let own = places[dir.as_str()];
        let mut bad = BTreeSet::new();
        for sec in ["dependencies", "optionalDependencies", "peerDependencies"] {
            if let Some(deps) = v.get(sec).and_then(serde_json::Value::as_object) {
                for (name, spec) in deps {
                    let dep = by_pkg.get(name).copied().or_else(|| {
                        let rel = spec.as_str()?.strip_prefix("file:")?;
                        let c = std::fs::canonicalize(root.join(&dir).join(rel)).ok()?;
                        let cr = std::fs::canonicalize(root).ok()?;
                        places
                            .get(
                                c.strip_prefix(&cr)
                                    .ok()?
                                    .to_string_lossy()
                                    .replace('\\', "/")
                                    .as_str(),
                            )
                            .copied()
                    });
                    if let Some(dp) = dep
                        && !own.may_depend_on(dp)
                    {
                        bad.insert(name.clone());
                    }
                }
            }
        }
        if !bad.is_empty() {
            found.entry(dir).or_default().extend(bad);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn facade_only_imports_the_sdk_and_stays_outside_host_code() {
        assert!(Place::BusFacade.may_depend_on(Place::BundleSdk));
        for place in [
            Place::Entry,
            Place::Host(Host::Application),
            Place::Host(Host::Transport),
            Place::NativeWire,
            Place::Domain,
            Place::Protocol,
            Place::Ring(1),
        ] {
            assert!(!Place::BusFacade.may_depend_on(place));
            assert!(!place.may_depend_on(Place::BusFacade));
        }
        assert!(!Place::BundleSdk.may_depend_on(Place::BusFacade));
    }

    #[test]
    fn host_rejects_peers_and_inherited_or_target_specific_back_edges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = |name: &str, deps: &str| {
            let folder = root.join("crates").join(name);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join("Cargo.toml"),
                format!("[package]\nname='{name}'\n{deps}"),
            )
            .unwrap();
            format!("crates/{name}")
        };
        std::fs::write(
            root.join("Cargo.toml"),
            r#"
            [workspace.dependencies]
            log_driver = {package="sqlite", path="crates/sqlite"}
        "#,
        )
        .unwrap();
        let rings = Rings {
            host: BTreeMap::from([
                (Host::Base, vec![manifest("domain_values", "")]),
                (
                    Host::Engine,
                    vec![manifest(
                        "turns",
                        r#"
                    [dependencies]
                    domain_values="1"
                    [target.'cfg(windows)'.build-dependencies]
                    log_driver.workspace=true
                "#,
                    )],
                ),
                (
                    Host::Adapters,
                    vec![
                        manifest(
                            "network",
                            r#"
                    [dependencies]
                    sibling={package="native",path="../native"}
                "#,
                        ),
                        manifest("native", ""),
                    ],
                ),
                (Host::Services, vec![manifest("sqlite", "")]),
                (Host::Package, vec![manifest("archive", "")]),
                (
                    Host::Transport,
                    vec![manifest(
                        "http",
                        r#"
                    [dependencies]
                    app="1"
                    backend_adapter={package="network",path="../network"}
                    [build-dependencies]
                    archive="1"
                    [dev-dependencies]
                    native="1"
                "#,
                    )],
                ),
                (
                    Host::Application,
                    vec![manifest(
                        "app",
                        r#"
                    [dependencies]
                    turns="1"
                    network="1"
                    [dev-dependencies]
                    log_driver.workspace=true
                "#,
                    )],
                ),
            ]),
            entry: vec![manifest(
                "cli",
                "[dependencies]\napp='1'\nsqlite='1'\nxtask='1'",
            )],
            repo_tooling: vec![manifest("xtask", "")],
            ..Rings::default()
        };
        let found = violations(root, &rings).unwrap();
        assert_eq!(
            found,
            BTreeMap::from([
                (
                    "crates/http".into(),
                    BTreeSet::from(["archive".into(), "network".into()])
                ),
                ("crates/turns".into(), BTreeSet::from(["sqlite".into()])),
                ("crates/network".into(), BTreeSet::from(["native".into()])),
                ("crates/cli".into(), BTreeSet::from(["xtask".into()])),
            ])
        );
    }

    #[test]
    fn ring_rules_and_violation_detection() {
        assert!(
            Place::BundleSdk.may_depend_on(Place::NativeWire)
                && !Place::BundleSdk.may_depend_on(Place::Ring(0))
        );
        assert!(
            Place::Ring(1).may_depend_on(Place::Ring(0))
                && !Place::Ring(0).may_depend_on(Place::Ring(1))
                && !Place::Ring(2).may_depend_on(Place::Client)
        );
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            violations(
                root,
                &Rings {
                    r0: vec!["crates/missing".into()],
                    ..Rings::default()
                }
            )
            .unwrap_err()
            .to_string()
            .contains("do not exist on disk")
        );
        let w = |rel: &str, s: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        w(
            "crates/inner/Cargo.toml",
            "[package]\nname=\"inner\"\n[target.'cfg(unix)'.dependencies]\nouter={path=\"../outer\"}\n",
        );
        w("crates/outer/Cargo.toml", "[package]\nname=\"outer\"\n");
        w(
            "packages/core-js/package.json",
            r#"{"name":"@demo/core-js","dependencies":{"@demo/client-ui":"workspace:*"}}"#,
        );
        w(
            "packages/client-ui/package.json",
            r#"{"name":"@demo/client-ui"}"#,
        );
        let found = violations(
            root,
            &Rings {
                r0: vec!["crates/inner".into()],
                r1: vec!["crates/outer".into(), "packages/core-js".into()],
                clients: vec!["packages/client-ui".into()],
                ..Rings::default()
            },
        )
        .unwrap();
        assert_eq!(
            found.get("crates/inner"),
            Some(&BTreeSet::from(["outer".into()]))
        );
        assert_eq!(
            found.get("packages/core-js"),
            Some(&BTreeSet::from(["@demo/client-ui".into()]))
        );
    }
}
