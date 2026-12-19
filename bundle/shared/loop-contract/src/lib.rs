//! Typed business messages shared by Loop and independent evaluators.
//!
//! Hash the entire corresponding JSON schema file, including the final LF.
//! Requests and responses have independent 24 KiB limits. Integers are
//! little-endian, lengths count bytes and every message must be consumed fully.

mod codec;
mod messages;
#[cfg(test)]
mod tests;

pub use codec::Error;
pub use messages::{Directive, Input, Plan, Stop, Verdict, VerdictRef};

/// Maximum length of one fully encoded message.
pub const MAX_PAYLOAD: usize = 24 * 1024;
/// Namespace for the three independent Loop routes.
pub const NAMESPACE: &str = "loop/evaluation";
/// Major contract version.
pub const MAJOR: u32 = 1;
/// Exact revision for the contracts below.
pub const REVISION: u32 = 1;

/// Stable operation identity within the Loop namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    /// Name used in directory discovery and invocation.
    pub operation: &'static str,
    /// Digest of the contract for both directions.
    pub schema_sha256: [u8; 32],
}

/// Accepts [`Input`] and returns [`Verdict`].
pub const VERIFIER: Contract = Contract {
    operation: "verifier",
    schema_sha256: [
        230, 180, 136, 170, 223, 245, 155, 17, 92, 108, 207, 128, 178, 196, 140, 248, 127, 188,
        208, 223, 64, 194, 67, 39, 108, 38, 122, 32, 8, 231, 221, 249,
    ],
};

/// Accepts [`Plan`] and returns [`Directive`].
pub const PLANNER: Contract = Contract {
    operation: "planner",
    schema_sha256: [
        156, 85, 95, 87, 198, 229, 59, 91, 204, 251, 231, 167, 53, 127, 151, 106, 35, 28, 192, 141,
        234, 230, 109, 139, 118, 122, 137, 77, 172, 156, 198, 244,
    ],
};

/// Accepts [`Input`] and returns [`Stop`].
pub const SHOULD_STOP: Contract = Contract {
    operation: "should_stop",
    schema_sha256: [
        84, 76, 223, 173, 180, 243, 252, 42, 226, 221, 79, 79, 185, 165, 80, 147, 20, 61, 127, 28,
        137, 83, 40, 240, 223, 90, 141, 254, 69, 205, 192, 135,
    ],
};
