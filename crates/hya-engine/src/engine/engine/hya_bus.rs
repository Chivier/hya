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
            .admit_bus_work(ctx.session)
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
        let mount_point = ctx
            .mount_point
            .clone()
            .unwrap_or_else(|| format!("{}/{}", exact.namespace, exact.operation));
        let target_instance = binding.bus_instance(&selected.provider);
        // Record caller hop if root, then validate target hop against cycle & 16-hop cap.
        let chain = if ctx.call_chain.hops.is_empty() && ctx.caller_instance != 0 {
            ctx.call_chain
                .enter_hop(ctx.caller_instance, mount_point.clone())?
        } else {
            ctx.call_chain.clone()
        };
        ctx.call_chain = if target_instance != 0 {
            chain.enter_hop(target_instance, mount_point.clone())?
        } else {
            chain
        };
        ctx.mount_point = Some(mount_point);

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

    /// Delegate from the current active layer to `stack_cursor + 1` in the
    /// session's pinned `BusMountTable` snapshot (`bus::invoke_next`).
    ///
    /// Inherits `SessionId`, `CallChainId`, remaining deadline, cancellation
    /// token, and does NOT silently retry or skip on downstream error.
    pub async fn invoke_bus_next(
        &self,
        mut ctx: CallContext,
        exact: &Spec,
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
        let point = ctx
            .mount_point
            .clone()
            .unwrap_or_else(|| format!("{}/{}", exact.namespace, exact.operation));
        let lease = self
            .admit_bus_work(ctx.session)
            .await
            .map_err(|_| Error::Unavailable)?;
        let binding = lease.binding();
        let (next_cursor, next_node) = binding.resolve_mount_next(
            &ctx.caller,
            ctx.caller_instance,
            &point,
            ctx.stack_cursor,
            |provider, _| allow(provider, exact),
        )?;
        let next_provider = next_node.provider_id.clone();
        let next_instance = if next_node.instance_id != 0 {
            next_node.instance_id
        } else {
            binding.bus_instance(&next_provider)
        };
        let (selected, offer) = binding
            .resolve_bus(
                &ctx.caller,
                ctx.caller_instance,
                std::slice::from_ref(exact),
                Some(&next_provider),
                allow,
            )?
            .single()?;
        if ctx.cancel.is_cancelled() || lease.cancellation().is_cancelled() {
            return Err(Error::Cancelled);
        }
        if next_instance != 0 {
            ctx.call_chain = ctx.call_chain.enter_hop(next_instance, point.clone())?;
        }
        ctx.stack_cursor = next_cursor;
        ctx.mount_point = Some(point);
        let _handoff = self.scope_service_handoff(ctx.session, binding);
        let cancel = ctx.cancel.child_token();
        ctx.cancel = cancel.clone();
        let mut call = offer.endpoint.execute(ctx, &offer.spec, payload);
        let response = tokio::select! {
            biased;
            () = lease.cancellation().cancelled() => {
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

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod call_chain_tests {
    use crate::engine::hya_bus::{CallChain, Error, MAX_BUS_HOPS};

    #[test]
    fn independent_chains_allow_opposite_concurrent_calls_while_same_chain_rejects_cycles() {
        // Chain 1: A (instance 1) -> B (instance 2)
        let chain1 = CallChain::new()
            .enter_hop(1, "acme/op")
            .expect("hop 1")
            .enter_hop(2, "acme/op")
            .expect("hop 2");
        // Chain 2 (unrelated session / root call): B (instance 2) -> A (instance 1)
        let chain2 = CallChain::new()
            .enter_hop(2, "acme/op")
            .expect("hop 1")
            .enter_hop(1, "acme/op")
            .expect("hop 2");
        assert_ne!(chain1.id, chain2.id);
        // Same-chain cycle back to instance 1 on acme/op is rejected with Unavailable.
        assert_eq!(chain1.enter_hop(1, "acme/op"), Err(Error::Unavailable));
        assert_eq!(chain2.enter_hop(2, "acme/op"), Err(Error::Unavailable));
    }

    #[test]
    fn call_chain_enforces_16_hop_cap() {
        let mut chain = CallChain::new();
        for hop in 1..=u64::from(MAX_BUS_HOPS) {
            chain = chain
                .enter_hop(hop, format!("acme/op{hop}"))
                .expect("within hop limit");
        }
        assert_eq!(chain.depth(), usize::from(MAX_BUS_HOPS));
        assert_eq!(
            chain.enter_hop(99, "acme/overflow"),
            Err(Error::Unavailable)
        );
    }
}
