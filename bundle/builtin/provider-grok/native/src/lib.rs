//! `hya/provider-grok`: the Grok Build CLI chat proxy provider kind
//! (`kind: grok-build`) with its OAuth login (`--type grok-build`).

use std::sync::Arc;

use hya_provider_openai_core::codec::{
    Protocol,
    abi::{ProviderBundle, Providers},
};

mod oauth;
mod protocol;

pub use oauth::GrokAuthFlow;
pub use protocol::GrokBuildProtocol;

/// The provider kinds exported by this bundle.
pub struct BundleProviders;
/// ABI v3 implementation for the exported provider kinds.
pub type Bundle = ProviderBundle<BundleProviders>;

impl Providers for BundleProviders {
    type Auth = GrokAuthFlow;

    fn protocols(version: &str) -> Vec<Arc<dyn Protocol>> {
        vec![Arc::new(GrokBuildProtocol::new(version))]
    }
}

hya_bus::export_native_bundle_v3!(Bundle, id = "hya/provider-grok", version = "0.2.8");

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "../../../provider-openai/native/core/tests/support/parity.rs"]
mod parity;

#[cfg(test)]
#[tokio::test]
async fn golden_grok_build_abi_v2_parity() {
    parity::assert_parity::<Bundle>(
        "grok-build",
        1,
        include_str!("../../../provider-openai/native/core/tests/golden/grok-build.json"),
    )
    .await;
}
