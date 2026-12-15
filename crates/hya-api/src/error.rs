//! Stable error model shared by the HTTP and gRPC v2 bindings.

macro_rules! wire_codes {
    ($($v:ident => ($w:literal, $h:literal, $g:ident)),+ $(,)?) => {
        /// Stable machine-readable error code for the v2 contract.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Code { $(#[doc = concat!("Wire error code `", $w, "`.")] $v,)+ }
        impl Code {
            const fn meta(self) -> (&'static str, u16, tonic::Code) { match self { $(Self::$v => ($w, $h, tonic::Code::$g)),+ } }
            /// Stable wire string for the code.
            #[must_use] pub const fn as_str(&self) -> &'static str { self.meta().0 }
            /// Look up a stable wire code shared by transport adapters.
            #[must_use] pub fn from_wire(v: &str) -> Option<Self> { match v { $($w => Some(Self::$v),)+ _ => None } }
            /// Canonical HTTP status for the code.
            #[must_use] pub fn http_status(&self) -> u16 { self.meta().1 }
            /// Canonical gRPC status code for the error code.
            #[must_use] pub fn grpc_code(&self) -> tonic::Code { self.meta().2 }
        }
        impl std::fmt::Display for Code { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) } }
    };
}
wire_codes! {
    InvalidArgument => ("invalid_argument", 400, InvalidArgument), NotFound => ("not_found", 404, NotFound),
    SessionNotFound => ("session_not_found", 404, NotFound), PermissionDenied => ("permission_denied", 403, PermissionDenied),
    ProjectUntrusted => ("project_untrusted", 403, PermissionDenied), SessionBusy => ("session_busy", 409, FailedPrecondition),
    FailedPrecondition => ("failed_precondition", 409, FailedPrecondition), Conflict => ("conflict", 409, FailedPrecondition),
    Unavailable => ("unavailable", 503, Unavailable), Overloaded => ("overloaded", 429, ResourceExhausted),
    Internal => ("internal", 500, Internal), BundleApiNotFound => ("bundle_api_not_found", 404, NotFound),
    BundleApiMethodNotAllowed => ("bundle_api_method_not_allowed", 405, Unimplemented),
    BundleApiBadRequest => ("bundle_api_bad_request", 400, InvalidArgument), BundleApiFailed => ("bundle_api_failed", 502, Unavailable),
}

impl Code {
    /// Stable v2 error identifier in gRPC response metadata.
    pub const GRPC_ERROR_CODE_HEADER: &str = "x-hya-error-code";

    /// Preserve the wire error code even when several codes share a gRPC status.
    pub fn grpc_status(self, message: impl Into<String>) -> tonic::Status {
        let mut md = tonic::metadata::MetadataMap::new();
        if let Ok(v) = tonic::metadata::MetadataValue::try_from(self.as_str()) {
            md.insert(Self::GRPC_ERROR_CODE_HEADER, v);
        }
        tonic::Status::with_metadata(self.grpc_code(), message.into(), md)
    }
}
