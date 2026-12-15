//! Native ABI v3 wire types and C layouts, the domain model, and the codec
//! between them, shared by the host and the bundle SDK.

#![deny(missing_docs)]

extern crate self as hya_native_v3_wire;
#[cfg(feature = "bundle-runtime")]
use bundle_runtime::AttachmentData as Attachment;

macro_rules! pub_struct {
    ($($(#[$meta:meta])* $name:ident { $($(#[$fmeta:meta])* $field:ident : $ty:ty),* $(,)? };)*) => {$(
        #[doc = concat!("Type `", stringify!($name), "`.")]
        $(#[$meta])*
        pub struct $name { $(#[doc = concat!("Field `", stringify!($field), "`.")] $(#[$fmeta])* pub $field: $ty,)* }
    )*};
}

macro_rules! str_enum {
    ($($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $var:ident => $str:literal),* $(,)? };)*) => {$(
        #[doc = concat!("Enum `", stringify!($name), "`.")]
        $(#[$meta])*
        pub enum $name { $(#[doc = concat!("Variant `", stringify!($var), "`.")] $(#[$vmeta])* $var,)* }
        impl $name {
            /// Canonical wire spelling.
            #[must_use]
            pub const fn as_str(self) -> &'static str { match self { $(Self::$var => $str,)* } }
        }
    )*};
}

/// Rust shim for bundle-owned workers and C entry points.
#[cfg(feature = "bundle-runtime")]
pub mod bundle_runtime;
/// Typed conversions between domain values and v3 messages for bundles.
#[cfg(feature = "bundle-runtime")]
#[path = "codec.rs"]
pub mod conversion;
pub mod domain;
pub mod ffi;
pub mod handles;
pub mod lifecycle;
pub mod panic;
pub(crate) mod protojson;
pub mod rpc;

/// Assignments from the protobuf service and method options.
pub mod dispatch {
    include!(concat!(env!("OUT_DIR"), "/dispatch.rs"));
}

/// The compiled protobuf contract with canonical protojson serde implementations.
#[allow(missing_docs, clippy::all)]
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/hya.native.v3.rs"));
    include!(concat!(env!("OUT_DIR"), "/hya.native.v3.serde.rs"));
    macro_rules! packages {
        ($($name:ident),*) => {$(
            pub mod $name {
                include!(concat!(env!("OUT_DIR"), "/hya.native.v3.", stringify!($name), ".rs"));
                include!(concat!(env!("OUT_DIR"), "/hya.native.v3.", stringify!($name), ".serde.rs"));
            }
        )*};
    }
    packages!(handshake, host, bundle, stream, provider);
}

/// Compiled file descriptors including the dispatch options.
pub const DESCRIPTOR_SET: &[u8] = include_bytes!("gen/descriptor.bin");
