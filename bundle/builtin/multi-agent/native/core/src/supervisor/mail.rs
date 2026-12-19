//! Mail through `hya/agent-channels` (`POST /send`); without that bundle
//! there is no mail and the callers deliver by prompt instead.

use std::collections::BTreeMap;

use crate::runtime_types::{BundleApiInvocation, HostError, HostRuntime};
use hya_bus::SessionId;
use hya_bus::bundle::ApiMethod;
use serde_json::{Value, json};

use hya_bus::{Event, EventSeq};

use crate::contract::{SEND_PATH, SEND_PREPARE_PATH};
use crate::model::CHANNELS_BUNDLE_ID;

/// Whether `hya/agent-channels` is loaded.
pub async fn channels_loaded(host: &dyn HostRuntime) -> Result<bool, HostError> {
    host.extension_registry()
        .has_bundle(CHANNELS_BUNDLE_ID)
        .await
}

async fn post_send(
    host: &dyn HostRuntime,
    session: SessionId,
    body: Value,
) -> Result<Value, HostError> {
    post(host, session, SEND_PATH, body)
        .await
        .map(|reply| reply.body)
}

async fn post(
    host: &dyn HostRuntime,
    session: SessionId,
    path: &str,
    body: Value,
) -> Result<crate::runtime_types::BundleApiResult, HostError> {
    let reply = host
        .extension_registry()
        .invoke_bundle_api(BundleApiInvocation {
            bundle: CHANNELS_BUNDLE_ID.to_owned(),
            method: ApiMethod::Post,
            session: Some(session),
            path: path.to_owned(),
            query: BTreeMap::new(),
            body,
        })
        .await?;
    if (200..300).contains(&reply.status) {
        return Ok(reply);
    }
    let message = reply
        .body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("mail was refused")
        .to_owned();
    Err(match reply.status {
        400 | 403 => HostError::InvalidInput(message),
        404 => HostError::NotFound(message),
        409 => HostError::Conflict(message),
        503 => HostError::Unavailable(message),
        _ => HostError::Internal(message),
    })
}

/// Send `body` from `from` to the handle `to` (its DM).
pub async fn send(
    host: &dyn HostRuntime,
    from: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, HostError> {
    post_send(
        host,
        from,
        json!({ "to": to, "kind": "message", "body": body }),
    )
    .await
}

/// Send a harness notice to the live member `to` of the team rooted at `root`.
pub async fn notice(
    host: &dyn HostRuntime,
    root: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, HostError> {
    post_send(
        host,
        root,
        json!({ "to": to, "body": body, "harness": true }),
    )
    .await
}

/// Send user steer mail from `from` to `to`; it passes a user stop.
pub async fn steer(
    host: &dyn HostRuntime,
    from: SessionId,
    to: &str,
    body: &str,
) -> Result<Value, HostError> {
    post_send(
        host,
        from,
        json!({ "to": to, "kind": "message", "body": body, "user_steer": true }),
    )
    .await
}

/// Mail decided by `hya/agent-channels` for the caller's own batch.
pub struct Prepared {
    /// Root-log events sending the mail.
    pub events: Vec<Event>,
    /// Host-issued grants for these events.
    pub grants: Vec<(SessionId, Event, hya_bus::wire::PreparedEventCapability)>,
    /// The root sequence the mail was decided on.
    pub expect: (SessionId, EventSeq),
    /// Each mail's `/send` reply, in order.
    pub replies: Vec<Value>,
}

/// The `/send` body of a message `body` to `to`.
#[must_use]
pub fn message(to: &str, body: &str) -> Value {
    json!({ "to": to, "kind": "message", "body": body })
}

/// Decide `mails` (`/send` bodies) from `from` without sending them;
/// members in `pending` (roster entries `{handle, session, mode}` the
/// caller's batch registers with their fences) count as live and fenced.
pub async fn prepare(
    host: &dyn HostRuntime,
    from: SessionId,
    pending: Vec<Value>,
    mails: Vec<Value>,
) -> Result<Prepared, HostError> {
    let reply = post(
        host,
        from,
        SEND_PREPARE_PATH,
        json!({ "pending": pending, "mails": mails }),
    )
    .await?;
    let decode = |error: serde_json::Error| {
        HostError::Internal(format!("hya/agent-channels prepared mail: {error}"))
    };
    let events = serde_json::from_value(reply.body["events"].clone()).map_err(decode)?;
    let (root, seq): (SessionId, u64) =
        serde_json::from_value(reply.body["expect"][0].clone()).map_err(decode)?;
    let replies = serde_json::from_value(reply.body["replies"].clone()).map_err(decode)?;
    Ok(Prepared {
        events,
        grants: reply.prepared,
        expect: (root, EventSeq(seq)),
        replies,
    })
}
