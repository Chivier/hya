use super::turn::rewrite_host::{HostErrors, TurnLog, TurnModels, WindowTranscript, model_window};
use super::{SessionEngine, projection_workdir};
use crate::core_kernel::CoreError;
use crate::tool::rewrite::RewriteCtx;
use hya_domain::domain::{AgentName, MessageId, ModelRef, Role, SessionId};

impl SessionEngine {
    pub async fn summarize_session(&self, session: SessionId) -> Result<MessageId, CoreError> {
        let _lease = self
            .begin_turn(session, &tokio_util::sync::CancellationToken::new())
            .await?
            .ok_or(CoreError::Cancelled)?;
        let proj = self.store.read_projection_shared(session).await?;
        if proj.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".into()));
        }
        // The compaction marker would commit the revert like a new turn.
        if proj.session.revert.is_some() {
            return Err(CoreError::Invalid(
                "cannot compact while a revert is pending. Use /redo or start a new turn first"
                    .into(),
            ));
        }
        let workdir = projection_workdir(&proj).ok_or_else(|| {
            CoreError::Invalid("session workdir required for summarize_session".into())
        })?;
        let binding = self.bind_session_runtime(session, &workdir).await?;
        let generation = self.generation_for_session(Some(session));
        let model = proj
            .session
            .model
            .clone()
            .unwrap_or_else(|| ModelRef::new("unknown"));
        let (errors, (_, depth), router) = (
            HostErrors::default(),
            self.session_lineage(session).await?,
            generation.provider_router(),
        );
        let (log, models) = (
            TurnLog {
                engine: self,
                actor_claim: None,
                cancel: None,
                errors: &errors,
            },
            TurnModels {
                engine: self,
                depth,
                router: router.as_ref(),
                resolved: None,
                cancel: None,
                errors: &errors,
            },
        );
        let message = proj
            .session
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant)
            .map(|m| m.id)
            .ok_or_else(|| CoreError::Invalid("nothing to summarize".into()))?;
        let cx = RewriteCtx {
            session,
            message,
            model: &model,
            projection: &proj,
            window: model_window(router.as_ref(), &model, generation.compact_max_context()),
            overhead_tokens: 0,
            pressure: None,
            workdir: &workdir,
            token_accounting: self.token_accounting.mode(),
            log: &log,
            transcript: &WindowTranscript,
            models: Some(&models),
            hooks: Some(self),
            todo_offered: false,
        };
        let agent = proj.session.agent.as_ref().map_or(
            binding.agent_catalog().default_agent_id(),
            AgentName::as_str,
        );
        let hooks = std::sync::Arc::new(
            crate::engine::HookChain::new(binding.bundle_hooks_for_agent(agent))
                .with_scope_pin(binding.scope_pin()),
        );
        let changed = crate::engine::hooks::scope_activation_hooks(
            session,
            hooks,
            crate::core_kernel::kernel::rewrite_now(cx, binding.rewriters()),
        )
        .await;
        if !changed.map_err(|e| errors.into_error(e))? {
            return Err(CoreError::Invalid("nothing to summarize".into()));
        }
        // The reducer moves a compaction marker before the retained messages.
        // Tool feedback and other system notices can follow it in transcript
        // order. Only ContextCompacted gives a new system row a context seq.
        self.store
            .read_projection_shared(session)
            .await?
            .session
            .messages
            .iter()
            .filter(|m| m.role == Role::System && m.context_seq > proj.last_seq)
            .max_by_key(|m| m.context_seq)
            .map(|m| m.id)
            .ok_or_else(|| CoreError::Invalid("summary marker missing".into()))
    }
}
