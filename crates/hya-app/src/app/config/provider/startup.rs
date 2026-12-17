//! Bind parsed provider configuration to a live router and engine settings.
//! Discovery may continue after startup. Reading or editing the model file never calls this code.
use super::{
    ParsedConfig, PendingCatalogDiscovery, is_local, plan_one, prep_local, prepare_provider,
    resolve_providers_filtered, splice,
};
use crate::app::{
    config::{EngineSettings, compile_effective_policy, resolve_categories, resolve_mcp},
    model_cache as mc,
    provider_registry::ProviderKinds,
};
use crate::plugin::{config::PluginEntry, mcp::McpServerConfig};
use crate::provider::{ProviderCatalogSnapshot as Snap, ProviderRouter, ReasoningEffort};
use crate::tool::PermissionPolicy;
use hya_domain::domain::ModelRef;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub struct ResolvedConfig {
    pub router: ProviderRouter,
    pub catalog: Arc<Snap>,
    pub default_model: String,
    pub mcp: BTreeMap<String, McpServerConfig>,
    pub plugins: BTreeMap<String, PluginEntry>,
    pub default_agent: Option<String>,
    pub permission: PermissionPolicy,
    pub pending_discovery: Vec<PendingCatalogDiscovery>,
    pub settings: EngineSettings,
}

pub async fn resolve(
    parsed: ParsedConfig,
    kinds: &Arc<ProviderKinds>,
) -> anyhow::Result<ResolvedConfig> {
    let ParsedConfig {
        path,
        file,
        mut models,
        permissions_store,
    } = parsed;
    let permission = compile_effective_policy(
        &permissions_store.snapshot(),
        file.permission_preset.as_deref(),
        &[],
        None,
    )?;
    let mcp = resolve_mcp(&file)?;
    let (local, implicit_local) = prep_local(&mut models);
    let declared = resolve_providers_filtered(&models, file.provider_retry.as_ref(), None, true)?;
    let filtered_reg = declared.iter().any(|p| !is_local(&p.id));
    let (mut providers, mut plans) = (Vec::with_capacity(declared.len()), Vec::new());
    for p in declared {
        match prepare_provider(&p, kinds) {
            Ok((cred, pr)) => {
                let cached = cred.cached_models(&p.id);
                providers.push((p, cred, pr, cached));
            }
            Err(pl) => plans.push(pl),
        }
    }
    let mut fams = BTreeSet::from(["deepseek"]);
    if filtered_reg {
        for (p, _, pr, cached) in providers
            .iter()
            .filter(|(p, ..)| !implicit_local.contains(&p.id))
        {
            fams.extend([p.id.as_str(), pr.kind()]);
            fams.extend(
                p.models
                    .iter()
                    .filter_map(|m| kinds.protocol(&m.kind))
                    .map(|pr| pr.kind()),
            );
            fams.extend(
                cached
                    .iter()
                    .flatten()
                    .map(|r| r.id.trim())
                    .chain(p.models.iter().map(|m| m.id.as_str()))
                    .filter_map(|id| id.split_once('/').map(|(v, _)| v)),
            );
        }
    }
    // Dispatch the independent price-cache read before parsing models.dev.
    // Both snapshots must be available before planning provider routes.
    let ttl = models.catalog.refresh_ttl_hours;
    let (litellm, reg) = tokio::join!(
        biased;
        mc::startup_litellm(!providers.is_empty() && models.catalog.litellm, ttl),
        mc::startup_registry(filtered_reg && models.catalog.models_dev, ttl, Some(&fams)),
    );
    let (reg, litellm) = (reg.map(Arc::new), litellm.map(Arc::new));
    if filtered_reg {
        for (p, ..) in providers
            .iter_mut()
            .filter(|(p, ..)| !implicit_local.contains(&p.id))
        {
            p.registry.clone_from(&reg);
        }
    }
    let mut pending_discovery = Vec::new();
    for (mut p, cred, pr, cached) in providers {
        p.litellm.clone_from(&litellm);
        p.auth_disc = cached.is_some();
        let (cached, implicit, fetch) = (
            cached.unwrap_or_default(),
            implicit_local.contains(&p.id),
            local || !is_local(&p.id),
        );
        let pend = PendingCatalogDiscovery {
            provider_id: p.id.clone(),
            base_url: p.base_url.clone(),
            provider: p.clone(),
            kinds: Arc::clone(kinds),
            implicit,
            filtered_registry: !implicit && filtered_reg,
        };
        if implicit && cached.is_empty() && p.models.is_empty() {
            if fetch {
                pending_discovery.push(pend);
            }
            continue;
        }
        if !implicit && fetch && (cached.is_empty() || p.models.is_empty()) {
            pending_discovery.push(pend);
        }
        plans.push(plan_one(&p, &cred, &pr, &cached, None, kinds)?);
    }
    let live_ids: BTreeSet<_> = plans
        .iter()
        .flat_map(|pl| &pl.models)
        .map(|r| format!("{}/{}", r.provider_id, r.model_id))
        .collect();
    let req_def = match file.default_model.as_deref() {
        Some(v) if v.starts_with('@') => resolve_categories(&file)?
            .resolve_servable(v.trim_start_matches('@'), |m| {
                live_ids.contains(m.as_str().split_once('#').map_or(m.as_str(), |(b, _)| b))
            })
            .map(|r| r.model)
            .or_else(|| Some(ModelRef::new(v))),
        Some(v) => Some(ModelRef::new(v)),
        None => None,
    };
    let (router, catalog) = splice(None, &BTreeSet::new(), plans, req_def);
    if let Some(v) = file.reasoning.as_deref()
        && ReasoningEffort::parse(v).is_none()
    {
        anyhow::bail!("invalid global reasoning effort `{v}`");
    }
    Ok(ResolvedConfig {
        router,
        default_model: catalog.default_model().to_string(),
        catalog,
        mcp,
        default_agent: file.default_agent.clone(),
        plugins: file.plugins.clone(),
        permission,
        pending_discovery,
        settings: EngineSettings::from_file(path, file, Some(permissions_store)),
    })
}
