//! Durable writes of the supervisor: each one reads the projections it
//! decides on, builds the events, and commits them with one `append_batch`
//! (with the fences it takes or gives up). A `Conflict` (a log moved
//! between the read and the write) decides again, up to [`MAX_CONFLICTS`]
//! times.

use std::sync::Arc;

use crate::runtime_types::{
    AppendBatch, BundleClaimLease, BundleClaimRequest, HostError, HostRuntime,
};
use hya_bus::{
    ActorClaim, Envelope, Event, EventSeq, FinishCause, FinishReason, MemberId, MessageId, PartId,
    PartProjection, Projection, Role, SessionId, ToolPartState,
};
use serde_json::json;

use crate::claims::FencedActorLease;
use crate::model::{
    AgentActivityChanged, AgentArchived, AgentRegistered, AgentRestarted, ArchiveReason, Fact,
    HandoffCommitted, MemberFinished, MemberProjection, MemberRunStatus, MemberStatusChanged,
    ReportOutcome, ResidentWorkFinished, ResidentWorkProjection, ResidentWorkStarted, RosterStatus,
    SubagentMode, SubagentReported, TeamState, scope,
};

/// Maximum total operations (`expect + events + acquire + release`) allowed in
/// a single atomic registration `append_batch` call (matches the host's
/// `MAX_BATCH_WRITES` budget). Checked before writing so oversized groups fail
/// atomically with zero persisted members.
pub const MAX_REGISTER_BATCH_OPS: usize = 2048;

/// Reason recorded when recovery aborts interrupted work.
pub const RECOVERY_REASON: &str = "aborted by resident recovery";

/// Decisions retried on a moved log before a write gives up: a busy team's
/// own registrations and activity move the root log.
pub const MAX_CONFLICTS: u32 = 16;

async fn retry_conflicts<T, F, Fut>(attempt: F) -> Result<T, HostError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T, HostError>>,
{
    let mut conflicts = 0;
    loop {
        match attempt().await {
            Err(HostError::Conflict(_)) if conflicts < MAX_CONFLICTS => conflicts += 1,
            result => return result,
        }
    }
}

/// Read `session`'s projection.
pub async fn projection(
    host: &dyn HostRuntime,
    session: SessionId,
) -> Result<Arc<Projection>, HostError> {
    host.session_store().read_projection(session).await
}

/// Read the folded team state of `root`.
///
/// Uses `read_extension_state` so the host's cached `Arc<Projection>` is
/// dropped before returning and never held across JSON decoding or concurrent
/// commits to `root`.
pub async fn team(host: &dyn HostRuntime, root: SessionId) -> Result<TeamState, HostError> {
    let value = host
        .session_store()
        .read_extension_state(root, crate::model::BUNDLE_ID)
        .await?;
    TeamState::from_extension(value.as_ref())
}

/// Read the folded team state of `root` together with its current `last_seq`.
pub async fn team_with_seq(
    host: &dyn HostRuntime,
    root: SessionId,
) -> Result<(TeamState, EventSeq), HostError> {
    let (value, seq) = host
        .session_store()
        .read_extension_state_with_seq(root, crate::model::BUNDLE_ID)
        .await?;
    Ok((TeamState::from_extension(value.as_ref())?, seq))
}

/// Commit `events` under `fence` in one batch.
pub async fn commit(
    host: &dyn HostRuntime,
    fence: Option<ActorClaim>,
    expect: Vec<(SessionId, EventSeq)>,
    events: Vec<(SessionId, Event)>,
) -> Result<Vec<Envelope>, HostError> {
    if events.is_empty() {
        return Ok(Vec::new());
    }
    host.session_store()
        .append_batch(AppendBatch {
            fence,
            expect,
            events,
            ..AppendBatch::default()
        })
        .await
        .map(|batch| batch.envelopes)
}

/// Commit one fact on `session`'s log.
pub async fn record(
    host: &dyn HostRuntime,
    fence: Option<ActorClaim>,
    session: SessionId,
    fact: Fact,
) -> Result<Vec<Envelope>, HostError> {
    commit(
        host,
        fence,
        Vec::new(),
        vec![(session, fact.into_event(session))],
    )
    .await
}

/// Record roster activity for `handle` on `root`.
pub async fn activity(
    host: &dyn HostRuntime,
    fence: Option<ActorClaim>,
    root: SessionId,
    handle: &str,
    status: RosterStatus,
    current_task: Option<String>,
) -> Result<(), HostError> {
    record(
        host,
        fence,
        root,
        Fact::AgentActivityChanged(AgentActivityChanged {
            handle: handle.to_owned(),
            status,
            current_task,
        }),
    )
    .await
    .map(drop)
}

fn last_seq(projection: &Projection) -> EventSeq {
    EventSeq(projection.last_seq)
}

fn text_message(session: SessionId, role: Role, text: String) -> (MessageId, Vec<Event>) {
    text_message_with(session, role, text, FinishReason::Stop, None)
}

fn text_message_with(
    session: SessionId,
    role: Role,
    text: String,
    finish: FinishReason,
    cause: Option<FinishCause>,
) -> (MessageId, Vec<Event>) {
    let message = MessageId::new();
    let part = PartId::new();
    (
        message,
        vec![
            Event::MessageStarted {
                session,
                message,
                role,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message,
                part,
            },
            Event::TextDelta {
                session,
                message,
                part,
                delta: text,
            },
            Event::TextEnd {
                session,
                message,
                part,
            },
            Event::MessageFinished {
                session,
                message,
                role,
                finish,
                tokens: None,
                cause,
            },
        ],
    )
}

/// The prompt a wake admits.
#[derive(Debug)]
pub enum WakePrompt {
    /// A new coalesced user message.
    Text(String),
    /// Resume an unanswered admitted prompt, appending new mail to it.
    Resume {
        /// The admitted prompt.
        message: MessageId,
        /// Text appended to it while it is still the log tail.
        append: String,
    },
}

/// Admit one wake: the prompt on the member's log plus the work marker
/// (members) or the inbox acknowledgement (the lead) and the busy activity
/// on the root log, then (`mark_running`) the member row on its parent log
/// turned `running` and the turn's `heartbeat`, in one batch. `None` when
/// the lead's own log holds a turn (a user's), or a turn read the lead's
/// mail past `cursor` (the cursor the wake was planned on) since: nothing
/// is written, the wake waits for that turn or is planned again.
#[allow(clippy::too_many_arguments)]
pub async fn begin_work(
    host: &dyn HostRuntime,
    claim: Option<ActorClaim>,
    root: SessionId,
    session: SessionId,
    handle: &str,
    (cursor, inbox_through): (u64, u64),
    prompt: &WakePrompt,
    current_task: &str,
    mark_running: bool,
    known_parent: Option<SessionId>,
    known_member: Option<MemberId>,
    heartbeat: Option<&Event>,
) -> Result<Option<MessageId>, HostError> {
    let attempt = || async {
        let mut events = Vec::new();
        let (expect, parent_hint, admitted, text) = match prompt {
            WakePrompt::Text(text) if claim.is_some() => {
                // Fenced resident turns run exclusively under the session's turn
                // lease and append a fresh user message without reading prior
                // transcript history, so no full `read_projection` is needed.
                (Vec::new(), known_parent, None, text.clone())
            }
            WakePrompt::Text(text) => {
                // Unfenced lead wake: check the root cursor and sequence via
                // lightweight extension-state read (no transcript messages).
                let (state, seq) = team_with_seq(host, session).await?;
                if state.cursor(handle) > cursor {
                    return Ok(None);
                }
                (vec![(session, seq)], known_parent, None, text.clone())
            }
            WakePrompt::Resume { message, append } => {
                let actor = projection(host, session).await?;
                let expect = vec![(session, last_seq(&actor))];
                if claim.is_none() && TeamState::of(&actor)?.cursor(handle) > cursor {
                    return Ok(None);
                }
                let parent_hint = known_parent.or(actor.session.parent);
                let tail = actor
                    .session
                    .messages
                    .iter()
                    .rev()
                    .find(|entry| entry.role != Role::Assistant || !entry.parts.is_empty());
                let (admitted, text) = if tail.is_some_and(|entry| entry.id == *message) {
                    if !append.is_empty() {
                        let (part, text) = tail
                            .and_then(|entry| {
                                entry.parts.iter().find_map(|part| match part {
                                    PartProjection::Text { id, text, .. } => Some((*id, text)),
                                    _ => None,
                                })
                            })
                            .ok_or_else(|| {
                                HostError::Internal("admitted resident prompt has no text".into())
                            })?;
                        events.push((
                            session,
                            Event::TextReplace {
                                session,
                                message: *message,
                                part,
                                text: format!("{text}\n\n{append}"),
                            },
                        ));
                    }
                    (Some(*message), String::new())
                } else {
                    if let Some(work) = team(host, root)
                        .await?
                        .roster
                        .get(handle)
                        .and_then(|entry| entry.resident_work)
                    {
                        events.push((
                            root,
                            Fact::ResidentWorkFinished(ResidentWorkFinished {
                                handle: handle.to_owned(),
                                epoch: work.epoch,
                                inbox_through: work.inbox_through,
                            })
                            .into_event(root),
                        ));
                    }
                    (None, append.clone())
                };
                // The commit would copy a projection still held here.
                drop(actor);
                (expect, parent_hint, admitted, text)
            }
        };
        let message = match admitted {
            Some(message) => message,
            None => {
                let (message, prompt) = text_message(session, Role::User, text);
                events.extend(prompt.into_iter().map(|event| (session, event)));
                message
            }
        };
        let marker = match claim {
            Some(claim) => Fact::ResidentWorkStarted(ResidentWorkStarted {
                actor_session: session,
                handle: handle.to_owned(),
                epoch: claim.epoch,
                inbox_through,
            })
            .into_event(root),
            None => Event::Extension {
                session: root,
                bundle: crate::model::BUNDLE_ID.to_owned(),
                kind: "mail_consumed".to_owned(),
                payload: json!({ "handle": handle, "through": inbox_through }),
            },
        };
        events.push((root, marker));
        events.push((
            root,
            Fact::AgentActivityChanged(AgentActivityChanged {
                handle: handle.to_owned(),
                status: RosterStatus::Busy,
                current_task: Some(current_task.to_owned()),
            })
            .into_event(root),
        ));
        if mark_running {
            if let (Some(parent), Some(member)) = (parent_hint, known_member) {
                events.push((
                    parent,
                    Fact::MemberStatusChanged(MemberStatusChanged {
                        member,
                        status: MemberRunStatus::Running,
                    })
                    .into_event(parent),
                ));
            } else {
                let parent = match parent_hint {
                    Some(parent) => Some(parent),
                    None => host
                        .session_store()
                        .session_metadata(session)
                        .await?
                        .and_then(|meta| meta.parent),
                };
                if let Some(parent) = parent {
                    events.extend(running(host, session, parent).await?);
                }
            }
        }
        events.extend(heartbeat.map(|event| (root, event.clone())));
        commit(host, claim, expect, events).await?;
        Ok(Some(message))
    };
    retry_conflicts(attempt).await
}

/// `session`'s member row on its `parent` log turned `running`, unless it
/// already is.
async fn running(
    host: &dyn HostRuntime,
    session: SessionId,
    parent: SessionId,
) -> Result<Option<(SessionId, Event)>, HostError> {
    let state = team(host, parent).await?;
    let row = state.members.iter().find(|row| row.child == Some(session));
    Ok(row
        .filter(|row| row.status != MemberRunStatus::Running)
        .map(|row| {
            (
                parent,
                Fact::MemberStatusChanged(MemberStatusChanged {
                    member: row.member,
                    status: MemberRunStatus::Running,
                })
                .into_event(parent),
            )
        }))
}

/// One member of a registration batch.
#[derive(Clone)]
pub struct Registration {
    /// The member's new session.
    pub session: SessionId,
    /// Its parent's handle.
    pub parent_handle: String,
    /// Its leaf handle.
    pub leaf: String,
    /// `SessionCreated` and `MemberSpawned` events built by the caller.
    pub events: Vec<(SessionId, Event)>,
    /// Agent recorded on the roster.
    pub agent: hya_bus::AgentName,
}

/// Directive mail a registration batch sends: `(handle, body)` from the
/// parent session `from`, decided by `hya/agent-channels`.
pub struct Directives {
    /// The parent session the members register under.
    pub from: SessionId,
    /// `(member handle, directive)`.
    pub mails: Vec<(String, String)>,
}

/// Commit a registration batch atomically in a single `append_batch` call:
/// the lead's roster row (once), then each member's session, member row, and
/// roster row, then the `directives` mail, with the members' `fences` taken.
/// Rejects the entire group before the first write if mail preparation fails
/// or the batch exceeds the single-transaction operation budget (or if an
/// older host enforces a tighter per-batch limit). Returns the leases of
/// `fences`, in order.
pub async fn register(
    host: &dyn HostRuntime,
    parent_claim: Option<ActorClaim>,
    root: SessionId,
    members: Vec<Registration>,
    directives: Option<Directives>,
    fences: Vec<BundleClaimRequest>,
) -> Result<Vec<BundleClaimLease>, HostError> {
    retry_conflicts(|| {
        register_once(
            host,
            parent_claim,
            root,
            &members,
            directives.as_ref(),
            &fences,
        )
    })
    .await
}

async fn register_once(
    host: &dyn HostRuntime,
    parent_claim: Option<ActorClaim>,
    root: SessionId,
    members: &[Registration],
    directives: Option<&Directives>,
    fences: &[BundleClaimRequest],
) -> Result<Vec<BundleClaimLease>, HostError> {
    let (root_team, root_seq) = team_with_seq(host, root).await?;
    let pending: Vec<serde_json::Value> = members
        .iter()
        .map(|member| {
            json!({
                "handle": scope::join_path(&member.parent_handle, &member.leaf),
                "session": member.session,
                "agent_type": member.agent,
                "mode": SubagentMode::Resident,
            })
        })
        .collect();
    let mut events = Vec::new();
    if !root_team.roster.contains_key(scope::ROOT_HANDLE) {
        let agent = host
            .session_store()
            .session_metadata(root)
            .await?
            .and_then(|meta| meta.agent)
            .ok_or_else(|| HostError::InvalidInput("registration root has no agent".into()))?;
        events.push((
            root,
            Fact::AgentRegistered(AgentRegistered {
                agent_session: root,
                handle: scope::ROOT_HANDLE.to_owned(),
                parent: None,
                agent_type: agent,
                mode: SubagentMode::Transient,
            })
            .into_event(root),
        ));
    }
    for member in members {
        events.extend(member.events.iter().cloned());
        events.push((
            root,
            Fact::AgentRegistered(AgentRegistered {
                agent_session: member.session,
                handle: member.leaf.clone(),
                parent: Some(member.parent_handle.clone()),
                agent_type: member.agent.clone(),
                mode: SubagentMode::Resident,
            })
            .into_event(root),
        ));
    }
    // Callers hold the supervisor's write lock; only the mail, decided on
    // the root's current state, needs it unchanged.
    let mut expect = Vec::new();
    let mut grants = Vec::new();
    if let Some(directives) = directives.filter(|directives| !directives.mails.is_empty()) {
        let mails = directives
            .mails
            .iter()
            .map(|(to, body)| crate::supervisor::mail::message(to, body))
            .collect();
        let prepared =
            crate::supervisor::mail::prepare(host, directives.from, pending, mails).await?;
        if prepared.expect != (root, root_seq) {
            return Err(HostError::Conflict(format!(
                "the root log of `{root}` moved while directives were decided"
            )));
        }
        events.extend(prepared.events.into_iter().map(|event| (root, event)));
        grants = prepared.grants;
        expect.push((root, root_seq));
    }
    let op_count = expect
        .len()
        .saturating_add(events.len())
        .saturating_add(fences.len());
    if op_count > MAX_REGISTER_BATCH_OPS {
        return Err(HostError::InvalidInput(format!(
            "registration batch requires {op_count} operations, exceeding the atomic limit of {MAX_REGISTER_BATCH_OPS}"
        )));
    }
    host.session_store()
        .append_batch(AppendBatch {
            fence: parent_claim,
            expect,
            events,
            prepared: grants,
            acquire: fences.to_vec(),
            release: Vec::new(),
        })
        .await
        .map(|batch| batch.acquired)
}

/// The mail that wakes a revived member: the `/send` body `from` sends.
pub struct WakeMail {
    /// The sending session.
    pub from: SessionId,
    /// Its `/send` body.
    pub body: serde_json::Value,
}

/// Revive an archived member under a fresh claim: roster row, restart
/// marker, the prior handoff as a context boundary on its log, and the
/// `mail` that wakes it, in one batch. Returns the member's inbox cursor and
/// the mail's `/send` reply.
pub async fn revive(
    host: &dyn HostRuntime,
    parent_claim: Option<ActorClaim>,
    root: SessionId,
    handle: &str,
    claim: ActorClaim,
    mail: Option<&WakeMail>,
) -> Result<(u64, Option<serde_json::Value>), HostError> {
    retry_conflicts(|| revive_once(host, parent_claim, root, handle, claim, mail)).await
}

async fn revive_once(
    host: &dyn HostRuntime,
    parent_claim: Option<ActorClaim>,
    root: SessionId,
    handle: &str,
    claim: ActorClaim,
    mail: Option<&WakeMail>,
) -> Result<(u64, Option<serde_json::Value>), HostError> {
    let root_projection = projection(host, root).await?;
    let root_seq = last_seq(&root_projection);
    let team = TeamState::of(&root_projection)?;
    // The commit would copy a projection still held here.
    drop(root_projection);
    let archived = team
        .archived
        .get(handle)
        .filter(|entry| entry.session == claim.actor_id)
        .ok_or_else(|| HostError::InvalidInput(format!("`{handle}` is not archived")))?;
    let handoff = TeamState::of(&*projection(host, claim.actor_id).await?)?
        .handoff
        .ok_or_else(|| HostError::Internal("archived resident has no handoff".into()))?;
    let boundary = format!(
        "{}\nPRIOR HANDOFF (generation {})\n{}",
        hya_bus::context::COMPACT_CONTEXT_MARKER,
        handoff.generation,
        handoff.doc
    );
    let parent = scope::parent_path(handle).unwrap_or(scope::ROOT_HANDLE);
    let mut events = vec![
        (
            root,
            Fact::AgentRegistered(AgentRegistered {
                agent_session: claim.actor_id,
                handle: scope::leaf(handle).to_owned(),
                parent: Some(parent.to_owned()),
                agent_type: archived.agent_type.clone(),
                mode: SubagentMode::Resident,
            })
            .into_event(root),
        ),
        (
            root,
            Fact::AgentRestarted(AgentRestarted {
                handle: handle.to_owned(),
                child: claim.actor_id,
                epoch: claim.epoch,
            })
            .into_event(root),
        ),
    ];
    let (_, message) = text_message(claim.actor_id, Role::System, boundary);
    events.extend(message.into_iter().map(|event| (claim.actor_id, event)));
    let cursor = team.inbox_len(handle);
    let mut expect = Vec::new();
    let mut sent = None;
    let mut grants = Vec::new();
    // The wake mail is decided with the member back on the roster, on the
    // root state read above.
    if let Some(mail) = mail {
        let pending = json!({
            "handle": handle,
            "session": claim.actor_id,
            "agent_type": archived.agent_type,
            "mode": SubagentMode::Resident,
        });
        let prepared = crate::supervisor::mail::prepare(
            host,
            mail.from,
            vec![pending],
            vec![mail.body.clone()],
        )
        .await?;
        if prepared.expect != (root, root_seq) {
            return Err(HostError::Conflict(format!(
                "the root log of `{root}` moved while `{handle}`'s wake mail was decided"
            )));
        }
        events.extend(prepared.events.into_iter().map(|event| (root, event)));
        expect.push((root, root_seq));
        grants = prepared.grants;
        sent = prepared.replies.into_iter().next();
    }
    host.session_store()
        .append_batch(AppendBatch {
            fence: parent_claim,
            expect,
            events,
            prepared: grants,
            ..Default::default()
        })
        .await?;
    Ok((cursor, sent))
}

/// Close every open assistant turn and running tool on `session`'s log.
fn open_turn_events(session: SessionId, projection: &Projection, reason: &str) -> Vec<Event> {
    let mut events = Vec::new();
    for message in &projection.session.messages {
        if message.role != Role::Assistant || message.finish.is_some() {
            continue;
        }
        for part in &message.parts {
            if let PartProjection::Tool {
                id,
                call,
                state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                ..
            } = part
            {
                events.push(Event::ToolError {
                    session,
                    message: message.id,
                    part: *id,
                    call: *call,
                    message_text: reason.to_owned(),
                    value: Some(json!({ "code": "STALE_ACTOR_CLAIM" })),
                    authorization: None,
                });
            }
        }
        events.push(Event::MessageFinished {
            session,
            message: message.id,
            role: Role::Assistant,
            finish: FinishReason::Cancelled,
            tokens: None,
            cause: None,
        });
    }
    events
}

/// Terminal effects on an ending member's own log: its open member rows
/// (spawned by a turn that is still open) and its open turns.
fn own_terminal_events(
    actor: SessionId,
    projection: &Projection,
    reason: &str,
) -> Result<Vec<Event>, HostError> {
    let open_calls: Vec<_> = projection
        .session
        .messages
        .iter()
        .filter(|message| message.role == Role::Assistant && message.finish.is_none())
        .flat_map(|message| message.parts.iter())
        .filter_map(|part| match part {
            PartProjection::Tool {
                call,
                state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                ..
            } => Some(*call),
            _ => None,
        })
        .collect();
    let mut events: Vec<Event> = TeamState::of(projection)?
        .members
        .iter()
        .filter(|member| {
            matches!(
                member.status,
                MemberRunStatus::Spawning | MemberRunStatus::Running
            ) && member
                .tool_call
                .is_none_or(|call| open_calls.contains(&call))
        })
        .map(|member| {
            Fact::MemberFinished(MemberFinished {
                member: member.member,
                status: MemberRunStatus::Cancelled,
                summary: reason.to_owned(),
                child: member.child,
            })
            .into_event(actor)
        })
        .collect();
    events.extend(open_turn_events(actor, projection, reason));
    Ok(events)
}

/// Prepared terminal transition of one member.
#[derive(Clone, Debug)]
pub struct Archive {
    /// Member session.
    pub actor: SessionId,
    /// Handoff generation this archive commits.
    pub generation: u32,
    /// Handoff document.
    pub doc: String,
    /// Whether the handoff is the deterministic fallback.
    pub degraded: bool,
    /// Archive classification.
    pub reason: ArchiveReason,
    /// Terminal note on the member row and roster.
    pub note: String,
    /// Status of the parent member row.
    pub member_status: MemberRunStatus,
    /// Outcome and report delivered to the parent.
    pub report: Option<(ReportOutcome, String)>,
    /// Also mail the report to the parent (`hya/agent-channels` is loaded),
    /// in the archive's batch.
    pub report_mail: bool,
    /// Re-check the report gate (unread mail, live children).
    pub check_gate: bool,
    /// Cursor and work observed before preparing the handoff.
    pub expected_work: Option<(u64, Option<ResidentWorkProjection>)>,
    /// Serving model and usage of the handoff's model call.
    pub usage: Option<(hya_bus::ModelRef, hya_bus::TokenUsage)>,
}

/// Result of [`finalize`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finalized {
    /// Archived; the parent row and roster are terminal.
    Committed {
        /// The report delivered to the parent, if any.
        report: Option<(ReportOutcome, String)>,
    },
    /// Already archived under this claim.
    AlreadyArchived,
    /// The report gate refused; the episode stays live. The text is the
    /// notice the member must receive.
    Refused(String),
}

/// Whether the gate refuses the report of `handle`: unread mail or a live child.
#[must_use]
pub fn gate_refusal(team: &TeamState, handle: &str) -> Option<String> {
    let entry = team.roster.get(handle)?;
    let unread: Vec<_> = team.unread(handle, entry.read_through()).collect();
    if !unread.is_empty() {
        let channels: std::collections::BTreeSet<_> = unread
            .iter()
            .map(|mail| match mail.channel() {
                Some(channel) => format!("#{channel}"),
                None => format!("your inbox (`{handle}`)"),
            })
            .collect();
        return Some(format!(
            "{} unread mail on {}",
            unread.len(),
            channels.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    team.roster
        .keys()
        .find(|path| scope::parent_path(path) == Some(handle))
        .map(|child| format!("live subagent `{child}`; answer or archive it first"))
}

/// Archive `handle` under `lease`: terminal rows, handoff, report, and the
/// archive marker in one batch that also releases `lease`. On
/// [`Finalized::AlreadyArchived`] or [`Finalized::Refused`] nothing is
/// written and `lease` stays held.
pub async fn finalize(
    host: &dyn HostRuntime,
    lease: &FencedActorLease,
    root: SessionId,
    handle: &str,
    archive: Archive,
) -> Result<Finalized, HostError> {
    let claim = lease.claim;
    let attempt = || {
        let archive = archive.clone();
        async move {
            let root_projection = projection(host, root).await?;
            let root_seq = last_seq(&root_projection);
            let team = TeamState::of(&root_projection)?;
            // Commits below would copy a projection still held here.
            drop(root_projection);
            let Some(entry) = team.roster.get(handle) else {
                if team
                    .archived
                    .get(handle)
                    .is_some_and(|entry| entry.session == claim.actor_id)
                {
                    return Ok(Finalized::AlreadyArchived);
                }
                return Err(HostError::InvalidInput(format!(
                    "resident `{handle}` is not registered"
                )));
            };
            if entry.session != claim.actor_id || !entry.mode.is_resident() {
                return Err(HostError::InvalidInput(format!(
                    "resident `{handle}` does not match its claim"
                )));
            }
            let actor = projection(host, claim.actor_id).await?;
            let generation = TeamState::of(&actor)?
                .handoff
                .map_or(1, |handoff| handoff.generation.saturating_add(1));
            let mut refusal = (archive
                .expected_work
                .is_some_and(|work| work != (entry.resident_cursor, entry.resident_work))
                || archive.generation != generation)
                .then(|| "your episode changed during handoff".to_owned());
            if archive.check_gate && refusal.is_none() {
                refusal = gate_refusal(&team, handle);
            }
            if let Some(reason) = refusal {
                if !archive.check_gate {
                    return Err(HostError::InvalidInput(reason));
                }
                return Ok(Finalized::Refused(format!(
                    "Your report was not accepted: {reason}. Read and answer it, then call report again."
                )));
            }
            let parent_handle = scope::parent_path(handle).unwrap_or(scope::ROOT_HANDLE);
            let parent = team
                .roster
                .get(parent_handle)
                .map_or(root, |entry| entry.session);
            // The report mail is decided on the root state the gate read and
            // commits with the archive: a refused or failed archive delivers
            // nothing.
            let (mail, grants) = match (&archive.report, archive.report_mail) {
                (Some((_, text)), true) => {
                    let prepared = crate::supervisor::mail::prepare(
                        host,
                        claim.actor_id,
                        Vec::new(),
                        vec![crate::supervisor::mail::message(parent_handle, text)],
                    )
                    .await?;
                    if prepared.expect != (root, root_seq) {
                        return Err(HostError::Conflict(format!(
                            "the root log of `{root}` moved while `{handle}`'s report mail was decided"
                        )));
                    }
                    (prepared.events, prepared.grants)
                }
                _ => (Vec::new(), Vec::new()),
            };
            // The lead's member rows are on the root state the gate read.
            let parent_rows = if parent == root {
                team.members
            } else {
                TeamState::of(&*projection(host, parent).await?)?.members
            };
            let rows: Vec<MemberProjection> = Arc::unwrap_or_clone(parent_rows)
                .into_iter()
                .filter(|row| row.child == Some(claim.actor_id))
                .collect();
            let note = archive.note.as_str();
            let mut events: Vec<(SessionId, Event)> =
                own_terminal_events(claim.actor_id, &actor, note)?
                    .into_iter()
                    .map(|event| (claim.actor_id, event))
                    .collect();
            drop(actor);
            match &archive.report {
                Some((outcome, report)) => {
                    let row = rows.last().ok_or_else(|| {
                        HostError::Internal("reporting member row missing on parent".into())
                    })?;
                    events.push((
                        parent,
                        Fact::SubagentReported(SubagentReported {
                            member: row.member,
                            child: claim.actor_id,
                            handle: handle.to_owned(),
                            outcome: *outcome,
                            report: report.clone(),
                        })
                        .into_event(parent),
                    ));
                    events.extend(mail.iter().cloned().map(|event| (root, event)));
                }
                None => events.extend(rows.iter().map(|row| {
                    (
                        parent,
                        Fact::MemberFinished(MemberFinished {
                            member: row.member,
                            status: archive.member_status,
                            summary: note.to_owned(),
                            child: Some(claim.actor_id),
                        })
                        .into_event(parent),
                    )
                })),
            }
            events.push((
                root,
                Fact::AgentActivityChanged(AgentActivityChanged {
                    handle: handle.to_owned(),
                    status: if archive.member_status == MemberRunStatus::Done {
                        RosterStatus::Done
                    } else {
                        RosterStatus::Failed
                    },
                    current_task: Some(note.to_owned()),
                })
                .into_event(root),
            ));
            if let Some((model, tokens)) = &archive.usage {
                events.push((
                    claim.actor_id,
                    Event::UsageRecorded {
                        session: claim.actor_id,
                        message: None,
                        step: None,
                        model: model.clone(),
                        purpose: hya_bus::UsagePurpose::Compaction,
                        tokens: *tokens,
                        cost: None,
                    },
                ));
            }
            events.push((
                claim.actor_id,
                Fact::HandoffCommitted(HandoffCommitted {
                    handle: handle.to_owned(),
                    generation: archive.generation,
                    doc: archive.doc.clone(),
                    degraded: archive.degraded,
                })
                .into_event(claim.actor_id),
            ));
            events.push((
                root,
                Fact::AgentArchived(AgentArchived {
                    handle: handle.to_owned(),
                    child: claim.actor_id,
                    reason: archive.reason,
                })
                .into_event(root),
            ));
            host.session_store()
                .append_batch(AppendBatch {
                    fence: Some(claim),
                    // The report gate and the report mail decided on this
                    // root state; forced endings decide on nothing another
                    // writer can change.
                    expect: if archive.check_gate || !mail.is_empty() {
                        vec![(root, root_seq)]
                    } else {
                        Vec::new()
                    },
                    events,
                    prepared: grants,
                    acquire: Vec::new(),
                    release: vec![lease.lease.clone()],
                })
                .await?;
            Ok(Finalized::Committed {
                report: archive.report,
            })
        }
    };
    retry_conflicts(attempt).await
}

/// What recovery found for one member.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Recovered {
    /// Nothing owed.
    Idle,
    /// Unread mail is queued.
    Queued,
    /// A wake was interrupted; `queued_after` when more mail arrived after it.
    Aborted {
        /// More mail past the aborted wake.
        queued_after: bool,
    },
}

/// Terminalize work a previous process left running on `handle`.
pub async fn recover_member(
    host: &dyn HostRuntime,
    claim: ActorClaim,
    previous_epoch: hya_bus::ActorEpoch,
    root: SessionId,
    handle: &str,
) -> Result<Recovered, HostError> {
    let root_projection = projection(host, root).await?;
    let team = TeamState::of(&root_projection)?;
    let entry = team
        .roster
        .get(handle)
        .filter(|entry| entry.session == claim.actor_id && entry.mode.is_resident())
        .ok_or_else(|| HostError::Internal("resident recovery roster mismatch".into()))?;
    let Some(work) = entry.resident_work else {
        return Ok(
            if team.unread(handle, entry.resident_cursor).next().is_some() {
                Recovered::Queued
            } else {
                Recovered::Idle
            },
        );
    };
    if work.epoch > previous_epoch {
        return Err(HostError::Internal(
            "resident recovery work epoch mismatch".into(),
        ));
    }
    if entry.status == RosterStatus::Idle {
        return Ok(Recovered::Queued);
    }
    let actor = projection(host, claim.actor_id).await?;
    let mut events: Vec<(SessionId, Event)> =
        own_terminal_events(claim.actor_id, &actor, RECOVERY_REASON)?
            .into_iter()
            .map(|event| (claim.actor_id, event))
            .collect();
    let tail = actor.session.messages.iter().rev().find(|message| {
        message.parts.iter().any(|part| match part {
            PartProjection::Text { text, .. } => !text.is_empty(),
            PartProjection::Reasoning { .. } => false,
            PartProjection::Tool { .. } => true,
        })
    });
    if tail.is_some_and(|message| message.role == Role::User) {
        let (_, interrupted) = text_message_with(
            claim.actor_id,
            Role::Assistant,
            "Interrupted before this work completed.".into(),
            FinishReason::Cancelled,
            Some(FinishCause::Interrupted),
        );
        events.extend(interrupted.into_iter().map(|event| (claim.actor_id, event)));
    }
    events.push((
        root,
        Fact::AgentActivityChanged(AgentActivityChanged {
            handle: handle.to_owned(),
            status: RosterStatus::Failed,
            current_task: Some(RECOVERY_REASON.to_owned()),
        })
        .into_event(root),
    ));
    events.push((
        root,
        Fact::ResidentWorkFinished(ResidentWorkFinished {
            handle: handle.to_owned(),
            epoch: work.epoch,
            inbox_through: work.inbox_through,
        })
        .into_event(root),
    ));
    commit(host, Some(claim), Vec::new(), events).await?;
    Ok(Recovered::Aborted {
        queued_after: team.unread(handle, work.inbox_through).next().is_some(),
    })
}
