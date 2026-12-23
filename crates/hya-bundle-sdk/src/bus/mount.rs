//! Unified mount declaration builder for Native ABI v3 rev 2 bundles.

use crate::dispatch::bundle::capability_provider as provider;
use crate::bus_mount::{ExecutionMode, MountTopology};
use crate::wire::CapabilitySpec as Spec;
use crate::wire::handshake::{CapabilityOffer, DescribeResponse, Export, MountOffer};

/// Builder for a single [`MountOffer`] declared during [`crate::BundleAuthor::describe`].
#[derive(Clone, Debug)]
pub struct MountBuilder {
    handle: u64,
    point: String,
    name: Option<String>,
    topology: MountTopology,
    mode: ExecutionMode,
    spec: Option<Spec>,
    replaces: Vec<String>,
    before: Vec<String>,
    after: Vec<String>,
    needs_start: bool,
    supports_stream: bool,
}

impl MountBuilder {
    fn new(point: impl Into<String>, handle: u64, topology: MountTopology) -> Self {
        Self {
            handle,
            point: point.into(),
            name: None,
            topology,
            mode: ExecutionMode::Scoped,
            spec: None,
            replaces: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
            needs_start: false,
            supports_stream: false,
        }
    }

    /// Declare an `ExclusiveStack` mount (tools, APIs, providers, URIs, drivers, custom contracts).
    #[must_use]
    pub fn exclusive(point: impl Into<String>, handle: u64) -> Self {
        Self::new(point, handle, MountTopology::ExclusiveStack)
    }

    /// Declare an `OrderedPipeline` mount (intercept hooks, rewriters, post-write normalizers).
    #[must_use]
    pub fn pipeline(point: impl Into<String>, handle: u64) -> Self {
        Self::new(point, handle, MountTopology::OrderedPipeline)
    }

    /// Declare a `FanOut` broadcast mount (observe-only hooks and event subscribers).
    #[must_use]
    pub fn fan_out(point: impl Into<String>, handle: u64) -> Self {
        Self::new(point, handle, MountTopology::FanOut)
    }

    /// Mark this mount as `Pure` (`EXECUTE_ONLY`, eligible for synchronous C fast paths).
    #[must_use]
    pub fn pure_mode(mut self) -> Self {
        self.mode = ExecutionMode::Pure;
        self
    }

    /// Mark this mount as `Scoped` (session-scoped callbacks and prepared event minting).
    #[must_use]
    pub fn scoped_mode(mut self) -> Self {
        self.mode = ExecutionMode::Scoped;
        self
    }

    /// Declare peers or `"builtin"` explicitly replaced in an `ExclusiveStack`.
    #[must_use]
    pub fn replaces<I, S>(mut self, targets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.replaces.extend(targets.into_iter().map(Into::into));
        self
    }

    /// Declare peers this mount must run before in an `OrderedPipeline`.
    #[must_use]
    pub fn before<I, S>(mut self, peers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.before.extend(peers.into_iter().map(Into::into));
        self
    }

    /// Declare peers this mount must run after in an `OrderedPipeline`.
    #[must_use]
    pub fn after<I, S>(mut self, peers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.after.extend(peers.into_iter().map(Into::into));
        self
    }

    /// Attach a typed capability contract specification (`<ns>/<op>` mounts).
    #[must_use]
    pub fn contract(mut self, spec: Spec) -> Self {
        self.spec = Some(spec);
        self
    }

    /// Require `Service.Start` to complete before requests dispatch to this mount.
    #[must_use]
    pub fn needs_start(mut self) -> Self {
        self.needs_start = true;
        self
    }

    /// Advertise bidirectional streaming support (`CapabilityProvider.OpenStream`).
    #[must_use]
    pub fn with_streams(mut self) -> Self {
        self.supports_stream = true;
        self
    }

    /// Override the exported handler name (defaults to the mount point string).
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Finalize this builder into a wire [`MountOffer`].
    #[must_use]
    pub fn build(self) -> MountOffer {
        MountOffer {
            handle: self.handle,
            point: self.point,
            topology: self.topology.to_proto_u32(),
            mode: self.mode.to_proto_u32(),
            spec: self.spec,
            replaces: self.replaces,
            before: self.before,
            after: self.after,
            needs_start: self.needs_start,
            supports_stream: self.supports_stream,
        }
    }
}

/// Register a unified mount offer on `desc`, ensuring its `CapabilityProvider` export is present.
pub fn mount(desc: &mut DescribeResponse, offer: MountBuilder) {
    desc.bus_attachments = true;
    let export_name = offer.name.clone().unwrap_or_else(|| offer.point.clone());
    let wire_offer = offer.build();
    let has_export = desc
        .exports
        .iter()
        .any(|e| e.interface_id == provider::ID && e.handle == wire_offer.handle);
    if !has_export {
        desc.exports.push(Export {
            interface: "hya.native.v3.bundle.CapabilityProvider".into(),
            interface_id: provider::ID,
            revision: provider::REVISION,
            name: export_name,
            handle: wire_offer.handle,
            ..Default::default()
        });
    }
    if let Some(spec) = wire_offer.spec.clone() {
        let already = desc
            .capability_offers
            .iter()
            .any(|o| o.handle == wire_offer.handle && o.spec.as_ref() == Some(&spec));
        if !already {
            desc.capability_offers.push(CapabilityOffer {
                handle: wire_offer.handle,
                spec: Some(spec),
                needs_start: wire_offer.needs_start,
            });
        }
    }
    desc.mount_offers.push(wire_offer);
}
