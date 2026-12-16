//! Retirement is an explicit update operation, never a side effect of listing or loading.
use std::collections::{BTreeMap, BTreeSet};

use crate::bundle::TrustTier;
use crate::bundle_tooling::{admin, registry::RegistryConfig};

use super::{FindBackend, refresh_daemon, refresh_other_profiles};

pub(crate) async fn check(
    selected: Option<&str>,
    registry: Option<&str>,
    db: &str,
    fb: &FindBackend,
) -> BTreeSet<String> {
    match reconcile(selected, registry, db, fb).await {
        Ok(ids) => ids,
        Err(e) => {
            eprintln!("warning: could not check official bundle retirements: {e:#}");
            BTreeSet::new()
        }
    }
}

async fn reconcile(
    selected: Option<&str>,
    registry: Option<&str>,
    db: &str,
    fb: &FindBackend,
) -> anyhow::Result<BTreeSet<String>> {
    let Some(local) = admin::existing_registry().await? else {
        return Ok(BTreeSet::new());
    };
    let (generation, installed) = local.installed_summaries().await?;
    let mut status: BTreeMap<_, _> = installed
        .into_iter()
        .filter(|(id, s)| {
            selected.is_none_or(|name| name == id) && s.trust_tier == TrustTier::Official
        })
        .map(|(id, _)| (id, false))
        .collect();
    if status.is_empty() {
        return Ok(BTreeSet::new());
    }
    let Some(client) = RegistryConfig::load()?
        .clients(registry)?
        .into_iter()
        .find(|c| c.is_official())
    else {
        return Ok(BTreeSet::new());
    };
    // Neither dropping out of a profile nor losing a target/version is retirement.
    // Require a valid full index and a missing manifest, not a fetch failure.
    let listed: BTreeSet<_> = client
        .index()
        .await?
        .bundles
        .into_iter()
        .map(|b| b.id)
        .collect();
    for (id, retired) in &mut status {
        *retired = !listed.contains(id) && client.bundle(id).await?.is_none();
    }
    let mut profiles: BTreeSet<_> = crate::app::config::state::profile_dbs()?
        .into_iter()
        .map(|(p, _)| p)
        .collect();
    profiles.insert(crate::app::config::state_profile()?);
    let changed = local
        .reconcile_retirements(generation, &profiles, &status)
        .await?;
    for id in &changed {
        eprintln!("{id} bundle is retired and has been disabled.");
        eprintln!("To keep using it: hya bundle enable {id}. To remove it: hya bundle remove {id}");
    }
    if let Some(first) = changed.first() {
        if let Err(e) = refresh_daemon(db, Some(first), fb).await {
            eprintln!("warning: cannot refresh retired bundles: {e:#}");
        }
        refresh_other_profiles(db, fb).await;
    }
    Ok(status
        .into_iter()
        .filter_map(|(id, retired)| retired.then_some(id))
        .collect())
}
