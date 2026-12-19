#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::runtime_types::{
    HeadlessRunPhase, NativeHeadlessRunInput, NativeSessionCloseInput, NativeSessionRestoreInput,
    NativeTurnAdmitInput, NativeTurnAdmitOutcome, NativeTurnStopInput, ToolVisibilityInput,
    ToolVisibilityOutcome,
};
use hya_bus::{AgentName, Event, FinishCause, ModelRef, Role, SessionId};
use serde_json::json;

use crate::governor::SubagentLimits;
use crate::hooks::{MultiAgentHooks, leader_failed_notice};
use crate::model::{ArchiveReason, MemberRunStatus, ReportOutcome, TeamState, scope};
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

fn user_texts(host: &FakeHost, session: SessionId) -> Vec<String> {
    host.fold(session)
        .session
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| {
            message
                .parts
                .iter()
                .filter_map(|part| match part {
                    hya_bus::PartProjection::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn a_spawned_member_runs_its_directive_and_reports_its_final_answer() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let spawned = supervisor
        .spawn_members(root, None, vec![spec("look around")])
        .await
        .unwrap();
    let member = spawned[0].clone();
    assert!(
        member.handle.starts_with("main/hya-task-"),
        "{}",
        member.handle
    );
    host.script(member.session, Script::answer("found it"));

    host.until("the member archives", || {
        team(&host, root).archived.contains_key(&member.handle)
    })
    .await;
    let turn = host.turns.lock().unwrap()[0].clone();
    assert_eq!(turn.session, member.session);
    assert!(turn.actor_claim.is_some(), "member turns are fenced");
    assert_eq!(turn.prompt, None, "the wake prompt is on the log tail");
    // The wake passed the host's `message.user.before` hooks.
    assert_eq!(
        user_texts(&host, member.session),
        vec!["[mail from main] look around [hooked]".to_owned()]
    );
    assert_eq!(host.hooked.lock().unwrap()[0], member.session);
    let state = team(&host, root);
    assert_eq!(
        state.archived[&member.handle].reason,
        ArchiveReason::Reported
    );
    let row = &state.members[0];
    assert_eq!(row.status, MemberRunStatus::Done);
    assert_eq!(row.summary, "found it");
    assert!(
        TeamState::of(&host.fold(member.session))
            .unwrap()
            .handoff
            .is_some()
    );
    host.until("the claim is released", || {
        host.claim_of(member.session).is_none()
    })
    .await;
    let hooks = host.hook_calls.lock().unwrap().clone();
    assert_eq!(
        hooks.len(),
        1,
        "the spawn point is dispatched once per member"
    );
    assert_eq!(hooks[0].0, crate::contract::SPAWN_POINT);
    assert_eq!(
        hooks[0].1,
        json!({ "parent": root, "child": member.session })
    );
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn a_second_report_in_one_episode_is_refused_and_the_lead_cannot_report() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    supervisor
        .submit_report(member.session, ReportOutcome::Done, "result".into())
        .await
        .unwrap();
    let second = supervisor
        .submit_report(member.session, ReportOutcome::Done, "again".into())
        .await
        .unwrap_err();
    assert!(second.to_string().contains("already accepted"), "{second}");
    let lead = supervisor
        .submit_report(root, ReportOutcome::Done, "lead".into())
        .await
        .unwrap_err();
    assert!(
        lead.to_string().contains("still has live children"),
        "{lead}"
    );
    host.script(member.session, Script::answer("ignored"));
    host.until("the report archives the member", || {
        team(&host, root).archived.contains_key(&member.handle)
    })
    .await;
    assert_eq!(team(&host, root).members[0].summary, "result");
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn archive_cancels_the_member_and_records_the_parent_archive() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("long work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let archiving = {
        let supervisor = Arc::clone(&supervisor);
        let leaf = scope::leaf(&member.handle).to_owned();
        tokio::spawn(async move {
            supervisor
                .archive_member(root, &leaf, "no longer needed")
                .await
        })
    };
    host.until("the turn is cancelled", || {
        host.cancels.lock().unwrap().contains(&member.session)
    })
    .await;
    host.script(
        member.session,
        Script {
            text: String::new(),
            finish: hya_bus::FinishReason::Cancelled,
        },
    );
    let receipt = archiving.await.unwrap().unwrap();
    assert_eq!(receipt.handle, member.handle);
    let state = team(&host, root);
    assert_eq!(
        state.archived[&member.handle].reason,
        ArchiveReason::ArchivedByParent
    );
    assert_eq!(state.members[0].status, MemberRunStatus::Cancelled);
    assert_eq!(
        state.members[0].summary,
        "archived by parent: no longer needed"
    );
    assert!(host.claim_of(member.session).is_none());
    let again = supervisor
        .archive_member(root, &member.handle, "")
        .await
        .unwrap_err();
    assert!(again.to_string().contains("already archived"), "{again}");
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn wait_returns_the_report_of_a_member_finishing_during_the_call() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    let waiting = {
        let supervisor = Arc::clone(&supervisor);
        tokio::spawn(async move {
            supervisor
                .wait_for_members(
                    root,
                    crate::wait::WaitSpec::parse(&json!({}), false).unwrap(),
                )
                .await
        })
    };
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    host.script(member.session, Script::answer("all done"));
    let (outcome, ack) = waiting.await.unwrap().unwrap();
    assert_eq!(outcome.woke_by, crate::wait::WaitWake::Members);
    assert_eq!(outcome.finished.len(), 1);
    assert_eq!(outcome.finished[0].report.as_deref(), Some("all done"));
    assert!(ack.is_none(), "without channels no mail is acknowledged");
    let (again, _) = supervisor
        .wait_for_members(
            root,
            crate::wait::WaitSpec::parse(&json!({}), false).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(again.woke_by, crate::wait::WaitWake::NothingToWaitFor);
    supervisor.stop(FinishCause::Shutdown).await;
}

/// Ported from `crates/hya-engine/tests/it/report_and_wait.rs`
/// (`wait_times_out_and_aborts_promptly_on_cancellation`).
#[tokio::test]
async fn wait_times_out_on_a_working_member_and_aborts_promptly_on_cancellation() {
    use crate::tool_context::Tool as _;
    use hya_bus::ToolError;

    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;

    let started_at = std::time::Instant::now();
    let (outcome, _) = supervisor
        .wait_for_members(
            root,
            crate::wait::WaitSpec {
                targets: Vec::new(),
                mode: crate::wait::WaitMode::All,
                timeout: std::time::Duration::from_millis(25),
                wake_on_mail: false,
            },
        )
        .await
        .unwrap();
    assert!(started_at.elapsed() >= std::time::Duration::from_millis(20));
    assert_eq!(outcome.woke_by, crate::wait::WaitWake::Timeout);
    assert_eq!(outcome.running[0].handle, member.handle);
    assert_eq!(
        outcome.running[0].state,
        crate::wait::WaitMemberState::Working
    );
    assert!(outcome.finished.is_empty());

    let cancel = tokio_util::sync::CancellationToken::new();
    let waiting = {
        let tool = crate::lifecycle::WaitTool::new(Arc::clone(&supervisor));
        let sdk = host.sdk.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let call = sdk.context();
            let mut ctx = crate::testkit::tool_context(&call, Some(root));
            ctx.cancel = cancel;
            tool.execute(&ctx, json!({ "timeout_secs": 30 })).await
        })
    };
    tokio::task::yield_now().await;
    cancel.cancel();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap(),
        Err(ToolError::Cancelled)
    ));
    supervisor.stop(FinishCause::Shutdown).await;
}

/// Ported from `crates/hya-engine/tests/it/report_and_wait.rs`
/// (`handoff_policy_deterministic_skips_summarizer_while_default_invokes_it`).
#[tokio::test]
async fn the_agents_handoff_policy_decides_whether_a_model_writes_the_handoff() {
    let host = FakeHost::new();
    host.model_handoff.lock().unwrap().insert("writer".into());
    let root = host.root("build");
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(&host) as Arc<dyn crate::runtime_types::HostRuntime>,
            SubagentLimits::default(),
            1500,
        )
        .await
        .unwrap();
    let writer = MemberSpec {
        agent: AgentName::new("writer"),
        subagent_type: "writer".into(),
        ..spec("write")
    };
    let members = supervisor
        .spawn_members(root, None, vec![writer, spec("look")])
        .await
        .unwrap();
    for member in &members {
        host.script(member.session, Script::answer("done"));
    }
    host.until("both members archive", || {
        let state = team(&host, root);
        members
            .iter()
            .all(|member| state.archived.contains_key(&member.handle))
    })
    .await;
    // Only the `model` agent's report asks the model for its handoff, under
    // the configured cap.
    let completes = host.completes.lock().unwrap().clone();
    assert_eq!(completes.len(), 1);
    assert_eq!(completes[0].max_tokens, Some(1500));
    let handoff = |session| TeamState::of(&host.fold(session)).unwrap().handoff.unwrap();
    let (written, deterministic) = (handoff(members[0].session), handoff(members[1].session));
    assert_eq!((written.doc.as_str(), written.degraded), ("HANDOFF", false));
    assert!(deterministic.degraded);
    // The handoff call is billed to the member it wrote for.
    let billed = |session| host.fold(session).session.usage.total().rounds;
    assert_eq!(
        (billed(members[0].session), billed(members[1].session)),
        (1, 0)
    );
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn client_turns_on_members_are_refused_and_stops_follow_the_user() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    let admit = |claim| NativeTurnAdmitInput {
        session: member.session,
        root,
        agent: None,
        actor_claim: claim,
    };
    assert!(matches!(
        hooks.turn_admit(admit(None)).await.unwrap(),
        NativeTurnAdmitOutcome::Refuse { .. }
    ));
    let claim = supervisor.member_claim(member.session);
    assert!(matches!(
        hooks.turn_admit(admit(claim)).await.unwrap(),
        NativeTurnAdmitOutcome::Admit
    ));

    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    assert!(
        hooks
            .turn_stop(NativeTurnStopInput {
                session: root,
                cause: FinishCause::UserCancel,
            })
            .await
            .unwrap(),
        "stopping a live member takes effect"
    );
    assert!(supervisor.member_stopped_by_user(member.session));
    assert_eq!(
        host.transient(
            crate::model::BUNDLE_ID,
            root,
            crate::contract::USER_STOPPED_KEY
        ),
        Some(json!([scope::ROOT_HANDLE, member.handle]))
    );
    hooks
        .message_user_before(crate::runtime_types::NativeMessageUserBeforeInput {
            session: root,
            text: "go on".into(),
        })
        .await
        .unwrap();
    assert!(!supervisor.member_stopped_by_user(member.session));
    host.script(member.session, Script::answer("done"));
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn closing_refuses_member_deletion_and_tears_down_the_root_team() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    let refused = hooks
        .session_close(NativeSessionCloseInput {
            session: member.session,
        })
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("cannot delete a team member session"),
        "{refused}"
    );
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let closing = {
        let hooks = Arc::new(hooks);
        let close = Arc::clone(&hooks);
        tokio::spawn(async move {
            close
                .session_close(NativeSessionCloseInput { session: root })
                .await
        })
    };
    host.until("the member's turn is cancelled", || {
        host.cancels.lock().unwrap().contains(&member.session)
    })
    .await;
    host.script(
        member.session,
        Script {
            text: String::new(),
            finish: hya_bus::FinishReason::Cancelled,
        },
    );
    closing.await.unwrap().unwrap();
    let state = team(&host, root);
    assert_eq!(
        state.archived[&member.handle].reason,
        ArchiveReason::RootTeardown
    );
    assert!(
        state
            .roster
            .keys()
            .all(|handle| handle == scope::ROOT_HANDLE)
    );
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn tool_visibility_hides_report_at_the_root_and_orchestration_at_the_cap() {
    let host = FakeHost::new();
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(supervisor);
    let candidates: Vec<String> = ["report", "task", "wait", "workflow", "read"]
        .map(str::to_owned)
        .to_vec();
    let at = |depth| ToolVisibilityInput {
        session: SessionId::new(),
        agent: None,
        candidate_tools: candidates.clone(),
        interactive: false,
        depth,
    };
    assert_eq!(
        hooks.tool_visibility(at(0)).await.unwrap(),
        ToolVisibilityOutcome::Hide {
            tools: vec!["report".into()]
        }
    );
    assert_eq!(
        hooks.tool_visibility(at(1)).await.unwrap(),
        ToolVisibilityOutcome::Preserve
    );
    assert_eq!(
        hooks
            .tool_visibility(at(crate::governor::MAX_SUBAGENT_DEPTH))
            .await
            .unwrap(),
        ToolVisibilityOutcome::Hide {
            tools: vec!["task".into(), "workflow".into()]
        }
    );
}

#[test]
fn stream_permits_use_no_bundle_hooks() {
    use hya_bus::{
        BundleAuthor,
        wire::{
            bundle::{HookMode, HookPoint},
            handshake::registration::Descriptor,
        },
    };
    let description = crate::MultiAgent::new().describe();
    let hooks = description
        .registrations
        .into_iter()
        .find_map(|row| match row.descriptor {
            Some(Descriptor::Hook(hook)) => Some(hook),
            _ => None,
        })
        .unwrap();
    assert!(
        hooks
            .interests
            .iter()
            .all(|row| row.point() != HookPoint::ModelStreamPermit)
    );
    assert!(
        hooks
            .interests
            .iter()
            .all(|row| row.point() != HookPoint::EventObserve || row.mode() == HookMode::Observe)
    );
}

#[tokio::test]
async fn restart_recovery_fences_aborts_and_starts_episodes_after_restore() {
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
    let previous = host.claim_of(member.session).unwrap();
    // The process dies mid-turn: forget the first supervisor without endings.
    std::mem::forget(first);
    host.restart();

    let second = Supervisor::new();
    second
        .start(
            Arc::clone(&host) as Arc<dyn crate::runtime_types::HostRuntime>,
            SubagentLimits::default(),
            crate::DEFAULT_HANDOFF_MAX_TOKENS,
        )
        .await
        .unwrap();
    let claim = host.claim_of(member.session).unwrap();
    assert_eq!(
        claim.epoch,
        previous.epoch + 1,
        "recovery takes the claim over"
    );
    let state = team(&host, root);
    assert_eq!(
        state.roster[&member.handle].current_task.as_deref(),
        Some(crate::store::RECOVERY_REASON)
    );
    assert!(state.roster[&member.handle].resident_work.is_none());
    assert_eq!(
        second.episode_count(),
        0,
        "episodes wait for runtime.restored"
    );
    let hooks = MultiAgentHooks::new(Arc::clone(&second));
    hooks.runtime_restored().await.unwrap();
    assert_eq!(second.episode_count(), 1);
    second.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn restore_text_names_members_the_shutdown_interrupted() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let restore = || NativeSessionRestoreInput { session: root };
    assert_eq!(hooks.session_restore(restore()).await.unwrap(), None);
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let message = hya_bus::MessageId::new();
    for event in [
        Event::MessageStarted {
            session: member.session,
            message,
            role: Role::Assistant,
            agent: None,
            model: None,
        },
        Event::MessageFinished {
            session: member.session,
            message,
            role: Role::Assistant,
            finish: hya_bus::FinishReason::Cancelled,
            tokens: None,
            cause: Some(FinishCause::Shutdown),
        },
    ] {
        host.push(member.session, event);
    }
    assert_eq!(
        hooks.session_restore(restore()).await.unwrap(),
        Some(format!(
            "Interrupted subagents: {}. Their recovery is managed by the supervisor.",
            member.handle
        ))
    );
    host.script(member.session, Script::answer("done"));
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn headless_runs_hold_the_root_and_list_live_subagents() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let phase = |phase| NativeHeadlessRunInput {
        session: root,
        phase,
    };
    // The session-wide run and the lead run nest on one session; the lead
    // run's end leaves the session-wide hold.
    for _ in 0..2 {
        hooks
            .headless_run(phase(HeadlessRunPhase::Start), false)
            .await
            .unwrap();
    }
    hooks
        .headless_run(phase(HeadlessRunPhase::End), false)
        .await
        .unwrap();
    assert!(supervisor.root_driver_active(root));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    let line = hooks
        .headless_run(
            phase(HeadlessRunPhase::TurnEnded {
                finish: hya_bus::FinishReason::Stop,
            }),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(
        line.starts_with("Subagents you started are still live"),
        "{line}"
    );
    assert!(line.contains(&member.handle), "{line}");
    hooks
        .headless_run(phase(HeadlessRunPhase::End), false)
        .await
        .unwrap();
    assert!(!supervisor.root_driver_active(root));
    host.script(member.session, Script::answer("done"));
    supervisor.stop(FinishCause::Shutdown).await;
}

#[test]
fn the_leader_failed_notice_caps_the_error() {
    let notice = leader_failed_notice(&"x".repeat(500));
    assert!(notice.starts_with("LEADER FAILED"));
    assert!(notice.contains(&format!("({}…)", "x".repeat(400))));
}

#[tokio::test]
async fn with_channels_the_directive_is_mailed_by_the_parent() {
    let host = FakeHost::new();
    host.channels.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("look")])
        .await
        .unwrap()[0]
        .clone();
    // The directive is decided for the registration's own batch, with the
    // new member counted live.
    let calls = host.api_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].bundle, crate::model::CHANNELS_BUNDLE_ID);
    assert_eq!(calls[0].path, crate::contract::SEND_PREPARE_PATH);
    assert_eq!(calls[0].session, Some(root));
    assert_eq!(
        calls[0].body["mails"],
        json!([{ "to": member.handle, "kind": "message", "body": "look" }])
    );
    assert_eq!(calls[0].body["pending"][0]["handle"], json!(member.handle));
    assert_eq!(
        calls[0].body["pending"][0]["session"],
        json!(member.session)
    );
    assert!(
        host.turns
            .lock()
            .unwrap()
            .iter()
            .all(|turn| turn.session != member.session),
        "the mail, not the spawn, wakes the member"
    );
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn a_team_formed_inside_the_leads_turn_waits_for_that_turn() {
    let host = FakeHost::new();
    let root = host.root("build");
    let supervisor = started(&host).await;
    host.running.lock().unwrap().insert(root);
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    assert!(
        supervisor.turn_active(root),
        "the lead's own turn holds quiescence"
    );
    host.until("the member archives", || {
        team(&host, root).archived.contains_key(&member.handle)
    })
    .await;
    assert!(
        host.turns
            .lock()
            .unwrap()
            .iter()
            .all(|turn| turn.session != root),
        "no synthesis turn starts while the lead's turn runs"
    );
    host.running.lock().unwrap().remove(&root);
    host.until("the synthesis turn after the lead's turn", || {
        host.turns
            .lock()
            .unwrap()
            .iter()
            .any(|turn| turn.session == root)
    })
    .await;
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn task_gives_its_members_the_calling_turns_guidance() {
    use crate::tool_context::Tool as _;

    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let child = supervisor
        .spawn_members(
            root,
            None,
            vec![MemberSpec {
                guidance: Some("stay in src/".to_owned()),
                ..spec("work")
            }],
        )
        .await
        .unwrap()[0]
        .clone();
    crate::testkit::allow_task(&host.sdk);
    let call = host.sdk.context();
    let mut ctx = crate::testkit::tool_context(&call, Some(child.session));
    ctx.roster.push(crate::tool_context::AgentDef {
        name: "hya-task".into(),
        ..Default::default()
    });
    ctx.guidance = Some("stay in src/".into());
    crate::spawn::TaskTool::new(Arc::clone(&supervisor))
        .execute(
            &ctx,
            json!({ "description": "dig", "prompt": "dig deeper", "subagent_type": "hya-task" }),
        )
        .await
        .unwrap();
    let grandchild = team(&host, child.session).members[0].child.unwrap();
    host.until("the grandchild's turn runs", || {
        host.running.lock().unwrap().contains(&grandchild)
    })
    .await;
    let guidance = |session| {
        host.turns
            .lock()
            .unwrap()
            .iter()
            .find(|turn| turn.session == session)
            .and_then(|turn| turn.guidance.clone())
    };
    assert_eq!(guidance(child.session).as_deref(), Some("stay in src/"));
    assert_eq!(guidance(grandchild).as_deref(), Some("stay in src/"));
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test(start_paused = true)]
async fn stop_returns_at_the_drain_deadline_when_a_turn_never_ends() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    host.ignore_cancel.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let started_at = tokio::time::Instant::now();
    supervisor.stop(FinishCause::Shutdown).await;
    assert!(started_at.elapsed() < std::time::Duration::from_secs(11));
    assert!(
        host.claim_of(member.session).is_some(),
        "the unfinished episode keeps its claim for recovery"
    );
}

/// The service stops members with the host's drain cause: after a failed
/// headless lead their rows read that, not a plain shutdown.
#[tokio::test]
async fn the_service_stop_ends_members_with_the_drain_cause() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    // A length-cut answer delivers nothing: the member stays live and idle.
    host.script(
        member.session,
        Script {
            text: "still working".into(),
            finish: hya_bus::FinishReason::Length,
        },
    );
    host.until("the member is idle", || {
        team(&host, root)
            .roster
            .get(&member.handle)
            .is_some_and(|entry| entry.status == crate::model::RosterStatus::Idle)
    })
    .await;
    *host.drain.lock().unwrap() = Some(FinishCause::LeaderFailed);
    crate::SupervisorService::new(Arc::clone(&supervisor))
        .stop()
        .await
        .unwrap();
    let team = team(&host, root);
    assert_eq!(
        team.archived[&member.handle].reason,
        ArchiveReason::Shutdown
    );
    assert_eq!(team.members[0].summary, "stopped: the team lead failed");
}

/// A wake's own text passing `message.user.before` is not the user acting:
/// a member the user stopped stays stopped.
#[tokio::test]
async fn a_wake_through_the_message_hooks_does_not_resume_a_user_stop() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    assert!(!supervisor.stop_for_user(root).await.is_empty());
    let input = || crate::runtime_types::NativeMessageUserBeforeInput {
        session: root,
        text: "wake".into(),
    };
    {
        let _wake = supervisor.hook_wake(root);
        hooks.message_user_before(input()).await.unwrap();
    }
    assert!(supervisor.member_stopped_by_user(member.session));
    hooks.message_user_before(input()).await.unwrap();
    assert!(!supervisor.member_stopped_by_user(member.session));
    host.script(member.session, Script::answer("done"));
    supervisor.stop(FinishCause::Shutdown).await;
}

/// A caller that stops waiting mid-admission (a cancelled `task` call) does
/// not abort it: the member is registered, holds its fence and runs.
#[tokio::test]
async fn a_dropped_spawn_call_still_completes_its_admission() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    host.hold_claims.store(true, Ordering::SeqCst);
    {
        let spawn = supervisor.spawn_members(root, None, vec![spec("work")]);
        tokio::pin!(spawn);
        tokio::select! {
            biased;
            _ = &mut spawn => panic!("the admission passed the held claim"),
            () = host.until("the admission waits for its fence", || {
                host.held_claims.load(Ordering::SeqCst) > 0
            }) => {}
        }
    }
    host.hold_claims.store(false, Ordering::SeqCst);
    host.claims_released.notify_waiters();
    host.until("the member is registered", || {
        team(&host, root)
            .roster
            .values()
            .any(|entry| entry.session != root)
    })
    .await;
    let member = team(&host, root)
        .roster
        .values()
        .find(|entry| entry.session != root)
        .unwrap()
        .session;
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member)
    })
    .await;
    assert!(
        host.claim_of(member).is_some(),
        "the member holds its fence"
    );
    host.script(member, Script::answer("done"));
    supervisor.stop(FinishCause::Shutdown).await;
}

/// The `wait` acknowledgement follows the call, not the tool's name, and a
/// failed result drops it instead of keeping it.
#[tokio::test]
async fn a_wait_ack_follows_its_call_under_any_name_and_an_error_drops_it() {
    use hya_bus::ToolCallId;
    let host = FakeHost::new();
    let root = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let token = host.sdk.begin();
    let stage = host.sdk.scoped_context(token, 0, 0);
    let ack = || crate::supervisor::WaitAck {
        root,
        handle: scope::ROOT_HANDLE.to_owned(),
        through: 3,
        mark: 0,
        incoming: true,
    };

    let call = ToolCallId::new();
    let failed = ToolCallId::new();
    supervisor.stage_wait_ack(root, call, ack());
    supervisor.stage_wait_ack(root, failed, ack());
    hooks
        .stage_wait_ack(&stage, root, ToolCallId::new(), token, true)
        .await
        .unwrap();
    assert!(
        host.sdk.finish(token, true).unwrap().is_empty(),
        "another call's result"
    );

    let token = host.sdk.begin();
    let stage = host.sdk.scoped_context(token, 0, 0);
    hooks
        .stage_wait_ack(&stage, root, call, token, true)
        .await
        .unwrap();
    let committed = host.sdk.finish(token, true).unwrap();
    assert!(matches!(&committed[..], [hya_bus::Envelope {
        event: Event::Extension { session, payload, .. }, ..
    }] if *session == root && *payload == json!({ "handle": "main", "through": 3 })));

    let token = host.sdk.begin();
    let stage = host.sdk.scoped_context(token, 0, 0);
    hooks
        .stage_wait_ack(&stage, root, failed, token, false)
        .await
        .unwrap();
    assert!(supervisor.take_wait_ack(root, failed).is_none());
    assert!(host.sdk.finish(token, true).unwrap().is_empty());
    supervisor.stop(FinishCause::Shutdown).await;
}

/// Deleting a team root whose member turn never unwinds is refused at the
/// drain deadline instead of waiting forever; nothing is torn down then.
#[tokio::test(start_paused = true)]
async fn root_deletion_is_refused_at_the_drain_deadline_when_a_turn_never_ends() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    host.ignore_cancel.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let member = supervisor
        .spawn_members(root, None, vec![spec("work")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the member's turn runs", || {
        host.running.lock().unwrap().contains(&member.session)
    })
    .await;
    let started_at = tokio::time::Instant::now();
    let refused = hooks
        .session_close(NativeSessionCloseInput { session: root })
        .await
        .unwrap_err();
    assert!(started_at.elapsed() < std::time::Duration::from_secs(6));
    assert!(
        refused
            .to_string()
            .contains("timed out waiting for resident endings"),
        "{refused}"
    );
    assert!(team(&host, root).roster.contains_key(&member.handle));
    assert!(host.claim_of(member.session).is_some());
    supervisor.stop(FinishCause::Shutdown).await;
}

/// The `background_work` values published on `root`, after the `false` a
/// new team may publish before its first work.
fn wake_signal(host: &FakeHost, root: SessionId) -> Vec<Option<serde_json::Value>> {
    let mut writes = host.transient_history(
        crate::model::BUNDLE_ID,
        root,
        crate::supervisor::BACKGROUND_WORK_KEY,
    );
    if writes.first() == Some(&Some(json!(false))) {
        writes.remove(0);
    }
    writes
}

#[tokio::test]
async fn the_wake_signal_holds_from_a_spawn_until_the_leads_wake_up_turn_ends() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("look around")])
        .await
        .unwrap()[0]
        .clone();
    host.until("the team signals pending work", || {
        wake_signal(&host, root).last() == Some(&Some(json!(true)))
    })
    .await;
    host.script(member.session, Script::answer("found it"));
    host.until("the lead's wake-up turn runs", || {
        host.running.lock().unwrap().contains(&root)
    })
    .await;
    // Nothing between the member's end and the lead's wake-up told the
    // host that the team was done.
    assert_eq!(wake_signal(&host, root), vec![Some(json!(true))]);
    host.script(root, Script::answer("synthesized"));
    host.until("the team signals no pending work", || {
        wake_signal(&host, root).last() == Some(&Some(json!(false)))
    })
    .await;
    assert_eq!(
        wake_signal(&host, root),
        vec![Some(json!(true)), Some(json!(false))]
    );
    supervisor.stop(FinishCause::Shutdown).await;
    assert_eq!(
        wake_signal(&host, root).last(),
        Some(&None),
        "a stopped supervisor withdraws its signal"
    );
}

#[tokio::test]
async fn the_leads_own_turn_holds_the_signal_only_while_it_holds_back_work() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    // The lead spawns from its own turn (a `task` call).
    host.running.lock().unwrap().insert(root);
    let supervisor = started(&host).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("look around")])
        .await
        .unwrap()[0]
        .clone();
    host.script(member.session, Script::answer("found it"));
    host.until("the member archives", || {
        team(&host, root).archived.contains_key(&member.handle)
    })
    .await;
    // The member is done, but the lead's turn holds back the report
    // delivery that its end fires: the wake is still pending.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(wake_signal(&host, root), vec![Some(json!(true))]);
    host.running.lock().unwrap().remove(&root);
    host.until("the synthesis turn runs", || {
        host.turns
            .lock()
            .unwrap()
            .iter()
            .any(|turn| turn.session == root)
    })
    .await;
    assert_eq!(wake_signal(&host, root).last(), Some(&Some(json!(true))));
    host.script(root, Script::answer("synthesized"));
    host.until("the team signals no pending work", || {
        wake_signal(&host, root).last() == Some(&Some(json!(false)))
    })
    .await;

    // A later lead turn with nothing new to synthesize keeps the signal
    // `false`: a prompt over an idle team waits for nothing.
    let hooks = MultiAgentHooks::new(Arc::clone(&supervisor));
    let writes = wake_signal(&host, root).len();
    host.running.lock().unwrap().insert(root);
    hooks
        .turn_admit(NativeTurnAdmitInput {
            session: root,
            root,
            agent: None,
            actor_claim: None,
        })
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    host.running.lock().unwrap().remove(&root);
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(wake_signal(&host, root).len(), writes);
    assert_eq!(wake_signal(&host, root).last(), Some(&Some(json!(false))));
    supervisor.stop(FinishCause::Shutdown).await;
}

#[tokio::test]
async fn a_synthesis_held_back_by_the_leads_turn_is_a_pending_wake() {
    let host = FakeHost::new();
    let root = host.root("build");
    let supervisor = started(&host).await;
    host.running.lock().unwrap().insert(root);
    let team = supervisor.team_for(root);
    supervisor.watch_foreign_turn(root);
    {
        let mut state = team.lock();
        state.last_synth_work_seq = state.work_seq;
    }
    assert!(
        !team.wake.load(Ordering::Acquire),
        "nothing new to synthesize"
    );
    // New work that already finished during the lead's turn: its end owes
    // the lead a synthesis turn.
    team.lock().work_seq += 1;
    assert!(team.wake.load(Ordering::Acquire));
    host.running.lock().unwrap().remove(&root);
    host.until("the synthesis turn runs and ends", || {
        host.turns
            .lock()
            .unwrap()
            .iter()
            .any(|turn| turn.session == root)
            && !team.wake.load(Ordering::Acquire)
    })
    .await;
    host.until("the signal is published", || {
        wake_signal(&host, root).last() == Some(&Some(json!(false)))
    })
    .await;
    assert_eq!(
        wake_signal(&host, root),
        vec![Some(json!(true)), Some(json!(false))]
    );
    drop(team);
    supervisor.stop(FinishCause::Shutdown).await;
}
