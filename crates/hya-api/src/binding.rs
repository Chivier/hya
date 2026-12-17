//! Unary v2 protocol bindings. The host owns routing, authorization and execution.

// Match tonic’s unboxed status type at the transport boundary.
#![allow(clippy::result_large_err)]

use prost::{Message, bytes::Bytes};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use tonic::Status;

pub use crate::json::{from_struct, to_pb_value, to_struct};
use crate::{error::Code, v2 as pb};

type Fields = Map<String, Value>;

/// Wire conversions for a unary RPC backed by an HTTP endpoint.
pub struct Route {
    /// Fully qualified gRPC method.
    pub grpc: &'static str,
    /// HTTP verb.
    pub method: &'static str,
    /// HTTP path template.
    pub path: &'static str,
    /// Decode a protobuf request into JSON fields.
    pub request: fn(&[u8]) -> Result<Fields, Status>,
    /// Encode a JSON response as protobuf.
    pub response: fn(&[u8]) -> Result<Bytes, Status>,
}

macro_rules! routes {
    ($($grpc:literal $method:ident $path:literal $request:ident $response:ident;)*) => {
        /// Mappings generated from the v2 service definitions.
        /// A single static instantiates the codecs here, alongside the wire types.
        pub static ROUTES: &[Route] = &[$(Route {
            grpc: $grpc, method: stringify!($method), path: $path,
            request: request_fields::<pb::$request>, response: response_message::<pb::$response>,
        },)*];
    };
}
include!(concat!(env!("OUT_DIR"), "/grpc_generated.rs"));

fn request_fields<T: Message + Default + Serialize>(bytes: &[u8]) -> Result<Fields, Status> {
    let msg = T::decode(bytes).map_err(|e| Status::internal(e.to_string()))?;
    match serde_json::to_value(msg) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Ok(Fields::new()),
        Err(e) => Err(Code::InvalidArgument.grpc_status(format!("invalid request fields: {e}"))),
    }
}
fn response_message<T: Message + DeserializeOwned>(json: &[u8]) -> Result<Bytes, Status> {
    serde_json::from_slice::<T>(json)
        .map(|m| m.encode_to_vec().into())
        .map_err(|e| Status::internal(format!("decode response: {e}")))
}
