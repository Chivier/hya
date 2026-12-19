mod submit;

#[cfg(test)]
pub(super) mod steering_tests;

use std::path::PathBuf;
use std::sync::Arc;

use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::attachments::{
    PromptAttachment, blob_hash, file_entry, validate_prompt_attachments,
};
use crate::engine::hooks::{
    NativeCommandBeforeInput, NativeCommandBeforeOutcome, NativeMessageUserBeforeInput,
    activation_hook_for,
};
use crate::engine::{HookChain, TurnBinding};
use crate::tool::host_runtime::{HookPoint, HostError, NativeTurnAdmitInput, SHELL_COMMAND};
use hya_domain::domain::{
    ActorClaim, AgentName, Event, FinishReason, MessageId, PartId, Projection, Role, SessionId,
};
use tokio_util::sync::CancellationToken;

use super::turn_gate::TurnLease;
use crate::tool::host_runtime::TurnStart;
use hya_domain::domain::FinishCause;

#[must_use = "dropping an admitted turn ends its claim and leaves its prompt unanswered"]
#[derive(Debug)]
pub struct AdmittedTurn {
    pub(crate) lease: TurnLease,
    pub(crate) prompt: MessageId,
    pub(crate) step: Option<super::stream_governor::StepReservation>,
}

impl AdmittedTurn {
    /// Open the inbox for a prompt that was public before its turn took
    /// input. An ordinary user prompt opens it in [`SessionEngine::admit_prompt_turn`].
    pub(in crate::engine::engine) fn enable_steering(&self) {
        self.lease.enable_steering(self.prompt);
    }
    pub fn with_step(mut self, step: super::stream_governor::StepReservation) -> Self {
        self.step = Some(step);
        self
    }
    pub fn prompt(&self) -> MessageId {
        self.prompt
    }
}

impl SessionEngine {
    /// Admit a turn whose prompt `admit` chooses, such as a restore turn. The
    /// prompt becomes its public id once the admission returns it; the turn
    /// takes no steering input.
    pub async fn admit_turn<E: From<CoreError>>(
        &self,
        s: SessionId,
        start: TurnStart,
        c: &CancellationToken,
        admit: impl std::future::Future<Output = Result<Option<MessageId>, E>>,
    ) -> Result<Option<AdmittedTurn>, E> {
        self.admit_leased_turn(s, start, c, None, admit).await
    }

    /// Admit a turn that `admit` publishes as `prompt`. The prompt is its
    /// public id from when the turn holds the session, and a `steerable`
    /// prompt's inbox opens then, so a steer naming the prompt is answered as
    /// for the running turn while the admission completes. So does the
    /// `clientMessageId` `key` that `admit` records the prompt under: a steer
    /// with that key is `invalid_argument` until the record answers it.
    #[allow(clippy::too_many_arguments)]
    pub async fn admit_prompt_turn<E: From<CoreError>>(
        &self,
        s: SessionId,
        start: TurnStart,
        c: &CancellationToken,
        prompt: MessageId,
        steerable: bool,
        key: Option<String>,
        admit: impl std::future::Future<Output = Result<Option<MessageId>, E>>,
    ) -> Result<Option<AdmittedTurn>, E> {
        self.admit_leased_turn(s, start, c, Some((prompt, steerable, key)), admit)
            .await
    }

    async fn admit_leased_turn<E: From<CoreError>>(
        &self,
        s: SessionId,
        start: TurnStart,
        c: &CancellationToken,
        public: Option<(MessageId, bool, Option<String>)>,
        admit: impl std::future::Future<Output = Result<Option<MessageId>, E>>,
    ) -> Result<Option<AdmittedTurn>, E> {
        self.bundle_root(s).await?;
        let lease = match start {
            TurnStart::Always => match self.begin_turn(s, c).await? {
                Some(l) => l,
                None => return Ok(None),
            },
            TurnStart::IfIdle => self.try_begin_turn(s)?,
        };
        if let Some((prompt, steerable, key)) = public {
            lease.set_keyed_prompt(prompt, key);
            if steerable {
                lease.enable_steering(prompt);
            }
        }
        if c.is_cancelled() {
            self.turn_gate
                .cancel_where(s, FinishCause::UserCancel, |_| true);
        }
        self.prepare_turn_runtime(&lease).await?;
        Ok(admit.await?.map(|prompt| {
            lease.set_prompt(prompt);
            AdmittedTurn {
                lease,
                prompt,
                step: None,
            }
        }))
    }
}
fn map_admission_error(e: HostError) -> CoreError {
    match e {
        HostError::Cancelled => CoreError::Cancelled,
        HostError::InvalidInput(r) => CoreError::Invalid(r),
        other => CoreError::Tool(Arc::new(other.into())),
    }
}

pub(super) fn text_message_events(
    session: SessionId,
    message: MessageId,
    role: Role,
    text: String,
    files: Option<Vec<serde_json::Value>>,
) -> Vec<Event> {
    let part = PartId::new();
    let mut events = vec![
        Event::MessageStarted {
            session,
            message,
            role,
            agent: None,
            model: None,
        },
        Event::TextStart {
            session,
            message,
            part,
        },
        Event::TextDelta {
            session,
            message,
            part,
            delta: text,
        },
        Event::TextEnd {
            session,
            message,
            part,
        },
    ];
    if let Some(files) = files {
        events.push(Event::UserPromptContextRecorded {
            session,
            message,
            files,
            agents: Vec::new(),
        });
    }
    events.push(Event::MessageFinished {
        session,
        message,
        role,
        finish: FinishReason::Stop,
        tokens: None,
        cause: None,
    });
    events
}

impl SessionEngine {
    async fn session_proj_workdir(
        &self,
        session: SessionId,
    ) -> Result<(Arc<Projection>, PathBuf), CoreError> {
        let proj = self.store.read_projection_core(session).await?;
        let wd = proj
            .session
            .workdir
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| CoreError::Invalid(format!("session not found: {session}")))?;
        Ok((proj, wd))
    }
    pub(super) async fn admission_binding(
        &self,
        session: SessionId,
    ) -> Result<(TurnBinding, String), CoreError> {
        let (proj, wd) = self.session_proj_workdir(session).await?;
        let b = match self.active_turn_binding(session) {
            Some(b) => b,
            None => self.bind_session_runtime(session, &wd).await?,
        };
        let id = proj
            .session
            .agent
            .as_ref()
            .map_or_else(|| b.agent_catalog().default_agent_id(), AgentName::as_str)
            .to_string();
        Ok((b, id))
    }
    pub(super) async fn command_execute_before(
        &self,
        b: &TurnBinding,
        id: &str,
        input: NativeCommandBeforeInput,
    ) -> NativeCommandBeforeOutcome {
        let text = match self.hooks.command_execute_before(input.clone()).await {
            NativeCommandBeforeOutcome::Continue { text } => text,
            claimed => return claimed,
        };
        let hooks = b.bundle_hooks_for_agent(id);
        if hooks.is_empty() {
            return NativeCommandBeforeOutcome::Continue { text };
        }
        HookChain::new(hooks)
            .command_execute_before(NativeCommandBeforeInput { text, ..input })
            .await
    }
    pub async fn ensure_external_turn_allowed(&self, session: SessionId) -> Result<(), CoreError> {
        let (root, depth) = self.session_lineage(session).await?;
        if depth == 0 {
            return Ok(());
        }
        if self.visitor.is_some() {
            return Err(CoreError::Invalid(
                "visitor cannot control a child agent".into(),
            ));
        }
        let (binding, _) = self.admission_binding(session).await?;
        let native = HookChain::new(binding.native_hooks().cloned().collect());
        let hooks = HookChain::concat([&self.global_hooks(), &native]);
        if !hooks.handles(HookPoint::TurnAdmit) {
            return Ok(());
        }
        let agent = self
            .store
            .read_projection_core(session)
            .await?
            .session
            .agent
            .clone();
        let input = NativeTurnAdmitInput {
            session,
            root,
            agent,
            actor_claim: None,
        };
        hooks.turn_admit(input).await.map_err(map_admission_error)?;
        Ok(())
    }
    pub(super) async fn apply_turn_admission_hooks(
        &self,
        session: SessionId,
        agent: AgentName,
        claim: Option<&ActorClaim>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let (global, scoped) = (self.global_hooks(), activation_hook_for(session));
        let hooks = HookChain::concat([Some(&global), scoped.as_deref()].into_iter().flatten());
        if !hooks.handles(HookPoint::TurnAdmit) {
            return Ok(());
        }
        let (root, _) = self.session_lineage(session).await?;
        let input = NativeTurnAdmitInput {
            session,
            root,
            agent: Some(agent),
            actor_claim: claim.copied(),
        };
        let steering = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = hooks.turn_admit(input) => res.map_err(map_admission_error)?,
        };
        if !steering.is_empty() {
            let events = steering
                .into_iter()
                .flat_map(|t| text_message_events(session, MessageId::new(), Role::System, t, None))
                .collect();
            self.emit_batch_for_actor(claim, session, events).await?;
        }
        Ok(())
    }
    pub async fn inject_system_message(
        &self,
        session: SessionId,
        content: String,
    ) -> Result<MessageId, CoreError> {
        let msg = MessageId::new();
        for ev in text_message_events(session, msg, Role::System, content, None) {
            self.emit(session, ev).await?;
        }
        Ok(msg)
    }
    pub async fn admit_user_prompt(
        &self,
        s: SessionId,
        text: String,
    ) -> Result<MessageId, CoreError> {
        self.admit_user_prompt_with_id(s, MessageId::new(), text)
            .await
    }
    pub async fn admit_user_prompt_with_binding(
        &self,
        claim: Option<&ActorClaim>,
        s: SessionId,
        text: String,
        b: &TurnBinding,
        id: &str,
    ) -> Result<MessageId, CoreError> {
        self.admit_user_prompt_with_id_and_binding(claim, s, MessageId::new(), text, b, id)
            .await
    }
    pub(crate) async fn admit_user_prompt_with_id(
        &self,
        s: SessionId,
        msg: MessageId,
        text: String,
    ) -> Result<MessageId, CoreError> {
        self.ensure_external_turn_allowed(s).await?;
        let (b, id) = self.admission_binding(s).await?;
        self.admit_user_prompt_with_id_and_binding(None, s, msg, text, &b, &id)
            .await
    }
    pub async fn user_text_for(&self, s: SessionId, text: String) -> Result<String, CoreError> {
        let (proj, wd) = self.session_proj_workdir(s).await?;
        let (bound, agent) = (proj.session.parent.unwrap_or(s), proj.session.agent.clone());
        drop(proj);
        let b = self.bind_session_runtime(bound, &wd).await?;
        let default = b.agent_catalog().default_agent_id();
        let id = agent.as_ref().map_or(default, AgentName::as_str);
        Ok(self.user_text_after_hooks(&b, id, s, text).await)
    }
    pub(crate) async fn user_text_after_hooks(
        &self,
        b: &TurnBinding,
        id: &str,
        session: SessionId,
        text: String,
    ) -> String {
        if self.visitor.is_some() {
            return text;
        }
        let text = self
            .hooks
            .message_user_before(NativeMessageUserBeforeInput { session, text })
            .await;
        let hooks = b.bundle_hooks_for_agent(id);
        if hooks.is_empty() {
            return text;
        }
        HookChain::new(hooks)
            .message_user_before(NativeMessageUserBeforeInput { session, text })
            .await
    }
    pub async fn admit_user_prompt_with_attachments(
        &self,
        session: SessionId,
        message: MessageId,
        text: String,
        mut attachments: Vec<PromptAttachment>,
    ) -> Result<MessageId, CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        if attachments.is_empty() {
            return self.admit_user_prompt_with_id(session, message, text).await;
        }
        validate_prompt_attachments(&mut attachments)
            .map_err(|e| CoreError::Invalid(e.to_string()))?;
        let (b, id) = self.admission_binding(session).await?;
        let text = self.user_text_after_hooks(&b, &id, session, text).await;
        let (mut blobs, mut files) = (
            Vec::with_capacity(attachments.len()),
            Vec::with_capacity(attachments.len()),
        );
        for att in attachments {
            let h = blob_hash(&att.data);
            files.push(file_entry(PartId::new(), &att, &h));
            blobs.push((h, att.data));
        }
        let events = text_message_events(session, message, Role::User, text, Some(files));
        let envs = self
            .store
            .append_events_with_blobs(session, &blobs, events)
            .await?;
        self.emit_committed(envs).await;
        Ok(message)
    }
    pub async fn admit_user_prompt_with_id_and_binding(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        message: MessageId,
        text: String,
        b: &TurnBinding,
        id: &str,
    ) -> Result<MessageId, CoreError> {
        let text = self.user_text_after_hooks(b, id, session, text).await;
        let events = text_message_events(session, message, Role::User, text, None);
        self.emit_batch_for_actor(claim, session, events).await?;
        Ok(message)
    }
    pub async fn record_user_prompt_context(
        &self,
        session: SessionId,
        message: MessageId,
        files: Vec<serde_json::Value>,
        agents: Vec<serde_json::Value>,
    ) -> Result<(), CoreError> {
        if files.is_empty() && agents.is_empty() {
            return Ok(());
        }
        let ev = Event::UserPromptContextRecorded {
            session,
            message,
            files,
            agents,
        };
        self.emit(session, ev).await
    }
    pub async fn admit_command_prompt(
        &self,
        s: SessionId,
        cmd: String,
        args: String,
        text: String,
    ) -> Result<MessageId, CoreError> {
        self.admit_command_prompt_with_id(s, MessageId::new(), cmd, args, text)
            .await
    }
    pub async fn admit_command_prompt_with_id(
        &self,
        session: SessionId,
        message: MessageId,
        command: String,
        arguments: String,
        text: String,
    ) -> Result<MessageId, CoreError> {
        self.ensure_external_turn_allowed(session).await?;
        let (b, id) = self.admission_binding(session).await?;
        let input = NativeCommandBeforeInput {
            session,
            command: command.clone(),
            arguments: arguments.clone(),
            text,
        };
        let text = match self.command_execute_before(&b, &id, input).await {
            NativeCommandBeforeOutcome::Continue { text } => text,
            NativeCommandBeforeOutcome::ExecuteUserTool { .. } => {
                return Err(CoreError::Invalid(format!(
                    "a command.execute.before hook claimed `/{command}`; only the `{SHELL_COMMAND}` command can be claimed"
                )));
            }
        };
        let message = self
            .admit_user_prompt_with_id_and_binding(None, session, message, text, &b, &id)
            .await?;
        let ev = Event::CommandExecuted {
            session,
            command,
            arguments,
            message,
        };
        self.emit(session, ev).await?;
        Ok(message)
    }
}
