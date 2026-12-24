//! `hya/provider-google`: the Gemini generateContent provider kind
//! (`kind: google`).

use std::sync::Arc;

use hya_provider_openai_core::codec::{
    Protocol,
    abi::{ProviderBundle, Providers},
};

mod protocol;

pub use protocol::{GoogleDecoder, GoogleProtocol, google_budget, google_thinking_level};

/// The provider kinds exported by this bundle.
pub struct BundleProviders;
/// ABI v3 implementation for the exported provider kinds.
pub type Bundle = ProviderBundle<BundleProviders>;

impl Providers for BundleProviders {
    type Auth = hya_provider_openai_core::codec::abi::NoAuth;

    fn protocols(_: &str) -> Vec<Arc<dyn Protocol>> {
        vec![Arc::new(GoogleProtocol)]
    }
}

hya_bus::export_native_bundle_v3!(Bundle, id = "hya/provider-google", version = "0.2.10");

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "../../../provider-openai/native/core/tests/support/parity.rs"]
mod parity;

#[cfg(test)]
#[tokio::test]
async fn golden_google_abi_v2_parity() {
    parity::assert_parity::<Bundle>(
        "google",
        1,
        include_str!("../../../provider-openai/native/core/tests/golden/google.json"),
    )
    .await;
}
