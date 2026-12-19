//! Local turn admission, execution, cancellation and replay. Hosts route to
//! the owning process first. A running turn holds no transport or host handle.
use super::{
    commands::{CatalogPlace, CommandCatalog, expand_session_prompt},
    control::ApiError,
    runs::{
        CompletionResult, RunGuard, RunRegistry, SessionRuns, SettlementControl, SettlementInput,
        TurnCompletion,
    },
    service_storage::SessionQueries,
    sessions::require_session,
};
use crate::{
    core_kernel::CoreError,
    engine::{
        AgentSpec, SessionEngine, SteerOutcome, TurnOutcomeWatch,
        attachments::{PromptAttachment, validate_prompt_attachments},
    },
    tool::host_runtime::TurnStart,
};
use futures::future::BoxFuture;
use hya_api::v2::{self as pb, create_turn_request::Kind};
use hya_domain::domain::{
    AgentName, FinishReason, MessageId, MessageProjection, ModelRef, Projection, Role, SessionId,
};
use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

/// Request-scoped capabilities. The default agent is only read during admission.
pub struct Turns<'a> {
    pub catalog: CommandCatalog<'a>,
    pub agent: &'a AgentSpec,
    pub queries: &'a dyn SessionQueries,
    pub runs: &'a RunRegistry,
}

/// Only the state needed after the caller has received its admission response.
struct TurnRunner {
    engine: Arc<SessionEngine>,
    runs: RunRegistry,
    trust_configured: bool,
    user_root: Option<PathBuf>,
}

/// An interactive host can acknowledge cancellation immediately and register
/// the remaining work with its own shutdown barrier.
#[must_use = "drive the pending cancellation to completion"]
pub struct Cancellation {
    pub info: pb::TurnInfo,
    pub settle: Option<BoxFuture<'static, ()>>,
}

impl Turns<'_> {
    fn runner(&self) -> TurnRunner {
        TurnRunner {
            engine: self.catalog.engine.clone(),
            runs: self.runs.clone(),
            trust_configured: self.catalog.trust_configured,
            user_root: self.catalog.user_root.map(PathBuf::from),
        }
    }
    fn session_runs(&self) -> SessionRuns<'_> {
        self.runs.for_engine(self.catalog.engine)
    }

    pub async fn create(
        &self,
        session: SessionId,
        kind: Option<Kind>,
        follow: bool,
        client_message_id: Option<String>,
    ) -> Result<pb::CreateTurnResponse, ApiError> {
        require_session(self.catalog.engine, session).await?;
        if client_message_id.is_some() && !matches!(kind, Some(Kind::Prompt(_))) {
            return Err(ApiError::invalid_argument(
                "clientMessageId applies to prompt turns only",
            ));
        }
        self.catalog
            .engine
            .ensure_external_turn_allowed(session)
            .await?;
        let message = MessageId::new();
        let (explicit, admission) = match kind {
            Some(Kind::Prompt(p)) => {
                let mut atts: Vec<_> = p
                    .attachments
                    .into_iter()
                    .map(|a| PromptAttachment {
                        name: a.name,
                        mime: a.mime,
                        data: a.data,
                        path: Some(a.path),
                    })
                    .collect();
                validate_prompt_attachments(&mut atts)
                    .map_err(|e| ApiError::invalid_argument(e.to_string()))?;
                (
                    None,
                    Admission::Prompt {
                        message,
                        text: p.text,
                        attachments: atts,
                        client_message_id,
                    },
                )
            }
            Some(Kind::Command(c)) => (
                (!c.model.trim().is_empty()).then(|| ModelRef::new(c.model.trim())),
                Admission::Command {
                    message,
                    command: c.command,
                    arguments: c.arguments,
                    text: c.text,
                },
            ),
            Some(Kind::Shell(shell)) => {
                return Ok(pb::CreateTurnResponse {
                    turn: Some(run_shell_turn(self, session, message, shell).await?),
                });
            }
            None => return Err(ApiError::invalid_argument("missing turn kind")),
        };
        let agent = session_agent(self, session, explicit.as_ref()).await?;
        let run = self
            .session_runs()
            .start_run(session)
            .ok_or_else(ApiError::session_busy)?;
        spawn_turn_run(self, session, run, agent, explicit, admission, follow).await?;
        Ok(pb::CreateTurnResponse {
            turn: Some(running_info(session, &message.to_string())),
        })
    }
    pub async fn get(&self, s: SessionId, turn: &str) -> Result<pb::TurnInfo, ApiError> {
        // A steer message id belongs to its origin turn; resolve it before
        // matching the completion receiver, which is anchored on the origin.
        let parsed = turn.parse::<MessageId>().ok();
        let proj = match parsed {
            Some(_) => self.queries.read_projection_core(s).await.ok(),
            None => None,
        };
        let resolved = parsed.map(|t| proj.as_ref().map_or(t, |p| canonical_turn(p, t)));
        // Still settling (for example awaiting background work), as `WaitTurn` reports.
        if let Some(rx) = resolved.and_then(|t| self.runs.subscribe_completion(s, t))
            && rx.borrow().is_none()
        {
            let id = resolved
                .map(|t| t.to_string())
                .unwrap_or_else(|| turn.to_owned());
            return Ok(running_info(s, &id));
        }
        require_session(self.catalog.engine, s).await?;
        let proj = match proj {
            Some(p) => p,
            None => self.queries.read_projection_core(s).await?,
        };
        Ok(projected_turn_info(
            self.runs,
            s,
            turn,
            &proj,
            self.session_runs().is_busy(s),
        ))
    }
    pub async fn steer(
        &self,
        session: SessionId,
        turn: &str,
        prompt: Option<pb::PromptTurn>,
        client_message_id: Option<String>,
    ) -> Result<pb::SteerTurnResponse, ApiError> {
        require_session(self.catalog.engine, session).await?;
        let target = turn
            .parse::<MessageId>()
            .map_err(|_| ApiError::invalid_argument("invalid turn id"))?;
        let prompt = prompt.ok_or_else(|| ApiError::invalid_argument("missing prompt"))?;
        let mut attachments: Vec<_> = prompt
            .attachments
            .into_iter()
            .map(|a| PromptAttachment {
                name: a.name,
                mime: a.mime,
                data: a.data,
                path: Some(a.path),
            })
            .collect();
        validate_prompt_attachments(&mut attachments)
            .map_err(|e| ApiError::invalid_argument(e.to_string()))?;
        // A recorded key replays its receipt before anything that reads state
        // a retry can find changed: the session's model, a deletion or
        // shutdown, admission hooks, the running turn and its other steers.
        if let Some(key) = &client_message_id
            && let Some(receipt) = self
                .catalog
                .engine
                .recorded_steer(session, target, &prompt.text, attachments.clone(), key)
                .await?
        {
            return Ok(steer_response(target, receipt));
        }
        if !attachments.is_empty() {
            let agent = session_agent(self, session, None).await?;
            let (model, caps) = self
                .catalog
                .engine
                .root_turn_model_with_capabilities(session, &agent)
                .await?;
            if caps.and_then(|c| c.image_input) == Some(false) {
                return Err(ApiError::invalid_argument(format!(
                    "model `{model}` does not accept image input; switch to a model that does or send the prompt without attachments"
                )));
            }
        }
        // Like a new turn, a steer may not start work on a session being
        // deleted or on a daemon that is shutting down.
        let stopping = || self.runs.deleting(session) || self.runs.draining();
        if stopping() {
            return Err(ApiError::session_busy());
        }
        let answer = self
            .steer_answer(session, target, prompt.text, attachments, client_message_id)
            .await;
        // Deletion or shutdown that began meanwhile withdrew a steer it did
        // not inject, whichever path answered. An invalid request, such as a
        // key that names other content, stays invalid.
        if !matches!(
            answer,
            Ok(SteerOutcome::Injected { .. }) | Err(CoreError::Invalid(_))
        ) && stopping()
        {
            return Err(ApiError::session_busy());
        }
        Ok(steer_response(target, answer?))
    }
    /// How the turn `target` takes a steer: the engine answers for the turn it
    /// runs and replays a recorded key first; a pending prompt whose own run
    /// has ended answers from its settlement queue.
    async fn steer_answer(
        &self,
        session: SessionId,
        target: MessageId,
        mut text: String,
        mut attachments: Vec<PromptAttachment>,
        mut client_message_id: Option<String>,
    ) -> Result<SteerOutcome, CoreError> {
        // A turn whose completion is pending is the one clients observe as
        // running: another target is a mismatch, and the pending turn answers
        // by whether it takes input.
        let pending = self.runs.pending_turn(session);
        // A key its settlement accepted for the pending turn names that input
        // before the target is compared: the engine has not seen it yet.
        if let (Some(p), Some(key)) = (&pending, &client_message_id)
            && p.turn != target
            && p.settlement.as_ref().is_some_and(|c| c.holds(key))
        {
            return Err(CoreError::Invalid(
                "clientMessageId already identifies another input".into(),
            ));
        }
        let own = pending.as_ref().filter(|p| p.turn == target);
        let settlement = own.and_then(|p| p.settlement.clone());
        // Once the prompt's own run has ended, every steer goes through the
        // settlement queue, whose one consumer keeps them in accepted order.
        if settlement.is_none() || own.is_some_and(|p| p.running) {
            let fallback = settlement
                .as_ref()
                .map(|_| (text.clone(), attachments.clone(), client_message_id.clone()));
            let outcome = self
                .catalog
                .engine
                .steer_turn(session, target, text, attachments, client_message_id)
                .await?;
            let outcome = match (outcome, own) {
                (SteerOutcome::Injected { .. }, _) => return Ok(outcome),
                (SteerOutcome::NoActiveTurn, None) if pending.is_some() => {
                    SteerOutcome::TurnMismatch
                }
                (_, Some(p)) if !p.steerable => SteerOutcome::NotSteerable,
                // A prompt whose run ended without a settlement takes no more input.
                (_, Some(p)) if !p.running => SteerOutcome::NoActiveTurn,
                (outcome, _) => outcome,
            };
            let Some((t, a, c)) = fallback else {
                return Ok(outcome);
            };
            (text, attachments, client_message_id) = (t, a, c);
        }
        let Some(control) = settlement else {
            return Ok(SteerOutcome::NoActiveTurn);
        };
        let retry = client_message_id
            .clone()
            .map(|key| (key, text.clone(), attachments.clone()));
        let (reply, received) = tokio::sync::oneshot::channel();
        let answer = if control.submit(text, attachments, client_message_id, reply) {
            received.await.unwrap_or(Ok(SteerOutcome::NoActiveTurn))
        } else {
            Ok(SteerOutcome::NoActiveTurn)
        };
        // A closed settlement still answers a recorded key with its original receipt.
        if let Ok(SteerOutcome::NoActiveTurn) = answer
            && let Some((key, text, attachments)) = retry
            && let Some(receipt) = self
                .catalog
                .engine
                .recorded_steer(session, target, &text, attachments, &key)
                .await?
        {
            return Ok(receipt);
        }
        answer
    }
    pub async fn wait(
        &self,
        s: SessionId,
        turn: &str,
        timeout_ms: u64,
    ) -> Result<pb::TurnInfo, ApiError> {
        let parsed = turn.parse::<MessageId>().ok();
        let canonical = match parsed {
            Some(t) if self.runs.subscribe_completion(s, t).is_some() => t,
            Some(t) => self
                .queries
                .read_projection_core(s)
                .await
                .map_or(t, |p| canonical_turn(&p, t)),
            None => return self.wait_projected(s, turn).await,
        };
        let Some(mut rx) = self.runs.subscribe_completion(s, canonical) else {
            return self.wait_projected(s, turn).await;
        };
        let done = async { rx.wait_for(Option::is_some).await.map(|v| v.clone()) };
        let res = if timeout_ms == 0 {
            done.await
        } else {
            match tokio::time::timeout(Duration::from_millis(timeout_ms.min(600_000)), done).await {
                Ok(r) => r,
                Err(_) => Ok(rx.borrow().clone()),
            }
        };
        match res {
            Ok(Some(CompletionResult::Finished(info))) => Ok(info),
            Ok(Some(CompletionResult::Deleted)) => Err(ApiError::session_not_found(&s.to_string())),
            Ok(None) => Ok(running_info(s, &canonical.to_string())),
            Err(_) => Err(ApiError::internal(
                "the turn task ended without publishing its result",
            )),
        }
    }
    async fn wait_projected(&self, s: SessionId, turn: &str) -> Result<pb::TurnInfo, ApiError> {
        require_session(self.catalog.engine, s).await?;
        Ok(projected_turn_info(
            self.runs,
            s,
            turn,
            &*self.queries.read_projection_core(s).await?,
            false,
        ))
    }
    /// Cancel and wait for local cleanup. Interactive hosts can split this into
    /// an immediate response and tracked cleanup via `begin_cancel`.
    pub async fn cancel(
        &self,
        s: SessionId,
        turn: String,
        only_cur: bool,
    ) -> Result<pb::TurnInfo, ApiError> {
        let cancellation = self.begin_cancel(s, turn, only_cur).await?;
        if let Some(settle) = cancellation.settle {
            settle.await;
        }
        Ok(cancellation.info)
    }
    pub async fn begin_cancel(
        &self,
        s: SessionId,
        turn: String,
        only_cur: bool,
    ) -> Result<Cancellation, ApiError> {
        let finish = self.catalog.engine.finish_user_stop(s);
        // A prompt turn whose run has ended can still wait for session work
        // (service work, or background work it awaits); cancelling the turn
        // ends that wait too (`complete_prompt_turn`).
        let signalled = if only_cur {
            if self.runs.admitted_turn(s).is_some() {
                let hit = self.runs.cancel_matching(s, &turn, || {
                    self.catalog.engine.cancel_user_turn(s);
                });
                if hit {
                    self.runs.cancel_completion(s, Some(&turn));
                }
                hit
            } else {
                self.runs.cancel_completion(s, Some(&turn))
                    | turn
                        .parse()
                        .is_ok_and(|m| self.catalog.engine.cancel_user_turn_matching(s, m))
            }
        } else {
            self.catalog.engine.cancel_user_turn(s)
                | self.runs.cancel(s)
                | self.runs.cancel_completion(s, None)
        };
        if signalled {
            let eng = self.catalog.engine.clone();
            return Ok(Cancellation {
                info: pb::TurnInfo {
                    id: turn,
                    session: s.to_string(),
                    state: pb::TurnState::Cancelled as i32,
                    finish: pb::FinishReason::Cancelled as i32,
                    ..Default::default()
                },
                settle: Some(Box::pin(async move {
                    finish.await;
                    if !only_cur {
                        let _ = eng.cancel_service_work(s).await;
                    }
                })),
            });
        }
        if !(self.runs.is_busy(s) || self.catalog.engine.turn_active(s)) {
            require_session(self.catalog.engine, s).await?;
        }
        let cancelled = !only_cur && self.session_runs().cancel_run(s).await;
        let mut info = projected_turn_info(
            self.runs,
            s,
            &turn,
            &*self.queries.read_projection_core(s).await?,
            self.session_runs().is_busy(s),
        );
        if cancelled {
            (info.state, info.finish) = (
                pb::TurnState::Cancelled as i32,
                pb::FinishReason::Cancelled as i32,
            );
        }
        Ok(Cancellation { info, settle: None })
    }

    /// Restore interrupted root turns through the shared run registry.
    pub async fn resume_interrupted_turns(&self) -> Vec<SessionId> {
        let Ok(rows) = self.queries.list_pending_resumes().await else {
            return Vec::new();
        };
        let mut resumed = Vec::new();
        for row in rows {
            let s = row.session;
            if self.session_runs().is_busy(s) {
                continue;
            }
            let Ok(agent) = session_agent(self, s, None).await else {
                continue;
            };
            let Some(run) = self.session_runs().start_run(s) else {
                continue;
            };
            if matches!(
                spawn_turn_run(self, s, run, agent, None, Admission::Restore, false).await,
                Ok(true)
            ) {
                resumed.push(s);
            }
        }
        resumed
    }
}

pub fn finish_reason(f: FinishReason) -> i32 {
    use pb::FinishReason as R;
    (match f {
        FinishReason::Stop => R::Stop,
        FinishReason::ToolCalls => R::ToolCalls,
        FinishReason::Length => R::Length,
        FinishReason::Cancelled => R::Cancelled,
        FinishReason::Error => R::Error,
        FinishReason::Refusal => R::Refusal,
    }) as i32
}

async fn session_agent(
    st: &Turns<'_>,
    session: SessionId,
    model: Option<&ModelRef>,
) -> Result<AgentSpec, CoreError> {
    let p = st.queries.read_projection_core(session).await?;
    let workdir = p
        .session
        .workdir
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| CoreError::Invalid(format!("session not found: {session}")))?;
    let mut agent = st.agent.clone();
    (agent.workdir, agent.name) = (
        workdir,
        p.session
            .agent
            .clone()
            .unwrap_or_else(|| agent.name.clone()),
    );
    let active_model = model
        .or(p.session.model.as_ref())
        .cloned()
        .unwrap_or_else(|| agent.model.clone());
    if active_model != agent.model {
        agent.reasoning = None;
    }
    agent.model = active_model;
    Ok(agent)
}

enum Admission {
    Prompt {
        message: MessageId,
        text: String,
        attachments: Vec<PromptAttachment>,
        client_message_id: Option<String>,
    },
    Command {
        message: MessageId,
        command: String,
        arguments: String,
        text: String,
    },
    Restore,
}
fn check_not_stopping(st: &TurnRunner) -> Result<(), ApiError> {
    if st.runs.draining() {
        Err(ApiError::unavailable("the server is stopping"))
    } else {
        Ok(())
    }
}

async fn admit(
    st: &TurnRunner,
    session: SessionId,
    admission: Admission,
    agent: &AgentSpec,
    explicit_model: Option<&ModelRef>,
) -> Result<Option<MessageId>, ApiError> {
    check_not_stopping(st)?;
    require_session(&st.engine, session).await?;
    let msg = match admission {
        Admission::Restore => return Ok(st.engine.inject_restart_prompt(session).await?),
        Admission::Prompt {
            message,
            text,
            attachments,
            client_message_id,
        } => {
            if !attachments.is_empty() {
                let (model, caps) = st
                    .engine
                    .root_turn_model_with_capabilities(session, agent)
                    .await?;
                if caps.and_then(|c| c.image_input) == Some(false) {
                    return Err(ApiError::invalid_argument(format!(
                        "model `{model}` does not accept image input; switch to a model that does or send the prompt without attachments"
                    )));
                }
            }
            st.engine.unarchive_session(session).await?;
            match client_message_id {
                Some(key) => {
                    st.engine
                        .admit_user_prompt_with_key(session, message, text, attachments, key)
                        .await?
                }
                None => {
                    st.engine
                        .admit_user_prompt_with_attachments(session, message, text, attachments)
                        .await?
                }
            }
        }
        Admission::Command {
            message,
            command,
            arguments,
            text,
        } => {
            let text = if text.is_empty() {
                let b = st
                    .engine
                    .active_turn_binding(session)
                    .ok_or_else(|| ApiError::internal("command turn has no admitted binding"))?;
                let commands = CommandCatalog {
                    engine: &st.engine,
                    trust_configured: st.trust_configured,
                    user_root: st.user_root.as_deref(),
                };
                expand_session_prompt(
                    commands,
                    session,
                    &CatalogPlace::from_binding(commands, b),
                    &command,
                    &arguments,
                )
                .await?
                .unwrap_or_else(|| {
                    if arguments.trim().is_empty() {
                        format!("/{command}")
                    } else {
                        format!("/{command} {arguments}")
                    }
                })
            } else {
                text
            };
            st.engine.unarchive_session(session).await?;
            if let Some(m) = explicit_model {
                st.engine.switch_model(session, m.clone()).await?;
            }
            st.engine
                .admit_command_prompt_with_id(session, message, command, arguments, text)
                .await?
        }
    };
    Ok(Some(msg))
}

async fn spawn_turn_run(
    st: &Turns<'_>,
    session: SessionId,
    run: RunGuard,
    agent: AgentSpec,
    explicit_model: Option<ModelRef>,
    admission: Admission,
    follow: bool,
) -> Result<bool, ApiError> {
    let ((tx, rx), st) = (tokio::sync::oneshot::channel(), st.runner());
    tokio::spawn(async move {
        if run.admission_closed() {
            drop(run);
            let _ = tx.send(Err(ApiError::unavailable(
                "the session run was cancelled before admission",
            )));
            return;
        }
        // A prompt or command is public from when its turn holds the session,
        // and so is the key a prompt is recorded under.
        let public = match &admission {
            Admission::Prompt {
                message,
                client_message_id,
                ..
            } => Some((*message, true, client_message_id.clone())),
            Admission::Command { message, .. } => Some((*message, false, None)),
            Admission::Restore => None,
        };
        let step = match &admission {
            Admission::Restore => None,
            _ => match st.engine.reserve_turn_step(session).await {
                Ok(s) => Some(s),
                Err(e) => {
                    drop(run);
                    let _ = tx.send(Err(e.into()));
                    return;
                }
            },
        };
        let publish = admit(&st, session, admission, &agent, explicit_model.as_ref());
        let steerable = matches!(public, Some((_, true, _)));
        let claimed = match public {
            Some((prompt, steerable, key)) => {
                st.engine
                    .admit_prompt_turn(
                        session,
                        TurnStart::IfIdle,
                        &run.token(),
                        prompt,
                        steerable,
                        key,
                        publish,
                    )
                    .await
            }
            None => {
                st.engine
                    .admit_turn(session, TurnStart::IfIdle, &run.token(), publish)
                    .await
            }
        };
        let admitted_turn = match (claimed, step) {
            (Ok(Some(t)), Some(s)) => t.with_step(s),
            (Ok(Some(t)), None) => t,
            (res, _) => {
                drop(run);
                let _ = tx.send(res.map(|_| false));
                return;
            }
        };
        let prompt = admitted_turn.prompt();
        let completion = run.admitted(prompt, steerable);
        let outcomes = st.engine.watch_turn_outcomes(session);
        // Following a command waits for its work, but must never reopen it as a prompt.
        let (settlement, settlement_rx) = if follow && steerable {
            match st.runs.open_settlement(session, prompt) {
                Some((control, rx)) => (Some(control), Some(rx)),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let _ = tx.send(Ok(true));
        // The tree before the turn runs: subagents it creates are its own work.
        let follow = if follow {
            Some(FollowStart {
                since: tokio::time::Instant::now(),
                tree: st
                    .runs
                    .for_engine(&st.engine)
                    .collect_session_tree(session)
                    .await
                    .into_iter()
                    .collect(),
            })
        } else {
            None
        };
        let res = st
            .engine
            .run_admitted_turn(
                admitted_turn,
                &agent,
                run.token(),
                &[],
                None,
                explicit_model.clone(),
            )
            .await;
        if let Err(error) = &res {
            tracing::error!(%session, %error, "turn failed");
        }
        let turn = PromptCompletion {
            session,
            prompt,
            completion,
            outcomes,
            follow,
            settlement,
            settlement_rx,
            agent,
            explicit_model,
        };
        complete_prompt_turn(&st, run, turn, res).await;
    });
    rx.await
        .map_err(|_| ApiError::internal("the turn task ended before admitting its prompt"))?
}

/// What a turn awaiting background work still waits for (`TurnRunner::background_work`).
#[derive(Debug, PartialEq, Eq)]
enum BackgroundWork {
    /// Nothing: the turn can end.
    Idle,
    /// Work runs or a turn is about to start.
    Running,
    /// Subagent work ended; a wake-up turn may still follow within this time.
    Quieting(Duration),
}

/// How long a turn awaiting background work stays open after the last turn
/// or bundle call in its session tree when it created or ran subagents and
/// no bundle reports the session's work ([`crate::engine::BACKGROUND_WORK_KEY`]),
/// as with multi-agent bundles older than 0.2.6. Such a supervisor requests
/// the lead's wake-up turn within milliseconds of the child's mail, or polls
/// a busy lead every 100 ms; the largest gap seen end to end (debug build,
/// loaded host) was about 0.35 s.
const CHILD_QUIET: Duration = Duration::from_millis(500);

impl TurnRunner {
    /// Background work of root `s` that a turn awaiting it (admitted at `f`)
    /// still waits for. Running: a finite job runs or a wake-up turn is
    /// delivering job notices (job wakes are claimed when the job ends), a
    /// subagent session of the tree is busy, a bundle call on a session of
    /// the tree is in flight (a turn request waking it, mail), or a bundle
    /// reports pending work on `s` ([`crate::engine::BACKGROUND_WORK_KEY`]:
    /// the multi-agent supervisor owes the lead a wake-up turn for child
    /// mail or team quiescence). A bundle that reports no pending work ends
    /// the wait. When no bundle reports it, the supervisor's wake-ups are
    /// approximated: Quieting while subagent work of this turn ended less
    /// than [`CHILD_QUIET`] ago. Old, idle jobs and subagents cost nothing.
    async fn background_work(&self, s: SessionId, f: &FollowStart) -> BackgroundWork {
        if self.engine.job_hub().awaits_delivery(s) {
            return BackgroundWork::Running;
        }
        let runs = self.runs.for_engine(&self.engine);
        let tree = runs.collect_session_tree(s).await;
        if tree
            .iter()
            .any(|&c| self.engine.bundle_active(c) || (c != s && runs.is_busy(c)))
        {
            return BackgroundWork::Running;
        }
        match self.engine.bundle_background_work(s) {
            Some(true) => return BackgroundWork::Running,
            Some(false) => return BackgroundWork::Idle,
            None => {}
        }
        let created = tree.iter().any(|c| !f.tree.contains(c));
        let ran = tree
            .iter()
            .filter(|&&c| c != s)
            .filter_map(|&c| self.engine.turn_released_at(c))
            .filter(|&t| t >= f.since)
            .max();
        if !created && ran.is_none() {
            return BackgroundWork::Idle;
        }
        let last = ran
            .into_iter()
            .chain(self.engine.turn_released_at(s))
            .max()
            .unwrap_or(f.since);
        match CHILD_QUIET.checked_sub(last.elapsed()) {
            Some(left) if !left.is_zero() => BackgroundWork::Quieting(left),
            _ => BackgroundWork::Idle,
        }
    }
    /// Stop the work a cancelled prompt turn leaves on root `s`: its turn and
    /// those of its subagents, session service work (such as a title call),
    /// and with `jobs` its finite background jobs, so none of it wakes the
    /// session afterwards.
    async fn stop_prompt_work(&self, s: SessionId, jobs: bool) {
        let stop_jobs = async {
            if jobs {
                self.engine.job_hub().stop_finite(s).await;
            }
        };
        let stop_turns = async {
            self.engine.stop_user_turn(s).await;
            self.engine.cancel_service_work(s).await;
        };
        tokio::join!(stop_jobs, stop_turns);
    }
}

struct PromptCompletion {
    session: SessionId,
    prompt: MessageId,
    completion: TurnCompletion,
    outcomes: TurnOutcomeWatch,
    /// Set with `CreateTurnRequest.await_background_work`.
    follow: Option<FollowStart>,
    /// Input acceptance point for the settlement phase of a follow prompt.
    settlement: Option<Arc<SettlementControl>>,
    settlement_rx: Option<tokio::sync::mpsc::UnboundedReceiver<SettlementInput>>,
    agent: AgentSpec,
    explicit_model: Option<ModelRef>,
}

/// Where a turn that awaits background work started (`TurnRunner::background_work`).
struct FollowStart {
    /// When the turn was admitted.
    since: tokio::time::Instant,
    /// The session tree at that point.
    tree: HashSet<SessionId>,
}

/// How often a turn that awaits background work re-checks its session tree
/// when no turn ends in between.
const FOLLOW_POLL: Duration = Duration::from_millis(250);

async fn recv_settlement(
    rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<SettlementInput>>,
) -> Option<SettlementInput> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Wait until no other engine turn or service work owns `session`, so a
/// settlement steer resumes the original turn instead of racing a wake-up.
async fn wait_settlement_idle(
    st: &TurnRunner,
    session: SessionId,
    cancel: &tokio_util::sync::CancellationToken,
    deleted: &tokio_util::sync::CancellationToken,
) -> bool {
    loop {
        if deleted.is_cancelled() || cancel.is_cancelled() {
            return false;
        }
        if st.engine.has_active_service_work(session) {
            tokio::select! {
                biased;
                () = deleted.cancelled() => return false,
                () = cancel.cancelled() => return false,
                res = st.engine.wait_service_work_idle(session) => {
                    if res.is_err() {
                        return false;
                    }
                }
            }
            continue;
        }
        if !st.engine.turn_active(session) {
            return true;
        }
        let released = st.engine.turn_released();
        if !st.engine.turn_active(session) {
            return true;
        }
        tokio::select! {
            biased;
            () = deleted.cancelled() => return false,
            () = cancel.cancelled() => return false,
            () = released => {}
        }
    }
}

/// Admit a settlement steer under the original follow completion and run its
/// next segment. Inputs queued meanwhile join that segment in accepted order;
/// one the segment no longer takes opens the following segment. The returned
/// result (when a segment ran) replaces the previous outcome for the final
/// `TurnInfo`.
#[allow(clippy::too_many_arguments)]
async fn resume_settlement_steer(
    st: &TurnRunner,
    session: SessionId,
    prompt: MessageId,
    control: &SettlementControl,
    rx: &mut Option<tokio::sync::mpsc::UnboundedReceiver<SettlementInput>>,
    input: SettlementInput,
    agent: &AgentSpec,
    explicit_model: Option<&ModelRef>,
    cancel: &tokio_util::sync::CancellationToken,
    deleted: &tokio_util::sync::CancellationToken,
) -> Option<Result<FinishReason, CoreError>> {
    control.received();
    let (mut next, mut result) = (Some(input), None);
    while let Some(input) = next.take() {
        let SettlementInput {
            text,
            attachments,
            client_message_id,
            reply,
        } = input;
        let resumed = loop {
            if !wait_settlement_idle(st, session, cancel, deleted).await {
                reply.send(Ok(SteerOutcome::NoActiveTurn));
                return result;
            }
            match st
                .engine
                .resume_turn_steering(
                    session,
                    prompt,
                    text.clone(),
                    attachments.clone(),
                    client_message_id.clone(),
                    cancel,
                )
                .await
            {
                // Another turn, such as a wake-up, claimed the session after the
                // idle check: wait for it as well instead of dropping the steer.
                Ok((SteerOutcome::NotSteerable, _)) => {}
                resumed => break resumed,
            }
        };
        let admitted = match resumed {
            Ok((outcome, admitted)) => {
                let injected = matches!(&outcome, SteerOutcome::Injected { .. });
                reply.send(Ok(outcome));
                match admitted {
                    Some(admitted) if injected => admitted,
                    _ => continue,
                }
            }
            Err(error) => {
                reply.send(Err(error));
                continue;
            }
        };
        let mut run = std::pin::pin!(st.engine.run_admitted_turn(
            admitted,
            agent,
            cancel.clone(),
            &[],
            None,
            explicit_model.cloned(),
        ));
        let res = loop {
            let input = tokio::select! {
                biased;
                res = &mut run => break res,
                Some(input) = recv_settlement(rx), if next.is_none() => input,
            };
            control.received();
            let mut steer = std::pin::pin!(st.engine.steer_turn(
                session,
                prompt,
                input.text.clone(),
                input.attachments.clone(),
                input.client_message_id.clone(),
            ));
            // The segment takes the input at a round boundary, so it keeps running.
            let (receipt, ended) = tokio::select! {
                receipt = &mut steer => (receipt, None),
                res = &mut run => (steer.await, Some(res)),
            };
            match receipt {
                Ok(SteerOutcome::Injected { .. }) | Err(_) => {
                    input.reply.send(receipt);
                }
                Ok(_) => next = Some(input),
            }
            if let Some(res) = ended {
                break res;
            }
        };
        if let Err(error) = &res {
            tracing::error!(%session, %error, "turn failed");
        }
        if ends_turn(&res) {
            if let Some(input) = next.take() {
                input.reply.send(Ok(SteerOutcome::NoActiveTurn));
            }
            return Some(res);
        }
        result = Some(res);
    }
    result
}

/// The kernel ends a turn on a refusal or an error: no steer may resume it.
fn ends_turn(result: &Result<FinishReason, CoreError>) -> bool {
    matches!(
        result,
        Ok(FinishReason::Error | FinishReason::Refusal) | Err(_)
    )
}

/// Publish a prompt turn's result once its session settles: service work
/// (Workflow drives its turns under a service lease) and the turns it starts
/// have finished, and with `follow` also the background work the turn left
/// behind. A cancel ends the wait at once and stops that work. A follow prompt
/// also accepts steers while settling and resumes the same turn under this
/// completion.
async fn complete_prompt_turn(
    st: &TurnRunner,
    run: RunGuard,
    turn: PromptCompletion,
    result: Result<FinishReason, CoreError>,
) {
    let PromptCompletion {
        session,
        prompt,
        completion,
        outcomes,
        follow,
        mut settlement,
        mut settlement_rx,
        agent,
        explicit_model,
    } = turn;
    drop(run);
    let cancel = completion.cancel_token();
    let deleted = completion.deleted_token();
    let mut result = result;
    // A turn that awaits background work and was itself cancelled does not
    // wait for that work: it stops it, like a cancel that comes later.
    let stopped = follow.is_some()
        && matches!(
            result,
            Ok(FinishReason::Cancelled) | Err(CoreError::Cancelled)
        );
    let mut outcome: Option<Result<crate::engine::TurnOutcome, CoreError>> = None;
    if stopped {
        if let Some(control) = &settlement {
            control.close();
        }
    } else {
        'settle: loop {
            // Queued and later steers then answer noActiveTurn.
            if ends_turn(&result)
                && let Some(control) = settlement.take()
            {
                control.close();
                settlement_rx = None;
            }
            if deleted.is_cancelled() {
                if let Some(control) = &settlement {
                    control.close();
                }
                return;
            }
            if cancel.is_cancelled() {
                if let Some(control) = &settlement {
                    control.close();
                }
                break 'settle;
            }
            if st.engine.has_active_service_work(session) {
                tokio::select! {
                    biased;
                    () = deleted.cancelled() => { if let Some(control) = &settlement { control.close(); } return; }
                    () = cancel.cancelled() => { if let Some(control) = &settlement { control.close(); } break 'settle; }
                    res = st.engine.wait_service_work_idle(session) => {
                        if let Err(error) = res {
                            outcome = Some(Err(error));
                            if let Some(control) = &settlement { control.close(); }
                            break 'settle;
                        }
                    }
                }
                tokio::task::consume_budget().await;
                continue 'settle;
            }
            let (epoch, settled) = tokio::select! {
                biased;
                () = deleted.cancelled() => { if let Some(control) = &settlement { control.close(); } return; }
                () = cancel.cancelled() => { if let Some(control) = &settlement { control.close(); } break 'settle; }
                waited = outcomes.wait_settled(&result) => waited,
            };
            if let Some(control) = &settlement
                && let Some(request) = settlement_rx.as_mut().and_then(|rx| rx.try_recv().ok())
            {
                if let Some(res) = resume_settlement_steer(
                    st,
                    session,
                    prompt,
                    control,
                    &mut settlement_rx,
                    request,
                    &agent,
                    explicit_model.as_ref(),
                    &cancel,
                    &deleted,
                )
                .await
                {
                    result = res;
                    if matches!(
                        result,
                        Ok(FinishReason::Cancelled) | Err(CoreError::Cancelled)
                    ) {
                        if let Some(control) = &settlement {
                            control.close();
                        }
                        break 'settle;
                    }
                }
                continue 'settle;
            }
            if let Some(f) = &follow {
                // Registered first: a turn or signal change during the check
                // ends the wait below.
                let released = st.engine.turn_released();
                let wait = match st.background_work(session, f).await {
                    BackgroundWork::Idle => None,
                    BackgroundWork::Running => Some(FOLLOW_POLL),
                    BackgroundWork::Quieting(left) => Some(left.min(FOLLOW_POLL)),
                };
                if let Some(wait) = wait {
                    let mut request = None;
                    tokio::select! {
                        biased;
                        () = deleted.cancelled() => { if let Some(control) = &settlement { control.close(); } return; }
                        () = cancel.cancelled() => { if let Some(control) = &settlement { control.close(); } break 'settle; }
                        () = st.engine.job_hub().changed(wait) => {}
                        () = released => {}
                        req = recv_settlement(&mut settlement_rx) => { request = req; }
                    }
                    if let Some(control) = &settlement
                        && let Some(request) = request
                        && let Some(res) = resume_settlement_steer(
                            st,
                            session,
                            prompt,
                            control,
                            &mut settlement_rx,
                            request,
                            &agent,
                            explicit_model.as_ref(),
                            &cancel,
                            &deleted,
                        )
                        .await
                    {
                        result = res;
                        if matches!(
                            result,
                            Ok(FinishReason::Cancelled) | Err(CoreError::Cancelled)
                        ) {
                            if let Some(control) = &settlement {
                                control.close();
                            }
                            break 'settle;
                        }
                    }
                    continue 'settle;
                }
            }
            if st.engine.has_active_service_work(session) || !outcomes.still_settled(epoch) {
                continue 'settle;
            }
            // Close the input acceptance point atomically before the final
            // settled check so no accepted steer can race this outcome.
            if let Some(control) = &settlement
                && !control.try_close()
            {
                let request = tokio::select! {
                    biased;
                    () = deleted.cancelled() => { if let Some(control) = &settlement { control.close(); } return; }
                    () = cancel.cancelled() => { if let Some(control) = &settlement { control.close(); } break 'settle; }
                    req = recv_settlement(&mut settlement_rx) => req,
                };
                if let Some(request) = request {
                    if let Some(res) = resume_settlement_steer(
                        st,
                        session,
                        prompt,
                        control,
                        &mut settlement_rx,
                        request,
                        &agent,
                        explicit_model.as_ref(),
                        &cancel,
                        &deleted,
                    )
                    .await
                    {
                        result = res;
                        if matches!(
                            result,
                            Ok(FinishReason::Cancelled) | Err(CoreError::Cancelled)
                        ) {
                            break 'settle;
                        }
                    }
                } else {
                    control.reopen();
                }
                continue 'settle;
            }
            if !st.engine.has_active_service_work(session) && outcomes.still_settled(epoch) {
                outcome = Some(Ok(settled));
                break 'settle;
            }
            // The candidate outcome was invalidated at the last moment.
            if let Some(control) = &settlement {
                control.reopen();
            }
        }
    }
    drop(settlement_rx.take());
    let turn = prompt.to_string();
    let info = match outcome {
        None => {
            st.stop_prompt_work(session, follow.is_some()).await;
            finished_turn(
                session,
                &turn,
                FinishReason::Cancelled,
                String::new(),
                String::new(),
            )
        }
        Some(Ok(o)) => finished_turn(session, &turn, o.finish, o.error_code, o.error_message),
        Some(Err(e)) => {
            let e = ApiError::from(e);
            finished_turn(
                session,
                &turn,
                FinishReason::Error,
                e.code.as_str().into(),
                e.message,
            )
        }
    };
    completion.publish(info);
}

/// Steer `applied` records in projection order: `(origin turn, steer message)`.
fn steer_records(proj: &Projection) -> Vec<(MessageId, MessageId)> {
    let Some(items) = proj.extensions.get("hya.steer").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|e| e.get("kind").and_then(|k| k.as_str()) == Some("applied"))
        .filter_map(|e| {
            let p = e.get("payload")?;
            let parse = |k: &str| {
                p.get(k)
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<MessageId>().ok())
            };
            Some((parse("turnId")?, parse("messageId")?))
        })
        .collect()
}

/// A steer input message id identifies its origin turn; all other ids are
/// their own canonical turn.
fn canonical_turn(proj: &Projection, turn: MessageId) -> MessageId {
    steer_records(proj)
        .into_iter()
        .find_map(|(origin, message)| (message == turn).then_some(origin))
        .unwrap_or(turn)
}

fn steer_response(target: MessageId, outcome: SteerOutcome) -> pb::SteerTurnResponse {
    let (outcome, turn_id, message_id) = match outcome {
        SteerOutcome::Injected { turn, message } => {
            ("injected", turn.to_string(), message.to_string())
        }
        SteerOutcome::NoActiveTurn => ("noActiveTurn", target.to_string(), String::new()),
        SteerOutcome::TurnMismatch => ("turnMismatch", target.to_string(), String::new()),
        SteerOutcome::NotSteerable => ("notSteerable", target.to_string(), String::new()),
    };
    pb::SteerTurnResponse {
        outcome: outcome.into(),
        turn_id,
        message_id,
    }
}

fn projected_turn_info(
    runs: &RunRegistry,
    session: SessionId,
    turn: &str,
    proj: &Projection,
    busy: bool,
) -> pb::TurnInfo {
    let canonical = turn
        .parse::<MessageId>()
        .ok()
        .map(|t| canonical_turn(proj, t));
    let turn_id = canonical
        .map(|t| t.to_string())
        .unwrap_or_else(|| turn.to_owned());
    let (tid, msgs) = (canonical, &proj.session.messages);
    let steered: HashSet<MessageId> = steer_records(proj)
        .into_iter()
        .filter(|(origin, _)| tid == Some(*origin))
        .map(|(_, message)| message)
        .collect();
    let (assistant, admitted, has_later) = match tid
        .and_then(|id| msgs.iter().position(|m| m.id == id))
    {
        Some(i) if msgs[i].role == Role::User => {
            // Another turn, such as a wake-up, can run between the prompt and a
            // settlement steer, so the turn's segments need not be contiguous.
            // An assistant row answers the nearest User row before it.
            let own = |m: &MessageProjection| m.id == msgs[i].id || steered.contains(&m.id);
            let (mut assistants, mut answers_turn, mut has_later) = (Vec::new(), false, false);
            for m in &msgs[i..] {
                match m.role {
                    Role::User => {
                        answers_turn = own(m);
                        has_later = !answers_turn;
                    }
                    Role::Assistant if answers_turn => assistants.push(m),
                    _ => {}
                }
            }
            let mut assistants = assistants.into_iter().rev();
            (
                assistants
                    .clone()
                    .find(|m| m.finish.is_some())
                    .or_else(|| assistants.next()),
                msgs[i].finish,
                has_later,
            )
        }
        Some(i) if msgs[i].role == Role::Assistant => (Some(&msgs[i]), None, i + 1 < msgs.len()),
        _ => (None, None, false),
    };
    if busy && (runs.admitted_turn(session) == tid || !has_later) {
        return running_info(session, &turn_id);
    }
    let (code, msg) = assistant
        .filter(|m| m.finish == Some(FinishReason::Error))
        .and_then(|m| m.error.as_ref())
        .map(|e| (e.code.clone(), e.message.clone()))
        .unwrap_or_default();
    match assistant.map_or(admitted, |m| m.finish) {
        Some(reason) => finished_turn(session, &turn_id, reason, code, msg),
        None => pb::TurnInfo {
            state: pb::TurnState::Admitted as i32,
            ..running_info(session, &turn_id)
        },
    }
}
fn finished_turn(
    session: SessionId,
    turn: &str,
    reason: FinishReason,
    error_code: String,
    error_message: String,
) -> pb::TurnInfo {
    let state = match reason {
        FinishReason::Error => pb::TurnState::Failed,
        FinishReason::Cancelled => pb::TurnState::Cancelled,
        _ => pb::TurnState::Finished,
    };
    pb::TurnInfo {
        id: turn.into(),
        session: session.to_string(),
        state: state as i32,
        finish: finish_reason(reason),
        error_code,
        error_message,
    }
}
fn running_info(session: SessionId, turn: &str) -> pb::TurnInfo {
    pb::TurnInfo {
        id: turn.into(),
        session: session.to_string(),
        state: pb::TurnState::Running as i32,
        ..Default::default()
    }
}

async fn run_shell_turn(
    st: &Turns<'_>,
    session: SessionId,
    message: MessageId,
    shell: pb::ShellTurn,
) -> Result<pb::TurnInfo, ApiError> {
    let mut agent = session_agent(st, session, None).await?;
    let agent_override = (!shell.agent.trim().is_empty()).then(|| {
        let n = AgentName::new(shell.agent.trim());
        agent.name = n.clone();
        n
    });
    let run = st
        .session_runs()
        .start_run(session)
        .ok_or_else(ApiError::session_busy)?;
    let (completion, task) = (run.admitted(message, false), st.runner());
    tokio::spawn(async move {
        let outcome = async {
            check_not_stopping(&task)?;
            let lease = task.engine.try_begin_session_turn(session).await?;
            lease.set_prompt(message);
            task.engine.prepare_turn_runtime(&lease).await?;
            let claimed = task
                .engine
                .claim_shell_command(session, shell.command.clone())
                .await?;
            if let Some(m) = &shell.model {
                let (p, mid) = (m.provider_id.trim(), m.model_id.trim());
                if !p.is_empty() && !mid.is_empty() {
                    task.engine
                        .switch_model(session, ModelRef::new(format!("{p}/{mid}")))
                        .await?;
                }
            }
            task.engine.unarchive_session(session).await?;
            Ok::<_, ApiError>(
                task.engine
                    .run_claimed_shell(
                        session,
                        message,
                        &agent,
                        agent_override,
                        claimed,
                        run.token(),
                        Some(lease),
                    )
                    .await?,
            )
        }
        .await;
        drop(run);
        let out = match outcome {
            Ok(o) => o,
            Err(e) => {
                completion.publish(finished_turn(
                    session,
                    &message.to_string(),
                    FinishReason::Error,
                    e.code.as_str().into(),
                    e.message.clone(),
                ));
                return Err(e);
            }
        };
        let (ec, em) = match out.error {
            Some(m) if out.finish == FinishReason::Error => ("shell_error".into(), m),
            _ => (String::new(), String::new()),
        };
        let info = finished_turn(session, &out.message.to_string(), out.finish, ec, em);
        completion.publish(info.clone());
        Ok(info)
    })
    .await
    .map_err(|e| ApiError::internal(format!("shell turn task failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_domain::domain::{Envelope, Event, EventSeq};

    fn env(seq: u64, event: Event) -> Envelope {
        Envelope {
            seq: EventSeq(seq),
            ts_millis: 0,
            event,
        }
    }
    fn started(session: SessionId, message: MessageId, role: Role) -> Event {
        Event::MessageStarted {
            session,
            message,
            role,
            agent: None,
            model: None,
        }
    }
    fn finished(session: SessionId, message: MessageId, role: Role, finish: FinishReason) -> Event {
        Event::MessageFinished {
            session,
            message,
            role,
            finish,
            tokens: None,
            cause: None,
        }
    }

    #[test]
    fn steer_messages_and_segments_belong_to_the_origin_turn() {
        let s = SessionId::new();
        let (u1, a1, u2, a2, u4) = (
            MessageId::new(),
            MessageId::new(),
            MessageId::new(),
            MessageId::new(),
            MessageId::new(),
        );
        let applied = Event::Extension {
            session: s,
            bundle: "hya.steer".into(),
            kind: "applied".into(),
            payload: serde_json::json!({
                "turnId": u1.to_string(),
                "messageId": u2.to_string(),
                "assistantId": a2.to_string(),
                "clientMessageId": "C2",
                "digest": "d"
            }),
        };
        let events = vec![
            env(1, started(s, u1, Role::User)),
            env(2, finished(s, u1, Role::User, FinishReason::Stop)),
            env(3, started(s, a1, Role::Assistant)),
            env(4, finished(s, a1, Role::Assistant, FinishReason::Stop)),
            env(5, applied),
            env(6, started(s, u2, Role::User)),
            env(7, finished(s, u2, Role::User, FinishReason::Stop)),
            env(8, started(s, a2, Role::Assistant)),
            env(9, finished(s, a2, Role::Assistant, FinishReason::Length)),
        ];
        let proj = Projection::from_events(&events);
        let runs = RunRegistry::default();
        let info = projected_turn_info(&runs, s, &u1.to_string(), &proj, false);
        assert_eq!(info.id, u1.to_string());
        assert_eq!(info.state, pb::TurnState::Finished as i32);
        assert_eq!(info.finish, pb::FinishReason::Length as i32);
        let alias = projected_turn_info(&runs, s, &u2.to_string(), &proj, false);
        assert_eq!(alias.id, u1.to_string());
        assert_eq!(alias.finish, pb::FinishReason::Length as i32);
        // Busy with no later turn still reports running.
        let busy = projected_turn_info(&runs, s, &u1.to_string(), &proj, true);
        assert_eq!(busy.state, pb::TurnState::Running as i32);

        // A later non-steer user message starts a new turn: the old one is terminal even while busy.
        let mut events = events;
        events.push(env(10, started(s, u4, Role::User)));
        let proj = Projection::from_events(&events);
        let old = projected_turn_info(&runs, s, &u1.to_string(), &proj, true);
        assert_eq!(old.id, u1.to_string());
        assert_eq!(old.state, pb::TurnState::Finished as i32);
        assert_eq!(old.finish, pb::FinishReason::Length as i32);
    }

    #[test]
    fn a_settlement_segment_after_a_wake_turn_belongs_to_the_origin_turn() {
        let s = SessionId::new();
        let [u1, a1, w, aw, u2, a2, u3] = [(); 7].map(|()| MessageId::new());
        let applied = Event::Extension {
            session: s,
            bundle: "hya.steer".into(),
            kind: "applied".into(),
            payload: serde_json::json!({
                "turnId": u1.to_string(),
                "messageId": u2.to_string(),
                "assistantId": null,
            }),
        };
        // A wake-up turn runs while the prompt settles; the settlement steer
        // that resumes the prompt is appended after it.
        let mut events = vec![applied];
        for (id, role, finish) in [
            (u1, Role::User, FinishReason::Stop),
            (a1, Role::Assistant, FinishReason::Stop),
            (w, Role::User, FinishReason::Stop),
            (aw, Role::Assistant, FinishReason::Length),
            (u2, Role::User, FinishReason::Stop),
            (a2, Role::Assistant, FinishReason::Refusal),
        ] {
            events.push(started(s, id, role));
            events.push(finished(s, id, role, finish));
        }
        let envs = |events: &[Event]| -> Vec<Envelope> {
            (1..)
                .zip(events.iter().cloned())
                .map(|(i, e)| env(i, e))
                .collect()
        };
        let proj = Projection::from_events(&envs(&events));
        let runs = RunRegistry::default();
        for id in [u1, u2] {
            let info = projected_turn_info(&runs, s, &id.to_string(), &proj, true);
            assert_eq!(info.id, u1.to_string());
            assert_eq!(info.state, pb::TurnState::Running as i32);
            let info = projected_turn_info(&runs, s, &id.to_string(), &proj, false);
            assert_eq!(info.finish, pb::FinishReason::Refusal as i32);
        }
        let wake = projected_turn_info(&runs, s, &w.to_string(), &proj, true);
        assert_eq!(wake.finish, pb::FinishReason::Length as i32);
        events.push(started(s, u3, Role::User));
        let proj = Projection::from_events(&envs(&events));
        let old = projected_turn_info(&runs, s, &u1.to_string(), &proj, true);
        assert_eq!(old.finish, pb::FinishReason::Refusal as i32);
    }

    #[test]
    fn steer_outcomes_map_to_the_wire_spellings() {
        let (turn, msg) = (MessageId::new(), MessageId::new());
        let injected = steer_response(turn, SteerOutcome::Injected { turn, message: msg });
        assert_eq!(injected.outcome, "injected");
        assert_eq!(injected.turn_id, turn.to_string());
        assert_eq!(injected.message_id, msg.to_string());
        for (outcome, wire) in [
            (SteerOutcome::NoActiveTurn, "noActiveTurn"),
            (SteerOutcome::TurnMismatch, "turnMismatch"),
            (SteerOutcome::NotSteerable, "notSteerable"),
        ] {
            let r = steer_response(turn, outcome);
            assert_eq!(r.outcome, wire);
            assert_eq!(r.turn_id, turn.to_string());
            assert!(r.message_id.is_empty());
        }
    }
}
