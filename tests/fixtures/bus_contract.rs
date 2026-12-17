//! Test contract shared by the three separately linked bundles.
use hya_native_v3_wire::wire::CapabilitySpec as Spec;
use sha2::{Digest, Sha256};

pub fn spec(revision: u32) -> Spec {
    let schema = match revision {
        1 => "UTF-8 String -> UTF-8 String, trim",
        2 => "JSON {text: String, locale: String} -> JSON {normalized: String}, trim",
        _ => unreachable!(),
    };
    Spec {
        namespace: "test/text".into(),
        operation: "normalize".into(),
        major: 1,
        revision,
        schema_sha256: Sha256::digest(schema).to_vec(),
    }
}
