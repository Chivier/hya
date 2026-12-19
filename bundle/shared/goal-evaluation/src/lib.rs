//! Wire identity shared by Goal and its optional independent evaluators.
//! The digest covers the complete checked-in contract, including the final LF.

pub mod binary;

/// Business namespace.
pub const NAMESPACE: &str = "goal/evaluation";
/// Evaluate one condition against one transcript.
pub const OPERATION: &str = "evaluate";
/// Breaking contract version.
pub const MAJOR: u32 = 1;
/// Exact revision within this major.
pub const REVISION: u32 = 1;
/// SHA-256 of the UTF-8 bytes of v1.json.
pub const SCHEMA_SHA256: [u8; 32] = [
    42, 95, 47, 43, 151, 115, 221, 70, 142, 57, 30, 70, 173, 177, 220, 77, 243, 38, 110, 159, 162,
    81, 223, 45, 199, 126, 158, 28, 4, 172, 125, 48,
];

#[test]
fn published_contract_matches_digest() {
    use sha2::{Digest, Sha256};

    let actual: [u8; 32] = Sha256::digest(include_bytes!("../v1.json")).into();
    assert_eq!(actual, SCHEMA_SHA256);
}
