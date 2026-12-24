//! Host-mediated transient state and API calls shared with the team supervisor.

use hya_bundle_native_v3::{
    error,
    session::{invoke_bundle_api, publish_extension, resolve_scope_catalog},
};
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::host::bundle_storage;
use hya_bus::status::*;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{CallContext, CallError, Packet, SessionId};
use serde_json::{Value, json};

use crate::contract::{
    CHANNEL_POLICY_KEY, MAIL_CONSUMED_KEY, MAIL_MARK_KEY, MULTI_AGENT_BUNDLE_ID,
    MailConsumedNotice, REVIVE_PATH, USER_STOPPED_KEY,
};
use crate::mail::ChannelPolicySnapshot;
use crate::policy::ChannelPolicy;
use crate::service::AGENT_CHANNELS_BUNDLE_ID;

async fn get(
    host: &CallContext<'_>,
    bundle: &str,
    session: SessionId,
    key: &str,
) -> Result<Option<Value>, CallError> {
    let reply = host
        .host()
        .call(
            bundle_storage::GET_TRANSIENT_STATE,
            Packet::new(h::TransientStateKey {
                bundle: bundle.into(),
                session: session.to_string(),
                key: key.into(),
            }),
        )
        .await?;
    decode_body(&reply, &reply.message.value)
}

async fn set(
    host: &CallContext<'_>,
    session: SessionId,
    key: &str,
    value: Option<Value>,
) -> Result<(), CallError> {
    let mut request = Packet::new(h::SetTransientStateRequest {
        key: Some(h::TransientStateKey {
            bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
            session: session.to_string(),
            key: key.into(),
        }),
        value: None,
    });
    request.message.value = value
        .map(|value| attach_json(&mut request, &value))
        .transpose()?;
    host.host()
        .call(bundle_storage::SET_TRANSIENT_STATE, request)
        .await?;
    Ok(())
}

/// Whether the user stopped the named member.
pub async fn stopped_by_user(
    host: &CallContext<'_>,
    root: SessionId,
    handle: &str,
) -> Result<bool, CallError> {
    Ok(get(host, MULTI_AGENT_BUNDLE_ID, root, USER_STOPPED_KEY)
        .await?
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|handles| handles.iter().any(|known| known.as_str() == Some(handle))))
}

/// Current team work watermark for this session.
pub async fn mail_mark(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Option<u64>, CallError> {
    Ok(get(host, MULTI_AGENT_BUNDLE_ID, session, MAIL_MARK_KEY)
        .await?
        .and_then(|value| value.as_u64()))
}

/// Publish an acknowledgement after its durable mail event commits.
pub async fn mail_consumed(host: &CallContext<'_>, session: SessionId, mark: u64, incoming: bool) {
    let payload = json!(MailConsumedNotice { mark, incoming });
    if let Err(err) = set(host, session, MAIL_CONSUMED_KEY, Some(payload.clone())).await {
        tracing::debug!(%session, %err, "mail consumption not published");
    }
    if let Err(err) = publish_extension(
        host,
        session,
        AGENT_CHANNELS_BUNDLE_ID,
        hya_bundle_team_contract::MAIL_CONSUMED_NOTICE_KIND,
        payload,
    )
    .await
    {
        tracing::debug!(%session, %err, "mail consumption not announced");
    }
}

/// Read the policy snapshot pinned at turn admission.
pub async fn policy(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Option<ChannelPolicySnapshot>, CallError> {
    get(host, AGENT_CHANNELS_BUNDLE_ID, session, CHANNEL_POLICY_KEY)
        .await?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| error(STATUS_INTERNAL, err.to_string()))
}

/// Compute and pin a policy snapshot for the session's agent.
pub async fn publish_policy(
    host: &CallContext<'_>,
    session: SessionId,
    agent: &str,
) -> Result<(), CallError> {
    let scope = resolve_scope_catalog(host, Some(session), None).await?;
    let policy =
        ChannelPolicy::from_bundles(&scope.bundles).map_err(|err| error(STATUS_INTERNAL, err))?;
    let snapshot = policy.snapshot_for(agent);
    set(host, session, CHANNEL_POLICY_KEY, Some(json!(snapshot))).await
}

/// Evict policy and acknowledgement state for an ended session.
pub async fn clear_policy(host: &CallContext<'_>, session: SessionId) {
    for key in [CHANNEL_POLICY_KEY, MAIL_CONSUMED_KEY] {
        if let Err(err) = set(host, session, key, None).await {
            tracing::debug!(%session, key, %err, "transient mailbox state not cleared");
        }
    }
}

/// Ask the supervisor to revive a direct child and deliver the mail atomically.
pub async fn revive(
    host: &CallContext<'_>,
    from_session: SessionId,
    handle: &str,
    channel: &str,
    mail: &crate::send::SendRequest,
) -> Result<Option<Value>, CallError> {
    let (status, body) = invoke_bundle_api(
        host,
        "hya.api/multi-agent",
        w::HttpMethod::Post,
        from_session,
        REVIVE_PATH.into(),
        json!({ "handle": handle, "channel": channel, "mail": mail }),
    )
    .await?;
    if (200..300).contains(&status) {
        return Ok(body.get("sent").cloned().filter(|value| !value.is_null()));
    }
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("revival refused");
    let code = match status {
        400 => STATUS_INVALID_ARGUMENT,
        403 => STATUS_PERMISSION_DENIED,
        404 => STATUS_NOT_FOUND,
        409 => STATUS_ABORTED,
        429 => STATUS_RESOURCE_EXHAUSTED,
        503 => STATUS_UNAVAILABLE,
        _ => STATUS_INTERNAL,
    };
    Err(error(code, message))
}
