//! Limits and time budgets of a stream, shared by both sides that open one.
use std::time::Duration;

use crate::engine::hya_bus::{CallContext, Error, StreamLimits};
use crate::plugin::BUS_STREAM_RECORD_BYTES;
#[cfg(test)]
use crate::plugin::messages::DEFAULT_BUS_STREAM_CREDIT_WINDOW;
use crate::tool_loader::BusContext;
use hya_native_v3_wire::{
    ffi::*,
    wire::{self as w, host as h},
};

/// How long a provider may take to accept a stream.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Time for the provider to accept, within the caller's own deadline.
pub(super) fn accept_budget(ctx: &CallContext) -> Result<Duration, Error> {
    match lifetime(ctx).remaining() {
        Some(Duration::ZERO) => Err(Error::Deadline),
        left => Ok(left.map_or(ACCEPT_TIMEOUT, |left| left.min(ACCEPT_TIMEOUT))),
    }
}

/// Zero asks for the host's default, and other values are clamped. A conduit
/// needs room for two full sessions, so that one cannot block the others.
pub(super) fn stream_limits(req: &h::OpenBusStreamRequest) -> StreamLimits {
    const SESSION_BYTES: u64 = 1024 * 1024;
    const MAX_SESSION_BYTES: u64 = 16 * SESSION_BYTES;
    const SESSION_RECORDS: u32 = 256;
    const MAX_SESSION_RECORDS: u32 = 4096;
    let or = |value: u64, default: u64| if value == 0 { default } else { value };
    let bytes = or(req.session_byte_cap, SESSION_BYTES).clamp(1024, MAX_SESSION_BYTES);
    let records = or(req.session_record_cap.into(), SESSION_RECORDS.into())
        .clamp(16, MAX_SESSION_RECORDS.into()) as u32;
    StreamLimits {
        delivery_class: match req.delivery_class {
            1..=3 => req.delivery_class as u32,
            _ => DELIVERY_LOSSLESS_ORDERED,
        },
        session_bytes: bytes,
        total_bytes: req.global_byte_cap.clamp(2 * bytes, 4 * MAX_SESSION_BYTES),
        session_records: records as usize,
        total_records: req
            .global_record_cap
            .clamp(2 * records, 4 * MAX_SESSION_RECORDS) as usize,
    }
}

pub(super) fn conduit(limits: &StreamLimits, direction: u32) -> ConduitConfig {
    ConduitConfig {
        struct_size: size_of::<ConduitConfig>() as u32,
        direction,
        delivery_class: limits.delivery_class,
        record_kind: CONDUIT_RECORD_DATA,
        session_byte_cap: limits.session_bytes,
        global_byte_cap: limits.total_bytes,
        session_record_cap: limits.session_records,
        global_record_cap: limits.total_records,
    }
}

/// Advertise records that every kind of provider can carry. The caller does not
/// know which kind accepted its stream.
pub(super) fn conduit_ref(limits: &StreamLimits) -> w::ConduitRef {
    w::ConduitRef {
        id: 0,
        conduit_cap: limits.total_bytes,
        max_record_bytes: (limits.session_bytes - size_of::<ConduitRecordHeader>() as u64)
            .min(BUS_STREAM_RECORD_BYTES as u64),
    }
}

/// Frames that a process may send ahead of the caller's reads. In-flight bytes
/// are bounded separately by `limits.total_bytes` via dual byte + frame credit.
#[cfg(test)]
pub(super) fn process_credit(limits: &StreamLimits) -> u32 {
    crate::app::process_bus::process_frame_credit(limits)
}

/// Byte budget advertised alongside [`process_credit`] for dual flow control.
#[cfg(test)]
pub(super) fn process_byte_credit(limits: &StreamLimits) -> u64 {
    crate::app::process_bus::process_byte_credit(limits)
}

pub(super) fn lifetime(ctx: &CallContext) -> BusContext {
    BusContext {
        session: Some(ctx.session),
        cancel: ctx.cancel.clone(),
        deadline_mono_ns: ctx.deadline_mono_ns,
        layer: None,
        call_chain: ctx.call_chain.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_requested_limit_gives_a_valid_conduit() {
        let zero = stream_limits(&h::OpenBusStreamRequest::default());
        assert_eq!(zero.delivery_class, DELIVERY_LOSSLESS_ORDERED);
        assert_eq!((zero.session_bytes, zero.session_records), (1 << 20, 256));
        let equal = h::OpenBusStreamRequest {
            session_byte_cap: 4096,
            global_byte_cap: 4096,
            session_record_cap: 32,
            global_record_cap: 32,
            ..Default::default()
        };
        let most = h::OpenBusStreamRequest {
            session_byte_cap: u64::MAX,
            global_byte_cap: u64::MAX,
            session_record_cap: u32::MAX,
            global_record_cap: u32::MAX,
            ..Default::default()
        };
        assert_eq!(stream_limits(&equal).total_bytes, 8192);
        for limits in [zero, stream_limits(&equal), stream_limits(&most)] {
            assert!(limits.session_bytes <= limits.total_bytes / 2);
            assert!(limits.session_records <= limits.total_records / 2);
            let advertised = conduit_ref(&limits).max_record_bytes;
            assert!(advertised > 0 && advertised < limits.session_bytes);
            assert!(advertised <= BUS_STREAM_RECORD_BYTES as u64);
            let credit = process_credit(&limits);
            assert!((16..=DEFAULT_BUS_STREAM_CREDIT_WINDOW).contains(&credit));
            assert_eq!(process_byte_credit(&limits), limits.total_bytes);
            assert!(advertised <= process_byte_credit(&limits) / 2);
        }
        assert_eq!(
            process_credit(&stream_limits(&h::OpenBusStreamRequest::default())),
            DEFAULT_BUS_STREAM_CREDIT_WINDOW
        );
        let small = h::OpenBusStreamRequest {
            session_byte_cap: 1024,
            global_byte_cap: u64::MAX,
            ..Default::default()
        };
        assert_eq!(
            process_credit(&stream_limits(&small)),
            DEFAULT_BUS_STREAM_CREDIT_WINDOW
        );
    }
}
