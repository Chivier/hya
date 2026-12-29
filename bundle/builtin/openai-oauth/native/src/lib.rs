//! Sign in with ChatGPT and the Responses protocol for ChatGPT plan usage.

use std::sync::Arc;

use hya_provider_openai_core::codec::{
    Protocol,
    abi::{ProviderBundle, Providers},
};

mod oauth;
mod protocol;

pub use oauth::ChatGptAuthFlow;
pub use protocol::ChatGptProtocol;

/// The ChatGPT plan provider exported by this bundle.
pub struct BundleProviders;
/// ABI v3 implementation for the ChatGPT plan provider.
pub type Bundle = ProviderBundle<BundleProviders>;

impl Providers for BundleProviders {
    type Auth = ChatGptAuthFlow;

    fn protocols(_: &str) -> Vec<Arc<dyn Protocol>> {
        vec![Arc::new(ChatGptProtocol::new())]
    }
}

hya_bus::export_native_bundle_v3!(Bundle, id = "hya/openai-oauth", version = "0.2.10");
