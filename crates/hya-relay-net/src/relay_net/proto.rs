//! `hya.relay.v1` protocol messages and gRPC status code mapping.

mod generated {
    #![allow(missing_docs, clippy::all)]
    tonic::include_proto!("hya.relay.v1");
}
pub use generated::*;

pub const REGISTER_SIGNING_CONTEXT: &[u8] = b"hya.relay.v1/register/v2\0";
pub const UPDATE_OPEN_TOKEN_SIGNING_CONTEXT: &[u8] = b"hya.relay.v1/update-open-token/v1\0";

pub fn register_signing_message(nonce: &[u8], hash: &[u8]) -> Vec<u8> {
    [REGISTER_SIGNING_CONTEXT, nonce, hash].concat()
}
pub fn update_open_token_signing_message(nonce: &[u8], hash: &[u8]) -> Vec<u8> {
    [UPDATE_OPEN_TOKEN_SIGNING_CONTEXT, nonce, hash].concat()
}
pub fn relay_error_code_to_grpc(c: RelayErrorCode) -> tonic::Code {
    if c == RelayErrorCode::Unspecified {
        tonic::Code::Unknown
    } else {
        tonic::Code::from_i32(c as i32)
    }
}
pub fn relay_error_code_from_grpc(c: tonic::Code) -> RelayErrorCode {
    if c == tonic::Code::Ok {
        RelayErrorCode::Unknown
    } else {
        RelayErrorCode::try_from(c as i32).unwrap_or(RelayErrorCode::Unknown)
    }
}

impl RelayError {
    pub fn new(code: RelayErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code as i32,
            message: message.into(),
        }
    }
    pub fn error_code(&self) -> RelayErrorCode {
        RelayErrorCode::try_from(self.code).unwrap_or(RelayErrorCode::Unknown)
    }
}
impl From<RelayError> for tonic::Status {
    fn from(e: RelayError) -> Self {
        Self::new(relay_error_code_to_grpc(e.error_code()), e.message)
    }
}
impl From<&tonic::Status> for RelayError {
    fn from(s: &tonic::Status) -> Self {
        Self::new(relay_error_code_from_grpc(s.code()), s.message())
    }
}
