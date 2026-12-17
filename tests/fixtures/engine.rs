//! Common fixtures for clients of the engine. Internal tests import only the layer they exercise.
#[path = "engine_agents.rs"]
mod agents;
#[path = "engine_session.rs"]
mod session;
#[path = "tool_schema.rs"]
mod tool_schema;

#[allow(unused_imports)]
pub(crate) use agents::{agent_bundle, prepared_agent};
#[allow(unused_imports)]
pub(crate) use session::{TestTurn, agent, project};
#[allow(unused_imports)]
pub(crate) use tool_schema::{object_tool, tool};
