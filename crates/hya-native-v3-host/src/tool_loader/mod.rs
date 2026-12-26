//! Host-side loading of native v3 bundles.

mod library;
mod tool_descriptors;
mod v3;

pub use v3::{
    ABI_V3_REVISIONS, ABI_VERSION_V3, Call, CallOptions, Conduit, ConduitEnd, ConduitItem,
    EventStager, HOST_MESSAGE_BYTES, HostRpc, Incoming, LazyV3Loader, LoadedV3, NativeTools,
    PACKET_INLINE_TEXT_BUDGET, Payload, PreparedApi, PreparedApiReply, RUNTIME_HOST_INTERFACES,
    Reply, ShutdownReport, Slab, V3Client, V3LoadError, check_bundle_v3_compatibility,
    decode_v3_event, decode_v3_message, encode_v3_message, encode_v3_message_with_budget,
    has_v3_library_available, is_v3_bundle, load_bundle_v3, load_bundle_v3_with_host,
    prepare_v3_tools, prepare_v3_tools_lazy, reserve_v3_scope_token, runtime_host_rpc,
    runtime_host_rpc_with_events, runtime_host_rpc_with_ports, stateful_reducer_lazy,
    stateful_reducer_lazy_with_digest, wire_actor_claim, wire_model_ref,
};
#[cfg(unix)]
pub use v3::{
    Attachment, BUS_INTERFACE, BusCallPort, BusContext, BusFrame, BusHost, BusLayer, Conduits,
    Slabs, ToolBatchMetrics, conduit_raw, with_bus,
};
#[cfg(unix)]
pub use v3::{TEARDOWN_DEADLINE, v3_event_kind, wire_finish_cause};
#[cfg(unix)]
pub use v3::{has_runtime_v3_library_available, load_runtime_bundle_v3_with_host};
