//! Display and protocol errors at the transport boundary.
use hya_api::error::Code;

/// A failure exposed by the HTTP and gRPC adapters.
#[derive(Debug)]
pub struct ApiError {
    pub(crate) code: Code,
    pub message: String,
}

impl ApiError {
    pub(crate) fn grpc_status(&self) -> tonic::Status {
        self.code.grpc_status(self.message.clone())
    }

    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn invalid_argument(m: impl Into<String>) -> Self {
        Self::new(Code::InvalidArgument, m)
    }
    pub fn failed_precondition(m: impl Into<String>) -> Self {
        Self::new(Code::FailedPrecondition, m)
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    pub(crate) fn session_not_found(s: &str) -> Self {
        crate::app::control::ApiError::session_not_found(s).into()
    }
    pub(crate) fn unavailable(m: impl Into<String>) -> Self {
        Self::new(Code::Unavailable, m)
    }
    pub(crate) fn not_found(m: impl Into<String>) -> Self {
        Self::new(Code::NotFound, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(Code::Internal, m)
    }
}

impl From<crate::app::control::ApiError> for ApiError {
    fn from(error: crate::app::control::ApiError) -> Self {
        let (code, message) = error.into_parts();
        Self { code, message }
    }
}

macro_rules! through_application {
    ($($error:ty),+ $(,)?) => { $(
        impl From<$error> for ApiError {
            fn from(error: $error) -> Self {
                crate::app::control::ApiError::from(error).into()
            }
        }
    )+ };
}

through_application!(
    crate::core_kernel::CoreError,
    hya_session::store::StoreError,
    crate::engine::BundleApiError,
    crate::app::AgentModelControlError,
    hya_api::cursor::InvalidCursor,
);

#[cfg(feature = "relay")]
impl From<super::relay_host::RelayHostError> for ApiError {
    fn from(err: super::relay_host::RelayHostError) -> Self {
        use super::relay_host::RelayHostError as E;
        let code = match err {
            E::InvalidArgument(_) => Code::InvalidArgument,
            E::FailedPrecondition(_) => Code::FailedPrecondition,
            E::Identity(_) => Code::Internal,
            E::Stopping => Code::Unavailable,
        };
        Self::new(code, err.to_string())
    }
}
