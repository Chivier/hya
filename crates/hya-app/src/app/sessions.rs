//! Session commands shared by host entry points. All writes use engine operations.
//! Admission, placement and validation happen before the corresponding writes.
pub mod retention;

use super::session_content::TEMP_CHAT;
pub use super::session_content::{is_temp_chat, message_text};
use super::{
    HostControls, PersistentAgentModelControl,
    control::{ApiError, parse_msg, parse_project, parse_session},
    projects::{Projects, canonical_workdir},
    runs::{RunRegistry, SessionRuns},
    service_storage::ServiceStorage,
};
use crate::{
    bundle::BundleError,
    core_kernel::CoreError,
    engine::{
        AgentSpec, CatalogScope, CreateSession, ForkAt, ForkError, RevertError, RevertTarget,
        SessionEngine, SessionPermissionMode, TurnBinding, catalog_scope::canonical_project_path,
        fork_cut,
    },
};
use hya_api::{error::Code, v2 as pb};
use hya_domain::domain::{
    AgentName, Event, FileRestore, ModelRef, Projection, Role, SessionArchiveError, SessionId,
    SessionKind, title::is_default_or_fallback_title,
};
use hya_session::store::Project;
use std::{path::Path, sync::Arc};

mod preference;
pub use preference::DefaultAgent;

pub struct SessionDefaults<'a> {
    pub fallback: &'a AgentSpec,
    pub preferred: &'a DefaultAgent,
    pub models: Option<&'a PersistentAgentModelControl>,
    pub scratch_root: Option<&'a Path>,
}
impl SessionDefaults<'_> {
    pub fn resolve_agent_model(
        &self,
        binding: &TurnBinding,
        requested: Option<&str>,
        explicit: Option<ModelRef>,
    ) -> Result<(AgentName, ModelRef), ApiError> {
        let cand = requested
            .map(str::to_owned)
            .or_else(|| self.preferred.current())
            .unwrap_or_else(|| binding.agent_catalog().default_agent_id().to_owned());
        let def = binding.resolve_agent(&cand).ok_or_else(|| {
            ApiError::from(CoreError::bundle(BundleError::UnknownAgentId {
                agent_id: cand,
            }))
        })?;
        let agent = AgentName::new(def.stable_id);
        let model = match (explicit, self.models) {
            (Some(m), _) => m,
            (None, None) => self.fallback.model.clone(),
            (None, Some(ctrl)) => {
                let row = ctrl
                    .states(binding, &self.fallback.model)
                    .into_iter()
                    .find(|s| s.agent_id == agent.as_str())
                    .ok_or_else(|| {
                        ApiError::unavailable(
                            "Agent model control returned no state for the resolved Agent",
                        )
                    })?;
                let id = row.effective.unwrap_or_default();
                ModelRef::new(if id.provider_id == "hya" && id.model_id != "offline" {
                    id.model_id
                } else {
                    format!("{}/{}", id.provider_id, id.model_id)
                })
            }
        };
        Ok((agent, model))
    }
}

pub(super) async fn require_session(engine: &SessionEngine, s: SessionId) -> Result<(), ApiError> {
    if engine.session_exists(s).await? {
        Ok(())
    } else {
        Err(ApiError::session_not_found(&s.to_string()))
    }
}

/// Borrow a host's current capabilities only for the duration of the request.
pub struct Sessions<'a> {
    pub engine: &'a Arc<SessionEngine>,
    pub storage: &'a ServiceStorage,
    pub controls: &'a HostControls,
    pub runs: &'a RunRegistry,
}
impl Sessions<'_> {
    fn validate_model_effort_ref(&self, model: ModelRef) -> Result<ModelRef, ApiError> {
        let Some((base, suffix)) = model.as_str().rsplit_once('#') else {
            return Ok(model);
        };
        if suffix.trim().is_empty() {
            return Err(ApiError::invalid_argument(format!(
                "model reference `{model}` ends with an empty `#effort` suffix"
            )));
        }
        let snap = self.engine.provider_catalog_snapshot();
        let router = self.engine.provider_router();
        let router_models;
        let row = if let Some(r) = snap
            .models()
            .iter()
            .find(|r| base == format!("{}/{}", r.provider_id, r.model_id) || base == r.model_id)
        {
            Some(r)
        } else {
            router_models = router.catalog();
            router_models
                .iter()
                .find(|r| base == format!("{}/{}", r.provider_id, r.model_id) || base == r.model_id)
        };
        let Some(parsed) = crate::provider::ReasoningEffort::parse(suffix) else {
            if row.is_some() {
                return Err(ApiError::invalid_argument(format!(
                    "unknown thinking effort `{suffix}` for `{base}`"
                )));
            }
            return Ok(model);
        };
        if let Some(r) = row {
            let provider_kind = snap
                .providers()
                .iter()
                .find(|p| p.provider_id == r.provider_id)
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
                crate::provider::ReasoningEffort::Ultra
                    | crate::provider::ReasoningEffort::Persistent
            );
            let has_variant = r
                .reasoning_variants
                .iter()
                .any(|v| crate::provider::ReasoningEffort::parse(v) == Some(parsed));
            if is_grok_unsupported {
                return Err(ApiError::invalid_argument(format!(
                    "model `{base}` does not support `{}` reasoning effort",
                    parsed.as_str()
                )));
            }
            if is_strict_variants {
                if r.reasoning == Some(false) || !r.capabilities.reasoning_request {
                    return Err(ApiError::invalid_argument(format!(
                        "model `{base}` does not support `{}` reasoning effort",
                        parsed.as_str()
                    )));
                }
                if !r.reasoning_variants.is_empty() && !has_variant {
                    return Err(ApiError::invalid_argument(format!(
                        "model `{base}` does not support `{}` reasoning effort (supported: {})",
                        parsed.as_str(),
                        r.reasoning_variants.join(", ")
                    )));
                }
            } else if is_ultra_or_persistent
                && (r.reasoning == Some(false) || !r.capabilities.reasoning_request || !has_variant)
            {
                return Err(ApiError::invalid_argument(
                    if r.reasoning_variants.is_empty() {
                        format!(
                            "model `{base}` does not support `{}` reasoning effort",
                            parsed.as_str()
                        )
                    } else {
                        format!(
                            "model `{base}` does not support `{}` reasoning effort (supported: {})",
                            parsed.as_str(),
                            r.reasoning_variants.join(", ")
                        )
                    },
                ));
            }
        }
        Ok(ModelRef::new(format!("{base}#{}", parsed.as_str())))
    }

    fn projects(&self) -> Projects<'_> {
        Projects::new(self.storage, self.controls, self.engine)
    }
    fn session_runs(&self) -> SessionRuns<'_> {
        self.runs.for_engine(self.engine)
    }
    async fn proj_core(&self, id: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.storage.sessions().read_projection_core(id).await?)
    }
    pub async fn require(&self, s: SessionId) -> Result<(), ApiError> {
        require_session(self.engine, s).await
    }
    pub async fn create(
        &self,
        req: pb::CreateSessionRequest,
        defaults: &SessionDefaults<'_>,
        schedule: impl FnOnce(SessionId),
    ) -> Result<SessionId, ApiError> {
        SessionEngine::validate_session_instructions(req.instructions.as_deref())?;
        let (session_id, parent, workdir, scope, kind) =
            self.placement(&req, defaults.scratch_root).await?;
        let requested = Some(req.agent.trim()).filter(|a| !a.is_empty());
        let explicit = Some(req.model.trim())
            .filter(|m| !m.is_empty())
            .map(|m| self.validate_model_effort_ref(ModelRef::new(m)))
            .transpose()?;
        let binding = self
            .engine
            .bind_scope_runtime(&scope, Path::new(&workdir))
            .await?;
        let (agent, model) = defaults.resolve_agent_model(&binding, requested, explicit)?;
        drop(binding);
        let (temp_chat, ephemeral) = (
            req.temp_chat && parent.is_none(),
            req.title.is_empty() && req.ephemeral && parent.is_none(),
        );
        let session = self
            .engine
            .create_with_instructions(
                Some(session_id),
                CreateSession {
                    parent,
                    agent,
                    model,
                    workdir,
                    project: scope.project_id(),
                    kind,
                    additional_roots: req.additional_roots,
                },
                temp_chat.then(|| serde_json::json!({ TEMP_CHAT: true })),
                ephemeral,
                None,
                req.instructions,
            )
            .await?;
        if temp_chat || ephemeral {
            schedule(session);
        }
        if !req.title.is_empty() {
            self.engine.set_title(session, req.title).await?;
        }
        if parent.is_none() && scope.project_id().is_some() {
            self.controls.notify_projects_updated();
        }
        Ok(session)
    }
    async fn placement(
        &self,
        req: &pb::CreateSessionRequest,
        scratch: Option<&Path>,
    ) -> Result<
        (
            SessionId,
            Option<SessionId>,
            String,
            CatalogScope,
            SessionKind,
        ),
        ApiError,
    > {
        let session = SessionId::new();
        let kind = pb::SessionKind::try_from(req.kind).map_err(|_| {
            ApiError::invalid_argument(format!("unknown session kind: {}", req.kind))
        })?;
        let workdir = req
            .workdir
            .as_deref()
            .map(str::trim)
            .filter(|w| !w.is_empty());
        let project_id = req.project_id.trim();
        if !req.parent.trim().is_empty() {
            let parent = parse_session(req.parent.trim())?;
            if !project_id.is_empty() || kind != pb::SessionKind::Unspecified {
                return Err(ApiError::invalid_argument(
                    "a child session joins its parent's project: leave projectId and kind unset",
                ));
            }
            let p = self.proj_core(parent).await?;
            let raw = workdir
                .or(p.session.workdir.as_deref())
                .ok_or_else(|| ApiError::session_not_found(&parent.to_string()))?;
            let w = canonical_workdir(raw)?;
            let proj = match p.session.project {
                Some(id) => self.projects().get(id).await?,
                None => None,
            };
            return Ok((
                session,
                Some(parent),
                w.clone(),
                self.checked_scope(&w, proj)?,
                p.session.kind,
            ));
        }
        if kind == pb::SessionKind::Temporary {
            if !project_id.is_empty() || workdir.is_some() {
                return Err(ApiError::invalid_argument(
                    "a temporary session has no project and no workdir: the server creates its scratch directory",
                ));
            }
            self.engine
                .validate_additional_roots(&req.additional_roots)?;
            let w = self.create_scratch_dir(scratch, session)?;
            return Ok((
                session,
                None,
                w.clone(),
                CatalogScope::Directory(w.into()),
                SessionKind::Temporary,
            ));
        }
        if !project_id.is_empty() {
            let proj = self.projects().require(parse_project(project_id)?).await?;
            let raw = workdir
                .or_else(|| proj.roots.first().map(String::as_str))
                .ok_or_else(|| ApiError::internal("project has no roots"))?;
            let w = canonical_workdir(raw)?;
            if !proj.roots.iter().any(|r| {
                canonical_project_path(Path::new(r)).is_ok_and(|c| Path::new(&w).starts_with(c))
            }) {
                return Err(ApiError::invalid_argument(format!(
                    "workdir {w} is outside the roots of project {}",
                    proj.id
                )));
            }
            return Ok((
                session,
                None,
                w.clone(),
                self.checked_scope(&w, Some(proj))?,
                SessionKind::Project,
            ));
        }
        let Some(workdir) = workdir else {
            return Err(ApiError::invalid_argument(
                "a session needs a projectId, a workdir, or kind SESSION_KIND_TEMPORARY",
            ));
        };
        let w = canonical_workdir(workdir)?;
        if req.temp_chat {
            self.projects().check_trust(&w)?;
            let proj = self.projects().resolve(Path::new(&w)).await?;
            let kind = if proj.is_some() {
                SessionKind::Project
            } else {
                SessionKind::Temporary
            };
            return Ok((
                session,
                None,
                w.clone(),
                self.checked_scope(&w, proj)?,
                kind,
            ));
        }
        // Reject bad roots before implicit Project registration writes durable state.
        self.engine
            .validate_additional_roots(&req.additional_roots)?;
        let (proj, _) = self.projects().ensure_for_path(&w).await?;
        let scope = CatalogScope::Project {
            id: proj.id,
            roots: proj.roots.into_iter().map(Into::into).collect(),
        };
        Ok((session, None, w, scope, SessionKind::Project))
    }

    pub fn checked_scope(
        &self,
        workdir: &str,
        project: Option<Project>,
    ) -> Result<CatalogScope, ApiError> {
        self.projects()
            .check_placement(workdir, project.as_ref().map_or(&[], |p| &p.roots))?;
        Ok(match project {
            Some(p) => CatalogScope::Project {
                id: p.id,
                roots: p.roots.into_iter().map(Into::into).collect(),
            },
            None => CatalogScope::Directory(workdir.into()),
        })
    }
    fn create_scratch_dir(
        &self,
        scratch: Option<&Path>,
        session: SessionId,
    ) -> Result<String, ApiError> {
        let root = scratch.ok_or_else(|| {
            ApiError::unavailable(
                "temporary sessions need XDG_CACHE_HOME or HOME for their scratch directory",
            )
        })?;
        let dir = root.join(session.to_string());
        let s = dir.to_str().ok_or_else(|| {
            ApiError::internal(format!(
                "scratch directory {} is not valid UTF-8",
                dir.display()
            ))
        })?;
        let workdir = canonical_workdir(s)?;
        self.projects().check_trust(&workdir)?;
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            b.mode(0o700);
        }
        b.create(&dir).map_err(|e| {
            ApiError::internal(format!("create scratch directory {}: {e}", dir.display()))
        })?;
        Ok(workdir)
    }

    pub async fn update(
        &self,
        s: SessionId,
        req: pb::UpdateSessionRequest,
    ) -> Result<(), ApiError> {
        self.require(s).await?;
        let instructions = req
            .instructions
            .map(|patch| (!patch.text.is_empty()).then_some(patch.text));
        if let Some(text) = &instructions {
            SessionEngine::validate_session_instructions(text.as_deref())?;
        }
        let touches_meta = req.model.as_deref().is_some_and(|m| !m.is_empty())
            || req.agent.as_deref().is_some_and(|a| !a.is_empty())
            || req.permission_mode.is_some();
        if req.model.as_deref().is_some_and(|m| !m.is_empty())
            || req.agent.as_deref().is_some_and(|a| !a.is_empty())
        {
            self.engine.ensure_external_turn_allowed(s).await?;
        }
        if let Some(m) = req.permission_mode.as_deref()
            && SessionPermissionMode::parse(m).is_none()
        {
            return Err(ApiError::invalid_argument(format!(
                "unknown permission mode: {m:?}"
            )));
        }
        if req.archived == Some(true) && self.proj_core(s).await?.session.parent.is_some() {
            return Err(ApiError::invalid_argument(
                SessionArchiveError::NotRoot.to_string(),
            ));
        }
        if let Some(roots) = req.additional_roots {
            self.engine.set_additional_roots(s, roots.roots).await?;
        }
        if let Some(t) = req.title.filter(|t| !t.is_empty()) {
            self.engine.set_title(s, t).await?;
        }
        let model = req
            .model
            .filter(|m| !m.is_empty())
            .map(|m| self.validate_model_effort_ref(ModelRef::new(m)))
            .transpose()?;
        if let Some(m) = &model {
            self.engine.switch_model(s, m.clone()).await?;
        }
        if let Some(a) = req.agent.filter(|a| !a.is_empty()) {
            self.engine.switch_agent(s, AgentName::new(a)).await?;
        }
        if let Some(m) = model
            && let Some(a) = self.proj_core(s).await?.session.agent.clone()
        {
            self.engine.set_agent_model_override(s, a, Some(m)).await?;
        }
        if let Some(mode) = req.permission_mode {
            let root = self.engine.set_permission_mode(s, &mode).await?;
            self.controls
                .permissions()
                .reevaluate_tree(self.engine, root)
                .await;
        }
        if touches_meta {
            self.controls.catalog().invalidate();
        }
        match req.archived {
            Some(true) => {
                self.engine.archive_session(s).await?;
            }
            Some(false) => {
                self.engine.unarchive_session(s).await?;
            }
            None => {}
        }
        if let Some(text) = instructions {
            self.engine.set_session_instructions(s, text).await?;
        }
        Ok(())
    }
    pub async fn fork(
        &self,
        src: SessionId,
        req: pb::ForkSessionRequest,
        fallback: &AgentSpec,
    ) -> Result<(SessionId, String), ApiError> {
        let envs = self.engine.replay(src).await?;
        if envs.is_empty() {
            return Err(ApiError::session_not_found(&src.to_string()));
        }
        let mut proj = Projection::from_events(&envs);
        let workdir = canonical_workdir(
            proj.session
                .workdir
                .as_deref()
                .ok_or_else(|| ApiError::session_not_found(&src.to_string()))?,
        )?;
        let project = match proj.session.project {
            Some(pid) => self.projects().get(pid).await?,
            None => None,
        };
        self.checked_scope(&workdir, project)?;
        let at = if !req.message_id.is_empty() {
            ForkAt::Message(parse_msg(&req.message_id)?)
        } else if req.until_seq > 0 {
            ForkAt::UntilSeq(req.until_seq)
        } else {
            ForkAt::Head
        };
        let before = fork_cut(&envs, &mut proj, at).map_err(|e| match e {
            ForkError::MessageNotFound(_) => ApiError::not_found(e.to_string()),
            ForkError::NotUserMessage(_) => ApiError::invalid_argument(e.to_string()),
        })?;
        // A fork has no writer to finish an open reply. Check the exact snapshot we copy.
        if proj
            .session
            .messages
            .iter()
            .take_while(|m| Some(m.id) != before)
            .any(|m| m.role == Role::Assistant && m.finish.is_none())
        {
            return Err(ApiError::session_busy());
        }
        let prompt_text = match at {
            ForkAt::Message(cut) => proj
                .session
                .messages
                .iter()
                .find(|m| m.id == cut)
                .map(|m| message_text(&m.parts))
                .unwrap_or_default(),
            _ => String::new(),
        };
        // A source root that is gone, replaced, or no longer trusted is not copied.
        let additional_roots = proj
            .session
            .additional_roots
            .iter()
            .filter(|root| {
                self.engine
                    .validate_additional_roots(std::slice::from_ref(*root))
                    .is_ok_and(|valid| valid.as_slice() == std::slice::from_ref(*root))
            })
            .cloned()
            .collect();
        let target = self
            .engine
            .create_with_instructions(
                None,
                CreateSession {
                    parent: None,
                    agent: proj
                        .session
                        .agent
                        .clone()
                        .unwrap_or_else(|| fallback.name.clone()),
                    model: proj
                        .session
                        .model
                        .clone()
                        .unwrap_or_else(|| fallback.model.clone()),
                    workdir,
                    project: proj.session.project,
                    kind: proj.session.kind,
                    additional_roots,
                },
                None,
                false,
                None,
                proj.session.instructions.clone(),
            )
            .await?;
        self.engine.set_session_ephemeral(src, false).await?;
        self.engine
            .record_session_forked(target, src, before)
            .await?;
        let base = proj
            .session
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !is_default_or_fallback_title(t));
        let title = match base {
            Some(t) if t.ends_with(" (fork)") => t.to_owned(),
            Some(t) => format!("{t} (fork)"),
            None => format!("{src} (fork)"),
        };
        self.engine.set_title(target, title).await?;
        if let Some(mut meta) = proj.session.metadata.clone() {
            if let Some(obj) = meta.as_object_mut() {
                use hya_domain::domain::projection::{
                    INTERACTION_METADATA_KEY, INTERACTION_STARTERS_KEY,
                };
                obj.remove(TEMP_CHAT);
                obj.remove(INTERACTION_STARTERS_KEY);
                if let Some(original) = obj.remove(INTERACTION_METADATA_KEY) {
                    meta = original;
                }
            }
            if meta.as_object().is_none_or(|o| !o.is_empty()) {
                self.engine.set_metadata(target, meta).await?;
            }
        }
        self.engine
            .copy_messages_to_session(target, &proj, before)
            .await?;
        Ok((target, prompt_text))
    }
    pub async fn compact(&self, s: SessionId) -> Result<pb::CompactSessionResponse, ApiError> {
        let marker = self
            .engine
            .summarize_session(s)
            .await
            .map_err(|e| map_session_err(&s.to_string(), e))?;
        let strategy = self
            .engine
            .replay(s)
            .await?
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                Event::ContextCompacted {
                    message, strategy, ..
                } if *message == marker => Some(*strategy),
                _ => None,
            })
            .ok_or_else(|| ApiError::invalid_argument("compaction record missing"))?;
        Ok(pb::CompactSessionResponse {
            compacted_until_seq: self.engine.read_projection_shared(s).await?.last_seq,
            strategy: strategy.as_str().into(),
        })
    }
    /// Rebind an idle local session tree to the latest runtime generation.
    /// The host handles process ownership and notifies its subscribers.
    pub async fn rebind(&self, s: SessionId, force_cancel: bool) -> Result<(u64, u64), ApiError> {
        self.require(s).await?;
        if self.session_runs().is_busy(s) && !force_cancel {
            self.engine.mark_rebind_on_next_start(s);
            return Err(ApiError::failed_precondition(
                "session has an active turn; pass force_cancel=true or cancel it first",
            ));
        }
        if force_cancel {
            self.session_runs().prepare_reload_tree(s, true).await;
        }
        match self.engine.rebind_session_generation(s) {
            Ok(pair) => Ok(pair),
            Err(crate::engine::SessionRebindError::Busy) => Err(ApiError::failed_precondition(
                "session tree has active work; pass force_cancel=true or wait for idle",
            )),
            Err(crate::engine::SessionRebindError::NotFound) => {
                Err(ApiError::session_not_found(&s.to_string()))
            }
            Err(crate::engine::SessionRebindError::Core(err)) => Err(err.into()),
        }
    }
    pub async fn refresh_context(
        &self,
        s: SessionId,
    ) -> Result<pb::RefreshSessionContextResponse, ApiError> {
        self.require(s).await?;
        if self.session_runs().is_busy(s) {
            return Err(ApiError::session_busy());
        }
        let _run = self
            .session_runs()
            .start_run(s)
            .ok_or_else(ApiError::session_busy)?;
        Ok(pb::RefreshSessionContextResponse {
            pending: self
                .engine
                .refresh_initial_context(s)
                .await
                .map_err(|e| map_session_err(&s.to_string(), e))?,
        })
    }
    pub async fn revert(
        &self,
        s: SessionId,
        req: pb::RevertSessionRequest,
    ) -> Result<Vec<FileRestore>, ApiError> {
        self.require(s).await?;
        self.engine.ensure_external_turn_allowed(s).await?;
        if !req.undo && req.until_seq != 0 {
            return Err(ApiError::invalid_argument(
                "untilSeq is not supported by RevertSession; pass messageId",
            ));
        }
        let target = if req.message_id.is_empty() {
            RevertTarget::LastUserMessage
        } else {
            RevertTarget::Message(parse_msg(&req.message_id)?)
        };
        if self.session_runs().is_busy(s) {
            return Err(ApiError::session_busy());
        }
        let run = self
            .session_runs()
            .start_run(s)
            .ok_or_else(ApiError::session_busy)?;
        let res = if req.undo {
            self.engine.unrevert_session(s).await
        } else {
            self.engine.revert_session(s, target).await.map(|o| o.files)
        };
        let files = res.map_err(|e| match e {
            RevertError::SessionNotFound => ApiError::new(Code::SessionNotFound, e.to_string()),
            RevertError::Busy => ApiError::session_busy(),
            RevertError::MessageNotFound(_) => ApiError::not_found(e.to_string()),
            RevertError::Workspace(_) => ApiError::failed_precondition(e.to_string()),
            RevertError::Core(c) => ApiError::from(c),
            _ => ApiError::invalid_argument(e.to_string()),
        })?;
        drop(run);
        Ok(files)
    }
}

fn map_session_err(id: &str, err: CoreError) -> ApiError {
    match err {
        CoreError::Invalid(m) if m == "session not found" => ApiError::session_not_found(id),
        CoreError::Invalid(m) if m == "session busy" => ApiError::session_busy(),
        other => ApiError::from(other),
    }
}
