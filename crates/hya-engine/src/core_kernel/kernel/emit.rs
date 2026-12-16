//! Durable and live publication contract used by round and workspace processing.
use crate::core_kernel::error::CoreError;
use futures::future::BoxFuture;
use hya_domain::domain::{Event as E, SessionId};
use tokio_util::sync::CancellationToken;
type Res<'a> = BoxFuture<'a, Result<(), CoreError>>;

pub trait Emit: Send + Sync {
    fn emit<'a>(&'a self, session: SessionId, events: Vec<E>) -> Res<'a>;
    /// Durably commit `events` before the round's tool calls run. `cancel` is
    /// the turn's token; a commit waiting out a transient storage stall stops
    /// when it fires.
    fn emit_before_tools<'a>(
        &'a self,
        session: SessionId,
        events: Vec<E>,
        cancel: &'a CancellationToken,
    ) -> Res<'a>;
    fn live(&self, event: E);
}
