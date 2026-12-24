//! Inline and attached representations of a single capability invocation.
//! Discovery and the routing fields always use the ordinary control frame.

use super::CodecAttachment;
use super::{CallError, Packet};
use crate::ffi::{BINARY_MAX_PAYLOAD, BUS_MAX_PAYLOAD, MEDIA_OPAQUE, STATUS_RESOURCE_EXHAUSTED};
use crate::wire::{bundle, host};

/// The capability envelopes share one payload convention.
pub trait Envelope {
    /// The complete business payload, empty while stored out of band.
    fn payload(&mut self) -> &mut Vec<u8>;

    /// Whether this envelope carries prepared event entries that reference
    /// JSON attachments in the enclosing packet.
    fn has_prepared_events(&self) -> bool {
        false
    }
}

impl Envelope for host::InvokeCapabilityRequest {
    fn payload(&mut self) -> &mut Vec<u8> {
        &mut self.payload
    }
}

impl Envelope for host::InvokeNextRequest {
    fn payload(&mut self) -> &mut Vec<u8> {
        &mut self.payload
    }
}

impl Envelope for host::InvokeCapabilityResponse {
    fn payload(&mut self) -> &mut Vec<u8> {
        &mut self.payload
    }

    fn has_prepared_events(&self) -> bool {
        !self.prepared_events.is_empty()
    }
}

impl Envelope for bundle::ExecuteCapabilityRequest {
    fn payload(&mut self) -> &mut Vec<u8> {
        &mut self.payload
    }
}

impl Envelope for bundle::ExecuteCapabilityResponse {
    fn payload(&mut self) -> &mut Vec<u8> {
        &mut self.payload
    }

    fn has_prepared_events(&self) -> bool {
        !self.prepared_event_offers.is_empty()
    }
}

/// Move large payloads into an opaque attachment before serializing routing
/// metadata, preserving any JSON attachments referenced by prepared events.
pub fn pack_packet<M: Envelope, A: CodecAttachment>(
    mut packet: Packet<M, A>,
) -> Result<Packet<M, A>, CallError> {
    if !packet.message.has_prepared_events() && !packet.attachments.is_empty() {
        return Err(STATUS_RESOURCE_EXHAUSTED.into());
    }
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

/// Move large payloads into the packet's sole attachment before serializing
/// routing metadata. Small messages keep their original wire representation.
pub fn pack<M: Envelope, A: CodecAttachment>(message: M) -> Result<Packet<M, A>, CallError> {
    pack_packet(Packet::new(message))
}

/// Validate the transport form and restore the complete bytes while keeping
/// any JSON attachments referenced by prepared events.
pub fn unpack_packet<M: Envelope, A: CodecAttachment>(
    mut packet: Packet<M, A>,
) -> Result<Packet<M, A>, CallError> {
    if !packet.message.has_prepared_events() {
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
        return Ok(packet);
    }
    let has_opaque_tail = packet
        .attachments
        .last()
        .is_some_and(|a| a.media() == MEDIA_OPAQUE);
    let body = packet.message.payload();
    if has_opaque_tail {
        let Some(a) = packet.attachments.pop() else {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        };
        if !body.is_empty()
            || !(BINARY_MAX_PAYLOAD + 1..=BUS_MAX_PAYLOAD).contains(&a.bytes().len())
        {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        *body = a.into_bytes();
    } else if body.len() > BINARY_MAX_PAYLOAD {
        return Err(STATUS_RESOURCE_EXHAUSTED.into());
    }
    Ok(packet)
}

/// Validate the transport form and restore the complete bytes before dispatch.
/// Reject mixed representations, unsolicited attachments and oversized data.
pub fn unpack<M: Envelope, A: CodecAttachment>(packet: Packet<M, A>) -> Result<M, CallError> {
    unpack_packet(packet).map(|p| p.message)
}
