#![allow(clippy::unwrap_used)]

use std::future::Future;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Waker};
use std::time::Duration;

use super::*;
use crate::payload::{Slabs, alloc_slab};
use crate::runtime::executor;

const HEADER_BYTES: u64 = size_of::<ConduitRecordHeader>() as u64;

fn poll_pending<F: Future>(fut: Pin<&mut F>) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    fut.poll(&mut cx).is_pending()
}

fn item(session_id: u64, seq: u64) -> ConduitItem {
    ConduitItem {
        header: ConduitRecordHeader {
            header_size: HEADER_BYTES as u32,
            kind: CONDUIT_RECORD_DATA,
            flags: 0,
            session_id,
            stream_id: 1,
            conflation_key: 0,
            seq,
            slab_id: 0,
            slab_offset: 0,
            payload_len: 0,
        },
        payload: None,
    }
}

fn config(direction: u32, session_cap: usize, global_cap: usize) -> ConduitConfig {
    ConduitConfig {
        struct_size: size_of::<ConduitConfig>() as u32,
        direction,
        delivery_class: DELIVERY_LOSSLESS_ORDERED,
        record_kind: CONDUIT_RECORD_DATA,
        session_byte_cap: session_cap as u64 * (HEADER_BYTES + 16),
        global_byte_cap: global_cap as u64 * (HEADER_BYTES + 16),
        session_record_cap: session_cap,
        global_record_cap: global_cap,
    }
}

#[derive(Default)]
struct Edges {
    counts: [AtomicUsize; 4],
    changed: Notify,
}

impl Edges {
    fn count(&self, edge: u32) -> usize {
        self.counts[edge as usize].load(Ordering::Acquire)
    }

    async fn wait(&self, edge: u32, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = self.changed.notified();
                if self.count(edge) >= count {
                    return;
                }
                changed.await;
            }
        })
        .await
        .unwrap();
    }

    fn bind(conduits: &Conduits) -> Arc<Self> {
        let edges = Arc::new(Self::default());
        lock(&conduits.state).peer = Some(Peer {
            ctx: Arc::into_raw(Arc::clone(&edges)) as usize,
            notify: count_edge,
        });
        edges
    }

    async fn shutdown(&self, conduits: &Conduits) {
        conduits.close_all();
        conduits.drained().await;
        // Release the worker's reference only after its last possible callback.
        // A failed assertion before shutdown leaves that reference alive.
        unsafe { drop(Arc::from_raw(ptr::from_ref(self))) };
    }
}

unsafe extern "C" fn count_edge(ctx: *mut c_void, _: Handle, edge: u32) {
    // The test keeps the counter alive through registry shutdown.
    let edges = unsafe { &*ctx.cast::<Edges>() };
    edges.counts[edge as usize].fetch_add(1, Ordering::Release);
    edges.changed.notify_waiters();
}

fn producer_push(queue: &ConduitQueue, items: VecDeque<ConduitItem>) -> usize {
    let mut out = ConduitPushBatchResult::default();
    assert_eq!(
        queue.write(BUNDLE_TO_HOST, &mut out, |state| {
            let candidates = items
                .iter()
                .map(|item| {
                    queue.candidate(
                        item.header,
                        item.payload.as_ref().map_or(0, |s| s.data.len()),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(queue.push(state, candidates.into_iter().zip(items), |item| item))
        }),
        STATUS_OK
    );
    out.consumed
}

async fn run_epochs(epochs: usize, width: usize) -> (usize, usize) {
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let runtime = tokio::runtime::Handle::current();
    let send_id = conduits
        .open(config(BUNDLE_TO_HOST, width, 2 * width), &runtime)
        .unwrap();
    let receive_id = conduits
        .open(config(HOST_TO_BUNDLE, width, 2 * width), &runtime)
        .unwrap();
    let reader = conduits.take(send_id).unwrap();
    let writer = conduits.take(receive_id).unwrap();
    let make_batch = || {
        (0..width)
            .map(|seq| item(1, seq as u64))
            .collect::<VecDeque<_>>()
    };
    for epoch in 1..=epochs {
        assert_eq!(producer_push(&reader.queue, make_batch()), width);
        assert_eq!(
            producer_push(&reader.queue, VecDeque::from([item(1, width as u64)])),
            0
        );
        assert_eq!(reader.drain_batch(0, width).unwrap().len(), width);
        edges.wait(CONDUIT_WRITABLE, epoch).await;

        let (status, result) = writer.push_batch(&mut make_batch());
        assert_eq!((status, result.consumed), (STATUS_OK, width));
        edges.wait(CONDUIT_READABLE, epoch).await;
        assert_eq!(
            writer.queue.drain(HOST_TO_BUNDLE, 0, width).unwrap().len(),
            width
        );
    }
    edges.shutdown(&conduits).await;
    (edges.count(CONDUIT_READABLE), edges.count(CONDUIT_WRITABLE))
}

#[tokio::test]
async fn batch_conduit_wakeups_fairness_and_backpressure() {
    const EPOCHS: usize = 64;
    let low = run_epochs(EPOCHS, 1).await;
    let high = run_epochs(EPOCHS, 100).await;
    assert_eq!(low, (EPOCHS, EPOCHS));
    assert_eq!(high, low);

    // Stalled session leaves 999 peers independently drainable.
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    const SHARE: usize = 2 * 999;
    let mut cfg = config(BUNDLE_TO_HOST, SHARE, 2 * SHARE);
    cfg.session_byte_cap = SHARE as u64 * HEADER_BYTES;
    cfg.global_byte_cap = 2 * cfg.session_byte_cap;
    let id = conduits
        .open(cfg, &tokio::runtime::Handle::current())
        .unwrap();
    let reader = conduits.take(id).unwrap();
    let stalled = (1..=SHARE as u64 + 1).map(|seq| item(1, seq)).collect();
    assert_eq!(producer_push(&reader.queue, stalled), SHARE);
    let pending = reader.wait_readable(2);
    tokio::pin!(pending);
    assert!(poll_pending(pending.as_mut()));
    let healthy = (2..=1_000)
        .flat_map(|id| [item(id, 1), item(id, 2)])
        .collect();
    assert_eq!(producer_push(&reader.queue, healthy), SHARE);
    pending.await.unwrap();
    let drain = |sessions: std::ops::RangeInclusive<u64>| {
        for id in sessions {
            let batch = reader.drain_batch(id, 2).unwrap();
            let seqs = batch.iter().map(|row| row.header.seq).collect::<Vec<_>>();
            assert_eq!(seqs, [1, 2]);
        }
    };
    std::thread::scope(|scope| {
        scope.spawn(|| drain(2..=500));
        drain(501..=1_000);
    });
    assert_eq!(reader.close(), SHARE as u64);
    edges.shutdown(&conduits).await;

    // Host backpressure waits until the requested session fits.
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let mut cfg = config(HOST_TO_BUNDLE, 1, 4);
    cfg.global_byte_cap = HEADER_BYTES * 2;
    cfg.session_byte_cap = HEADER_BYTES;
    let id = conduits
        .open(cfg, &tokio::runtime::Handle::current())
        .unwrap();
    let writer = conduits.take(id).unwrap();
    let mut batch = VecDeque::from([item(1, 1), item(2, 1), item(3, 1)]);
    let (status, result) = writer.push_batch(&mut batch);
    assert_eq!(
        (status, result.consumed, batch.len()),
        (STATUS_TRY_AGAIN, 2, 1)
    );
    {
        let wait = writer.wait_writable(batch.front().unwrap());
        tokio::pin!(wait);
        assert!(poll_pending(wait.as_mut()));
        writer.queue.drain(HOST_TO_BUNDLE, 2, 1).unwrap();
        wait.await.unwrap();
    }
    assert_eq!(writer.push_batch(&mut batch).0, STATUS_OK);
    let next = item(1, 2);
    let waiting = writer.wait_writable(&next);
    tokio::pin!(waiting);
    assert!(poll_pending(waiting.as_mut()));
    writer.queue.drain(HOST_TO_BUNDLE, 3, 1).unwrap();
    assert!(poll_pending(waiting.as_mut()));
    assert_eq!(writer.close(), 1);
    assert_eq!(waiting.await, Err(STATUS_CLOSED));
    edges.shutdown(&conduits).await;

    // Shrinking one session wakes its writer even when total occupancy grows.
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let record = |session, key, size| {
        let mut item = item(session, 1);
        item.header.conflation_key = key;
        item.payload = Some(Slab::new(MEDIA_OPAQUE, vec![0; size].into_boxed_slice()));
        item
    };
    let fill = || VecDeque::from([record(1, 1, 16), record(1, 2, 16)]);
    let shrink_and_grow = || VecDeque::from([record(1, 2, 4), record(2, 1, 16)]);
    for direction in [BUNDLE_TO_HOST, HOST_TO_BUNDLE] {
        let mut cfg = config(direction, 2, 4);
        cfg.delivery_class = DELIVERY_CONFLATABLE;
        let id = conduits
            .open(cfg, &tokio::runtime::Handle::current())
            .unwrap();
        let endpoint = conduits.take(id).unwrap();
        let retry = || VecDeque::from([record(1, 1, 24)]);
        if direction == BUNDLE_TO_HOST {
            assert_eq!(producer_push(&endpoint.queue, fill()), 2);
            assert_eq!(producer_push(&endpoint.queue, retry()), 0);
            assert_eq!(producer_push(&endpoint.queue, shrink_and_grow()), 2);
            edges.wait(CONDUIT_WRITABLE, 1).await;
            assert_eq!(producer_push(&endpoint.queue, retry()), 1);
        } else {
            assert_eq!(endpoint.push_batch(&mut fill()).0, STATUS_OK);
            let mut batch = retry();
            assert_eq!(endpoint.push_batch(&mut batch).0, STATUS_TRY_AGAIN);
            {
                let wait = endpoint.wait_writable(batch.front().unwrap());
                tokio::pin!(wait);
                assert!(poll_pending(wait.as_mut()));
                assert_eq!(endpoint.push_batch(&mut shrink_and_grow()).0, STATUS_OK);
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(2), wait)
                        .await
                        .unwrap(),
                    Ok(())
                );
            }
            assert_eq!(endpoint.push_batch(&mut batch).0, STATUS_OK);
        }
    }
    edges.shutdown(&conduits).await;
}

#[tokio::test]
async fn explicit_close_and_unwind_reclaim_every_transferred_slab() {
    let reclaimed = Arc::new(AtomicUsize::new(0));
    let slabs = Arc::new(Slabs::new(1));
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);

    const ROUNDS: usize = 16;
    const WIDTH: usize = 32;
    let mut allocated = 0;
    enum Exit {
        Close,
        Unwind,
        Fault,
    }
    for (exit, rounds) in [
        (Exit::Close, ROUNDS),
        (Exit::Unwind, ROUNDS),
        (Exit::Fault, 1),
    ] {
        for _ in 0..rounds {
            let id = conduits
                .open(
                    config(BUNDLE_TO_HOST, WIDTH, 2 * WIDTH),
                    executor().unwrap().handle(),
                )
                .unwrap();
            let reader = conduits.take(id).unwrap();
            let queue = Arc::clone(&reader.queue);
            let mut batch = Vec::with_capacity(WIDTH);
            for seq in 0..WIDTH {
                let mut record = item(1, seq as u64).header;
                let mut data = ptr::null_mut();
                // Exercise the production allocation table and ingress transfer.
                assert_eq!(
                    unsafe { alloc_slab(&slabs, true, 16, &mut record.slab_id, &mut data) },
                    STATUS_OK
                );
                slabs.with_entries(|entries| {
                    entries.get_mut(&record.slab_id).unwrap().1 = Some(Arc::clone(&reclaimed));
                });
                record.payload_len = 16;
                batch.push(record);
            }
            allocated += WIDTH;
            let mut out = ConduitPushBatchResult::default();
            assert_eq!(
                unsafe {
                    raw::push_batch(
                        &conduits,
                        &slabs,
                        id,
                        batch.as_ptr().cast(),
                        batch.len(),
                        size_of::<ConduitRecordHeader>(),
                        &mut out,
                    )
                },
                STATUS_OK
            );
            assert_eq!(out.consumed, WIDTH);
            assert_eq!(slabs.outstanding(), 0);
            let waiter = queue.wait(BUNDLE_TO_HOST, |state| state.sessions.contains_key(&2));
            tokio::pin!(waiter);
            assert!(poll_pending(waiter.as_mut()));
            match exit {
                Exit::Close => assert_eq!(reader.close(), WIDTH as u64),
                Exit::Unwind => assert!(
                    std::panic::catch_unwind(move || {
                        let _owner = reader;
                        std::panic::resume_unwind(Box::new("host endpoint panic"));
                    })
                    .is_err()
                ),
                Exit::Fault => {
                    conduits.close_all();
                    assert!(matches!(reader.drain_batch(0, WIDTH), Err(STATUS_CLOSED)));
                    let cfg = config(BUNDLE_TO_HOST, WIDTH, 2 * WIDTH);
                    let mut id = 0;
                    assert_eq!(
                        unsafe {
                            raw::open_batch(
                                &conduits,
                                executor().unwrap().handle(),
                                false,
                                &cfg,
                                &mut id,
                            )
                        },
                        STATUS_CLOSED
                    );
                }
            }
            assert_eq!(waiter.await, Err(STATUS_CLOSED));
            assert_eq!(reclaimed.load(Ordering::Relaxed), allocated);
        }
    }
    edges.shutdown(&conduits).await;
    assert_eq!(edges.count(CONDUIT_CLOSED), ROUNDS * 2 + 1);
    assert_eq!(slabs.outstanding(), 0);

    // Observation routes exist only while the session has pending records.
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let id = conduits
        .open(
            config(HOST_TO_BUNDLE, 2, 4),
            &tokio::runtime::Handle::current(),
        )
        .unwrap();
    let host = conduits.take(id).unwrap();
    let write =
        |session| host.push_observation(Some(session), 1, Slab::new(MEDIA_OPAQUE, Box::new([1])));
    let mut last_route = 0;
    for _ in 0..64 {
        let session = SessionId::new();
        assert_eq!(write(session), STATUS_OK);
        assert_eq!(write(session), STATUS_OK);
        assert_eq!(write(SessionId::new()), STATUS_OK);
        let items = host.queue.drain(HOST_TO_BUNDLE, 0, 3).unwrap();
        assert_eq!(items[0].header.session_id, items[2].header.session_id);
        assert!(items[0].header.session_id > last_route);
        last_route = items[1].header.session_id;
        assert!(lock(&host.queue.state).observation_routes.is_empty());
    }
    edges.shutdown(&conduits).await;
}

// A HOST_TO_BUNDLE record for session 2 raises READABLE while session 1 still
// holds an undrained record, so a parked per-session reader wakes.
#[tokio::test]
async fn readable_edge_follows_each_session_becoming_nonempty() {
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let id = conduits
        .open(
            config(HOST_TO_BUNDLE, 8, 16),
            &tokio::runtime::Handle::current(),
        )
        .unwrap();
    let writer = conduits.take(id).unwrap();
    assert_eq!(
        writer.push_batch(&mut VecDeque::from([item(1, 1)])).0,
        STATUS_OK
    );
    edges.wait(CONDUIT_READABLE, 1).await;
    // The session-2 reader drains nothing and parks for an edge.
    assert!(writer.queue.drain(HOST_TO_BUNDLE, 2, 4).unwrap().is_empty());
    assert_eq!(
        writer.push_batch(&mut VecDeque::from([item(2, 1)])).0,
        STATUS_OK
    );
    edges.wait(CONDUIT_READABLE, 2).await;
    assert_eq!(writer.queue.drain(HOST_TO_BUNDLE, 2, 4).unwrap().len(), 1);
    writer.close();
    edges.shutdown(&conduits).await;
}

fn pair(conduits: &Arc<Conduits>, cap: usize) -> (Conduit, Conduit) {
    let runtime = tokio::runtime::Handle::current();
    let open = |direction| {
        conduits
            .open_host(config(direction, cap, 2 * cap), &runtime)
            .unwrap()
            .1
    };
    (open(BUNDLE_TO_HOST), open(HOST_TO_BUNDLE))
}

fn rows(conduit: &Conduit, session: u64) -> Vec<(u64, u64)> {
    let items = conduit.queue.drain(HOST_TO_BUNDLE, session, 64).unwrap();
    items
        .iter()
        .map(|i| (i.header.session_id, i.header.seq))
        .collect()
}

#[tokio::test]
async fn forwarding_keeps_order_headers_and_backpressure_per_session() {
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let (from, to) = pair(&conduits, 2);
    let mut first = item(1, 1);
    first.header.kind = 7;
    first.header.flags = 5;
    first.header.conflation_key = 9;
    first.payload = Some(Slab::new(MEDIA_OPAQUE, Box::new(*b"payload")));
    let data = first.payload.as_ref().unwrap().bytes().as_ptr();
    let batch = VecDeque::from([first, item(1, 2)]);
    assert_eq!(producer_push(&from.queue, batch), 2);

    let forward = from.forward_to(&to);
    tokio::pin!(forward);
    assert!(poll_pending(forward.as_mut()));
    // Session 1 is full on both sides. Session 2 still gets through.
    let blocked = VecDeque::from([item(1, 3), item(1, 4), item(2, 1)]);
    assert_eq!(producer_push(&from.queue, blocked), 3);
    assert_eq!(
        producer_push(&from.queue, VecDeque::from([item(1, 5)])),
        0,
        "the writer feels the reader's full window"
    );
    assert!(poll_pending(forward.as_mut()));
    assert_eq!(rows(&to, 2), [(2, 1)]);

    let read = to.queue.drain(HOST_TO_BUNDLE, 1, 1).unwrap();
    let header = read[0].header;
    assert_eq!(
        (header.kind, header.flags, header.conflation_key, header.seq),
        (7, 5, 9, 1)
    );
    let payload = read[0].payload.as_ref().unwrap().bytes();
    assert_eq!((payload, payload.as_ptr()), (&b"payload"[..], data));
    assert!(poll_pending(forward.as_mut()));
    edges.wait(CONDUIT_WRITABLE, 1).await;
    assert_eq!(rows(&to, 1), [(1, 2), (1, 3)]);
    assert!(poll_pending(forward.as_mut()));

    // The reader keeps what reached its queue before the writer closed.
    assert_eq!(from.close(), 0);
    assert_eq!(forward.await, ConduitEnd::Source);
    let drained = to.wait_drained();
    tokio::pin!(drained);
    assert!(poll_pending(drained.as_mut()));
    assert_eq!(rows(&to, 0), [(1, 4)]);
    drained.await;
    edges.shutdown(&conduits).await;
}

#[tokio::test]
async fn forwarding_stops_when_the_reader_closes() {
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let (from, to) = pair(&conduits, 100);
    // More than one batch moves without another edge.
    let batch = (0..100).map(|seq| item(1, seq)).collect();
    assert_eq!(producer_push(&from.queue, batch), 100);
    {
        let forward = from.forward_to(&to);
        tokio::pin!(forward);
        for _ in 0..4 {
            assert!(poll_pending(forward.as_mut()));
        }
        assert_eq!(rows(&to, 0).len() + rows(&to, 0).len(), 100);
        assert_eq!(to.wait_reader().await, Ok(0));
        to.queue.drain(HOST_TO_BUNDLE, 6, 1).unwrap();
        assert_eq!(to.wait_reader().await, Ok(6));
        to.close();
        assert_eq!(forward.await, ConduitEnd::Target);
    }
    assert_eq!(to.wait_reader().await, Err(STATUS_CLOSED));
    to.wait_drained().await;
    edges.shutdown(&conduits).await;
}

/// Close `conduit` as its bundle does.
fn bundle_close(conduits: &Conduits, conduit: &Conduit) -> (StatusCode, u64) {
    let mut out = ConduitCloseResult {
        undelivered_lossless: u64::MAX,
    };
    let status = unsafe { raw::close(conduits, conduit.id(), &mut out) };
    (status, out.undelivered_lossless)
}

/// More records are queued than the reader's window admits at once.
#[tokio::test]
async fn records_accepted_before_a_bundle_closes_still_drain() {
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let (from, to) = pair(&conduits, 4);
    let batch = (1..=4).map(|seq| item(1, seq));
    assert_eq!(producer_push(&from.queue, batch.clone().collect()), 4);
    let forward = from.forward_to(&to);
    tokio::pin!(forward);
    assert!(poll_pending(forward.as_mut()));
    assert_eq!(producer_push(&from.queue, batch.collect()), 4);
    assert_eq!(
        producer_push(&from.queue, VecDeque::from([item(1, 9)])),
        0,
        "a second pusher waits for room"
    );
    assert_eq!(bundle_close(&conduits, &from), (STATUS_OK, 0));
    // The waiting pusher learns of the close at once, and the end is final.
    edges.wait(CONDUIT_CLOSED, 1).await;
    let mut out = ConduitPushBatchResult::default();
    let push = |_: &mut State| unreachable!("a finished conduit accepts nothing");
    assert_eq!(
        from.queue.write(BUNDLE_TO_HOST, &mut out, push),
        STATUS_CLOSED
    );
    assert_eq!(bundle_close(&conduits, &from).0, STATUS_CLOSED);

    assert!(poll_pending(forward.as_mut()));
    assert_eq!(rows(&to, 0), [(1, 1), (1, 2), (1, 3), (1, 4)]);
    assert_eq!(forward.await, ConduitEnd::Source);
    assert_eq!(rows(&to, 0), [(1, 1), (1, 2), (1, 3), (1, 4)]);

    // A host that drains by itself sees the end after the last record.
    let (from, _to) = pair(&conduits, 4);
    assert_eq!(
        producer_push(&from.queue, VecDeque::from([item(1, 1), item(2, 1)])),
        2
    );
    assert_eq!(bundle_close(&conduits, &from), (STATUS_OK, 0));
    assert!(from.is_finished());
    from.wait_readable(0).await.unwrap();
    assert_eq!(from.wait_readable(3).await, Err(STATUS_CLOSED));
    assert_eq!(from.drain_batch(0, 8).unwrap().len(), 2);
    assert_eq!(from.wait_readable(0).await, Err(STATUS_CLOSED));
    assert!(matches!(from.drain_batch(0, 8), Err(STATUS_CLOSED)));
    edges.shutdown(&conduits).await;
}

#[tokio::test]
async fn every_other_close_still_discards() {
    let conduits = Arc::new(Conduits::default());
    let edges = Edges::bind(&conduits);
    let records = || VecDeque::from([item(1, 1), item(1, 2)]);
    // The host closes, before or after the bundle.
    for finished in [false, true] {
        let (from, _to) = pair(&conduits, 4);
        assert_eq!(producer_push(&from.queue, records()), 2);
        if finished {
            assert_eq!(bundle_close(&conduits, &from), (STATUS_OK, 0));
        }
        assert_eq!(from.is_finished(), finished);
        assert_eq!(from.close(), 2);
        assert!(!from.is_finished(), "the host cut it short");
        assert!(matches!(from.drain_batch(0, 8), Err(STATUS_CLOSED)));
    }
    // A conduit opened by the bundle.
    let runtime = tokio::runtime::Handle::current();
    let id = conduits
        .open(config(BUNDLE_TO_HOST, 4, 8), &runtime)
        .unwrap();
    let own = conduits.take(id).unwrap();
    assert_eq!(producer_push(&own.queue, records()), 2);
    assert_eq!(bundle_close(&conduits, &own), (STATUS_OK, 2));
    // The reading direction of a stream.
    let (_from, to) = pair(&conduits, 4);
    assert_eq!(to.push_batch(&mut records()).0, STATUS_OK);
    assert_eq!(bundle_close(&conduits, &to), (STATUS_OK, 2));
    // Retirement.
    let (from, _to) = pair(&conduits, 4);
    assert_eq!(producer_push(&from.queue, records()), 2);
    assert_eq!(bundle_close(&conduits, &from), (STATUS_OK, 0));
    edges.shutdown(&conduits).await;
    assert!(matches!(from.drain_batch(0, 8), Err(STATUS_CLOSED)));
}
