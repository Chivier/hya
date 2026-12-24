//! Typed payloads and dispatch shared by host and bundle transports.

use std::future::Future;
use std::marker::PhantomData;
use std::num::NonZeroU64;

use prost::{
    Message,
    bytes::{Buf, Bytes},
};
use serde::{Serialize, de::DeserializeOwned};

use crate::{ffi, wire::AttachmentRef};

pub mod bus;

/// Generated protobuf message with its canonical protojson codec.
pub trait WireMessage: Message + Default + Serialize + DeserializeOwned {}
impl<T: Message + Default + Serialize + DeserializeOwned> WireMessage for T {}

pub_struct! {
    #[derive(Debug, thiserror::Error)] #[error("native status {code}: {message}")]
    CallError { code: ffi::StatusCode, message: String, detail: Vec<u8> };
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    MethodId { interface: u32, method: u32, since: u32 };
}

impl From<ffi::StatusCode> for CallError {
    fn from(code: ffi::StatusCode) -> Self {
        Self {
            code,
            message: String::new(),
            detail: Vec::new(),
        }
    }
}
fn err(code: ffi::StatusCode, msg: impl ToString) -> CallError {
    CallError {
        code,
        message: msg.to_string(),
        detail: Vec::new(),
    }
}

/// Attachment storage the codec reads and fills.
pub trait CodecAttachment: Sized {
    /// Wrap bytes the receiver may keep beyond the call.
    fn owned(media: u32, bytes: Vec<u8>) -> Self;
    /// Wrap bytes the receiver only reads during the call.
    fn borrowed(media: u32, bytes: Vec<u8>) -> Self {
        Self::owned(media, bytes)
    }
    /// Wire media tag.
    fn media(&self) -> u32;
    /// Attached bytes.
    fn bytes(&self) -> &[u8];
    /// Consume an attachment, transferring an owned byte buffer when possible.
    fn into_bytes(self) -> Vec<u8> {
        self.bytes().to_vec()
    }
}

/// Message and its ordered, record-local out-of-band attachments.
#[derive(Debug)]
pub struct Packet<M, A> {
    /// Typed or encoded message.
    pub message: M,
    /// Contents selected by attachment references.
    pub attachments: Vec<A>,
}
/// Protobuf or protojson packet.
pub type Encoded<A> = Packet<Vec<u8>, A>;

impl<M: Default, A> Default for Packet<M, A> {
    fn default() -> Self {
        Self::new(M::default())
    }
}
impl<M, A> Packet<M, A> {
    /// Create a packet with no attachments.
    pub fn new(message: M) -> Self {
        Self {
            message,
            attachments: Vec::new(),
        }
    }
    /// Append an attachment and return its zero-based wire reference.
    pub fn attach(&mut self, a: A) -> Result<AttachmentRef, CallError> {
        let index =
            u32::try_from(self.attachments.len()).map_err(|_| ffi::STATUS_RESOURCE_EXHAUSTED)?;
        self.attachments.push(a);
        Ok(AttachmentRef { index })
    }
    /// Resolve a reference against this packet's attachment table.
    pub fn attachment(&self, r: &AttachmentRef) -> Result<&A, CallError> {
        self.attachments
            .get(r.index as usize)
            .ok_or_else(|| ffi::STATUS_INVALID_ARGUMENT.into())
    }
}
impl<M: WireMessage, A> Packet<M, A> {
    /// Encode the message while preserving attachment order and ownership.
    pub fn encode(self, enc: u32) -> Result<Encoded<A>, CallError> {
        let message = match enc {
            ffi::ENCODING_PROTOBUF => self.message.encode_to_vec(),
            ffi::ENCODING_PROTOJSON => {
                serde_json::to_vec(&self.message).map_err(|e| err(ffi::STATUS_INTERNAL, e))?
            }
            _ => return Err(ffi::STATUS_INVALID_ARGUMENT.into()),
        };
        Ok(Packet {
            message,
            attachments: self.attachments,
        })
    }
}
impl<A> Encoded<A> {
    /// Decode the message; unknown protojson keys are ignored.
    pub fn decode<M: WireMessage>(self, enc: u32) -> Result<Packet<M, A>, CallError> {
        // prost takes copy_to_bytes() views when decoding bytes fields. A
        // slice would first copy each field to a temporary buffer, then copy
        // it again to the generated Vec. Transfer the complete owned frame
        // instead. Attachments stay in their original allocation.
        let message = match enc {
            ffi::ENCODING_PROTOBUF => decode_protobuf(Bytes::from(self.message))?,
            _ => decode_message(&self.message, enc)?,
        };
        Ok(Packet {
            message,
            attachments: self.attachments,
        })
    }
}

fn decode_protobuf<M: WireMessage>(bytes: impl Buf) -> Result<M, CallError> {
    M::decode(bytes).map_err(|e| err(ffi::STATUS_INVALID_ARGUMENT, e))
}

/// Decode a message directly from borrowed bytes.
pub fn decode_message<M: WireMessage>(bytes: &[u8], enc: u32) -> Result<M, CallError> {
    match enc {
        ffi::ENCODING_PROTOBUF => decode_protobuf(bytes),
        ffi::ENCODING_PROTOJSON => {
            serde_json::from_slice(bytes).map_err(|e| err(ffi::STATUS_INVALID_ARGUMENT, e))
        }
        _ => Err(ffi::STATUS_INVALID_ARGUMENT.into()),
    }
}

/// Frame batch and its charge against the transport's credit counter.
#[derive(Debug)]
pub struct FrameBatch<M, A> {
    /// Positive number of items in the batch.
    pub items: NonZeroU64,
    /// Batch message and its attachment table.
    pub packet: Packet<M, A>,
}
impl<M: WireMessage, A> FrameBatch<M, A> {
    /// Encode a batch before handing it to the transport's credited sender.
    pub fn encode(self, enc: u32) -> Result<FrameBatch<Vec<u8>, A>, CallError> {
        Ok(FrameBatch {
            items: self.items,
            packet: self.packet.encode(enc)?,
        })
    }
}
impl<A> FrameBatch<Vec<u8>, A> {
    /// Decode a transport batch.
    pub fn decode<M: WireMessage>(self, enc: u32) -> Result<FrameBatch<M, A>, CallError> {
        Ok(FrameBatch {
            items: self.items,
            packet: self.packet.decode(enc)?,
        })
    }
}

/// Generated typed caller for one method, independent of FFI lifetimes.
#[derive(Debug)]
pub struct Method<I, O> {
    /// Stable method address.
    pub id: MethodId,
    name: &'static str,
    types: PhantomData<fn(I) -> O>,
}
impl<I, O> Clone for Method<I, O> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<I, O> Copy for Method<I, O> {}
impl<I, O> Method<I, O> {
    /// Wire method name within its interface (for example, `encode`).
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }
}
impl<I: WireMessage, O: WireMessage> Method<I, O> {
    pub(crate) const fn new(interface: u32, method: u32, since: u32, name: &'static str) -> Self {
        Self {
            id: MethodId {
                interface,
                method,
                since,
            },
            name,
            types: PhantomData,
        }
    }
    /// Encode the request, invoke the wire transport and decode its OK reply.
    pub async fn call<A, F>(
        &self,
        enc: u32,
        req: Packet<I, A>,
        invoke: impl FnOnce(MethodId, Encoded<A>) -> F,
    ) -> Result<Packet<O, A>, CallError>
    where
        F: Future<Output = Result<Encoded<A>, CallError>>,
    {
        invoke(self.id, req.encode(enc)?).await?.decode(enc)
    }
}

macro_rules! service {
    // Execute alone needs to restore the attached business payload. Keep
    // the attachment bound off unrelated generated handlers.
    (@dispatch capability_provider; $($methods:tt)*) => {
        /// Restore the request before calling the provider exactly once.
        pub async fn dispatch<C, A: crate::rpc::CodecAttachment>(
            h: &impl Handler<C, A>, c: &C, rev: u32, m: u32, enc: u32, req: Encoded<A>,
        ) -> Result<Encoded<A>, CallError> {
            use crate::rpc::bus;
            match m {
                1 if rev >= EXECUTE.id.since => {
                    let request = bus::unpack(req.decode(enc)?)?;
                    let reply = h.execute(c, Packet::new(request)).await?;
                    bus::pack_packet::<_, A>(reply)?.encode(enc)
                }
                2 if rev >= OPEN_STREAM.id.since => {
                    h.open_stream(c, req.decode(enc)?).await?.encode(enc)
                }
                _ => Err(STATUS_UNIMPLEMENTED.into()),
            }
        }
    };
    (@dispatch $m:ident; $($f:ident = ($id:literal, $since:literal);)*) => {
        /// Dispatch a request routed to this interface.
        pub async fn dispatch<C, A>(h: &impl Handler<C, A>, c: &C, rev: u32, m: u32, enc: u32, req: Encoded<A>) -> Result<Encoded<A>, CallError> {
            match m {
                $($id if rev >= $since => h.$f(c, req.decode(enc)?).await?.encode(enc),)*
                _ => Err(STATUS_UNIMPLEMENTED.into()),
            }
        }
    };
    ($m:ident = ($iface:literal, $rev:literal); $($c:ident : $f:ident($in:path) -> $out:path = ($id:literal, $since:literal);)*) => {
        #[doc = concat!("Typed callers and dispatcher for ", stringify!($m), ".")]
        pub mod $m {
            use crate::ffi::STATUS_UNIMPLEMENTED;
            use crate::rpc::{CallError, Encoded, Method, Packet};
            /// Stable wire interface ID.
            pub const ID: u32 = $iface;
            /// Current interface revision.
            pub const REVISION: u32 = $rev;
            $(#[doc = concat!("Typed caller for ", stringify!($f), ".")] pub const $c: Method<$in, $out> = Method::new(ID, $id, $since, stringify!($f));)*
            /// Implement the methods offered by this peer.
            pub trait Handler<C, A>: Sync {
                $(#[doc = concat!("Handle ", stringify!($f), ".")]
                fn $f<'a>(&'a self, _c: &'a C, _r: Packet<$in, A>) -> impl std::future::Future<Output = Result<Packet<$out, A>, CallError>> + Send + 'a { async { Err(STATUS_UNIMPLEMENTED.into()) } })*
            }
            crate::rpc::service!(@dispatch $m; $($f = ($id, $since);)*);
        }
    };
}
pub(crate) use service;
