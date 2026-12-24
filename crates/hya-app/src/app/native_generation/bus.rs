//! Validate published capabilities at negotiation, before binding a live host.
use crate::engine::hya_bus::{self as bus, Error, Spec};
use hya_native_v3_wire::{
    dispatch::bundle::{capability_provider, service},
    wire::{self as w, handshake::DescribeResponse},
};
use std::collections::{HashMap, HashSet};

pub(in crate::app) fn write_spec(s: Spec) -> w::CapabilitySpec {
    w::CapabilitySpec {
        namespace: s.namespace,
        operation: s.operation,
        major: s.major,
        revision: s.revision,
        schema_sha256: s.schema_sha256.to_vec(),
    }
}

pub(in crate::app) fn read_spec(s: w::CapabilitySpec) -> Result<Spec, Error> {
    let spec = Spec {
        namespace: s.namespace,
        operation: s.operation,
        major: s.major,
        revision: s.revision,
        schema_sha256: s.schema_sha256.try_into().map_err(|_| Error::Invalid)?,
    };
    spec.validate()?;
    Ok(spec)
}

const INTERFACE: &str = "hya.native.v3.bundle.CapabilityProvider";

pub(crate) fn validate(d: &DescribeResponse, apis: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        d.capability_offers
            .len()
            .saturating_add(d.mount_offers.len())
            <= bus::MAX_OFFERS * 2,
        "too many hya-bus offers"
    );
    let mut exported = HashSet::new();
    let mut names = HashSet::new();
    for e in d
        .exports
        .iter()
        .filter(|e| e.interface_id == capability_provider::ID || e.interface == INTERFACE)
    {
        anyhow::ensure!(
            apis && e.interface == INTERFACE
                && e.interface_id == capability_provider::ID
                && (1..=capability_provider::REVISION).contains(&e.revision)
                && e.handle != 0
                && !e.name.trim().is_empty()
                && names.insert(&e.name)
                && exported.insert(e.handle),
            "invalid hya-bus export"
        );
    }
    let mut declared = HashSet::new();
    let mut keys = HashMap::new();
    let mut mounted = HashSet::new();
    let mut points = HashSet::new();
    let has_service = d.exports.iter().any(|e| {
        e.interface == "hya.native.v3.bundle.Service"
            && (e.interface_id == 0 || e.interface_id == service::ID)
    });
    for row in &d.capability_offers {
        let spec = read_spec(row.spec.clone().ok_or(Error::Invalid)?)?;
        let key = (spec.namespace, spec.operation, spec.major, spec.revision);
        anyhow::ensure!(
            exported.contains(&row.handle)
                && (!row.needs_start || has_service)
                && keys.insert(key, (row.handle, spec.schema_sha256)).is_none(),
            "invalid or repeated hya-bus contract"
        );
        declared.insert(row.handle);
    }
    for row in &d.mount_offers {
        use hya_domain::domain::bus_mount::{ExecutionMode, MountPoint, MountTopology};
        let point = MountPoint::parse(&row.point)
            .map_err(|e| anyhow::anyhow!("invalid mount offer point: {e}"))?;
        anyhow::ensure!(
            MountTopology::from_proto_u32(row.topology).is_some()
                && ExecutionMode::from_proto_u32(row.mode).is_some()
                && (!row.needs_start || has_service),
            "invalid hya-bus mount offer `{point}`"
        );
        if let Some(raw_spec) = &row.spec {
            let spec = read_spec(raw_spec.clone())?;
            let key = (spec.namespace, spec.operation, spec.major, spec.revision);
            // The SDK also lists a contract mount in `capability_offers`, so that
            // hosts from before mount offers can still discover the contract.
            anyhow::ensure!(
                exported.contains(&row.handle)
                    && keys
                        .get(&key)
                        .is_none_or(|own| *own == (row.handle, spec.schema_sha256))
                    && mounted.insert(key),
                "invalid or repeated hya-bus mount contract `{point}`"
            );
            declared.insert(row.handle);
        }
        if matches!(point, MountPoint::System { .. }) {
            anyhow::ensure!(
                points.insert(row.point.as_str()),
                "repeated hya-bus mount offer `{point}`"
            );
        }
        if row.spec.is_none() && exported.contains(&row.handle) {
            declared.insert(row.handle);
        }
    }
    anyhow::ensure!(exported == declared, "hya-bus export is missing a contract");
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::wire::{
        CapabilitySpec,
        handshake::{CapabilityOffer, Export, MountOffer},
    };

    fn sample() -> DescribeResponse {
        DescribeResponse {
            exports: vec![Export {
                interface: INTERFACE.into(),
                interface_id: capability_provider::ID,
                revision: 1,
                name: "normalize".into(),
                handle: 42,
                ..Default::default()
            }],
            capability_offers: vec![CapabilityOffer {
                handle: 42,
                needs_start: false,
                spec: Some(CapabilitySpec {
                    namespace: "demo/text".into(),
                    operation: "normalize".into(),
                    major: 1,
                    revision: 1,
                    schema_sha256: vec![9; 32],
                }),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn validates_ownership_export_shape_and_start_dependency() {
        let mut desc = sample();
        assert!(validate(&desc, true).is_ok());
        assert!(validate(&desc, false).is_err());
        desc.exports[0].interface_id = 0;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers[0].handle = 91;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers[0].needs_start = true;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers
            .push(desc.capability_offers[0].clone());
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers[0].spec = None;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers.clear();
        assert!(validate(&desc, true).is_err());
    }

    /// The rows `hya_bundle_sdk::bus::mount` writes for one mount.
    fn mounted(point: &str, contract: bool) -> DescribeResponse {
        let mut desc = sample();
        if !contract {
            desc.capability_offers.clear();
        }
        desc.mount_offers.push(MountOffer {
            handle: 42,
            point: point.into(),
            topology: 1,
            mode: 2,
            spec: desc.capability_offers.first().and_then(|o| o.spec.clone()),
            ..Default::default()
        });
        desc
    }

    #[test]
    fn accepts_system_and_contract_mounts_from_the_sdk() {
        assert!(validate(&mounted("hya.api/demo", false), true).is_ok());
        assert!(validate(&mounted("hya.events/demo", false), true).is_ok());
        let desc = mounted("demo/text/normalize", true);
        assert!(validate(&desc, true).is_ok());

        let mut repeated = mounted("hya.api/demo", false);
        repeated.mount_offers.push(repeated.mount_offers[0].clone());
        assert!(validate(&repeated, true).is_err());

        // One contract revision cannot have two mounts, handles or schemas.
        let mut twice = desc.clone();
        twice.mount_offers.push(desc.mount_offers[0].clone());
        assert!(validate(&twice, true).is_err());
        let mut split = desc.clone();
        split.exports.push(Export {
            name: "other".into(),
            handle: 43,
            ..split.exports[0].clone()
        });
        split.mount_offers[0].handle = 43;
        assert!(validate(&split, true).is_err());
        let mut schema = desc;
        if let Some(spec) = &mut schema.mount_offers[0].spec {
            spec.schema_sha256 = vec![8; 32];
        }
        assert!(validate(&schema, true).is_err());
        assert!(validate(&mounted("hya.unknown/demo", false), true).is_err());
    }
}
