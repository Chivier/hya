//! Deterministic in-memory host for bundle unit tests.
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::MutexGuard;

use crate::conduit::*;
use crate::conversion::{
    decode_body, decode_event, encode_envelope, encode_event, json, parse, required,
};
use crate::dispatch::{host::*, provider::oauth_host};
use crate::wire::{self as w, handshake::InterfaceGrant as Grant, host::*};
use crate::*;

type Scripted = Res<Encoded<AttachmentData>>;
type ReceiptObserver = Arc<dyn Fn(&TestHost, w::bundle::CommitNotice) + Send + Sync>;
type Key3 = (String, String, String);
type Claim = (ClaimLease, Value, bool);
const FENCE: &str = "hya.session.turn_fence";
const FENCE_NS: &str = crate::SESSION_FENCE_CLAIMS;

#[derive(Default)]
struct State {
    now: i64,
    last_seq: u64,
    next: u64,
    entries: HashMap<Key3, (Value, u64, i64)>,
    transient: HashMap<Key3, Value>,
    claims: Claims,
    logs: BTreeMap<SessionId, Vec<Envelope>>,
    staged: HashMap<u64, Vec<(Event, Option<u64>)>>,
    prepared: HashMap<u64, Event>,
    scripts: HashMap<(u32, u32), VecDeque<Scripted>>,
    peers: HashMap<(String, i32, String), PeerReply>,
    hooks: HashMap<String, Value>,
    governor: Option<ConfigureRequest>,
    conduits: HashMap<u64, Queue>,
}

pub_struct! { PeerReply { status: u32, body: Value, offers: Vec<Event> }; }

/// Per-caller host state. Each instance models one bundle generation.
#[derive(Clone)]
pub struct TestHost(
    String,
    Arc<Mutex<State>>,
    Vec<Grant>,
    Arc<Notify>,
    Option<ReceiptObserver>,
);

impl TestHost {
    /// Start a blank host for one installed bundle identity.
    pub fn new(bundle: impl Into<String>) -> Self {
        let mut grants = Vec::new();
        for &(n, interface_id, revision) in dispatch::REVISIONS {
            if n.contains(".host.") || n.ends_with(".OAuthHost") {
                grants.push(Grant {
                    interface: n.into(),
                    interface_id,
                    revision,
                });
            }
        }
        Self(bundle.into(), Arc::default(), grants, Arc::default(), None)
    }
    /// Simulate negotiation with a host that did not grant an optional interface.
    pub fn remove_interface(&mut self, id: u32) {
        self.2.retain(|g| g.interface_id != id);
    }
    /// Set the observer for staged receipts. It runs outside the state lock.
    pub fn observe_commits(
        &mut self,
        f: impl Fn(&TestHost, w::bundle::CommitNotice) + Send + Sync + 'static,
    ) {
        self.4 = Some(Arc::new(f));
    }
    /// Register a peer response keyed by bundle, method, and path.
    pub fn peer(&self, b: impl Into<String>, m: w::HttpMethod, p: impl Into<String>, r: PeerReply) {
        self.st().peers.insert((b.into(), m as i32, p.into()), r);
    }
    /// Register a declared hook response for the point.
    pub fn hook(&self, point: impl Into<String>, output: Value) {
        self.st().hooks.insert(point.into(), output);
    }
    /// A typed call context with test-host authority.
    pub fn context(&self) -> C<'_> {
        self.scoped_context(0, 0, 0)
    }
    /// Assign tool staging and deadline data to a test call.
    pub fn scoped_context(&self, stg: u64, d: u64, b: u64) -> C<'_> {
        let h = mk_ctx(ffi::ENCODING_PROTOBUF, d, b, 0);
        CallContext(
            h,
            Transport::Local(self),
            &self.2,
            Default::default(),
            stg,
            stg == 0,
        )
    }
    /// Current logical wall-clock time.
    pub fn now_millis(&self) -> i64 {
        self.st().now
    }
    /// Advance logical time. Waiters wake on a logical-clock change.
    pub fn advance(&self, millis: u64) {
        let d = i64::try_from(millis).unwrap_or(i64::MAX);
        {
            let mut s = self.st();
            s.now = s.now.saturating_add(d);
        }
        self.3.notify_waiters();
    }
    /// Wait for the logical clock to reach the supplied time.
    pub async fn sleep_until(&self, time: i64) {
        let _ = self
            .wait_on(|s| Ok((false, (s.now >= time).then_some(()))))
            .await;
    }
    /// Install a session log. Use an empty vector for an empty session.
    pub fn seed(&self, session: SessionId, log: Vec<Envelope>) {
        let mut s = self.st();
        if let Some(last) = log.last() {
            s.last_seq = s.last_seq.max(last.seq.0);
        }
        s.logs.insert(session, log);
    }
    /// Read the committed log in sequence order.
    pub fn events(&self, session: SessionId) -> Vec<Envelope> {
        self.st().logs.get(&session).cloned().unwrap_or_default()
    }
    /// Fold the committed session log.
    pub fn projection(&self, session: SessionId) -> Projection {
        Projection::from_events(&self.events(session))
    }
    /// Begin a staged transaction. Its token is passed to `scoped_context`.
    pub fn begin(&self) -> u64 {
        let mut s = self.st();
        let id = s.id();
        s.staged.insert(id, vec![]);
        id
    }
    /// Apply the host result transaction and fire receipts after commit.
    pub fn finish(&self, stage: u64, commit: bool) -> Res<Vec<Envelope>> {
        let (rows, receipts) = {
            let mut s = self.st();
            let staged = s.staged.remove(&stage).ok_or(NOT_FOUND)?;
            if !commit {
                return Ok(vec![]);
            }
            let (evs, rcpts): (Vec<_>, Vec<_>) = staged.into_iter().unzip();
            s.validate_targets(&evs)?;
            (s.append(evs), rcpts)
        };
        if let Some(obs) = &self.4 {
            for receipt_id in receipts.into_iter().flatten() {
                obs(
                    self,
                    w::bundle::CommitNotice {
                        receipt_id,
                        staging_token: stage,
                    },
                );
            }
        }
        Ok(rows)
    }
    /// Queue an exact typed reply or a terminal failure for any generated method.
    pub fn script<I: WireMessage, O: WireMessage>(&self, m: Method<I, O>, reply: R<O>) -> Res<()> {
        let r = reply.and_then(|r| r.encode(ffi::ENCODING_PROTOBUF));
        let k = (m.id.interface, m.id.method);
        self.st().scripts.entry(k).or_default().push_back(r);
        Ok(())
    }
    /// Read the most recently installed stream-governor policy.
    pub fn governor(&self) -> Option<ConfigureRequest> {
        self.st().governor.clone()
    }
    /// Allocate a memory conduit for a scripted stream or test transfer.
    pub fn open_conduit(&self, c: ConduitConfig) -> Res<Conduit<'_>> {
        let hdr = size_of::<ffi::ConduitRecordHeader>() as u64;
        let cls = [
            DELIVERY_LOSSLESS_ORDERED,
            DELIVERY_CONFLATABLE,
            DELIVERY_DROPPABLE,
        ];
        let ok_c = matches!(c.direction, BUNDLE_TO_HOST | HOST_TO_BUNDLE)
            && cls.contains(&c.delivery_class)
            && c.record_kind != 0
            && c.session_byte_cap >= hdr
            && c.session_byte_cap <= c.global_byte_cap / 2
            && c.session_record_cap != 0
            && c.session_record_cap <= c.global_record_cap / 2;
        ok(ok_c, INVALID)?;
        let mut s = self.st();
        let id = s.id();
        s.conduits.insert(id, Queue(c, BTreeMap::new(), 0));
        Ok(Conduit::memory(id, self))
    }
    /// Feed the host side of a scripted stream.
    pub async fn send_stream(&self, id: u64, r: &mut ConduitBatch) -> Res<ConduitPushBatchResult> {
        self.push_dir(id, r, HOST_TO_BUNDLE).await
    }
    /// Drain the host side of a bundle-to-host conduit.
    pub async fn receive_stream(&self, id: u64, sess: u64, cap: usize) -> Res<ConduitBatch> {
        self.read_dir(id, sess, cap, BUNDLE_TO_HOST).await
    }
    fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.1)
    }
    async fn wait_on<T>(&self, mut f: impl FnMut(&mut State) -> Res<(bool, Option<T>)>) -> Res<T> {
        loop {
            let n = self.3.notified();
            let (wake, done) = f(&mut self.st())?;
            if wake {
                self.3.notify_waiters();
            }
            if let Some(v) = done {
                return Ok(v);
            }
            if !wake {
                n.await;
            }
        }
    }
    async fn push_dir(&self, id: u64, r: &mut ConduitBatch, d: u32) -> Res<ConduitPushBatchResult> {
        let mut tot = ConduitPushBatchResult::default();
        if r.is_empty() {
            return Ok(tot);
        }
        self.wait_on(|s| {
            let moved = s.conduit_mut(id, d)?.push(r, &mut tot)?;
            Ok((moved, r.is_empty().then_some(tot)))
        })
        .await
    }
    async fn read_dir(&self, id: u64, sess: u64, c: usize, d: u32) -> Res<ConduitBatch> {
        ok(c != 0, INVALID)?;
        self.wait_on(|s| {
            let out = s.conduit_mut(id, d)?.read(sess, c);
            Ok((!out.is_empty(), (!out.is_empty()).then_some(out)))
        })
        .await
    }
}

impl LocalHost for TestHost {
    fn owned(&self) -> Box<dyn LocalHost> {
        Box::new(self.clone())
    }

    fn open_conduit(&self, config: ConduitConfig) -> Res<Conduit<'_>> {
        TestHost::open_conduit(self, config)
    }

    fn dispatch<'a>(&'a self, ctx: &'a C<'_>, id: MethodId, packet: Disp) -> FutureReply<'a, Disp> {
        Box::pin(TestHost::dispatch(self, ctx, id, packet))
    }

    fn conduit(&self, id: u64) -> Res<Conduit<'_>> {
        ok(self.st().conduits.contains_key(&id), CLOSED)?;
        Ok(Conduit::memory(id, self))
    }
    fn release_handles(&self, ids: &[u64]) {
        let mut s = self.st();
        for id in ids {
            s.prepared.remove(id);
        }
    }
}

impl LocalEndpoint for TestHost {
    fn push<'a>(
        &'a self,
        id: u64,
        batch: &'a mut ConduitBatch,
    ) -> FutureReply<'a, ConduitPushBatchResult> {
        Box::pin(self.push_dir(id, batch, BUNDLE_TO_HOST))
    }

    fn read(&self, id: u64, session: u64, cap: usize) -> FutureReply<'_, ConduitBatch> {
        Box::pin(self.read_dir(id, session, cap, HOST_TO_BUNDLE))
    }

    fn close(&self, id: u64) -> Res<u64> {
        let q = self.st().conduits.remove(&id).ok_or(CLOSED)?;
        self.3.notify_waiters();
        let loss = q.0.delivery_class == DELIVERY_LOSSLESS_ORDERED;
        Ok(if loss {
            q.1.values().map(|r| r.len() as u64).sum()
        } else {
            0
        })
    }
}

impl State {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }
    fn conduit_mut(&mut self, id: u64, dir: u32) -> Res<&mut Queue> {
        let q = self.conduits.get_mut(&id).ok_or(CLOSED)?;
        ok(q.0.direction == dir, PRECOND)?;
        Ok(q)
    }
    fn validate_targets(&self, evs: &[Event]) -> Res<()> {
        let good = evs
            .iter()
            .all(|e| e.session().is_none_or(|i| self.logs.contains_key(&i)));
        ok(good, NOT_FOUND)
    }
    fn append(&mut self, evs: Vec<Event>) -> Vec<Envelope> {
        let mut rows = Vec::new();
        for event in evs {
            let Some(log) = event.session().and_then(|s| self.logs.get_mut(&s)) else {
                continue;
            };
            self.last_seq += 1;
            let row = Envelope {
                seq: EventSeq(self.last_seq),
                ts_millis: self.now,
                event,
            };
            log.push(row.clone());
            rows.push(row);
        }
        rows
    }
    fn commit_enc<M>(
        &mut self,
        b: &str,
        f: Option<&w::SessionFence>,
        evs: Vec<Event>,
        o: &mut P<M>,
    ) -> Res<Vec<w::Envelope>> {
        self.claims.check_fence(b, f, self.now)?;
        self.validate_targets(&evs)?;
        let rows = self.append(evs);
        enc_rows(o, &rows)
    }
}

fn enc_rows<M>(o: &mut P<M>, rows: &[Envelope]) -> Res<Vec<w::Envelope>> {
    rows.iter().map(|r| encode_envelope(o, r)).collect()
}

fn body<M>(p: &P<M>, b: &Option<w::AttachmentRef>) -> Res<Value> {
    Ok(decode_body(p, b)?.unwrap_or(Value::Null))
}
fn jopt<M>(o: &mut P<M>, v: Option<&Value>) -> Res<Option<w::AttachmentRef>> {
    v.map(|v| json(o, v)).transpose()
}
fn ext<M>(p: &P<M>, sess: &str, b: &str, k: &str, pl: &Option<w::AttachmentRef>) -> Res<Event> {
    Ok(Event::Extension {
        session: parse(sess)?,
        bundle: b.into(),
        kind: k.into(),
        payload: body(p, pl)?,
    })
}
fn state_entry<M>(o: &mut P<M>, k: StateKey, v: &Value, version: u64, ts: i64) -> Res<StateEntry> {
    Ok(StateEntry {
        key: Some(k),
        value: Some(json(o, v)?),
        version,
        updated_at_millis: ts,
    })
}

macro_rules! handlers {
    ($(live $svc:ident { $($body:tt)* })* scripted { $($sc:ident),* }) => {
        $(rpc_impl!($svc, TestHost { $($body)* });)*
        $(impl $sc::Handler<C<'_>, AttachmentData> for TestHost {})*
        impl TestHost {
            async fn dispatch(
                &self,
                c: &C<'_>,
                id: MethodId,
                p: Encoded<AttachmentData>,
            ) -> Scripted {
                let k = (id.interface, id.method);
                if let Some(r) = self.st().scripts.get_mut(&k).and_then(VecDeque::pop_front) {
                    return r;
                }
                let e = ffi::ENCODING_PROTOBUF;
                match id.interface {
                    $($svc::ID => $svc::dispatch(self, c, $svc::REVISION, id.method, e, p).await,)*
                    $($sc::ID => $sc::dispatch(self, c, $sc::REVISION, id.method, e, p).await,)*
                    _ => Err(UNIMPL.into()),
                }
            }
        }
    };
}

handlers! {
    live session_store {
        session_exists(self, _, r: w::SessionRef, o: SessionExistsResponse) =>
            o.message.exists = self.st().logs.contains_key(&parse(&r.message.session)?);
        runtime_owner_id(self, _, _r: w::Empty, o: RuntimeOwnerIdResponse) =>
            o.message.owner_run_id = Some(uuid::Uuid::from_u128(1).to_string());
        read_events(self, _, r: ReadEventsRequest, o: ReadEventsResponse) => {
            let log = self.events(parse(&r.message.session)?);
            let rng = r.message.range.unwrap_or_default();
            let lim = if rng.limit == 0 { 32 } else { rng.limit.min(32) as usize };
            let (lo, hi) = (rng.after.unwrap_or(0), rng.through.unwrap_or(u64::MAX));
            for row in log.iter().filter(|e| e.seq.0 > lo && e.seq.0 <= hi) {
                if o.message.envelopes.len() == lim {
                    o.message.next_after = o.message.envelopes.last().map(|r| r.seq);
                    break;
                }
                let enc = encode_envelope(&mut o, row)?;
                o.message.envelopes.push(enc);
            }
        };
        append_events(self, _, r: AppendEventsRequest, o: AppendEventsResponse) => {
            let mut r = r;
            let (sess, raw) = (parse(&r.message.session)?, std::mem::take(&mut r.message.events));
            let evs = raw.into_iter().map(|e| {
                let ev = decode_event(&r, sess, e)?;
                let foreign = matches!(&ev, Event::Extension { bundle, .. } if bundle != &self.0);
                ok(!foreign, DENIED)?;
                Ok(ev)
            }).collect::<Res<Vec<_>>>()?;
            let f = r.message.fence.as_ref();
            o.message.envelopes = self.st().commit_enc(&self.0, f, evs, &mut o)?;
        };
        append_extension_event(
            self, _, r: AppendExtensionEventRequest, o: AppendExtensionEventResponse
        ) => {
            let m = &r.message;
            ok(m.bundle == self.0, DENIED)?;
            let ev = ext(&r, &m.session, &m.bundle, &m.kind, &m.payload)?;
            let f = m.fence.as_ref();
            o.message.envelope = self.st().commit_enc(&self.0, f, vec![ev], &mut o)?.pop();
        };
        read_extension_state(
            self, _, r: ReadExtensionStateRequest, o: ReadExtensionStateResponse
        ) => {
            let proj = self.projection(parse(&r.message.session)?);
            o.message.revision = proj.last_seq;
            o.message.value = jopt(&mut o, proj.extensions.get(&r.message.bundle))?;
        };
        stage_extension_event(self, c, r: StageExtensionEventRequest, _o: w::Empty) => {
            let m = &r.message;
            let auth = m.bundle == self.0 && c.4 == m.staging_token && m.staging_token != 0;
            ok(auth, DENIED)?;
            let ev = ext(&r, &m.target_session, &m.bundle, &m.kind, &m.payload)?;
            let mut s = self.st();
            let st = s.staged.get_mut(&m.staging_token).ok_or(DENIED)?;
            let dup = m.receipt_id.is_some_and(|id| {
                id == 0 || st.iter().any(|(_, r)| *r == Some(id))
            });
            ok(!dup, INVALID)?;
            st.push((ev, m.receipt_id));
        };
        append_batch(self, _, r: AppendBatchRequest, o: AppendBatchResponse) => {
            let (m, mut s) = (&r.message, self.st());
            s.claims.check_fence(&self.0, m.fence.as_ref(), s.now)?;
            for c in &m.acquire { scope(&self.0, ns(&c.bundle), &body(&r, &c.metadata)?)?; }
            for l in &m.release { s.claims.check_lease(&self.0, l, &r, s.now)?; }
            let (mut toks, mut evs) = (HashSet::new(), Vec::new());
            for w in &m.events {
                let enc = required(w.event.clone(), "event")?;
                ok(!matches!(enc.payload, Some(w::event::Payload::AttachedEvent(_))), INVALID)?;
                let ev = decode_event(&r, parse(&w.session)?, enc)?;
                match (&ev, &w.capability) {
                    (Event::Extension { bundle, .. }, cap) if bundle != &self.0 => {
                        let t = cap.as_ref().ok_or(DENIED)?.token;
                        ok(toks.insert(t) && s.prepared.get(&t) == Some(&ev), DENIED)?;
                    }
                    (_, Some(_)) => return Err(INVALID.into()),
                    _ => {}
                }
                evs.push(ev);
            }
            let exp: Vec<_> = m.expect.iter()
                .map(|i| Ok((parse::<SessionId>(&i.session)?, i.seq)))
                .collect::<Res<_>>()?;
            for t in toks { s.prepared.remove(&t); }
            s.validate_targets(&evs)?;
            for (id, seq) in exp {
                let last = s.logs.get(&id).ok_or(NOT_FOUND)?.last().map_or(0, |r| r.seq.0);
                ok(last == seq, ABORTED)?;
            }
            if !m.acquire.is_empty() || !m.release.is_empty() {
                let mut cs = s.claims.clone();
                for c in &m.acquire {
                    let cl = cs.acquire(&self.0, c.clone(), body(&r, &c.metadata)?, s.now)?;
                    let enc = enc_claim(&cl, &mut o)?;
                    o.message.acquired.push(enc);
                }
                for l in &m.release { cs.release(l)?; }
                s.claims = cs;
            }
            let rows = s.append(evs);
            o.message.envelopes = enc_rows(&mut o, &rows)?;
        };
    }
    live extension_registry {
        has_bundle(self, _, r: HasBundleRequest, o: HasBundleResponse) => {
            let b = &r.message.bundle;
            o.message.present = b == &self.0 || self.st().peers.keys().any(|(k, _, _)| k == b);
        };
        invoke_bundle_api(self, _, r: w::BundleApiCall, o: InvokeBundleApiResponse) => {
            let mut s = self.st();
            let key = (r.message.bundle, r.message.method, r.message.path);
            let route = s.peers.get(&key).ok_or(NOT_FOUND)?;
            let (status, offered, bval) = (route.status, route.offers.clone(), route.body.clone());
            let body = Some(json(&mut o, &bval)?);
            let res = w::BundleApiResult { status, body, prepared_event_offers: vec![] };
            o.message.result = Some(res);
            if (200..300).contains(&status) {
                let ready: Vec<_> = offered.into_iter().map(|ev| {
                    let Event::Extension { session, bundle, .. } = &ev else {
                        return Err(INVALID.into());
                    };
                    ok(bundle == &key.0, DENIED)?;
                    Ok((ev.clone(), session.to_string(), encode_event(&mut o, &ev)?))
                }).collect::<Res<_>>()?;
                for (ev, session, enc) in ready {
                    let token = s.id();
                    s.prepared.insert(token, ev);
                    let capability = Some(w::PreparedEventCapability { token });
                    let pe = PreparedEvent { session, event: Some(enc), capability };
                    o.message.prepared_events.push(pe);
                }
            }
        };
        has_hook(self, _, r: HasHookRequest, o: HasHookResponse) =>
            o.message.present = self.st().hooks.contains_key(&r.message.point);
        invoke_hook(self, _, r: InvokeHookRequest, o: InvokeHookResponse) =>
            o.message.output = jopt(&mut o, self.st().hooks.get(&r.message.point))?;
    }
    live stream_governor {
        configure(self, _, r: ConfigureRequest, _o: w::Empty) => {
            let mut caps = [0_u32; 3];
            for t in &r.message.tiers {
                let d = t.min_depth as usize;
                let ok_t = d < 3 && caps[d] == 0 && t.capacity != 0 && t.reserved == t.capacity
                    && t.max_depth == (d < 2).then_some(t.min_depth);
                ok(ok_t, INVALID)?;
                caps[d] = t.capacity;
            }
            let sum = caps.into_iter().try_fold(0_u32, u32::checked_add);
            ok(!caps.contains(&0) && sum == Some(r.message.total_capacity), INVALID)?;
            let mut s = self.st();
            ok(s.governor.is_none(), EXISTS)?;
            s.governor = Some(r.message);
        };
    }
    live bundle_storage {
        acquire_claim(self, _, r: ClaimRequest, o: ClaimLease) => {
            let (meta, mut s) = (body(&r, &r.message.metadata)?, self.st());
            let now = s.now;
            o.message = enc_claim(&s.claims.acquire(&self.0, r.message, meta, now)?, &mut o)?;
        };
        renew_claim(self, _, r: RenewClaimRequest, o: ClaimLease) => {
            let l = required(r.message.lease.as_ref(), "claim lease")?;
            let (mut s, ttl) = (self.st(), r.message.ttl_millis);
            let now = s.now;
            s.claims.check_lease(&self.0, l, &r, now)?;
            let c = s.claims.get_mut(&l.bundle, &l.resource_key)
                .filter(|c| c.0.owner_id == l.owner_id && c.0.epoch == l.epoch && live(c, now))
                .ok_or(PRECOND)?;
            c.0.expires_at_millis = expiry(now, ttl);
            o.message = enc_claim(c, &mut o)?;
        };
        release_claim(self, _, r: ClaimLease, _o: w::Empty) => {
            let mut s = self.st();
            let now = s.now;
            s.claims.check_lease(&self.0, &r.message, &r, now)?;
            s.claims.release(&r.message)?;
        };
        read_claim(self, _, r: ReadClaimRequest, o: ReadClaimResponse) => {
            let s = self.st();
            let c = s.claims.live_opt(&r.message.bundle, &r.message.resource_key, s.now);
            o.message.lease = c.map(|c| enc_claim(c, &mut o)).transpose()?;
        };
        list_claims(self, _, r: ListClaimsRequest, o: ListClaimsResponse) => {
            let (prefix, page) = (ns(&r.message.bundle), r.message.page.unwrap_or_default());
            let lim = if page.limit == 0 { 32 } else { page.limit.min(32) as usize };
            let off = if page.cursor.is_empty() { 0 } else {
                let s = std::str::from_utf8(&page.cursor).map_err(|_| INVALID)?;
                let (_, n) = s.rsplit_once('@').filter(|(sp, _)| *sp == prefix).ok_or(INVALID)?;
                parse(n)?
            };
            let s = self.st();
            let mut it = s.claims.0.values()
                .filter(|c| c.0.bundle == prefix && live(c, s.now))
                .skip(off);
            for c in it.by_ref().take(lim) {
                let enc = enc_claim(c, &mut o)?;
                o.message.leases.push(enc);
            }
            if it.next().is_some() {
                o.message.next_cursor = format!("{prefix}@{}", off + lim).into_bytes();
            }
        };
        get_state(self, _, r: StateKey, o: GetStateResponse) => {
            let (k, s) = (r.message, self.st());
            let hit = s.entries.get(&(k.bundle.clone(), k.scope.clone(), k.key.clone()));
            o.message.entry = hit
                .map(|(v, ver, ts)| state_entry(&mut o, k, v, *ver, *ts))
                .transpose()?;
        };
        put_state(self, _, r: PutStateRequest, o: PutStateResponse) => {
            let k = required(r.message.key.clone(), "state key")?;
            ok(k.bundle == self.0, DENIED)?;
            let lookup = (k.bundle.clone(), k.scope.clone(), k.key.clone());
            let (val, mut s) = (body(&r, &r.message.value)?, self.st());
            let cur = s.entries.get(&lookup).map_or(0, |e| e.1);
            ok(!r.message.expected_version.is_some_and(|e| e != cur), ABORTED)?;
            let (ver, ts) = (cur + 1, s.now);
            o.message.entry = Some(state_entry(&mut o, k, &val, ver, ts)?);
            s.entries.insert(lookup, (val, ver, ts));
        };
        get_transient_state(self, _, r: TransientStateKey, o: GetTransientStateResponse) => {
            let (k, s) = (r.message, self.st());
            o.message.value = jopt(&mut o, s.transient.get(&(k.bundle, k.session, k.key)))?;
        };
        set_transient_state(self, _, r: SetTransientStateRequest, _o: w::Empty) => {
            let k = required(r.message.key.clone(), "transient state key")?;
            ok(k.bundle == self.0, DENIED)?;
            let (val, key) = (decode_body(&r, &r.message.value)?, (k.bundle, k.session, k.key));
            let mut s = self.st();
            if let Some(v) = val { s.transient.insert(key, v); } else { s.transient.remove(&key); }
        };
    }
    scripted {
        turn_runner, model_caller, event_bus, catalog_reader, deadline_service,
        background_jobs, busy_leases, rewrite_host, tool_host, oauth_host
    }
}

#[derive(Clone, Default)]
struct Claims(BTreeMap<(String, String), Claim>);

fn ns(n: &str) -> &str {
    if n == FENCE_NS { FENCE } else { n }
}
fn expiry(now: i64, ttl: u64) -> i64 {
    let d = i64::try_from(ttl).unwrap_or(i64::MAX);
    if ttl == 0 {
        i64::MAX
    } else {
        now.saturating_add(d)
    }
}
fn scope(b: &str, sp: &str, m: &Value) -> Res<()> {
    let h = if sp == FENCE {
        m.get("holder").and_then(Value::as_str)
    } else {
        Some(sp)
    };
    ok(h == Some(b), DENIED)
}
fn live(c: &Claim, now: i64) -> bool {
    !c.2 && (c.0.expires_at_millis == i64::MAX || c.0.expires_at_millis > now)
}
fn enc_claim<M>(c: &Claim, o: &mut P<M>) -> Res<ClaimLease> {
    let mut l = c.0.clone();
    l.metadata = Some(json(o, &c.1)?);
    Ok(l)
}

impl Claims {
    fn get_mut(&mut self, b: &str, k: &str) -> Option<&mut Claim> {
        self.0.get_mut(&(ns(b).into(), k.into()))
    }
    fn live_opt(&self, b: &str, k: &str, now: i64) -> Option<&Claim> {
        self.0
            .get(&(ns(b).into(), k.into()))
            .filter(|c| live(c, now))
    }
    fn acquire(&mut self, b: &str, mut req: ClaimRequest, meta: Value, now: i64) -> Res<Claim> {
        req.bundle = ns(&req.bundle).to_owned();
        scope(b, &req.bundle, &meta)?;
        let valid = !req.resource_key.is_empty() && !req.owner_id.trim().is_empty();
        ok(valid, INVALID)?;
        if req.bundle == FENCE {
            req.resource_key = parse::<SessionId>(&req.resource_key)?.to_string();
            req.owner_id = parse::<uuid::Uuid>(&req.owner_id)?.to_string();
        }
        let key = (req.bundle.clone(), req.resource_key.clone());
        let epoch = match self.0.get(&key) {
            Some(c) if live(c, now) => return Err(ABORTED.into()),
            Some(c) => c.0.epoch + 1,
            None => 1,
        };
        let lease = ClaimLease {
            bundle: req.bundle,
            resource_key: req.resource_key,
            owner_id: req.owner_id,
            epoch,
            expires_at_millis: expiry(now, req.ttl_millis),
            metadata: None,
        };
        let c = (lease, meta, false);
        self.0.insert(key, c.clone());
        Ok(c)
    }
    fn check_lease<M>(&self, b: &str, l: &ClaimLease, p: &P<M>, now: i64) -> Res<()> {
        let sp = ns(&l.bundle);
        scope(b, sp, &body(p, &l.metadata)?)?;
        if sp == FENCE {
            let c = self.live_opt(sp, &l.resource_key, now).ok_or(PRECOND)?;
            scope(b, sp, &c.1)?;
        }
        Ok(())
    }
    fn release(&mut self, l: &ClaimLease) -> Res<()> {
        let hit = self.get_mut(&l.bundle, &l.resource_key);
        let c = hit
            .filter(|c| c.0.owner_id == l.owner_id && c.0.epoch == l.epoch)
            .ok_or(PRECOND)?;
        c.2 = true;
        Ok(())
    }
    fn check_fence(&self, b: &str, fence: Option<&w::SessionFence>, now: i64) -> Res<()> {
        let Some(f) = fence else { return Ok(()) };
        ok(f.holder_bundle == b, DENIED)?;
        let raw = if f.actor.is_empty() {
            &f.session
        } else {
            &f.actor
        };
        let actor: SessionId = parse(raw)?;
        let same_s = f.session.is_empty() || parse::<SessionId>(&f.session)? == actor;
        ok(same_s, INVALID)?;
        let k = actor.to_string();
        let c = self.live_opt(FENCE, &k, now).ok_or(PRECOND)?;
        scope(b, FENCE, &c.1)?;
        let run = parse::<uuid::Uuid>(&f.owner_run_id)?.to_string();
        ok(c.0.epoch == f.epoch && c.0.owner_id == run, PRECOND)
    }
}

struct Queue(ConduitConfig, BTreeMap<u64, ConduitBatch>, u64);

impl Queue {
    fn push(&mut self, batch: &mut ConduitBatch, tot: &mut ConduitPushBatchResult) -> Res<bool> {
        let hsz = size_of::<ffi::ConduitRecordHeader>();
        let ch = |r: &ConduitRecord| (hsz + r.payload.len()) as u64;
        let sum = |d: &ConduitBatch| d.iter().map(ch).sum::<u64>();
        let (cfg, start) = (&self.0, tot.consumed);
        let ok_b = batch
            .iter()
            .all(|i| i.session_id != 0 && i.kind != 0 && ch(i) <= cfg.session_byte_cap);
        ok(ok_b, INVALID)?;
        while let Some(item) = batch.front() {
            let (lane, q) = (item.session_id, self.1.get(&item.session_id));
            let confl = cfg.delivery_class == DELIVERY_CONFLATABLE;
            let find = |d: &ConduitBatch| {
                d.iter()
                    .position(|o| o.conflation_key == item.conflation_key)
            };
            let repl = confl.then(|| q.and_then(find)).flatten();
            let saved = repl.and_then(|i| q?.get(i)).map_or(0, ch);
            let (b, rc) = (ch(item), usize::from(repl.is_none()));
            let gb: u64 = self.1.values().map(sum).sum();
            let gc: usize = self.1.values().map(VecDeque::len).sum();
            let fits = q.map_or(0, sum) + b - saved <= cfg.session_byte_cap
                && gb + b - saved <= cfg.global_byte_cap
                && q.map_or(0, VecDeque::len) + rc <= cfg.session_record_cap
                && gc + rc <= cfg.global_record_cap;
            if !fits && cfg.delivery_class != DELIVERY_DROPPABLE {
                break;
            }
            let Some(item) = batch.pop_front() else {
                break;
            };
            tot.consumed += 1;
            if fits {
                let q = self.1.entry(lane).or_default();
                if let Some(i) = repl {
                    q.remove(i);
                    tot.conflated += 1;
                }
                q.push_back(item);
            } else {
                tot.dropped += 1;
            }
        }
        Ok(tot.consumed != start)
    }
    fn read(&mut self, sess: u64, cap: usize) -> ConduitBatch {
        let mut out = ConduitBatch::new();
        while out.len() < cap {
            let next = self.1.range((Excluded(self.2), Unbounded)).next();
            let pick = next.or_else(|| self.1.first_key_value()).map(|(&id, _)| id);
            let Some(id) = (if sess != 0 { Some(sess) } else { pick }) else {
                break;
            };
            let Some(lane) = self.1.get_mut(&id) else {
                break;
            };
            out.extend(lane.pop_front());
            if lane.is_empty() {
                self.1.remove(&id);
            }
            self.2 = id;
        }
        out
    }
}
