//! Integration tests for `hya-provider-openai`, built as one binary.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../core/tests/support/fixtures.rs"]
mod fixtures;
#[path = "../../core/tests/support/registration.rs"]
mod registration;

mod conformance;
mod http;
mod tool_result_images;

#[test]
fn registers_openai_response_without_oauth() {
    let protocols = registration::protocols::<hya_provider_openai::Bundle>();
    assert_eq!(protocols.len(), 1);
    assert_eq!(protocols[0].kind, "openai-response");
    assert!(protocols[0].compact);
    assert_eq!(protocols[0].min_output_tokens, 16);
    assert!(registration::oauth::<hya_provider_openai::Bundle>().is_empty());
}
