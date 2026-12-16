use std::{
    collections::HashMap,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::tool::{
    ToolError,
    handle::ArtifactPlane,
    post_write::{PostWriteNormalizer, PostWriteOutcome},
    rewrite::{CompactionEnd, RewriteCtx, Rewriter},
};
use crate::tool_loader::{
    Attachment, HostRpc, Incoming, PACKET_INLINE_TEXT_BUDGET, Payload, Reply, decode_v3_event,
    encode_v3_message_with_budget,
};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{
    Event, Message, MessageId, Part, PartId, Role, ToolPartState,
    context::ReasoningReplayPolicy,
    context_tokens::{TokenAccounting, TokenAccountingMode},
};
use hya_native_v3_wire::{
    dispatch::{
        bundle::{post_write, rewriter},
        host::rewrite_host,
    },
    ffi::*,
    rpc::{CallError, Packet},
    wire::{self as w, bundle as b, host as h},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::app::lock_unpoison as lock;
use crate::app::native_rpc::{Peer, box_async, offer_host_rpc, rpc_handler, scope_token};

struct ReverseCall {
    incoming: Incoming,
    request: Payload,
    reply: oneshot::Sender<Reply>,
}

#[derive(Default)]
pub(super) struct Scopes(Mutex<HashMap<u64, mpsc::Sender<ReverseCall>>>);

impl Scopes {
    pub(super) fn offer(self: &Arc<Self>, rpc: HostRpc) -> HostRpc {
        let scopes = Arc::clone(self);
        let iface = Some((
            "hya.native.v3.host.RewriteHost",
            rewrite_host::ID,
            rewrite_host::REVISION,
        ));
        offer_host_rpc(rpc, iface, rewrite_host::ID, true, move |call, packet| {
            let sender = lock(&scopes.0).get(&call.options.context_token).cloned();
            async move {
                let Some(sender) = sender else {
                    return Reply::new(STATUS_PERMISSION_DENIED, Vec::new());
                };
                let (reply, wait) = oneshot::channel();
                tokio::select! {
                    () = call.cancelled() => Reply::new(STATUS_CANCELLED, Vec::new()),
                    res = async {
                        sender.send(ReverseCall { incoming: call.clone(), request: packet, reply }).await.ok()?;
                        wait.await.ok()
                    } => res.unwrap_or_else(|| Reply::new(STATUS_CANCELLED, Vec::new())),
                }
            }
        })
    }
}

struct ScopeGuard<'a>(&'a Scopes, u64);
impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        lock(&self.0.0).remove(&self.1);
    }
}

pub(super) struct NativeRewriter {
    pub(super) peer: Peer,
    pub(super) handle: u64,
    pub(super) scopes: Arc<Scopes>,
}

impl Rewriter for NativeRewriter {
    box_async! { self;
        before_round(cx: RewriteCtx<'a>) -> Result<bool, ToolError> { self.run(cx, false).await }
        rewrite_now(cx: RewriteCtx<'a>) -> Result<bool, ToolError> { self.run(cx, true).await }
    }
}

impl NativeRewriter {
    async fn run(&self, cx: RewriteCtx<'_>, manual: bool) -> Result<bool, ToolError> {
        let token = scope_token();
        let (send, mut requests) = mpsc::channel(8);
        lock(&self.scopes.0).insert(token, send);
        let _scope = ScopeGuard(&self.scopes, token);
        let context = Some(b::RewriteContext {
            session: cx.session.to_string(),
            message_id: cx.message.to_string(),
            model: Some(crate::tool_loader::wire_model_ref(cx.model)),
            max_context: cx.window.map(|w| u64::from(w.max_context)),
            usage_reporting: cx.window.is_some_and(|w| w.usage_reporting),
            sends_tool_images: cx.window.is_some_and(|w| w.sends_tool_images),
            reasoning_replay: match cx.window.map(|w| w.reasoning_replay) {
                None => w::ReasoningReplay::Unspecified,
                Some(ReasoningReplayPolicy::None) => w::ReasoningReplay::None,
                Some(ReasoningReplayPolicy::ProviderData) => w::ReasoningReplay::ProviderData,
                Some(ReasoningReplayPolicy::SignedCurrentTurn) => {
                    w::ReasoningReplay::SignedCurrentTurn
                }
                Some(ReasoningReplayPolicy::ReasoningContent) => {
                    w::ReasoningReplay::ReasoningContent
                }
                Some(ReasoningReplayPolicy::GoogleThought) => w::ReasoningReplay::GoogleThought,
            } as i32,
            overhead_tokens: cx.overhead_tokens as u64,
            pressure_used: cx.pressure.map(|p| p.used),
            pressure_threshold: cx.pressure.map(|p| p.threshold),
            workdir: cx.workdir.as_os_str().as_bytes().to_vec(),
            token_accounting: match cx.token_accounting {
                TokenAccountingMode::Auto => b::TokenAccounting::Auto,
                TokenAccountingMode::Provider => b::TokenAccounting::Provider,
                TokenAccountingMode::Estimate => b::TokenAccounting::Estimate,
            } as i32,
            projection_revision: cx.projection.last_seq,
            rewrite_token: token,
        });
        let call = async {
            if manual {
                self.peer
                    .call_ctx(
                        rewriter::REWRITE_NOW,
                        b::RewriteNowRequest {
                            handle: self.handle,
                            context,
                        },
                        token,
                    )
                    .await
                    .map(|r| r.message.log_changed)
            } else {
                self.peer
                    .call_ctx(
                        rewriter::BEFORE_ROUND,
                        b::BeforeRoundRequest {
                            handle: self.handle,
                            context,
                        },
                        token,
                    )
                    .await
                    .map(|r| r.message.log_changed)
            }
        };
        tokio::pin!(call);
        let state = RewriteState {
            cx,
            token,
            bundle: self.peer.bundle(),
            manual,
            data: tokio::sync::Mutex::new(RewriteData::default()),
        };
        let claimed = loop {
            tokio::select! {
                biased;
                res = &mut call => break res.map_err(|e| ToolError::Other(e.to_string()))?,
                Some(rev) = requests.recv() => {
                    let o = rev.incoming.options;
                    let res = rewrite_host::dispatch(&state, &rev.incoming, rewrite_host::REVISION, o.method_id, o.encoding, rev.request).await;
                    let _ = rev.reply.send(Reply::from(res));
                }
            }
        };
        let data = state.data.into_inner();
        let changed = !data.events.is_empty();
        if claimed != changed || (changed && !data.completed) {
            return Err(ToolError::Other(
                "native rewrite did not complete its staged events".into(),
            ));
        }
        if changed {
            cx.log.append(cx.session, data.events).await?;
            if let (Some(h), Some(t)) = (cx.hooks, data.after_tokens) {
                drop(data.end);
                h.after(cx.session, t).await;
            }
        }
        Ok(changed)
    }
}

struct RewriteState<'a> {
    cx: RewriteCtx<'a>,
    token: u64,
    bundle: &'a str,
    manual: bool,
    data: tokio::sync::Mutex<RewriteData<'a>>,
}
#[derive(Default)]
struct RewriteData<'a> {
    end: Option<CompactionEnd<'a>>,
    messages: Option<Vec<Message>>,
    events: Vec<Event>,
    completed: bool,
    after_tokens: Option<usize>,
}

impl RewriteState<'_> {
    async fn messages<'a>(
        &self,
        data: &'a mut RewriteData<'_>,
    ) -> Result<&'a [Message], CallError> {
        if data.messages.is_none() {
            let msgs = self
                .cx
                .transcript
                .messages(self.cx.projection)
                .await
                .map_err(|e| CallError {
                    code: STATUS_INTERNAL,
                    message: e.to_string(),
                    detail: Vec::new(),
                })?;
            data.messages = Some(msgs);
        }
        Ok(data.messages.as_deref().unwrap_or_default())
    }
    fn check(&self, token: u64) -> Result<(), CallError> {
        if token != self.token {
            Err(STATUS_PERMISSION_DENIED.into())
        } else {
            Ok(())
        }
    }
    fn check_session(&self, s: &str) -> Result<(), CallError> {
        if s.parse::<hya_native_v3_wire::domain::SessionId>()
            .is_ok_and(|id| id == self.cx.session)
        {
            Ok(())
        } else {
            Err(STATUS_PERMISSION_DENIED.into())
        }
    }
}

impl rewrite_host::Handler<Incoming, Attachment> for RewriteState<'_> {
    rpc_handler! { self;
        measure(input: h::MeasureRequest) -> h::MeasureResponse {
            self.check(input.message.rewrite_token)?;
            let mut data = self.data.lock().await;
            let msgs = self.messages(&mut data).await?;
            let tokens = TokenAccounting::new(self.cx.token_accounting).with_tool_images(self.cx.window.is_some_and(|w| w.sends_tool_images));
            let messages = msgs.iter().map(|m| {
                let (role, parts) = match m {
                    Message::System { .. } => (w::MessageRole::System, &[][..]),
                    Message::User { parts, .. } => (w::MessageRole::User, parts.as_slice()),
                    Message::Assistant { parts, .. } => (w::MessageRole::Assistant, parts.as_slice()),
                };
                let sizes = parts.iter().map(|p| {
                    let (id, bytes, kind, tool) = match p {
                        Part::Text { id, text } => (id, text.len(), "text", None),
                        Part::Reasoning { id, text, .. } => (id, text.len(), "reasoning", None),
                        Part::Media { id, data, .. } => (id, data.len(), "media", None),
                        Part::Tool { id, name, state, .. } => (id, match state { ToolPartState::Completed { output, .. } => json_size(output)?, _ => 0 }, "tool", Some(name.to_string())),
                    };
                    Ok(h::RewritePartSize { part_id: id.to_string(), bytes: bytes as u64, kind: kind.into(), tool })
                }).collect::<Result<Vec<_>, CallError>>()?;
                Ok(h::RewriteMessageSize { message_id: m.id().to_string(), role: role as i32, tokens: tokens.estimate(std::slice::from_ref(m)) as u64, parts: sizes })
            }).collect::<Result<_, CallError>>()?;
            Ok(Packet::new(h::MeasureResponse { messages, projection_revision: self.cx.projection.last_seq }))
        }
        read_transcript(input: h::ReadTranscriptRequest) -> h::ReadTranscriptResponse {
            self.check_session(&input.message.session)?;
            let mut data = self.data.lock().await;
            let msgs = self.messages(&mut data).await?;
            let range = input.message.range.unwrap_or_default();
            if range.tail != 0 && (range.limit != 0 || range.before_message_id.is_some() || range.after_message_id.is_some()) { return Err(STATUS_INVALID_ARGUMENT.into()); }
            let page = input.message.page.unwrap_or_default();
            let start = if range.tail != 0 { msgs.len().saturating_sub(range.tail as usize) } else if let Some(a) = range.after_message_id { position(msgs, &a)? + 1 } else { 0 };
            let end = range.before_message_id.as_deref().map(|id| position(msgs, id)).transpose()?.unwrap_or(msgs.len());
            if start > end { return Err(STATUS_INVALID_ARGUMENT.into()); }
            let offset = if page.cursor.is_empty() { start } else {
                let b: [u8; 8] = page.cursor.try_into().map_err(|_| STATUS_INVALID_ARGUMENT)?;
                usize::try_from(u64::from_le_bytes(b)).map_err(|_| STATUS_INVALID_ARGUMENT)?
            };
            if !(start..=end).contains(&offset) { return Err(STATUS_INVALID_ARGUMENT.into()); }
            let limit = [page.limit, range.limit, 64].into_iter().filter(|l| *l != 0).min().unwrap_or(64);
            let stop = end.min(offset + limit as usize);
            let id_only = match input.message.field_mask.as_ref().map(|m| m.paths.as_slice()) {
                None | Some([]) => false,
                Some([p]) if p == "messages" => false,
                Some([p]) if p == "messages.message_id" => true,
                _ => return Err(STATUS_INVALID_ARGUMENT.into()),
            };
            let mut pkt = Packet::new(h::ReadTranscriptResponse {
                projection_revision: self.cx.projection.last_seq,
                next_cursor: if stop < end { (stop as u64).to_le_bytes().to_vec() } else { Vec::new() },
                ..Default::default()
            });
            let mut inline_budget = PACKET_INLINE_TEXT_BUDGET;
            for m in &msgs[offset..stop] {
                let msg = if id_only { w::Message { message_id: m.id().to_string(), ..Default::default() } } else { encode_v3_message_with_budget(&mut pkt, m, &mut inline_budget)? };
                pkt.message.messages.push(msg);
            }
            Ok(pkt)
        }
        spill(input: h::SpillRequest) -> h::SpillResponse {
            let req = input.message;
            self.check(req.rewrite_token)?;
            let mut data = self.data.lock().await;
            let msgs = self.messages(&mut data).await?;
            let part: PartId = req.part_id.parse().map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let (Message::Assistant { parts, .. } | Message::User { parts, .. }) = &msgs[position(msgs, &req.message_id)?] else { return Err(STATUS_NOT_FOUND.into()); };
            let (name, output) = parts.iter().find_map(|p| match p {
                Part::Tool { id, name, state: ToolPartState::Completed { output, .. }, .. } if *id == part => Some((name.to_string(), output)),
                _ => None,
            }).ok_or(STATUS_NOT_FOUND)?;
            let (body, mime) = match output {
                serde_json::Value::String(t) => (t.as_bytes().to_vec(), "text/plain"),
                v => (serde_json::to_vec(v).map_err(|_| STATUS_INTERNAL)?, "application/json"),
            };
            let store = ArtifactPlane.store(self.cx.workdir);
            let art = tokio::task::spawn_blocking(move || store.store(&name, mime, &body)).await.map_err(|_| STATUS_INTERNAL)?.map_err(|_| STATUS_INTERNAL)?;
            Ok(Packet::new(h::SpillResponse { uri: art.handle(), bytes: art.bytes }))
        }
        append(input: h::AppendRewriteRequest) -> w::Empty {
            self.check(input.message.rewrite_token)?;
            let mut data = self.data.lock().await;
            if data.completed || data.events.len().saturating_add(input.message.events.len()) > 256 { return Err(STATUS_FAILED_PRECONDITION.into()); }
            let mut events = Vec::with_capacity(input.message.events.len());
            for item in &input.message.events {
                let ev = decode_v3_event(&input, self.cx.session, item.clone())?;
                let ok = match &ev {
                    Event::Extension { bundle, .. } => bundle == self.bundle,
                    Event::ContextCompacted { .. } | Event::MessageStarted { role: Role::System, .. } => true,
                    Event::MessageFinished { message, role: Role::System, .. } | Event::TextStart { message, .. } | Event::TextDelta { message, .. }
                    | Event::TextReplace { message, .. } | Event::TextEnd { message, .. } => {
                        data.events.iter().chain(&events).any(|e| matches!(e, Event::MessageStarted { message: id, role: Role::System, .. } if id == message))
                    }
                    _ => false,
                };
                if !ok { return Err(STATUS_PERMISSION_DENIED.into()); }
                events.push(ev);
            }
            data.events.extend(events);
            Ok(Packet::default())
        }
        complete(input: h::CompleteRewriteRequest) -> w::Empty {
            self.check(input.message.rewrite_token)?;
            self.data.lock().await.completed = true;
            Ok(Packet::default())
        }
        compact_window(input: h::CompactRewriteRequest) -> h::CompactWindowResponse {
            self.check(input.message.rewrite_token)?;
            let mut pkt = Packet::new(h::CompactWindowResponse::default());
            if let Some(models) = self.cx.models {
                let mut data = self.data.lock().await;
                let msgs = self.messages(&mut data).await?;
                if let Some(mut m) = models.compact_window(self.cx.model, msgs).await.map_err(|e| CallError { code: STATUS_INTERNAL, message: e.to_string(), detail: Vec::new() })? {
                    if let Some(todos) = self.cx.projection.session.todos.as_deref().filter(|t| !t.is_empty()) {
                        m.push_str("\n\n");
                        m.push_str(&hya_native_v3_wire::domain::context::render_todos(todos));
                    }
                    pkt.message.marker_body = Some(pkt.attach(Attachment::Bytes { media: MEDIA_TEXT, data: m.into_bytes() })?);
                }
            }
            Ok(pkt)
        }
        before_compaction(input: h::BeforeCompactionRequest) -> w::Empty {
            self.check_session(&input.message.session)?;
            if let Some(h) = self.cx.hooks {
                let end = h.before(self.cx.session, input.message.tokens as usize, self.manual).await;
                self.data.lock().await.end = Some(end);
            }
            Ok(Packet::default())
        }
        after_compaction(input: h::AfterCompactionRequest) -> w::Empty {
            self.check_session(&input.message.session)?;
            self.data.lock().await.after_tokens = Some(input.message.summary_tokens as usize);
            Ok(Packet::default())
        }
    }
}

fn position(msgs: &[Message], id: &str) -> Result<usize, CallError> {
    let id: MessageId = id.parse().map_err(|_| STATUS_INVALID_ARGUMENT)?;
    msgs.iter()
        .position(|m| m.id() == id)
        .ok_or_else(|| STATUS_NOT_FOUND.into())
}

fn json_size(v: &serde_json::Value) -> Result<usize, CallError> {
    if let Some(t) = v.as_str() {
        return Ok(t.len());
    }
    struct Size(usize);
    impl std::io::Write for Size {
        fn write(&mut self, d: &[u8]) -> std::io::Result<usize> {
            self.0 += d.len();
            Ok(d.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut s = Size(0);
    serde_json::to_writer(&mut s, v).map_err(|_| STATUS_INTERNAL)?;
    Ok(s.0)
}

pub(super) struct Normalizer {
    pub(super) peer: Peer,
    pub(super) handle: u64,
}

impl PostWriteNormalizer for Normalizer {
    box_async! { self;
        normalize(workdir: &'a Path, path: &'a Path) -> PostWriteOutcome {
            let cancel = crate::tool::tool_host::post_write_cancel().unwrap_or_default();
            let timeout = crate::tool::deadline::current().map_or(Duration::from_secs(30), |r| r.remaining().min(Duration::from_secs(30)));
            let req = Packet::new(b::NormalizeRequest {
                handle: self.handle, reservation_token: scope_token(),
                workdir: workdir.as_os_str().as_bytes().to_vec(), path: path.as_os_str().as_bytes().to_vec(),
            });
            let peer = self.peer.clone();
            let guard = crate::tool::tool_host::CONTEXT.try_with(|m| (m.tasks.clone(), (m.reserve)(path))).ok();
            let run = async move {
                if cancel.is_cancelled() || timeout.is_zero() { return Err(crate::tool::host_runtime::HostError::Cancelled); }
                let op = CancellationToken::new();
                let call = peer.call(post_write::NORMALIZE, req, None, Some(&op));
                tokio::pin!(call);
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => { op.cancel(); call.await }
                    // The reply still counts: the bundle may have finished its write after the deadline.
                    () = tokio::time::sleep(timeout) => {
                        op.cancel();
                        call.await.map(|mut r| { r.message.warnings.push("post-write normalizer exceeded its deadline".into()); r })
                    }
                    res = &mut call => res,
                }
            };
            let res = match guard {
                Some((tasks, Some(resv))) => tasks.spawn(crate::tool::deadline::inherit(async move { let _r = resv; run.await })).await
                    .unwrap_or_else(|e| Err(crate::tool::host_runtime::HostError::Internal(e.to_string()))),
                Some((_, None)) => Err(crate::tool::host_runtime::HostError::PermissionDenied("post-write path is outside the live reservation".into())),
                None => run.await,
            };
            match res {
                Ok(r) => PostWriteOutcome { modified: r.message.modified, warnings: r.message.warnings },
                Err(e) => PostWriteOutcome { modified: false, warnings: vec![e.to_string()] },
            }
        }
    }
}
