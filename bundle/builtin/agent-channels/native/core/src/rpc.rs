use hya_bundle_native_v3::session::extension_projection;
use hya_bus::conversion::{decode_envelope, encode_event};
use hya_bus::dispatch::host::{bundle_storage, session_store};
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{CallContext, CallError, Envelope, Event, EventSeq, Packet, Projection, SessionId};

pub(crate) fn parse_session(id: &str) -> Result<SessionId, CallError> {
    id.parse::<SessionId>()
        .map_err(|err| hya_bundle_native_v3::error(STATUS_INVALID_ARGUMENT, err.to_string()))
}

pub(crate) async fn read_team(
    host: &CallContext<'_>,
    root: SessionId,
) -> Result<Projection, CallError> {
    extension_projection(host, root, &[crate::contract::MULTI_AGENT_BUNDLE_ID]).await
}

pub(crate) async fn read_claim(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Option<h::ClaimLease>, CallError> {
    Ok(host
        .host()
        .call(
            bundle_storage::READ_CLAIM,
            Packet::new(h::ReadClaimRequest {
                bundle: hya_bus::SESSION_FENCE_CLAIMS.into(),
                resource_key: session.to_string(),
            }),
        )
        .await?
        .message
        .lease)
}

pub(crate) async fn append_batch(
    host: &CallContext<'_>,
    root: SessionId,
    expected: Option<EventSeq>,
    fence: Option<w::SessionFence>,
    events: impl IntoIterator<Item = Event>,
) -> Result<Vec<Envelope>, CallError> {
    let mut request = Packet::new(h::AppendBatchRequest {
        fence,
        expect: expected
            .map(|seq| h::ExpectedSequence {
                session: root.to_string(),
                seq: seq.0,
            })
            .into_iter()
            .collect(),
        ..Default::default()
    });
    for event in events {
        let event = encode_event(&mut request, &event)?;
        request.message.events.push(h::EventWrite {
            session: root.to_string(),
            event: Some(event),
            capability: None,
        });
    }
    let reply = host
        .host()
        .call(session_store::APPEND_BATCH, request)
        .await?;
    reply
        .message
        .envelopes
        .iter()
        .map(|event| decode_envelope(&reply, event.clone()))
        .collect()
}
