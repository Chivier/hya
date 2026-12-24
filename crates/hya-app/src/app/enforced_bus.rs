//! The bus policy that a server started now would enforce, for callers without one.
use std::collections::BTreeMap;

use super::config::BusConfigFile;
use super::config::bus_policy::EnforcedRoute;
use crate::engine::mount_table::MountPolicyOverride;

/// The routes a server started now would enforce for `config`, including
/// `$HYA_BUS_POLICY`. A running host reports its own through
/// `InstalledBundleRefresh::bus_routes`.
#[must_use]
pub fn enforced_routes(config: &BusConfigFile) -> Vec<EnforcedRoute> {
    #[cfg(all(unix, feature = "native-v3"))]
    {
        let policy = super::host_runtime::bus::Policy::from_env();
        policy.apply_config(config.clone());
        policy.snapshot().routes()
    }
    // Without native bundles there is no bus caller, and no policy file is read.
    #[cfg(not(all(unix, feature = "native-v3")))]
    {
        let (deny, rest): (Vec<_>, Vec<_>) = config
            .routes
            .iter()
            .rev()
            .partition(|r| r.action == super::config::BusRouteAction::Deny);
        deny.into_iter()
            .chain(rest)
            .map(|r| EnforcedRoute {
                caller: r.caller.clone(),
                target: r.target.clone(),
                action: r.action,
                source: "config",
            })
            .collect()
    }
}

/// The mount policies a server started now would apply for `config`, including
/// `$HYA_BUS_POLICY`.
#[must_use]
pub fn enforced_mounts(config: &BusConfigFile) -> BTreeMap<String, MountPolicyOverride> {
    #[cfg(all(unix, feature = "native-v3"))]
    {
        let policy = super::host_runtime::bus::Policy::from_env();
        policy.apply_config(config.clone());
        policy.snapshot().mount_policies()
    }
    #[cfg(not(all(unix, feature = "native-v3")))]
    super::config::bus_policy::mount_overrides(config)
}
