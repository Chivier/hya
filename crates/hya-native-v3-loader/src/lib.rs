//! Compatibility paths for existing users of the combined native v3 API.
//! New applications can use hya-native-v3-host without the conformance runner.

/// Loading API and the optional verification step exposed by the original host.
pub mod tool_loader {
    #[cfg(unix)]
    pub use hya_abi_v3_conformance::conformance;
    pub use hya_native_v3_host::tool_loader::*;
}

#[cfg(all(test, unix))]
mod tests {
    use super::tool_loader::{Slab, conformance};
    use hya_abi_v3_conformance::Slab as RunnerSlab;

    #[test]
    fn loading_and_verification_share_the_same_payload_type() {
        let payload: Slab = RunnerSlab::new(7, Box::new([1, 2, 3]));
        assert_eq!(payload.bytes(), &[1, 2, 3]);
        let _: hya_abi_v3_conformance::conformance::HostProfile = conformance::HostProfile::Full;
    }
}
