use crate::conversion::decode_event;
use crate::dispatch::bundle::capability_provider as provider;
use crate::dispatch::host::capability_directory as directory;
use crate::status::STATUS_DATA_LOSS;
use crate::wire::handshake::{CapabilityOffer, DescribeResponse, Export, InterfaceRequirement};
use crate::wire::host::{
    CapabilityMatch, DiscoverCapabilitiesRequest, InvokeCapabilityRequest,
    InvokeCapabilityResponse, InvokeNextRequest,
};
use crate::{AttachmentData, CallContext, INVALID, Packet, Res, SessionId, UNIMPL, ok};

use crate::wire::CapabilitySpec as Spec;
use hya_native_v3_wire::rpc::bus as transport;

/// Maximum business payload per request or response, independent of encoding.
pub const MAX_PAYLOAD: usize = crate::ffi::BUS_MAX_PAYLOAD;

/// The reverse RPC requirement for `CapabilityDirectory` revision 1 (contract discover/invoke).
#[must_use]
pub fn requirement() -> InterfaceRequirement {
    InterfaceRequirement {
        interface: "hya.native.v3.host.CapabilityDirectory".into(),
        min_revision: directory::INVOKE.id.since,
        ..Default::default()
    }
}

/// The reverse RPC requirement for `CapabilityDirectory` revision 2
/// (unified mount points, `invoke_next`, `open_stream`, and `prepared_events`).
#[must_use]
pub fn requirement_v2() -> InterfaceRequirement {
    InterfaceRequirement {
        interface: "hya.native.v3.host.CapabilityDirectory".into(),
        min_revision: directory::REVISION,
        ..Default::default()
    }
}

/// Check whether revision 1 of `CapabilityDirectory` was granted to this instance.
#[must_use]
pub fn available(ctx: &CallContext<'_>) -> bool {
    ctx.has_interface(directory::ID, directory::INVOKE.id.since)
}

/// Check whether revision 2 of `CapabilityDirectory` (`invoke_next`, `open_stream`,
/// mount-point routing) was granted to this instance.
#[must_use]
pub fn available_v2(ctx: &CallContext<'_>) -> bool {
    ctx.has_interface(directory::ID, directory::REVISION)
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
    /// Revision and schema the provider advertised (empty for system mount points).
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

fn checked_mount(row: CapabilityMatch, preferred: Option<&str>) -> Res<Match> {
    ok(
        !row.provider.is_empty() && preferred.is_none_or(|id| id == row.provider),
        STATUS_DATA_LOSS,
    )?;
    Ok(Match {
        provider: row.provider,
        spec: row.spec.unwrap_or_default(),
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

    /// The unique highest revision or active owner, or `None` on a tie.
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

/// Discover active candidates mounted at a unified mount point (`hya.<kind>/<target>` or `<ns>/<op>`).
pub async fn discover_point(
    ctx: &CallContext<'_>,
    point: &str,
    preferred: Option<&str>,
) -> Res<Discovery> {
    ok(available_v2(ctx), UNIMPL)?;
    ok(!point.is_empty(), INVALID)?;
    let response = ctx
        .host()
        .call(
            directory::DISCOVER,
            Packet::new(DiscoverCapabilitiesRequest {
                accept: Vec::new(),
                preferred_provider: preferred.map(str::to_owned),
                mount_point: Some(point.to_owned()),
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
        .map(|row| checked_mount(row, preferred))
        .collect::<Res<_>>()?;
    let selected = response.message.selected_index.map(|i| i as usize);
    ok(
        selected.is_none_or(|idx| idx < matches.len()),
        STATUS_DATA_LOSS,
    )?;
    Ok(Discovery { matches, selected })
}

/// One host-minted prepared extension event returned by a scoped bus invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedEventGrant {
    /// Target session identifier.
    pub session: String,
    /// Decoded domain event ready to pass to `SessionStore.AppendBatch`.
    pub event: crate::Event,
    /// Single-use host capability token authorizing the write.
    pub capability: crate::wire::PreparedEventCapability,
}

/// One validated routing envelope. The caller must still decode its own payload.
#[derive(Debug)]
pub struct Reply {
    /// Actual provider and exact revision of this reply.
    pub served_by: Match,
    /// Bytes in the selected business contract's encoding.
    pub payload: Vec<u8>,
    /// Host-minted single-use prepared event grants returned by a scoped provider.
    pub prepared_events: Vec<PreparedEventGrant>,
}

fn decode_prepared_events(
    packet: &Packet<InvokeCapabilityResponse, AttachmentData>,
) -> Res<Vec<PreparedEventGrant>> {
    let mut out = Vec::with_capacity(packet.message.prepared_events.len());
    for entry in &packet.message.prepared_events {
        let session_id = entry
            .session
            .parse::<SessionId>()
            .map_err(|_| STATUS_DATA_LOSS)?;
        let raw_event = entry.event.clone().ok_or(STATUS_DATA_LOSS)?;
        let capability = entry.capability.ok_or(STATUS_DATA_LOSS)?;
        let event = decode_event(packet, session_id, raw_event).map_err(|_| STATUS_DATA_LOSS)?;
        out.push(PreparedEventGrant {
            session: entry.session.clone(),
            event,
            capability,
        });
    }
    Ok(out)
}

fn finish_reply(
    packet: Packet<InvokeCapabilityResponse, AttachmentData>,
    served_by: Match,
) -> Res<Reply> {
    let prepared_events = decode_prepared_events(&packet)?;
    Ok(Reply {
        served_by,
        payload: packet.message.payload,
        prepared_events,
    })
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
    let packet = transport::unpack_packet(reply).map_err(|_| STATUS_DATA_LOSS)?;
    let served_by = checked(
        packet.message.served_by.clone().ok_or(STATUS_DATA_LOSS)?,
        preferred,
        std::slice::from_ref(exact),
    )?;
    finish_reply(packet, served_by)
}

/// Invoke the active owner mounted at `point` (`hya.<kind>/<target>` or `<ns>/<op>`).
pub async fn invoke_point(ctx: &CallContext<'_>, point: &str, payload: Vec<u8>) -> Res<Reply> {
    invoke_point_on(ctx, point, None, payload).await
}

/// Invoke `point`, optionally pinning an explicit provider bundle ID.
pub async fn invoke_point_on(
    ctx: &CallContext<'_>,
    point: &str,
    preferred: Option<&str>,
    payload: Vec<u8>,
) -> Res<Reply> {
    ok(available_v2(ctx), UNIMPL)?;
    ok(!point.is_empty(), INVALID)?;
    let reply = ctx
        .host()
        .call(
            directory::INVOKE,
            transport::pack(InvokeCapabilityRequest {
                exact: None,
                preferred_provider: preferred.map(str::to_owned),
                payload,
                mount_point: Some(point.to_owned()),
            })?,
        )
        .await?;
    let packet = transport::unpack_packet(reply).map_err(|_| STATUS_DATA_LOSS)?;
    let served_by = checked_mount(
        packet.message.served_by.clone().ok_or(STATUS_DATA_LOSS)?,
        preferred,
    )?;
    finish_reply(packet, served_by)
}

/// Delegate down the active `ExclusiveStack` from the current call's cursor.
/// Inherits the caller's session, remaining deadline, cancellation token, and write fence.
pub async fn invoke_next(ctx: &CallContext<'_>, payload: Vec<u8>) -> Res<Reply> {
    ok(available_v2(ctx), UNIMPL)?;
    let reply = ctx
        .host()
        .call(
            directory::INVOKE_NEXT,
            transport::pack(InvokeNextRequest {
                payload,
                mount_point: None,
            })?,
        )
        .await?;
    let packet = transport::unpack_packet(reply).map_err(|_| STATUS_DATA_LOSS)?;
    let served_by = checked_mount(
        packet.message.served_by.clone().ok_or(STATUS_DATA_LOSS)?,
        None,
    )?;
    finish_reply(packet, served_by)
}
