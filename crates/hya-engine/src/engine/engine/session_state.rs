use std::path::PathBuf;
use std::sync::Arc;

use super::{SessionEngine, lineage::projection_workdir};
use crate::core_kernel::CoreError;
use hya_domain::domain::{
    AgentName, Event, EventSeq, MessageId, ModelRef, PartId, ProjectId, SessionId, SessionKind,
};

pub const MAX_SESSION_INSTRUCTIONS_BYTES: usize = 64 * 1024;

/// A specific ephemeral leaf observed by the engine. The caller must still
/// exclude concurrent viewers before committing. No database lock is held.
#[must_use]
pub struct EphemeralReap<'a> {
    engine: &'a SessionEngine,
    session: SessionId,
    observed: EventSeq,
}

impl EphemeralReap<'_> {
    /// A stale candidate leaves the log and all live engine state intact.
    pub async fn commit(self) -> Result<bool, CoreError> {
        let deleted = self
            .engine
            .store
            .delete_session_leaf_at(self.session, self.observed)
            .await?;
        if deleted {
            self.engine
                .finish_session_deletion(self.session, &[self.session], true)
                .await;
        }
        Ok(deleted)
    }
}

pub struct CreateSession {
    pub parent: Option<SessionId>,
    pub agent: AgentName,
    pub model: ModelRef,
    pub workdir: String,
    pub additional_roots: Vec<String>,
    pub project: Option<ProjectId>,
    pub kind: SessionKind,
}

macro_rules! emit_events {
    ($(pub async fn $fn:ident(&$self:ident, $s:ident: SessionId $(, $a:ident: $t:ty)*) $([$check:ident])? => $ev:expr;)*) => {
        $(pub async fn $fn(&$self, $s: SessionId $(, $a: $t)*) -> Result<(), CoreError> {
            $($self.$check($s).await?;)?
            $self.emit_interactive($s, $ev).await
        })*
    };
}

impl SessionEngine {
    emit_events! {
        pub async fn switch_agent(&self, session: SessionId, agent: AgentName) [ensure_external_turn_allowed] => Event::AgentSwitched { session, agent };
        pub async fn switch_model(&self, session: SessionId, model: ModelRef) [ensure_external_turn_allowed] => Event::ModelSwitched { session, model };
        pub async fn clear_model(&self, session: SessionId) [ensure_external_turn_allowed] => Event::ModelCleared { session };
        pub async fn set_title(&self, session: SessionId, title: String) => Event::SessionTitled { session, title };
        pub async fn set_metadata(&self, session: SessionId, metadata: serde_json::Value) => Event::SessionMetadataSet { session, metadata };
        pub async fn delete_part(&self, session: SessionId, message: MessageId, part: PartId) => Event::PartDeleted { session, message, part };
    }
    /// Record an effort fallback warning event on `session`.
    pub async fn emit_effort_fallback(
        &self,
        session: SessionId,
        fallback: crate::core_kernel::kernel::effort_fallback::EffortFallback,
    ) -> Result<(), CoreError> {
        self.emit_interactive(session, fallback.event(session))
            .await
    }
    /// Validate optional session instructions before making any session changes.
    pub fn validate_session_instructions(text: Option<&str>) -> Result<(), CoreError> {
        match text {
            Some("") => Err(CoreError::Invalid(
                "session instructions must not be empty".to_owned(),
            )),
            Some(text) if text.len() > MAX_SESSION_INSTRUCTIONS_BYTES => Err(CoreError::Invalid(
                format!("session instructions exceed {MAX_SESSION_INSTRUCTIONS_BYTES} bytes"),
            )),
            _ => Ok(()),
        }
    }

    /// Set or clear the instructions for future turns. An unchanged value does not emit an event.
    pub async fn set_session_instructions(
        &self,
        session: SessionId,
        text: Option<String>,
    ) -> Result<bool, CoreError> {
        Self::validate_session_instructions(text.as_deref())?;
        let proj = self.store.read_projection_core(session).await?;
        if proj.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".to_owned()));
        }
        if proj.session.instructions == text {
            return Ok(false);
        }
        self.emit_interactive(session, Event::SessionInstructionsSet { session, text })
            .await?;
        Ok(true)
    }

    pub async fn sweep_idle_workspace_readers(&self) {
        self.workspace_watches.sweep_idle_readers().await;
    }
    pub async fn refresh_initial_context(&self, session: SessionId) -> Result<bool, CoreError> {
        let proj = self.store.read_projection_core(session).await?;
        if proj.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".to_owned()));
        }
        if self.turn_active(session) {
            return Err(CoreError::Invalid("session busy".to_owned()));
        }
        if proj.session.initial_context.is_none() {
            return Ok(false);
        }
        self.emit_interactive(session, Event::InitialContextInvalidated { session })
            .await?;
        Ok(true)
    }
    pub async fn archive_session(&self, session: SessionId) -> Result<bool, CoreError> {
        if !self.set_session_archived(session, true).await? {
            return Ok(false);
        }
        self.workspace_watches.remove_sessions(&[session]).await;
        self.session_permissions.grants.remove(&[session]);
        self.fenced_sidecars.close_session(session).await;
        if self.turn_active(session) {
            self.notify_session_end_keeping_state(session).await;
        } else {
            self.notify_session_lifecycle(session, false).await;
        }
        Ok(true)
    }
    pub async fn unarchive_session(&self, session: SessionId) -> Result<bool, CoreError> {
        let changed = self.set_session_archived(session, false).await?;
        if changed {
            self.notify_session_lifecycle(session, true).await;
        }
        Ok(changed)
    }
    pub async fn set_session_ephemeral(
        &self,
        session: SessionId,
        ephemeral: bool,
    ) -> Result<bool, CoreError> {
        let proj = self.store.read_projection_core(session).await?;
        if proj.session.id.is_none() {
            return Err(CoreError::Invalid("session not found".to_owned()));
        }
        let s = &proj.session;
        let used = !s.messages.is_empty()
            || s.revert.is_some()
            || s.title.is_some()
            || s.archived.is_some();
        if s.ephemeral == ephemeral || (ephemeral && (used || s.parent.is_some())) {
            return Ok(false);
        }
        self.emit_interactive(session, Event::SessionEphemeralSet { session, ephemeral })
            .await?;
        Ok(true)
    }
    async fn set_session_archived(
        &self,
        session: SessionId,
        archived: bool,
    ) -> Result<bool, CoreError> {
        let proj = self.store.read_projection_core(session).await?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let Some(ev) = hya_domain::domain::session_archive_event(&proj, archived, now)
            .map_err(|e| CoreError::Invalid(e.to_string()))?
        else {
            return Ok(false);
        };
        self.emit_interactive(session, ev).await?;
        if archived {
            self.job_hub().stop_archived(session);
        }
        Ok(true)
    }
    async fn session_project(
        &self,
        spec: &CreateSession,
    ) -> Result<(Option<ProjectId>, SessionKind), CoreError> {
        let Some(parent) = spec.parent else {
            if spec.kind == SessionKind::Temporary && spec.project.is_some() {
                return Err(CoreError::Invalid(
                    "a temporary session cannot belong to a project".to_string(),
                ));
            }
            return Ok((spec.project, spec.kind));
        };
        let proj = self.store.read_projection_core(parent).await?;
        Ok((proj.session.project, proj.session.kind))
    }
    pub async fn create(&self, spec: CreateSession) -> Result<SessionId, CoreError> {
        self.create_with_options(None, spec, None, false, None)
            .await
    }
    pub async fn create_with_options(
        &self,
        id: Option<SessionId>,
        spec: CreateSession,
        initial_metadata: Option<serde_json::Value>,
        ephemeral: bool,
        interaction_starter: Option<&str>,
    ) -> Result<SessionId, CoreError> {
        self.create_with_instructions(
            id,
            spec,
            initial_metadata,
            ephemeral,
            interaction_starter,
            None,
        )
        .await
    }

    /// Create a session and record its initial instructions in the same event batch.
    pub async fn create_with_instructions(
        &self,
        id: Option<SessionId>,
        spec: CreateSession,
        initial_metadata: Option<serde_json::Value>,
        ephemeral: bool,
        interaction_starter: Option<&str>,
        instructions: Option<String>,
    ) -> Result<SessionId, CoreError> {
        Self::validate_session_instructions(instructions.as_deref())?;
        let id = id.unwrap_or_default();
        if self.store.session_exists(id).await? {
            return Ok(id);
        }
        let is_root = spec.parent.is_none();
        let stable_agent_id = spec.agent.as_str().to_string();
        let workdir = PathBuf::from(&spec.workdir);
        let (project, kind) = self.session_project(&spec).await?;
        let enforce_trust = self
            .catalog_refresh
            .as_ref()
            .is_some_and(|r| r.enforces_project_trust());
        let project_roots = if enforce_trust || !spec.additional_roots.is_empty() {
            self.project_roots(project).await?
        } else {
            Vec::new()
        };
        if enforce_trust {
            self.validate_scope_trust(&workdir, &project_roots)?;
        }
        let roots =
            self.normalize_additional_roots(&workdir, &project_roots, &spec.additional_roots)?;
        let mut events = vec![Event::SessionCreated {
            session: id,
            parent: spec.parent,
            agent: spec.agent,
            model: spec.model,
            workdir: spec.workdir,
            project,
            kind,
        }];
        if !roots.is_empty() {
            events.push(Event::SessionRootsSet { session: id, roots });
        }
        if let Some(text) = instructions {
            events.push(Event::SessionInstructionsSet {
                session: id,
                text: Some(text),
            });
        }
        if let Some(metadata) = initial_metadata {
            events.push(Event::SessionMetadataSet {
                session: id,
                metadata,
            });
        }
        if let Some(bundle) = interaction_starter {
            events.push(Event::InteractionStarterRecorded {
                session: id,
                bundle: bundle.into(),
            });
        }
        if is_root && ephemeral {
            events.push(Event::SessionEphemeralSet {
                session: id,
                ephemeral: true,
            });
        }
        if let Some(parent) = spec.parent {
            // Invalidate any pending reap of the parent before publishing the child.
            self.set_session_ephemeral(parent, false).await?;
        }
        self.emit_batch_for_actor(None, id, events).await?;
        let root = match spec.parent {
            Some(p) => self.bundle_root(p).await?,
            None => id,
        };
        self.turn_gate.bundle_sessions.register(id, root);
        let gen_ = if is_root {
            let g = self.current_generation();
            self.turn_gate
                .bundle_sessions
                .pin_generation(id, Arc::clone(&g));
            g
        } else {
            self.turn_gate
                .bundle_sessions
                .pinned_generation(root)
                .unwrap_or_else(|| {
                    let cur = self.current_generation();
                    self.turn_gate
                        .bundle_sessions
                        .pin_generation(root, Arc::clone(&cur));
                    cur
                })
        };
        self.store.pin_session_reducers(id, gen_.reducers());
        if is_root {
            match self.bind_session_runtime(id, &workdir).await {
                Ok(binding) => {
                    self.turn_gate.bundle_sessions.commit_selection(
                        id,
                        Arc::clone(&gen_),
                        binding.bundle_selection(false),
                    );
                    self.capture_session_bundle_hooks(id, &binding, &stable_agent_id)
                        .await;
                    let plane = binding.scoped_permission().unwrap_or(&self.permission);
                    if let Some(mode) = plane.default_bundle_mode()
                        && let Err(error) = self.set_permission_mode(id, &mode).await
                    {
                        tracing::warn!(session = %id, %mode, %error, "the default permission mode is not available; the session asks");
                    }
                }
                Err(error) => {
                    tracing::warn!(session = %id, %error, "session.start bundle hook binding failed")
                }
            }
        }
        self.idle_hooks(id).session_start(id).await;
        Ok(id)
    }
    pub async fn set_additional_roots(
        &self,
        session: SessionId,
        roots: Vec<String>,
    ) -> Result<(), CoreError> {
        let proj = self.store.read_projection_core(session).await?;
        let workdir = projection_workdir(&proj)
            .ok_or_else(|| CoreError::Invalid("session not found".into()))?;
        let project_roots = self.project_roots(proj.session.project).await?;
        let roots = self.normalize_additional_roots(&workdir, &project_roots, &roots)?;
        self.emit_interactive(session, Event::SessionRootsSet { session, roots })
            .await
    }
    async fn project_roots(&self, project: Option<ProjectId>) -> Result<Vec<PathBuf>, CoreError> {
        let roots = match project {
            Some(project) => self.projects.get_project(project).await?,
            None => None,
        };
        Ok(roots
            .map(|p| p.roots.into_iter().map(PathBuf::from).collect())
            .unwrap_or_default())
    }
    pub async fn ensure_session_delete_allowed(&self, session: SessionId) -> Result<(), CoreError> {
        if self.session_lineage(session).await?.1 == 0 {
            return Ok(());
        }
        self.before_session_close(session).await
    }
    async fn before_session_close(&self, session: SessionId) -> Result<(), CoreError> {
        let Some(h) = self.session_hook_dispatcher(session) else {
            return Ok(());
        };
        h.session_close(crate::engine::hooks::NativeSessionCloseInput { session })
            .await
            .map_err(|e| CoreError::Invalid(e.to_string()))
    }
    /// Recheck under the caller's idle reservation, including legacy databases
    /// that still mark a root with persistent children as ephemeral.
    pub async fn prepare_ephemeral_reap(
        &self,
        session: SessionId,
    ) -> Result<Option<EphemeralReap<'_>>, CoreError> {
        let p = self.store.read_projection_core(session).await?;
        if !p.session.ephemeral {
            return Ok(None);
        }
        if !self.store.list_child_sessions(session).await?.is_empty() {
            self.set_session_ephemeral(session, false).await?;
            return Ok(None);
        }
        Ok(Some(EphemeralReap {
            engine: self,
            session,
            observed: EventSeq(p.last_seq),
        }))
    }
    pub async fn delete_session(&self, session: SessionId) -> Result<bool, CoreError> {
        self.before_session_close(session).await?;
        let (deleted, removed) = self.store.delete_session_tree(session).await?;
        self.finish_session_deletion(session, &removed, deleted)
            .await;
        Ok(deleted)
    }
    async fn finish_session_deletion(
        &self,
        session: SessionId,
        removed: &[SessionId],
        deleted: bool,
    ) {
        for &r in removed {
            self.executions.forget_session(r);
            self.runtime.set_session_sources(r, Vec::new());
            self.fenced_sidecars.close_session(r).await;
        }
        self.forget_deleted_session_scopes(removed);
        self.workspace_watches.remove_sessions(removed).await;
        self.session_permissions.remove(removed);
        super::host_runtime::sweep_transient(&self.transient_state, removed);
        super::host_runtime::sweep_staged(&self.staged_events, removed);
        self.tool_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|s, _| !removed.contains(s));
        if deleted {
            self.notify_session_lifecycle(session, false).await;
        }
    }
}
