//! Integration tests for `hya-engine`; each module covers one domain.

pub(crate) mod support;

mod catalog_and_agents;
mod effort_fallback;
mod hooks_and_scope;
mod kernel;
mod permissions_and_tools;
mod reasoning_deadline_guard;
mod retry_fallback;
mod revert_and_usage;
mod shell_and_attachments;
mod stream_backpressure;
mod turn_end_and_recovery;
mod turn_loop;
