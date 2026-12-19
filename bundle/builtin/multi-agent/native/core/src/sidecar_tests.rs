//! A fenced member's sidecar lost while another ending cancels its turn:
//! the host answers the cancelled turn with `Unavailable(SIDECAR_LOST)`
//! (its loss branch wins), and the cancelling ending must still decide.
//!
//! Replaces `root_teardown_during_loss_sidecar_stop_wins_without_report_mail`
//! and part 1 of `sidecar_death_after_user_cancel_keeps_episode_held_and_forced_end_keeps_diagnostic`
//! (`crates/hya-app/tests/it/resident_lifecycle.rs`), which held a mock
//! sidecar's stop open: a real process kill cannot land inside the host's
//! cancelled turn.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::runtime_types::{
    HostBundleStorage, HostCatalogReader, HostError, HostEventBus, HostExtensionRegistry,
    HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner, NativeSessionCloseInput,
    NativeTurnStopInput, SIDECAR_LOST, TurnOutcome, TurnStartRequest, TurnStatus,
};
use async_trait::async_trait;
use hya_bus::{AgentName, FinishCause, FinishReason, ModelRef, SessionId};
use tokio_util::sync::CancellationToken;

use crate::governor::SubagentLimits;
use crate::hooks::MultiAgentHooks;
use crate::model::{ArchiveReason, Fact, MemberRunStatus, RosterStatus, TeamState};
use crate::supervisor::{MemberSpec, SpawnedMember, Supervisor};
use crate::testkit::{FakeHost, Script};

/// [`FakeHost`] whose cancelled turns report a lost sidecar once `lose` is set.
struct LossHost {
    inner: Arc<FakeHost>,
    lose: AtomicBool,
    fail_stop: AtomicBool,
}

#[async_trait]
impl HostTurnRunner for LossHost {
    async fn run_turn(
        &self,
        request: TurnStartRequest,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        let outcome = self.inner.run_turn(request, cancel).await?;
        if self.lose.load(Ordering::SeqCst)
            && outcome.finish_reason == Some(FinishReason::Cancelled)
        {
            return Err(HostError::Unavailable(SIDECAR_LOST.into()));
        }
        Ok(outcome)
    }

    async fn stop_fenced_sidecar(&self, _claim: hya_bus::ActorClaim) -> Result<(), HostError> {
        if self.fail_stop.load(Ordering::SeqCst) {
            return Err(HostError::Internal("late loss stop failed".into()));
        }
        Ok(())
    }

    async fn cancel_turn(
        &self,
        session: SessionId,
        reason: Option<String>,
    ) -> Result<bool, HostError> {
        self.inner.cancel_turn(session, reason).await
    }

    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError> {
        self.inner.turn_status(session).await
    }

    async fn user_text(&self, session: SessionId, text: String) -> Result<String, HostError> {
        self.inner.user_text(session, text).await
    }

    async fn drain_cause(&self) -> Result<Option<FinishCause>, HostError> {
        self.inner.drain_cause().await
    }
}

impl HostRuntime for LossHost {
    fn session_store(&self) -> &dyn HostSessionStore {
        self.inner.as_ref()
    }
    fn bundle_storage(&self) -> &dyn HostBundleStorage {
        self.inner.as_ref()
    }
    fn turn_runner(&self) -> &dyn HostTurnRunner {
        self
    }
    fn model_caller(&self) -> &dyn HostModelCaller {
        self.inner.as_ref()
    }
    fn event_bus(&self) -> &dyn HostEventBus {
        self.inner.as_ref()
    }
    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self.inner.as_ref()
    }
    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self.inner.as_ref()
    }
}

/// A root with one member whose turn is running (held by the fake host).
async fn running_member() -> (
    Arc<FakeHost>,
    Arc<LossHost>,
    Arc<Supervisor>,
    SessionId,
    SpawnedMember,
) {
    let fake = FakeHost::new();
    fake.hold_turns.store(true, Ordering::SeqCst);
    let root = fake.root("build");
    let host = Arc::new(LossHost {
        inner: Arc::clone(&fake),
        lose: AtomicBool::new(false),
        fail_stop: AtomicBool::new(false),
    });
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(&host) as Arc<dyn HostRuntime>,
            SubagentLimits::default(),
            crate::DEFAULT_HANDOFF_MAX_TOKENS,
        )
        .await
        .unwrap();
    let member = supervisor
        .spawn_members(
            root,
            None,
            vec![MemberSpec {
                agent: AgentName::new("hya-task"),
                model: ModelRef::new("fake/model"),
                directive: "work".to_owned(),
                deliver: true,
                subagent_type: "hya-task".to_owned(),
                description: "work".to_owned(),
                tool_call: None,
                guidance: None,
                route: None,
                system: None,
            }],
        )
        .await
        .unwrap()
        .remove(0);
    fake.until("the member's turn runs", || {
        fake.running.lock().unwrap().contains(&member.session)
    })
    .await;
    (fake, host, supervisor, root, member)
}

/// End the held turn cancelled; the host reports its sidecar lost.
fn lose_the_sidecar(fake: &FakeHost, host: &LossHost, member: SessionId) {
    host.lose.store(true, Ordering::SeqCst);
    fake.script(
        member,
        Script {
            text: String::new(),
            finish: FinishReason::Cancelled,
        },
    );
}

async fn reports(fake: &FakeHost, root: SessionId) -> usize {
    fake.read_events(root, None, None)
        .await
        .unwrap()
        .iter()
        .filter(|envelope| {
            matches!(
                Fact::from_event(&envelope.event),
                Some((_, Fact::SubagentReported(_)))
            )
        })
        .count()
}

#[tokio::test]
async fn a_root_teardown_during_a_sidecar_loss_archives_for_the_teardown_without_a_report() {
    let (fake, host, supervisor, root, member) = running_member().await;
    let hooks = Arc::new(MultiAgentHooks::new(Arc::clone(&supervisor)));
    let closing = tokio::spawn({
        let hooks = Arc::clone(&hooks);
        async move {
            hooks
                .session_close(NativeSessionCloseInput { session: root })
                .await
        }
    });
    fake.until("the member's turn is cancelled", || {
        fake.cancels.lock().unwrap().contains(&member.session)
    })
    .await;
    lose_the_sidecar(&fake, &host, member.session);
    closing.await.unwrap().unwrap();

    let state = TeamState::of(&fake.fold(root)).unwrap();
    assert_eq!(
        state.archived[&member.handle].reason,
        ArchiveReason::RootTeardown
    );
    let row = state
        .members
        .iter()
        .find(|row| row.child == Some(member.session))
        .unwrap();
    assert_eq!(row.status, MemberRunStatus::Cancelled);
    assert_eq!(reports(&fake, root).await, 0);
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn a_sidecar_loss_during_a_user_stop_keeps_the_member_held_without_a_report() {
    let (fake, host, supervisor, root, member) = running_member().await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    assert!(
        hooks
            .turn_stop(NativeTurnStopInput {
                session: root,
                cause: FinishCause::UserCancel,
            })
            .await
            .unwrap()
    );
    lose_the_sidecar(&fake, &host, member.session);
    fake.until("the member's turn has ended", || {
        let state = TeamState::of(&fake.fold(root)).unwrap();
        state.archived.contains_key(&member.handle)
            || state
                .roster
                .get(&member.handle)
                .is_some_and(|entry| entry.status == RosterStatus::Idle)
    })
    .await;

    let state = TeamState::of(&fake.fold(root)).unwrap();
    assert!(
        !state.archived.contains_key(&member.handle),
        "{:?}",
        state.archived
    );
    assert!(supervisor.member_stopped_by_user(member.session));
    assert_eq!(reports(&fake, root).await, 0);
    supervisor.stop(FinishCause::Shutdown).await;
}

/// Gap 10 (row 156): A forced archive whose sidecar fails to shut down records
/// the shutdown diagnostic durably on `MemberFinished.summary` (not only in
/// operator logs).
#[tokio::test]
async fn forced_archive_records_sidecar_stop_failure_durably_on_member_finished() {
    let (fake, host, supervisor, root, member) = running_member().await;
    host.fail_stop.store(true, Ordering::SeqCst);
    supervisor
        .archive_member(root, &member.handle, "forced stop")
        .await
        .unwrap();
    let events = fake
        .session_store()
        .read_events(root, None, None)
        .await
        .unwrap();
    assert!(
        events.iter().any(|envelope| matches!(
            Fact::from_event(&envelope.event),
            Some((_, Fact::MemberFinished(finished)))
                if finished.child == Some(member.session)
                    && finished.summary.contains("sidecar did not stop")
                    && finished.summary.contains("late loss stop failed")
        )),
        "expected durable MemberFinished diagnostic containing sidecar stop failure; events: {events:?}"
    );
    supervisor.stop(FinishCause::Shutdown).await;
}
