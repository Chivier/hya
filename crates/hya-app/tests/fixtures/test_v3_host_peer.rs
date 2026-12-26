//! The test client and endpoint use the published v3 bundle runtime and C ABI.
#![allow(missing_docs, clippy::unwrap_used)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use hya_native_v3_wire::{
    bundle_runtime::{self, AttachmentData, Config, Request, Response},
    dispatch::{
        self,
        bundle::{admission, bundle_api, commit_observer, hook, reducer, service},
        host::{
            bundle_storage, event_bus, model_caller, session_store, stream_governor, turn_runner,
        },
    },
    ffi::*,
    rpc::{CallError, Encoded, FrameBatch, Method, Packet, WireMessage},
    wire::{self as w, bundle as b, handshake as hs, host as h, stream},
};

const ID: &str = "test/host-peer";
const ADMIT: u64 = 41;
const COMMIT: u64 = 42;
static RECEIPTS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
const HOOK: u64 = 45;
const HOOK_COMMIT: u64 = 46;
const GOVERNOR_SERVICE: u64 = 47;
static HOOKS: LazyLock<Mutex<HashMap<String, HookProbe>>> = LazyLock::new(Mutex::default);
static HOOK_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static OBSERVERS: LazyLock<Mutex<HashMap<usize, PeerConduit>>> = LazyLock::new(Mutex::default);

#[derive(Clone)]
struct PeerConduit {
    observer: Arc<Observer>,
    host: usize,
    drain: ConduitDrainBatchFn,
    release: ReleaseBatchBufFn,
}

#[derive(Default)]
struct Observer {
    edges: AtomicU64,
    pause: AtomicBool,
    restored: AtomicU64,
    conduit_ids: Mutex<HashSet<u64>>,
    records: Mutex<Vec<Vec<u8>>>,
    changed: tokio::sync::Notify,
    governor_granted: AtomicBool,
    service_calls: Mutex<HashMap<u64, (u64, u64)>>,
    fail_next_start: AtomicBool,
    hang_service_stop: AtomicBool,
    service_stop_entered: tokio::sync::Notify,
    hold_service_start: AtomicBool,
    service_start_entered: tokio::sync::Notify,
    release_service_start: tokio::sync::Notify,
}

#[derive(Default)]
struct HookProbe {
    permission_calls: u64,
    permission_asks: Vec<serde_json::Value>,
    concurrent_permissions: u64,
    before_calls: u64,
    close_calls: u64,
    visibility_calls: u64,
    readiness_started: bool,
    readiness_requested: bool,
    ready: bool,
    staging_target: Option<String>,
    staging_token: u64,
    committed: bool,
    headless_started: bool,
    headless_cancelled: bool,
}

unsafe extern "C" fn observe_notify(ctx: *mut c_void, id: u64, edge: u32) {
    CONDUIT_EDGE.notify_waiters();
    let key = ctx as usize;
    let Some(peer) = OBSERVERS.lock().unwrap().get(&key).cloned() else {
        return;
    };
    if !peer.observer.conduit_ids.lock().unwrap().contains(&id) {
        return;
    }
    if edge == CONDUIT_CLOSED {
        let empty = {
            let mut ids = peer.observer.conduit_ids.lock().unwrap();
            ids.remove(&id);
            ids.is_empty()
        };
        if empty {
            OBSERVERS.lock().unwrap().remove(&key);
        }
        return;
    }
    if edge != CONDUIT_READABLE {
        return;
    }
    peer.observer.edges.fetch_add(1, Ordering::SeqCst);
    if !peer.observer.pause.load(Ordering::SeqCst) {
        drain_observations(&peer, id);
    }
    peer.observer.changed.notify_waiters();
}

fn drain_observations(peer: &PeerConduit, id: u64) {
    let host = peer.host as *mut c_void;
    let mut records = peer.observer.records.lock().unwrap();
    loop {
        let mut batch = [MaybeUninit::<ConduitRead>::uninit(); 64];
        let mut count = 0;
        let status = unsafe {
            (peer.drain)(
                host,
                id,
                0,
                batch.as_mut_ptr().cast(),
                batch.len(),
                &mut count,
            )
        };
        if status != STATUS_OK || count == 0 {
            break;
        }
        for entry in &batch[..count] {
            let entry = unsafe { entry.assume_init_ref() };
            let bytes = unsafe { std::slice::from_raw_parts(entry.payload.ptr, entry.payload.len) };
            records.push(bytes.to_vec());
            unsafe { (peer.release)(host, entry.header.slab_id) };
        }
    }
}

static COMMITTED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// # Safety
///
/// `host` must point to a valid host table for the duration of the call.
#[cfg(unix)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hya_v3_entry(
    host: *const HostTable,
    bundle: *mut BundleTable,
) -> StatusCode {
    // Tests fail one load by running it on a thread with this OS name (this library has its
    // own std, so `std::thread::current().name()` does not see the name).
    let mut name = [0; 16];
    if unsafe {
        libc::pthread_getname_np(libc::pthread_self(), name.as_mut_ptr(), name.len()) == 0
            && std::ffi::CStr::from_ptr(name.as_ptr()).to_bytes() == b"fail-v3-entry"
    } {
        return STATUS_UNAVAILABLE;
    }
    let observer = Arc::new(Observer::default());
    let dispatch_observer = observer.clone();
    let status = unsafe {
        let conduits = PeerConduits {
            ctx: (*host).ctx as usize,
            drain: (*host).conduit_drain_batch.unwrap(),
            close: (*host).conduit_close.unwrap(),
            release: (*host).release_batch_buf.unwrap(),
        };
        bundle_runtime::enter(ID, host, bundle, || {
            let states = Arc::new(Mutex::new(ReducerFixture::default()));
            Config {
                concurrency: hs::Concurrency::Concurrent,
                bootstrap_encoding: ENCODING_PROTOBUF,
                dispatch: Box::new(move |request| {
                    Box::pin(serve(
                        request,
                        states.clone(),
                        conduits,
                        dispatch_observer.clone(),
                    ))
                }),
            }
        })
    };
    if status == STATUS_OK {
        unsafe {
            let peer = PeerConduit {
                observer,
                host: (*host).ctx as usize,
                drain: (*host).conduit_drain_batch.unwrap(),
                release: (*host).release_batch_buf.unwrap(),
            };
            OBSERVERS
                .lock()
                .unwrap()
                .insert((*bundle).ctx as usize, peer);
            (*bundle).conduit_notify = Some(observe_notify);
        }
    }
    status
}

async fn serve(
    mut req: Request<'_>,
    states: Arc<Mutex<ReducerFixture>>,
    conduits: PeerConduits,
    observer: Arc<Observer>,
) -> Response {
    let encoding = req.context.encoding;
    match (req.interface, req.method) {
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_DESCRIBE) => {
            let requires = dispatch::INTERFACES
                .iter()
                .filter(|(_, id)| (1..=7).contains(id))
                .map(|(name, _)| hs::InterfaceRequirement {
                    interface: (*name).into(),
                    min_revision: 1,
                    ..Default::default()
                })
                .collect();
            let exports = [
                ("Admission", admission::ID, ADMIT),
                ("CommitObserver", commit_observer::ID, COMMIT),
                ("CommitObserver", commit_observer::ID, HOOK_COMMIT),
                ("Service", service::ID, GOVERNOR_SERVICE),
            ]
            .into_iter()
            .map(|(name, id, handle)| hs::Export {
                interface: format!("hya.native.v3.bundle.{name}"),
                interface_id: id,
                revision: 1,
                handle,
                name: format!("{}-{handle}", name.to_ascii_lowercase()),
                ..Default::default()
            })
            .collect();
            Packet::<_, AttachmentData>::new(hs::DescribeResponse {
                bundle_id: ID.into(),
                bundle_version: "1.0.0".into(),
                encodings: vec![ENCODING_PROTOBUF as i32, ENCODING_PROTOJSON as i32],
                concurrency: hs::Concurrency::Concurrent as i32,
                requires,
                optional: vec![
                    hs::InterfaceRequirement {
                        interface: "hya.native.v3.host.StreamGovernor".into(),
                        min_revision: 1,
                        ..Default::default()
                    },
                    hs::InterfaceRequirement {
                        interface: "hya.native.v3.host.ProviderAccounts".into(),
                        min_revision: 1,
                        ..Default::default()
                    },
                    hs::InterfaceRequirement {
                        interface: "hya.native.v3.host.Interactions".into(),
                        min_revision: 1,
                        ..Default::default()
                    },
                ],
                conduits: [
                    ("hooks", w::DeliveryClass::LosslessOrdered),
                    ("latest", w::DeliveryClass::Conflatable),
                ]
                .into_iter()
                .map(|(name, class)| hs::ConduitDeclaration {
                    name: name.into(),
                    direction: w::Direction::HostToBundle as i32,
                    class: class as i32,
                    message_type: "hya.native.v3.stream.HookObservation".into(),
                    session_byte_cap: 65536,
                    ..Default::default()
                })
                .collect(),
                exports,
                registrations: vec![
                    hs::Registration {
                        handle: 44,
                        interface_id: reducer::ID,
                        descriptor: Some(hs::registration::Descriptor::Reducer(
                            b::ReducerRegistration {
                                owner_bundle: ID.into(),
                                schema_version: 1,
                                observed_bundles: vec![],
                            },
                        )),
                    },
                    hook_registration(),
                    hs::Registration {
                        interface_id: bundle_api::ID,
                        handle: 43,
                        descriptor: Some(hs::registration::Descriptor::Api(b::ApiRegistration {
                            endpoints: vec![b::Endpoint {
                                id: "offer".into(),
                                path: "/offer".into(),
                                method: w::HttpMethod::Post as i32,
                                scope: b::ApiScope::Session as i32,
                                ..Default::default()
                            }],
                        })),
                    },
                ],
                ..Default::default()
            })
            .encode(encoding)
            .into()
        }
        (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_NEGOTIATE) => {
            if let Ok(negotiate) = req.take_packet().decode::<hs::NegotiateRequest>(encoding) {
                observer.governor_granted.store(
                    negotiate
                        .message
                        .granted
                        .iter()
                        .any(|g| g.interface_id == stream_governor::ID),
                    Ordering::Relaxed,
                );
                let mut ids = observer.conduit_ids.lock().unwrap();
                for grant in negotiate.message.conduits {
                    if let Some(conduit) = grant.conduit {
                        ids.insert(conduit.id);
                    }
                }
            }
            Response::ok(Vec::new())
        }
        (reducer::ID, method) => {
            states
                .lock()
                .unwrap()
                .dispatch(method, encoding, req.take_packet())
        }
        (702, 8) => {
            let reply = req
                .take_packet()
                .decode::<h::SubscribeResponse>(encoding)
                .unwrap()
                .message;
            conduits.read(reply.conduit.unwrap().id).await
        }
        (702, 9) => {
            let reply = req
                .take_packet()
                .decode::<h::SubscribeResponse>(encoding)
                .unwrap()
                .message;
            let mut closed = ConduitCloseResult {
                undelivered_lossless: 0,
            };
            let status = unsafe {
                (conduits.close)(
                    conduits.ctx as *mut _,
                    reply.conduit.unwrap().id,
                    &mut closed,
                )
            };
            assert_eq!(closed.undelivered_lossless, 0);
            Response::status(status)
        }
        (702, 10) => {
            let stats = states.lock().unwrap();
            let resident = stats
                .active
                .values()
                .map(|state| state.bytes())
                .sum::<usize>();
            Response::ok(
                serde_json::to_vec(&[
                    stats.active.len(),
                    resident,
                    stats.applies,
                    stats.reads,
                    stats.restores,
                    stats.releases,
                ])
                .unwrap(),
            )
        }
        (admission::ID, _) => {
            let request = req
                .take_packet()
                .decode::<b::AdmitRequest>(encoding)
                .unwrap()
                .message;
            assert_eq!(request.handle, ADMIT);
            assert_ne!(req.context.context_token, 0);
            let status = req
                .call_host_typed(
                    turn_runner::TURN_STATUS,
                    Packet::new(w::SessionRef {
                        session: request.session.clone(),
                    }),
                )
                .await
                .unwrap();
            assert!(request.turn_id.is_some());
            assert_eq!(request.turn_id, status.message.turn_id);
            // Reenter the host on the same session. If the outer call did not
            // hold its lease, this would run another turn.
            let err = req
                .call_host_typed(
                    turn_runner::RUN_TURN,
                    Packet::new(h::TurnStartInput {
                        session: request.session,
                        start: h::TurnStart::IfIdle as i32,
                        ..Default::default()
                    }),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, STATUS_ABORTED);
            Packet::<_, AttachmentData>::new(b::AdmitResponse::default())
                .encode(encoding)
                .into()
        }
        (commit_observer::ID, _) => {
            let notice = req
                .take_packet()
                .decode::<b::CommitNotice>(encoding)
                .unwrap()
                .message;
            match notice.receipt_id {
                COMMIT => {
                    RECEIPTS.lock().unwrap().push(notice.staging_token);
                    COMMITTED.notify_waiters();
                }
                HOOK_COMMIT => {
                    let mut probes = HOOKS.lock().unwrap();
                    let probe = probes
                        .values_mut()
                        .find(|probe| probe.staging_token == notice.staging_token)
                        .unwrap();
                    probe.committed = true;
                    HOOK_CHANGED.notify_waiters();
                }
                _ => unreachable!(),
            }
            Response::ok(Vec::new())
        }
        (bundle_api::ID, _) => {
            let request = req
                .take_packet()
                .decode::<b::HandleRequest>(encoding)
                .unwrap()
                .message;
            assert_eq!(request.handle, 43);
            let mut packet = Packet::new(w::BundleApiResult {
                status: 200,
                ..Default::default()
            });
            let payload = packet
                .attach(AttachmentData {
                    media: MEDIA_JSON,
                    bytes: br#"{"explicit":true}"#.to_vec(),
                })
                .unwrap();
            // The JSON body deliberately looks like the old convention. Only
            // the typed offer may result in a grant.
            packet.message.body = Some(packet.attach(AttachmentData { media: MEDIA_JSON, bytes: br#"{"events":[{"type":"extension","bundle":"test/host-peer","kind":"fake"}]}"#.to_vec() }).unwrap());
            packet
                .message
                .prepared_event_offers
                .push(w::PreparedEventOffer {
                    session: request.session.unwrap(),
                    kind: "offered".into(),
                    payload: Some(payload),
                });
            packet.encode(encoding).into()
        }
        (service::ID, dispatch::SERVICE_START) => {
            let request = req.take_packet().decode::<b::ExportRef>(encoding).unwrap();
            assert_eq!(request.message.handle, GOVERNOR_SERVICE);
            observer
                .service_calls
                .lock()
                .unwrap()
                .entry(request.message.handle)
                .or_default()
                .0 += 1;
            if observer.hold_service_start.swap(false, Ordering::Relaxed) {
                observer.service_start_entered.notify_one();
                observer.release_service_start.notified().await;
            }
            if observer.fail_next_start.swap(false, Ordering::Relaxed) {
                return Response::status(STATUS_FAILED_PRECONDITION);
            }
            if let Err(error) = recover_claims(&req).await {
                return Response::from(Err(error));
            }
            if !observer.governor_granted.load(Ordering::Relaxed) {
                return Response::ok(Vec::new());
            }
            let tiers = [1, 2, 3]
                .into_iter()
                .enumerate()
                .map(|(depth, capacity)| h::StreamTier {
                    min_depth: depth as u32,
                    max_depth: (depth < 2).then_some(depth as u32),
                    capacity,
                    reserved: capacity,
                })
                .collect();
            req.call_host_typed(
                stream_governor::CONFIGURE,
                Packet::new(h::ConfigureRequest {
                    tiers,
                    total_capacity: 6,
                }),
            )
            .await
            .and_then(|packet| packet.encode(encoding))
            .into()
        }
        (service::ID, dispatch::SERVICE_STOP) => {
            let request = req
                .take_packet()
                .decode::<b::StopRequest>(encoding)
                .unwrap();
            if observer.hang_service_stop.swap(false, Ordering::Relaxed) {
                observer.service_stop_entered.notify_one();
                req.cancelled().await;
                return Response::status(STATUS_CANCELLED);
            }
            let mut calls = observer.service_calls.lock().unwrap();
            let (starts, stops) = calls.entry(request.message.handle).or_default();
            *stops += 1;
            if *stops > (*starts).max(1) {
                return Response::status(STATUS_FAILED_PRECONDITION);
            }
            Response::ok(Vec::new())
        }
        (service::ID, dispatch::SERVICE_HEALTH) => {
            Packet::<_, AttachmentData>::new(b::HealthResponse {
                healthy: true,
                status: "ok".into(),
                details: None,
            })
            .encode(encoding)
            .into()
        }
        (hook::ID, dispatch::HOOK_INTERCEPT) => intercept(req, &observer).await,
        (hook::ID, dispatch::HOOK_AWAIT_READINESS) => {
            let request = req
                .take_packet()
                .decode::<b::AwaitReadinessRequest>(encoding)
                .unwrap();
            assert_eq!(request.message.readiness_handle, 123);
            let session = HOOKS
                .lock()
                .unwrap()
                .iter()
                .find(|(_, probe)| probe.readiness_started)
                .map(|(key, _)| key.clone())
                .unwrap();
            HOOKS
                .lock()
                .unwrap()
                .get_mut(&session)
                .unwrap()
                .readiness_requested = true;
            HOOK_CHANGED.notify_waiters();
            loop {
                let changed = HOOK_CHANGED.notified();
                if HOOKS.lock().unwrap()[&session].ready {
                    break;
                }
                changed.await;
            }
            Response::ok(Vec::new())
        }
        (hook::ID, dispatch::HOOK_INVOKE_DECLARED) => {
            let packet = req
                .take_packet()
                .decode::<b::InvokeDeclaredRequest>(encoding)
                .unwrap();
            let declared = packet.message.declared.as_ref().unwrap();
            assert_eq!(declared.point, "test/host-peer:custom");
            let mut reply = Packet::new(b::InvokeDeclaredResponse::default());
            let input = packet.attachment(declared.input.as_ref().unwrap()).unwrap();
            reply.message.output = Some(
                reply
                    .attach(AttachmentData {
                        media: input.media,
                        bytes: input.bytes.clone(),
                    })
                    .unwrap(),
            );
            reply.encode(encoding).into()
        }
        (703, 15) => {
            let request = req.take_packet().decode::<b::ExportRef>(encoding).unwrap();
            let calls = observer.service_calls.lock().unwrap();
            let (starts, stops) = calls
                .get(&request.message.handle)
                .copied()
                .unwrap_or_default();
            Packet::<_, AttachmentData>::new(b::AwaitReadinessRequest {
                handle: starts,
                readiness_handle: stops,
            })
            .encode(encoding)
            .into()
        }
        (703, 16) => {
            observer.fail_next_start.store(true, Ordering::Relaxed);
            Response::ok(Vec::new())
        }
        (703, 17) => {
            observer.hang_service_stop.store(true, Ordering::Relaxed);
            Response::ok(Vec::new())
        }
        (703, 18) => {
            observer.service_stop_entered.notified().await;
            Response::ok(Vec::new())
        }
        (703, 19) => {
            observer.hold_service_start.store(true, Ordering::Relaxed);
            Response::ok(Vec::new())
        }
        (703, 20) => {
            observer.service_start_entered.notified().await;
            Response::ok(Vec::new())
        }
        (703, 21) => {
            observer.release_service_start.notify_one();
            Response::ok(Vec::new())
        }
        (703, method) => {
            let session = req
                .take_packet()
                .decode::<w::SessionRef>(encoding)
                .unwrap()
                .message
                .session;
            match method {
                1 => {
                    let probes = HOOKS.lock().unwrap();
                    let (permission, visibility) = probes.get(&session).map_or((0, 0), |probe| {
                        (probe.permission_calls, probe.visibility_calls)
                    });
                    Packet::<_, AttachmentData>::new(b::AwaitReadinessRequest {
                        handle: visibility,
                        readiness_handle: permission,
                    })
                    .encode(encoding)
                    .into()
                }
                2 => {
                    loop {
                        let changed = HOOK_CHANGED.notified();
                        if HOOKS
                            .lock()
                            .unwrap()
                            .get(&session)
                            .is_some_and(|probe| probe.readiness_requested)
                        {
                            break;
                        }
                        changed.await;
                    }
                    Response::ok(Vec::new())
                }
                23 => {
                    let asks = HOOKS
                        .lock()
                        .unwrap()
                        .get(&session)
                        .map(|p| p.permission_asks.clone())
                        .unwrap_or_default();
                    Packet::<_, AttachmentData>::new(w::SessionRef {
                        session: serde_json::to_string(&asks).unwrap(),
                    })
                    .encode(encoding)
                    .into()
                }
                9 => {
                    HOOKS.lock().unwrap().entry(session).or_default().ready = true;
                    HOOK_CHANGED.notify_waiters();
                    Response::ok(Vec::new())
                }
                3 => {
                    let (session, target) = session.split_once('/').unwrap();
                    HOOKS
                        .lock()
                        .unwrap()
                        .entry(session.into())
                        .or_default()
                        .staging_target = Some(target.into());
                    Response::ok(Vec::new())
                }
                4 | 7 | 8 => {
                    loop {
                        let changed = HOOK_CHANGED.notified();
                        if HOOKS
                            .lock()
                            .unwrap()
                            .get(&session)
                            .is_some_and(|probe| match method {
                                4 => probe.committed,
                                7 => probe.headless_started,
                                _ => probe.headless_cancelled,
                            })
                        {
                            break;
                        }
                        changed.await;
                    }
                    Response::ok(Vec::new())
                }
                5 | 6 => {
                    if method == 6 {
                        loop {
                            let changed = observer.changed.notified();
                            if observer.records.lock().unwrap().len() >= 64 {
                                break;
                            }
                            changed.await;
                        }
                    }
                    let records = observer.records.lock().unwrap();
                    for record in records.iter() {
                        let observation = Encoded::<AttachmentData> {
                            message: record.clone(),
                            attachments: vec![],
                        }
                        .decode::<stream::HookObservation>(encoding)
                        .unwrap()
                        .message;
                        assert_eq!(observation.hook_point_id, "event");
                        let value: serde_json::Value =
                            serde_json::from_slice(&observation.payload_json).unwrap();
                        assert_eq!(value["event"]["type"], "todos_updated");
                    }
                    Packet::<_, AttachmentData>::new(b::AwaitReadinessRequest {
                        handle: records.len() as u64,
                        readiness_handle: observer.edges.load(Ordering::SeqCst),
                    })
                    .encode(encoding)
                    .into()
                }
                10 => {
                    observer.pause.store(true, Ordering::SeqCst);
                    Response::ok(Vec::new())
                }
                11 | 12 | 22 => {
                    if method == 11 {
                        let peer = OBSERVERS
                            .lock()
                            .unwrap()
                            .values()
                            .find(|peer| Arc::ptr_eq(&peer.observer, &observer))
                            .unwrap()
                            .clone();
                        drain_observations(&peer, session.parse().unwrap());
                    } else {
                        let count = session.parse::<usize>().unwrap();
                        loop {
                            let changed = observer.changed.notified();
                            let seen = {
                                let records = observer.records.lock().unwrap();
                                if method == 22 {
                                    records
                                        .iter()
                                        .filter(|record| {
                                            Encoded::<AttachmentData> {
                                                message: (*record).clone(),
                                                attachments: vec![],
                                            }
                                            .decode::<stream::HookObservation>(encoding)
                                            .unwrap()
                                            .message
                                            .hook_point_id
                                            .starts_with("interaction.")
                                        })
                                        .count()
                                } else {
                                    records.len()
                                }
                            };
                            if seen >= count {
                                break;
                            }
                            changed.await;
                        }
                    }
                    let observations: Vec<_> = observer
                        .records
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|record| {
                            Encoded::<AttachmentData> {
                                message: record.clone(),
                                attachments: vec![],
                            }
                            .decode::<stream::HookObservation>(encoding)
                            .unwrap()
                            .message
                        })
                        .collect();
                    Packet::<_, AttachmentData>::new(stream::HookObservation {
                        payload_json: serde_json::to_vec(&observations).unwrap(),
                        ..Default::default()
                    })
                    .encode(encoding)
                    .into()
                }
                13 => {
                    let probes = HOOKS.lock().unwrap();
                    Packet::<_, AttachmentData>::new(b::AwaitReadinessRequest {
                        handle: probes.get(&session).map_or(0, |probe| probe.close_calls),
                        readiness_handle: observer.restored.load(Ordering::SeqCst),
                    })
                    .encode(encoding)
                    .into()
                }
                14 => {
                    let probes = HOOKS.lock().unwrap();
                    Packet::<_, AttachmentData>::new(b::AwaitReadinessRequest {
                        handle: probes.get(&session).map_or(0, |probe| probe.before_calls),
                        readiness_handle: 0,
                    })
                    .encode(encoding)
                    .into()
                }
                _ => Response::status(STATUS_UNIMPLEMENTED),
            }
        }
        (701, method) => {
            let packet = req.take_packet();
            req.call_host_encoded(method >> 16, method & 0xffff, packet)
                .await
        }
        (702, 1) => {
            let packet = req.take_packet();
            first_frame::<_, _, stream::TransientState>(
                &req,
                bundle_storage::SUBSCRIBE_TRANSIENT_STATE,
                packet,
            )
            .await
            .into()
        }
        (702, 2) => {
            let packet = req.take_packet();
            first_frame::<_, _, stream::ObserverEvent>(&req, event_bus::SUBSCRIBE, packet)
                .await
                .into()
        }
        (702, 3) => {
            let packet = req.take_packet().decode::<h::ModelCall>(encoding).unwrap();
            let mut updates = Vec::new();
            let unary = req
                .call_host_counted(
                    model_caller::STREAM,
                    packet,
                    NonZeroU64::MIN,
                    |frame: FrameBatch<stream::ModelChunk, AttachmentData>| {
                        assert_eq!(frame.items, NonZeroU64::MIN);
                        updates.push(frame.packet.message.update.unwrap());
                        1
                    },
                )
                .await;
            match unary {
                Ok(result) => {
                    assert!(result.message.conduit.is_none());
                    assert!(updates.iter().any(|update| matches!(update, stream::model_chunk::Update::TextDelta(value) if value == "fixture")));
                    assert!(matches!(
                        updates.last(),
                        Some(stream::model_chunk::Update::Finished(_))
                    ));
                    Response::ok(Vec::new())
                }
                Err(error) => Response::from(Err(error)),
            }
        }
        (702, 4) => {
            let mut packet = req
                .take_packet()
                .decode::<h::StageExtensionEventRequest>(encoding)
                .unwrap();
            packet.message.staging_token = req.context.context_token;
            req.call_host_typed(dispatch::host::session_store::STAGE_EXTENSION_EVENT, packet)
                .await
                .and_then(|reply| reply.encode(encoding))
                .into()
        }
        (702, 5) => {
            loop {
                let notify = COMMITTED.notified();
                if let Some(token) = RECEIPTS.lock().unwrap().pop() {
                    assert_ne!(token, 0);
                    break;
                }
                notify.await;
            }
            Response::ok(Vec::new())
        }
        (702, 20) => {
            let packet = req.take_packet().decode(encoding).unwrap();
            counted_turn(&req, turn_runner::RUN_TURN, packet)
                .await
                .into()
        }
        (702, 21) => {
            let turn = req
                .take_packet()
                .decode::<h::TurnStartInput>(encoding)
                .unwrap();
            let packet = Packet {
                message: h::RunTurnWithAdmissionRequest {
                    turn: Some(turn.message),
                    admission_handle: ADMIT,
                },
                attachments: turn.attachments,
            };
            counted_turn(&req, turn_runner::RUN_TURN_WITH_ADMISSION, packet)
                .await
                .into()
        }
        (702, 22) => {
            let packet = req.take_packet();
            first_frame::<_, _, stream::TurnStarted>(
                &req,
                turn_runner::SPAWN_SESSION_AND_RUN,
                packet,
            )
            .await
            .into()
        }
        _ => Response::status(STATUS_UNIMPLEMENTED),
    }
}

async fn counted_turn<I: WireMessage>(
    req: &Request<'_>,
    method: Method<I, h::TurnOutcome>,
    packet: Packet<I, AttachmentData>,
) -> Result<Encoded<AttachmentData>, CallError> {
    let mut started = None;
    let outcome = req
        .call_host_counted(
            method,
            packet,
            NonZeroU64::MIN,
            |frame: FrameBatch<stream::TurnStarted, AttachmentData>| {
                assert_eq!(frame.items, NonZeroU64::MIN);
                assert!(started.replace(frame.packet.message).is_none());
                0
            },
        )
        .await?;
    let started = started.ok_or(STATUS_DATA_LOSS)?;
    assert_eq!(started.session, outcome.message.session);
    assert_eq!(Some(started.turn_id), outcome.message.turn_id);
    outcome.encode(req.context.encoding)
}

async fn first_frame<I: WireMessage, O: WireMessage, F: WireMessage>(
    req: &Request<'_>,
    method: Method<I, O>,
    input: Encoded<AttachmentData>,
) -> Result<Encoded<AttachmentData>, CallError> {
    let encoding = req.context.encoding;
    let input = input.decode(encoding)?;
    let (send, frame) = tokio::sync::oneshot::channel();
    let mut send = Some(send);
    let stream = req.call_host_counted(
        method,
        input,
        NonZeroU64::MIN,
        |item: FrameBatch<F, AttachmentData>| {
            assert_eq!(item.items, NonZeroU64::MIN);
            send.take().unwrap().send(item.packet).ok().unwrap();
            0
        },
    );
    tokio::select! {
        result = stream => Err(result.err().unwrap_or_else(|| STATUS_DATA_LOSS.into())),
        item = frame => item.unwrap().encode(encoding),
    }
}

#[derive(Clone, Copy)]
struct PeerConduits {
    ctx: usize,
    drain: ConduitDrainBatchFn,
    close: ConduitCloseFn,
    release: ReleaseBatchBufFn,
}

static CONDUIT_EDGE: tokio::sync::Notify = tokio::sync::Notify::const_new();

impl PeerConduits {
    async fn read(self, id: u64) -> Response {
        loop {
            let notified = CONDUIT_EDGE.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut row = std::mem::MaybeUninit::<ConduitRead>::uninit();
                let mut read = 0;
                let status = unsafe {
                    (self.drain)(self.ctx as *mut _, id, 0, row.as_mut_ptr(), 1, &mut read)
                };
                if status != STATUS_OK {
                    return Response::status(status);
                }
                if read != 0 {
                    let row = unsafe { row.assume_init() };
                    let data =
                        unsafe { std::slice::from_raw_parts(row.payload.ptr, row.payload.len) }
                            .to_vec();
                    unsafe { (self.release)(self.ctx as *mut _, row.header.slab_id) };
                    return Response::ok(data);
                }
            }
            notified.await;
        }
    }
}

#[derive(Clone, Default)]
struct FixtureState {
    count: usize,
    padding: Arc<[u8]>,
}

impl FixtureState {
    fn bytes(&self) -> usize {
        size_of::<Self>() + self.padding.len()
    }
}

#[derive(Default)]
struct ReducerFixture {
    active: BTreeMap<u64, FixtureState>,
    next: u64,
    applies: usize,
    reads: usize,
    restores: usize,
    releases: usize,
}

impl ReducerFixture {
    fn save(&mut self, state: FixtureState, watermark: u64) -> b::StateHandle {
        self.next += 1;
        let handle = b::StateHandle {
            id: self.next,
            retained_bytes: state.bytes() as u64,
            watermark,
        };
        self.active.insert(handle.id, state);
        handle
    }

    fn dispatch(
        &mut self,
        method: u32,
        encoding: u32,
        request: Encoded<AttachmentData>,
    ) -> Response {
        use hya_native_v3_wire::wire::event::Payload;
        match method {
            1 => {
                let packet = request.decode::<b::InitRequest>(encoding).unwrap();
                assert_eq!(packet.message.handle, 44);
                let mut state = FixtureState::default();
                if let Some(snapshot) = &packet.message.snapshot {
                    let view: serde_json::Value =
                        serde_json::from_slice(&packet.attachment(snapshot).unwrap().bytes)
                            .unwrap();
                    state.count = view["count"].as_u64().unwrap() as usize;
                    state.padding = view["padding"].as_str().unwrap().as_bytes().into();
                    self.restores += 1;
                }
                let state = self.save(state, packet.message.watermark);
                Packet::<_, AttachmentData>::new(b::InitResponse { state: Some(state) })
                    .encode(encoding)
                    .into()
            }
            2 => {
                let packet = request.decode::<b::ApplyRequest>(encoding).unwrap();
                let base = packet.message.state_id;
                let mut state = self.active[&base].clone();
                let mut dirty = false;
                let mut overrides = Vec::new();
                assert!(!packet.message.events.is_empty() && packet.message.events.len() <= 32);
                assert!(
                    packet
                        .message
                        .events
                        .windows(2)
                        .all(|pair| pair[0].seq < pair[1].seq)
                );
                for event in &packet.message.events {
                    let Some(Payload::Extension(extension)) =
                        &event.event.as_ref().unwrap().payload
                    else {
                        panic!("expected extension");
                    };
                    match extension.kind.as_str() {
                        "tick" => {
                            dirty = true;
                            state.count += 1;
                            if let Some(payload) = &extension.payload {
                                let value: serde_json::Value = serde_json::from_slice(
                                    &packet.attachment(payload).unwrap().bytes,
                                )
                                .unwrap();
                                if let Some(size) = value.as_u64() {
                                    state.padding = vec![b'x'; size as usize].into();
                                }
                            }
                        }
                        "override" => {
                            let value: serde_json::Value = serde_json::from_slice(
                                &packet
                                    .attachment(extension.payload.as_ref().unwrap())
                                    .unwrap()
                                    .bytes,
                            )
                            .unwrap();
                            overrides.push(b::ToolOutputOverride {
                                part_id: value["part"].as_str().unwrap().into(),
                                output: value["text"].as_str().unwrap().into(),
                            });
                        }
                        _ => {}
                    }
                }
                self.applies += 1;
                let handle = if dirty {
                    self.save(state, packet.message.through_seq)
                } else {
                    b::StateHandle {
                        id: base,
                        retained_bytes: state.bytes() as u64,
                        watermark: packet.message.through_seq,
                    }
                };
                Packet::<_, AttachmentData>::new(b::ApplyResponse {
                    state: Some(handle),
                    dirty,
                    tool_output_overrides: overrides,
                })
                .encode(encoding)
                .into()
            }
            3 => {
                let packet = request.decode::<b::ReducerReadRequest>(encoding).unwrap();
                let state = &self.active[&packet.message.state_id];
                self.reads += 1;
                let mut reply = Packet::new(b::ReducerReadResponse::default());
                reply.message.view = Some(
                    reply
                        .attach(AttachmentData {
                            media: MEDIA_JSON,
                            bytes: serde_json::to_vec(&serde_json::json!({
                                "count": state.count,
                                "padding": std::str::from_utf8(&state.padding).unwrap(),
                            }))
                            .unwrap(),
                        })
                        .unwrap(),
                );
                reply.encode(encoding).into()
            }
            4 => {
                let packet = request.decode::<b::ReleaseRequest>(encoding).unwrap();
                assert!(!packet.message.state_ids.is_empty());
                for id in packet.message.state_ids {
                    assert!(
                        self.active.remove(&id).is_some(),
                        "releasing an unknown generation {id}"
                    );
                }
                self.releases += 1;
                Response::ok(Vec::new())
            }
            _ => Response::status(STATUS_UNIMPLEMENTED),
        }
    }
}

/// Like a supervisor after a crash: read the folded state of every session
/// that a claim of this bundle names. Raw events instead of a fold fail START.
async fn recover_claims(req: &Request<'_>) -> Result<(), CallError> {
    let claims = req
        .call_host_typed(
            bundle_storage::LIST_CLAIMS,
            Packet::new(h::ListClaimsRequest {
                bundle: ID.into(),
                ..Default::default()
            }),
        )
        .await?;
    for lease in claims.message.leases {
        let state = req
            .call_host_typed(
                session_store::READ_EXTENSION_STATE,
                Packet::new(h::ReadExtensionStateRequest {
                    session: lease.resource_key,
                    bundle: ID.into(),
                    ..Default::default()
                }),
            )
            .await?;
        let value = state.attachment(state.message.value.as_ref().unwrap())?;
        let value: serde_json::Value = serde_json::from_slice(&value.bytes).unwrap();
        if value["count"] != 1 {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
    }
    Ok(())
}

fn hook_registration() -> hs::Registration {
    use b::{HookMode, HookPoint as P};
    let mut interests = Vec::new();
    for point in [
        P::ToolExecuteBefore,
        P::ToolExecuteAfter,
        P::ToolVisibility,
        P::CompactionBefore,
        P::CompactionAfter,
        P::SessionStart,
        P::SessionEnd,
        P::CommandExecuteBefore,
        P::MessageUserBefore,
        P::TurnAdmit,
        P::TextComplete,
        P::ChatParams,
        P::ModelFallback,
        P::PermissionAsk,
        P::PermissionApprove,
        P::EventObserve,
        P::TurnStop,
        P::SessionClose,
        P::HeadlessRun,
        P::SessionRestore,
        P::RuntimeRestored,
    ] {
        let observe = matches!(
            point,
            P::CompactionAfter | P::SessionStart | P::SessionEnd | P::EventObserve
        );
        let mut row = b::HookInterest {
            point: point as i32,
            mode: if observe {
                HookMode::Observe
            } else {
                HookMode::Intercept
            } as i32,
            observe_conduit: if observe {
                "hooks".into()
            } else {
                String::new()
            },
            ..Default::default()
        };
        match point {
            P::EventObserve => row.event_kinds = vec!["todos_updated".into()],
            P::ToolVisibility => row.agents = vec!["eligible".into()],
            P::PermissionAsk => row.agents = vec!["build".into(), "worker".into()],
            P::ChatParams => {
                row.chat_fields = Some(w::FieldMask {
                    paths: vec!["system".into()],
                })
            }
            P::ToolExecuteBefore | P::ToolExecuteAfter => row.tools = vec!["read".into()],
            _ => {}
        }
        interests.push(row);
    }
    for point in [
        "session.idle",
        "session.error",
        "provider.attempt",
        "interaction.requested",
        "interaction.resolved",
        "provider.select_account",
        "test/host-peer:custom",
    ] {
        let intercept = point.contains(':') || point == "provider.select_account";
        interests.push(b::HookInterest {
            hook_point_id: point.into(),
            agents: if point.starts_with("interaction.") {
                vec!["worker".into()]
            } else {
                Vec::new()
            },
            mode: if intercept {
                HookMode::Intercept
            } else {
                HookMode::Observe
            } as i32,
            observe_conduit: if intercept {
                String::new()
            } else {
                "hooks".into()
            },
            ..Default::default()
        });
    }
    hs::Registration {
        interface_id: hook::ID,
        handle: HOOK,
        descriptor: Some(hs::registration::Descriptor::Hook(b::HookRegistration {
            interests,
            permission_identity: Some(vec![3; 32]),
            ..Default::default()
        })),
    }
}

async fn intercept(mut req: Request<'_>, observer: &Observer) -> Response {
    use b::intercept_request::Input;
    use b::intercept_response::Outcome;
    let encoding = req.context.encoding;
    let request = req
        .take_packet()
        .decode::<b::InterceptRequest>(encoding)
        .unwrap();
    assert_eq!(request.message.handle, HOOK);
    let session = request.message.session.as_deref().unwrap_or("");
    let mut reply = Packet::new(b::InterceptResponse::default());
    reply.message.outcome = match request.message.input.as_ref().unwrap() {
        Input::PermissionAsk(ask) => {
            let input = ask.call.as_ref().map(|c| {
                c.arguments.as_ref().map(|a| {
                    serde_json::from_slice::<serde_json::Value>(
                        &request.attachment(a).unwrap().bytes,
                    )
                    .unwrap()
                })
            });
            {
                let mut hooks = HOOKS.lock().unwrap();
                let probe = hooks.entry(session.into()).or_default();
                probe.permission_calls += 1;
                probe.permission_asks.push(serde_json::json!({
                    "call_id": ask.call.as_ref().map(|c| &c.call_id),
                    "tool": ask.call.as_ref().map(|c| &c.tool),
                    "input": input,
                    "truncated": ask.tool_input_truncated,
                }));
            }
            if ask
                .resource
                .as_ref()
                .and_then(|resource| resource.identifier.as_deref())
                .is_some_and(|name| name.starts_with("parallel-"))
            {
                HOOKS
                    .lock()
                    .unwrap()
                    .get_mut(session)
                    .unwrap()
                    .concurrent_permissions += 1;
                HOOK_CHANGED.notify_waiters();
                loop {
                    let changed = HOOK_CHANGED.notified();
                    if HOOKS.lock().unwrap()[session].concurrent_permissions >= 2 {
                        break;
                    }
                    changed.await;
                }
            }
            if ask.resource.as_ref().and_then(|r| r.identifier.as_deref()) == Some("echo defer") {
                reply.message.outcome = Some(Outcome::PermissionAsk(w::PermissionOutcome {
                    expires_after: Some(1500),
                    ..Default::default()
                }));
                return reply.encode(encoding).into();
            }
            reply.message.decision_scope = if ask.action.as_ref().unwrap().name == "edit" {
                b::DecisionScope::Session
            } else {
                b::DecisionScope::Turn
            } as i32;
            Some(Outcome::PermissionAsk(w::PermissionOutcome {
                expires_after: None,
                decision: w::PermissionDecision::AllowOnce as i32,
                feedback: None,
            }))
        }
        Input::Visibility(input) => {
            assert_eq!(input.agent.as_deref(), Some("eligible"));
            HOOKS
                .lock()
                .unwrap()
                .entry(session.into())
                .or_default()
                .visibility_calls += 1;
            Some(Outcome::Visibility(b::VisibilityOutcome {
                decision: b::VisibilityDecision::Hide as i32,
                tools: input.candidate_tools.clone(),
            }))
        }
        Input::TurnAdmit(input) => {
            let mut probes = HOOKS.lock().unwrap();
            let root_ready = probes.get(&input.root_session).is_some_and(|p| p.ready);
            let active = probes.entry(session.into()).or_default();
            if active.ready || root_ready || active.staging_target.is_some() {
                Some(Outcome::TurnAdmit(b::TurnAdmitOutcome {
                    decision: Some(b::turn_admit_outcome::Decision::Admit(w::Empty {})),
                }))
            } else {
                active.readiness_started = true;
                HOOK_CHANGED.notify_waiters();
                Some(Outcome::TurnAdmit(b::TurnAdmitOutcome {
                    decision: Some(b::turn_admit_outcome::Decision::ReadinessHandle(123)),
                }))
            }
        }
        Input::Command(input) => {
            let bytes =
                serde_json::to_vec(&serde_json::json!({ "command": input.arguments })).unwrap();
            let arguments = reply
                .attach(AttachmentData {
                    media: MEDIA_JSON,
                    bytes,
                })
                .unwrap();
            Some(Outcome::Command(b::CommandOutcome {
                decision: Some(b::command_outcome::Decision::ExecuteUserTool(
                    w::ToolInvocation {
                        tool: "bash".into(),
                        arguments: Some(arguments),
                        ..Default::default()
                    },
                )),
            }))
        }
        Input::Headless(_) => {
            HOOKS
                .lock()
                .unwrap()
                .entry(session.into())
                .or_default()
                .headless_started = true;
            HOOK_CHANGED.notify_waiters();
            req.cancelled().await;
            HOOKS
                .lock()
                .unwrap()
                .get_mut(session)
                .unwrap()
                .headless_cancelled = true;
            HOOK_CHANGED.notify_waiters();
            return Response::status(STATUS_CANCELLED);
        }
        Input::ChatParams(input) => {
            let attachment = request.attachment(input.params.as_ref().unwrap()).unwrap();
            let params: serde_json::Value = serde_json::from_slice(&attachment.bytes).unwrap();
            assert_eq!(
                params.as_object().unwrap().keys().collect::<Vec<_>>(),
                ["system"]
            );
            Some(Outcome::ChatParams(
                reply
                    .attach(AttachmentData {
                        media: MEDIA_JSON,
                        bytes: br#"{"system":"from v3"}"#.to_vec(),
                    })
                    .unwrap(),
            ))
        }
        Input::ToolAfter(input) => {
            let target = {
                let mut probes = HOOKS.lock().unwrap();
                let probe = probes.entry(session.into()).or_default();
                probe.staging_token = input.staging_token;
                probe.staging_target.clone()
            };
            if let Some(target_session) = target {
                assert_ne!(input.staging_token, 0);
                assert_eq!(input.staging_token, req.context.context_token);
                req.call_host_typed(
                    session_store::STAGE_EXTENSION_EVENT,
                    Packet::new(h::StageExtensionEventRequest {
                        staging_token: input.staging_token,
                        target_session,
                        bundle: ID.into(),
                        kind: "hook-stage".into(),
                        payload: None,
                        receipt_id: Some(HOOK_COMMIT),
                    }),
                )
                .await
                .unwrap();
            }
            None
        }
        Input::ToolBefore(input) => {
            use b::tool_before_outcome::Decision;
            assert!(!input.message_id.is_empty());
            let call = input.call.as_ref().unwrap();
            assert_eq!(call.tool, "read");
            let args: serde_json::Value = serde_json::from_slice(
                &request
                    .attachment(call.arguments.as_ref().unwrap())
                    .unwrap()
                    .bytes,
            )
            .unwrap();
            HOOKS
                .lock()
                .unwrap()
                .entry(session.into())
                .or_default()
                .before_calls += 1;
            let decision = match args["path"].as_str().unwrap() {
                "fixture-rewrite" => Some(Decision::Arguments(
                    reply
                        .attach(AttachmentData {
                            media: MEDIA_JSON,
                            bytes: br#"{"path":"rewritten"}"#.to_vec(),
                        })
                        .unwrap(),
                )),
                "fixture-veto" => Some(Decision::Veto("blocked by v3".into())),
                path if path.starts_with("grant-scope/") => Some(Decision::Grant(b::TurnGrant {
                    directory: Some(b"grant-scope".to_vec()),
                })),
                _ => None,
            };
            Some(Outcome::ToolBefore(b::ToolBeforeOutcome { decision }))
        }
        Input::CompactionBefore(input) => {
            assert_eq!(input.trigger, "proactive");
            assert_eq!(input.messages_token_estimate, 123);
            Some(Outcome::CompactionBefore(b::CompactionOutcome {
                decision: Some(b::compaction_outcome::Decision::ReplacementInstructions(
                    "summarize v3".into(),
                )),
            }))
        }
        Input::TextComplete(input) => {
            assert!(!input.message_id.is_empty() && !input.part_id.is_empty());
            Some(Outcome::TextComplete(format!("{} from v3", input.text)))
        }
        Input::ModelFallback(input) => {
            assert_eq!(input.root_session, session);
            assert_eq!(input.agent.as_deref(), Some("eligible"));
            assert_eq!(input.error_class, "retryable");
            assert_eq!(input.error_message, "fixture failure");
            assert_eq!(input.attempt, 2);
            assert_eq!(input.model.as_ref().unwrap().model, "original");
            assert_eq!(input.tried[0].model, "prior");
            Some(Outcome::ModelFallback(w::ModelRef {
                provider: "fixture".into(),
                model: "fallback".into(),
                ..Default::default()
            }))
        }
        Input::PermissionApprove(input) => {
            assert_eq!(input.root_session, session);
            assert_eq!(input.agent.as_deref(), Some("eligible"));
            assert_eq!(input.mode, "careful");
            let approval = input.permission.as_ref().unwrap();
            assert_eq!(approval.action.as_ref().unwrap().name, "read");
            assert_eq!(
                approval.resource.as_ref().unwrap().path.as_deref(),
                Some(b"/fixture".as_slice())
            );
            reply.message.decision_scope = b::DecisionScope::Session as i32;
            Some(Outcome::PermissionApprove(w::PermissionOutcome {
                expires_after: None,
                decision: w::PermissionDecision::Reject as i32,
                feedback: Some("rejected by v3".into()),
            }))
        }
        Input::UserText(text) => Some(Outcome::UserText(format!("{text} from v3"))),
        Input::TurnStop(cause) => {
            assert_eq!(*cause, w::FinishCause::UserCancel as i32);
            Some(Outcome::HeldWork(true))
        }
        Input::SessionClose(_) => {
            HOOKS
                .lock()
                .unwrap()
                .entry(session.into())
                .or_default()
                .close_calls += 1;
            None
        }
        Input::SessionRestore(_) => Some(Outcome::RestoreText("restore v3".into())),
        Input::RuntimeRestored(_) => {
            assert!(request.message.session.is_none());
            observer.restored.fetch_add(1, Ordering::SeqCst);
            None
        }
        Input::ProviderAccountSelect(input) => {
            let chosen = input
                .candidates
                .iter()
                .find(|c| c.signed_in && !input.tried_accounts.contains(&c.account_id))
                .map(|c| c.account_id.clone());
            Some(Outcome::ProviderAccountSelect(
                b::ProviderAccountSelectOutcome {
                    select_account: chosen,
                    skip_same_account_retry: true,
                    pool_exhausted: false,
                },
            ))
        }
    };
    reply.encode(encoding).into()
}
