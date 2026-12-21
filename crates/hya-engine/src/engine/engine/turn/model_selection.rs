//! Resolve session and agent model choices before starting any provider stream.
use super::super::{AgentSpec, SessionEngine, lineage::session_workdir};
use crate::core_kernel::CoreError;
use crate::engine::TurnBinding;
use crate::provider::Capabilities;
use hya_domain::domain::{ModelRef, Projection, SessionId};

/// Where a turn's model was read from, and so whether the session can change it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ModelSource {
    /// The session's override for the agent, stored on the root session.
    SessionAgent,
    /// The session's own model, also when the request names the same one.
    Session,
    /// The request, configuration or a category. Not the session's to change.
    Fixed,
}

impl SessionEngine {
    pub async fn root_turn_model_with_capabilities(
        &self,
        s: SessionId,
        agent: &AgentSpec,
    ) -> Result<(ModelRef, Option<Capabilities>), CoreError> {
        let gen_ = self.generation_for_session(Some(s));
        let router = gen_.provider_router();
        let proj = self.store.read_projection_core(s).await?;
        let binding = match self.active_turn_binding(s) {
            Some(b) => b,
            None => {
                self.bind_session_runtime_with_router(
                    s,
                    &session_workdir(agent, &proj),
                    router.as_ref(),
                )
                .await?
            }
        };
        let sid = proj.session.agent.as_ref().unwrap_or(&agent.name).as_str();
        let model = self.requested_turn_model(&gen_, Some(&binding), sid, None, &proj, agent);
        Ok((model.clone(), router.capabilities(&model)))
    }

    pub(super) fn requested_turn_model(
        &self,
        gen_: &crate::engine::RuntimeGeneration,
        overlays: Option<&TurnBinding>,
        sid: &str,
        explicit: Option<&ModelRef>,
        proj: &Projection,
        agent: &AgentSpec,
    ) -> ModelRef {
        self.turn_model_with_source(gen_, overlays, sid, explicit, proj, agent)
            .0
    }

    pub(super) fn turn_model_with_source(
        &self,
        gen_: &crate::engine::RuntimeGeneration,
        overlays: Option<&TurnBinding>,
        sid: &str,
        explicit: Option<&ModelRef>,
        proj: &Projection,
        agent: &AgentSpec,
    ) -> (ModelRef, ModelSource) {
        let router = gen_.provider_router();
        if let Some(m) = explicit {
            // A command turn first stores its model in the session.
            let source = if proj.session.model.as_ref() == Some(m) {
                ModelSource::Session
            } else {
                ModelSource::Fixed
            };
            return (m.clone(), source);
        }
        if let Some(m) = overlays.and_then(|b| b.session_agent_model(sid)) {
            return (m.clone(), ModelSource::SessionAgent);
        }
        let configured = overlays.and_then(|b| {
            b.configured_agent_model(sid).cloned().or_else(|| {
                crate::engine::category::resolve_configured_agent_model(
                    &b.agent_catalog().resolve(sid)?.model_policy,
                    gen_.model_categories(),
                    &|c| router.resolve(c).is_some(),
                )
            })
        });
        if let Some(m) = configured {
            return (m, ModelSource::Fixed);
        }
        match &proj.session.model {
            Some(m) => (m.clone(), ModelSource::Session),
            None => (agent.model.clone(), ModelSource::Fixed),
        }
    }
}
