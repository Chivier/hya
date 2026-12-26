//! Accepts streams and hands their conduits to workers that outlive the
//! `OpenStream` call. Request metadata selects the behaviour.
use hya_bus::bus::{
    self, AcceptBusStreamRequest, AcceptBusStreamResponse, ExecuteCapabilityRequest,
    ExecuteCapabilityResponse, MountBuilder, provider,
};
use hya_bus::conduit::{ConduitBatch, ConduitRecord};
use hya_bus::dispatch::bundle::service;
use hya_bus::status::*;
use hya_bus::wire::{
    Empty, bundle as b,
    handshake::{DescribeResponse, Export},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, ServiceTask};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
#[path = "../../../../../tests/fixtures/bus_contract.rs"]
mod contract;

const CONTRACT: u64 = 10;
const API: u64 = 11;
const LEGACY: u64 = 12;
const WORKERS: usize = 4;

struct Job {
    recv: u64,
    send: u64,
    stream: u64,
    args: Value,
}

#[derive(Default)]
struct Stats {
    opened: AtomicU64,
    ended: AtomicU64,
    received: AtomicU64,
}

#[derive(Default)]
struct Streams {
    stats: Arc<Stats>,
    jobs: Mutex<Option<mpsc::UnboundedSender<Job>>>,
    workers: Mutex<Vec<ServiceTask>>,
}

impl BundleAuthor for Streams {
    fn new() -> Self {
        Self::default()
    }
    fn describe(&self) -> DescribeResponse {
        let mut d = DescribeResponse {
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service::ID,
                revision: service::REVISION,
                handle: 1,
                name: "workers".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        for mount in [
            MountBuilder::exclusive("test/text/normalize", CONTRACT).contract(contract::spec(1)),
            MountBuilder::exclusive("hya.api/stream", API).pure_mode(),
            MountBuilder::exclusive("hya.api/legacy-stream", LEGACY),
        ] {
            bus::mount(&mut d, mount.with_streams());
        }
        // Revision 1 of the interface has no `OpenStream`.
        for export in &mut d.exports {
            if export.handle == LEGACY {
                export.revision = 1;
            }
        }
        d
    }
    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
        hya_bus::register_interface!(router, service);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn records(stream: u64, args: &Value) -> ConduitBatch {
    let size = args["size"].as_u64().unwrap_or(0) as usize;
    (1..=args["count"].as_u64().unwrap_or(0))
        .map(|seq| ConduitRecord {
            kind: 1,
            flags: 0,
            session_id: 1,
            stream_id: stream,
            conflation_key: 0,
            seq,
            payload: vec![seq as u8; size],
        })
        .collect()
}

/// Let the other side fill both windows first.
async fn pause() {
    for _ in 0..2000 {
        tokio::task::yield_now().await;
    }
}

async fn serve(ctx: &CallContext<'_>, stats: &Stats, job: Job) -> Result<(), CallError> {
    let (recv, send) = (ctx.conduit(job.recv)?, ctx.conduit(job.send)?);
    let drain = async {
        while let Ok(batch) = recv.read(0, 8).await {
            stats
                .received
                .fetch_add(batch.len() as u64, Ordering::SeqCst);
        }
    };
    match job.args["mode"].as_str() {
        Some("echo") => {
            while let Ok(mut batch) = recv.read(0, 8).await {
                stats
                    .received
                    .fetch_add(batch.len() as u64, Ordering::SeqCst);
                if send.push(&mut batch).await.is_err() {
                    break;
                }
            }
            let _ = send.close();
        }
        // Read upload records until input EOF (`STATUS_CLOSED`), then send a
        // post-EOF summary reply batch and record any push error to `marker`.
        Some("collect") => {
            let mut seen = 0u64;
            while let Ok(batch) = recv.read(0, 8).await {
                let n = batch.len() as u64;
                seen += n;
                stats.received.fetch_add(n, Ordering::SeqCst);
            }
            if let Some(ms) = job.args["delay_ms"].as_u64() {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            let reply_args = json!({
                "count": job.args["reply_count"].as_u64().unwrap_or(1),
                "size": job.args["reply_size"].as_u64().unwrap_or(4),
            });
            let mut out = records(job.stream, &reply_args);
            let reply_error = send.push(&mut out).await.err().map(|e| e.code);
            let _ = send.close();
            if let Some(marker) = job.args["marker"].as_str() {
                let report = json!({
                    "received": seen,
                    "reply_error": reply_error,
                });
                let tmp = format!("{marker}.tmp");
                if std::fs::write(&tmp, report.to_string()).is_ok() {
                    let _ = std::fs::rename(&tmp, marker);
                }
            }
        }
        Some("duplex") => {
            let mut out = records(job.stream, &job.args);
            let _ = tokio::join!(send.push(&mut out), async {
                pause().await;
                drain.await;
            });
        }
        // The reader has not seen most of the records when this side closes.
        Some("burst") => {
            let _ = send.push(&mut records(job.stream, &job.args)).await;
            let _ = send.close();
            drain.await;
        }
        // Read nothing until the test says so.
        Some("late") => {
            let release = job.args["release"].as_str().unwrap_or_default();
            while !std::path::Path::new(release).exists() && !ctx.cancellation().is_cancelled() {
                tokio::task::yield_now().await;
            }
            drain.await;
        }
        Some("close") => {
            let _ = recv.close();
            let _ = send.close();
        }
        _ => drain.await,
    }
    stats.ended.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

impl service::Handler<CallContext<'_>, AttachmentData> for Streams {
    async fn start(
        &self,
        ctx: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<Empty, AttachmentData>, CallError> {
        let (tx, rx) = mpsc::unbounded_channel::<Job>();
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        for _ in 0..WORKERS {
            let (rx, stats) = (Arc::clone(&rx), Arc::clone(&self.stats));
            let worker = ctx.spawn_service(move |ctx| {
                Box::pin(async move {
                    loop {
                        let job = async { rx.lock().await.recv().await };
                        let job = tokio::select! {
                            () = ctx.cancellation().cancelled() => return Ok(()),
                            job = job => job,
                        };
                        let Some(job) = job else { return Ok(()) };
                        serve(ctx, &stats, job).await?;
                    }
                })
            })?;
            lock(&self.workers).push(worker);
        }
        *lock(&self.jobs) = Some(tx);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<Empty, AttachmentData>, CallError> {
        lock(&self.jobs).take();
        let workers = std::mem::take(&mut *lock(&self.workers));
        for worker in workers {
            worker.stop().await?;
        }
        Ok(Packet::default())
    }
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Streams {
    /// Report what the workers saw.
    async fn execute(
        &self,
        _: &CallContext<'_>,
        req: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        let read = |n: &AtomicU64| n.load(Ordering::SeqCst);
        let stats = json!({
            "opened": read(&self.stats.opened),
            "ended": read(&self.stats.ended),
            "received": read(&self.stats.received),
        });
        Ok(Packet::new(ExecuteCapabilityResponse {
            exact: req.message.exact,
            payload: stats.to_string().into_bytes(),
            prepared_event_offers: Vec::new(),
        }))
    }

    async fn open_stream(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<AcceptBusStreamRequest, AttachmentData>,
    ) -> Result<Packet<AcceptBusStreamResponse, AttachmentData>, CallError> {
        let msg = req.message;
        let (point, exact) = match msg.handle {
            CONTRACT => ("test/text/normalize", Some(contract::spec(1))),
            API => ("hya.api/stream", None),
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        // Two bundles that tie on the contract's mount occupy no layer of it.
        let placed = match msg.mount_point.as_deref() {
            Some(at) => at == point,
            None => exact.is_some(),
        };
        if msg.exact != exact || !placed || msg.stack_cursor != 0 {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let args: Value = serde_json::from_slice(&msg.metadata).unwrap_or_default();
        let mode = args["mode"].as_str().unwrap_or_default().to_owned();
        let job = Job {
            recv: msg.recv_conduit.ok_or(STATUS_INVALID_ARGUMENT)?.id,
            send: msg.send_conduit.ok_or(STATUS_INVALID_ARGUMENT)?.id,
            stream: msg.stream_id,
            args,
        };
        // Also after a refusal, so that the test sees the conduits close.
        self.stats.opened.fetch_add(1, Ordering::SeqCst);
        lock(&self.jobs)
            .as_ref()
            .ok_or(STATUS_UNAVAILABLE)?
            .send(job)
            .map_err(|_| STATUS_UNAVAILABLE)?;
        if mode == "hang" {
            ctx.cancellation().cancelled().await;
        }
        Ok(Packet::new(AcceptBusStreamResponse {
            accepted: mode != "refuse",
            exact: if mode == "wrong" {
                Some(contract::spec(2))
            } else {
                msg.exact
            },
        }))
    }
}
hya_bus::export_native_bundle_v3!(Streams, id = "test/bus-stream", version = "1.0.0");
