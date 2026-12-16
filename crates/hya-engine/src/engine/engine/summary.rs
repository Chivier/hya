use super::turn::rewrite_host::{HostErrors, TurnLog, TurnModels, WindowTranscript, model_window};
use super::{SessionEngine, projection_workdir};
use crate::core_kernel::CoreError;
use crate::provider::COMPACT_CONTEXT_MARKER;
use crate::tool::rewrite::RewriteCtx;
use hya_native_v3_wire::domain::{
    AgentName, Message, MessageId, MessageProjection, ModelRef, PartProjection, Projection, Role,
    SessionId, context::TOOL_RECOVERY_NOTICE_PREFIX,
};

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
                router,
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
            window: model_window(router, &model, generation.compact_max_context()),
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

pub(crate) fn window_messages(proj: &Projection) -> &[MessageProjection] {
    let prefix = format!("{COMPACT_CONTEXT_MARKER}\nPRIOR HANDOFF (generation ");
    let start = proj
        .session
        .messages
        .iter()
        .rposition(|m| m.role == Role::System && collect_text(&m.parts).starts_with(&prefix))
        .map_or(0, |i| i + 1);
    &proj.session.messages[start..]
}

pub(crate) fn summary_messages(proj: &Projection) -> Result<Vec<Message>, CoreError> {
    if proj.session.id.is_none() {
        return Err(CoreError::Invalid("session not found".into()));
    }
    let agent = proj
        .session
        .agent
        .clone()
        .unwrap_or_else(|| AgentName::new(crate::engine::MAIN_AGENT_ID));
    let model = proj
        .session
        .model
        .clone()
        .unwrap_or_else(|| ModelRef::new("unknown"));
    Ok(window_messages(proj)
        .iter()
        .filter(|m| {
            m.role != Role::System
                || !collect_text(&m.parts).starts_with(TOOL_RECOVERY_NOTICE_PREFIX)
        })
        .map(|m| match m.role {
            Role::User => Message::User {
                id: m.id,
                parts: super::turn::messages::map_parts(&m.parts),
            },
            Role::Assistant => Message::Assistant {
                id: m.id,
                agent: agent.clone(),
                model: model.clone(),
                parts: super::turn::messages::map_parts(&m.parts),
                finish: m.finish,
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
            Role::System => Message::System {
                id: m.id,
                content: collect_text(&m.parts),
            },
        })
        .collect())
}

fn collect_text(parts: &[PartProjection]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}
