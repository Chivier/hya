//! Inline and attached representations of a single capability invocation.
//! Discovery and the routing fields always use the ordinary control frame.

use super::CodecAttachment;
use super::{CallError, Packet};
use crate::ffi::{BINARY_MAX_PAYLOAD, BUS_MAX_PAYLOAD, MEDIA_OPAQUE, STATUS_RESOURCE_EXHAUSTED};
use crate::wire::{bundle, host};

/// The four capability envelopes share one payload convention.
pub trait Envelope {
    /// The complete business payload, empty while stored out of band.
    fn payload(&mut self) -> &mut Vec<u8>;
}

macro_rules! envelope {
    ($($t:ty),*) => {$(
        impl Envelope for $t {
            fn payload(&mut self) -> &mut Vec<u8> {
                &mut self.payload
            }
        }
    )*};
}

envelope!(
    host::InvokeCapabilityRequest,
    host::InvokeCapabilityResponse,
    bundle::ExecuteCapabilityRequest,
    bundle::ExecuteCapabilityResponse
);

/// Move large payloads into the packet's sole attachment before serializing
/// routing metadata. Small messages keep their original wire representation.
pub fn pack<M: Envelope, A: CodecAttachment>(message: M) -> Result<Packet<M, A>, CallError> {
    let mut packet = Packet::new(message);
    let body = packet.message.payload();
    if body.len() > BUS_MAX_PAYLOAD {
        return Err(STATUS_RESOURCE_EXHAUSTED.into());
    }
    if body.len() > BINARY_MAX_PAYLOAD {
        packet
            .attachments
            .push(A::borrowed(MEDIA_OPAQUE, std::mem::take(body)));
    }
    Ok(packet)
}

/// Validate the transport form and restore the complete bytes before dispatch.
/// Reject mixed representations, unsolicited attachments and oversized data.
pub fn unpack<M: Envelope, A: CodecAttachment>(mut packet: Packet<M, A>) -> Result<M, CallError> {
    let body = packet.message.payload();
    match packet.attachments.pop() {
        None if body.len() <= BINARY_MAX_PAYLOAD => {}
        Some(a)
            if packet.attachments.is_empty()
                && body.is_empty()
                && a.media() == MEDIA_OPAQUE
                && (BINARY_MAX_PAYLOAD + 1..=BUS_MAX_PAYLOAD).contains(&a.bytes().len()) =>
        {
            *body = a.into_bytes();
        }
        _ => return Err(STATUS_RESOURCE_EXHAUSTED.into()),
    }
    Ok(packet.message)
}
