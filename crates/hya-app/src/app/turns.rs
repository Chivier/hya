//! Local turn admission, execution, cancellation and replay. Hosts route to
//! the owning process first. A running turn holds no transport or host handle.
use super::{
    commands::{CatalogPlace, CommandCatalog, expand_session_prompt},
    control::ApiError,
    runs::{CompletionResult, RunGuard, RunRegistry, SessionRuns, TurnCompletion},
    service_storage::SessionQueries,
    sessions::require_session,
};
use crate::{
    core_kernel::CoreError,
    engine::{
        AgentSpec, SessionEngine, TurnOutcomeWatch,
        attachments::{PromptAttachment, validate_prompt_attachments},
    },
    tool::host_runtime::TurnStart,
};
use futures::future::BoxFuture;
use hya_api::v2::{self as pb, create_turn_request::Kind};
use hya_domain::domain::{
    AgentName, FinishReason, MessageId, ModelRef, Projection, Role, SessionId,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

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
    ) -> Result<pb::CreateTurnResponse, ApiError> {
        require_session(self.catalog.engine, session).await?;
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
        spawn_turn_run(self, session, run, agent, explicit, admission).await?;
        Ok(pb::CreateTurnResponse {
            turn: Some(running_info(session, &message.to_string())),
        })
    }
    pub async fn get(&self, s: SessionId, turn: &str) -> Result<pb::TurnInfo, ApiError> {
        require_session(self.catalog.engine, s).await?;
        Ok(projected_turn_info(
            self,
            s,
            turn,
            &*self.queries.read_projection_core(s).await?,
            self.session_runs().is_busy(s),
        ))
    }
    pub async fn wait(
        &self,
        s: SessionId,
        turn: &str,
        timeout_ms: u64,
    ) -> Result<pb::TurnInfo, ApiError> {
        let Some(mut rx) = turn
            .parse()
            .ok()
            .and_then(|t| self.runs.subscribe_completion(s, t))
        else {
            require_session(self.catalog.engine, s).await?;
            return Ok(projected_turn_info(
                self,
                s,
                turn,
                &*self.queries.read_projection_core(s).await?,
                false,
            ));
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
            Ok(None) => Ok(running_info(s, turn)),
            Err(_) => Err(ApiError::internal(
                "the turn task ended without publishing its result",
            )),
        }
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
        let signalled = if only_cur {
            if self.runs.admitted_turn(s).is_some() {
                self.runs.cancel_matching(s, &turn, || {
                    self.catalog.engine.cancel_user_turn(s);
                })
            } else {
                turn.parse()
                    .is_ok_and(|m| self.catalog.engine.cancel_user_turn_matching(s, m))
            }
        } else {
            self.catalog.engine.cancel_user_turn(s) | self.runs.cancel(s)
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
            self,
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
                spawn_turn_run(self, s, run, agent, None, Admission::Restore).await,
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
            st.engine
                .admit_user_prompt_with_attachments(session, message, text, attachments)
                .await?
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
        let claimed = st
            .engine
            .admit_turn(
                session,
                TurnStart::IfIdle,
                &run.token(),
                admit(&st, session, admission, &agent, explicit_model.as_ref()),
            )
            .await;
        let admitted_turn = match (claimed, step) {
            (Ok(Some(t)), Some(s)) => t.with_step(s),
            (Ok(Some(t)), None) => t,
            (res, _) => {
                drop(run);
                let _ = tx.send(res.map(|_| false));
                return;
            }
        };
        let (prompt, completion, outcomes) = (
            admitted_turn.prompt(),
            run.admitted(admitted_turn.prompt()),
            st.engine.watch_turn_outcomes(session),
        );
        let _ = tx.send(Ok(true));
        let res = st
            .engine
            .run_admitted_turn(
                admitted_turn,
                &agent,
                run.token(),
                &[],
                None,
                explicit_model,
            )
            .await;
        if let Err(error) = &res {
            tracing::error!(%session, %error, "turn failed");
        }
        complete_prompt_turn(&st, session, prompt, run, completion, outcomes, res).await;
    });
    rx.await
        .map_err(|_| ApiError::internal("the turn task ended before admitting its prompt"))?
}

async fn complete_prompt_turn(
    st: &TurnRunner,
    session: SessionId,
    prompt: MessageId,
    run: RunGuard,
    completion: TurnCompletion,
    outcomes: TurnOutcomeWatch,
    result: Result<FinishReason, CoreError>,
) {
    drop(run);
    let settle = async {
        loop {
            if st.engine.has_active_service_work(session) {
                st.engine.wait_service_work_idle(session).await?;
                tokio::task::consume_budget().await;
            }
            let (epoch, outcome) = outcomes.wait_settled(&result).await;
            if !st.engine.has_active_service_work(session) && outcomes.still_settled(epoch) {
                return Ok::<_, CoreError>(outcome);
            }
        }
    };
    let outcome = tokio::select! { biased; () = completion.deleted() => return, r = settle => r };
    let turn = prompt.to_string();
    let info = match outcome {
        Ok(o) => finished_turn(session, &turn, o.finish, o.error_code, o.error_message),
        Err(e) => {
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

fn projected_turn_info(
    st: &Turns<'_>,
    session: SessionId,
    turn: &str,
    proj: &Projection,
    busy: bool,
) -> pb::TurnInfo {
    let (tid, msgs) = (turn.parse::<MessageId>().ok(), &proj.session.messages);
    let (assistant, admitted, has_later) = match tid
        .and_then(|id| msgs.iter().position(|m| m.id == id))
    {
        Some(i) if msgs[i].role == Role::User => {
            let rest = &msgs[i + 1..];
            let end = rest.iter().position(|m| m.role == Role::User);
            let mut assts = rest[..end.unwrap_or(rest.len())]
                .iter()
                .rev()
                .filter(|m| m.role == Role::Assistant);
            (
                assts
                    .clone()
                    .find(|m| m.finish.is_some())
                    .or_else(|| assts.next()),
                msgs[i].finish,
                end.is_some(),
            )
        }
        Some(i) if msgs[i].role == Role::Assistant => (Some(&msgs[i]), None, i + 1 < msgs.len()),
        _ => (None, None, false),
    };
    if busy && (st.runs.admitted_turn(session) == tid || !has_later) {
        return running_info(session, turn);
    }
    let (code, msg) = assistant
        .filter(|m| m.finish == Some(FinishReason::Error))
        .and_then(|m| m.error.as_ref())
        .map(|e| (e.code.clone(), e.message.clone()))
        .unwrap_or_default();
    match assistant.map_or(admitted, |m| m.finish) {
        Some(reason) => finished_turn(session, turn, reason, code, msg),
        None => pb::TurnInfo {
            state: pb::TurnState::Admitted as i32,
            ..running_info(session, turn)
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
    let (completion, task) = (run.admitted(message), st.runner());
    tokio::spawn(async move {
        let outcome = async {
            check_not_stopping(&task)?;
            let lease = task.engine.try_begin_session_turn(session).await?;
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
