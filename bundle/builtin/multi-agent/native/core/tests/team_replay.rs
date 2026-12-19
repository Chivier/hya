//! ABI v3 reducer and startup stream-policy contracts.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use hya_bus::reducer::Reducer;
use hya_bus::{Envelope, EventSeq};
use hya_multi_agent_core::fold::TeamReducer;
use hya_multi_agent_core::governor::configure_streams;
use hya_multi_agent_core::model::{BUNDLE_ID, TeamState};
use serde_json::{Value, json};

/// Captured by applying the ABI v2 TeamReducer at 2274c51 to core_team_log.json.
/// This compares the exact bytes returned by the ABI v3 reducer interface.
#[tokio::test]
async fn recorded_team_states_match_v2_bytes_and_reclaim_handles() {
    use hya_bus::Packet;
    use hya_bus::conversion::encode_envelope;
    use hya_bus::dispatch::bundle::reducer::Handler;
    use hya_bus::reducer::Reducers;
    use hya_bus::status::STATUS_NOT_FOUND;
    use hya_bus::test_host::TestHost;
    use hya_bus::wire::bundle as b;

    const FIXTURE: &str = include_str!("fixtures/core_team_log.json");
    const EXPECTED: &[u8] = include_bytes!("fixtures/team_state_v2.json");
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();
    let host = TestHost::new(BUNDLE_ID);
    let context = host.context();
    let reducers = Reducers::new(TeamReducer);
    let mut snapshots = vec![b'['];
    for (index, row) in fixture["sessions"].as_array().unwrap().iter().enumerate() {
        let events: Vec<Envelope> = serde_json::from_value(row["events"].clone()).unwrap();
        let initial = reducers
            .init(
                &context,
                Packet::new(b::InitRequest {
                    handle: 1,
                    session: row["session"].as_str().unwrap().into(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .message
            .state
            .unwrap();
        let mut batch = Packet::new(b::ApplyRequest {
            handle: 1,
            state_id: initial.id,
            through_seq: events.last().unwrap().seq.0,
            ..Default::default()
        });
        for event in &events {
            let envelope = encode_envelope(&mut batch, event).unwrap();
            batch.message.events.push(envelope);
        }
        let next = reducers
            .apply(&context, batch)
            .await
            .unwrap()
            .message
            .state
            .unwrap();
        assert_ne!(next.id, initial.id);
        assert!(next.retained_bytes > initial.retained_bytes);

        let read = |state_id| {
            Packet::new(b::ReducerReadRequest {
                handle: 1,
                state_id,
                field_mask: None,
            })
        };
        let view = reducers.read(&context, read(initial.id)).await.unwrap();
        assert_eq!(
            view.attachment(&view.message.view.unwrap()).unwrap().bytes,
            b"{}"
        );
        let view = reducers.read(&context, read(next.id)).await.unwrap();
        if index != 0 {
            snapshots.push(b',');
        }
        snapshots.extend(&view.attachment(&view.message.view.unwrap()).unwrap().bytes);

        reducers
            .release(
                &context,
                Packet::new(b::ReleaseRequest {
                    handle: 1,
                    state_id: initial.id,
                    state_ids: vec![next.id],
                }),
            )
            .await
            .unwrap();
        for id in [initial.id, next.id] {
            assert_eq!(
                reducers.read(&context, read(id)).await.unwrap_err().code,
                STATUS_NOT_FOUND
            );
        }
    }
    snapshots.push(b']');
    assert_eq!(snapshots, EXPECTED);
}

#[test]
fn member_generation_shares_unchanged_inbox_storage() {
    let session = hya_bus::SessionId::new();
    let mut original = TeamState::default();
    Arc::make_mut(&mut original.inboxes).insert("main".into(), Default::default());
    let base = Arc::new(original);
    let event = hya_bus::Event::Extension {
        session,
        bundle: BUNDLE_ID.into(),
        kind: "handoff_committed".into(),
        payload: json!({"handle":"main","generation":1,"doc":"handoff","degraded":false}),
    };
    let changed = TeamReducer
        .apply(
            1,
            Arc::clone(&base),
            &[Envelope {
                seq: EventSeq(1),
                ts_millis: 0,
                event,
            }],
        )
        .unwrap()
        .state
        .unwrap();
    assert!(Arc::ptr_eq(&changed.inboxes, &base.inboxes));
    assert!(base.handoff.is_none());
    assert_eq!(changed.handoff.unwrap().doc, "handoff");
}

#[tokio::test]
async fn stream_policy_configures_the_three_host_depth_pools() {
    use hya_bus::test_host::TestHost;
    use hya_bus::wire::host::{ConfigureRequest, StreamTier};

    let host = TestHost::new(BUNDLE_ID);
    configure_streams(&host.context()).await.unwrap();
    let [root_cap, child_cap, grand_cap] = hya_multi_agent_core::governor::stream_tier_capacities();
    assert_eq!(
        host.governor().unwrap(),
        ConfigureRequest {
            tiers: vec![
                StreamTier {
                    min_depth: 0,
                    max_depth: Some(0),
                    capacity: root_cap,
                    reserved: root_cap
                },
                StreamTier {
                    min_depth: 1,
                    max_depth: Some(1),
                    capacity: child_cap,
                    reserved: child_cap
                },
                StreamTier {
                    min_depth: 2,
                    max_depth: None,
                    capacity: grand_cap,
                    reserved: grand_cap
                },
            ],
            total_capacity: root_cap + child_cap + grand_cap,
        }
    );
}
