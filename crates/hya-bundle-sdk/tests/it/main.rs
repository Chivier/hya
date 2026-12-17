//! SDK behavior shared by migrated bundle unit suites.
#![allow(clippy::unwrap_used)]
mod bus;

use std::sync::{Arc, Mutex};

use hya_bundle_sdk::conduit::*;
use hya_bundle_sdk::conversion::{decode_body, decode_envelope, encode_envelope, json};
use hya_bundle_sdk::dispatch::{bundle::reducer as reducer_contract, host::*};
use hya_bundle_sdk::reducer::{Fold, Reducer, Reducers};
use hya_bundle_sdk::status::*;
use hya_bundle_sdk::test_host::{PeerReply, TestHost};
use hya_bundle_sdk::wire::{self as w, bundle as b, host as h};
use hya_bundle_sdk::{CallError, Envelope, Event, EventSeq, Packet, SessionId};
use serde_json::{Value, json as value};

#[test]
fn revert_module_and_root_share_one_projection_type() {
    let message = hya_bundle_sdk::MessageId::new();
    let state: hya_bundle_sdk::RevertProjection = hya_bundle_sdk::revert::RevertProjection {
        message,
        hidden: Vec::new(),
        files: Vec::new(),
    };
    let json = serde_json::to_value(&state).unwrap();
    let restored: hya_bundle_sdk::revert::RevertProjection = serde_json::from_value(json).unwrap();
    assert_eq!(restored, state);
}

fn event(session: SessionId, bundle: &str, amount: u64) -> Event {
    Event::Extension {
        session,
        bundle: bundle.into(),
        kind: "incremented".into(),
        payload: value!({ "amount": amount }),
    }
}

async fn stage(host: &TestHost, token: u64, session: SessionId, receipt: u64) {
    let call = host.scoped_context(token, 0, 0);
    let mut request = Packet::new(h::StageExtensionEventRequest {
        staging_token: token,
        target_session: session.to_string(),
        bundle: "example/test".into(),
        kind: "incremented".into(),
        receipt_id: Some(receipt),
        ..Default::default()
    });
    request.message.payload = Some(json(&mut request, &value!({"amount":1})).unwrap());
    call.host()
        .call(session_store::STAGE_EXTENSION_EVENT, request)
        .await
        .unwrap();
}

#[tokio::test]
async fn staged_receipts_fire_in_order_after_commit_and_never_on_abort() {
    let receipts = Arc::new(Mutex::new(Vec::new()));
    let mut host = TestHost::new("example/test");
    let session = SessionId::new();
    host.observe_commits({
        let receipts = Arc::clone(&receipts);
        move |host, notice| {
            assert_eq!(host.events(session).len(), 2);
            receipts.lock().unwrap().push(notice.receipt_id);
        }
    });
    host.seed(session, vec![]);
    let token = host.begin();
    stage(&host, token, session, 11).await;
    stage(&host, token, session, 12).await;
    assert!(host.events(session).is_empty());
    assert!(receipts.lock().unwrap().is_empty());
    host.advance(7);
    let committed = host.finish(token, true).unwrap();
    assert_eq!(
        committed
            .iter()
            .map(|row| (row.seq.0, row.ts_millis))
            .collect::<Vec<_>>(),
        [(1, 7), (2, 7)]
    );
    assert_eq!(*receipts.lock().unwrap(), [11, 12]);

    let token = host.begin();
    stage(&host, token, session, 13).await;
    assert!(host.finish(token, false).unwrap().is_empty());
    assert_eq!(host.events(session), committed);
    assert_eq!(*receipts.lock().unwrap(), [11, 12]);
}

#[tokio::test]
async fn peer_capability_is_exact_and_spent_on_a_validated_attempt() {
    let host = TestHost::new("example/test");
    let session = SessionId::new();
    host.seed(session, vec![]);
    host.peer(
        "example/peer",
        w::HttpMethod::Post,
        "/offer",
        PeerReply {
            status: 200,
            body: value!({}),
            offers: vec![event(session, "example/peer", 1)],
        },
    );
    let call = host.context();
    let reply = call
        .host()
        .call(
            extension_registry::INVOKE_BUNDLE_API,
            Packet::new(w::BundleApiCall {
                bundle: "example/peer".into(),
                method: w::HttpMethod::Post as i32,
                path: "/offer".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let prepared = reply.message.prepared_events[0].clone();
    let request = |amount, seq| {
        let mut request = Packet::new(h::AppendBatchRequest {
            expect: vec![h::ExpectedSequence {
                session: session.to_string(),
                seq,
            }],
            ..Default::default()
        });
        let encoded = hya_bundle_sdk::conversion::encode_event(
            &mut request,
            &event(session, "example/peer", amount),
        )
        .unwrap();
        request.message.events.push(h::EventWrite {
            session: session.to_string(),
            event: Some(encoded),
            capability: prepared.capability,
        });
        request
    };
    for (amount, seq, status) in [
        (2, 0, STATUS_PERMISSION_DENIED),
        (1, 9, STATUS_ABORTED),
        (1, 0, STATUS_PERMISSION_DENIED),
    ] {
        assert_eq!(
            call.host()
                .call(session_store::APPEND_BATCH, request(amount, seq))
                .await
                .unwrap_err()
                .code,
            status
        );
    }
    assert!(host.events(session).is_empty());
}

#[tokio::test]
async fn scripted_conduit_and_service_lifecycle_under_logical_time() {
    let host = TestHost::new("example/test");
    let conduit = host
        .open_conduit(ConduitConfig {
            direction: HOST_TO_BUNDLE,
            delivery_class: DELIVERY_LOSSLESS_ORDERED,
            record_kind: CONDUIT_RECORD_DATA,
            session_byte_cap: 4096,
            global_byte_cap: 8192,
            session_record_cap: 1,
            global_record_cap: 2,
        })
        .unwrap();
    host.script(
        event_bus::SUBSCRIBE,
        Ok(Packet::new(h::SubscribeResponse {
            conduit: Some(w::ConduitRef {
                id: conduit.id(),
                conduit_cap: 4096,
                max_record_bytes: 4000,
            }),
        })),
    )
    .unwrap();
    let ctx = host.context();
    let reply = ctx
        .host()
        .call(event_bus::SUBSCRIBE, Packet::default())
        .await
        .unwrap();
    let conduit = ctx.conduit(reply.message.conduit.unwrap().id).unwrap();
    let mut records = ConduitBatch::from([1, 2].map(|seq| ConduitRecord {
        kind: CONDUIT_RECORD_DATA,
        session_id: 1,
        seq,
        ..Default::default()
    }));
    let send = async { host.send_stream(conduit.id(), &mut records).await.unwrap() };
    let receive = async {
        for seq in 1..=2 {
            assert_eq!(conduit.read(0, 2).await.unwrap()[0].seq, seq);
        }
    };
    let (sent, ()) = tokio::join!(send, receive);
    assert_eq!(sent.consumed, 2);
    host.script(model_caller::COMPLETE, Err(STATUS_UNAVAILABLE.into()))
        .unwrap();
    assert_eq!(
        ctx.host()
            .call(model_caller::COMPLETE, Packet::default())
            .await
            .unwrap_err()
            .code,
        STATUS_UNAVAILABLE
    );

    let started = Arc::new(tokio::sync::Notify::new());
    let stopped = Arc::new(tokio::sync::Notify::new());
    let worker = ctx
        .spawn_service({
            let (host, started, stopped) = (host.clone(), started.clone(), stopped.clone());
            move |scope| {
                Box::pin(async move {
                    assert_eq!(scope.deadline_mono_ns(), 0);
                    started.notify_one();
                    scope.cancellation().cancelled().await;
                    host.sleep_until(10).await;
                    stopped.notify_one();
                    Ok(())
                })
            }
        })
        .unwrap();
    started.notified().await;
    assert!(!worker.is_finished());
    let stop = worker.stop();
    let advance = async {
        host.advance(10);
        stopped.notified().await;
    };
    let (result, ()) = tokio::join!(stop, advance);
    result.unwrap();
}

struct Counter;
impl Reducer for Counter {
    type State = u64;
    fn init(&self, _: u64, _: SessionId, snapshot: Option<Value>) -> Result<u64, CallError> {
        Ok(snapshot.and_then(|x| x.as_u64()).unwrap_or(0))
    }
    fn apply(&self, _: u64, base: Arc<u64>, events: &[Envelope]) -> Result<Fold<u64>, CallError> {
        Ok(Fold {
            state: Some(*base + events.len() as u64),
            tool_output_overrides: Vec::new(),
        })
    }
    fn retained_bytes(&self, _: &u64) -> u64 {
        size_of::<u64>() as u64
    }
    fn read(&self, state: &u64, _: Option<&w::FieldMask>) -> Result<Value, CallError> {
        Ok(value!(state))
    }
}

#[tokio::test]
async fn reducer_leases_and_attached_event_round_trip() {
    use hya_bundle_sdk::permission::{PermissionGrant, PermissionGrantScope, PermissionSource};
    use reducer_contract::Handler as _;
    let host = TestHost::new("example/test");
    let ctx = host.context();
    let reducer = Reducers::new(Counter);
    let session = SessionId::new();
    let start = reducer
        .init(
            &ctx,
            Packet::new(b::InitRequest {
                handle: 1,
                session: session.to_string(),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .message
        .state
        .unwrap();
    let row = Envelope {
        seq: EventSeq(1),
        ts_millis: 1,
        event: event(session, "example/test", 1),
    };
    let mut apply = Packet::new(b::ApplyRequest {
        handle: 1,
        state_id: start.id,
        through_seq: 1,
        ..Default::default()
    });
    let encoded = encode_envelope(&mut apply, &row).unwrap();
    assert_eq!(decode_envelope(&apply, encoded.clone()).unwrap(), row);
    apply.message.events.push(encoded);
    let next = reducer
        .apply(&ctx, apply)
        .await
        .unwrap()
        .message
        .state
        .unwrap();
    assert_ne!(start.id, next.id);
    assert_eq!(next.watermark, 1);
    assert_eq!(next.retained_bytes, 8);
    let read = |id| {
        reducer.read(
            &ctx,
            Packet::new(b::ReducerReadRequest {
                handle: 1,
                state_id: id,
                ..Default::default()
            }),
        )
    };
    for (id, count) in [(start.id, 0), (next.id, 1)] {
        let reply = read(id).await.unwrap();
        assert_eq!(
            decode_body::<_, u64>(&reply, &reply.message.view).unwrap(),
            Some(count)
        );
    }
    reducer
        .release(
            &ctx,
            Packet::new(b::ReleaseRequest {
                handle: 1,
                state_ids: vec![start.id],
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(read(start.id).await.unwrap_err().code, STATUS_NOT_FOUND);

    let grant_row = Envelope {
        seq: EventSeq(99),
        ts_millis: 7,
        event: Event::PermissionGrantIssued {
            session: SessionId::new(),
            grant: PermissionGrant {
                id: "approved-once".into(),
                source: PermissionSource::User,
                scope: PermissionGrantScope::Call,
                pattern: "Tool(read)".into(),
                snapshot_generation: u64::MAX,
                budget: Some(1),
                binding: None,
            },
        },
    };
    let mut packet = Packet::new(w::Empty {});
    let encoded_grant = encode_envelope(&mut packet, &grant_row).unwrap();
    assert!(matches!(
        encoded_grant.event.as_ref().unwrap().payload,
        Some(w::event::Payload::AttachedEvent(_))
    ));
    assert_eq!(decode_envelope(&packet, encoded_grant).unwrap(), grant_row);
}

#[tokio::test]
async fn state_cas_and_governor_configuration_follow_host_control_contract() {
    let host = TestHost::new("example/test");
    let call = host.context();
    let write = |version, count| {
        let key = h::StateKey {
            bundle: "example/test".into(),
            scope: "global".into(),
            key: "counter".into(),
        };
        let mut req = Packet::new(h::PutStateRequest {
            key: Some(key),
            expected_version: Some(version),
            value: None,
        });
        req.message.value = Some(json(&mut req, &count).unwrap());
        req
    };
    let client = call.host();
    host.advance(15);
    let inserted = client
        .call(bundle_storage::PUT_STATE, write(0, 41))
        .await
        .unwrap()
        .message
        .entry
        .unwrap();
    assert_eq!((inserted.version, inserted.updated_at_millis), (1, 15));
    assert_eq!(
        client
            .call(bundle_storage::PUT_STATE, write(0, 42))
            .await
            .unwrap_err()
            .code,
        STATUS_ABORTED
    );
    let state = client
        .call(
            bundle_storage::GET_STATE,
            Packet::new(inserted.key.unwrap()),
        )
        .await
        .unwrap();
    assert_eq!(
        decode_body::<_, u32>(&state, &state.message.entry.as_ref().unwrap().value).unwrap(),
        Some(41)
    );
    let policy = h::ConfigureRequest {
        total_capacity: 10,
        tiers: [2, 3, 5]
            .into_iter()
            .enumerate()
            .map(|(depth, capacity)| h::StreamTier {
                min_depth: depth as u32,
                max_depth: (depth < 2).then_some(depth as u32),
                capacity,
                reserved: capacity,
            })
            .collect(),
    };
    assert_eq!(
        client
            .configure_stream_governor(h::ConfigureRequest::default())
            .await
            .unwrap_err()
            .code,
        STATUS_INVALID_ARGUMENT
    );
    client
        .configure_stream_governor(policy.clone())
        .await
        .unwrap();
    assert_eq!(host.governor(), Some(policy.clone()));
    assert_eq!(
        client
            .configure_stream_governor(policy)
            .await
            .unwrap_err()
            .code,
        STATUS_ALREADY_EXISTS
    );
}

#[tokio::test]
async fn claim_mutations_and_log_writes_share_the_batch_commit() {
    let host = TestHost::new("example/test");
    let session = SessionId::new();
    host.seed(session, vec![]);
    let ctx = host.context();
    let client = ctx.host();
    let claim = h::ClaimRequest {
        bundle: "example/test".into(),
        resource_key: "exclusive".into(),
        owner_id: "owner".into(),
        ttl_millis: 20,
        metadata: None,
    };
    let batch = |bad_release| {
        let mut packet = Packet::new(h::AppendBatchRequest {
            acquire: vec![claim.clone()],
            ..Default::default()
        });
        let encoded = hya_bundle_sdk::conversion::encode_event(
            &mut packet,
            &event(session, "example/test", 1),
        )
        .unwrap();
        packet.message.events.push(h::EventWrite {
            session: session.to_string(),
            event: Some(encoded),
            capability: None,
        });
        if bad_release {
            packet.message.release.push(h::ClaimLease {
                bundle: "example/test".into(),
                resource_key: "missing".into(),
                owner_id: "owner".into(),
                epoch: 1,
                ..Default::default()
            });
        }
        packet
    };
    let bad = client
        .call(session_store::APPEND_BATCH, batch(true))
        .await
        .unwrap_err();
    assert_eq!(bad.code, STATUS_FAILED_PRECONDITION);
    assert!(host.events(session).is_empty());
    let good = client
        .call(session_store::APPEND_BATCH, batch(false))
        .await
        .unwrap();
    assert_eq!(good.message.acquired[0].epoch, 1);
    assert_eq!(host.events(session).len(), 1);

    ctx.host()
        .call(bundle_storage::ACQUIRE_CLAIM, Packet::new(claim.clone()))
        .await
        .unwrap_err();
    host.advance(20);
    let next = ctx
        .host()
        .call(bundle_storage::ACQUIRE_CLAIM, Packet::new(claim))
        .await
        .unwrap();
    assert_eq!(next.message.epoch, 2);
}

#[tokio::test]
async fn provider_accounts_and_hook_helpers_match_wire_contract() {
    use hya_bundle_sdk::{
        HOOK_POINT_PROVIDER_ATTEMPT, HOOK_POINT_PROVIDER_SELECT_ACCOUNT,
        decode_provider_attempt_observation, provider_account_pool_exhausted,
        provider_attempt_interest, provider_select_account_interest,
    };
    use hya_native_v3_wire::dispatch::host::provider_accounts;
    use hya_native_v3_wire::wire::bundle as b;

    let select = provider_select_account_interest();
    assert_eq!(select.point, b::HookPoint::Unspecified as i32);
    assert_eq!(select.hook_point_id, HOOK_POINT_PROVIDER_SELECT_ACCOUNT);
    assert_eq!(select.mode, b::HookMode::Intercept as i32);

    let exhausted = provider_account_pool_exhausted();
    assert_eq!(exhausted.select_account, None);
    assert!(!exhausted.skip_same_account_retry);
    assert!(exhausted.pool_exhausted);

    let attempt = provider_attempt_interest("obs-conduit");
    assert_eq!(attempt.point, b::HookPoint::Unspecified as i32);
    assert_eq!(attempt.hook_point_id, HOOK_POINT_PROVIDER_ATTEMPT);
    assert_eq!(attempt.mode, b::HookMode::Observe as i32);
    assert_eq!(attempt.observe_conduit, "obs-conduit");

    let obs = b::ProviderAttemptObservation {
        root_session: "s1".into(),
        agent: Some("build".into()),
        provider: "anthropic".into(),
        model: "anthropic/claude".into(),
        account_id: "1".into(),
        outcome: "error".into(),
        http_status: Some(429),
        retry_after_secs: Some(60),
        latency_ms: 120,
        input_tokens: None,
        output_tokens: None,
        error_class: Some("rate_limit".into()),
        attempt_id: "att-123".into(),
    };
    let json = serde_json::to_vec(&obs).unwrap();
    let decoded = decode_provider_attempt_observation(&json).unwrap();
    assert_eq!(decoded, obs);

    let candidate = b::AccountCandidate {
        account_id: "1".into(),
        label: Some("work".into()),
        auth_kind: "api_key".into(),
        email: None,
        base_url_host: Some("https://relay.example.com".into()),
        active: true,
        signed_in: true,
        expired: false,
    };
    let host = TestHost::new("example/provider-pool");
    host.script(
        provider_accounts::LIST_ACCOUNTS,
        Ok(Packet::new(h::ListAccountsResponse {
            providers: vec![h::ProviderAccountsGroup {
                provider: "anthropic".into(),
                accounts: vec![candidate.clone()],
            }],
        })),
    )
    .unwrap();
    host.script(
        provider_accounts::SET_ACTIVE_ACCOUNT,
        Ok(Packet::new(h::SetActiveAccountResponse {
            account: Some(candidate),
        })),
    )
    .unwrap();
    host.script(
        provider_accounts::PROBE_ACCOUNT,
        Ok(Packet::new(h::ProbeAccountResponse {
            ok: true,
            http_status: Some(200),
            latency_ms: 42,
            error: None,
        })),
    )
    .unwrap();

    let ctx = host.context();
    let client = ctx.host();
    let listed = client
        .list_provider_accounts(Some("anthropic".into()))
        .await
        .unwrap();
    assert_eq!(listed.providers.len(), 1);
    assert_eq!(listed.providers[0].provider, "anthropic");
    assert_eq!(listed.providers[0].accounts[0].account_id, "1");

    let switched = client
        .set_active_provider_account("anthropic", "work")
        .await
        .unwrap();
    assert_eq!(switched.account.unwrap().account_id, "1");

    let probed = client
        .probe_provider_account("anthropic", "1")
        .await
        .unwrap();
    assert!(probed.ok);
    assert_eq!(probed.http_status, Some(200));
    assert_eq!(probed.latency_ms, 42);
}

#[tokio::test]
async fn interactions_and_hook_helpers_match_wire_contract() {
    use hya_bundle_sdk::{interaction_requested_interest, interaction_resolved_interest};
    use hya_native_v3_wire::{dispatch::host::interactions, wire as w};

    for (interest, point) in [
        (
            interaction_requested_interest("inbox"),
            "interaction.requested",
        ),
        (
            interaction_resolved_interest("inbox"),
            "interaction.resolved",
        ),
    ] {
        assert_eq!(interest.point, w::bundle::HookPoint::Unspecified as i32);
        assert_eq!(interest.mode, w::bundle::HookMode::Observe as i32);
        assert_eq!(interest.hook_point_id, point);
        assert_eq!(interest.observe_conduit, "inbox");
    }
    assert_eq!(interactions::ID, 15);
    let host = TestHost::new("example/inbox");
    host.script(
        interactions::LIST_INTERACTIONS,
        Ok(Packet::new(h::ListInteractionsResponse {
            interactions: vec![h::PendingInteraction {
                id: "question-1".into(),
                ..Default::default()
            }],
        })),
    )
    .unwrap();
    host.script(
        interactions::RESPOND_INTERACTION,
        Ok(Packet::new(w::Empty {})),
    )
    .unwrap();
    let ctx = host.context();
    let client = ctx.host();
    let list = client
        .list_interactions(Some("session".into()))
        .await
        .unwrap();
    assert_eq!(list.interactions[0].id, "question-1");
    client
        .respond_interaction(h::RespondInteractionRequest {
            id: list.interactions[0].id.clone(),
            reply: Some(h::respond_interaction_request::Reply::Question(
                h::InteractionQuestionAnswers {
                    answers: vec![],
                    rejected: true,
                },
            )),
        })
        .await
        .unwrap();
}
