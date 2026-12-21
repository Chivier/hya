//! Durable control for per-Agent base-model preferences.

use std::collections::BTreeMap;
use std::sync::Arc;

use hya_api::v2 as pb;
use hya_domain::domain::{AgentName, ModelRef, OwnerRunId, now_millis};
use tokio::sync::Mutex;

use super::agent_model::{AgentModelControlError, AgentModelIdentity};
use super::control::ApiError;
use crate::app::agent_model_config::AgentModelConfigFiles;
use crate::engine::{
    AgentDefinition, AgentModelConfiguration, AgentOrigin, CategoryRegistry, RuntimeRegistry,
    SessionEngine, TurnBinding, resolve_configured_agent_model,
};
use crate::provider::{ModelRouting, ProviderModel};
use hya_session::store::application::AgentModelPreferences;
use hya_session::store::{AgentModelPreference, ModelEffortPreference};

type Res<T = ()> = Result<T, AgentModelControlError>;

#[derive(Clone)]
pub struct PersistentAgentModelControl {
    store: Arc<dyn AgentModelPreferences>,
    owner: OwnerRunId,
    runtime: Arc<RuntimeRegistry>,
    engine: Arc<SessionEngine>,
    categories: Arc<CategoryRegistry>,
    preferences: Arc<Mutex<BTreeMap<String, ModelRef>>>,
    configuration_files: Option<Arc<AgentModelConfigFiles>>,
    configuration: Arc<Mutex<AgentModelConfiguration>>,
}

async fn run_cfg_io<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Res<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AgentModelControlError::Configuration(e.into()))?
        .map_err(AgentModelControlError::Configuration)
}

impl PersistentAgentModelControl {
    pub async fn load(
        store: impl AgentModelPreferences + 'static,
        owner: OwnerRunId,
        runtime: Arc<RuntimeRegistry>,
        engine: Arc<SessionEngine>,
    ) -> Res<Self> {
        let prefs: BTreeMap<_, _> = store
            .list_agent_model_preferences()
            .await?
            .into_iter()
            .map(|r| {
                (
                    r.agent.as_str().into(),
                    ModelRef::new(format!("{}/{}", r.provider_id, r.model_id)),
                )
            })
            .collect();
        runtime.publish_agent_model_preferences(prefs.clone());
        Ok(Self {
            store: Arc::new(store),
            owner,
            runtime,
            engine,
            categories: Arc::new(CategoryRegistry::default()),
            preferences: Arc::new(Mutex::new(prefs)),
            configuration_files: None,
            configuration: Arc::new(Mutex::new(AgentModelConfiguration::default())),
        })
    }

    pub(crate) fn with_categories(mut self, cats: Arc<CategoryRegistry>) -> Self {
        self.categories = cats;
        self
    }

    pub async fn with_configuration(self, files: AgentModelConfigFiles) -> Res<Self> {
        let (r, router) = (files.clone(), self.engine.provider_router());
        let (cfg, eff) =
            run_cfg_io(move || r.load_with_efforts(|m| router.resolve(m).is_some())).await?;
        self.runtime.publish_agent_effort_configuration(eff);
        Ok(self.with_configuration_snapshot(files, cfg).await)
    }

    pub(crate) async fn with_configuration_snapshot(
        mut self,
        files: AgentModelConfigFiles,
        cfg: AgentModelConfiguration,
    ) -> Self {
        self.runtime.publish_agent_model_configuration(cfg.clone());
        *self.configuration.lock().await = cfg;
        self.configuration_files = Some(Arc::new(files));
        self
    }

    pub fn effective_model(
        &self,
        binding: &TurnBinding,
        id: &str,
        base: &ModelRef,
    ) -> Res<ModelRef> {
        let def = binding
            .resolve_agent(id)
            .filter(|d| d.stable_id == id)
            .ok_or_else(|| AgentModelControlError::UnknownAgent {
                agent_id: id.into(),
            })?;
        Ok(effective(
            &self.categories,
            self.engine.provider_router().as_ref(),
            base,
            binding.agent_model_preference(def.stable_id),
            &def,
        ))
    }

    pub async fn set(&self, b: &TurnBinding, id: &str, ident: Option<AgentModelIdentity>) -> Res {
        self.set_and_publish(b, id, ident).await.map(|_| ())
    }

    async fn set_and_publish(
        &self,
        b: &TurnBinding,
        id: &str,
        ident: Option<AgentModelIdentity>,
    ) -> Res<Option<ModelRef>> {
        let (mut prefs, def) = (
            Arc::clone(&self.preferences).lock_owned().await,
            def_of(b, id)?,
        );
        if let Some(m) = &ident {
            if b.configured_agent_model(id).is_some()
                || def.model_policy.model.is_some()
                || def.model_policy.category.is_some()
            {
                return Err(AgentModelControlError::ConfiguredAgent {
                    agent_id: id.into(),
                });
            }
            check_avail(&self.engine.provider_router().catalog(), m)?;
        }
        // Write and publish in one task: a caller dropped after the write is
        // queued must not leave the runtime behind the committed preference.
        let (store, owner, runtime, id) = (
            self.store.clone(),
            self.owner,
            Arc::clone(&self.runtime),
            id.to_owned(),
        );
        tokio::spawn(async move {
            let out = match ident {
                Some(m) => {
                    let mref = m.model_ref();
                    store
                        .upsert_agent_model_preference(
                            owner,
                            &AgentModelPreference {
                                agent: AgentName::new(&id),
                                provider_id: m.provider_id,
                                model_id: m.model_id,
                            },
                        )
                        .await?;
                    prefs.insert(id, mref.clone());
                    Some(mref)
                }
                None => {
                    store
                        .remove_agent_model_preference(owner, &AgentName::new(&id))
                        .await?;
                    prefs.remove(&id);
                    None
                }
            };
            runtime.publish_agent_model_preferences(prefs.clone());
            Ok(out)
        })
        .await?
    }

    pub async fn list_model_effort_preferences(&self) -> Res<Vec<ModelEffortPreference>> {
        Ok(self.store.list_model_effort_preferences().await?)
    }

    pub async fn set_model_effort_preference(&self, pid: &str, mid: &str, eff: &str) -> Res {
        if pid.trim().is_empty() || mid.trim().is_empty() {
            return Err(AgentModelControlError::InvalidRequest(
                "provider_id and model_id must not be empty".into(),
            ));
        }
        if eff.trim().is_empty() {
            self.store
                .clear_model_effort_preference(self.owner, pid, mid)
                .await?;
            return Ok(());
        }
        let parsed = check_effort(eff)?;
        let snap = self.engine.provider_catalog_snapshot();
        let router = self.engine.provider_router();
        let provider_kind = snap
            .providers()
            .iter()
            .find(|p| p.provider_id == pid)
            .map(|p| p.kind.as_str());
        let is_strict_variants = matches!(provider_kind, Some("openai-chatgpt" | "grok-build"));
        let is_grok_unsupported = provider_kind == Some("grok-build")
            && matches!(
                parsed,
                crate::provider::ReasoningEffort::Minimal
                    | crate::provider::ReasoningEffort::Max
                    | crate::provider::ReasoningEffort::Ultra
                    | crate::provider::ReasoningEffort::Persistent
            );
        let is_ultra_or_persistent = matches!(
            parsed,
            crate::provider::ReasoningEffort::Ultra | crate::provider::ReasoningEffort::Persistent
        );
        let router_models;
        let found_row = if let Some(r) = snap
            .models()
            .iter()
            .find(|r| r.provider_id == pid && r.model_id == mid)
        {
            Some(r)
        } else {
            router_models = router.catalog();
            router_models
                .iter()
                .find(|r| r.provider_id == pid && r.model_id == mid)
        };
        if is_grok_unsupported {
            return Err(AgentModelControlError::InvalidRequest(format!(
                "model `{pid}/{mid}` does not support `{}` reasoning effort",
                parsed.as_str()
            )));
        }
        if let Some(row) = found_row {
            let has_variant = row
                .reasoning_variants
                .iter()
                .any(|v| crate::provider::ReasoningEffort::parse(v) == Some(parsed));
            if is_strict_variants {
                if row.reasoning == Some(false) || !row.capabilities.reasoning_request {
                    return Err(AgentModelControlError::InvalidRequest(format!(
                        "model `{pid}/{mid}` does not support `{}` reasoning effort",
                        parsed.as_str()
                    )));
                }
                if !row.reasoning_variants.is_empty() && !has_variant {
                    return Err(AgentModelControlError::InvalidRequest(format!(
                        "model `{pid}/{mid}` does not support `{}` reasoning effort (supported: {})",
                        parsed.as_str(),
                        row.reasoning_variants.join(", ")
                    )));
                }
            } else if is_ultra_or_persistent
                && (row.reasoning == Some(false)
                    || !row.capabilities.reasoning_request
                    || !has_variant)
            {
                return Err(AgentModelControlError::InvalidRequest(
                    if row.reasoning_variants.is_empty() {
                        format!(
                            "model `{pid}/{mid}` does not support `{}` reasoning effort",
                            parsed.as_str()
                        )
                    } else {
                        format!(
                            "model `{pid}/{mid}` does not support `{}` reasoning effort (supported: {})",
                            parsed.as_str(),
                            row.reasoning_variants.join(", ")
                        )
                    },
                ));
            }
        }
        self.store
            .upsert_model_effort_preference(self.owner, pid, mid, parsed.as_str(), now_millis())
            .await?;
        Ok(())
    }

    pub async fn set_agent_effort(&self, id: &str, eff: Option<&str>) -> Res {
        match eff.map(str::trim).filter(|e| !e.is_empty()) {
            None => {
                self.store
                    .clear_agent_effort_preference(self.owner, id)
                    .await?;
            }
            Some(e) => {
                let parsed = check_effort(e)?;
                self.store
                    .upsert_agent_effort_preference(self.owner, id, parsed.as_str(), now_millis())
                    .await?;
            }
        }
        Ok(())
    }

    fn cfg_path(&self) -> String {
        self.configuration_files
            .as_ref()
            .map(|f| f.global_path().to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn states(&self, b: &TurnBinding, base: &ModelRef) -> Vec<pb::AgentModelState> {
        let (r, p) = (self.engine.provider_router(), self.cfg_path());
        let ms = r.catalog();
        b.agent_catalog()
            .all()
            .into_iter()
            .map(|a| {
                self.project(
                    b,
                    r.as_ref(),
                    &ms,
                    base,
                    b.agent_model_preference(a.stable_id),
                    a,
                    p.clone(),
                )
            })
            .collect()
    }

    pub async fn set_state(
        &self,
        b: &TurnBinding,
        id: &str,
        pref: Option<AgentModelIdentity>,
        base: &ModelRef,
    ) -> Result<pb::AgentModelState, ApiError> {
        let p = self.set_and_publish(b, id, pref).await?;
        let (a, r) = (def_of(b, id)?, self.engine.provider_router());
        Ok(self.project(
            b,
            r.as_ref(),
            &r.catalog(),
            base,
            p.as_ref(),
            a,
            self.cfg_path(),
        ))
    }

    pub async fn save_configuration(
        &self,
        b: &TurnBinding,
        id: &str,
        model: Option<AgentModelIdentity>,
        base: &ModelRef,
    ) -> Result<pb::AgentModelState, ApiError> {
        let files = self
            .configuration_files
            .clone()
            .ok_or_else(|| ApiError::unavailable("Agent model control is unavailable"))?;
        let (a, r) = (def_of(b, id)?, self.engine.provider_router());
        let ms = r.catalog();
        if let Some(m) = &model {
            check_avail(&ms, m)?;
        }
        let mref = model.map(|m| m.model_ref());
        let (wa, wm) = (id.to_owned(), mref.clone());
        let (_m, mut cfg) = (
            self.preferences.lock().await,
            self.configuration.lock().await,
        );
        let path =
            run_cfg_io(move || files.set_model(AgentOrigin::Builtin, &wa, wm.as_ref())).await?;
        if let Some(m) = mref {
            cfg.builtin.insert(id.into(), m);
        } else {
            cfg.builtin.remove(id);
        }
        self.runtime.publish_agent_model_configuration(cfg.clone());
        let fresh = b.clone().with_agent_model_configuration(cfg.clone());
        Ok(self.project(
            &fresh,
            r.as_ref(),
            &ms,
            base,
            fresh.agent_model_preference(id),
            a,
            path.to_string_lossy().into_owned(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn project(
        &self,
        b: &TurnBinding,
        r: &dyn ModelRouting,
        ms: &[ProviderModel],
        base: &ModelRef,
        pref: Option<&ModelRef>,
        a: AgentDefinition<'_>,
        path: String,
    ) -> pb::AgentModelState {
        let configuration = b.configured_agent_model(a.stable_id).map(sel);
        let configured = configuration.is_some()
            || a.model_policy.model.is_some()
            || a.model_policy.category.is_some();
        let session_override = b.session_agent_model(a.stable_id).map(sel);
        let a = b.resolve_agent(a.stable_id).unwrap_or(a);
        let preference = pref.map(sel);
        let preference_available = preference
            .as_ref()
            .is_some_and(|x| avail(ms, &x.provider_id, &x.model_id));
        let eff = effective(&self.categories, r, base, pref, &a);
        let src = if session_override.is_some() {
            pb::AgentModelSource::Session
        } else if configured {
            pb::AgentModelSource::Configured
        } else if preference_available {
            pb::AgentModelSource::Remembered
        } else {
            pb::AgentModelSource::Default
        };
        pb::AgentModelState {
            agent_id: a.stable_id.into(),
            description: a.description.unwrap_or_default().into(),
            mode: a.selector_mode().into(),
            hidden: a.private,
            configured,
            settable: !configured,
            preference,
            preference_available,
            effective: Some(sel(&eff)),
            source: src as i32,
            configuration,
            session_override,
            configuration_path: path,
            effort_source: pb::AgentEffortSource::None as i32,
            ..Default::default()
        }
    }
}

fn def_of<'a>(b: &'a TurnBinding, id: &str) -> Res<AgentDefinition<'a>> {
    b.agent_catalog()
        .resolve(id)
        .filter(|d| d.stable_id == id)
        .ok_or_else(|| AgentModelControlError::UnknownAgent {
            agent_id: id.into(),
        })
}

fn check_effort(e: &str) -> Res<crate::provider::ReasoningEffort> {
    crate::provider::ReasoningEffort::parse(e)
        .ok_or_else(|| AgentModelControlError::InvalidRequest(format!("invalid effort `{e}`")))
}

fn avail(ms: &[ProviderModel], p: &str, m: &str) -> bool {
    ms.iter().any(|r| r.provider_id == p && r.model_id == m)
}

fn check_avail(ms: &[ProviderModel], id: &AgentModelIdentity) -> Res {
    if avail(ms, &id.provider_id, &id.model_id) {
        Ok(())
    } else {
        Err(AgentModelControlError::ModelUnavailable {
            provider_id: id.provider_id.clone(),
            model_id: id.model_id.clone(),
        })
    }
}

fn effective(
    cats: &CategoryRegistry,
    r: &dyn ModelRouting,
    base: &ModelRef,
    pref: Option<&ModelRef>,
    a: &AgentDefinition<'_>,
) -> ModelRef {
    if a.model_policy.model.is_some() || a.model_policy.category.is_some() {
        return resolve_configured_agent_model(&a.model_policy, cats, &|m| r.resolve(m).is_some())
            .unwrap_or_else(|| base.clone());
    }
    pref.filter(|m| r.resolve(m).is_some())
        .cloned()
        .unwrap_or_else(|| base.clone())
}

fn sel(m: &ModelRef) -> pb::AgentModelSelection {
    let (p, m) = m.as_str().split_once('/').unwrap_or(("hya", m.as_str()));
    pb::AgentModelSelection {
        provider_id: p.into(),
        model_id: m.into(),
    }
}
