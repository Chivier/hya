//! Test support for byte-for-byte replay of ABI v2 reducer recordings.

use hya_bus::conversion::encode_envelope;
use hya_bus::dispatch::bundle::reducer::Handler;
use hya_bus::reducer::{Reducer, Reducers};
use hya_bus::test_host::TestHost;
use hya_bus::wire::bundle as b;
use hya_bus::{CallError, Envelope, Event, EventSeq, Packet, SessionId};
use serde_json::Value;

/// Compare the v3 state handles and per-event tool overrides with a v2 recording.
///
/// The fixture stores the exact compact JSON bytes returned at each v2 replay step.
#[allow(clippy::unwrap_used)]
pub async fn assert_v2_replay(
    bundle: &str,
    implementation: impl Reducer,
    fixture: &str,
) -> Result<(), CallError> {
    let fixture: Value = serde_json::from_str(fixture).unwrap();
    let session: SessionId = serde_json::from_value(fixture["session"].clone()).unwrap();
    let reducers = Reducers::new(implementation);
    let host = TestHost::new(bundle);
    let context = host.context();
    let mut state = reducers
        .init(
            &context,
            Packet::new(b::InitRequest {
                handle: 1,
                session: session.to_string(),
                ..Default::default()
            }),
        )
        .await?
        .message
        .state
        .unwrap();

    let mut expected = fixture["initial"].as_str().unwrap();
    for (index, step) in fixture["steps"].as_array().unwrap().iter().enumerate() {
        let seq = index as u64 + 1;
        let mut batch = Packet::new(b::ApplyRequest {
            handle: 1,
            state_id: state.id,
            through_seq: seq,
            ..Default::default()
        });
        let envelope = encode_envelope(
            &mut batch,
            &Envelope {
                seq: EventSeq(seq),
                ts_millis: 0,
                event: Event::Extension {
                    session,
                    bundle: step["bundle"].as_str().unwrap().into(),
                    kind: step["kind"].as_str().unwrap().into(),
                    payload: step["payload"].clone(),
                },
            },
        )?;
        batch.message.events.push(envelope);
        let applied = reducers.apply(&context, batch).await?.message;
        let previous = reducers
            .read(
                &context,
                Packet::new(b::ReducerReadRequest {
                    handle: 1,
                    state_id: state.id,
                    field_mask: None,
                }),
            )
            .await?;
        assert_eq!(
            previous.attachment(&previous.message.view.unwrap())?.bytes,
            expected.as_bytes()
        );
        let next = applied.state.unwrap();
        assert_eq!(next.watermark, seq);
        assert!(next.retained_bytes > 0);
        let view = reducers
            .read(
                &context,
                Packet::new(b::ReducerReadRequest {
                    handle: 1,
                    state_id: next.id,
                    field_mask: None,
                }),
            )
            .await?;
        expected = step["snapshot"].as_str().unwrap();
        assert_eq!(
            view.attachment(&view.message.view.unwrap())?.bytes,
            expected.as_bytes(),
            "event {seq}"
        );
        let overrides = applied
            .tool_output_overrides
            .into_iter()
            .map(|row| serde_json::json!({"part_id":row.part_id, "output":row.output}))
            .collect::<Vec<_>>();
        assert_eq!(
            serde_json::to_string(&overrides).unwrap(),
            step["overrides"].as_str().unwrap(),
            "event {seq}"
        );
        if state.id != next.id {
            reducers
                .release(
                    &context,
                    Packet::new(b::ReleaseRequest {
                        handle: 1,
                        state_id: state.id,
                        state_ids: Vec::new(),
                    }),
                )
                .await?;
        }
        state = next;
    }
    Ok(())
}
