//! Shared mount helpers for native capability providers.
use hya_domain::domain::bus_mount::{MountPoint, SystemMountKind};

/// A tool runs through its own export, never through the bus.
pub(super) fn is_tool(point: &str) -> bool {
    matches!(
        MountPoint::parse(point),
        Ok(MountPoint::System {
            kind: SystemMountKind::Tool,
            ..
        })
    )
}
