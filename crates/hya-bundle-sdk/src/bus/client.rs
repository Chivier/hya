use crate::dispatch::bundle::capability_provider as provider;
use crate::dispatch::host::capability_directory as directory;
use crate::status::STATUS_DATA_LOSS;
use crate::wire::handshake::{CapabilityOffer, DescribeResponse, Export, InterfaceRequirement};
use crate::wire::host::{CapabilityMatch, DiscoverCapabilitiesRequest, InvokeCapabilityRequest};
use crate::{CallContext, INVALID, Packet, Res, UNIMPL, ok};

use crate::wire::CapabilitySpec as Spec;
use hya_native_v3_wire::rpc::bus as transport;
/// Maximum business payload per request or response, independent of encoding.
pub const MAX_PAYLOAD: usize = crate::ffi::BUS_MAX_PAYLOAD;

/// The reverse RPC requirement for the initial version of hya-bus.
#[must_use]
pub fn requirement() -> InterfaceRequirement {
    InterfaceRequirement {
        interface: "hya.native.v3.host.CapabilityDirectory".into(),
        min_revision: directory::INVOKE.id.since,
        ..Default::default()
    }
}

/// Check the grant of this particular instance. Execution is authorized per call.
#[must_use]
pub fn available(ctx: &CallContext<'_>) -> bool {
    ctx.has_interface(directory::ID, directory::INVOKE.id.since)
}

/// Export one endpoint and its supported exact revisions. Use a unique nonzero
/// handle and include `apis` in the manifest. The host validates the complete
/// description before publishing the bundle, including duplicate revisions.
pub fn offer(
    desc: &mut DescribeResponse,
    handle: u64,
    name: impl Into<String>,
    needs_start: bool,
    specs: impl IntoIterator<Item = Spec>,
) {
    desc.bus_attachments = true;
    desc.exports.push(Export {
        interface: "hya.native.v3.bundle.CapabilityProvider".into(),
        interface_id: provider::ID,
        revision: provider::REVISION,
        name: name.into(),
        handle,
        ..Default::default()
    });
    desc.capability_offers
        .extend(specs.into_iter().map(|spec| CapabilityOffer {
            handle,
            spec: Some(spec),
            needs_start,
        }));
}

/// Public identity and exact contract, with no generation-specific handles.
#[derive(Clone, Debug, PartialEq)]
pub struct Match {
    /// Logical bundle ID.
    pub provider: String,
    /// Revision and schema the provider advertised.
    pub spec: Spec,
}

fn checked(row: CapabilityMatch, preferred: Option<&str>, accepted: &[Spec]) -> Res<Match> {
    let spec = row.spec.ok_or(STATUS_DATA_LOSS)?;
    ok(
        !row.provider.is_empty()
            && preferred.is_none_or(|id| id == row.provider)
            && accepted.contains(&spec),
        STATUS_DATA_LOSS,
    )?;
    Ok(Match {
        provider: row.provider,
        spec,
    })
}

/// Visible matches for this caller and session. A tie requires an explicit choice.
#[derive(Debug, PartialEq)]
pub struct Discovery {
    matches: Vec<Match>,
    selected: Option<usize>,
}

impl Discovery {
    /// Candidates in snapshot order, independent of selection priority.
    #[must_use]
    pub fn matches(&self) -> &[Match] {
        &self.matches
    }

    /// The unique highest revision, or `None` if multiple providers tie.
    #[must_use]
    pub fn selected(&self) -> Option<&Match> {
        self.selected.map(|i| &self.matches[i])
    }
}

/// Look up one operation, accepting only the listed revisions and schema digests.
/// The host does not start providers as part of this query.
pub async fn discover(
    ctx: &CallContext<'_>,
    accept: &[Spec],
    preferred: Option<&str>,
) -> Res<Discovery> {
    ok(available(ctx), UNIMPL)?;
    ok((1..=8).contains(&accept.len()), INVALID)?;
    let response = ctx
        .host()
        .call(
            directory::DISCOVER,
            Packet::new(DiscoverCapabilitiesRequest {
                accept: accept.to_vec(),
                preferred_provider: preferred.map(str::to_owned),
                mount_point: None,
            }),
        )
        .await?;
    ok(
        response.attachments.is_empty() && (1..=32).contains(&response.message.matches.len()),
        STATUS_DATA_LOSS,
    )?;
    let matches: Vec<_> = response
        .message
        .matches
        .into_iter()
        .map(|row| checked(row, preferred, accept))
        .collect::<Res<_>>()?;
    let highest = matches
        .iter()
        .map(|m| m.spec.revision)
        .max()
        .ok_or(STATUS_DATA_LOSS)?;
    let mut top = matches
        .iter()
        .enumerate()
        .filter(|(_, m)| m.spec.revision == highest);
    let first = top.next().map(|(i, _)| i);
    let selected = first.filter(|_| top.next().is_none());
    ok(
        response.message.selected_index.map(|i| i as usize) == selected,
        STATUS_DATA_LOSS,
    )?;
    Ok(Discovery { matches, selected })
}

/// One validated routing envelope. The caller must still decode its own payload.
#[derive(Debug)]
pub struct Reply {
    /// Actual provider and exact revision of this reply.
    pub served_by: Match,
    /// Bytes in the selected business contract's encoding.
    pub payload: Vec<u8>,
}

/// Invoke one exact contract once. An explicit provider never falls back to a peer.
/// If the provider may change, omit the preference but retain the exact spec.
pub async fn invoke(
    ctx: &CallContext<'_>,
    exact: &Spec,
    preferred: Option<&str>,
    payload: Vec<u8>,
) -> Res<Reply> {
    ok(available(ctx), UNIMPL)?;
    let reply = ctx
        .host()
        .call(
            directory::INVOKE,
            transport::pack(InvokeCapabilityRequest {
                exact: Some(exact.clone()),
                preferred_provider: preferred.map(str::to_owned),
                payload,
                mount_point: None,
            })?,
        )
        .await?;
    let reply = transport::unpack(reply).map_err(|_| STATUS_DATA_LOSS)?;
    let served_by = checked(
        reply.served_by.ok_or(STATUS_DATA_LOSS)?,
        preferred,
        std::slice::from_ref(exact),
    )?;
    Ok(Reply {
        served_by,
        payload: reply.payload,
    })
}
