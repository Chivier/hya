//! Native ABI v3 entry point for `hya/multi-agent`.

pub use hya_multi_agent_core::*;

hya_bus::export_native_bundle_v3!(MultiAgent, id = "hya/multi-agent", version = "0.2.10");

#[cfg(test)]
mod tests {
    use hya_bus::{BundleAuthor, wire::handshake::registration::Descriptor};

    #[test]
    fn cdylib_registers_multi_agent_extensions() {
        let descriptor = super::MultiAgent::new().describe();
        let mut tools = 0;
        let mut hooks = 0;
        let mut apis = 0;
        let mut reducers = 0;
        for registration in descriptor.registrations {
            match registration.descriptor {
                Some(Descriptor::Tool(_)) => tools += 1,
                Some(Descriptor::Hook(registration)) => {
                    hooks += 1;
                    assert_eq!(registration.declared_points, [super::contract::SPAWN_POINT]);
                }
                Some(Descriptor::Api(_)) => apis += 1,
                Some(Descriptor::Reducer(_)) => reducers += 1,
                _ => {}
            }
        }
        assert_eq!((tools, hooks, apis, reducers), (6, 1, 1, 1));
        assert_eq!(
            descriptor
                .exports
                .iter()
                .filter(|e| e.interface.ends_with(".Service"))
                .count(),
            1
        );
    }
}
