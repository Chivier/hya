//! The OpenAI Responses wire shared by `hya/provider-openai` and
//! `hya/provider-grok`: request encoder, stream decoder, native compaction,
//! catalog row helpers, and the OAuth helpers of their login flows.

mod decoder;
pub mod oauth_support;
mod responses;

pub use decoder::OpenAiResponsesDecoder;
pub use responses::{
    OpenAiResponsesProtocol, RESPONSES_MIN_OUTPUT_TOKENS, ResponsesCompactWire, encode_input_items,
    encode_input_items_for_model, level_labels, non_empty_string,
};

/// Shared native provider codecs and ABI routing.
pub mod codec;
