use super::*;

wire_conv! {
    summary<M>(pkt: &mut Request<M>, v: abi::SessionSummaryMeta) -> Result<h::SessionSummary> => Ok(h::SessionSummary {
        session: v.session.to_string(), parent: v.parent.map(|i| i.to_string()), agent: v.agent.map(|a| a.0),
        model: v.model.as_ref().map(model), workdir: v.workdir.map(String::into_bytes), title: v.title,
        project: v.project.map(|i| i.to_string()), archived: v.archived, metadata: Some(json(pkt, &v.metadata)?), event_count: v.event_count,
    });
    projected_msg<M>(pkt: &mut Request<M>, row: &p::MessageProjection, sel: &HashSet<&str>) -> Result<h::ProjectedMessage> => {
        use {p::PartProjection::*, w::message_part::Content as C};
        let mut parts = Vec::new();
        // A selector may exclude reasoning or text. Offsets refer to the filtered view.
        let mut step_starts = Vec::with_capacity(row.step_starts.len());
        let mut folded_parts = 0;
        let mut last_step_start = row.last_step_start.map(|_| 0);
        for (index, part) in row.parts.iter().enumerate() {
            while row.step_starts.get(step_starts.len()) == Some(&index) {
                step_starts.push(parts.len() as u64);
            }
            let content = match part {
                Text { text: v, .. } if sel.contains("messages") || sel.contains("messages.text") => { let (i, b) = text(pkt, v)?; b.map_or(C::Text(i), C::TextBody) }
                Reasoning { text: v, reason, provider_data, .. } if sel.contains("messages.reasoning") => { let (text, text_body) = text(pkt, v)?; C::Reasoning(w::ReasoningPart { text, text_body, reason: reason.clone(), provider_data: provider_data.as_ref().map(|v| json(pkt, v)).transpose()? }) }
                Tool { call, name, state, .. } if sel.contains("messages") || sel.contains("messages.tools") || sel.contains("messages.tool_bodies") => C::Tool(w::ToolPart { call_id: call.to_string(), name: name.0.clone(), state: Some(tool_state(pkt, state, sel.contains("messages.tool_bodies"))?), ..Default::default() }),
                _ => continue,
            };
            parts.push(w::MessagePart { part_id: part.id().to_string(), content: Some(content) });
            if index < row.folded_parts {
                folded_parts += 1;
            }
            if row.last_step_start.is_some_and(|i| index < i) {
                last_step_start = Some(parts.len() as u64);
            }
        }
        step_starts.resize(row.step_starts.len(), parts.len() as u64);
        Ok(h::ProjectedMessage {
            message: Some(w::Message { message_id: row.id.to_string(), role: role(row.role), parts, agent: row.agent.as_ref().map(|a| a.0.clone()), model: row.model.as_ref().map(model), last_step_start, finish: row.finish.map_or(0, finish), tokens: row.tokens.map(usage), ..Default::default() }),
            created_millis: row.time_created, updated_millis: row.time_updated, config_generation: row.config_generation.map(|g| g.get()),
            finish_cause: row.cause.map_or(0, cause), folded_parts, step_starts,
            cost: (!row.cost.is_empty()).then_some(h::RecordedCost { amount: row.cost.amount, partial: row.cost.partial }), ..Default::default()
        })
    };
}

// AppHostRuntime can replace a side call's reported price, including changing
// Some to None. Check both extremes without pricing or changing the real event.
fn dry_envelope(event: &p::Event, seq: u64, ts_millis: i64, price: Option<f64>) -> p::Envelope {
    let mut event = event.clone();
    if let p::Event::UsageRecorded {
        purpose: p::UsagePurpose::Title | p::UsagePurpose::Compaction,
        cost,
        ..
    } = &mut event
    {
        *cost = price;
    }
    p::Envelope {
        seq: p::EventSeq(seq),
        ts_millis,
        event,
    }
}

/// Choose attachment-only encoding only if even the smallest envelope must
/// spill. In all other cases budget for full-width sequence, time and price.
fn worst_case_bounded_envelope<M>(
    pkt: &mut Request<M>,
    event: &p::Event,
    encoding: u32,
) -> Result<w::Envelope> {
    let cp = pkt.attachments.len();
    // A non-negative finite double uses at most a 17-digit significand and
    // three exponent digits in protojson, or one fixed64 field in protobuf.
    let max = dry_envelope(event, u64::MAX, i64::MIN, Some(f64::MAX));
    let mut res = encode_envelope(pkt, &max)?;
    if !exceeds_inline_limit(&res, encoding)? {
        return Ok(res);
    }
    // Only a possible spill needs a second encoding. Earlier envelopes might
    // remain inline, so start the smallest possible attachment index at zero.
    let mut scratch = Request::<()>::default();
    let min = encode_envelope(&mut scratch, &dry_envelope(event, 0, 0, None))?;
    if exceeds_inline_limit(&min, encoding)? {
        pkt.attachments.truncate(cp);
        res.event = Some(attached_event(pkt, event_kind(event), event)?);
    } else if pkt.attachments.len() == cp {
        // A spill would add one attachment. Reserve its index so a subsequent
        // reference never costs more bytes than the dry run allowed for.
        pkt.attach(Attachment::borrowed(MEDIA_JSON, Vec::new()))?;
    }
    Ok(res)
}

fn precheck_append_events_response(events: &[p::Event], encoding: u32) -> Result<()> {
    let mut dry = Packet::<h::AppendEventsResponse, Attachment>::default();
    for event in events {
        let w = worst_case_bounded_envelope(&mut dry, event, encoding)?;
        dry.message.envelopes.push(w);
    }
    if !fits_with(
        encoding,
        &dry.message,
        dry.message.encoded_len(),
        HOST_MESSAGE_BYTES,
    )? {
        return Err(err(
            STATUS_RESOURCE_EXHAUSTED,
            "append_events response would exceed channel limit",
        ));
    }
    Ok(())
}

fn precheck_append_batch_response(
    events: &[(SessionId, p::Event)],
    acquire: &[abi::BundleClaimRequest],
    encoding: u32,
) -> Result<()> {
    let mut dry = Packet::<h::AppendBatchResponse, Attachment>::default();
    for (_, event) in events {
        let w = worst_case_bounded_envelope(&mut dry, event, encoding)?;
        dry.message.envelopes.push(w);
    }
    for cl in acquire {
        let dummy = abi::BundleClaimLease {
            bundle: cl.bundle.clone(),
            resource_key: cl.resource_key.clone(),
            owner_id: cl.owner_id.clone(),
            epoch: u64::MAX,
            expires_at_millis: i64::MIN,
            metadata: cl.metadata.clone(),
        };
        let w = encode_lease(&mut dry, dummy)?;
        dry.message.acquired.push(w);
    }
    if !fits_with(
        encoding,
        &dry.message,
        dry.message.encoded_len(),
        BATCH_MESSAGE_BYTES,
    )? {
        return Err(err(
            STATUS_RESOURCE_EXHAUSTED,
            "append_batch response would exceed channel limit",
        ));
    }
    Ok(())
}

impl SessionStore {
    async fn check_session_creation(
        &self,
        event: &p::Event,
        created: &mut HashSet<SessionId>,
    ) -> Result<()> {
        if let p::Event::SessionCreated { session, .. } = event
            && (!created.insert(*session) || self.sessions.session_exists(*session).await.he()?)
        {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                format!("duplicate SessionCreated for session {session}"),
            ));
        }
        Ok(())
    }
}

impl SessionStore {
    fn consume_prepared(&self, call: &Incoming, grants: &[(u64, p::Event)]) -> Result<()> {
        if grants.is_empty() {
            return Ok(());
        }
        let issuer = Arc::downgrade(&self.prepared_commit);
        let _lock = super::super::rpc::lock(&self.prepared_commit);
        let mut used = HashSet::new();
        for (id, ev) in grants {
            let valid = used.insert(*id)
                && call
                    .host_handle(*id)
                    .and_then(|o| o.downcast::<Prepared>().ok())
                    .is_some_and(|p| p.issuer.ptr_eq(&issuer) && p.event == *ev);
            if !valid {
                return Err(err(
                    STATUS_PERMISSION_DENIED,
                    "invalid, spent or mismatched prepared event capability",
                ));
            }
        }
        for id in used {
            call.remove_host_handle(id);
        }
        Ok(())
    }
}

impl Incoming {
    fn commit_receipt(
        &self,
        receipt_id: u64,
        staging_token: u64,
    ) -> Result<Box<dyn FnOnce() + Send>> {
        let peer = self.peer(commit_observer::ID, receipt_id)?.clone();
        let opts = CallOptions {
            context_token: 0,
            ..self.options
        };
        Ok(Box::new(move || {
            let req = Packet::new(bundle::CommitNotice {
                receipt_id,
                staging_token,
            });
            match peer.invoke(commit_observer::COMMITTED, opts, req, None) {
                Ok((_, run)) => {
                    peer.runtime.spawn(async move {
                        let r = run.wait().await;
                        if r.code != STATUS_OK {
                            tracing::warn!(receipt_id, status = r.code, "commit observer failed");
                        }
                    });
                }
                Err(err) => tracing::warn!(receipt_id, %err, "commit observer unavailable"),
            }
        }))
    }
}

rpc_impl! { session_store for SessionStore {
    session_exists(self, _c, r: w::SessionRef) -> h::SessionExistsResponse => ok(h::SessionExistsResponse { exists: self.sessions.session_exists(parse(&r.message.session)?).await.he()? }),
    read_events(self, c, r: h::ReadEventsRequest) -> h::ReadEventsResponse => {
        let (sess, rng) = (parse(&r.message.session)?, r.message.range.unwrap_or_default());
        let (max, after, through) = (limit(rng.limit), rng.after.unwrap_or_default(), rng.through.unwrap_or(u64::MAX));
        let mut resp = Packet::<h::ReadEventsResponse, _>::default();
        if after >= through { return Ok(resp); }
        let entries = self.sessions.read_events(sess, Some(p::EventSeq(after)), Some(max + 1)).await.he()?;
        for item in entries.iter().take_while(|e| e.seq.0 <= through) {
            if resp.message.envelopes.len() == max { resp.message.next_after = resp.message.envelopes.last().map(|e| e.seq); break; }
            let cp = resp.attachments.len();
            let wire = bounded_envelope(&mut resp, item, c.options.encoding)?;
            resp.message.envelopes.push(wire);
            resp.message.next_after = Some(item.seq.0);
            if !fits(c.options.encoding, &resp.message, resp.message.encoded_len())? {
                resp.attachments.truncate(cp); resp.message.envelopes.pop();
                resp.message.next_after = resp.message.envelopes.last().map(|e| e.seq);
                return Ok(resp);
            }
            resp.message.next_after = None;
        }
        Ok(resp)
    },
    append_events(self, c, r: h::AppendEventsRequest) -> h::AppendEventsResponse => {
        let (sess, fence) = (parse(&r.message.session)?, self.fences.fence(r.message.fence.as_ref()).await?);
        check_writes(r.message.events.len())?;
        let evs: Vec<_> = r.message.events.iter().cloned().map(|e| decode_v3_event(&r, sess, e)).collect::<Result<_>>()?;
        let mut created = HashSet::new();
        for e in &evs {
            if let p::Event::Extension { bundle, .. } = e { own(&self.fences.bundle, bundle, "append_events")?; }
            self.check_session_creation(e, &mut created).await?;
        }
        precheck_append_events_response(&evs, c.options.encoding)?;
        let res = self.commits.append_events(sess, fence, evs).await.he()?;
        ok_with(|out| { for e in &res { let w = bounded_envelope(out, e, c.options.encoding)?; out.message.envelopes.push(w); } Ok(()) })
    },
    append_extension_event(self, c, r: h::AppendExtensionEventRequest) -> h::AppendExtensionEventResponse => {
        let m = &r.message;
        own(&self.fences.bundle, &m.bundle, "append_extension_event")?;
        let (sess, payload) = (parse(&m.session)?, body(&r, &m.payload)?);
        // A tool can echo the calling turn's fence even when another bundle owns the
        // session lease. Storage still checks the actor claim atomically on append.
        let (fence, _active) = if m.fence.is_some() && let Ok(scope) = c.tool_scope()
            && scope.ctx.session == Some(sess) && scope.metadata.fence == m.fence
        {
            (scope.ctx.operation.actor_claim(), Some(scope.active()?))
        } else {
            (self.fences.fence(m.fence.as_ref()).await?, None)
        };
        let entry = self.commits.append_extension_event(sess, &m.bundle, &m.kind, payload, fence).await.he()?;
        ok_with(|out| { out.message.envelope = Some(bounded_envelope(out, &entry, c.options.encoding)?); Ok(()) })
    },
    read_projection(self, c, r: h::ReadProjectionRequest) -> h::ReadProjectionResponse => {
        let h::ReadProjectionRequest { session, field_mask, range, page, observe_bundles } = r.message;
        let sel = mask(field_mask.as_ref(), &["session","last_seq","through_seq","revision","extensions","messages","messages.text","messages.tools","messages.tool_bodies","messages.reasoning"], &["session","last_seq"])?;
        let proj = self.sessions.read_projection(parse(&session)?).await.he()?;
        let v = &proj.session;
        let mut reply = Packet::<h::ReadProjectionResponse, _>::default();
        let mut out = h::ProjectionView { revision: proj.last_seq, through_seq: proj.last_seq, ..Default::default() };
        if sel.contains("session") {
            out.cost = (!v.cost.is_empty()).then_some(h::RecordedCost { amount: v.cost.amount, partial: v.cost.partial });
            out.session = v.id.map(|id| summary(&mut reply, abi::SessionSummaryMeta { session: id, parent: v.parent, agent: v.agent.clone(), model: v.model.clone(), workdir: v.workdir.clone(), title: v.title.clone(), project: v.project, archived: v.is_archived(), metadata: v.metadata.clone().unwrap_or(Value::Null), event_count: proj.last_seq })).transpose()?;
            (out.session_kind, out.ephemeral, out.permission_mode) = (session_kind(v.kind), v.ephemeral, v.permission_mode.as_deref().map(|m| crate::engine::permission_mode::SessionPermissionMode::from_recorded(m).as_wire()));
        }
        if sel.contains("extensions") {
            let mut obs: HashSet<_> = observe_bundles.iter().map(String::as_str).collect();
            obs.insert(&self.fences.bundle);
            if obs.len() > PAGE_ITEMS { return Err(invalid("too many observed bundle namespaces")); }
            for (b, val) in &proj.extensions { if obs.contains(b.as_str()) { out.extensions.push(h::ExtensionState { bundle: b.clone(), value: Some(json(&mut reply, val)?) }); } }
        }
        if sel.iter().any(|p| *p == "messages" || p.starts_with("messages.")) {
            let (rng, rows) = (range.unwrap_or_default(), &v.messages);
            let idx = |id: &str| { let id = parse(id)?; rows.iter().position(|r| r.id == id).ok_or_else(|| invalid("message range endpoint not found")) };
            let mut start = rng.after_message_id.as_deref().map(idx).transpose()?.map_or(0, |i| i + 1);
            let end = rng.before_message_id.as_deref().map(idx).transpose()?.unwrap_or(rows.len());
            if start > end { return Err(invalid("reversed message range")); }
            if rng.tail != 0 {
                if rng.limit != 0 || rng.before_message_id.is_some() || rng.after_message_id.is_some() || page.as_ref().is_some_and(|p| p.limit != 0) {
                    return Err(invalid("tail requires an otherwise unbounded range"));
                }
                start = end.saturating_sub(rng.tail as usize);
            }
            let (off, max, key) = cursor(page.as_ref(), &(&self.fences.bundle, &session, proj.last_seq, &field_mask, &rng, &observe_bundles))?;
            let mut next = start.saturating_add(off);
            if next > end { return Err(invalid("cursor past message range")); }
            let stop = end.min(next.saturating_add(max.min(limit(rng.limit))));
            while next < stop {
                let cp = reply.attachments.len();
                let mut pm = projected_msg(&mut reply, &rows[next], &sel)?;
                if pm.message.as_ref().is_some_and(|m| m.encoded_len() > HOST_MESSAGE_BYTES / 8) && let Some(msg) = pm.message.take() {
                    let enc = Packet::<_, Attachment>::new(msg).encode(c.options.encoding)?.message;
                    let media = if c.options.encoding == ENCODING_PROTOJSON { MEDIA_JSON } else { MEDIA_OPAQUE };
                    pm.message_body = Some(reply.attach(Attachment::Slab(Slab::new(media, enc.into_boxed_slice())))?);
                }
                out.messages.push(pm);
                out.next_cursor = next_cursor(key, next + 1 - start, end - start);
                reply.message.projection = Some(out);
                let ok_fit = fits(c.options.encoding, &reply.message, reply.message.encoded_len())?;
                out = reply.message.projection.take().unwrap_or_else(|| unreachable!("assembled projection"));
                if !ok_fit {
                    out.messages.pop(); reply.attachments.truncate(cp);
                    if out.messages.is_empty() { return Err(err(STATUS_RESOURCE_EXHAUSTED, "transcript message contains too many parts")); }
                    break;
                }
                next += 1;
            }
            out.next_cursor = next_cursor(key, next - start, end - start);
        }
        reply.message.projection = Some(out);
        Ok(reply)
    },
    read_extension_state(self, _c, r: h::ReadExtensionStateRequest) -> h::ReadExtensionStateResponse => {
        let proj = self.sessions.read_projection(parse(&r.message.session)?).await.he()?;
        let b = if r.message.bundle.is_empty() { &self.fences.bundle } else { &r.message.bundle };
        ok_with(|out| {
            out.message.revision = proj.last_seq;
            if let Some(v) = proj.extensions.get(b) { out.message.value = Some(json(out, &select_json(v.clone(), r.message.field_mask.as_ref())?)?); }
            Ok(())
        })
    },
    session_metadata(self, _c, r: w::SessionRef) -> h::SessionMetadataResponse => {
        let m = self.sessions.session_metadata(parse(&r.message.session)?).await.he()?;
        ok_with(|out| { out.message.metadata = m.map(|v| summary(out, v)).transpose()?; Ok(()) })
    },
    runtime_owner_id(self, _c, _r: w::Empty) -> h::RuntimeOwnerIdResponse => ok(h::RuntimeOwnerIdResponse { owner_run_id: self.status.runtime_owner_id().map(|i| i.as_uuid().to_string()) }),
    find_sessions_with_extension(self, _c, r: h::FindSessionsWithExtensionRequest) -> h::FindSessionsWithExtensionResponse => {
        let h::FindSessionsWithExtensionRequest { bundle, kind, page } = r.message;
        let mut ss = self.sessions.find_sessions_with_extension(&bundle, &kind).await.he()?;
        ss.sort_unstable();
        let (off, max, key) = cursor(page.as_ref(), &(&self.fences.bundle, &bundle, &kind))?;
        let total = ss.len();
        ok(h::FindSessionsWithExtensionResponse { sessions: ss.into_iter().skip(off).take(max).map(|i| i.to_string()).collect(), next_cursor: next_cursor(key, off.saturating_add(max), total) })
    },
    stage_extension_event(self, c, r: h::StageExtensionEventRequest) -> w::Empty => {
        let m = &r.message;
        let (stage, _active) = c.event_stager(m.staging_token)?;
        if m.bundle != self.fences.bundle { return Err(err(STATUS_PERMISSION_DENIED, "cannot stage a foreign extension event")); }
        let on_commit = m.receipt_id.map(|id| c.commit_receipt(id, m.staging_token)).transpose()?;
        stage(p::Event::Extension { session: parse(&m.target_session)?, bundle: m.bundle.clone(), kind: m.kind.clone(), payload: body(&r, &m.payload)? }, on_commit).he()?;
        Ok(Packet::default())
    },
    append_batch(self, c, r: h::AppendBatchRequest) -> h::AppendBatchResponse => {
        let m = &r.message;
        check_writes(m.expect.len().saturating_add(m.events.len()).saturating_add(m.acquire.len()).saturating_add(m.release.len()))?;
        let (mut grants, mut events, mut acquire, mut release) = (vec![], vec![], vec![], vec![]);
        let mut created = HashSet::new();
        for w in &m.events {
            let sess = parse(&w.session)?;
            let ev = decode_v3_event(&r, sess, required(w.event.clone(), "event")?)?;
            match (&ev, &w.capability) {
                (p::Event::Extension { bundle, .. }, Some(tok)) if bundle != &self.fences.bundle => grants.push((tok.token, ev.clone())),
                (p::Event::Extension { bundle, .. }, None) if bundle != &self.fences.bundle => return Err(err(STATUS_PERMISSION_DENIED, "foreign event requires a prepared capability")),
                (_, Some(_)) => return Err(invalid("unexpected prepared capability")),
                _ => {}
            }
            self.check_session_creation(&ev, &mut created).await?;
            events.push((sess, ev));
        }
        for e in &m.acquire { let cl = decode_claim(&r, e)?; self.fences.check_claim_req(&cl)?; acquire.push(cl); }
        for e in &m.release { let l = decode_lease(&r, e)?; self.fences.check_claim_lease(&l).await?; release.push(l); }
        precheck_append_batch_response(&events, &acquire, c.options.encoding)?;
        let batch = abi::AppendBatch { fence: self.fences.fence(m.fence.as_ref()).await?, expect: m.expect.iter().map(|e| Ok((parse(&e.session)?, p::EventSeq(e.seq)))).collect::<Result<_>>()?, events, acquire, release };
        self.consume_prepared(c, &grants)?;
        let res = self.commits.append_batch(batch).await.he()?;
        ok_with(|out| {
            for e in &res.envelopes { let w = bounded_envelope(out, e, c.options.encoding)?; out.message.envelopes.push(w); }
            for l in res.acquired { let w = encode_lease(out, l)?; out.message.acquired.push(w); }
            Ok(())
        })
    },
    project_changes(self, c, r: h::ProjectChangesRequest) -> h::ProjectChangesResponse => {
        let h::ProjectChangesRequest { project, since_millis, limit: req_lim, exclude_session, page } = r.message;
        let lim = if req_lim == 0 { 200 } else { req_lim.min(200) };
        let ch = self.sessions.project_changes(parse(&project)?, since_millis, lim as usize, exclude_session.as_deref().map(parse).transpose()?).await.he()?;
        let (off, max, key) = cursor(page.as_ref(), &(&self.fences.bundle, project, since_millis, lim, exclude_session))?;
        let total = ch.sessions.len().max(ch.files.len());
        let (mut ss, mut fs, mut reply) = (ch.sessions.into_iter().skip(off), ch.files.into_iter().skip(off), h::ProjectChangesResponse::default());
        for next in off..total.min(off.saturating_add(max)) {
            let (os, of) = (reply.sessions.len(), reply.files.len());
            if let Some(e) = ss.next() { reply.sessions.push(h::ProjectSessionChange { session: e.session.to_string(), updated_millis: e.updated_ms }); }
            if let Some(e) = fs.next() { reply.files.push(h::ProjectFileChange { path: e.path.into_bytes(), session: e.session.to_string(), changed_millis: e.changed_ms, created: e.created }); }
            reply.next_cursor = next_cursor(key, next + 1, total);
            if !fits(c.options.encoding, &reply, reply.encoded_len())? {
                if next == off { return Err(err(STATUS_RESOURCE_EXHAUSTED, "project change exceeds the message bound")); }
                reply.sessions.truncate(os); reply.files.truncate(of); reply.next_cursor = next_cursor(key, next, total);
                break;
            }
        }
        ok(reply)
    },
    allowed_workspace_roots(self, _c, _r: w::Empty) -> h::AllowedWorkspaceRootsResponse => ok(h::AllowedWorkspaceRootsResponse { roots: self.sessions.allowed_workspace_roots().await.he()?.iter().map(|p| path_bytes(p)).collect() }),
}}
