//! `wait` (0.41.0): block the caller until its subagents finish (report or
//! archive, never merely idle), or — when `hya/agent-channels` is loaded —
//! until mail for the caller arrives, bounded by a timeout.
//!
//! Each call is measured against a baseline taken when it starts: finishes
//! count only when they happen during the call (a revived member's handoff
//! generation tells a fresh finish from the one before), mail is new only
//! past the caller's durable cursor, a stall is reported once per stopped
//! turn, and a user-stopped member is neither a finish nor a stall.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crate::runtime_types::{HostError, HostRuntime};
use hya_bus::{ActorClaim, Event, MessageId, SessionId, ToolCallId};

use super::ending::resolve_member;
use super::{Supervisor, handle_in, lineage, lock};
use crate::model::{
    ArchiveReason, BUNDLE_ID, CHANNELS_BUNDLE_ID, ChannelKind, Fact, MailFact, MemberProjection,
    MemberRunStatus, RosterStatus, TeamState, scope,
};
use crate::store;
use crate::wait::{
    WaitMail, WaitMember, WaitMemberState, WaitMode, WaitOutcome, WaitSpec, WaitWake,
};

/// Backstop re-evaluation interval when no bus event arrives.
const RECHECK: Duration = Duration::from_secs(5);
/// Bound on mail bodies in the outcome.
const PREVIEW_CHARS: usize = 600;

/// The inbox acknowledgement a `wait` result commits with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitAck {
    /// Team root whose log records it.
    pub root: SessionId,
    /// The caller's handle.
    pub handle: String,
    /// Inbox position delivered through.
    pub through: u64,
    /// The team's work counter before the inbox was read.
    pub mark: u64,
    /// Whether mail from others was consumed.
    pub incoming: bool,
}

struct Target {
    handle: String,
    session: SessionId,
    done_at_start: bool,
    generation: u32,
}

#[derive(Default)]
struct Standing {
    finished: Vec<WaitMember>,
    already: Vec<WaitMember>,
    running: Vec<WaitMember>,
    stalled: Vec<(ActorClaim, Option<MessageId>)>,
    reports: Vec<(String, String)>,
}

fn terminal(status: RosterStatus) -> bool {
    matches!(status, RosterStatus::Done | RosterStatus::Failed)
}

async fn generation(
    host: &dyn HostRuntime,
    live_team: Option<&super::team::Team>,
    session: SessionId,
    reloaded_behind: &mut bool,
) -> Result<u32, HostError> {
    if let Some(live) = live_team
        && let Some(handoff_gen) = live.lock().mirror.clean_handoff_gen(session)
    {
        return Ok(handoff_gen);
    }
    let read_epoch = live_team.map(|live| live.lock().mirror.dirty_epoch);
    let (fresh, seq) = store::team_with_seq(host, session).await?;
    let state = if let Some(live) = live_team {
        let (synced, dirty) = live.lock().mirror.sync_member_from_store(
            session,
            fresh,
            seq.0,
            read_epoch.unwrap_or_default(),
        );
        *reloaded_behind |= dirty;
        synced
    } else {
        fresh
    };
    Ok(state.handoff.map_or(0, |handoff| handoff.generation))
}

fn wait_targets(
    team: &TeamState,
    root: SessionId,
    caller: &str,
    requested: &[String],
) -> Result<Vec<(String, SessionId)>, HostError> {
    if requested.is_empty() {
        return Ok(team
            .roster
            .iter()
            .filter(|(path, _)| scope::parent_path(path) == Some(caller))
            .map(|(path, entry)| (path.clone(), entry.session))
            .collect());
    }
    let mut targets: Vec<(String, SessionId)> = Vec::new();
    let mut seen: HashSet<SessionId> = HashSet::with_capacity(requested.len());
    for raw in requested {
        let (handle, session, _) = resolve_member(team, root, caller, raw)?;
        if session == root || handle == scope::ROOT_HANDLE {
            return Err(HostError::InvalidInput(
                "`main` is the team lead; wait on your subagents, not on the lead".into(),
            ));
        }
        if !scope::is_below(&handle, caller) {
            return Err(HostError::InvalidInput(format!(
                "`{handle}` is not one of your subagents; you can only wait on agents you spawned (or their subagents)"
            )));
        }
        if seen.insert(session) {
            targets.push((handle, session));
        }
    }
    Ok(targets)
}

pub(crate) fn is_wait_relevant(bundle: &str, kind: &str) -> bool {
    if bundle == BUNDLE_ID {
        matches!(
            kind,
            "agent_activity_changed"
                | "agent_archived"
                | "agent_restarted"
                | "agent_registered"
                | "resident_work_started"
                | "resident_work_finished"
                | "subagent_reported"
                | "member_finished"
                | "mail_consumed"
        )
    } else if bundle == CHANNELS_BUNDLE_ID {
        matches!(kind, "mail_sent" | "mail_consumed")
    } else {
        false
    }
}

pub(crate) fn is_member_wait_relevant(bundle: &str, kind: &str) -> bool {
    bundle == BUNDLE_ID
        && matches!(
            kind,
            "handoff_committed" | "subagent_reported" | "member_finished" | "member_status_changed"
        )
}

fn relevant(event: &Event, root: SessionId, caller: SessionId) -> bool {
    let lifecycle = match Fact::from_event(event) {
        Some((_, fact)) => matches!(
            fact,
            Fact::AgentActivityChanged(_)
                | Fact::AgentArchived(_)
                | Fact::AgentRestarted(_)
                | Fact::AgentRegistered(_)
                | Fact::ResidentWorkStarted(_)
                | Fact::ResidentWorkFinished(_)
                | Fact::SubagentReported(_)
                | Fact::MemberFinished(_)
        ),
        None => matches!(
            MailFact::from_event(event),
            Some((_, MailFact::Sent(_) | MailFact::Consumed { .. }))
        ),
    };
    lifecycle
        && event
            .session()
            .is_some_and(|session| session == root || session == caller)
}

fn preview(text: &str) -> String {
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

impl Supervisor {
    /// Whether `session` is committing its archive (report or ending pending).
    fn member_archiving(&self, root: SessionId, session: SessionId) -> bool {
        self.team_with_member(session)
            .filter(|team| team.root == root)
            .is_some_and(|team| {
                team.lock()
                    .slots
                    .get(&session)
                    .is_some_and(|slot| slot.ending.is_some() || slot.report.is_some())
            })
    }

    /// Run one `wait` for `caller`; with `wake_on_mail` the returned mail is
    /// acknowledged by the returned [`WaitAck`], which the caller commits
    /// with the tool result.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] for an unknown, lead, or foreign target.
    pub async fn wait_for_members(
        &self,
        caller: SessionId,
        spec: WaitSpec,
    ) -> Result<(WaitOutcome, Option<WaitAck>), HostError> {
        let started = Instant::now();
        let host = self.host()?;
        let (root, _) = lineage(host.as_ref(), caller).await?;
        let mut live_team = self.team(root);
        let mut fallback_bus = if live_team.is_none() {
            Some(host.event_bus().subscribe().await?)
        } else {
            None
        };
        let initial_epoch = live_team
            .as_ref()
            .map(|live| live.lock().mirror.dirty_epoch);
        let (initial_team, initial_seq) = store::team_with_seq(host.as_ref(), root).await?;
        if let Some(live) = &live_team {
            live.lock().mirror.sync_from_store(
                initial_team.clone(),
                initial_seq.0,
                initial_epoch.unwrap_or_default(),
            );
        }
        let caller_path = handle_in(&initial_team, root, caller)?;
        let mut targets = Vec::new();
        let mut initial_behind = false;
        for (handle, session) in wait_targets(&initial_team, root, &caller_path, &spec.targets)? {
            let done_at_start = initial_team
                .roster
                .get(&handle)
                .filter(|entry| entry.session == session)
                .is_none_or(|entry| terminal(entry.status));
            // Only targets already terminal at start ever compare handoff
            // generation (to detect a post-revival finish); live targets skip
            // all upfront projection reads.
            let handoff_gen = if done_at_start {
                generation(
                    host.as_ref(),
                    live_team.as_deref(),
                    session,
                    &mut initial_behind,
                )
                .await?
            } else {
                0
            };
            targets.push(Target {
                handle,
                session,
                done_at_start,
                generation: handoff_gen,
            });
        }
        let cursor = initial_team.cursor(&caller_path).max(
            initial_team
                .roster
                .get(&caller_path)
                .map_or(0, crate::model::RosterEntry::read_through),
        );
        let mail_only = targets.is_empty() && spec.wake_on_mail && caller != root;
        let timeout = spec.timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut first_eval = Some(initial_team);
        loop {
            let mark = self.mail_mark(caller);
            if live_team
                .as_ref()
                .is_none_or(|live| !self.is_live_team(live))
            {
                live_team = self.team(root);
                if live_team.is_none() && fallback_bus.is_none() {
                    fallback_bus = Some(host.event_bus().subscribe().await?);
                }
            }
            let notify_arc = live_team.as_ref().map(|live| Arc::clone(&live.wait_notify));
            let notified = notify_arc.as_ref().map(|notify| notify.notified());
            tokio::pin!(notified);
            if let Some(fut) = notified.as_mut().as_pin_mut() {
                let _ = fut.enable();
            }

            let mut reloaded_behind = false;
            let team = if let Some(initial) = first_eval.take() {
                initial
            } else if let Some(live) = &live_team {
                let cached = {
                    let state = live.lock();
                    if !state.mirror.dirty {
                        Ok(state.mirror.root_state.clone())
                    } else {
                        Err(state.mirror.dirty_epoch)
                    }
                };
                match cached {
                    Ok(hit) => hit,
                    Err(read_epoch) => {
                        let (fresh, seq) = store::team_with_seq(host.as_ref(), root).await?;
                        let mut state = live.lock();
                        state.mirror.sync_from_store(fresh, seq.0, read_epoch);
                        reloaded_behind = state.mirror.dirty;
                        state.mirror.root_state.clone()
                    }
                }
            } else {
                let (fresh, _) = store::team_with_seq(host.as_ref(), root).await?;
                fresh
            };

            let standing = self
                .evaluate(
                    host.as_ref(),
                    live_team.as_deref(),
                    root,
                    &team,
                    &caller_path,
                    &targets,
                    &mut reloaded_behind,
                )
                .await?;
            let (mut mail, mail_positions, mut through) = self.scan_inbox(
                root,
                &team,
                &caller_path,
                cursor,
                &standing,
                spec.wake_on_mail,
            );
            let only_stopped = standing
                .running
                .iter()
                .all(|member| member.state == WaitMemberState::StoppedByUser);
            let members_done = match spec.mode {
                WaitMode::Any => !standing.finished.is_empty(),
                WaitMode::All => !standing.finished.is_empty() && only_stopped,
            };
            let new_stall = standing
                .stalled
                .iter()
                .any(|(member, last)| !self.wait_stall_reported(caller, *member, *last));
            let nothing_left = standing.finished.is_empty() && only_stopped;
            let woke_by = if members_done {
                Some(WaitWake::Members)
            } else if !mail.is_empty() {
                Some(WaitWake::Mail)
            } else if new_stall {
                Some(WaitWake::Stalled)
            } else if nothing_left && !mail_only {
                Some(WaitWake::NothingToWaitFor)
            } else if tokio::time::Instant::now() >= deadline {
                Some(WaitWake::Timeout)
            } else {
                None
            };
            if let Some(woke_by) = woke_by {
                let mut outcome = WaitOutcome {
                    woke_by,
                    finished: standing.finished,
                    already_finished: standing.already,
                    running: standing.running,
                    mail: std::mem::take(&mut mail),
                    more_mail: false,
                    waited_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                };
                if !outcome.direct_mail_all_shown() {
                    outcome.more_mail = true;
                    let all = std::mem::take(&mut outcome.mail);
                    let mut fits = 1;
                    let mut overflow = all.len();
                    while fits + 1 < overflow {
                        let mid = fits + (overflow - fits) / 2;
                        outcome.mail.clear();
                        outcome.mail.extend_from_slice(&all[..mid]);
                        if outcome.direct_mail_all_shown() {
                            fits = mid;
                        } else {
                            overflow = mid;
                        }
                    }
                    outcome.mail = all;
                    outcome.mail.truncate(fits);
                    through = mail_positions[fits];
                }
                let ack = (through > cursor).then(|| WaitAck {
                    root,
                    handle: caller_path.clone(),
                    through,
                    mark: mark.unwrap_or_default(),
                    incoming: mark.is_some()
                        && team.inboxes.get(&caller_path).is_some_and(|inbox| {
                            inbox
                                .after(cursor)
                                .take(usize::try_from(through - cursor).unwrap_or(usize::MAX))
                                .any(|mail| mail.from != caller_path)
                        }),
                });
                for (member, last) in &standing.stalled {
                    self.record_wait_stall(caller, *member, *last);
                }
                return Ok((outcome, ack));
            }
            if reloaded_behind {
                continue;
            }
            if self.bus_closed.load(Ordering::Acquire) {
                return Err(HostError::Unavailable(
                    "the event bus closed during wait".into(),
                ));
            }
            let recheck = (tokio::time::Instant::now() + RECHECK).min(deadline);
            if let Some(fut) = notified.as_pin_mut() {
                tokio::select! {
                    () = tokio::time::sleep_until(recheck) => {}
                    () = fut => {}
                }
            } else if let Some(bus) = fallback_bus.as_mut() {
                loop {
                    tokio::select! {
                        () = tokio::time::sleep_until(recheck) => break,
                        received = bus.recv() => match received {
                            Ok(envelope) if relevant(&envelope.event, root, caller) => break,
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                return Err(HostError::Unavailable(
                                    "the event bus closed during wait".into(),
                                ));
                            }
                        },
                    }
                }
            } else {
                tokio::time::sleep_until(recheck).await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate(
        &self,
        host: &dyn HostRuntime,
        live_team: Option<&super::team::Team>,
        root: SessionId,
        team: &TeamState,
        caller: &str,
        targets: &[Target],
        reloaded_behind: &mut bool,
    ) -> Result<Standing, HostError> {
        let mut standing = Standing::default();
        // Precompute O(1) lookup tables once per evaluation instead of O(N^2) scans.
        let live_parents: HashSet<&str> = team
            .roster
            .keys()
            .filter_map(|path| scope::parent_path(path))
            .collect();
        let mut root_members_by_child: HashMap<SessionId, (MemberRunStatus, &str)> =
            HashMap::with_capacity(team.members.len());
        for row in team.members.iter() {
            if let Some(child) = row.child {
                root_members_by_child.insert(child, (row.status, row.summary.as_str()));
            }
        }
        let mut dm_by_peer: HashMap<&str, &str> = HashMap::new();
        for (id, channel) in team.channels.iter() {
            if channel.kind == ChannelKind::Dm
                && channel.members.len() == 2
                && channel.members.contains(caller)
                && let Some(peer) = channel
                    .members
                    .iter()
                    .find(|member| member.as_str() != caller)
            {
                dm_by_peer.entry(peer.as_str()).or_insert(id.as_str());
            }
        }
        let mut nested_parent_cache: HashMap<SessionId, Arc<Vec<MemberProjection>>> =
            HashMap::new();

        for target in targets {
            let live = team
                .roster
                .get(&target.handle)
                .filter(|entry| entry.session == target.session);
            if let Some(entry) = live.filter(|entry| !terminal(entry.status)) {
                // Mail on the log the bus has not routed to the slot yet is owed work.
                let busy = !entry.mode.is_resident()
                    || self.member_busy(root, target.session).unwrap_or(false)
                    || team
                        .unread(&target.handle, team.cursor(&target.handle))
                        .next()
                        .is_some();
                let leads_live = live_parents.contains(target.handle.as_str());
                let stopped = self.member_stopped_by_user(target.session)
                    && !self.turn_active(target.session);
                let state = if stopped {
                    WaitMemberState::StoppedByUser
                } else if busy || leads_live {
                    WaitMemberState::Working
                } else {
                    if let Some(claim) = self.member_claim(target.session) {
                        let last = super::episode::last_answer(host, target.session).await?;
                        standing.stalled.push((claim, last));
                    }
                    WaitMemberState::Idle
                };
                standing.running.push(WaitMember {
                    handle: target.handle.clone(),
                    session: target.session,
                    state,
                    outcome: None,
                    report: None,
                    channel: None,
                });
                continue;
            }
            let reason = if live.is_some() {
                None
            } else {
                team.archived
                    .get(&target.handle)
                    .filter(|entry| entry.session == target.session)
                    .map(|entry| entry.reason)
            };
            let row = terminal_row_fast(
                host,
                live_team,
                root,
                team,
                &target.handle,
                target.session,
                &root_members_by_child,
                &mut nested_parent_cache,
                reloaded_behind,
            )
            .await?;
            let (state, outcome, full) = match (reason, row) {
                (None | Some(ArchiveReason::Reported), Some((MemberRunStatus::Done, summary))) => {
                    (WaitMemberState::Reported, Some("done"), Some(summary))
                }
                (
                    None | Some(ArchiveReason::Reported),
                    Some((MemberRunStatus::Failed, summary)),
                ) => (WaitMemberState::Reported, Some("failed"), Some(summary)),
                (Some(_), Some((MemberRunStatus::Failed, note))) => {
                    (WaitMemberState::Archived, Some("failed"), Some(note))
                }
                (_, Some((MemberRunStatus::Cancelled, note))) => {
                    (WaitMemberState::Archived, Some("cancelled"), Some(note))
                }
                (Some(reason), _) if reason != ArchiveReason::Reported => {
                    (WaitMemberState::Archived, Some("cancelled"), None)
                }
                _ => (WaitMemberState::Archived, None, None),
            };
            let member = WaitMember {
                handle: target.handle.clone(),
                session: target.session,
                state,
                outcome: outcome.map(str::to_owned),
                report: full
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned),
                channel: (scope::parent_path(&target.handle) == Some(caller))
                    .then(|| {
                        dm_by_peer
                            .get(target.handle.as_str())
                            .map(|id| (*id).to_owned())
                    })
                    .flatten(),
            };
            let fresh = !target.done_at_start
                || generation(host, live_team, target.session, reloaded_behind).await?
                    > target.generation;
            if fresh {
                if state == WaitMemberState::Reported
                    && let Some(body) = full
                {
                    standing.reports.push((target.handle.clone(), body));
                }
                standing.finished.push(member);
            } else {
                standing.already.push(member);
            }
        }
        Ok(standing)
    }

    /// The caller's unread inbox: new mail, report mail of targets
    /// finishing now (their finish), and report mail of targets still
    /// committing their archive (held). Returns the mail, each message's
    /// inbox position, and the position this outcome delivers through.
    fn scan_inbox(
        &self,
        root: SessionId,
        team: &TeamState,
        caller: &str,
        cursor: u64,
        standing: &Standing,
        wake_on_mail: bool,
    ) -> (Vec<WaitMail>, Vec<u64>, u64) {
        let Some(inbox) = team.inboxes.get(caller) else {
            return (Vec::new(), Vec::new(), cursor);
        };
        let report_set: HashSet<(&str, &str)> = standing
            .reports
            .iter()
            .map(|(handle, body)| (handle.as_str(), body.as_str()))
            .collect();
        let archiving_handles: HashSet<&str> = if wake_on_mail {
            standing
                .running
                .iter()
                .filter(|member| self.member_archiving(root, member.session))
                .map(|member| member.handle.as_str())
                .collect()
        } else {
            HashSet::new()
        };
        let mut mail = Vec::new();
        let mut positions = Vec::new();
        let mut through = cursor.min(inbox.len());
        let mut contiguous = true;
        for (offset, message) in inbox.after(cursor).enumerate() {
            let position = cursor.max(inbox.base) + offset as u64;
            let own = message.from == caller;
            let finish_report =
                report_set.contains(&(message.from.as_str(), message.body.as_str()));
            if own || finish_report {
                if contiguous {
                    through = position + 1;
                }
                continue;
            }
            contiguous = false;
            if !wake_on_mail {
                continue;
            }
            through = position + 1;
            if archiving_handles.contains(message.from.as_str()) {
                continue;
            }
            positions.push(position);
            mail.push(WaitMail {
                from: message.from.clone(),
                channel: message.channel().map(str::to_owned),
                preview: preview(message.body.trim()),
            });
        }
        if wake_on_mail {
            through = through.max(inbox.len());
        }
        (mail, positions, through)
    }

    /// Keep the acknowledgement of `session`'s `wait` call `call` until its
    /// tool result commits (see the `tool.execute.after` hook). It replaces
    /// one whose call never reached the after-hooks (a cancelled call).
    pub fn stage_wait_ack(&self, session: SessionId, call: ToolCallId, ack: WaitAck) {
        lock(&self.wait_acks).insert((session, call), ack);
    }

    /// The acknowledgement staged for `session`'s call `call`, removed.
    #[must_use]
    pub fn take_wait_ack(&self, session: SessionId, call: ToolCallId) -> Option<WaitAck> {
        lock(&self.wait_acks).remove(&(session, call))
    }
}

#[allow(clippy::too_many_arguments)]
async fn terminal_row_fast(
    host: &dyn HostRuntime,
    live_team: Option<&super::team::Team>,
    root: SessionId,
    team: &TeamState,
    handle: &str,
    child: SessionId,
    root_members_by_child: &HashMap<SessionId, (MemberRunStatus, &str)>,
    nested_parent_cache: &mut HashMap<SessionId, Arc<Vec<MemberProjection>>>,
    reloaded_behind: &mut bool,
) -> Result<Option<(MemberRunStatus, String)>, HostError> {
    let parent_handle = scope::parent_path(handle);
    if parent_handle == Some(scope::ROOT_HANDLE)
        && let Some(&(status, summary)) = root_members_by_child.get(&child)
    {
        return Ok(Some((status, summary.to_owned())));
    }
    let parent_session = match parent_handle {
        Some(scope::ROOT_HANDLE) => Some(root),
        Some(parent_path) => team
            .roster
            .get(parent_path)
            .map(|entry| entry.session)
            .or_else(|| team.archived.get(parent_path).map(|entry| entry.session)),
        None => None,
    };
    let parent = match parent_session {
        Some(parent) => parent,
        None => match host.session_store().session_metadata(child).await? {
            Some(meta) => match meta.parent {
                Some(parent) => parent,
                None => return Ok(None),
            },
            None => return Ok(None),
        },
    };
    if parent == root {
        return Ok(root_members_by_child
            .get(&child)
            .map(|&(status, summary)| (status, summary.to_owned())));
    }
    let rows = if let Some(rows) = nested_parent_cache.get(&parent) {
        Arc::clone(rows)
    } else if let Some(live) = live_team
        && let Some(rows) = live.lock().mirror.clean_member_members(parent)
    {
        nested_parent_cache.insert(parent, Arc::clone(&rows));
        rows
    } else {
        let read_epoch = live_team.map(|live| live.lock().mirror.dirty_epoch);
        let (fresh, seq) = store::team_with_seq(host, parent).await?;
        let rows = if let Some(live) = live_team {
            let (synced, dirty) = live.lock().mirror.sync_member_from_store(
                parent,
                fresh,
                seq.0,
                read_epoch.unwrap_or_default(),
            );
            *reloaded_behind |= dirty;
            synced.members
        } else {
            fresh.members
        };
        nested_parent_cache.insert(parent, Arc::clone(&rows));
        rows
    };
    Ok(rows
        .iter()
        .rev()
        .find(|row| row.child == Some(child))
        .map(|row| (row.status, row.summary.clone())))
}
