//! Tool visibility, post-edit diagnostics, and in-reservation normalization.

use std::path::{Path, PathBuf};

use hya_bundle_native_v3::decode_path;
use hya_bundle_native_v3::path::display_path;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::{
    bundle::{hook, post_write},
    host::session_store,
};
use hya_bus::status::STATUS_CANCELLED;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde_json::{Value, json};

use crate::{CodingExtras, lsp_post_edit};

async fn resolve_workdir(
    context: &CallContext<'_>,
    session: Option<String>,
    file: &Path,
    output: &Value,
) -> Result<PathBuf, CallError> {
    if let Some(session) = session {
        let response = context
            .host()
            .call(
                session_store::SESSION_METADATA,
                Packet::new(w::SessionRef { session }),
            )
            .await?;
        if let Some(workdir) = response
            .message
            .metadata
            .and_then(|meta| meta.workdir)
            .filter(|dir| !dir.is_empty())
        {
            return Ok(decode_path(workdir));
        }
    }
    if let Some(title) = output.get("title").and_then(Value::as_str)
        && !title.is_empty()
        && !title.contains("://")
    {
        let title_path = Path::new(title);
        if !title_path.is_absolute()
            && let Some(stripped) = strip_path_suffix(file, title_path)
        {
            return Ok(stripped);
        }
    }
    Ok(file.parent().unwrap_or(file).to_path_buf())
}

impl post_write::Handler<CallContext<'_>, AttachmentData> for CodingExtras {
    async fn normalize(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::NormalizeRequest, AttachmentData>,
    ) -> Result<Packet<b::NormalizeResponse, AttachmentData>, CallError> {
        let workdir = decode_path(request.message.workdir);
        let path = decode_path(request.message.path);
        let cancel = context.cancellation();
        if cancel.is_cancelled() {
            return Err(STATUS_CANCELLED.into());
        }
        let outcome = crate::formatter::FORMAT_CANCEL
            .scope(
                cancel.clone(),
                lsp_post_edit::format_file(&self.state, &workdir, &path),
            )
            .await;
        if cancel.is_cancelled() {
            return Err(STATUS_CANCELLED.into());
        }
        Ok(Packet::new(outcome))
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for CodingExtras {
    async fn intercept(
        &self,
        context: &CallContext<'_>,
        request: Packet<b::InterceptRequest, AttachmentData>,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        use b::{intercept_request::Input, intercept_response::Outcome};
        let mut reply = Packet::<b::InterceptResponse, AttachmentData>::default();
        reply.message.outcome = match &request.message.input {
            Some(Input::Visibility(input)) => {
                let mut hidden = Vec::new();
                if !input.interactive && input.candidate_tools.iter().any(|tool| tool == "ask_user")
                {
                    hidden.push("ask_user".into());
                }
                if self.state.is_started()
                    && !self.state.lsp().is_configured()
                    && input.candidate_tools.iter().any(|tool| tool == "lsp")
                {
                    hidden.push("lsp".into());
                }
                if input
                    .candidate_tools
                    .iter()
                    .any(|tool| tool == "project_activity")
                {
                    let show_activity = if !input.interactive {
                        false
                    } else if let Some(session) =
                        request.message.session.as_deref().filter(|s| !s.is_empty())
                    {
                        context
                            .host()
                            .call(
                                session_store::SESSION_METADATA,
                                Packet::new(w::SessionRef {
                                    session: session.to_owned(),
                                }),
                            )
                            .await?
                            .message
                            .metadata
                            .and_then(|meta| meta.project)
                            .is_some_and(|project| !project.is_empty())
                    } else {
                        false
                    };
                    if !show_activity {
                        hidden.push("project_activity".into());
                    }
                }
                (!hidden.is_empty()).then(|| {
                    Outcome::Visibility(b::VisibilityOutcome {
                        decision: b::VisibilityDecision::Hide as i32,
                        tools: hidden,
                    })
                })
            }
            Some(Input::ToolAfter(input)) => {
                let (Some(call), Some(result)) = (&input.call, &input.result) else {
                    return Ok(reply);
                };
                let Some(w::tool_result::Outcome::Output(reference)) = &result.outcome else {
                    return Ok(reply);
                };
                if !matches!(call.tool.as_str(), "write" | "edit") {
                    return Ok(reply);
                }
                let args = decode_body(&request, &call.arguments)?.unwrap_or_default();
                let output = decode_body(&request, &Some(*reference))?.unwrap_or_default();
                let work = self.after_edit(context, request.message.session.clone(), args, output);
                let output = tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => return Err(STATUS_CANCELLED.into()),
                    output = work => output?,
                };
                match output {
                    Some(output) => Some(Outcome::ToolAfter(w::ToolResult {
                        outcome: Some(w::tool_result::Outcome::Output(attach_json(
                            &mut reply, &output,
                        )?)),
                        ..result.clone()
                    })),
                    None => None,
                }
            }
            _ => None,
        };
        Ok(reply)
    }
}

impl CodingExtras {
    async fn after_edit(
        &self,
        context: &CallContext<'_>,
        session: Option<String>,
        input: Value,
        mut output: Value,
    ) -> Result<Option<Value>, CallError> {
        if output
            .pointer("/metadata/classification")
            .and_then(Value::as_str)
            == Some("noop")
        {
            return Ok(None);
        }
        if is_handle_target(&input, &output) {
            return Ok(None);
        }
        let Some(raw_path) = extract_edited_path(&output) else {
            return Ok(None);
        };
        if raw_path.is_empty() || raw_path.contains("://") {
            return Ok(None);
        }
        let file = PathBuf::from(&raw_path);
        if !tokio::fs::metadata(&file)
            .await
            .is_ok_and(|meta| meta.is_file())
        {
            return Ok(None);
        }

        let already_normalized = output
            .pointer("/metadata/postWriteNormalized")
            .and_then(Value::as_bool)
            == Some(true);
        let needs_format = !already_normalized && self.state.formatter().is_configured();
        let needs_lsp = self.state.lsp().is_configured();
        if !needs_format && !needs_lsp {
            return Ok(None);
        }

        let workdir = resolve_workdir(context, session, &file, &output).await?;
        let post_edit = if already_normalized {
            lsp_post_edit::PostEdit {
                formatter_failures: Vec::new(),
                diagnostics: lsp_post_edit::diagnose(
                    &self.state,
                    &workdir,
                    std::slice::from_ref(&file),
                )
                .await,
            }
        } else {
            lsp_post_edit::format_and_diagnose(&self.state, &workdir, std::slice::from_ref(&file))
                .await
        };
        for error in post_edit.formatter_failures {
            tracing::warn!(path = %file.display(), %error, "post-edit formatter failed");
            append_warning(&mut output, format!("Formatter failed: {error}"));
        }
        match post_edit.diagnostics {
            None => {}
            Some(Ok(diagnostics)) => {
                if let Some(metadata) = ensure_metadata_object(&mut output) {
                    metadata.insert("diagnostics".to_string(), diagnostics.clone());
                }
                let relative = file.strip_prefix(&workdir).unwrap_or(&file);
                let label = display_path(relative);
                let mut diag_block = String::new();
                lsp_post_edit::append_patch_diagnostics(
                    &mut diag_block,
                    &file,
                    &label,
                    &diagnostics,
                );
                if !diag_block.is_empty()
                    && let Some(text) = output.get("output").and_then(Value::as_str)
                {
                    let updated = format!("{text}{diag_block}");
                    if let Some(object) = output.as_object_mut() {
                        object.insert("output".to_string(), Value::String(updated));
                    }
                }
            }
            Some(Err(error)) => {
                tracing::warn!(
                    path = %file.display(),
                    %error,
                    "post-edit LSP diagnostics failed"
                );
            }
        }

        Ok(Some(output))
    }
}

fn is_handle_target(tool_input: &Value, output: &Value) -> bool {
    if output
        .pointer("/metadata/handle")
        .and_then(Value::as_str)
        .is_some_and(|handle| !handle.is_empty())
    {
        return true;
    }
    tool_input
        .get("path")
        .or_else(|| tool_input.get("file_path"))
        .and_then(Value::as_str)
        .is_some_and(|path| path.contains("://"))
}

fn extract_edited_path(output: &Value) -> Option<String> {
    output
        .pointer("/metadata/path")
        .or_else(|| output.pointer("/metadata/filediff/file"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn strip_path_suffix(full: &Path, suffix: &Path) -> Option<PathBuf> {
    let full_components: Vec<_> = full.components().collect();
    let suffix_components: Vec<_> = suffix.components().collect();
    if suffix_components.is_empty() || suffix_components.len() >= full_components.len() {
        return None;
    }
    let split = full_components.len() - suffix_components.len();
    if full_components[split..] == suffix_components[..] {
        let mut base = PathBuf::new();
        for component in &full_components[..split] {
            base.push(component.as_os_str());
        }
        Some(base)
    } else {
        None
    }
}

fn ensure_metadata_object(output: &mut Value) -> Option<&mut serde_json::Map<String, Value>> {
    let object = output.as_object_mut()?;
    let entry = object
        .entry("metadata".to_string())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut()
}

fn append_warning(output: &mut Value, warning: String) {
    if let Some(text) = output.get("output").and_then(Value::as_str) {
        let updated = if text.is_empty() {
            format!("Warning: {warning}")
        } else {
            format!("{text}\n\nWarning: {warning}")
        };
        if let Some(object) = output.as_object_mut() {
            object.insert("output".to_string(), Value::String(updated));
        }
    }
    if let Some(metadata) = ensure_metadata_object(output) {
        let warnings = metadata
            .entry("warnings".to_string())
            .or_insert_with(|| json!([]));
        if let Some(list) = warnings.as_array_mut() {
            list.push(Value::String(warning));
        }
    }
}
