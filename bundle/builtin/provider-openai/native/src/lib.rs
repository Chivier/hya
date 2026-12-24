//! `hya/provider-openai` exports the OpenAI Responses provider (`kind: openai-response`).

use std::sync::Arc;

use hya_provider_openai_core::codec::{
    Protocol,
    abi::{NoAuth, ProviderBundle, Providers},
};

pub use hya_provider_openai_core::OpenAiResponsesProtocol;

/// The provider kinds exported by this bundle.
pub struct BundleProviders;
/// ABI v3 implementation for the exported provider kinds.
pub type Bundle = ProviderBundle<BundleProviders>;

impl Providers for BundleProviders {
    type Auth = NoAuth;

    fn protocols(_: &str) -> Vec<Arc<dyn Protocol>> {
        vec![Arc::new(OpenAiResponsesProtocol)]
    }
}

hya_bus::export_native_bundle_v3!(Bundle, id = "hya/provider-openai", version = "0.3.9");

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "../core/tests/support/parity.rs"]
mod parity;

#[cfg(test)]
#[tokio::test]
async fn golden_openai_response_abi_v2_parity() {
    parity::assert_parity::<Bundle>(
        "openai-response",
        1,
        include_str!("../core/tests/golden/openai-response.json"),
    )
    .await;
}
