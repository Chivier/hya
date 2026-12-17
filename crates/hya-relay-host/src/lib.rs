//! Relay rooms, peer identity, registration and stream admission. The
//! embedding service chooses how to serve an admitted connection.
pub mod control;
mod display;
pub use display::display_text;
use hya_relay_net::relay_net;
pub mod profiles;
pub mod relay_host;
