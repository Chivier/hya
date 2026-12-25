//! Context-window eviction and route-native compaction over native ABI v3.

mod config;
pub mod events;
mod ladder;
mod reducer;

use hya_bus::dispatch::bundle::{reducer as reducer_api, rewriter};
use hya_bus::reducer::Reducers;
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::wire::{
    bundle as b,
    handshake::{Concurrency, DescribeResponse, Export, Registration, registration},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};

use events::BUNDLE_COMPACTION;
pub use reducer::{CompactionProjectionReducer, CompactionReducerState, LastEvictionSummary};

type Reply<M> = Result<Packet<M, AttachmentData>, CallError>;

struct Compaction {
    reducers: Reducers<CompactionProjectionReducer>,
}

impl BundleAuthor for Compaction {
    fn new() -> Self {
        Self {
            reducers: Reducers::new(CompactionProjectionReducer),
        }
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            concurrency: Concurrency::Concurrent as i32,
            requires: [
                ("SessionStore", 1),
                ("CatalogReader", 1),
                ("RewriteHost", 2),
            ]
            .map(
                |(name, min_revision)| hya_bus::wire::handshake::InterfaceRequirement {
                    interface: format!("hya.native.v3.host.{name}"),
                    min_revision,
                    min_host_release: None,
                },
            )
            .into(),
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Rewriter".into(),
                interface_id: rewriter::ID,
                revision: rewriter::REVISION,
                handle: 1,
                name: "compaction".into(),
                ..Default::default()
            }],
            registrations: vec![Registration {
                handle: 2,
                interface_id: reducer_api::ID,
                descriptor: Some(registration::Descriptor::Reducer(b::ReducerRegistration {
                    owner_bundle: BUNDLE_COMPACTION.into(),
                    schema_version: 1,
                    observed_bundles: Vec::new(),
                })),
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, rewriter);
        Reducers::register(router, |bundle| &bundle.reducers);
    }
}

impl rewriter::Handler<CallContext<'_>, AttachmentData> for Compaction {
    async fn before_round(
        &self,
        host: &CallContext<'_>,
        request: Packet<b::BeforeRoundRequest, AttachmentData>,
    ) -> Reply<b::BeforeRoundResponse> {
        let context = request.message.context.ok_or(STATUS_INVALID_ARGUMENT)?;
        Ok(Packet::new(b::BeforeRoundResponse {
            log_changed: ladder::walk(host, context).await?,
        }))
    }

    async fn rewrite_now(
        &self,
        host: &CallContext<'_>,
        request: Packet<b::RewriteNowRequest, AttachmentData>,
    ) -> Reply<b::RewriteNowResponse> {
        let context = request.message.context.ok_or(STATUS_INVALID_ARGUMENT)?;
        Ok(Packet::new(b::RewriteNowResponse {
            log_changed: ladder::compact_now(host, context).await?,
        }))
    }
}

hya_bus::export_native_bundle_v3!(Compaction, id = "hya/compaction", version = "0.2.9");
