//! Shared codecs and native transport details not exposed by every archived SDK.
//! Keep application routing, schemas and authorization in the typed bus APIs.
pub use hya_native_v3_wire::rpc::decode_message;

/// Media and framing constants for native calls.
pub mod media {
    pub use hya_native_v3_wire::ffi::{
        BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, DELIVERY_LOSSLESS_ORDERED, ENCODING_PROTOBUF,
        HOST_TO_BUNDLE, MEDIA_JSON, MEDIA_OPAQUE, MEDIA_TEXT,
    };
}

/// Generation-owned model calls for services without an incoming call context.
#[cfg(feature = "model-stream")]
pub mod model_stream;
