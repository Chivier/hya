//! Shared request bounds for the HTTP and gRPC listeners.
pub(crate) const MAX_TURN_REQUEST_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TURN_GRPC_MESSAGE_BYTES: usize = MAX_TURN_REQUEST_BYTES / 4 * 3;
