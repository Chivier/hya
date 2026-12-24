//! Keep the lifetime of an invocation inside one session work admission.
use super::{
    SessionEngine,
    scope_binding::session_workdir,
    scope_work::{SessionScopeWorkLease, SessionWork},
};
use crate::engine::TurnBinding;
use crate::engine::hya_bus::{
    Access, CallContext, Discovery, Endpoint, Error, LayerReply, MAX_PAYLOAD, Match, Reply, Spec,
    StreamPeer, StreamRequest, StreamTarget,
};
use hya_domain::domain::SessionId;

/// A stream that its provider has accepted.
pub struct OpenedStream {
    pub provider: String,
    /// The contract served, or `None` for a system mount.
    pub spec: Option<Spec>,
    pub peer: StreamPeer,
    /// Hold it while the stream is open. Its token revokes the stream together
    /// with the session's other work, also after [`SessionWork::release`].
    pub work: SessionWork,
}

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
    ) -> Result<(Match, Reply), Error> {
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
        // The provider can only delegate from the layer it really occupies.
        let point = format!("{}/{}", exact.namespace, exact.operation);
        let layer = binding
            .mount_table()
            .exclusive(&point)
            .and_then(|stack| stack.by_provider(&selected.provider));
        (ctx.stack_cursor, ctx.mount_point) = match layer {
            Some((cursor, _)) => (cursor, Some(point.clone())),
            None => (0, None),
        };
        ctx.access = Access::Contract;
        ctx.call_chain = ctx
            .call_chain
            .enter_hop(binding.bus_instance(&selected.provider), point)?;
        let reply = self
            .dispatch_bus(&lease, ctx, &*offer.endpoint, Some(&offer.spec), payload)
            .await?;
        Ok((selected, reply))
    }

    /// Call the layer of the stack at `point` that is active or named by
    /// `preferred`, without naming a contract.
    pub async fn invoke_bus_point(
        &self,
        ctx: CallContext,
        point: &str,
        preferred: Option<&str>,
        payload: Vec<u8>,
        allow: impl Fn(&str, Option<&Spec>) -> bool,
    ) -> Result<LayerReply, Error> {
        self.invoke_bus_layer(ctx, point, None, payload, Access::Point, allow, |b, c| {
            b.resolve_mount_point(&c.caller, c.caller_instance, point, preferred, |_| true)
                .map(|(cursor, node)| (cursor, node.provider_id.clone()))
        })
        .await
    }

    /// Delegate from the caller's own layer at `ctx.stack_cursor` to the one
    /// below it in the session's pinned `BusMountTable` (`bus::invoke_next`).
    ///
    /// Inherits the session, call chain, remaining deadline and cancellation
    /// token. A contract mount continues with the `exact` contract of the
    /// current call. Never retries, and never skips a layer that cannot serve it.
    pub async fn invoke_bus_next(
        &self,
        ctx: CallContext,
        point: &str,
        exact: Option<&Spec>,
        payload: Vec<u8>,
        allow: impl Fn(&str, Option<&Spec>) -> bool,
    ) -> Result<LayerReply, Error> {
        self.invoke_bus_layer(ctx, point, exact, payload, Access::Next, allow, |b, c| {
            b.resolve_mount_next(&c.caller, c.caller_instance, point, c.stack_cursor, |_| {
                true
            })
            .map(|(cursor, node)| (cursor, node.provider_id.clone()))
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_bus_layer(
        &self,
        mut ctx: CallContext,
        point: &str,
        exact: Option<&Spec>,
        payload: Vec<u8>,
        access: Access,
        allow: impl Fn(&str, Option<&Spec>) -> bool,
        select: impl FnOnce(&TurnBinding, &CallContext) -> Result<(usize, String), Error>,
    ) -> Result<LayerReply, Error> {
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
        let (cursor, provider) = select(binding, &ctx)?;
        let (endpoint, spec) = if point.starts_with("hya.") {
            let Some(endpoint) = binding.mount_handler(&provider, point) else {
                return if allow(&provider, None) {
                    Ok(LayerReply::Unhandled {
                        instance: binding.bus_instance(&provider),
                        apis: point
                            .starts_with("hya.api/")
                            .then(|| binding.bundle_apis(&provider))
                            .flatten(),
                        provider,
                        cursor,
                        payload,
                    })
                } else {
                    Err(Error::Denied)
                };
            };
            (endpoint, None)
        } else {
            let offer = binding
                .bus_offers(&provider)
                .iter()
                .filter(|o| match exact {
                    Some(exact) => o.spec == *exact,
                    None => point
                        .strip_prefix(o.spec.namespace.as_str())
                        .and_then(|rest| rest.strip_prefix('/'))
                        .is_some_and(|operation| operation == o.spec.operation),
                })
                .max_by_key(|o| (o.spec.major, o.spec.revision))
                .ok_or(Error::Incompatible)?;
            (&offer.endpoint, Some(&offer.spec))
        };
        if !allow(&provider, spec) {
            return Err(Error::Denied);
        }
        ctx.access = access;
        ctx.stack_cursor = cursor;
        ctx.mount_point = Some(point.to_owned());
        ctx.call_chain = ctx
            .call_chain
            .enter_hop(binding.bus_instance(&provider), point)?;
        let reply = self
            .dispatch_bus(&lease, ctx, &**endpoint, spec, payload)
            .await?;
        Ok(LayerReply::Served {
            provider,
            spec: spec.cloned(),
            reply,
        })
    }

    async fn dispatch_bus(
        &self,
        lease: &SessionScopeWorkLease,
        mut ctx: CallContext,
        endpoint: &dyn Endpoint,
        spec: Option<&Spec>,
        payload: Vec<u8>,
    ) -> Result<Reply, Error> {
        if ctx.cancel.is_cancelled() || lease.cancellation().is_cancelled() {
            return Err(Error::Cancelled);
        }
        let _handoff = self.scope_service_handoff(ctx.session, lease.binding());
        let cancel = ctx.cancel.child_token();
        ctx.cancel = cancel.clone();
        let mut call = endpoint.execute(ctx, spec, payload);
        let reply = tokio::select! {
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
        if reply.payload.len() > MAX_PAYLOAD {
            return Err(Error::Limit);
        }
        Ok(reply)
    }

    /// Resolve and authorize one layer like a call, then ask that instance to
    /// accept a stream. Nothing but the returned guard outlives this call.
    pub async fn open_bus_stream(
        &self,
        mut ctx: CallContext,
        target: StreamTarget<'_>,
        preferred: Option<&str>,
        request: StreamRequest,
        allow: impl Fn(&str, Option<&Spec>) -> bool,
    ) -> Result<OpenedStream, Error> {
        if ctx.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let lease = self
            .admit_bus_work(ctx.session)
            .await
            .map_err(|_| Error::Unavailable)?;
        let binding = lease.binding();
        let (caller, instance) = (&ctx.caller, ctx.caller_instance);
        let (point, exact, (cursor, provider)) = match target {
            StreamTarget::Contract(exact) => (
                format!("{}/{}", exact.namespace, exact.operation),
                Some(exact),
                binding.resolve_stream_contract(caller, instance, exact, preferred, |id, s| {
                    allow(id, Some(s))
                })?,
            ),
            StreamTarget::Point(point) => (
                point.to_owned(),
                None,
                binding
                    .resolve_mount_point(caller, instance, point, preferred, |_| true)
                    .map(|(cursor, node)| (Some(cursor), node.provider_id.as_str()))?,
            ),
        };
        let provider = provider.to_owned();
        let handler = binding.stream_handler(&provider, &point, exact);
        let spec = exact.or_else(|| handler?.spec.as_ref());
        if !allow(&provider, spec) {
            return Err(Error::Denied);
        }
        let handler = handler.ok_or(Error::Unsupported)?;
        ctx.access = match target {
            StreamTarget::Contract(_) => Access::Contract,
            StreamTarget::Point(_) => Access::Point,
        };
        ctx.call_chain = ctx
            .call_chain
            .enter_hop(binding.bus_instance(&provider), point.as_str())?;
        // As for a call, the provider only delegates from a layer it occupies.
        (ctx.stack_cursor, ctx.mount_point) = match cursor {
            Some(cursor) => (cursor, Some(point)),
            None => (0, None),
        };
        let handoff = self.scope_service_handoff(ctx.session, binding);
        let cancel = ctx.cancel.child_token();
        ctx.cancel = cancel.clone();
        let mut open = handler.endpoint.open_stream(ctx, spec, request);
        let peer = tokio::select! {
            biased;
            () = lease.cancellation().cancelled() => {
                cancel.cancel();
                let _ = open.await;
                return Err(Error::Cancelled);
            }
            peer = &mut open => peer?,
        };
        drop((open, handoff));
        Ok(OpenedStream {
            provider,
            spec: spec.cloned(),
            peer,
            work: lease.into_work(),
        })
    }
}
