use hya_bundle_native_v3::{error, session::extension_projection};
use hya_bus::conversion::{decode_body, decode_envelope, encode_event};
use hya_bus::dispatch::host::{busy_leases, session_store};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::wire::{self as w, host as h};
use hya_bus::{CallContext, CallError, Envelope, Event, OwnerRunId, Packet, Projection, SessionId};
use serde_json::Value;

use crate::service::WORKFLOW_BUNDLE_ID;

pub(crate) const SERVICE_HANDLE: u64 = 1;

pub(crate) fn parse_session(id: &str) -> Result<SessionId, CallError> {
    id.parse::<SessionId>()
        .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))
}

pub(crate) async fn read_workflow(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Projection, CallError> {
    extension_projection(host, session, &[]).await
}

pub(crate) async fn read_state(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Option<Value>, CallError> {
    let reply = host
        .host()
        .call(
            session_store::READ_EXTENSION_STATE,
            Packet::new(h::ReadExtensionStateRequest {
                session: session.to_string(),
                bundle: WORKFLOW_BUNDLE_ID.into(),
                field_mask: None,
            }),
        )
        .await?;
    decode_body(&reply, &reply.message.value)
}

pub(crate) async fn append_workflow(
    host: &CallContext<'_>,
    session: SessionId,
    bundle: String,
    kind: String,
    payload: Value,
    fence: Option<&w::SessionFence>,
) -> Result<(), CallError> {
    let mut request = Packet::new(h::AppendEventsRequest {
        session: session.to_string(),
        fence: fence.cloned(),
        events: Vec::with_capacity(1),
    });
    let event = encode_event(
        &mut request,
        &Event::Extension {
            session,
            bundle,
            kind,
            payload,
        },
    )?;
    request.message.events.push(event);
    host.host()
        .call(session_store::APPEND_EVENTS, request)
        .await?;
    Ok(())
}

pub(crate) async fn owner(host: &CallContext<'_>) -> Result<Option<OwnerRunId>, CallError> {
    host.host()
        .call(session_store::RUNTIME_OWNER_ID, Packet::default())
        .await?
        .message
        .owner_run_id
        .map(|id| id.parse::<uuid::Uuid>().map(OwnerRunId::from_storage))
        .transpose()
        .map_err(|err| error(STATUS_INTERNAL, err.to_string()))
}

pub(crate) async fn read_events(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Vec<Envelope>, CallError> {
    let mut after = None;
    let mut events = Vec::new();
    loop {
        let reply = host
            .host()
            .call(
                session_store::READ_EVENTS,
                Packet::new(h::ReadEventsRequest {
                    session: session.to_string(),
                    range: Some(w::SequenceRange {
                        after,
                        through: None,
                        limit: 64,
                    }),
                }),
            )
            .await?;
        for row in &reply.message.envelopes {
            events.push(decode_envelope(&reply, row.clone())?);
        }
        after = reply.message.next_after;
        if after.is_none() {
            return Ok(events);
        }
    }
}

pub(crate) async fn recoverable_sessions(
    host: &CallContext<'_>,
) -> Result<Vec<SessionId>, CallError> {
    let mut cursor = Vec::new();
    let mut sessions = Vec::new();
    loop {
        let reply = host
            .host()
            .call(
                session_store::FIND_SESSIONS_WITH_EXTENSION,
                Packet::new(h::FindSessionsWithExtensionRequest {
                    bundle: WORKFLOW_BUNDLE_ID.into(),
                    kind: "workflow_run_started".into(),
                    page: Some(w::Page { cursor, limit: 64 }),
                }),
            )
            .await?;
        for row in &reply.message.sessions {
            sessions.push(parse_session(row)?);
        }
        cursor = reply.message.next_cursor;
        if cursor.is_empty() {
            return Ok(sessions);
        }
    }
}

pub(crate) async fn acquire_busy(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<u64, CallError> {
    Ok(host
        .host()
        .call(
            busy_leases::ACQUIRE,
            Packet::new(h::AcquireRequest {
                service_handle: SERVICE_HANDLE,
                session: session.to_string(),
            }),
        )
        .await?
        .message
        .lease)
}

pub(crate) async fn release_busy(host: &CallContext<'_>, lease: u64) -> Result<(), CallError> {
    host.host()
        .call(
            busy_leases::RELEASE,
            Packet::new(h::ReleaseRequest { lease }),
        )
        .await?;
    Ok(())
}
