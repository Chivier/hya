//! Caller-driven rechecks. No listener is retained in the host.
use std::time::Duration;

use super::client::{Discovery, discover};
use crate::wire::CapabilitySpec as Spec;
use crate::{CANCELLED, CLOSED, CallContext, NOT_FOUND, PRECOND, Res};

/// Current result of a watched operation within this call's session.
#[derive(Debug, PartialEq)]
pub enum Availability {
    /// No visible providers, including any hidden by policy.
    Missing,
    /// A provider is visible but none match an accepted exact specification.
    Incompatible,
    /// At least one compatible provider. Check [`Discovery::selected`] for ties.
    Available(Discovery),
}

/// Bounded observation tied to the lifetime of the parent call. Dropping the
/// watch cancels observation. It retains no provider, lease or event queue.
pub struct Watch<'a> {
    ctx: &'a CallContext<'a>,
    accept: Vec<Spec>,
    preferred: Option<String>,
    interval: Duration,
    current: Availability,
    closed: bool,
}

async fn read(
    ctx: &CallContext<'_>,
    accept: &[Spec],
    preferred: Option<&str>,
) -> Res<Availability> {
    tokio::select! {
        biased;
        () = ctx.cancellation().cancelled() => Err(CANCELLED.into()),
        result = discover(ctx, accept, preferred) => match result {
            Ok(found) => Ok(Availability::Available(found)),
            Err(error) if error.code == NOT_FOUND => Ok(Availability::Missing),
            Err(error) if error.code == PRECOND => Ok(Availability::Incompatible),
            Err(error) => Err(error),
        }
    }
}

/// Discover now and observe later changes via [`Watch::next_change`].
///
/// This uses the existing Discover RPC while the caller waits. The poll
/// interval is clamped to 100 ms through 60 s. Changes between polls may
/// coalesce. The observation tracks only publicly visible metadata. Replacing
/// one instance by another with identical offers does not emit a change.
pub async fn watch<'a>(
    ctx: &'a CallContext<'a>,
    accept: &[Spec],
    preferred: Option<&str>,
    interval: Duration,
) -> Res<Watch<'a>> {
    let current = read(ctx, accept, preferred).await?;
    Ok(Watch {
        ctx,
        accept: accept.to_owned(),
        preferred: preferred.map(str::to_owned),
        interval: interval.clamp(Duration::from_millis(100), Duration::from_secs(60)),
        current,
        closed: false,
    })
}

impl Watch<'_> {
    /// Last successful observation. Always authorize a new invocation in the host.
    #[must_use]
    pub fn current(&self) -> &Availability {
        &self.current
    }

    /// Wait for the next visible difference and replace the previous result.
    /// Polling stops on cancellation, context failure or any transport error.
    /// If the future is dropped, no background work continues.
    pub async fn next_change(&mut self) -> Res<&Availability> {
        if self.closed {
            return Err(CLOSED.into());
        }
        loop {
            tokio::select! {
                biased;
                () = self.ctx.cancellation().cancelled() => {
                    self.closed = true;
                    return Err(CANCELLED.into());
                },
                () = tokio::time::sleep(self.interval) => {}
            }
            let next = read(self.ctx, &self.accept, self.preferred.as_deref())
                .await
                .inspect_err(|_| self.closed = true)?;
            if self.current != next {
                self.current = next;
                return Ok(&self.current);
            }
        }
    }
}
