use super::{AppHostRuntime, bad, map_core, unavail};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentSpec, CreateSession, DrivenTurn, DrivenTurnAdmission, DrivenTurnEnd, ExplicitModelRoute,
    ExplicitModelRouteCandidate, ExplicitTurnRoute, SessionEngine,
};
use crate::provider::ReasoningEffort;
use crate::tool::host_runtime::{
    HostError, SIDECAR_LOST, TurnAdmission, TurnOutcome, TurnSpawnRequest, TurnStart,
    TurnStartRequest, TurnStarted, TurnStatus, ports,
};
use hya_domain::domain::projection::INTERACTION_STARTERS_KEY;
use hya_domain::domain::{
    ActorClaim, Event, FinishCause, FinishReason, MessageId, PartProjection, Role, SessionId,
    SessionKind, TurnId,
};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use tokio_util::sync::CancellationToken;

fn map_turn(e: CoreError) -> HostError {
    match e {
        CoreError::Store(crate::store::StoreError::StaleBundleClaim { .. }) => {
            HostError::StaleClaim(e.to_string())
        }
        other => map_core(other),
    }
}

fn empty_outcome(session: SessionId, turn_id: Option<TurnId>) -> TurnOutcome {
    TurnOutcome {
        session,
        turn_id,
        message_id: None,
        finish_reason: None,
        output_text: String::new(),
        error: None,
        route_outcomes: Vec::new(),
    }
}

async fn extract_turn_outcome(
    engine: &SessionEngine,
    session: SessionId,
    turn_id: Option<TurnId>,
    message: MessageId,
    result: Result<DrivenTurnEnd, CoreError>,
) -> Result<TurnOutcome, HostError> {
    let end = match result {
        Err(CoreError::Cancelled) if turn_id.is_some() => {
            DrivenTurnEnd::Finished(FinishReason::Cancelled)
        }
        other => other.map_err(map_turn)?,
    };
    let finish = match end {
        DrivenTurnEnd::Skipped => return Ok(empty_outcome(session, turn_id)),
        DrivenTurnEnd::SidecarLost => return Err(unavail(SIDECAR_LOST)),
        DrivenTurnEnd::SidecarLostStopFailed(e) => {
            return Err(unavail(format!(
                "{SIDECAR_LOST}; sidecar did not stop: {e}"
            )));
        }
        DrivenTurnEnd::Finished(finish) => finish,
    };
    let proj = engine
        .read_projection_shared(session)
        .await
        .map_err(map_core)?;
    let Some(msg) = proj
        .session
        .messages
        .iter()
        .rev()
        .find(|m| m.id == message && m.role == Role::Assistant)
    else {
        return Ok(TurnOutcome {
            finish_reason: Some(finish),
            ..empty_outcome(session, turn_id)
        });
    };
    let output_text = msg
        .parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Ok(TurnOutcome {
        session,
        turn_id,
        message_id: Some(msg.id),
        finish_reason: msg.finish,
        output_text,
        error: None,
        route_outcomes: Vec::new(),
    })
}

impl AppHostRuntime {
    async fn spawn_session_inner(
        &self,
        req: TurnSpawnRequest,
        starter: Option<&str>,
        started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        if cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        let engine = self.engine()?;
        let pm = match req.parent {
            Some(p) => ports::SessionRead::session_metadata(self, p)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let wd = req
            .workdir
            .or_else(|| {
                pm.as_ref()
                    .and_then(|m| m.workdir.as_ref())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| self.default_agent.workdir.clone());
        let model = req
            .model
            .or_else(|| pm.as_ref().and_then(|m| m.model.clone()))
            .unwrap_or_else(|| self.default_agent.model.clone());
        let child = engine
            .create_with_options(
                None,
                CreateSession {
                    parent: req.parent,
                    agent: req.agent.clone(),
                    model: model.clone(),
                    workdir: wd.to_string_lossy().into_owned(),
                    project: None,
                    kind: SessionKind::Project,
                    additional_roots: Vec::new(),
                },
                req.metadata,
                false,
                starter,
            )
            .await
            .map_err(map_core)?;
        if let Some(pin) = self
            .interactions
            .get()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|q| q.child_session_pin())
        {
            pin(child).await;
        }
        let lease = engine.try_begin_turn(child).map_err(map_turn)?;
        // The prompt is the turn's public id from when it holds the session.
        let prompt = MessageId::new();
        lease.set_prompt(prompt);
        let turn_id = lease.turn_id();
        if let Some(started) = started {
            started(child, turn_id).await?;
        }
        let b = engine
            .bind_session_runtime(req.parent.unwrap_or(child), &wd)
            .await
            .map_err(map_core)?;
        engine
            .capture_session_bundle_hooks(child, &b, req.agent.as_str())
            .await;
        engine
            .admit_user_prompt_with_id_and_binding(
                None,
                child,
                prompt,
                req.prompt,
                &b,
                req.agent.as_str(),
            )
            .await
            .map_err(map_core)?;
        let spec = AgentSpec {
            name: req.agent,
            model,
            system_prompt: self.default_agent.system_prompt.clone(),
            workdir: wd,
            reasoning: self.default_agent.reasoning,
        };
        let turn = DrivenTurn {
            agent: spec,
            binding: b,
            resolved: None,
            claim: None,
            guidance: None,
            route: None,
            lease: Some(lease),
            admitted_prompt: None,
        };
        let message = MessageId::new();
        let result = engine
            .run_driven_turn_with_admission(
                child,
                turn,
                &self.fenced_sidecars,
                None,
                cancel,
                message,
            )
            .await;
        extract_turn_outcome(&engine, child, Some(turn_id), message, result).await
    }

    async fn run_turn_inner(
        &self,
        req: TurnStartRequest,
        starter: Option<&str>,
        admission: Option<Arc<dyn TurnAdmission>>,
        started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        if cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        let (engine, session) = (self.engine()?, req.session);
        // A turn requested here is about to start: a server turn awaiting
        // background work treats it as pending (`ServerState::background_work`).
        let _active = engine.note_bundle_activity(session);
        let meta = ports::SessionRead::session_metadata(self, session).await?;
        let wd = meta
            .as_ref()
            .and_then(|m| m.workdir.as_deref())
            .filter(|w| !w.is_empty())
            .map_or_else(|| self.default_agent.workdir.clone(), PathBuf::from);
        // A turn runs as its session's agent, fenced or not; another agent
        // needs its own session.
        if let Some(named) = &req.agent
            && let Some(own) = meta.as_ref().and_then(|m| m.agent.as_ref())
            && named != own
        {
            return Err(bad(format!(
                "session `{session}` runs as agent `{own}`, not `{named}`"
            )));
        }
        let agent = req
            .agent
            .or_else(|| meta.as_ref().and_then(|m| m.agent.clone()))
            .unwrap_or_else(|| self.default_agent.name.clone());
        let (fenced, has_adm) = (req.actor_claim.is_some(), admission.is_some());
        let lease = match req.start {
            TurnStart::Always => engine
                .begin_turn(session, &cancel)
                .await
                .map_err(map_turn)?,
            TurnStart::IfIdle => match engine.try_begin_session_turn(session).await {
                Ok(l) => Some(l),
                Err(CoreError::Cancelled) if !fenced && req.prompt.is_none() => None,
                Err(CoreError::TurnAlreadyActive { .. }) => {
                    return Err(HostError::Conflict(format!(
                        "session `{session}` has an active turn"
                    )));
                }
                Err(e) => return Err(map_turn(e)),
            },
        };
        if lease.is_none() && (fenced || req.prompt.is_some() || cancel.is_cancelled()) {
            return Err(HostError::Cancelled);
        }
        let turn_id = lease.as_ref().map(|lease| lease.turn_id());
        // The turn's public id from when it holds the session: the prompt it
        // admits, or the user row a continuation answers.
        let prompt = req.prompt.map(|text| (MessageId::new(), text));
        let answered = match (&prompt, has_adm) {
            (None, false) => engine
                .read_projection_shared(session)
                .await
                .map_err(map_core)?
                .session
                .messages
                .last()
                .filter(|m| m.role == Role::User)
                .map(|m| m.id),
            _ => None,
        };
        if let (Some(lease), Some(id)) = (&lease, prompt.as_ref().map(|p| p.0).or(answered)) {
            lease.set_prompt(id);
        }
        if let (Some(started), Some(turn_id)) = (started, turn_id) {
            started(session, turn_id).await?;
        }
        let (binding, spec, resolved) = if fenced {
            let parent = meta.as_ref().and_then(|m| m.parent).ok_or_else(|| {
                bad(format!(
                    "fenced turn on `{session}`, which has no parent session"
                ))
            })?;
            let lr = lease.as_ref().ok_or(HostError::Cancelled)?;
            let pb = engine
                .prepare_fenced_turn_runtime(lr, parent, &wd)
                .await
                .map_err(map_core)?;
            let (mut s, r, p) =
                self.resolve_member(&engine, &pb, &wd, None, &agent, req.route.as_ref())?;
            if let Some(sys) = req.system_override {
                s.system_prompt = sys;
            }
            if let Some(m) = req.model {
                s.model = m;
            }
            (pb, s, Some((r, p)))
        } else {
            let b = match &lease {
                Some(l) => engine.prepare_turn_runtime(l).await,
                None => engine.bind_session_runtime(session, &wd).await,
            }
            .map_err(map_core)?;
            let model = req
                .model
                .or_else(|| meta.as_ref().and_then(|m| m.model.clone()))
                .unwrap_or_else(|| self.default_agent.model.clone());
            let sys = req
                .system_override
                .unwrap_or_else(|| self.default_agent.system_prompt.clone());
            (
                b,
                AgentSpec {
                    name: agent.clone(),
                    model,
                    system_prompt: sys,
                    workdir: wd,
                    reasoning: self.default_agent.reasoning,
                },
                None,
            )
        };
        let admitted_prompt = if let Some((id, text)) = prompt {
            engine
                .admit_user_prompt_with_id_and_binding(
                    req.actor_claim.as_ref(),
                    session,
                    id,
                    text,
                    &binding,
                    agent.as_str(),
                )
                .await
                .map_err(map_turn)?;
            fenced.then_some(id)
        } else {
            answered.filter(|_| !fenced)
        };
        let adm_err: Arc<Mutex<Option<HostError>>> = Arc::default();
        let starter = starter
            .filter(|bundle| {
                meta.as_ref().is_none_or(|m| {
                    !m.metadata
                        .get(INTERACTION_STARTERS_KEY)
                        .and_then(Value::as_array)
                        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(*bundle)))
                })
            })
            .map(str::to_owned);
        if admission.is_none()
            && lease.is_some()
            && let Some(bundle) = &starter
        {
            engine
                .emit_for_actor(
                    req.actor_claim.as_ref(),
                    session,
                    Event::InteractionStarterRecorded {
                        session,
                        bundle: bundle.clone(),
                    },
                )
                .await
                .map_err(map_core)?;
        }
        let driven_adm = admission.map(|adm| {
            let slot = Arc::clone(&adm_err);
            let engine = engine.clone();
            let claim = req.actor_claim;
            let cb: DrivenTurnAdmission = Box::new(move |cancel| {
                Box::pin(async move {
                    let prompt = adm.admit(turn_id, cancel.clone()).await.map_err(|e| {
                        if cancel.is_cancelled() && matches!(e, HostError::Cancelled) {
                            return CoreError::Cancelled;
                        }
                        let m = e.to_string();
                        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                        CoreError::Invalid(m)
                    })?;
                    if prompt.is_some()
                        && let Some(bundle) = starter
                    {
                        engine
                            .emit_for_actor(
                                claim.as_ref(),
                                session,
                                Event::InteractionStarterRecorded { session, bundle },
                            )
                            .await?;
                    }
                    Ok(prompt)
                })
            });
            cb
        });
        let route = req.route.as_ref().map(|r| {
            ExplicitTurnRoute::new(ExplicitModelRoute {
                candidates: r
                    .candidates
                    .iter()
                    .map(|c| ExplicitModelRouteCandidate {
                        model: c.model.clone(),
                        reasoning: ReasoningEffort::parse(&c.reasoning)
                            .unwrap_or(ReasoningEffort::Off),
                    })
                    .collect(),
                selected_index: r.selected_index,
            })
        });
        let turn = DrivenTurn {
            agent: spec,
            binding,
            resolved,
            claim: req.actor_claim,
            guidance: req.guidance.map(Arc::from),
            route: route.clone(),
            lease,
            admitted_prompt,
        };
        let message = MessageId::new();
        let result = engine
            .run_driven_turn_with_admission(
                session,
                turn,
                &self.fenced_sidecars,
                driven_adm,
                cancel,
                message,
            )
            .await;
        if result.is_err()
            && let Some(err) = adm_err
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            return Err(err);
        }
        let mut out = extract_turn_outcome(&engine, session, turn_id, message, result).await?;
        out.route_outcomes = route
            .as_ref()
            .map_or_else(Vec::new, ExplicitTurnRoute::outcomes);
        Ok(out)
    }
}

impl ports::TurnControl for AppHostRuntime {
    host_on! { self;
        run_turn(req: TurnStartRequest, cancel: CancellationToken) -> TurnOutcome { self.run_turn_inner(req, None, None, None, cancel).await }
        run_turn_with_admission(req: TurnStartRequest, adm: Arc<dyn TurnAdmission>, cancel: CancellationToken) -> TurnOutcome { self.run_turn_inner(req, None, Some(adm), None, cancel).await }
        stop_fenced_sidecar(claim: ActorClaim) -> () { self.fenced_sidecars.release_checked(&claim).await.map_err(map_core) }
        spawn_session_and_run(req: TurnSpawnRequest, cancel: CancellationToken) -> TurnOutcome { self.spawn_session_inner(req, None, None, cancel).await }
        spawn_bundle_session_and_run(bundle: &'a str, req: TurnSpawnRequest, started: Option<TurnStarted>, cancel: CancellationToken) -> TurnOutcome { self.spawn_session_inner(req, Some(bundle), started, cancel).await }
        run_bundle_turn(bundle: &'a str, req: TurnStartRequest, adm: Option<Arc<dyn TurnAdmission>>, started: Option<TurnStarted>, cancel: CancellationToken) -> TurnOutcome { self.run_turn_inner(req, Some(bundle), adm, started, cancel).await }
        user_text(session: SessionId, text: String) -> String { self.engine()?.user_text_for(session, text).await.map_err(map_core) }
    }
    host_async! { self;
        cancel_turn(session: SessionId, reason: Option<String>, turn_id: Option<String>) -> bool {
            if turn_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err(bad("turn_id must not be blank"));
            }
            let cause = reason.map_or(FinishCause::UserCancel, |r| serde_json::from_value(Value::String(r)).unwrap_or(FinishCause::Other));
            let engine = self.engine()?;
            Ok(match turn_id.as_deref() {
                Some(id) => engine.cancel_turn_with_id(session, cause, id),
                None => engine.cancel_turn(session, cause),
            })
        }
        turn_status(session: SessionId) -> TurnStatus { Ok(self.engine()?.active_turn_id(session).map_or(TurnStatus::Idle, TurnStatus::Running)) }
    }
}
