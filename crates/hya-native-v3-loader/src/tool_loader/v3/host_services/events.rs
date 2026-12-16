use super::*;

struct Filter {
    sessions: HashSet<SessionId>,
    kinds: HashSet<String>,
    owners: HashSet<String>,
}
impl Filter {
    fn matches(&self, e: &p::Envelope) -> bool {
        (self.sessions.is_empty()
            || e.event
                .session()
                .is_some_and(|i| self.sessions.contains(&i)))
            && (self.kinds.is_empty() || self.kinds.contains(event_kind(&e.event)))
            && (self.owners.is_empty()
                || matches!(&e.event, p::Event::Extension { bundle, .. } if self.owners.contains(bundle)))
    }
}
struct Observations {
    receiver: Receiver<p::Envelope>,
    filter: Arc<Filter>,
    replay: Option<(SessionId, u64)>,
    catching_up: bool,
    delivery: u32,
    sessions: Arc<dyn ports::SessionRead>,
}
impl Observations {
    async fn next(&mut self) -> Result<Vec<p::Envelope>> {
        let mut out = Vec::new();
        if self.catching_up
            && let Some((sess, mut cur)) = self.replay
        {
            loop {
                let entries = self
                    .sessions
                    .read_events(sess, Some(p::EventSeq(cur)), Some(PAGE_ITEMS))
                    .await
                    .he()?;
                self.catching_up = entries.len() == PAGE_ITEMS;
                if let Some(last) = entries.last() {
                    cur = last.seq.0;
                    self.replay = Some((sess, cur));
                }
                out.extend(entries.into_iter().filter(|e| self.filter.matches(e)));
                if !out.is_empty() {
                    return Ok(out);
                }
                if !self.catching_up {
                    break;
                }
            }
        }
        loop {
            let ev = if out.is_empty() {
                self.receiver.recv().await
            } else {
                match self.receiver.try_recv() {
                    Ok(e) => Ok(e),
                    Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                        Err(RecvError::Lagged(n))
                    }
                    Err(_) => break,
                }
            };
            match ev {
                Ok(e) if self.filter.matches(&e) => {
                    if let Some((sess, cur)) = self.replay.as_mut()
                        && e.seq.0 != 0
                        && e.event.session() == Some(*sess)
                    {
                        if e.seq.0 <= *cur {
                            continue;
                        }
                        *cur = e.seq.0;
                    }
                    out.push(e);
                    if out.len() == PAGE_ITEMS {
                        break;
                    }
                }
                Ok(_) => {}
                Err(RecvError::Closed) => break,
                Err(RecvError::Lagged(_)) if self.delivery == DELIVERY_DROPPABLE => {}
                Err(RecvError::Lagged(_)) => {
                    return Err(err(
                        STATUS_DATA_LOSS,
                        "event stream lagged; resume from the last durable sequence",
                    ));
                }
            }
        }
        Ok(out)
    }
    async fn pump(&mut self, conduit: &super::super::Conduit, enc: u32) -> Result<()> {
        let (mut sessions, mut keys, mut batch) = (HashMap::new(), HashMap::new(), VecDeque::new());
        loop {
            let evs = self.next().await?;
            if evs.is_empty() {
                return Ok(());
            }
            for ev in evs {
                let (ns, nk) = (sessions.len() as u64 + 1, keys.len() as u64 + 1);
                let session_id = *sessions.entry(ev.event.session()).or_insert(ns);
                let conflation_key = *keys.entry(event_kind(&ev.event)).or_insert(nk);
                let Packet {
                    message,
                    attachments,
                } = ok_with(|r: &mut Request<stream::ObserverEvent>| {
                    r.message.envelope = Some(bounded_envelope(r, &ev, enc)?);
                    Ok(())
                })?;
                let atts = attachments
                    .into_iter()
                    .map(|a| {
                        let (media, data) = match a {
                            Attachment::Bytes { media, data } => (media, data),
                            Attachment::Slab(s) => (s.media(), s.bytes().to_vec()),
                        };
                        stream::ObserverAttachment { media, data }
                    })
                    .collect();
                let rec = Packet::<_, ()>::new(stream::ObserverRecord {
                    event: Some(message),
                    attachments: atts,
                })
                .encode(enc)?
                .message;
                if rec.len() + size_of::<ConduitRecordHeader>()
                    > conduit.config().session_byte_cap as usize
                {
                    if self.delivery == DELIVERY_DROPPABLE {
                        continue;
                    }
                    return Err(err(
                        STATUS_RESOURCE_EXHAUSTED,
                        "event exceeds conduit record capacity",
                    ));
                }
                let header = ConduitRecordHeader {
                    kind: CONDUIT_RECORD_DATA,
                    session_id,
                    seq: ev.seq.0,
                    conflation_key,
                    header_size: size_of::<ConduitRecordHeader>() as u32,
                    flags: 0,
                    stream_id: 0,
                    slab_id: 0,
                    slab_offset: 0,
                    payload_len: rec.len(),
                };
                batch.push_back(super::super::ConduitItem {
                    header,
                    payload: Some(Slab::new(MEDIA_OPAQUE, rec.into_boxed_slice())),
                });
            }
            while let Some(item) = batch.front() {
                if self.delivery != DELIVERY_DROPPABLE {
                    conduit.wait_writable(item).await?;
                }
                let (st, _) = conduit.push_batch(&mut batch);
                if st != STATUS_OK && st != STATUS_TRY_AGAIN {
                    return Err(st.into());
                }
            }
        }
    }
}

rpc_impl! { event_bus for EventBus {
    subscribe(self, c, r: h::SubscribeRequest) -> h::SubscribeResponse => {
        let s = r.message.filter.unwrap_or_default();
        let filter = Arc::new(Filter { sessions: s.sessions.iter().map(|x| parse(x)).collect::<Result<_>>()?, kinds: s.event_kinds.into_iter().collect(), owners: s.owner_bundles.into_iter().collect() });
        let replay = r.message.after_seq.map(|after| { let mut it = filter.sessions.iter().copied(); it.next().filter(|_| it.next().is_none()).map(|s| (s, after)).ok_or_else(|| invalid("event replay requires exactly one session")) }).transpose()?;
        let delivery = match w::DeliveryClass::try_from(r.message.delivery_class) {
            Ok(w::DeliveryClass::LosslessOrdered) => DELIVERY_LOSSLESS_ORDERED, Ok(w::DeliveryClass::Conflatable) => DELIVERY_CONFLATABLE,
            Ok(w::DeliveryClass::Droppable) => DELIVERY_DROPPABLE, _ => return Err(invalid("a delivery class is required")),
        };
        let receiver = match &self.events { Some(src) => { let f = Arc::clone(&filter); src(Arc::new(move |e| f.matches(e))).he()? } None => self.feed.subscribe().he()? };
        let mut obs = Observations { receiver, filter, replay, catching_up: replay.is_some(), delivery, sessions: Arc::clone(&self.sessions) };
        if c.require_counted().is_ok() {
            loop {
                let items = tokio::select! { _ = c.cancelled() => return Err(STATUS_CANCELLED.into()), res = obs.next() => res? };
                if items.is_empty() { return Ok(Packet::default()); }
                for e in items { frame(c, self::ok_with(|out: &mut Request<stream::ObserverEvent>| { out.message.envelope = Some(bounded_envelope(out, &e, c.options.encoding)?); Ok(()) })?).await?; }
            }
        }
        let cap = match r.message.session_byte_cap { 0 => 1024 * 1024, cap if (4096..=16 * 1024 * 1024).contains(&cap) => cap, _ => return Err(invalid("event conduit session_byte_cap must be 4096..=16777216")) };
        let enc = c.options.encoding;
        let id = c.start_event_conduit(
            ConduitConfig { struct_size: size_of::<ConduitConfig>() as u32, direction: HOST_TO_BUNDLE, delivery_class: delivery, record_kind: CONDUIT_RECORD_DATA, session_byte_cap: cap, global_byte_cap: cap * 4, session_record_cap: 256, global_record_cap: 1024 },
            move |conduit| async move { if let Err(error) = tokio::select! { _ = conduit.wait_closed() => Ok(()), r = obs.pump(&conduit, enc) => r } { tracing::debug!(%error, "native event conduit closed"); } },
        )?;
        ok(h::SubscribeResponse { conduit: Some(w::ConduitRef { id, conduit_cap: cap, max_record_bytes: cap - size_of::<ConduitRecordHeader>() as u64 }) })
    },
    publish_extension(self, _c, r: h::PublishExtensionRequest) -> w::Empty => {
        let (sess, payload) = (parse(&r.message.session)?, body(&r, &r.message.payload)?);
        own(&self.bundle, &r.message.bundle, "publish_extension")?;
        self.commits.publish_extension(sess, &r.message.bundle, &r.message.kind, payload).await.he()?;
        Ok(Packet::default())
    },
}}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
