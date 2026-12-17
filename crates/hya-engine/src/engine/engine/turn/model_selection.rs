//! Resolve session and agent model choices before starting any provider stream.
use super::super::{AgentSpec, SessionEngine, lineage::session_workdir};
use crate::core_kernel::CoreError;
use crate::engine::TurnBinding;
use crate::provider::Capabilities;
use hya_domain::domain::{ModelRef, Projection, SessionId};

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
        let router = gen_.provider_router();
        explicit
            .cloned()
            .or_else(|| overlays?.session_agent_model(sid).cloned())
            .or_else(|| overlays?.configured_agent_model(sid).cloned())
            .or_else(|| {
                let def = overlays?.agent_catalog().resolve(sid)?;
                crate::engine::category::resolve_configured_agent_model(
                    &def.model_policy,
                    gen_.model_categories(),
                    &|c| router.resolve(c).is_some(),
                )
            })
            .or_else(|| proj.session.model.clone())
            .unwrap_or_else(|| agent.model.clone())
    }
}
