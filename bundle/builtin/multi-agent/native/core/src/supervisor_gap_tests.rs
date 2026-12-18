//! Supervisor behaviour the deleted core tests pinned (CHR-43 gaps), on the
//! in-memory host.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::runtime_types::NativeSessionLifecycleInput;
use hya_bus::{
    ActorClaim, ActorEpoch, AgentName, FinishCause, FinishReason, ModelRef, OwnerRunId, SessionId,
};

use crate::governor::SubagentLimits;
use crate::hooks::MultiAgentHooks;
use crate::model::{Fact, RosterStatus, TeamState};
use crate::supervisor::{MemberSpec, Supervisor};
use crate::testkit::{FakeHost, Script};

async fn started(host: &Arc<FakeHost>) -> Arc<Supervisor> {
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(host) as Arc<dyn crate::runtime_types::HostRuntime>,
            SubagentLimits::default(),
            crate::DEFAULT_HANDOFF_MAX_TOKENS,
        )
        .await
        .unwrap();
    supervisor
}

fn spec(directive: &str) -> MemberSpec {
    MemberSpec {
        agent: AgentName::new("hya-task"),
        model: ModelRef::new("fake/model"),
        directive: directive.to_owned(),
        deliver: true,
        subagent_type: "hya-task".to_owned(),
        description: "look".to_owned(),
        tool_call: None,
        guidance: None,
        route: None,
        system: None,
    }
}

fn team(host: &FakeHost, root: SessionId) -> TeamState {
    TeamState::of(&host.fold(root)).unwrap()
}

/// Recovering a member a second time (another crash before its episode
/// ran) writes nothing: the first recovery closed its interrupted work, so
/// the second only takes the claim over.
/// (`queued_resident_resumes_running_aborts_and_repeat_recovery_is_idempotent`.)
#[tokio::test]
async fn repeating_recovery_takes_the_claim_over_and_writes_nothing() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let first = started(&host).await;
    let member = first
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let spawned = host.claim_of(member.session).unwrap();
    std::mem::forget(first);
    host.restart();

    let second = started(&host).await;
    let recovered_root = host.fold(root);
    let recovered_member = host.fold(member.session);
    let entry = &team(&host, root).roster[&member.handle];
    assert_eq!(entry.status, RosterStatus::Failed);
    assert!(entry.resident_work.is_none());
    assert_eq!(
        recovered_member.session.messages.last().unwrap().finish,
        Some(FinishReason::Cancelled)
    );
    let recovered = host.claim_of(member.session).unwrap();
    assert_eq!(recovered.epoch, spawned.epoch + 1);
    // Another crash before `runtime.restored` started the episode.
    std::mem::forget(second);
    host.restart();

    let third = started(&host).await;
    assert_eq!(
        host.claim_of(member.session).unwrap().epoch,
        recovered.epoch + 1,
        "the second recovery takes the claim over again"
    );
    assert_eq!(host.fold(root), recovered_root);
    assert_eq!(host.fold(member.session), recovered_member);
    let failures =
        crate::runtime_types::HostSessionStore::read_events(host.as_ref(), root, None, None)
            .await
            .unwrap()
            .iter()
            .filter(|envelope| {
                matches!(
                    Fact::from_event(&envelope.event),
                    Some((_, Fact::AgentActivityChanged(change)))
                        if change.status == RosterStatus::Failed
                )
            })
            .count();
    assert_eq!(failures, 1, "one recovery failure status");
    MultiAgentHooks::new(Arc::clone(&third))
        .runtime_restored()
        .await
        .unwrap();
    assert_eq!(third.episode_count(), 1);
    third.stop(FinishCause::Shutdown).await;
}

/// Handle reservations end with the admission: a committed spawn and a
/// spawn whose registration write is refused both leave none behind.
/// (`member_name_reservations_release_on_commit_cancel_and_store_failure`;
/// the cancelled reservation is `tests::handle_namer_mints_unique_leaves_and_releases_reservations`.)
#[tokio::test]
async fn handle_reservations_release_on_commit_and_on_a_refused_registration() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    assert_eq!(supervisor.namer.reserved_count(root), 0);
    assert!(team(&host, root).roster.contains_key(&member.handle));

    // A caller whose claim the store no longer holds: the fenced
    // registration write is refused after the names were reserved.
    let stale = ActorClaim {
        actor_id: root,
        epoch: ActorEpoch::INITIAL,
        owner_run_id: OwnerRunId::new(),
    };
    let before = team(&host, root);
    let refused = supervisor
        .spawn_members(root, Some(stale), vec![spec("refused")])
        .await
        .unwrap_err();
    assert!(
        matches!(refused, crate::runtime_types::HostError::StaleClaim(_)),
        "{refused}"
    );
    assert_eq!(supervisor.namer.reserved_count(root), 0);
    assert_eq!(team(&host, root).roster, before.roster);
    host.script(
        member.session,
        Script {
            text: "partial".into(),
            finish: FinishReason::Length,
        },
    );
    supervisor.stop(FinishCause::Shutdown).await;
}

/// A recorded stall is forgotten when its caller session ends or the
/// member's episode ends; a stall of a superseded claim is not recorded.
/// (`wait_stalls_forget_ended_episodes_deleted_callers_and_reject_late_or_revived`.)
#[tokio::test]
async fn wait_stalls_forget_ended_callers_and_episodes_and_refuse_a_stale_claim() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let caller = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.script(
        member.session,
        Script {
            text: "partial".into(),
            finish: FinishReason::Length,
        },
    );
    host.until("the member idles", || {
        team(&host, root)
            .roster
            .get(&member.handle)
            .is_some_and(|entry| entry.status == RosterStatus::Idle)
    })
    .await;
    let claim = supervisor.member_claim(member.session).unwrap();

    supervisor.record_wait_stall(caller, claim, None);
    supervisor.record_wait_stall(root, claim, None);
    hooks.session_end(NativeSessionLifecycleInput { session: caller });
    assert!(!supervisor.wait_stall_reported(caller, claim, None));
    assert!(supervisor.wait_stall_reported(root, claim, None));

    supervisor
        .archive_member(root, &member.handle, "")
        .await
        .unwrap();
    assert!(!supervisor.wait_stall_reported(root, claim, None));
    supervisor.record_wait_stall(root, claim, None);
    assert!(
        !supervisor.wait_stall_reported(root, claim, None),
        "an ended episode's stall is not recorded"
    );

    let (live, sent) = supervisor
        .revive(root, &member.handle, None, None)
        .await
        .unwrap();
    assert!(live && sent.is_none());
    let revived = supervisor.member_claim(member.session).unwrap();
    assert_ne!(revived, claim);
    supervisor.record_wait_stall(root, claim, None);
    assert!(!supervisor.wait_stall_reported(root, claim, None));
    assert!(!supervisor.wait_stall_reported(root, revived, None));
    supervisor.stop(FinishCause::Shutdown).await;
}

/// A restore turn the host admits on the lead before `runtime.restored`
/// creates its team is still watched: its end owes the lead a turn, as the
/// end of a restore turn admitted after the team formed does.
/// (`resident_lifecycle::restore_prompt_precedes_queued_recovered_main_work`
/// lost its wake when the admission came first.)
#[tokio::test]
async fn a_restore_turn_admitted_before_its_team_formed_wakes_the_lead_when_it_ends() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let first = started(&host).await;
    let member = first
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    // A length-cut answer delivers nothing: the member stays live and idle.
    host.script(
        member.session,
        Script {
            text: "still working".into(),
            finish: FinishReason::Length,
        },
    );
    host.until("the member is idle", || {
        team(&host, root)
            .roster
            .get(&member.handle)
            .is_some_and(|entry| entry.status == RosterStatus::Idle)
    })
    .await;
    std::mem::forget(first);
    host.restart();

    let second = started(&host).await;
    let before = host.turns.lock().unwrap().len();
    host.running.lock().unwrap().insert(root);
    second.on_turn_admitted(root, None);
    MultiAgentHooks::new(Arc::clone(&second))
        .runtime_restored()
        .await
        .unwrap();
    host.running.lock().unwrap().remove(&root);
    host.until("the lead's turn after the restore turn", || {
        host.turns.lock().unwrap()[before..]
            .iter()
            .any(|turn| turn.session == root)
    })
    .await;
    second.stop(FinishCause::Shutdown).await;
}

/// Per-root sharded supervisor write locks allow independent roots to acquire
/// their write locks concurrently without blocking each other, while serializing
/// writes for the same root.
#[tokio::test]
async fn per_root_write_locks_do_not_block_independent_roots() {
    let host = FakeHost::new();
    let root_a = host.root("build");
    let root_b = host.root("build");
    let supervisor = started(&host).await;

    let guard_a = supervisor.lock_root_write(root_a).await;
    // Different root acquires immediately while `root_a` is held.
    let guard_b = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        supervisor.lock_root_write(root_b),
    )
    .await
    .expect("independent root must not be blocked by another root's write lock");
    drop(guard_b);

    // Same root waits until `guard_a` is released.
    let mut second_a = Box::pin(supervisor.lock_root_write(root_a));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(25), &mut second_a)
            .await
            .is_err(),
        "same root must serialize"
    );
    drop(guard_a);
    let _acquired = tokio::time::timeout(std::time::Duration::from_millis(200), second_a)
        .await
        .expect("same root acquires once first guard drops");

    supervisor.stop(FinishCause::Shutdown).await;
}

/// Corrupt or unreadable channel policy fails closed (`report_allowed == false`,
/// optional wake denied), while deliberately absent policy (channels disabled)
/// still allows reporting.
#[tokio::test]
async fn corrupt_or_unreadable_policy_fails_closed_while_absent_allows_report() {
    use crate::contract::CHANNEL_POLICY_KEY;
    use crate::model::CHANNELS_BUNDLE_ID;
    use crate::runtime_types::HostRuntime as _;
    use crate::supervisor::PolicyState;

    let host = FakeHost::new();
    let session = host.root("build");

    // Absent (e.g. `agent-channels` disabled) -> Absent -> allowed.
    assert_eq!(
        crate::supervisor::inbox::policy(host.as_ref(), session).await,
        PolicyState::Absent
    );
    assert!(crate::supervisor::inbox::report_allowed(
        PolicyState::Absent
    ));

    // Corrupt JSON stored under CHANNEL_POLICY_KEY -> Corrupt -> fails closed.
    host.bundle_storage()
        .set_transient_state(
            CHANNELS_BUNDLE_ID,
            session,
            CHANNEL_POLICY_KEY,
            Some(serde_json::json!({"dm_child": "not-a-byte", "unexpected": 1})),
        )
        .await
        .unwrap();
    assert_eq!(
        crate::supervisor::inbox::policy(host.as_ref(), session).await,
        PolicyState::Corrupt
    );
    assert!(!crate::supervisor::inbox::report_allowed(
        PolicyState::Corrupt
    ));

    // Valid snapshot with report bit cleared -> Snapshot -> denied.
    host.bundle_storage()
        .set_transient_state(
            CHANNELS_BUNDLE_ID,
            session,
            CHANNEL_POLICY_KEY,
            Some(serde_json::json!({
                "unit_leader": 0,
                "unit_member": 0,
                "dm_parent": 0,
                "dm_child": 0,
            })),
        )
        .await
        .unwrap();
    let state = crate::supervisor::inbox::policy(host.as_ref(), session).await;
    assert!(matches!(state, PolicyState::Snapshot(_)));
    assert!(!crate::supervisor::inbox::report_allowed(state));
}

/// Per-member recovery isolation: when one recovered member fails to install
/// during `start_recovered()`, remaining healthy recovered members STILL install
/// AND the failed entry stays preserved in `recovered` for a later retry.
#[tokio::test]
async fn start_recovered_isolates_per_member_errors_and_preserves_pending_entries() {
    use crate::runtime_types::{HostError, HostSessionStore};

    struct FailOneRoot {
        inner: Arc<FakeHost>,
        fail_root: SessionId,
        armed: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl HostSessionStore for FailOneRoot {
        async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
            self.inner.session_exists(session).await
        }
        async fn read_events(
            &self,
            session: SessionId,
            after_seq: Option<hya_bus::EventSeq>,
            limit: Option<usize>,
        ) -> Result<Vec<hya_bus::Envelope>, HostError> {
            self.inner.read_events(session, after_seq, limit).await
        }
        async fn append_events(
            &self,
            session: SessionId,
            claim: Option<hya_bus::ActorClaim>,
            events: Vec<hya_bus::Event>,
        ) -> Result<Vec<hya_bus::Envelope>, HostError> {
            self.inner.append_events(session, claim, events).await
        }
        async fn append_extension_event(
            &self,
            session: SessionId,
            bundle: &str,
            kind: &str,
            payload: serde_json::Value,
            claim: Option<hya_bus::ActorClaim>,
        ) -> Result<hya_bus::Envelope, HostError> {
            self.inner
                .append_extension_event(session, bundle, kind, payload, claim)
                .await
        }
        async fn read_projection(
            &self,
            session: SessionId,
        ) -> Result<Arc<hya_bus::Projection>, HostError> {
            if session == self.fail_root && self.armed.load(Ordering::SeqCst) {
                return Err(HostError::Storage(
                    "injected read failure for root_a".into(),
                ));
            }
            self.inner.read_projection(session).await
        }
        async fn read_extension_state(
            &self,
            session: SessionId,
            bundle: &str,
        ) -> Result<Option<serde_json::Value>, HostError> {
            Ok(self
                .read_projection(session)
                .await?
                .extensions
                .get(bundle)
                .cloned())
        }
        async fn session_metadata(
            &self,
            session: SessionId,
        ) -> Result<Option<crate::runtime_types::SessionSummaryMeta>, HostError> {
            self.inner.session_metadata(session).await
        }
        async fn list_sessions(
            &self,
            filter: crate::runtime_types::SessionListFilter,
        ) -> Result<Vec<crate::runtime_types::SessionSummaryMeta>, HostError> {
            self.inner.list_sessions(filter).await
        }
        async fn append_batch(
            &self,
            batch: crate::runtime_types::AppendBatch,
        ) -> Result<crate::runtime_types::AppendedBatch, HostError> {
            self.inner.append_batch(batch).await
        }
        async fn runtime_owner_id(&self) -> Result<Option<hya_bus::OwnerRunId>, HostError> {
            self.inner.runtime_owner_id().await
        }
    }

    impl crate::runtime_types::HostRuntime for FailOneRoot {
        fn session_store(&self) -> &dyn HostSessionStore {
            self
        }
        fn bundle_storage(&self) -> &dyn crate::runtime_types::HostBundleStorage {
            self.inner.bundle_storage()
        }
        fn turn_runner(&self) -> &dyn crate::runtime_types::HostTurnRunner {
            self.inner.turn_runner()
        }
        fn model_caller(&self) -> &dyn crate::runtime_types::HostModelCaller {
            self.inner.model_caller()
        }
        fn event_bus(&self) -> &dyn crate::runtime_types::HostEventBus {
            self.inner.event_bus()
        }
        fn catalog_reader(&self) -> &dyn crate::runtime_types::HostCatalogReader {
            self.inner.catalog_reader()
        }
        fn extension_registry(&self) -> &dyn crate::runtime_types::HostExtensionRegistry {
            self.inner.extension_registry()
        }
    }

    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root_a = host.root("build");
    let root_b = host.root("build");
    let first = started(&host).await;
    let member_a = first
        .spawn_members(root_a, None, vec![spec("work a")])
        .await
        .unwrap()[0]
        .clone();
    let member_b = first
        .spawn_members(root_b, None, vec![spec("work b")])
        .await
        .unwrap()[0]
        .clone();
    for m in [&member_a, &member_b] {
        host.script(
            m.session,
            Script {
                text: "idle".into(),
                finish: FinishReason::Length,
            },
        );
    }
    host.until("both members idle", || {
        team(&host, root_a)
            .roster
            .get(&member_a.handle)
            .is_some_and(|e| e.status == RosterStatus::Idle)
            && team(&host, root_b)
                .roster
                .get(&member_b.handle)
                .is_some_and(|e| e.status == RosterStatus::Idle)
    })
    .await;
    std::mem::forget(first);
    host.restart();

    let flaky = Arc::new(FailOneRoot {
        inner: Arc::clone(&host),
        fail_root: root_a,
        armed: std::sync::atomic::AtomicBool::new(false),
    });
    let second = crate::supervisor::Supervisor::new();
    second
        .start(
            Arc::clone(&flaky) as Arc<dyn crate::runtime_types::HostRuntime>,
            crate::governor::SubagentLimits::default(),
            1024,
        )
        .await
        .unwrap();

    // Inject transient failure on root_a during start_recovered().
    flaky.armed.store(true, Ordering::SeqCst);
    let first_try = second.runtime_restored().await;
    assert!(first_try.is_err(), "root_a failure should be reported");
    // Healthy member_b MUST already be installed despite root_a's failure!
    assert!(
        second.member_claim(member_b.session).is_some(),
        "healthy member_b must still be installed when member_a fails"
    );
    assert!(
        second.member_claim(member_a.session).is_none(),
        "failed member_a is not installed yet"
    );

    // Clear fault and retry runtime_restored(): preserved member_a MUST install cleanly!
    flaky.armed.store(false, Ordering::SeqCst);
    let retry_count = second.runtime_restored().await.unwrap();
    assert_eq!(retry_count, 1);
    assert!(
        second.member_claim(member_a.session).is_some(),
        "preserved member_a must install on retry"
    );

    second.stop(FinishCause::Shutdown).await;
}

/// Regression test for batch registration atomicity: when registering 5+
/// members and the 5th member's directive mail fails, zero members, zero
/// events, zero claims, and zero episodes may be persisted.
#[tokio::test]
async fn batch_registration_is_atomic_when_fifth_member_mail_fails() {
    use crate::runtime_types::{
        AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, HostError,
        HostExtensionRegistry, HostRuntime, HostSessionStore,
    };
    use std::sync::atomic::AtomicUsize;

    struct FailFifthMemberMailHost {
        inner: Arc<FakeHost>,
        append_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl HostSessionStore for FailFifthMemberMailHost {
        async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
            self.inner.session_store().session_exists(session).await
        }
        async fn read_projection(
            &self,
            session: SessionId,
        ) -> Result<Arc<hya_bus::Projection>, HostError> {
            self.inner.session_store().read_projection(session).await
        }
        async fn read_extension_state(
            &self,
            session: SessionId,
            bundle: &str,
        ) -> Result<Option<serde_json::Value>, HostError> {
            self.inner
                .session_store()
                .read_extension_state(session, bundle)
                .await
        }
        async fn read_extension_state_with_seq(
            &self,
            session: SessionId,
            bundle: &str,
        ) -> Result<(Option<serde_json::Value>, hya_bus::EventSeq), HostError> {
            self.inner
                .session_store()
                .read_extension_state_with_seq(session, bundle)
                .await
        }
        async fn session_metadata(
            &self,
            session: SessionId,
        ) -> Result<Option<crate::runtime_types::SessionSummaryMeta>, HostError> {
            self.inner.session_store().session_metadata(session).await
        }
        async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError> {
            self.inner.session_store().runtime_owner_id().await
        }
        async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
            self.append_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.session_store().append_batch(batch).await
        }
    }

    #[async_trait::async_trait]
    impl HostExtensionRegistry for FailFifthMemberMailHost {
        async fn has_bundle(&self, bundle_id: &str) -> Result<bool, HostError> {
            self.inner.extension_registry().has_bundle(bundle_id).await
        }
        async fn has_hook(
            &self,
            session: Option<SessionId>,
            hook_name: &str,
        ) -> Result<bool, HostError> {
            self.inner
                .extension_registry()
                .has_hook(session, hook_name)
                .await
        }
        async fn invoke_bundle_api(
            &self,
            call: BundleApiInvocation,
        ) -> Result<BundleApiResult, HostError> {
            if call.path == crate::contract::SEND_PREPARE_PATH
                && call.body["mails"].as_array().is_some_and(|mails| {
                    mails
                        .iter()
                        .any(|mail| mail["body"].as_str() == Some("fifth-member-refused"))
                })
            {
                return Ok(BundleApiResult {
                    status: 400,
                    body: serde_json::json!({ "error": { "message": "member 5 directive refused" } }),
                    prepared: Vec::new(),
                });
            }
            self.inner
                .extension_registry()
                .invoke_bundle_api(call)
                .await
        }
        async fn invoke_hook(
            &self,
            session: Option<SessionId>,
            hook_name: &str,
            payload: serde_json::Value,
        ) -> Result<Option<serde_json::Value>, HostError> {
            self.inner
                .extension_registry()
                .invoke_hook(session, hook_name, payload)
                .await
        }
    }

    impl HostRuntime for FailFifthMemberMailHost {
        fn session_store(&self) -> &dyn HostSessionStore {
            self
        }
        fn bundle_storage(&self) -> &dyn crate::runtime_types::HostBundleStorage {
            self.inner.bundle_storage()
        }
        fn turn_runner(&self) -> &dyn crate::runtime_types::HostTurnRunner {
            self.inner.turn_runner()
        }
        fn model_caller(&self) -> &dyn crate::runtime_types::HostModelCaller {
            self.inner.model_caller()
        }
        fn event_bus(&self) -> &dyn crate::runtime_types::HostEventBus {
            self.inner.event_bus()
        }
        fn catalog_reader(&self) -> &dyn crate::runtime_types::HostCatalogReader {
            self.inner.catalog_reader()
        }
        fn extension_registry(&self) -> &dyn HostExtensionRegistry {
            self
        }
    }

    let inner = FakeHost::new();
    inner.channels.store(true, Ordering::SeqCst);
    let root = inner.root("build");
    let wrapped = Arc::new(FailFifthMemberMailHost {
        inner: Arc::clone(&inner),
        append_calls: AtomicUsize::new(0),
    });
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(&wrapped) as Arc<dyn HostRuntime>,
            SubagentLimits::default(),
            crate::DEFAULT_HANDOFF_MAX_TOKENS,
        )
        .await
        .unwrap();

    let specs = vec![
        spec("m1"),
        spec("m2"),
        spec("m3"),
        spec("m4"),
        spec("fifth-member-refused"),
        spec("m6"),
    ];
    let error = supervisor
        .spawn_members(root, None, specs)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, HostError::InvalidInput(msg) if msg.contains("member 5 directive refused")),
        "expected member 5 mail refusal, got {error:?}"
    );
    assert_eq!(
        wrapped.append_calls.load(Ordering::SeqCst),
        0,
        "mail preparation failure must reject the whole batch before any append_batch write"
    );
    let root_team = team(&inner, root);
    assert!(
        root_team.roster.is_empty(),
        "no member (including 1..4) may be registered on batch failure: {:?}",
        root_team.roster
    );
    assert!(
        root_team.members.is_empty(),
        "no member rows may be persisted on batch failure"
    );
    assert!(
        root_team.inboxes.is_empty(),
        "no directive mails may be persisted on batch failure"
    );
    assert!(
        inner
            .bundle_storage()
            .list_claims(hya_bus::SESSION_FENCE_CLAIMS)
            .await
            .unwrap()
            .is_empty(),
        "no claims may remain acquired on batch failure"
    );
    assert_eq!(
        supervisor.episode_count(),
        0,
        "no episodes may be installed on batch failure"
    );

    supervisor.stop(FinishCause::Shutdown).await;
}

/// Regression test verifying single-transaction batch registration:
/// - On a host with a tight per-batch op limit (e.g. old host `PAGE_ITEMS=32`),
///   an oversized batch is rejected in one call with zero persisted members.
/// - On a host supporting larger batches, 6+ members commit in one `append_batch`.
#[tokio::test]
async fn batch_registration_commits_in_one_transaction_and_rejects_oversized_up_front() {
    use crate::runtime_types::{
        AppendBatch, AppendedBatch, HostError, HostRuntime, HostSessionStore,
    };
    use std::sync::atomic::AtomicUsize;

    struct OpCapHost {
        inner: Arc<FakeHost>,
        max_ops: AtomicUsize,
        append_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl HostSessionStore for OpCapHost {
        async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
            self.inner.session_store().session_exists(session).await
        }
        async fn read_projection(
            &self,
            session: SessionId,
        ) -> Result<Arc<hya_bus::Projection>, HostError> {
            self.inner.session_store().read_projection(session).await
        }
        async fn read_extension_state(
            &self,
            session: SessionId,
            bundle: &str,
        ) -> Result<Option<serde_json::Value>, HostError> {
            self.inner
                .session_store()
                .read_extension_state(session, bundle)
                .await
        }
        async fn read_extension_state_with_seq(
            &self,
            session: SessionId,
            bundle: &str,
        ) -> Result<(Option<serde_json::Value>, hya_bus::EventSeq), HostError> {
            self.inner
                .session_store()
                .read_extension_state_with_seq(session, bundle)
                .await
        }
        async fn session_metadata(
            &self,
            session: SessionId,
        ) -> Result<Option<crate::runtime_types::SessionSummaryMeta>, HostError> {
            self.inner.session_store().session_metadata(session).await
        }
        async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError> {
            self.inner.session_store().runtime_owner_id().await
        }
        async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
            if !batch.acquire.is_empty() {
                self.append_calls.fetch_add(1, Ordering::SeqCst);
            }
            let ops =
                batch.expect.len() + batch.events.len() + batch.acquire.len() + batch.release.len();
            if ops > self.max_ops.load(Ordering::SeqCst) {
                return Err(HostError::Unavailable("too many append operations".into()));
            }
            self.inner.session_store().append_batch(batch).await
        }
    }

    impl HostRuntime for OpCapHost {
        fn session_store(&self) -> &dyn HostSessionStore {
            self
        }
        fn bundle_storage(&self) -> &dyn crate::runtime_types::HostBundleStorage {
            self.inner.bundle_storage()
        }
        fn turn_runner(&self) -> &dyn crate::runtime_types::HostTurnRunner {
            self.inner.turn_runner()
        }
        fn model_caller(&self) -> &dyn crate::runtime_types::HostModelCaller {
            self.inner.model_caller()
        }
        fn event_bus(&self) -> &dyn crate::runtime_types::HostEventBus {
            self.inner.event_bus()
        }
        fn catalog_reader(&self) -> &dyn crate::runtime_types::HostCatalogReader {
            self.inner.catalog_reader()
        }
        fn extension_registry(&self) -> &dyn crate::runtime_types::HostExtensionRegistry {
            self.inner.extension_registry()
        }
    }

    let inner = FakeHost::new();
    inner.hold_turns.store(true, Ordering::SeqCst);
    let root = inner.root("build");
    let wrapped = Arc::new(OpCapHost {
        inner: Arc::clone(&inner),
        max_ops: AtomicUsize::new(32),
        append_calls: AtomicUsize::new(0),
    });
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(&wrapped) as Arc<dyn HostRuntime>,
            SubagentLimits::default(),
            crate::DEFAULT_HANDOFF_MAX_TOKENS,
        )
        .await
        .unwrap();

    // 10 members require 41 ops (1 lead + 10*(SessionCreated+MemberSpawned+AgentRegistered+claim)) > 32.
    let too_many: Vec<_> = (0..10).map(|i| spec(&format!("work-{i}"))).collect();
    let err = supervisor
        .spawn_members(root, None, too_many)
        .await
        .unwrap_err();
    assert!(matches!(err, HostError::Unavailable(_)), "{err:?}");
    assert_eq!(
        wrapped.append_calls.load(Ordering::SeqCst),
        1,
        "oversized batch must fail in a single atomic attempt without chunking"
    );
    assert!(team(&inner, root).roster.is_empty());
    assert!(team(&inner, root).members.is_empty());
    assert_eq!(supervisor.episode_count(), 0);

    // On a host with expanded batch capacity, 6 members commit atomically in one append_batch.
    wrapped.max_ops.store(2048, Ordering::SeqCst);
    wrapped.append_calls.store(0, Ordering::SeqCst);
    let six: Vec<_> = (0..6).map(|i| spec(&format!("ok-{i}"))).collect();
    let spawned = supervisor.spawn_members(root, None, six).await.unwrap();
    assert_eq!(spawned.len(), 6);
    assert_eq!(
        wrapped.append_calls.load(Ordering::SeqCst),
        1,
        "all 6 members must commit in one atomic append_batch"
    );
    assert_eq!(team(&inner, root).members.len(), 6);

    supervisor.stop(FinishCause::Shutdown).await;
}

/// Regression test for broadcast `Lagged`: when the bus drops nested member
/// completion and handoff events, `TeamMirror` invalidates its cached nested
/// sub-session state and handoff generation so `wait_for_members` reloads from
/// host projection and returns the fresh grandchild report and revival finish.
#[tokio::test]
async fn broadcast_lag_reloads_nested_member_report_and_handoff_gen_for_wait() {
    use crate::model::{
        AgentArchived, ArchiveReason, HandoffCommitted, MemberFinished, MemberRunStatus,
    };
    use crate::wait::{WaitMode, WaitSpec, WaitWake};
    use std::time::Duration;

    let host = FakeHost::with_bus_capacity(4);
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;

    // Spawn child under root, and grandchild under child.
    let child = supervisor
        .spawn_members(root, None, vec![spec("child work")])
        .await
        .unwrap()[0]
        .clone();
    let grandchild = supervisor
        .spawn_members(child.session, None, vec![spec("grandchild work")])
        .await
        .unwrap()[0]
        .clone();

    // Commit handoff generation 1 on grandchild and warm up TeamMirror caches
    // for both child's nested members and grandchild's handoff generation.
    host.push(
        grandchild.session,
        Fact::HandoffCommitted(HandoffCommitted {
            handle: grandchild.handle.clone(),
            generation: 1,
            doc: "gen-1".into(),
            degraded: false,
        })
        .into_event(grandchild.session),
    );
    {
        let live_team = supervisor.team(root).unwrap();
        let (child_state, child_seq) = crate::store::team_with_seq(host.as_ref(), child.session)
            .await
            .unwrap();
        let (grand_state, grand_seq) =
            crate::store::team_with_seq(host.as_ref(), grandchild.session)
                .await
                .unwrap();
        let mut core = live_team.lock();
        let epoch = core.mirror.dirty_epoch;
        core.mirror
            .sync_member_from_store(child.session, child_state, child_seq.0, epoch);
        core.mirror
            .sync_member_from_store(grandchild.session, grand_state, grand_seq.0, epoch);
        assert_eq!(core.mirror.clean_handoff_gen(grandchild.session), Some(1));
        assert!(core.mirror.clean_member_members(child.session).is_some());
    }

    // Now persist grandchild's completion + fresh report on child's log, archive
    // grandchild on root's log, and commit handoff generation 2 on grandchild's
    // log, immediately flooding the capacity-4 bus with 32 heartbeats so the
    // supervisor hits RecvError::Lagged and drops those nested events.
    host.push(
        child.session,
        Fact::MemberFinished(MemberFinished {
            member: grandchild.member,
            status: MemberRunStatus::Done,
            summary: "fresh grandchild report after lag".into(),
            child: Some(grandchild.session),
        })
        .into_event(child.session),
    );
    host.push(
        grandchild.session,
        Fact::HandoffCommitted(HandoffCommitted {
            handle: grandchild.handle.clone(),
            generation: 2,
            doc: "gen-2".into(),
            degraded: false,
        })
        .into_event(grandchild.session),
    );
    host.push(
        root,
        Fact::AgentArchived(AgentArchived {
            handle: grandchild.handle.clone(),
            child: grandchild.session,
            reason: ArchiveReason::Reported,
        })
        .into_event(root),
    );
    for tick in 1..=32_u64 {
        host.publish(hya_bus::Envelope {
            seq: hya_bus::EventSeq(0),
            ts_millis: 0,
            event: Fact::AgentHeartbeat(crate::model::AgentHeartbeat {
                handle: child.handle.clone(),
                heartbeat_ms: tick,
            })
            .into_event(root),
        });
    }
    // Also exercise explicit gap recovery deterministically in case the runtime
    // polled the bus between pushes before the flood overflowed capacity 4.
    supervisor.recover_event_gap();

    // Waiting on grandchild from root MUST reload child's nested member row
    // from host projection and observe the fresh report + gen-2 handoff.
    let (outcome, _) = supervisor
        .wait_for_members(
            root,
            WaitSpec {
                targets: vec![grandchild.handle.clone()],
                mode: WaitMode::All,
                timeout: Duration::from_secs(2),
                wake_on_mail: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.woke_by, WaitWake::NothingToWaitFor);
    assert_eq!(outcome.already_finished.len(), 1, "{outcome:?}");
    assert_eq!(
        outcome.already_finished[0].report.as_deref(),
        Some("fresh grandchild report after lag"),
        "wait must not return stale pre-lag nested member status/report"
    );
    let live_team = supervisor.team(root).unwrap();
    assert_eq!(
        live_team
            .lock()
            .mirror
            .clean_handoff_gen(grandchild.session),
        Some(2),
        "handoff generation cache must refresh to gen 2 after lag"
    );

    supervisor.stop(FinishCause::Shutdown).await;
}
