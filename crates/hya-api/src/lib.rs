//! `hya-api` — the hya v2 dual-protocol contract crate.
#![deny(missing_docs)]

#[cfg(feature = "server")]
pub mod binding;
pub mod cursor;
pub mod error;
pub mod protobuf;
#[path = "../../hya-native-v3-wire/src/protojson.rs"]
pub(crate) mod protojson;
#[cfg(feature = "client")]
#[allow(missing_docs)]
pub mod sdk;

/// Generated protobuf code for the `hya.v2` contract.
pub mod generated {
    #![allow(missing_docs, clippy::all)]
    /// The `hya` proto package.
    pub mod hya {
        /// The `hya.v2` proto package and canonical protojson serde impls.
        pub mod v2 {
            include!(concat!(env!("OUT_DIR"), "/hya.v2.rs"));
            include!(concat!(env!("OUT_DIR"), "/hya.v2.serde.rs"));
        }
    }
}
pub use generated::hya::v2;
