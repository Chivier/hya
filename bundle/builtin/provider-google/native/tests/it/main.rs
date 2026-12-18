//! Integration tests for `hya-provider-google`, built as one binary.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../../provider-openai/native/core/tests/support/fixtures.rs"]
mod fixtures;
#[path = "../../../../provider-openai/native/core/tests/support/registration.rs"]
mod registration;

mod conformance;
mod http;

#[test]
fn registers_kind_google() {
    let protocols = registration::protocols::<hya_provider_google::Bundle>();
    assert_eq!(protocols.len(), 1);
    assert_eq!(protocols[0].kind, "google");
    assert!(registration::oauth::<hya_provider_google::Bundle>().is_empty());
}
