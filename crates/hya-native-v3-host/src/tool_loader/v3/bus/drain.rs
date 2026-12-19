//! Keep each provider lease through its terminal result, even when the
//! caller's deadline or cancellation drops the waiter on another runtime.

use std::pin::Pin;
use std::task::{Context, Poll};

use hya_native_v3_wire::{ffi::STATUS_DEADLINE_EXCEEDED, rpc::CallError};
use tokio::runtime::Handle;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::BusContext;
use crate::tool::deadline::{self, RunContext};

impl BusContext {
    /// The normal path polls in place. Only an abandoned, pending call
    /// transfers to the generation runtime, without replaying its request.
    pub(in crate::tool_loader::v3) async fn dispatch_until_deadline<T: Send + 'static>(
        &self,
        job: impl Future<Output = Result<T, CallError>> + Send + 'static,
        runtime: &Handle,
        drains: &TaskTracker,
    ) -> Result<T, CallError> {
        self.check()?;
        let mut dispatch = Dispatch {
            job: Some(Box::pin(job)),
            runtime,
            drains,
            cancel: &self.cancel,
            run: deadline::context(),
        };
        let reply = if let Some(remaining) = self.remaining() {
            tokio::select! {
                biased;
                result = &mut dispatch => result,
                () = tokio::time::sleep(remaining) => {
                    // Dropping dispatch cancels the child and detaches the
                    // same future before the caller sees the timeout.
                    return Err(STATUS_DEADLINE_EXCEEDED.into());
                }
            }
        } else {
            dispatch.await
        };
        self.check()?;
        reply
    }
}

struct Dispatch<'a, F: Future + Send + 'static> {
    job: Option<Pin<Box<F>>>,
    runtime: &'a Handle,
    drains: &'a TaskTracker,
    cancel: &'a CancellationToken,
    run: RunContext,
}

impl<F: Future + Send + 'static> Future for Dispatch<'_, F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Take first so a panic or a terminal result can never be repolled.
        let Some(mut job) = self.job.take() else {
            unreachable!("bus dispatch polled after completion")
        };
        let result = job.as_mut().poll(cx);
        if result.is_pending() {
            self.job = Some(job);
        }
        result
    }
}

impl<F: Future + Send + 'static> Drop for Dispatch<'_, F> {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            self.cancel.cancel();
            let finish = self.run.clone().scope(async move {
                // Drop every late result (including any lease) inside the
                // tracker. No late result can reach a callback or transform.
                drop(job.await);
            });
            self.drains.spawn_on(finish, self.runtime);
        }
    }
}
