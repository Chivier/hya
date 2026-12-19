//! Public authoring interface for hya-bus.
//!
//! Call [discover] and [invoke] from the current [CallContext]. Providers
//! declare [offer] in their [BundleAuthor::describe] implementation. The
//! [bus] module, native SDK types, and registration macros are also available
//! here so bundles can migrate without a second copy of the transport.
//!
//! ```no_run
//! use hya_bus::{CallContext, CallError, Reply, Spec, discover, invoke, offer};
//! use hya_bus::wire::handshake::DescribeResponse;
//!
//! fn advertise(desc: &mut DescribeResponse, spec: Spec) {
//!     offer(desc, 1, "normalize", false, [spec]);
//! }
//!
//! async fn call(ctx: &CallContext<'_>, spec: Spec, payload: Vec<u8>)
//!     -> Result<Option<Reply>, CallError>
//! {
//!     let visible = discover(ctx, &[spec], None).await?;
//!     let Some(target) = visible.selected() else { return Ok(None) };
//!     invoke(ctx, &target.spec, Some(&target.provider), payload).await.map(Some)
//! }
//! ```

pub use hya_bundle_sdk::bus::*;
pub use hya_bundle_sdk::*;
