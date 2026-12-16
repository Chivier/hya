//! Binary transforms are stateless function pointers. No CallContext or
//! mutable generation state crosses the synchronous host task boundary.
use std::borrow::Cow;

use super::{InvokeCapabilityRequest, Spec, directory};
use crate::{
    BundleAuthor, DENIED, Generation, INVALID, NOT_FOUND, PRECOND, Res, Router, UNIMPL,
    dispatch::bundle::driver, ffi, lock, ok, rt,
};

/// Pure transformation before invoking an exact capability.
pub type BinaryBegin = for<'a> fn(&'a [u8]) -> Res<Cow<'a, [u8]>>;
/// Pure transformation of one provider's successful reply.
pub type BinaryFinish = for<'a> fn(&str, &'a [u8]) -> Res<Cow<'a, [u8]>>;

pub(crate) struct Route {
    schema: [u8; 32],
    preferred: Option<String>,
    header: Vec<u8>,
    begin: BinaryBegin,
    finish: BinaryFinish,
}

impl<B> Router<B> {
    /// Opt one exported Driver into a binary operation in addition to Run.
    /// Declare the directory requirement and keep the ordinary Driver route.
    ///
    /// Both functions must be bounded, synchronous and free of side effects.
    /// They run on host tasks and may overlap. Borrow unchanged bytes with
    /// `Ok(input.into())` or return an owned buffer when transforming data.
    /// The host authorizes and invokes the exact contract once. On failure
    /// or cancellation the finish transform may never run.
    ///
    /// # Panics
    /// Invalid or duplicate static registration fails generation startup.
    pub fn binary_driver(
        &mut self,
        handle: u64,
        exact: Spec,
        preferred_provider: Option<String>,
        begin: BinaryBegin,
        finish: BinaryFinish,
    ) {
        assert_ne!(handle, 0, "binary driver handle");
        assert!(preferred_provider.as_deref() != Some(""), "empty provider");
        let Ok(schema) = exact.schema_sha256.as_slice().try_into() else {
            panic!("expected a 32-byte binary driver schema digest");
        };
        // Encode only immutable contract data. Neither a resolved instance
        // nor any policy result is cached here.
        let request = InvokeCapabilityRequest {
            exact: Some(exact),
            preferred_provider: preferred_provider.clone(),
            payload: Vec::new(),
        };
        let Ok(packet) =
            hya_native_v3_wire::rpc::Packet::<_, ()>::new(request).encode(ffi::ENCODING_PROTOBUF)
        else {
            panic!("binary driver route encoding failed");
        };
        assert!(
            packet.message.len() <= ffi::BINARY_MAX_ROUTE,
            "binary driver route too large"
        );
        let route = Route {
            schema,
            preferred: preferred_provider,
            header: packet.message,
            begin,
            finish,
        };
        assert!(
            self.1.insert(handle, route).is_none(),
            "duplicate binary driver {handle}"
        );
    }
}

impl<B: BundleAuthor> rt::BinaryDriver for Generation<B> {
    fn transform<'a>(
        &'a self,
        handle: u64,
        schema: &[u8; 32],
        provider: Option<&str>,
        payload: &'a [u8],
    ) -> Res<rt::BinaryStep<'a>> {
        let grants = &self.2.0.get().ok_or(PRECOND)?.granted;
        ok(
            grants.iter().any(|g| {
                g.interface_id == directory::ID && g.revision >= directory::INVOKE.id.since
            }),
            DENIED,
        )?;
        let route = self.4.1.get(&handle).ok_or(UNIMPL)?;
        ok(
            self.4.0.contains_key(&driver::ID)
                && self
                    .3
                    .get(&driver::ID)
                    .is_some_and(|hs| hs.contains(&handle))
                && !lock(&self.2.2).contains(&handle),
            NOT_FOUND,
        )?;
        ok(&route.schema == schema, INVALID)?;
        match provider {
            None => Ok((&route.header, (route.begin)(payload)?)),
            Some(id) => {
                ok(route.preferred.as_deref().is_none_or(|v| v == id), INVALID)?;
                Ok((&[], (route.finish)(id, payload)?))
            }
        }
    }
}
