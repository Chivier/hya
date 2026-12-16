//! Keep the lifetime of an invocation inside one session work admission.
use super::{SessionEngine, scope_binding::session_workdir};
use crate::engine::hya_bus::{CallContext, Discovery, Error, MAX_PAYLOAD, Match, Spec};
use hya_domain::domain::SessionId;

impl SessionEngine {
    /// Resolve metadata without a work lease, activation, or session hook sync.
    pub async fn discover_bus(
        &self,
        session: SessionId,
        caller: &str,
        caller_instance: u64,
        accept: &[Spec],
        preferred: Option<&str>,
        allow: impl Fn(&str, &Spec) -> bool,
    ) -> Result<Discovery, Error> {
        let p = self
            .store
            .read_projection_core(session)
            .await
            .map_err(|_| Error::Unavailable)?;
        let wd = session_workdir(session, &p).map_err(|_| Error::Denied)?;
        let binding = self
            .bind_session_metadata(session, &p, &wd)
            .await
            .map_err(|_| Error::Unavailable)?;
        Ok(binding
            .resolve_bus(caller, caller_instance, accept, preferred, allow)?
            .discovery())
    }

    /// A caller can bypass discovery but cannot bypass fresh authorization.
    /// Use the exact revision for which the caller encoded the payload.
    pub async fn invoke_bus(
        &self,
        mut ctx: CallContext,
        exact: &Spec,
        preferred: Option<&str>,
        payload: Vec<u8>,
        allow: impl Fn(&str, &Spec) -> bool,
    ) -> Result<(Match, Vec<u8>), Error> {
        exact.validate()?;
        if payload.len() > MAX_PAYLOAD {
            return Err(Error::Limit);
        }
        if ctx.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let lease = self
            .admit_session_scope_work(ctx.session)
            .await
            .map_err(|_| Error::Unavailable)?;
        let binding = lease.binding();
        let (selected, offer) = binding
            .resolve_bus(
                &ctx.caller,
                ctx.caller_instance,
                std::slice::from_ref(exact),
                preferred,
                allow,
            )?
            .single()?;
        if ctx.cancel.is_cancelled() || lease.cancellation().is_cancelled() {
            return Err(Error::Cancelled);
        }
        let _handoff = self.scope_service_handoff(ctx.session, binding);
        let cancel = ctx.cancel.child_token();
        ctx.cancel = cancel.clone();
        let mut call = offer.endpoint.execute(ctx, &offer.spec, payload);
        let response = tokio::select! {
            biased;
            () = lease.cancellation().cancelled() => {
                // Never cancel siblings via the parent's token. Keep the
                // binding alive until the adapter acknowledges cancellation.
                cancel.cancel();
                let _ = call.await;
                return Err(Error::Cancelled);
            }
            result = &mut call => result?,
        };
        if response.len() > MAX_PAYLOAD {
            return Err(Error::Limit);
        }
        Ok((selected, response))
    }
}
