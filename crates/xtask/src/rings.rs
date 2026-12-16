//! Core rings (ADR-0040): R0 <- R1 <- R2 dependency direction guard.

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
    clients: Vec<String>,
    bundle_sdk: Vec<String>,
    repo_tooling: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Ring(u8),
    Entry,
    Client,
    BundleSdk,
    BusFacade,
    Domain,
    NativeWire,
    RepoTooling,
}

impl Place {
    fn may_depend_on(self, dep: Place) -> bool {
        match (self, dep) {
            (Place::Domain, _) => false,
            // The public author entry can reach wire only through its SDK.
            (Place::BusFacade, dep) => dep == Place::BundleSdk,
            (Place::NativeWire, Place::Domain) => true,
            (Place::BundleSdk, Place::NativeWire) | (Place::RepoTooling | Place::Entry, _) => true,
            (Place::BundleSdk | Place::NativeWire, _)
            | (_, Place::BundleSdk | Place::BusFacade) => false,
            (_, Place::NativeWire) => true,
            (Place::Ring(own), Place::Ring(other)) => other <= own,
            (Place::Ring(_), _) => false,
            (Place::Client, Place::Ring(_) | Place::Client) => true,
            (Place::Client, _) => false,
        }
    }
}

impl Rings {
    fn places(&self) -> BTreeMap<&str, Place> {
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
        .flat_map(|(dirs, place)| {
            dirs.iter().map(move |d| {
                (
                    d.as_str(),
                    if d == "crates/hya-domain" {
                        Place::Domain
                    } else if d == "crates/hya-bus" {
                        Place::BusFacade
                    } else if d == "crates/hya-native-v3-wire" {
                        Place::NativeWire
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
    let mapped: usize = [
        &rings.r0,
        &rings.r1,
        &rings.r2,
        &rings.entry,
        &rings.clients,
        &rings.bundle_sdk,
        &rings.repo_tooling,
    ]
    .iter()
    .map(|d| d.len())
    .sum();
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
    fn bus_facade_has_only_one_inward_edge() {
        assert!(Place::BusFacade.may_depend_on(Place::BundleSdk));
        assert!(!Place::BundleSdk.may_depend_on(Place::BusFacade));
        for layer in [
            Place::Entry,
            Place::Domain,
            Place::NativeWire,
            Place::Ring(0),
            Place::Client,
        ] {
            assert!(!Place::BusFacade.may_depend_on(layer));
        }
        for layer in [
            Place::Domain,
            Place::NativeWire,
            Place::Ring(0),
            Place::Client,
        ] {
            assert!(!layer.may_depend_on(Place::BusFacade));
        }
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
