//! Typed RPCs shared by consumers of native session and model services.

use hya_bus::bundle::Bundle;
use hya_bus::conversion::{decode_bundle, encode_event, encode_message, json, model};
use hya_bus::dispatch::host::{catalog_reader, event_bus, model_caller, session_store};
use hya_bus::status::{STATUS_CANCELLED, STATUS_DATA_LOSS, STATUS_INTERNAL, STATUS_NOT_FOUND};
use hya_bus::wire::{self as w, host as h};
use hya_bus::{
    AttachmentData, CallContext, CallError, Event, Message, MessageId, ModelRef, Packet, Part,
    PartId, SessionId, bus,
};
use serde_json::{Value, json as json_value};

/// Read a verifier's final JSON object, optionally in a Markdown fence.
/// A quoted result followed by more commentary is not a verdict. The parser
/// must consume the whole candidate, including any nested objects.
pub fn parse_final_verdict<T>(reply: &str, parse: impl Fn(&str) -> Option<T>) -> Option<T> {
    let text = reply.trim_end();
    let text = text.strip_suffix("```").unwrap_or(text).trim_end();
    if !text.ends_with('}') {
        return None;
    }
    text.rmatch_indices('{')
        .find_map(|(start, _)| parse(&text[start..]))
}

/// Extract only this turn's output, taking ownership of out-of-line text.
pub fn turn_text(reply: Packet<h::TurnOutcome, AttachmentData>) -> Result<String, CallError> {
    if reply.message.finish_reason() == w::FinishReason::Cancelled {
        return Err(STATUS_CANCELLED.into());
    }
    if let Some(message) = reply.message.error {
        return Err(crate::error(STATUS_INTERNAL, message));
    }
    if reply.message.finish_reason() == w::FinishReason::Error {
        return Err(crate::error(STATUS_INTERNAL, "turn failed"));
    }
    let Some(reference) = reply.message.output_body else {
        return Ok(reply.message.output_text);
    };
    let data = reply
        .attachments
        .into_iter()
        .nth(reference.index as usize)
        .ok_or(STATUS_DATA_LOSS)?;
    String::from_utf8(data.bytes).map_err(|_| STATUS_DATA_LOSS.into())
}

/// Get prepared bundle resources from the scoped catalog.
pub async fn get_bundle(host: &CallContext<'_>, id: &str) -> Result<Option<Bundle>, CallError> {
    let reply = host
        .host()
        .call(
            catalog_reader::GET_BUNDLE,
            Packet::new(h::GetBundleRequest {
                id: id.into(),
                field_mask: Some(w::FieldMask {
                    paths: vec!["manifest".into()],
                }),
            }),
        )
        .await?;
    reply
        .message
        .bundle
        .as_ref()
        .map(|bundle| decode_bundle(&reply, bundle))
        .transpose()
}

/// Get the current session metadata.
pub async fn session_metadata(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<Option<h::SessionSummary>, CallError> {
    Ok(host
        .host()
        .call(
            session_store::SESSION_METADATA,
            Packet::new(w::SessionRef {
                session: session.to_string(),
            }),
        )
        .await?
        .message
        .metadata)
}

/// Append events atomically to a session.
pub async fn append_events(
    host: &CallContext<'_>,
    session: SessionId,
    events: &[Event],
) -> Result<(), CallError> {
    let mut request = Packet::new(h::AppendEventsRequest {
        session: session.to_string(),
        ..Default::default()
    });
    for event in events {
        let event = encode_event(&mut request, event)?;
        request.message.events.push(event);
    }
    host.host()
        .call(session_store::APPEND_EVENTS, request)
        .await?;
    Ok(())
}

fn logical_api_mount_point(target: &str) -> String {
    if target.starts_with("hya.api/") {
        target.to_owned()
    } else {
        let service = target.rsplit_once('/').map_or(target, |(_, name)| name);
        format!("hya.api/{service}")
    }
}

fn http_method_name(method: w::HttpMethod) -> &'static str {
    match method {
        w::HttpMethod::Get => "GET",
        w::HttpMethod::Post => "POST",
        w::HttpMethod::Put => "PUT",
        w::HttpMethod::Patch => "PATCH",
        w::HttpMethod::Delete => "DELETE",
        w::HttpMethod::Head => "HEAD",
        w::HttpMethod::Options => "OPTIONS",
        w::HttpMethod::Unspecified => "POST",
    }
}

/// Invoke a declared hook through unified `hya-bus` `16@2` (`hya.hook/<point>`)
/// and decode its optional JSON reply.
pub async fn invoke_hook(
    host: &CallContext<'_>,
    session: Option<SessionId>,
    point: &str,
    input: Value,
) -> Result<Option<Value>, CallError> {
    if !bus::available_v2(host) {
        return Ok(None);
    }
    let mount_point = if point.starts_with("hya.hook/") {
        point.to_owned()
    } else {
        format!("hya.hook/{point}")
    };
    let payload = serde_json::to_vec(&json_value!({
        "session": session.map(|id| id.to_string()),
        "input": input,
    }))
    .map_err(|err| crate::error(STATUS_INTERNAL, err.to_string()))?;
    let reply = match bus::invoke_point(host, &mount_point, payload).await {
        Ok(reply) => reply,
        Err(err) if err.code == STATUS_NOT_FOUND => return Ok(None),
        Err(err) => return Err(err),
    };
    if reply.payload.is_empty() {
        return Ok(None);
    }
    let mut parsed: Value = serde_json::from_slice(&reply.payload)
        .map_err(|err| crate::error(STATUS_DATA_LOSS, err.to_string()))?;
    let Some(obj) = parsed.as_object_mut() else {
        return Err(crate::error(
            STATUS_DATA_LOSS,
            "hook bus reply must be a JSON object",
        ));
    };
    Ok(obj.remove("output").filter(|value| !value.is_null()))
}

/// Publish an ephemeral extension event through the host event bus.
pub async fn publish_extension(
    host: &CallContext<'_>,
    session: SessionId,
    bundle: &str,
    kind: &str,
    payload: Value,
) -> Result<(), CallError> {
    let mut packet = Packet::new(h::PublishExtensionRequest {
        session: session.to_string(),
        bundle: bundle.into(),
        kind: kind.into(),
        payload: None,
    });
    packet.message.payload = Some(json(&mut packet, &payload)?);
    host.host()
        .call(event_bus::PUBLISH_EXTENSION, packet)
        .await?;
    Ok(())
}

/// Encode a standalone, tool-free model prompt.
pub fn model_prompt(
    route: Option<&ModelRef>,
    system: Option<String>,
    prompt: String,
    max_tokens: u32,
    purpose: w::UsagePurpose,
) -> Result<Packet<h::ModelCall, AttachmentData>, CallError> {
    let mut request = Packet::new(h::ModelCall {
        model: route.map(model),
        system,
        temperature: Some(0.0),
        max_tokens: Some(max_tokens),
        purpose: purpose as i32,
        ..Default::default()
    });
    let prompt = Message::User {
        id: MessageId::new(),
        parts: vec![Part::Text {
            id: PartId::new(),
            text: prompt,
        }],
    };
    let message = encode_message(&mut request, &prompt)?;
    request.message.messages.push(message);
    Ok(request)
}

/// Complete a standalone model prompt without tools.
pub async fn complete_prompt(
    host: &CallContext<'_>,
    route: Option<&ModelRef>,
    system: &str,
    prompt: String,
    max_tokens: u32,
    purpose: w::UsagePurpose,
) -> Result<(String, h::CompleteResponse), CallError> {
    let request = model_prompt(route, Some(system.into()), prompt, max_tokens, purpose)?;
    let reply = host.host().call(model_caller::COMPLETE, request).await?;
    let text = match reply.message.text_body {
        Some(reference) => String::from_utf8(reply.attachment(&reference)?.bytes.clone())
            .map_err(|err| crate::error(STATUS_INTERNAL, err.to_string()))?,
        None => reply.message.text.clone(),
    };
    Ok((text, reply.message))
}

/// Metadata and prepared assets for the current scope.
pub struct ScopeCatalog {
    /// Active working directory.
    pub workdir: std::path::PathBuf,
    /// Project roots.
    pub project_roots: Vec<std::path::PathBuf>,
    /// Prepared bundles in scope.
    pub bundles: Vec<Bundle>,
    /// Identity of the effective runtime configuration.
    pub runtime_fingerprint: String,
    /// Catalog diagnostics.
    pub diagnostics: Vec<String>,
}

/// Explain why a catalog entry could not be loaded. A present bundle with a
/// different digest means the installed bundle changed after this host read
/// its catalog, which happens when an older server outlives `hya update`.
fn stale_bundle_error(id: &str, present: bool) -> CallError {
    let message = if present {
        format!(
            "prepared bundle {id} changed after this scope was resolved (digest mismatch); \
             the bundle was probably upgraded while this server kept running. \
             Run `/reload` or `hya server restart`, then retry"
        )
    } else {
        format!("prepared bundle {id} is unavailable in this scope")
    };
    crate::error(hya_bus::status::STATUS_NOT_FOUND, message)
}

/// Fetch one scope's prepared catalog across all pages.
pub async fn resolve_scope_catalog(
    host: &CallContext<'_>,
    session: Option<SessionId>,
    directory: Option<&std::path::Path>,
) -> Result<ScopeCatalog, CallError> {
    let mut cursor = Vec::new();
    let mut bundles = Vec::new();
    loop {
        let reply = host
            .host()
            .call(
                catalog_reader::RESOLVE_SCOPE_CATALOG,
                Packet::new(h::ResolveScopeCatalogRequest {
                    session: session.map(|id| id.to_string()),
                    directory: directory.map(|dir| dir.as_os_str().as_encoded_bytes().to_vec()),
                    page: Some(w::Page { cursor, limit: 16 }),
                    field_mask: Some(w::FieldMask {
                        paths: [
                            "workdir",
                            "project_roots",
                            "bundles",
                            "runtime_fingerprint",
                            "diagnostics",
                        ]
                        .map(str::to_owned)
                        .into(),
                    }),
                }),
            )
            .await?;
        for descriptor in &reply.message.bundles {
            let found = get_bundle(host, &descriptor.id).await?;
            let bundle = match found {
                Some(bundle) if bundle.digest() == descriptor.digest => bundle,
                found => return Err(stale_bundle_error(&descriptor.id, found.is_some())),
            };
            bundles.push(bundle);
        }
        cursor = reply.message.next_cursor;
        if cursor.is_empty() {
            return Ok(ScopeCatalog {
                workdir: crate::decode_path(reply.message.workdir),
                project_roots: reply
                    .message
                    .project_roots
                    .into_iter()
                    .map(crate::decode_path)
                    .collect(),
                bundles,
                runtime_fingerprint: reply.message.runtime_fingerprint,
                diagnostics: reply.message.diagnostics,
            });
        }
    }
}

/// Read metadata and selected extension states at a single session sequence.
pub async fn extension_projection(
    host: &CallContext<'_>,
    session: SessionId,
    observed: &[&str],
) -> Result<hya_bus::Projection, CallError> {
    let mut reply = host
        .host()
        .call(
            session_store::READ_PROJECTION,
            Packet::new(h::ReadProjectionRequest {
                session: session.to_string(),
                field_mask: Some(w::FieldMask {
                    paths: vec!["session".into(), "extensions".into()],
                }),
                observe_bundles: observed.iter().map(|id| (*id).to_owned()).collect(),
                ..Default::default()
            }),
        )
        .await?;
    let view = reply.message.projection.take().ok_or(STATUS_INTERNAL)?;
    hya_bus::conversion::decode_projection(&reply, view, host.encoding())
}

/// Call a logical service API mounted at `hya.api/<service>` through unified `hya-bus` `16@2`.
pub async fn invoke_bundle_api(
    host: &CallContext<'_>,
    bundle: &str,
    method: w::HttpMethod,
    session: SessionId,
    path: String,
    body: Value,
) -> Result<(u32, Value), CallError> {
    let mount_point = logical_api_mount_point(bundle);
    let payload = serde_json::to_vec(&json_value!({
        "method": http_method_name(method),
        "path": path,
        "session": session.to_string(),
        "body": body,
    }))
    .map_err(|err| crate::error(STATUS_INTERNAL, err.to_string()))?;
    let reply = bus::invoke_point(host, &mount_point, payload).await?;
    for offer in &reply.prepared_events {
        host.host().release_handles(&[offer.capability.token]);
    }
    let mut parsed: Value = serde_json::from_slice(&reply.payload)
        .map_err(|err| crate::error(STATUS_DATA_LOSS, err.to_string()))?;
    let Some(obj) = parsed.as_object_mut() else {
        return Err(crate::error(
            STATUS_DATA_LOSS,
            "api bus reply must be a JSON object",
        ));
    };
    let status = obj
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| crate::error(STATUS_DATA_LOSS, "api bus reply missing numeric status"))?;
    let body = obj.remove("body").unwrap_or(Value::Null);
    Ok((status, body))
}

#[cfg(test)]
mod stale_bundle_tests {
    use super::stale_bundle_error;
    use hya_bus::status::STATUS_NOT_FOUND;

    #[test]
    fn digest_mismatch_names_the_upgrade_and_the_recovery() {
        let changed = stale_bundle_error("hya/agent-channels", true);
        assert_eq!(changed.code, STATUS_NOT_FOUND);
        assert!(
            changed.message.contains("digest mismatch"),
            "{}",
            changed.message
        );
        assert!(
            changed.message.contains("hya server restart"),
            "{}",
            changed.message
        );
        let missing = stale_bundle_error("hya/agent-channels", false);
        assert_eq!(missing.code, STATUS_NOT_FOUND);
        assert!(missing.message.ends_with("is unavailable in this scope"));
    }
}
