//! Conversions between the domain model and the generated v3 transport.

mod values;

pub use values::views::{decode_agent, decode_projection};
pub use values::*;
