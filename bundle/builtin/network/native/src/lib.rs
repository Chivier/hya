//! Network tools and their lifecycle and visibility registrations.

mod config;
mod service;
mod ssrf;
mod webfetch;
mod websearch;

use std::sync::{Arc, LazyLock};

use hya_bundle_native_v3::{arguments, output, tool_error};
use hya_bus::dispatch::bundle::{hook, service as service_rpc, tool};
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{self as w, bundle as b, handshake as hs};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, ToolError};

pub use config::{
    BUNDLE_ID, NetworkConfig, NetworkPlane, WebFetchConfig, WebSearchConfig, WebSearchProvider,
};
pub use webfetch::WebFetchTool;
pub use websearch::WebSearchTool;

const FETCH: u64 = 1;
const SEARCH: u64 = 2;
const SERVICE: u64 = 3;
const HOOK: u64 = 4;

struct NetworkCall<'a, 'host> {
    host: &'a CallContext<'host>,
    session: Option<&'a str>,
}

struct NetworkTools {
    fetch: WebFetchTool,
    search: WebSearchTool,
}

struct NetworkService {
    plane: Arc<NetworkPlane>,
    tools: Tools<NetworkTools>,
}

fn http_client() -> Result<&'static reqwest::Client, ToolError> {
    static CLIENT: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("hya")
            .redirect(reqwest::redirect::Policy::none())
            .build()
    });
    CLIENT
        .as_ref()
        .map_err(|error| ToolError::Other(error.to_string()))
}

impl BundleAuthor for NetworkService {
    fn new() -> Self {
        let plane = Arc::new(NetworkPlane::default());
        Self {
            tools: Tools::new(NetworkTools {
                fetch: WebFetchTool::new(Arc::clone(&plane)),
                search: WebSearchTool::new(Arc::clone(&plane)),
            }),
            plane,
        }
    }

    fn describe(&self) -> hs::DescribeResponse {
        use hs::registration::Descriptor;
        let mut registrations: Vec<_> = [
            (
                FETCH,
                "webfetch",
                "Fetch content from an HTTP(S) URL as text, markdown, or raw HTML.".into(),
            ),
            (
                SEARCH,
                "websearch",
                include_str!("websearch/websearch.txt").replace(
                    "{{year}}",
                    &time::OffsetDateTime::now_utc().year().to_string(),
                ),
            ),
        ]
        .into_iter()
        .map(|(handle, name, description)| hs::Registration {
            handle,
            interface_id: tool::ID,
            descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                schema: Some(w::ToolSchema {
                    name: name.into(),
                    description,
                    ..Default::default()
                }),
                conduit_completions: true,
                ..Default::default()
            })),
        })
        .collect();
        registrations.push(hs::Registration {
            handle: HOOK,
            interface_id: hook::ID,
            descriptor: Some(Descriptor::Hook(b::HookRegistration {
                interests: vec![b::HookInterest {
                    point: b::HookPoint::ToolVisibility as i32,
                    mode: b::HookMode::Intercept as i32,
                    ..Default::default()
                }],
                ..Default::default()
            })),
        });
        hs::DescribeResponse {
            concurrency: hs::Concurrency::Concurrent as i32,
            requires: ["CatalogReader", "ToolHost"]
                .map(|name| hs::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision: 1,
                    min_host_release: None,
                })
                .into(),
            exports: vec![hs::Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service_rpc::ID,
                revision: service_rpc::REVISION,
                handle: SERVICE,
                name: "network".into(),
                ..Default::default()
            }],
            registrations,
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        Tools::register(router, |bundle| &bundle.tools);
        hya_bus::register_interface!(router, hook);
        hya_bus::register_interface!(router, service_rpc);
    }
}

impl Tool for NetworkTools {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        Ok(b::EffectsResponse {
            footprints: vec![
                b::EffectFootprint {
                    effect_class: b::EffectClass::NetworkExternal as i32,
                    ..Default::default()
                };
                request.message.arguments.len()
            ],
        })
    }

    async fn execute(
        &self,
        context: &CallContext<'_>,
        handle: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let input = arguments(&request)?;
        let call = NetworkCall {
            host: context,
            session: request
                .message
                .context
                .as_ref()
                .map(|ctx| ctx.session.as_str())
                .filter(|session| !session.is_empty()),
        };
        let result = match handle {
            FETCH => self.fetch.execute(&call, input).await,
            SEARCH => self.search.execute(&call, input).await,
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        output(result.map_err(tool_error)?)
    }
}

hya_bus::export_native_bundle_v3!(NetworkService, id = "hya/network", version = "0.2.6");

#[cfg(test)]
mod tests;
