//! Handshake capability negotiation shared by the host loader and conformance runner.

use std::collections::HashSet;

use hya_native_v3_wire::wire::{
    self,
    handshake::{
        Deprecation, DescribeResponse, InterfaceGrant, NegotiateRequest, UnavailableInterface,
        UnavailableReason,
    },
};
use thiserror::Error;

/// Interface name for the deprecated `ExtensionRegistry` (interface_id 7).
const EXTENSION_REGISTRY_INTERFACE: &str = "hya.native.v3.host.ExtensionRegistry";
/// Release after which `ExtensionRegistry (7)` is scheduled for removal.
const EXTENSION_REGISTRY_REMOVED_AFTER: &str = "0.70.0";

/// Encodings supported by the Native ABI v3 host, in preference order.
pub const ENCODINGS: [wire::Encoding; 2] = [wire::Encoding::Protobuf, wire::Encoding::Protojson];

/// Failure returned when negotiating a bundle's declared handshake requirements.
#[derive(Debug, Error)]
pub enum NegotiateError {
    #[error("malformed {method} handshake manifest: {detail}")]
    Manifest {
        method: &'static str,
        detail: String,
    },
    #[error(
        "required interface {interface} revision {required} unavailable (host revision {available:?}, minimum host release {min_host_release}, status FAILED_PRECONDITION)"
    )]
    RequiredInterface {
        interface: String,
        required: u32,
        available: Option<u32>,
        min_host_release: String,
    },
}

fn manifest(method: &'static str, detail: impl Into<String>) -> NegotiateError {
    NegotiateError::Manifest {
        method,
        detail: detail.into(),
    }
}

/// Match a bundle's `DescribeResponse` against the host's offered interfaces.
pub fn negotiate(
    desc: &DescribeResponse,
    host_ifaces: &[(&str, u32, u32)],
    host_version: &str,
) -> Result<NegotiateRequest, NegotiateError> {
    let encodings: Vec<_> = ENCODINGS
        .iter()
        .filter(|e| desc.encodings.contains(&(**e as i32)))
        .map(|e| *e as i32)
        .collect();
    let encoding = *encodings
        .first()
        .ok_or_else(|| manifest("Describe", "no shared encoding"))?;
    let mut req = NegotiateRequest {
        host_version: host_version.into(),
        encoding,
        encodings,
        ..Default::default()
    };
    let mut seen = HashSet::new();
    for (required, r) in desc
        .requires
        .iter()
        .map(|i| (true, i))
        .chain(desc.optional.iter().map(|i| (false, i)))
    {
        let name = r.interface.as_str();
        if name.trim().is_empty() || r.min_revision == 0 || !seen.insert(name) {
            return Err(manifest(
                "Describe",
                format!("invalid or repeated requirement for {name:?}"),
            ));
        }
        let offer = host_ifaces
            .iter()
            .find_map(|&(i, id, rev)| (i == name).then_some((id, rev)));
        match offer {
            Some((id, rev)) if rev >= r.min_revision => {
                req.granted.push(InterfaceGrant {
                    interface: name.into(),
                    interface_id: id,
                    revision: rev,
                });
                if name == EXTENSION_REGISTRY_INTERFACE || id == 7 {
                    req.deprecations.push(Deprecation {
                        interface: EXTENSION_REGISTRY_INTERFACE.into(),
                        method_id: 0,
                        field_path: None,
                        removed_after: EXTENSION_REGISTRY_REMOVED_AFTER.into(),
                    });
                }
            }
            _ if required => {
                return Err(NegotiateError::RequiredInterface {
                    interface: name.into(),
                    required: r.min_revision,
                    available: offer.map(|(_, rev)| rev),
                    min_host_release: r.min_host_release.clone().unwrap_or_else(|| {
                        "unknown (this host does not offer the required revision)".into()
                    }),
                });
            }
            _ => req.unavailable.push(UnavailableInterface {
                interface: name.into(),
                reason: if offer.is_some() {
                    UnavailableReason::RevisionTooLow
                } else {
                    UnavailableReason::NotOffered
                } as i32,
                host_revision: offer.map_or(0, |(_, rev)| rev),
            }),
        }
    }
    Ok(req)
}
