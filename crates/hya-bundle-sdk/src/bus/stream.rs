//! Bidirectional streaming over host-owned Slab Conduits for `CapabilityDirectory 16@2`.

use crate::bus::client::{Match, available_v2};
use crate::conduit::{
    CONDUIT_RECORD_DATA, Conduit, ConduitBatch, ConduitConfig, ConduitPushBatchResult,
    ConduitRecord, DELIVERY_CONFLATABLE, DELIVERY_DROPPABLE, DELIVERY_LOSSLESS_ORDERED,
};
use crate::dispatch::host::capability_directory as directory;
use crate::status::{STATUS_CLOSED, STATUS_DATA_LOSS};
use crate::wire::CapabilitySpec as Spec;
use crate::wire::host::OpenBusStreamRequest;
use crate::{CallContext, INVALID, Packet, Res, UNIMPL, ok};

/// Target selector for [`open_stream`].
#[derive(Clone, Copy, Debug)]
pub enum StreamTarget<'a> {
    /// Open a stream to the active owner of a unified mount point (`hya.<kind>/<target>` or `<ns>/<op>`).
    Point(&'a str),
    /// Open a stream to a specific provider on a unified mount point.
    PointOn {
        /// Target mount point.
        point: &'a str,
        /// Explicit provider bundle ID.
        preferred: &'a str,
    },
    /// Open a stream to a typed capability contract.
    Contract {
        /// Exact contract specification.
        exact: &'a Spec,
        /// Optional explicit provider bundle ID.
        preferred: Option<&'a str>,
    },
}

/// Active bidirectional bus stream backed by host-owned Slab Conduits.
pub struct BusStream<'a> {
    stream_id: u64,
    served_by: Match,
    send: Conduit<'a>,
    recv: Conduit<'a>,
}

impl<'a> BusStream<'a> {
    /// Host-assigned stream identifier.
    #[must_use]
    pub fn stream_id(&self) -> u64 {
        self.stream_id
    }

    /// Provider serving this stream.
    #[must_use]
    pub fn served_by(&self) -> &Match {
        &self.served_by
    }

    /// Outbound bundle-to-host conduit.
    #[must_use]
    pub fn send_conduit(&self) -> &Conduit<'a> {
        &self.send
    }

    /// Inbound host-to-bundle conduit.
    #[must_use]
    pub fn recv_conduit(&self) -> &Conduit<'a> {
        &self.recv
    }

    /// Send a single data frame over the outbound conduit.
    pub async fn send_frame(
        &self,
        session_id: u64,
        seq: u64,
        payload: Vec<u8>,
    ) -> Res<ConduitPushBatchResult> {
        let mut batch = ConduitBatch::with_capacity(1);
        batch.push_back(ConduitRecord {
            kind: CONDUIT_RECORD_DATA,
            flags: 0,
            session_id,
            stream_id: self.stream_id,
            conflation_key: 0,
            seq,
            payload,
        });
        self.send.push(&mut batch).await
    }

    /// Receive up to `cap` inbound frames from the peer.
    pub async fn recv_batch(&self, session_id: u64, cap: usize) -> Res<ConduitBatch> {
        self.recv.read(session_id, cap).await
    }

    /// Close both directions and return `(undelivered_send, undelivered_recv)`.
    ///
    /// The host closes a direction when the peer stops. Such a direction counts
    /// as zero undelivered. Any other error is returned after both attempts.
    pub fn close(&self) -> Res<(u64, u64)> {
        let close = |conduit: &Conduit<'_>| match conduit.close() {
            Err(error) if error.code == STATUS_CLOSED => Ok(0),
            closed => closed,
        };
        let (send, recv) = (close(&self.send), close(&self.recv));
        Ok((send?, recv?))
    }
}

fn proto_delivery_class(delivery_class: u32) -> i32 {
    match delivery_class {
        DELIVERY_LOSSLESS_ORDERED => crate::wire::DeliveryClass::LosslessOrdered as i32,
        DELIVERY_CONFLATABLE => crate::wire::DeliveryClass::Conflatable as i32,
        DELIVERY_DROPPABLE => crate::wire::DeliveryClass::Droppable as i32,
        _ => crate::wire::DeliveryClass::Unspecified as i32,
    }
}

/// Open a bidirectional bus stream with empty metadata.
pub async fn open_stream<'a>(
    ctx: &'a CallContext<'a>,
    target: StreamTarget<'_>,
    cfg: ConduitConfig,
) -> Res<BusStream<'a>> {
    open_stream_with_metadata(ctx, target, cfg, Vec::new()).await
}

/// Open a bidirectional bus stream with optional opaque handshake metadata.
pub async fn open_stream_with_metadata<'a>(
    ctx: &'a CallContext<'a>,
    target: StreamTarget<'_>,
    cfg: ConduitConfig,
    metadata: Vec<u8>,
) -> Res<BusStream<'a>> {
    ok(available_v2(ctx), UNIMPL)?;
    let (exact, preferred_provider, mount_point) = match target {
        StreamTarget::Point(point) => {
            ok(!point.is_empty(), INVALID)?;
            (None, None, Some(point.to_owned()))
        }
        StreamTarget::PointOn { point, preferred } => {
            ok(!point.is_empty() && !preferred.is_empty(), INVALID)?;
            (None, Some(preferred.to_owned()), Some(point.to_owned()))
        }
        StreamTarget::Contract { exact, preferred } => {
            (Some(exact.clone()), preferred.map(str::to_owned), None)
        }
    };
    let response = ctx
        .host()
        .call(
            directory::OPEN_STREAM,
            Packet::new(OpenBusStreamRequest {
                exact: exact.clone(),
                preferred_provider: preferred_provider.clone(),
                mount_point,
                delivery_class: proto_delivery_class(cfg.delivery_class),
                session_byte_cap: cfg.session_byte_cap,
                global_byte_cap: cfg.global_byte_cap,
                session_record_cap: u32::try_from(cfg.session_record_cap).unwrap_or(u32::MAX),
                global_record_cap: u32::try_from(cfg.global_record_cap).unwrap_or(u32::MAX),
                metadata,
            }),
        )
        .await?;
    let msg = response.message;
    let row = msg.served_by.ok_or(STATUS_DATA_LOSS)?;
    ok(
        !row.provider.is_empty()
            && preferred_provider
                .as_deref()
                .is_none_or(|id| id == row.provider),
        STATUS_DATA_LOSS,
    )?;
    if let Some(expected) = &exact {
        ok(row.spec.as_ref() == Some(expected), STATUS_DATA_LOSS)?;
    }
    let send_ref = msg.send_conduit.ok_or(STATUS_DATA_LOSS)?;
    let recv_ref = msg.recv_conduit.ok_or(STATUS_DATA_LOSS)?;
    ok(send_ref.id != 0 && recv_ref.id != 0, STATUS_DATA_LOSS)?;
    let send = ctx.conduit(send_ref.id)?;
    let recv = ctx.conduit(recv_ref.id)?;
    Ok(BusStream {
        stream_id: msg.stream_id,
        served_by: Match {
            provider: row.provider,
            spec: row.spec.unwrap_or_default(),
        },
        send,
        recv,
    })
}
