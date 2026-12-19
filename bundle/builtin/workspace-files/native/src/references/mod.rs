//! Configured project references (`references:` / `reference:`): git repository
//! materialization, `<available_references>` XML system-prompt injection, and
//! `Action::ExternalDirectory` auto-approval via [`NativeHook`].

mod cache;
mod entries;
mod repository;

use std::path::{Path, PathBuf};

use hya_bundle_native_v3::bundle_config;
use hya_bundle_native_v3::external_directory_grant_matches;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::{
    bundle::hook,
    host::{catalog_reader, session_store},
};
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{Action, AttachmentData, CallContext, CallError, Packet};
use serde_json::{Map, Value, json};

use crate::{BUNDLE_ID, WorkspaceApi, decode_path};

async fn load_references(
    context: &CallContext<'_>,
    workdir: &Path,
) -> Result<Vec<Value>, CallError> {
    let global = context
        .host()
        .call(
            catalog_reader::GLOBAL_CONFIG,
            Packet::new(h::GlobalConfigRequest {
                field_mask: Some(w::FieldMask {
                    paths: vec!["references".into(), "reference".into()],
                }),
            }),
        )
        .await?;
    let global: Option<Value> = decode_body(&global, &global.message.config)?;
    let bundle = bundle_config(context, BUNDLE_ID).await?;
    let mut merged = Map::new();
    for config in global.iter().chain(std::iter::once(&bundle)) {
        if let Some(entries) = entries::reference_entries(config) {
            merged.extend(entries.clone());
        }
    }
    Ok(merged
        .iter()
        .filter_map(|(name, entry)| {
            entries::valid_alias(name)
                .then(|| entries::reference(name, entry, workdir))
                .flatten()
        })
        .collect())
}

async fn session_workdir(
    context: &CallContext<'_>,
    session: String,
) -> Result<Option<PathBuf>, CallError> {
    let response = context
        .host()
        .call(
            session_store::SESSION_METADATA,
            Packet::new(w::SessionRef { session }),
        )
        .await?;
    Ok(response
        .message
        .metadata
        .and_then(|meta| meta.workdir)
        .map(decode_path))
}

impl hook::Handler<CallContext<'_>, AttachmentData> for WorkspaceApi {
    async fn intercept(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        use b::{intercept_request::Input, intercept_response::Outcome};
        let mut reply = Packet::default();
        let Some(session) = request.message.session.clone() else {
            return Ok(reply);
        };
        reply.message.outcome = match &request.message.input {
            Some(Input::ChatParams(input)) => {
                let Some(workdir) = session_workdir(context, session).await? else {
                    return Ok(reply);
                };
                let references = load_references(context, &workdir).await?;
                entries::materialize_git(&references);
                let Some(block) = render_reference_guidance(references) else {
                    return Ok(reply);
                };
                let params: Value = decode_body(&request, &input.params)?.unwrap_or_default();
                let existing = params["system"].as_str().unwrap_or_default();
                if existing.contains("<available_references>") {
                    return Ok(reply);
                }
                let system = if existing.trim().is_empty() {
                    block
                } else {
                    format!("{}\n\n{block}", existing.trim_end())
                };
                Some(Outcome::ChatParams(attach_json(
                    &mut reply,
                    &json!({ "system": system }),
                )?))
            }
            Some(Input::PermissionAsk(input))
                if input
                    .action
                    .as_ref()
                    .is_some_and(|a| a.name == Action::ExternalDirectory.as_str()) =>
            {
                let Some(target) = input.resource.as_ref().and_then(|r| r.path.as_deref()) else {
                    return Ok(reply);
                };
                let target = String::from_utf8_lossy(target);
                let Some(workdir) = session_workdir(context, session).await? else {
                    return Ok(reply);
                };
                let references = load_references(context, &workdir).await?;
                let allowed = references
                    .iter()
                    .filter_map(|item| item["path"].as_str())
                    .any(|path| {
                        let dir = PathBuf::from(path);
                        let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
                        let pattern = canonical.join("*").to_string_lossy().replace('\\', "/");
                        external_directory_grant_matches(&pattern, &target)
                    });
                allowed.then_some(Outcome::PermissionAsk(w::PermissionOutcome {
                    decision: w::PermissionDecision::AllowOnce as i32,
                    feedback: None,
                    expires_after: None,
                }))
            }
            _ => None,
        };
        Ok(reply)
    }
}

/// Render sorted described project references into the `<available_references>` XML block.
fn render_reference_guidance(references: Vec<Value>) -> Option<String> {
    let mut references: Vec<_> = references
        .into_iter()
        .filter(|reference| {
            reference
                .get("description")
                .and_then(Value::as_str)
                .is_some()
        })
        .collect();
    references.sort_by_key(|reference| {
        reference
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    });

    let mut lines = vec![
        "Project references provide additional directories that can be accessed when relevant."
            .to_string(),
        "<available_references>".to_string(),
    ];
    for reference in references {
        let (Some(name), Some(path), Some(description)) = (
            reference.get("name").and_then(Value::as_str),
            reference.get("path").and_then(Value::as_str),
            reference.get("description").and_then(Value::as_str),
        ) else {
            continue;
        };
        lines.extend([
            "  <reference>".to_string(),
            format!("    <name>{name}</name>"),
            format!("    <path>{path}</path>"),
            format!("    <description>{description}</description>"),
            "  </reference>".to_string(),
        ]);
    }
    if lines.len() == 2 {
        return None;
    }
    lines.push("</available_references>".to_string());
    Some(lines.join("\n"))
}
