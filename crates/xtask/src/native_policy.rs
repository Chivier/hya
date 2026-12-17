//! Native ABI lifecycle rules shared by generation and compatibility checks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use hya_native_v3_wire::lifecycle::{Interface, Ledger, Lifecycle, release_minor};
use hya_proto_build::dispatch::Service;
use serde::Deserialize;

pub(crate) const LEDGER_PATH: &str = "crates/hya-native-v3-wire/src/lifecycle.json";

pub(crate) struct Policy {
    ledger: Ledger,
}

impl Policy {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct Versions {
            version: String,
        }
        let v: Versions = toml::from_str(&fs::read_to_string(root.join("versions.toml"))?)?;
        let ver = semver::Version::parse(&v.version)?;
        ensure!(
            ver.major == 0,
            "expected a 0.x host release for the Native ABI v3 ledger"
        );
        let ledger: Ledger = serde_json::from_str(&fs::read_to_string(root.join(LEDGER_PATH))?)?;
        let (mut ids, mut names) = (BTreeSet::new(), BTreeSet::new());
        for e in &ledger.interfaces {
            ensure!(
                e.id != 0 && ids.insert(e.id) && names.insert(&e.name),
                "duplicate or zero interface in ledger: {} ({})",
                e.name,
                e.id
            );
            ensure!(e.revision > 0, "{} has a zero revision", e.name);
            let intro =
                check_lifecycle(e.lifecycle(), ver.minor).with_context(|| e.name.clone())?;
            let (mut mids, mut mnames) = (BTreeSet::new(), BTreeSet::new());
            for m in &e.methods {
                let name = format!("{}.{}", e.name, m.name);
                ensure!(
                    m.id != 0 && mids.insert(m.id) && mnames.insert(&m.name),
                    "duplicate or zero method in ledger: {name} ({})",
                    m.id
                );
                ensure!(
                    (1..=e.revision).contains(&m.revision),
                    "{name} invalid method revision {}",
                    m.revision
                );
                let mi = check_lifecycle(m.lifecycle(), ver.minor).with_context(|| name.clone())?;
                ensure!(mi >= intro, "{name} predates its interface");
            }
        }
        Ok(Self { ledger })
    }

    fn iface(&self, id: u32, name: &str) -> Option<&Interface> {
        self.ledger
            .interfaces
            .iter()
            .find(|r| r.id == id && r.name == name)
    }
    pub(crate) fn retired_interface(&self, id: u32, name: &str) -> bool {
        self.iface(id, name).is_some_and(|r| r.retired)
    }
    pub(crate) fn retired_method(&self, id: u32, name: &str, mid: u32, mname: &str) -> bool {
        self.iface(id, name).is_some_and(|r| {
            r.methods
                .iter()
                .any(|m| m.id == mid && m.name == mname && m.retired)
        })
    }

    pub(crate) fn reserved_fields(&self) -> &BTreeMap<String, Vec<i32>> {
        &self.ledger.reserved_fields
    }

    pub(crate) fn check_live(&self, live: &BTreeMap<u32, (String, Service)>) -> Result<()> {
        for (&id, (pkg, svc)) in live {
            let name = format!("{pkg}.{}", svc.name);
            let e = self
                .ledger
                .interfaces
                .iter()
                .find(|r| r.id == id)
                .with_context(|| format!("missing ledger entry for {name} (interface ID {id})"))?;
            ensure!(
                !e.retired,
                "reused retired interface ID {id} ({name}, formerly {})",
                e.name
            );
            ensure!(
                e.name == name,
                "ledger assignment differs for {name} (interface ID {id})"
            );
            let rev = svc
                .options
                .as_ref()
                .context("missing interface assignment")?
                .revision();
            ensure!(e.revision == rev, "{name} ledger revision must be {rev}");
            for m in &svc.methods {
                let opt = m.options.as_ref().context("missing method assignment")?;
                let row = e.methods.iter().find(|r| r.id == opt.id).with_context(|| {
                    format!(
                        "missing ledger entry for {name}.{} (method ID {})",
                        m.name, opt.id
                    )
                })?;
                ensure!(
                    !row.retired,
                    "reused retired method ID {} in {name}",
                    opt.id
                );
                ensure!(
                    row.name == m.name && row.revision == opt.revision(),
                    "ledger assignment differs for {name}.{} (method ID {})",
                    m.name,
                    opt.id
                );
            }
        }
        for e in self.ledger.interfaces.iter().filter(|e| !e.retired) {
            let (_, svc) = live.get(&e.id).with_context(|| {
                format!("ledger interface {} is absent without retirement", e.name)
            })?;
            for row in &e.methods {
                let present = svc
                    .methods
                    .iter()
                    .any(|m| m.options.as_ref().is_some_and(|a| a.id == row.id));
                ensure!(
                    present || row.retired,
                    "ledger method {}.{} is absent without retirement",
                    e.name,
                    row.name
                );
            }
        }
        Ok(())
    }
}

fn check_lifecycle(lc: Lifecycle<'_>, host_minor: u64) -> Result<u64> {
    let parse = |r: &str| {
        release_minor(r)
            .with_context(|| format!("expected canonical host release 0.<minor>.0, got {r}"))
    };
    let intro = parse(lc.introduced_in)?;
    ensure!(
        intro <= host_minor.saturating_add(1),
        "introduced_in is after the next shipping host minor"
    );
    match (lc.deprecated_in, lc.remove_after) {
        (Some(dep), Some(rem)) => {
            let (dep, rem) = (parse(dep)?, parse(rem)?);
            ensure!(
                (intro..=host_minor).contains(&dep),
                "deprecated_in must be between introduced_in and the current host minor"
            );
            ensure!(
                rem.checked_sub(dep).is_some_and(|d| d >= 3),
                "remove_after must be at least three host minor releases after deprecated_in"
            );
            ensure!(
                !lc.retired || host_minor > rem,
                "retirement requires a host release after 0.{rem}.0"
            );
        }
        (None, None) => ensure!(
            !lc.retired,
            "retirement requires deprecated_in and remove_after"
        ),
        _ => bail!("deprecated_in and remove_after must be set together"),
    }
    Ok(intro)
}
