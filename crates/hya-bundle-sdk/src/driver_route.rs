//! Immutable transforms and request headers prepared once per generation.
//! The header contains no business bytes. Direct slots borrow the payload
//! separately, even when ordinary RPC would need an attachment.
use crate::support::Res;
use hya_native_v3_wire::{
    bundle_runtime::JsonArgs,
    ffi::{self, Handle, StatusCode},
    rpc::Packet,
    wire::{CapabilitySpec as Spec, host::InvokeCapabilityRequest},
};
use std::borrow::Cow;
use std::collections::HashMap;

/// Pure transformation before invoking an exact capability.
pub type BinaryBegin = for<'a> fn(&'a [u8]) -> Res<Cow<'a, [u8]>>;
/// Pure transformation of one provider's successful reply.
pub type BinaryFinish = for<'a> fn(&str, &'a [u8]) -> Res<Cow<'a, [u8]>>;

/// Accept one exact operation or decline before dispatch to use ordinary Run.
pub type JsonBegin = for<'a> fn(JsonArgs<'a>) -> Option<Cow<'a, [u8]>>;
/// Format the selected provider's reply or a directory error as Driver stdout.
pub type JsonFinish = fn(Result<(&str, &[u8]), StatusCode>) -> Res<String>;

#[derive(Default)]
pub(crate) struct Drivers {
    pub binary: HashMap<Handle, Route<BinaryBegin, BinaryFinish>>,
    pub json: HashMap<Handle, Route<JsonBegin, JsonFinish>>,
}

pub(crate) struct Route<Begin, Finish> {
    pub schema: [u8; 32],
    preferred: Option<String>,
    pub header: Vec<u8>,
    pub begin: Begin,
    pub finish: Finish,
}

impl<Begin, Finish> Route<Begin, Finish> {
    pub fn register(
        routes: &mut HashMap<Handle, Self>,
        handle: Handle,
        exact: Spec,
        preferred_provider: Option<String>,
        begin: Begin,
        finish: Finish,
    ) {
        assert_ne!(handle, 0, "driver handle");
        assert!(preferred_provider.as_deref() != Some(""), "empty provider");
        let Ok(schema) = exact.schema_sha256.as_slice().try_into() else {
            panic!("expected a 32-byte driver schema digest");
        };
        // Neither a resolved instance nor any policy decision is cached.
        let request = InvokeCapabilityRequest {
            exact: Some(exact),
            preferred_provider: preferred_provider.clone(),
            payload: Vec::new(),
            mount_point: None,
        };
        let Ok(packet) = Packet::<_, ()>::new(request).encode(ffi::ENCODING_PROTOBUF) else {
            panic!("driver route encoding failed");
        };
        assert!(
            packet.message.len() <= ffi::BINARY_MAX_ROUTE,
            "driver route too large"
        );
        let route = Self {
            schema,
            preferred: preferred_provider,
            header: packet.message,
            begin,
            finish,
        };
        assert!(
            routes.insert(handle, route).is_none(),
            "duplicate driver {handle}"
        );
    }

    pub fn accepts(&self, provider: &str) -> bool {
        self.preferred.as_deref().is_none_or(|v| v == provider)
    }
}
