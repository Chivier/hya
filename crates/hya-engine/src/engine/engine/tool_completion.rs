use std::collections::hash_map::Entry;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hya_domain::domain::{MessageId, SessionId, ToolCallId};
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use super::SessionEngine;
use super::host_runtime::{ACTIVE_STAGED_CALL_KEY, StagedCallKey, StagedEvent, StagedEvents};
use crate::core_kernel::CoreError;
use crate::engine::hooks::{
    HookChain, NativeToolAfterInput as AfterIn, NativeToolBeforeInput as BeforeIn,
    NativeToolBeforeOutcome as BeforeOut, NativeToolResult as Res, TurnHookGrants,
};
use crate::tool::{ToolError, effects::EffectClass};

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionEngine {
    pub(super) fn open_staged_events(
        &self,
        s: SessionId,
        call: ToolCallId,
    ) -> StagedEventsGuard<'_> {
        let key = (s, call);
        let mut evs = lock(&self.staged_events);
        let Entry::Vacant(slot) = evs.entry(key) else {
            unreachable!("tool call {call} already stages events");
        };
        slot.insert(Vec::new());
        StagedEventsGuard {
            events: &self.staged_events,
            key,
            taken: false,
        }
    }

    pub(super) async fn lock_tool_completion(
        &self,
        s: SessionId,
        cancel: &CancellationToken,
    ) -> Result<OwnedMutexGuard<()>, CoreError> {
        let m = Arc::clone(lock(&self.tool_completion).entry(s).or_default());
        if let Ok(g) = Arc::clone(&m).try_lock_owned() {
            return Ok(g);
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(CoreError::Cancelled),
            g = m.lock_owned() => Ok(g),
        }
    }
}

pub(super) struct StagedEventsGuard<'a> {
    events: &'a StagedEvents,
    key: (SessionId, StagedCallKey),
    taken: bool,
}

impl StagedEventsGuard<'_> {
    pub(super) async fn scope<T>(&self, fut: impl Future<Output = T>) -> T {
        ACTIVE_STAGED_CALL_KEY.scope(self.key, fut).await
    }
    pub(super) fn take(mut self) -> Vec<StagedEvent> {
        self.taken = true;
        lock(self.events).remove(&self.key).unwrap_or_default()
    }
}

impl Drop for StagedEventsGuard<'_> {
    fn drop(&mut self) {
        if !self.taken {
            lock(self.events).remove(&self.key);
        }
    }
}

pub(super) struct ToolHookContext<'a> {
    pub(super) session: SessionId,
    pub(super) message: MessageId,
    pub(super) call: ToolCallId,
    pub(super) tool: &'a str,
    pub(super) effect: Option<EffectClass>,
}

impl ToolHookContext<'_> {
    pub(super) async fn before(
        &self,
        h: &HookChain,
        input: Value,
        grants: &TurnHookGrants,
        wd: &Path,
    ) -> Result<Value, String> {
        let req = BeforeIn {
            session: self.session,
            message: self.message,
            call: self.call,
            tool: self.tool.to_owned(),
            input,
        };
        match h.dispatch_tool_before(req, self.effect, grants, wd).await {
            BeforeOut::Continue { input } => Ok(input),
            BeforeOut::Veto { reason } => Err(reason),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn after(
        &self,
        h: &HookChain,
        staged: Option<&StagedEventsGuard<'_>>,
        input: Value,
        res: &Result<Value, ToolError>,
        time_ms: u64,
        notices: bool,
        cancel: &CancellationToken,
    ) -> Option<Result<Value, ToolError>> {
        if matches!(res, Err(ToolError::Cancelled)) {
            return None;
        }
        let original = match res {
            Ok(output) => Res::Ok {
                output: output.clone(),
                time_ms,
            },
            Err(e) => Res::Err {
                message: e.to_string(),
            },
        };
        let req = AfterIn {
            session: self.session,
            message: self.message,
            call: self.call,
            tool: self.tool.to_owned(),
            input,
            result: original,
            notices,
        };
        let d = h.dispatch_tool_after(req, self.effect);
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => return None,
            n = async { match staged { Some(s) => s.scope(d).await, None => d.await } } => n?,
        };
        if matches!(
            res,
            Err(ToolError::Permission(_) | ToolError::Overloaded(_))
        ) {
            return None;
        }
        Some(match next {
            Res::Ok { output, .. } => Ok(output),
            Res::Err { message } => Err(ToolError::Other(message)),
        })
    }

    pub(super) async fn after_parallel(
        &self,
        hooks: &mut Option<&HookChain>,
        input: &mut Option<Value>,
        res: &Result<Value, ToolError>,
        time_ms: u64,
        notices: bool,
        cancel: &CancellationToken,
    ) -> Option<Result<Value, ToolError>> {
        if !hooks.is_some_and(|h| !h.needs_ordered_tool_after(self.tool, self.effect)) {
            return None;
        }
        let (Some(h), Some(i)) = (hooks.take(), input.take()) else {
            return None;
        };
        self.after(h, None, i, res, time_ms, notices, cancel).await
    }
}
