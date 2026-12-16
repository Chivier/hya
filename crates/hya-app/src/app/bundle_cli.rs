//! Bundle-contributed `hya` CLI commands and offline read-only native API dispatch.

use crate::app::installed_bundle_refresh::resolve_active_bundles;
use crate::bundle::PreparedRuntimeKind;
use crate::engine::BundleApiReply;
use anyhow::Context as _;
use serde_json::Value;
use std::path::PathBuf;

#[cfg(all(unix, feature = "native-v3"))]
mod native;

pub async fn invoke_read_only_bundle_api_for(
    bid: &str,
    aid: &str,
    body: Value,
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    flags: &super::RuntimeFlags,
    source: &super::InstalledSource,
) -> anyhow::Result<Option<BundleApiReply>> {
    invoke_offline(bid, aid, body, cwd, roots, flags, source, true).await
}
pub async fn invoke_stateless_bundle_api_for(
    bid: &str,
    aid: &str,
    body: Value,
    cwd: PathBuf,
    flags: &super::RuntimeFlags,
    source: &super::InstalledSource,
) -> anyhow::Result<Option<BundleApiReply>> {
    invoke_offline(bid, aid, body, cwd, Vec::new(), flags, source, false).await
}
#[allow(clippy::too_many_arguments)]
async fn invoke_offline(
    bid: &str,
    aid: &str,
    body: Value,
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    flags: &super::RuntimeFlags,
    source: &super::InstalledSource,
    read_only: bool,
) -> anyhow::Result<Option<BundleApiReply>> {
    let sel = super::config::builtin_selection_for(flags.bare, flags.bundles.as_deref())?;
    let active = resolve_active_bundles(&sel, flags.pure, source)
        .await
        .context("resolve active bundles")?;
    let catalog = active
        .installed
        .iter()
        .find(|c| c.bundle().identity().id == bid)
        .with_context(|| format!("bundle `{bid}` is not active"))?;
    let target = catalog.bundle();
    let Some(rt) = target
        .runtime()
        .filter(|rt| rt.kind == PreparedRuntimeKind::Native)
    else {
        return Ok(None);
    };
    crate::bundle::require_native_abi(bid, rt.abi_version)?;
    #[cfg(all(unix, feature = "native-v3"))]
    {
        let call = native::Invocation {
            aid,
            body,
            cwd,
            roots,
            read_only,
        };
        native::invoke(call, &active, catalog, flags, sel.is_bare()).await
    }
    #[cfg(not(all(unix, feature = "native-v3")))]
    {
        let _ = (aid, body, cwd, roots, read_only);
        anyhow::bail!(super::native_v3::unavailable(bid))
    }
}
