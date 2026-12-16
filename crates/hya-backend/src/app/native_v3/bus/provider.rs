//! A published slot belongs to one native generation. Do not look it up by
//! bundle name after activation, even if another generation has taken over.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures::{
    FutureExt,
    future::{BoxFuture, WeakShared},
};
use hya_native_v3_wire::{
    dispatch::bundle::{capability_provider, service},
    ffi::*,
    rpc::Packet,
    wire::{bundle::ExecuteCapabilityRequest, handshake::DescribeResponse},
};
use tokio_util::task::TaskTracker;

use super::super::{LazyLoaded, Peer, lock};
use super::{Policy, Waits, read_spec, write_spec};
use crate::app::bundle_runtime::NativeGeneration;
use crate::engine::hya_bus::{self as bus, CallContext, Endpoint, Error, Offer, Spec};
use crate::tool_loader::{BusContext, CallOptions, HOST_MESSAGE_BYTES, LoadedV3};

const INTERFACE: &str = "hya.native.v3.bundle.CapabilityProvider";

pub(crate) fn validate(d: &DescribeResponse, apis: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        d.capability_offers.len() <= bus::MAX_OFFERS,
        "too many hya-bus offers"
    );
    let mut exported = HashSet::new();
    let mut names = HashSet::new();
    for e in d
        .exports
        .iter()
        .filter(|e| e.interface_id == capability_provider::ID || e.interface == INTERFACE)
    {
        anyhow::ensure!(
            apis && e.interface == INTERFACE
                && e.interface_id == capability_provider::ID
                && e.revision == capability_provider::REVISION
                && e.handle != 0
                && !e.name.trim().is_empty()
                && names.insert(&e.name)
                && exported.insert(e.handle),
            "invalid hya-bus export"
        );
    }
    let mut declared = HashSet::new();
    let mut keys = HashSet::new();
    let has_service = d.exports.iter().any(|e| {
        e.interface == "hya.native.v3.bundle.Service"
            && (e.interface_id == 0 || e.interface_id == service::ID)
    });
    for row in &d.capability_offers {
        let spec = read_spec(row.spec.clone().ok_or(Error::Invalid)?)?;
        anyhow::ensure!(
            exported.contains(&row.handle)
                && (!row.needs_start || has_service)
                && keys.insert((spec.namespace, spec.operation, spec.major, spec.revision)),
            "invalid or repeated hya-bus contract"
        );
        declared.insert(row.handle);
    }
    anyhow::ensure!(exported == declared, "hya-bus export is missing a contract");
    Ok(())
}

type Load = BoxFuture<'static, Result<Arc<LoadedV3>, Error>>;

#[derive(Default)]
pub(crate) struct Instance {
    id: std::sync::OnceLock<u64>,
    retired: tokio_util::sync::CancellationToken,
    started: AtomicBool,
    stale: AtomicBool,
    active: TaskTracker,
    attempt: Mutex<Option<WeakShared<Load>>>,
}

impl Instance {
    pub(crate) fn id(&self) -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        *self.id.get_or_init(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }
    pub(crate) fn closed(&self) -> bool {
        self.retired.is_cancelled() || self.stale()
    }

    pub(crate) fn stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    pub(crate) fn invalidate(&self) {
        self.stale.store(true, Ordering::Release);
    }

    pub(crate) fn started(&self) {
        self.started.store(true, Ordering::Release);
    }

    pub(crate) fn retire(&self) {
        self.retired.cancel();
        self.active.close();
    }

    pub(super) async fn retiring(&self) {
        self.retired.cancelled().await;
    }

    /// A native endpoint may ignore cancellation. Detach cleanup after the
    /// normal teardown budget, keeping its generation alive until the last
    /// callback. Never send STOP concurrently with an admitted execution.
    pub(crate) async fn after_drain(&self, cleanup: impl Future<Output = ()> + Send + 'static) {
        let wait = self.active.wait();
        if tokio::time::timeout(crate::tool_loader::TEARDOWN_DEADLINE, wait)
            .await
            .is_ok()
        {
            cleanup.await;
        } else {
            let active = self.active.clone();
            tracing::warn!(
                pending = active.len(),
                "hya-bus deferring cleanup of retired instance"
            );
            tokio::spawn(async move {
                active.wait().await;
                cleanup.await;
            });
        }
    }

    // Every waiter observes exactly its attempt, including a load failure.
    // The weak reference cannot retain a retired generation or cache a failure.
    pub(in crate::app::native_v3) async fn load(
        &self,
        lazy: &Arc<LazyLoaded>,
    ) -> Result<Arc<LoadedV3>, Error> {
        if self.closed() {
            return Err(Error::Unavailable);
        }
        if let Some(loaded) = lazy.get_if_loaded() {
            return Ok(loaded.clone());
        }
        let work = {
            let mut slot = lock(&self.attempt);
            if let Some(existing) = slot.as_ref().and_then(WeakShared::upgrade) {
                existing
            } else {
                let lazy = lazy.clone();
                let work = async move {
                    lazy.get_or_load_async()
                        .await
                        .map_err(|_| Error::Unavailable)
                }
                .boxed()
                .shared();
                *slot = work.downgrade();
                work
            }
        };
        work.await
    }
}

struct Provider {
    generation: Weak<NativeGeneration>,
    policy: Arc<Policy>,
    waits: Arc<Waits>,
    handle: u64,
}

pub(crate) fn offers(
    generation: &Arc<NativeGeneration>,
    host: &super::AppHostRuntime,
) -> Result<Vec<Offer>, Error> {
    let desc = &generation.loaded.description;
    // A project-only copy or a server-only service in a CLI host cannot START.
    if generation.services.is_empty()
        && desc
            .exports
            .iter()
            .any(|e| e.interface == "hya.native.v3.bundle.Service")
    {
        return Ok(vec![]);
    }
    desc.capability_offers
        .iter()
        .map(|row| {
            Ok(Offer {
                spec: read_spec(row.spec.clone().ok_or(Error::Invalid)?)?,
                endpoint: Arc::new(Provider {
                    generation: Arc::downgrade(generation),
                    policy: host.bus_policy.clone(),
                    waits: host.bus_waits.clone(),
                    handle: row.handle,
                }),
            })
        })
        .collect()
}

impl Endpoint for Provider {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: &'a Spec,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<u8>, Error>> {
        Box::pin(async move {
            let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
            let lazy = &generation.loaded;
            let instance = &lazy.bus;
            let _edge = self.waits.enter(ctx.caller_instance, instance.id())?;
            // Hot providers without a service have no START barrier. Avoid
            // registering two waiters for a load that has already completed.
            // Admission below still checks retirement, revocation and cancellation.
            let loaded = if generation.services.is_empty()
                && let Some(raw) = lazy.get_if_loaded()
            {
                Arc::clone(raw)
            } else {
                tokio::select! {
                    biased;
                    () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                    () = instance.retiring() => return Err(Error::Unavailable),
                    result = async {
                        lazy.wait_services_ready().await;
                        if !generation.services.is_empty() && !instance.started.load(Ordering::Acquire) {
                            return Err(Error::Unavailable)
                        }
                        instance.load(lazy).await
                    } => result?,
                }
            };
            let method = capability_provider::EXECUTE;
            let encoding = loaded.encoding as u32;
            let packet = Packet::new(ExecuteCapabilityRequest {
                handle: self.handle,
                exact: Some(write_spec(spec.clone())),
                payload,
            })
            .encode(encoding)
            .map_err(|_| Error::Invalid)?;
            if packet.message.len() > HOST_MESSAGE_BYTES {
                return Err(Error::Limit);
            }
            let opts = CallOptions {
                interface_id: method.id.interface,
                method_id: method.id.method,
                encoding,
                deadline_mono_ns: ctx.deadline_mono_ns,
                ..Default::default()
            };
            let client = loaded.client();
            // Register before checking retirement. STOP closes admission and
            // waits for calls that already crossed this boundary.
            let _in_flight = instance.active.token();
            if instance.closed() {
                return Err(Error::Unavailable);
            }
            let policy = self.policy.snapshot();
            if policy.discover_only
                || !policy.allows(&ctx.caller, &lazy.description.bundle_id, spec, ctx.session)
            {
                return Err(Error::Denied);
            }
            BusContext {
                session: ctx.session,
                cancel: ctx.cancel.clone(),
                deadline_mono_ns: ctx.deadline_mono_ns,
            }
            .check()
            .map_err(|e| {
                if e.code == STATUS_CANCELLED {
                    Error::Cancelled
                } else {
                    Error::Deadline
                }
            })?;
            let call = client
                .invoke_for_session(ctx.session, opts, packet, None)
                .map_err(|_| Error::Unavailable)?;
            let reply = Peer::wait_with(&client, call, Some(&ctx.cancel)).await;
            if !reply.payload.attachments.is_empty() {
                return Err(Error::Limit);
            }
            let response = Peer::decode_reply_raw(encoding, method, reply)
                .map_err(|err| match err.code {
                    STATUS_CANCELLED => Error::Cancelled,
                    STATUS_DEADLINE_EXCEEDED => Error::Deadline,
                    STATUS_RESOURCE_EXHAUSTED => Error::Limit,
                    STATUS_INVALID_ARGUMENT => Error::Invalid,
                    STATUS_PERMISSION_DENIED => Error::Denied,
                    STATUS_UNAVAILABLE => Error::Unavailable,
                    _ => Error::BadReply,
                })?
                .message;
            if response.exact.and_then(|raw| read_spec(raw).ok()).as_ref() != Some(spec) {
                return Err(Error::BadReply);
            }
            if response.payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            Ok(response.payload)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_native_v3_wire::wire::{
        CapabilitySpec,
        handshake::{CapabilityOffer, Export},
    };

    fn sample() -> DescribeResponse {
        DescribeResponse {
            exports: vec![Export {
                interface: INTERFACE.into(),
                interface_id: capability_provider::ID,
                revision: 1,
                name: "normalize".into(),
                handle: 42,
                ..Default::default()
            }],
            capability_offers: vec![CapabilityOffer {
                handle: 42,
                needs_start: false,
                spec: Some(CapabilitySpec {
                    namespace: "demo/text".into(),
                    operation: "normalize".into(),
                    major: 1,
                    revision: 1,
                    schema_sha256: vec![9; 32],
                }),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn validates_ownership_export_shape_and_start_dependency() {
        let mut desc = sample();
        assert!(validate(&desc, true).is_ok());
        assert!(validate(&desc, false).is_err());
        desc.exports[0].interface_id = 0;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers[0].handle = 91;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers[0].needs_start = true;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers
            .push(desc.capability_offers[0].clone());
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers[0].spec = None;
        assert!(validate(&desc, true).is_err());
        let mut desc = sample();
        desc.capability_offers.clear();
        assert!(validate(&desc, true).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_execution_defers_cleanup_until_the_actual_terminal_callback() {
        let instance = Instance::default();
        let active = instance.active.token();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        instance.retire();
        let started = tokio::time::Instant::now();
        instance
            .after_drain(async move {
                let _ = tx.send(());
            })
            .await;
        assert!(started.elapsed() >= crate::tool_loader::TEARDOWN_DEADLINE);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(active);
        assert!(rx.await.is_ok());
    }

    #[tokio::test]
    async fn readiness_is_generation_local_and_retirement_drains_calls() {
        let old = Instance::default();
        let next = Instance::default();
        let in_flight = old.active.token();
        old.retire();
        old.started();
        assert!(old.closed());
        assert!(!next.closed());
        assert!(!next.started.load(Ordering::Acquire));
        assert!(old.active.wait().now_or_never().is_none());
        drop(in_flight);
        assert!(old.active.wait().now_or_never().is_some());
        next.invalidate();
        assert!(next.closed());
    }
}
