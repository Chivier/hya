//! The bundle's one `NativeHook`: admission of foreign turns, user stops,
//! the close gate, headless pending work, restore text, recovered episodes,
//! depth-aware tool visibility, the leader-failed broadcast, and the `wait`
//! mail acknowledgement.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::runtime_types::{
    HeadlessRunPhase, HostError, HostRuntime, NativeHeadlessRunInput, NativeMessageUserBeforeInput,
    NativeSessionCloseInput, NativeSessionLifecycleInput, NativeSessionRestoreInput,
    NativeTurnAdmitInput, NativeTurnAdmitOutcome, NativeTurnStopInput, ToolVisibilityInput,
    ToolVisibilityOutcome,
};
use hya_bus::{Envelope, Event, FinishReason, Role, SessionId};

use hya_bus::conversion::json;
use hya_bus::dispatch::host::session_store;
use hya_bus::wire::host as h;
use hya_bus::{CallContext, CallError, Packet, ToolCallId};

pub(crate) const COMMIT_HANDLE: u64 = 11;
use crate::governor::MAX_SUBAGENT_DEPTH;
use crate::model::{RosterEntry, RosterStatus, TeamState, scope};
use crate::store;
use crate::supervisor::{RootDriverActivity, Supervisor, lineage};

/// Hook id.
pub const HOOK_ID: &str = "multi-agent";

/// Tools hidden at the depth cap: the bottom layer communicates, it does
/// not orchestrate. `workflow` spawns through this bundle.
pub const ORCHESTRATION_TOOLS: &[&str] =
    &["task", "list_agents", "workflow", "search_agent", "archive"];

/// Text sent to every live member when the lead's turn fails.
#[must_use]
pub fn leader_failed_notice(error: &str) -> String {
    const MAX: usize = 400;
    let error = if error.len() > MAX {
        let mut end = MAX;
        while !error.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &error[..end])
    } else {
        error.to_owned()
    };
    format!(
        "LEADER FAILED: your team lead's turn ended with an error and the lead will not \
         respond ({error}). Wrap up now: finish or commit the unit you are on, send your \
         report, then stop. Do not start new work."
    )
}

fn subagent_line(entry: &RosterEntry) -> String {
    let status = match entry.status {
        RosterStatus::Idle => "idle",
        RosterStatus::Busy => "working",
        RosterStatus::Done => "done",
        RosterStatus::Failed => "failed",
    };
    match &entry.current_task {
        Some(task) => format!("- {} ({status}: {task})", entry.handle),
        None => format!("- {} ({status})", entry.handle),
    }
}

/// The lead's direct subagents still live, minus members Workflow released.
fn live_subagents(team: &TeamState, released: &[String]) -> Vec<RosterEntry> {
    team.roster
        .values()
        .filter(|entry| scope::parent_path(&entry.handle) == Some(scope::ROOT_HANDLE))
        .filter(|entry| !matches!(entry.status, RosterStatus::Done | RosterStatus::Failed))
        .filter(|entry| entry.status != RosterStatus::Idle || !released.contains(&entry.handle))
        .cloned()
        .collect()
}

/// The `run.headless` line for live subagents.
#[must_use]
pub fn live_subagents_line(
    team: &TeamState,
    released: &[String],
    late_stage: bool,
) -> Option<String> {
    let live = live_subagents(team, released);
    if live.is_empty() {
        return None;
    }
    let mut line = String::from(
        "Subagents you started are still live (stopped and their work lost when the run ends):\n",
    );
    for entry in &live {
        line.push_str(&subagent_line(entry));
        line.push('\n');
    }
    line.push_str(if late_stage {
        "  → `archive` the subagents whose work you cannot integrate in the time left; `wait` briefly for the rest."
    } else {
        "  → call `wait` to collect their reports and integrate the results, or `archive` the ones you no longer need."
    });
    Some(line)
}

/// The bundle hook over the supervisor.
pub struct MultiAgentHooks {
    supervisor: Arc<Supervisor>,
    pending: Mutex<HashMap<u64, (SessionId, crate::supervisor::WaitAck)>>,
    /// Root-driver holds of headless runs, one per unmatched `Start`: the
    /// session-wide run and each lead run nest on the same session.
    headless: std::sync::Mutex<std::collections::HashMap<SessionId, Vec<RootDriverActivity>>>,
    /// Error text of a team lead's failing turn, until its finish arrives.
    failures: std::sync::Mutex<std::collections::HashMap<SessionId, String>>,
}

impl MultiAgentHooks {
    /// The hook over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self {
            supervisor,
            pending: Mutex::default(),
            headless: std::sync::Mutex::new(std::collections::HashMap::new()),
            failures: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn host(&self) -> Result<Arc<dyn HostRuntime>, HostError> {
        self.supervisor.host()
    }

    /// Mail every live member of the failed lead's team to wrap up.
    async fn broadcast_leader_failed(host: &dyn HostRuntime, root: SessionId, error: &str) {
        let Ok(team) = store::team(host, root).await else {
            return;
        };
        let body = leader_failed_notice(error);
        for entry in team.roster.values().filter(|entry| {
            entry.session != root
                && entry.mode.is_resident()
                && !matches!(entry.status, RosterStatus::Done | RosterStatus::Failed)
        }) {
            if let Err(error) =
                crate::supervisor::mail::notice(host, root, &entry.handle, &body).await
            {
                tracing::debug!(%root, handle = %entry.handle, %error, "leader-failed notice skipped");
            }
        }
    }
}

impl MultiAgentHooks {
    pub(crate) async fn turn_admit(
        &self,
        input: NativeTurnAdmitInput,
    ) -> Result<NativeTurnAdmitOutcome, HostError> {
        if input.actor_claim.is_none() && input.session != input.root {
            let host = self.host()?;
            let team = store::team(host.as_ref(), input.root).await?;
            let registered = team
                .roster
                .values()
                .map(|entry| entry.session)
                .chain(team.archived.values().map(|entry| entry.session))
                .any(|session| session == input.session);
            if registered {
                return Ok(NativeTurnAdmitOutcome::Refuse {
                    reason: "this subagent's episodes own its turns; steer this subagent with mail"
                        .into(),
                });
            }
        }
        self.supervisor
            .on_turn_admitted(input.session, input.actor_claim);
        Ok(NativeTurnAdmitOutcome::Admit)
    }

    pub(crate) async fn turn_stop(&self, input: NativeTurnStopInput) -> Result<bool, HostError> {
        Ok(!self
            .supervisor
            .stop_for_user(input.session)
            .await
            .is_empty())
    }

    pub(crate) async fn message_user_before(
        &self,
        input: NativeMessageUserBeforeInput,
    ) -> Result<String, HostError> {
        // A wake's own text passes these hooks too; only the user resumes.
        if !self.supervisor.is_hook_wake(input.session) {
            self.supervisor.resume_for_user(input.session).await;
        }
        Ok(input.text)
    }

    pub(crate) async fn session_close(
        &self,
        input: NativeSessionCloseInput,
    ) -> Result<(), HostError> {
        let host = self.host()?;
        let (root, depth) = lineage(host.as_ref(), input.session).await?;
        if depth == 0 {
            return self.supervisor.teardown_root(root).await;
        }
        let team = store::team(host.as_ref(), root).await?;
        let registered = team
            .roster
            .values()
            .map(|entry| entry.session)
            .chain(team.archived.values().map(|entry| entry.session))
            .any(|session| session == input.session);
        if registered {
            return Err(HostError::InvalidInput(
                "cannot delete a team member session; archive the subagent or delete the root"
                    .into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn headless_run(
        &self,
        input: NativeHeadlessRunInput,
        late: bool,
    ) -> Result<Option<String>, HostError> {
        match input.phase {
            HeadlessRunPhase::Start => {
                let driver = self.supervisor.root_driver_activity(input.session).await?;
                crate::supervisor::lock(&self.headless)
                    .entry(input.session)
                    .or_default()
                    .push(driver);
                Ok(None)
            }
            HeadlessRunPhase::End => {
                let mut headless = crate::supervisor::lock(&self.headless);
                let driver = headless.get_mut(&input.session).and_then(Vec::pop);
                if headless.get(&input.session).is_some_and(Vec::is_empty) {
                    headless.remove(&input.session);
                }
                drop(headless);
                drop(driver);
                Ok(None)
            }
            HeadlessRunPhase::TurnEnded { .. } => {
                let host = self.host()?;
                let (root, _) = lineage(host.as_ref(), input.session).await?;
                let team = store::team(host.as_ref(), root).await?;
                Ok(live_subagents_line(
                    &team,
                    &self.supervisor.released(root),
                    late,
                ))
            }
        }
    }

    pub(crate) async fn session_restore(
        &self,
        input: NativeSessionRestoreInput,
    ) -> Result<Option<String>, HostError> {
        self.supervisor.restore_suffix(input.session).await
    }

    pub(crate) async fn runtime_restored(&self) -> Result<(), HostError> {
        self.supervisor.runtime_restored().await.map(drop)
    }

    pub(crate) async fn tool_visibility(
        &self,
        input: ToolVisibilityInput,
    ) -> Result<ToolVisibilityOutcome, HostError> {
        let mut hidden = Vec::new();
        if input.depth == 0 {
            hidden.push("report".to_owned());
        }
        if input.depth >= MAX_SUBAGENT_DEPTH {
            hidden.extend(ORCHESTRATION_TOOLS.iter().map(|tool| (*tool).to_owned()));
        }
        hidden.retain(|tool| input.candidate_tools.contains(tool));
        Ok(if hidden.is_empty() {
            ToolVisibilityOutcome::Preserve
        } else {
            ToolVisibilityOutcome::Hide { tools: hidden }
        })
    }

    pub(crate) fn session_end(&self, input: NativeSessionLifecycleInput) {
        self.supervisor.forget_wait_stalls(input.session);
        crate::supervisor::lock(&self.pending).retain(|_, (session, _)| *session != input.session);
    }

    pub(crate) async fn stage_wait_ack(
        &self,
        host: &CallContext<'_>,
        session: SessionId,
        call: ToolCallId,
        token: u64,
        success: bool,
    ) -> Result<(), CallError> {
        let Some(ack) = self
            .supervisor
            .take_wait_ack(session, call)
            .filter(|_| success)
        else {
            return Ok(());
        };
        let mut packet = Packet::new(h::StageExtensionEventRequest {
            staging_token: token,
            target_session: ack.root.to_string(),
            bundle: crate::model::BUNDLE_ID.into(),
            kind: "mail_consumed".into(),
            receipt_id: Some(COMMIT_HANDLE),
            payload: None,
        });
        packet.message.payload = Some(json(
            &mut packet,
            &serde_json::json!({
                "handle": ack.handle, "through": ack.through,
            }),
        )?);
        crate::supervisor::lock(&self.pending).insert(token, (session, ack));
        if let Err(error) = host
            .host()
            .call(session_store::STAGE_EXTENSION_EVENT, packet)
            .await
        {
            crate::supervisor::lock(&self.pending).remove(&token);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn committed(&self, token: u64) {
        let committed = crate::supervisor::lock(&self.pending).remove(&token);
        if let Some((session, ack)) = committed
            && ack.incoming
        {
            self.supervisor.on_mail_consumed(session, ack.mark);
        }
    }

    pub(crate) fn event_gap(&self) {
        self.supervisor.recover_event_gap();
    }

    pub(crate) fn on_event(&self, envelope: &Envelope) {
        match &envelope.event {
            Event::Error {
                session: Some(session),
                message,
                failed_message: Some(_),
                ..
            } if self.supervisor.team(*session).is_some() => {
                crate::supervisor::lock(&self.failures).insert(*session, message.clone());
            }
            Event::MessageFinished {
                session,
                role: Role::Assistant,
                finish: FinishReason::Error,
                ..
            } => {
                let Some(team) = self.supervisor.team(*session) else {
                    return;
                };
                let Ok(host) = self.host() else { return };
                let session = *session;
                let error = crate::supervisor::lock(&self.failures)
                    .remove(&session)
                    .unwrap_or_else(|| "the turn failed".to_owned());
                team.tasks.spawn(async move {
                    Self::broadcast_leader_failed(host.as_ref(), session, &error).await;
                });
            }
            _ => {}
        }
    }
}
