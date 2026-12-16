//! SDK entry points keep packet type inference for callers of `Packet::new`.
//! All conversions, error mapping and text budgets live in [`crate::codec`].

use crate::bundle_runtime::AttachmentData;
use crate::codec;
pub use crate::codec::*;
use crate::domain as p;
use crate::rpc::{CallError, Packet};
use crate::wire::{self as w, host as h};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

type Request<M> = Packet<M, AttachmentData>;
type Result<T> = std::result::Result<T, CallError>;

/// Resolve a reference to its media tag and bytes.
pub fn attachment<'a, M>(pkt: &'a Request<M>, r: &w::AttachmentRef) -> Result<(u32, &'a [u8])> {
    codec::attachment(pkt, r)
}

/// Attach a serializable value as an exact JSON payload.
pub fn json<M>(pkt: &mut Request<M>, v: &impl Serialize) -> Result<w::AttachmentRef> {
    codec::json(pkt, v)
}

/// Read a JSON attachment, checking its media tag and reference.
pub fn decode_body<M, T: DeserializeOwned>(
    pkt: &Request<M>,
    r: &Option<w::AttachmentRef>,
) -> Result<Option<T>> {
    codec::decode_body(pkt, r)
}

/// Read an optional JSON attachment, `null` when absent.
pub fn body<M>(pkt: &Request<M>, r: &Option<w::AttachmentRef>) -> Result<Value> {
    codec::body(pkt, r)
}

/// Decode an event-log envelope in the enclosing packet's attachment scope.
pub fn decode_envelope<M>(pkt: &Request<M>, v: w::Envelope) -> Result<p::Envelope> {
    codec::decode_envelope(pkt, v)
}

/// Encode a log envelope and append any referenced attachments.
pub fn encode_envelope<M>(pkt: &mut Request<M>, v: &p::Envelope) -> Result<w::Envelope> {
    codec::encode_envelope(pkt, v)
}

/// Read the complete prepared asset model.
pub fn decode_bundle<M>(pkt: &Request<M>, b: &h::BundleDescriptor) -> Result<p::bundle::Bundle> {
    codec::decode_bundle(pkt, b)
}

/// Encode an event as its JSON body tagged with the event kind.
pub fn attached_event<M>(pkt: &mut Request<M>, kind: &str, v: &p::Event) -> Result<w::Event> {
    codec::attached_event(pkt, kind, v)
}

/// Encode a projected tool state with optional bodies.
pub fn tool_state<M>(
    pkt: &mut Request<M>,
    s: &p::ToolPartState,
    bodies: bool,
) -> Result<w::ToolPartState> {
    codec::tool_state(pkt, s, bodies)
}

/// Encode a normalized message, spilling bodies beyond the per-part limit or
/// remaining packet inline text budget into call attachments.
pub fn encode_message_with_budget<M>(
    pkt: &mut Request<M>,
    value: &p::Message,
    inline_budget: &mut usize,
) -> Result<w::Message> {
    codec::encode_message_with_budget(pkt, value, inline_budget)
}

/// Encode a normalized message, putting large bodies in call attachments.
pub fn encode_message<M>(pkt: &mut Request<M>, value: &p::Message) -> Result<w::Message> {
    codec::encode_message(pkt, value)
}

/// Decode a native message with its local attachment table.
pub fn decode_message<M>(pkt: &Request<M>, v: &w::Message) -> Result<p::Message> {
    codec::decode_message(pkt, v)
}

/// Decode a bounded projection view.
pub fn decode_projection<M>(
    pkt: &Request<M>,
    view: h::ProjectionView,
    enc: w::Encoding,
) -> Result<p::Projection> {
    codec::decode_projection(pkt, view, enc)
}

/// Encode an event and append any referenced attachments.
pub fn encode_event<M>(pkt: &mut Request<M>, value: &p::Event) -> Result<w::Event> {
    codec::encode_event(pkt, value)
}

/// Decode a native event in the supplied session scope.
pub fn decode_event<M>(
    pkt: &Request<M>,
    session: p::SessionId,
    value: w::Event,
) -> Result<p::Event> {
    codec::decode_event(pkt, session, value)
}
