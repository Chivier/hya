//! Coding tools, hooks, formatter, and managed language server service.

use std::sync::Arc;

use hya_bundle_native_v3::path::{display_path, resolve_file};
use hya_bundle_native_v3::{
    ToolContext, arguments, decode_arguments, decode_path, output, tool_error,
};
use hya_bus::dispatch::bundle::{bundle_api, hook, post_write, service as service_rpc, tool};
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{self as w, bundle as b, handshake as hs};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

mod apply_patch;
mod ask_user;
/// Code formatter provider and configuration parser.
pub mod formatter;
mod fs_tools;
mod hooks;
mod lsp_api;
mod lsp_post_edit;
/// Language server lifecycle and configuration.
pub mod lsp_service;
mod lsp_tool;
mod project_activity;
mod service;
mod utf8_bom;

pub use service::{CodingExtrasConfig, CodingExtrasState};

const LS: u64 = 1;
const GLOB: u64 = 2;
const FIND: u64 = 3;
/// `apply_patch` is switched off for now: it is neither registered in
/// `describe` nor listed in `bundle.yaml`, so no agent is offered it. The
/// implementation and its tests stay for when it is switched back on.
const PATCH: u64 = 4;
const ASK: u64 = 5;
const LSP: u64 = 6;
const ACTIVITY: u64 = 7;
const SERVICE: u64 = 8;
const API: u64 = 9;
const HOOK: u64 = 10;
const NORMALIZER: u64 = 11;

/// One native generation of the coding-extras bundle.
pub struct CodingExtras {
    state: Arc<CodingExtrasState>,
    tools: Tools<CodingTools>,
}

struct CodingTools {
    patch: apply_patch::ApplyPatchTool,
    lsp: lsp_tool::LspTool,
}

impl BundleAuthor for CodingExtras {
    fn new() -> Self {
        let state = Arc::new(CodingExtrasState::new());
        Self {
            tools: Tools::new(CodingTools {
                patch: apply_patch::ApplyPatchTool::new(Arc::clone(&state)),
                lsp: lsp_tool::LspTool::new(Arc::clone(&state)),
            }),
            state,
        }
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        let schemas = [
            (LS, fs_tools::LsTool.schema()),
            (GLOB, fs_tools::GlobTool.schema()),
            (FIND, fs_tools::FindTool.schema()),
            (ASK, ask_user::AskUserTool.schema()),
            (
                LSP,
                lsp_tool::LspTool::new(Arc::clone(&self.state)).schema(),
            ),
            (ACTIVITY, project_activity::ProjectActivityTool.schema()),
        ];
        let mut registrations: Vec<_> = schemas
            .into_iter()
            .map(|(handle, schema)| hs::Registration {
                handle,
                interface_id: tool::ID,
                descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                    schema: Some(w::ToolSchema {
                        name: schema.name.to_string(),
                        description: schema.description,
                        ..Default::default()
                    }),
                    conduit_completions: true,
                    ..Default::default()
                })),
            })
            .collect();
        registrations.extend([
            hs::Registration {
                handle: API,
                interface_id: bundle_api::ID,
                descriptor: Some(Descriptor::Api(b::ApiRegistration {
                    endpoints: vec![lsp_api::endpoint()],
                })),
            },
            hs::Registration {
                handle: HOOK,
                interface_id: hook::ID,
                descriptor: Some(Descriptor::Hook(b::HookRegistration {
                    interests: vec![
                        b::HookInterest {
                            point: b::HookPoint::ToolExecuteAfter as i32,
                            mode: b::HookMode::Intercept as i32,
                            tools: vec!["write".into(), "edit".into()],
                            ..Default::default()
                        },
                        b::HookInterest {
                            point: b::HookPoint::ToolVisibility as i32,
                            mode: b::HookMode::Intercept as i32,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                })),
            },
        ]);
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: ["SessionStore", "TurnRunner", "CatalogReader", "ToolHost"]
                .map(|name| hs::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            exports: [
                (SERVICE, service_rpc::ID, "Service", service::SERVICE_ID),
                (NORMALIZER, post_write::ID, "PostWrite", "formatter"),
            ]
            .map(|(handle, interface_id, interface, name)| hs::Export {
                interface: format!("hya.native.v3.bundle.{interface}"),
                interface_id,
                revision: 1,
                handle,
                name: name.into(),
                ..Default::default()
            })
            .into(),
            registrations,
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.tools);
        hya_bus::register_interface!(router, hook);
        hya_bus::register_interface!(router, service_rpc);
        hya_bus::register_interface!(router, post_write);
        hya_bus::register_interface!(router, bundle_api);
    }
}

impl Tool for CodingTools {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        let workdir = decode_path(request.message.workdir);
        let handle = request.message.handle;
        let footprints = request
            .message
            .arguments
            .iter()
            .map(|reference| {
                let input = decode_arguments(&request.attachments, reference)?;
                let (class, read_set, write_set, exclusive) = match handle {
                    PATCH => {
                        // The tool supplies its parse diagnostic when invoked.
                        let writes = apply_patch::ApplyPatchTool::targets(&workdir, input)
                            .unwrap_or_default();
                        let exclusive = writes.is_empty();
                        (
                            b::EffectClass::WorkspaceWrite,
                            Vec::new(),
                            writes,
                            exclusive,
                        )
                    }
                    ASK => (
                        b::EffectClass::SessionControl,
                        Vec::new(),
                        Vec::new(),
                        false,
                    ),
                    ACTIVITY => (b::EffectClass::ReadOnly, Vec::new(), Vec::new(), false),
                    LS | GLOB | FIND | LSP => {
                        let path = if handle == LSP {
                            input["filePath"].as_str()
                        } else {
                            input["path"].as_str()
                        };
                        let path = display_path(&resolve_file(&workdir, path.unwrap_or(".")));
                        (b::EffectClass::ReadOnly, vec![path], Vec::new(), false)
                    }
                    _ => return Err(STATUS_INVALID_ARGUMENT.into()),
                };
                Ok(b::EffectFootprint {
                    effect_class: class as i32,
                    read_set,
                    write_set,
                    exclusive,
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
            LS => fs_tools::LsTool.execute(&context, input).await,
            GLOB => fs_tools::GlobTool.execute(&context, input).await,
            FIND => fs_tools::FindTool.execute(&context, input).await,
            PATCH => self.patch.execute(&context, input).await,
            ASK => ask_user::AskUserTool.execute(&context, input).await,
            LSP => self.lsp.execute(&context, input).await,
            ACTIVITY => {
                project_activity::ProjectActivityTool
                    .execute(&context, input)
                    .await
            }
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        output(result.map_err(tool_error)?)
    }
}

#[cfg(test)]
#[path = "../tests/contracts/main.rs"]
mod contracts;

#[cfg(test)]
mod tests;
