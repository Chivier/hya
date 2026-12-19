//! Mail routing behaviour the deleted core actor tests pinned, on the
//! supervisor over the in-memory host (CHR-43).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::runtime_types::{
    AppendBatch, AppendedBatch, HostBundleStorage, HostCatalogReader, HostError, HostEventBus,
    HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner,
    SessionListFilter, SessionSummaryMeta,
};
use async_trait::async_trait;
use hya_bus::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishCause, ModelRef, OwnerRunId,
    Projection, Role, SessionId,
};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::governor::SubagentLimits;
use crate::model::{BUNDLE_ID, CHANNELS_BUNDLE_ID, TeamState};
use crate::supervisor::{MemberSpec, Supervisor};
use crate::testkit::{FakeHost, Script};

async fn started(host: Arc<dyn HostRuntime>) -> Arc<Supervisor> {
    let supervisor = Supervisor::new();
    supervisor
        .start(
            host,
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

fn channels_event(root: SessionId, kind: &str, payload: Value) -> Event {
    Event::Extension {
        session: root,
        bundle: CHANNELS_BUNDLE_ID.to_owned(),
        kind: kind.to_owned(),
        payload,
    }
}

fn mail(root: SessionId, from: &str, to: Value, body: &str) -> Event {
    channels_event(
        root,
        "mail_sent",
        json!({ "from": from, "to": to, "kind": "message", "body": body }),
    )
}

fn user_texts(host: &FakeHost, session: SessionId) -> Vec<String> {
    host.fold(session)
        .session
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            hya_bus::PartProjection::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// A member's own post on its DM owes it no turn, live or caught up after a
/// bus lag (where it is acknowledged without a turn); mail from its parent
/// does, and the wake carries only that mail.
/// (`resident_mail_live_and_catch_up_deliver_only_incoming_work`.)
#[tokio::test]
async fn live_and_caught_up_mail_wake_a_member_only_for_incoming_work() {
    for catch_up in [false, true] {
        let host = FakeHost::new();
        host.hold_turns.store(true, Ordering::SeqCst);
        let root = host.root("build");
        let supervisor = started(Arc::clone(&host) as Arc<dyn HostRuntime>).await;
        let member = supervisor
            .spawn_members(root, None, vec![spec("look")])
            .await
            .unwrap()[0]
            .clone();
        host.until("the member's first turn runs", || {
            host.running.lock().unwrap().contains(&member.session)
        })
        .await;
        let dm = "DM-gapmail1";
        host.push(
            root,
            channels_event(
                root,
                "channel_created",
                json!({ "channel": dm, "kind": "dm", "members": ["main", member.handle] }),
            ),
        );
        let team = supervisor.team(root).unwrap();
        let to = json!({ "kind": "channel", "id": dm });
        for (count, (from, body, owed)) in [
            (member.handle.as_str(), "own mailbox post", false),
            ("main", "incoming mailbox work", true),
        ]
        .into_iter()
        .enumerate()
        {
            host.push(root, mail(root, from, to.clone(), body));
            if catch_up {
                // Overrun the supervisor's bus subscription (the test
                // runtime runs nothing until the next await): it catches up
                // from the store instead of routing the mail.
                let other = SessionId::new();
                for _ in 0..1_100 {
                    host.push(
                        other,
                        Event::SessionTitled {
                            session: other,
                            title: "filler".to_owned(),
                        },
                    );
                }
            }
            let handled = || {
                let mark = host
                    .transient(BUNDLE_ID, root, crate::contract::MAIL_MARK_KEY)
                    .and_then(|mark| mark.as_u64());
                let cursor = TeamState::of(&host.fold(root))
                    .unwrap()
                    .cursor(&member.handle);
                let pending = team.lock().slots[&member.session].pending;
                pending == owed
                    && (owed
                        || if catch_up {
                            cursor > count as u64
                        } else {
                            mark > Some(count as u64)
                        })
            };
            host.until(&format!("`{body}` is handled"), handled).await;
        }
        host.script(member.session, Script::answer("looked"));
        host.script(member.session, Script::answer("worked"));
        host.until("the member wakes for the incoming mail", || {
            user_texts(&host, member.session).len() == 2
        })
        .await;
        let wake = user_texts(&host, member.session).pop().unwrap();
        assert!(
            wake.contains("[mail from main] incoming mailbox work")
                && !wake.contains("own mailbox post"),
            "catch_up {catch_up}: {wake}"
        );
        supervisor.stop(FinishCause::Shutdown).await;
    }
}

/// The in-memory host whose projection reads of one session wait while it
/// is held.
struct HeldReads {
    inner: Arc<FakeHost>,
    held: watch::Sender<Option<SessionId>>,
}

#[async_trait]
impl HostSessionStore for HeldReads {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        self.inner.session_exists(session).await
    }

    async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.inner.read_events(session, after_seq, limit).await
    }

    async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        self.inner.append_events(session, claim, events).await
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        self.inner
            .append_extension_event(session, bundle, kind, payload, claim)
            .await
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        let mut held = self.held.subscribe();
        if *held.borrow() == Some(session) {
            held.wait_for(|held| *held != Some(session)).await.unwrap();
        }
        self.inner.read_projection(session).await
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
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
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        self.inner.session_metadata(session).await
    }

    async fn list_sessions(
        &self,
        filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        self.inner.list_sessions(filter).await
    }

    async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError> {
        self.inner.runtime_owner_id().await
    }

    async fn stage_extension_event(
        &self,
        during: SessionId,
        target: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), HostError> {
        self.inner
            .stage_extension_event(during, target, bundle, kind, payload, on_commit)
            .await
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        self.inner.append_batch(batch).await
    }
}

impl HostRuntime for HeldReads {
    fn session_store(&self) -> &dyn HostSessionStore {
        self
    }
    fn bundle_storage(&self) -> &dyn HostBundleStorage {
        self.inner.bundle_storage()
    }
    fn turn_runner(&self) -> &dyn HostTurnRunner {
        self.inner.turn_runner()
    }
    fn model_caller(&self) -> &dyn HostModelCaller {
        self.inner.model_caller()
    }
    fn event_bus(&self) -> &dyn HostEventBus {
        self.inner.event_bus()
    }
    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self.inner.catalog_reader()
    }
    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self.inner.extension_registry()
    }
}

/// Mail one team is slow to route (its store read waits) holds back only
/// that team: another team's mail is routed meanwhile, and the slow team's
/// queued mail is routed in order once its read returns.
/// (`slow_team_mail_does_not_block_another_root_and_queue_drops_payloads`;
/// the team queue carries no payloads by construction, `TeamEvent::Mail`.)
#[tokio::test]
async fn a_team_slow_to_route_mail_does_not_hold_back_another_team() {
    let host = FakeHost::new();
    host.hold_turns.store(true, Ordering::SeqCst);
    let reads = Arc::new(HeldReads {
        inner: Arc::clone(&host),
        held: watch::channel(None).0,
    });
    let (slow, other) = (host.root("build"), host.root("build"));
    let supervisor = started(Arc::clone(&reads) as Arc<dyn HostRuntime>).await;
    for root in [slow, other] {
        let member = supervisor
            .spawn_members(root, None, vec![spec("look")])
            .await
            .unwrap()[0]
            .clone();
        host.until("the member's turn runs", || {
            host.running.lock().unwrap().contains(&member.session)
        })
        .await;
    }
    let mark = |root| {
        host.transient(BUNDLE_ID, root, crate::contract::MAIL_MARK_KEY)
            .and_then(|mark| mark.as_u64())
            .unwrap()
    };
    let (slow_mark, other_mark) = (mark(slow), mark(other));
    let notice = |root| {
        mail(
            root,
            crate::model::scope::HARNESS_HANDLE,
            json!({ "kind": "handle", "id": "main" }),
            "q",
        )
    };
    reads.held.send_replace(Some(slow));
    host.push(slow, notice(slow));
    host.push(slow, notice(slow));
    host.push(other, notice(other));
    let slow_team = supervisor.team(slow).unwrap();
    host.until("the other team routes its mail", || {
        mark(other) == other_mark + 1
    })
    .await;
    host.until("the slow team takes its first mail", || {
        slow_team.lock().messages_used == 1
    })
    .await;
    // Its second mail waits in its own queue behind the held read.
    assert_eq!(mark(slow), slow_mark);
    assert_eq!(slow_team.lock().messages_used, 1);

    reads.held.send_replace(None);
    host.until("the slow team routes both mails", || {
        mark(slow) == slow_mark + 2
    })
    .await;
    assert_eq!(slow_team.lock().messages_used, 2);
    supervisor.stop(FinishCause::Shutdown).await;
}

/// Gap 14 (row 32, `steer_notice_multibyte_channel_id_harness_notice_and_bus_lag_resync`):
/// On a capacity-4 event bus flooded with 32 heartbeats, the supervisor's
/// `RecvError::Lagged` handler resynchronizes from durable storage, wakes the
/// target with `"LAGGED_MAIL_BODY"`, and advances its inbox cursor cleanly.
#[tokio::test]
async fn bus_lag_resync_on_capacity_four_bus_with_32_heartbeats_recovers_body_and_cursor() {
    use hya_bus::FinishReason;
    let host = FakeHost::with_bus_capacity(4);
    host.hold_turns.store(true, Ordering::SeqCst);
    let root = host.root("build");
    let supervisor = started(Arc::clone(&host) as Arc<dyn HostRuntime>).await;
    let member = supervisor
        .spawn_members(root, None, vec![spec("initial")])
        .await
        .unwrap()[0]
        .clone();
    // Settle the initial turn so the member is idle and waiting for mail.
    host.script(
        member.session,
        Script {
            text: "initial idle".into(),
            finish: FinishReason::Length,
        },
    );
    host.until("member idle after initial turn", || {
        TeamState::of(&host.fold(root))
            .unwrap()
            .roster
            .get(&member.handle)
            .is_some_and(|e| e.status == crate::model::RosterStatus::Idle)
    })
    .await;

    // Create the DM channel and deliver real mail from member -> main, then
    // immediately publish 32 heartbeat envelopes on the capacity-4 bus so the
    // supervisor receiver lags past the mail envelope and MUST resync from
    // durable storage.
    let dm = "DM-lag12345";
    host.push(
        root,
        Event::Extension {
            session: root,
            bundle: CHANNELS_BUNDLE_ID.to_owned(),
            kind: "channel_created".to_owned(),
            payload: json!({
                "channel": dm,
                "kind": "dm",
                "unit": null,
                "members": ["main", member.handle],
            }),
        },
    );
    host.push(
        root,
        mail(
            root,
            &member.handle,
            json!({ "kind": "channel", "id": dm }),
            "LAGGED_MAIL_BODY",
        ),
    );
    for tick in 1..=32_u64 {
        host.publish(hya_bus::Envelope {
            seq: hya_bus::EventSeq(0),
            ts_millis: 0,
            event: crate::model::Fact::AgentHeartbeat(crate::model::AgentHeartbeat {
                handle: "main".to_owned(),
                heartbeat_ms: tick,
            })
            .into_event(root),
        });
    }

    // Allow the lead's wake turn to finish once bus-lag resync triggers it.
    host.script(root, Script::answer("handled lagged mail"));
    host.until("lead receives LAGGED_MAIL_BODY and advances cursor", || {
        let proj = host.fold(root);
        let has_body = proj.session.messages.iter().any(|m| {
            m.role == hya_bus::Role::User && m.parts.iter().any(|p| {
                matches!(
                    p,
                    hya_bus::PartProjection::Text { text, .. } if text.contains("LAGGED_MAIL_BODY")
                )
            })
        });
        let cursor = TeamState::of(&proj).unwrap().cursor("main");
        has_body && cursor >= 1
    })
    .await;
    let final_proj = host.fold(root);
    assert!(
        final_proj.session.messages.iter().any(|m| {
            m.role == hya_bus::Role::User && m.parts.iter().any(|p| {
                matches!(
                    p,
                    hya_bus::PartProjection::Text { text, .. } if text.contains("LAGGED_MAIL_BODY")
                )
            })
        }),
        "recovered lead prompt must carry LAGGED_MAIL_BODY"
    );
    assert_eq!(
        TeamState::of(&final_proj).unwrap().cursor("main"),
        1,
        "lead inbox cursor must advance to 1 after bus-lag resync"
    );
    supervisor.stop(FinishCause::Shutdown).await;
}
