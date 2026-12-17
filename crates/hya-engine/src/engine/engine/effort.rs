//! Resolve per-agent and per-model effort preferences with a bounded turn-local fallback.
use super::{
    SessionEngine, SideCallOptions, agents::side_call_options_from_definition,
    lineage::projection_workdir,
};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentEffortSource, EffectiveEffort, TurnBinding, agent_effort, resolve_effort,
};
use crate::provider::ReasoningEffort;
use crate::tool::AgentDef;
use hya_domain::domain::{ModelRef, SessionId};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

#[derive(Default)]
pub(super) struct TurnEffortFallback {
    agent_list: Option<BTreeMap<String, ReasoningEffort>>,
    agent_pref: Option<(String, Option<ReasoningEffort>)>,
    model_prefs: HashMap<String, Option<ReasoningEffort>>,
    warned: bool,
}

async fn cached_pref<T: Clone, Fut: Future<Output = Result<T, crate::store::StoreError>>>(
    timeout: Duration,
    op: &'static str,
    turn: Option<(SessionId, &mut TurnEffortFallback)>,
    read: impl FnOnce() -> Fut,
    get: impl FnOnce(&TurnEffortFallback) -> Option<&T>,
    put: impl FnOnce(&mut TurnEffortFallback, &T),
) -> Result<T, CoreError> {
    let Some((session, fb)) = turn else {
        return Ok(read().await?);
    };
    match tokio::time::timeout(timeout, read())
        .await
        .map_err(|_| crate::store::StoreError::StorageTimeout {
            operation: op,
            timeout,
        })
        .and_then(|r| r)
    {
        Ok(v) => {
            put(fb, &v);
            Ok(v)
        }
        Err(e) => {
            let Some(prev) = get(fb).filter(|_| e.is_storage_fault()).cloned() else {
                return Err(e.into());
            };
            if !fb.warned {
                fb.warned = true;
                tracing::warn!(%session, op, "effort preference store unavailable; reusing last read value for turn: {e}");
            }
            Ok(prev)
        }
    }
}

impl SessionEngine {
    pub async fn agent_call_options(
        &self,
        s: SessionId,
        agent: &str,
    ) -> Result<Option<SideCallOptions>, CoreError> {
        let proj = self.store.read_projection_shared(s).await?;
        let wd = projection_workdir(&proj)
            .ok_or_else(|| CoreError::Invalid(format!("session has no workdir: {s}")))?;
        drop(proj);
        let gen_ = self.generation_for_session(Some(s));
        let router = Arc::clone(gen_.provider_router());
        let b = match self.active_turn_binding(s) {
            Some(b) => b,
            None => {
                self.bind_session_runtime_with_router(s, &wd, router.as_ref())
                    .await?
            }
        };
        Ok(b.resolve_agent(agent).map(|def| {
            side_call_options_from_definition(
                &def,
                gen_.model_categories(),
                b.agent_model_preference(def.stable_id),
                &|m| router.resolve(m).is_some(),
            )
        }))
    }
    fn configured_agent_effort(
        &self,
        id: &str,
        b: Option<&TurnBinding>,
    ) -> Option<ReasoningEffort> {
        b.and_then(|b| b.project_agent_effort(id).flatten())
            .or_else(|| self.runtime.agent_effort_configuration().get(id).copied())
    }
    pub async fn agent_effort(
        &self,
        id: &str,
        authored: Option<ReasoningEffort>,
        b: Option<&TurnBinding>,
    ) -> Result<Option<(ReasoningEffort, AgentEffortSource)>, CoreError> {
        self.agent_effort_with(id, authored, b, None).await
    }
    async fn agent_effort_with(
        &self,
        id: &str,
        authored: Option<ReasoningEffort>,
        b: Option<&TurnBinding>,
        turn: Option<(SessionId, &mut TurnEffortFallback)>,
    ) -> Result<Option<(ReasoningEffort, AgentEffortSource)>, CoreError> {
        let store = &self.preferences;
        let pref = cached_pref(
            store.read_timeout(),
            "get_agent_effort_preference",
            turn,
            || async {
                Ok(store
                    .get_agent_effort_preference(id)
                    .await?
                    .and_then(|r| ReasoningEffort::parse(&r.effort)))
            },
            |fb| {
                fb.agent_pref
                    .as_ref()
                    .and_then(|(k, v)| (k == id).then_some(v))
            },
            |fb, &v| match &mut fb.agent_pref {
                Some((k, p)) if k == id => *p = v,
                slot => *slot = Some((id.to_string(), v)),
            },
        )
        .await?;
        Ok(agent_effort(
            pref,
            self.configured_agent_effort(id, b),
            authored,
        ))
    }
    pub async fn annotate_agent_efforts(
        &self,
        agents: Arc<[AgentDef]>,
        b: Option<&TurnBinding>,
    ) -> Result<Arc<[AgentDef]>, CoreError> {
        self.annotate_agent_efforts_with(agents, b, None).await
    }
    pub(super) async fn annotate_agent_efforts_with(
        &self,
        agents: Arc<[AgentDef]>,
        b: Option<&TurnBinding>,
        turn: Option<(SessionId, &mut TurnEffortFallback)>,
    ) -> Result<Arc<[AgentDef]>, CoreError> {
        let store = &self.preferences;
        let prefs = cached_pref(
            store.read_timeout(),
            "list_agent_effort_preferences",
            turn,
            || async {
                Ok(store
                    .list_agent_effort_preferences()
                    .await?
                    .into_iter()
                    .filter_map(|r| Some((r.agent_id, ReasoningEffort::parse(&r.effort)?)))
                    .collect())
            },
            |fb| fb.agent_list.as_ref(),
            |fb, v: &BTreeMap<String, ReasoningEffort>| fb.agent_list = Some(v.clone()),
        )
        .await?;
        let cfg_map = self.runtime.agent_effort_configuration();
        if prefs.is_empty() && cfg_map.is_empty() && b.is_none() {
            return Ok(agents);
        }
        Ok(agents
            .iter()
            .map(|a| {
                let (mut a, cfg) = (
                    a.clone(),
                    b.and_then(|b| b.project_agent_effort(&a.name).flatten())
                        .or_else(|| cfg_map.get(&a.name).copied()),
                );
                if let Some((e, src)) = agent_effort(
                    prefs.get(&a.name).copied(),
                    cfg,
                    a.effort.as_deref().and_then(ReasoningEffort::parse),
                ) {
                    a.effort = Some(e.as_str().to_string());
                    a.effort_source = Some(
                        match src {
                            AgentEffortSource::Preference => "preference",
                            AgentEffortSource::Configured => "configured",
                            AgentEffortSource::Authored => "authored",
                        }
                        .to_string(),
                    );
                }
                a
            })
            .collect::<Vec<_>>()
            .into())
    }
    pub async fn effective_effort(
        &self,
        model: &ModelRef,
        id: Option<&str>,
        authored: Option<ReasoningEffort>,
        b: Option<&TurnBinding>,
    ) -> Result<EffectiveEffort, CoreError> {
        self.effective_effort_with(
            self.provider_router().reasoning_default(model),
            model,
            id,
            authored,
            b,
            None,
        )
        .await
    }
    pub fn effective_effort_with_preferences(
        &self,
        model: &ModelRef,
        id: Option<&str>,
        authored: Option<ReasoningEffort>,
        b: Option<&TurnBinding>,
        agent_prefs: &BTreeMap<String, ReasoningEffort>,
        model_prefs: &BTreeMap<(String, String), ReasoningEffort>,
    ) -> EffectiveEffort {
        let agent = id.map_or(authored, |id| {
            agent_effort(
                agent_prefs.get(id).copied(),
                self.configured_agent_effort(id, b),
                authored,
            )
            .map(|(e, _)| e)
        });
        let base = model
            .as_str()
            .rsplit_once('#')
            .map_or(model.as_str(), |(x, _)| x);
        let pref = base
            .split_once('/')
            .and_then(|(p, m)| model_prefs.get(&(p.to_owned(), m.to_owned())).copied());
        let cur_gen = self.current_generation();
        resolve_effort(
            model,
            agent,
            pref,
            cur_gen.provider_router().reasoning_default(model),
            cur_gen.global_reasoning,
            None,
        )
    }
    pub(super) async fn effective_effort_with(
        &self,
        default: Option<ReasoningEffort>,
        model: &ModelRef,
        id: Option<&str>,
        authored: Option<ReasoningEffort>,
        b: Option<&TurnBinding>,
        mut turn: Option<(SessionId, &mut TurnEffortFallback)>,
    ) -> Result<EffectiveEffort, CoreError> {
        let agent = match id {
            Some(id) => self
                .agent_effort_with(
                    id,
                    authored,
                    b,
                    turn.as_mut().map(|(s, fb)| (*s, &mut **fb)),
                )
                .await?
                .map(|(e, _)| e),
            None => authored,
        };
        let base = model
            .as_str()
            .rsplit_once('#')
            .map_or(model.as_str(), |(x, _)| x);
        let turn_session = turn.as_ref().map(|(s, _)| *s);
        let global_reasoning = self.generation_for_session(turn_session).global_reasoning;
        let pref = match base.split_once('/') {
            Some((p, m)) => {
                let store = &self.preferences;
                cached_pref(
                    store.read_timeout(),
                    "get_model_effort_preference",
                    turn,
                    || async {
                        Ok(store
                            .get_model_effort_preference(p, m)
                            .await?
                            .and_then(|r| ReasoningEffort::parse(&r.effort)))
                    },
                    |fb| fb.model_prefs.get(base),
                    |fb, &v| {
                        fb.model_prefs.insert(base.to_string(), v);
                    },
                )
                .await?
            }
            None => None,
        };
        Ok(resolve_effort(
            model,
            agent,
            pref,
            default,
            global_reasoning,
            None,
        ))
    }
}
