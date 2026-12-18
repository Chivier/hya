//! Hash-addressed workspace file tools that override the host's bare tools.

use std::path::Path;
use std::sync::Arc;

use hya_bundle_native_v3::ProjectScope;
use hya_bundle_native_v3::path::{display_path, resolve_file};
use hya_bundle_native_v3::{
    ToolContext, apply_effect, arguments, decode_arguments, decode_path, effect_request, output,
    tool_error,
};
use hya_bus::conversion::decode_body;
use hya_bus::dispatch::bundle::tool;
use hya_bus::status::{
    STATUS_CANCELLED, STATUS_INVALID_ARGUMENT, STATUS_PERMISSION_DENIED, STATUS_UNAVAILABLE,
};
use hya_bus::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{self as w, bundle as b, handshake as hs, host as h};
use hya_bus::{
    Action, AttachmentData, BundleAuthor, CallContext, CallError, Packet, Resource, Router,
    ToolError,
};
use serde_json::Value;

mod edit;
mod grep;
mod hashline;
mod literal_span;
mod media;
mod read;
mod read_media;
mod write;

const READ: u64 = 1;
const WRITE: u64 = 2;
const EDIT: u64 = 3;
const GREP: u64 = 4;

fn closed_obj_schema(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
) -> hya_bus::ToolSchema {
    let mut schema = hya_bundle_native_v3::obj_schema(name, description, properties, required);
    let Value::Object(input) = &mut schema.input_schema else {
        unreachable!("obj_schema always produces an object")
    };
    input.shift_insert(1, "additionalProperties".into(), Value::Bool(false));
    schema
}

/// Require `ExternalDirectory` permission for paths outside the project roots.
async fn assert_external_directory(
    ctx: &ToolContext<'_, '_>,
    target: &Path,
    is_directory: bool,
) -> Result<(), ToolError> {
    let scope = ProjectScope::new(&ctx.workdir, &ctx.workspace_roots);
    if scope.contains(target) {
        return Ok(());
    }
    let pattern = if is_directory {
        scope.outside_directory_pattern(target)
    } else {
        scope.outside_dir_pattern(target)
    };
    ctx.permission(Action::ExternalDirectory, Resource::Path(pattern))
        .await
}

/// Use the kind-blind parent pattern before inspecting a grep target.
async fn assert_external_search_target(
    ctx: &ToolContext<'_, '_>,
    target: &Path,
) -> Result<(), ToolError> {
    assert_external_directory(ctx, target, false).await
}

fn host_error(error: CallError, action: Action, resource: Resource) -> ToolError {
    match error.code {
        STATUS_CANCELLED => ToolError::Cancelled,
        STATUS_PERMISSION_DENIED => hya_bus::PermissionError::Denied {
            action,
            resource,
            reason: None,
            feedback: Some(error.message),
        }
        .into(),
        _ => ToolError::Other(error.message),
    }
}

async fn reserve_file(ctx: &ToolContext<'_, '_>, path: &Path) -> Result<u64, ToolError> {
    #[cfg(test)]
    contracts::script_reservation(ctx, path).await?;
    let reply = apply_effect(
        ctx.host,
        effect_request(h::tool_effect::Effect::ReserveFiles(h::ReserveFiles {
            paths: vec![path.as_os_str().as_encoded_bytes().to_vec()],
        })),
    )
    .await
    .map_err(|error| host_error(error, Action::Edit, Resource::Path(display_path(path))))?;
    let h::effect_completion::Outcome::Reservation(reservation) = reply.message else {
        return Err(ToolError::Other(
            "host returned an invalid file reservation".into(),
        ));
    };
    // The host scopes the reservation to this tool item and releases it when
    // the item reaches its terminal result, including cancellation.
    Ok(reservation.token)
}

async fn post_write(
    ctx: &ToolContext<'_, '_>,
    reservation_token: u64,
    path: &Path,
) -> Result<Option<h::PostWriteOutcome>, ToolError> {
    #[cfg(test)]
    contracts::script_normalizer(ctx)?;
    let reply = match apply_effect(
        ctx.host,
        effect_request(h::tool_effect::Effect::PostWrite(h::PostWriteEffect {
            reservation_token,
            path: path.as_os_str().as_encoded_bytes().to_vec(),
        })),
    )
    .await
    {
        Ok(reply) => reply,
        Err(error) if error.code == STATUS_UNAVAILABLE => return Ok(None),
        Err(error) => {
            return Err(host_error(
                error,
                Action::Edit,
                Resource::Path(display_path(path)),
            ));
        }
    };
    match reply.message {
        h::effect_completion::Outcome::PostWrite(outcome) => Ok(Some(outcome)),
        _ => Err(ToolError::Other(
            "host returned an invalid post-write result".into(),
        )),
    }
}

async fn read_uri(ctx: &ToolContext<'_, '_>, uri: &str) -> Result<String, ToolError> {
    let map_error = |error| host_error(error, Action::Read, Resource::Path(uri.to_owned()));
    let reply = apply_effect(
        ctx.host,
        effect_request(h::tool_effect::Effect::ReadUri(uri.into())),
    )
    .await
    .map_err(map_error)?;
    let h::effect_completion::Outcome::UriContent(content) = &reply.message else {
        return Err(ToolError::Other(
            "host returned an invalid URI result".into(),
        ));
    };
    let reference = content
        .body
        .ok_or_else(|| ToolError::Other("URI result is missing its body".into()))?;
    let bytes = &reply.attachment(&reference).map_err(map_error)?.bytes;
    String::from_utf8(bytes.clone()).map_err(|error| ToolError::Other(error.to_string()))
}

async fn write_uri(
    ctx: &ToolContext<'_, '_>,
    uri: &str,
    content: &str,
) -> Result<Value, ToolError> {
    use h::tool_effect::Effect;
    let map_error = |error| host_error(error, Action::Edit, Resource::Path(uri.to_owned()));
    let mut request = effect_request(Effect::WriteUri(h::UriWriteEffect {
        uri: uri.into(),
        content: None,
    }));
    let reference = request
        .attach(AttachmentData {
            media: hya_bus_transport::media::MEDIA_TEXT,
            bytes: content.as_bytes().to_vec(),
        })
        .map_err(map_error)?;
    request.message.effects[0].effect = Some(Effect::WriteUri(h::UriWriteEffect {
        uri: uri.into(),
        content: Some(reference),
    }));
    let reply = apply_effect(ctx.host, request).await.map_err(map_error)?;
    let h::effect_completion::Outcome::UriResult(reference) = reply.message else {
        return Err(ToolError::Other(
            "host returned an invalid URI write result".into(),
        ));
    };
    decode_body(&reply, &Some(reference))
        .map(|value| value.unwrap_or_default())
        .map_err(map_error)
}

struct Hashline(Tools<HashlineTools>);

struct HashlineTools {
    read: read::ReadTool,
    write: write::WriteTool,
    edit: edit::EditTool,
    grep: grep::GrepTool,
}

impl HashlineTools {
    fn new() -> Self {
        let runtime = Arc::new(hashline::HashlineRuntime::new());
        Self {
            read: read::ReadTool::new(Arc::clone(&runtime)),
            write: write::WriteTool::new(Arc::clone(&runtime)),
            edit: edit::EditTool::new(Arc::clone(&runtime)),
            grep: grep::GrepTool::with_runtime(runtime),
        }
    }
}

impl BundleAuthor for Hashline {
    fn new() -> Self {
        Self(Tools::new(HashlineTools::new()))
    }

    fn describe(&self) -> hs::DescribeResponse {
        let tools = HashlineTools::new();
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: vec![hs::InterfaceRequirement {
                interface: "hya.native.v3.host.ToolHost".into(),
                min_revision: 1,
                min_host_release: None,
            }],
            registrations: [
                (READ, tools.read.schema(), b::ToolResultPolicy::Coding),
                (WRITE, tools.write.schema(), b::ToolResultPolicy::Coding),
                (
                    EDIT,
                    tools.edit.schema(),
                    b::ToolResultPolicy::CodingWithDiff,
                ),
                (GREP, tools.grep.schema(), b::ToolResultPolicy::Coding),
            ]
            .into_iter()
            .map(|(handle, schema, policy)| hs::Registration {
                handle,
                interface_id: tool::ID,
                descriptor: Some(hs::registration::Descriptor::Tool(b::ToolRegistration {
                    schema: Some(w::ToolSchema {
                        name: schema.name.to_string(),
                        description: schema.description,
                        ..Default::default()
                    }),
                    result_policy: policy as i32,
                    conduit_completions: true,
                    ..Default::default()
                })),
            })
            .collect(),
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.0);
    }
}

impl Tool for HashlineTools {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        let handle = request.message.handle;
        let write = matches!(handle, EDIT | WRITE);
        let workdir = decode_path(request.message.workdir);
        let footprints = request
            .message
            .arguments
            .iter()
            .map(|reference| {
                let input = decode_arguments(&request.attachments, reference)?;
                let path = input["path"].as_str().or_else(|| match handle {
                    READ => input["filePath"].as_str(),
                    EDIT => input["file_path"].as_str(),
                    _ => None,
                });
                let paths: Vec<_> = path
                    .or((handle == GREP).then_some("."))
                    .map(|path| {
                        if path.contains("://") {
                            path.to_owned()
                        } else {
                            display_path(&resolve_file(&workdir, path))
                        }
                    })
                    .into_iter()
                    .collect();
                Ok(b::EffectFootprint {
                    effect_class: if write {
                        b::EffectClass::WorkspaceWrite
                    } else {
                        b::EffectClass::ReadOnly
                    } as i32,
                    exclusive: paths.is_empty(),
                    read_set: if write { Vec::new() } else { paths.clone() },
                    write_set: if write { paths } else { Vec::new() },
                })
            })
            .collect::<Result<_, CallError>>()?;
        Ok(b::EffectsResponse { footprints })
    }

    async fn execute(
        &self,
        host: &CallContext<'_>,
        handle: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let input = arguments(&request)?;
        let context = ToolContext::new(host, &request.message)?;
        let result = match handle {
            READ => self.read.execute(&context, input).await,
            WRITE => self.write.execute(&context, input).await,
            EDIT => self.edit.execute(&context, input).await,
            GREP => self.grep.execute(&context, input).await,
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        output(result.map_err(tool_error)?)
    }
}

hya_bus::export_native_bundle_v3!(Hashline, id = "hya/hashline", version = "0.2.7");

#[cfg(test)]
#[path = "../tests/contracts/main.rs"]
mod contracts;
