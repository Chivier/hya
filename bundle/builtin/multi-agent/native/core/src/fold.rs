//! Copy-on-write team projection for the multi-agent and channel event logs.

use std::sync::Arc;

use hya_bundle_native_v3::error;
use hya_bus::reducer::{Fold, Reducer};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::{AgentName, MemberId};
use hya_bus::{CallError, Envelope, Event, SessionId, wire};
use serde_json::Value;

use crate::model::{
    ArchivedEntry, BUNDLE_ID, CHANNELS_BUNDLE_ID, ChannelKind, ChannelView, Fact,
    HandoffProjection, Inbox, MailEndpoint, MailFact, MailMessage, MemberProjection,
    MemberRunStatus, ReportOutcome, ResidentWorkProjection, RosterEntry, RosterStatus, TeamState,
};

/// Reducer for the `hya/multi-agent` extension state.
#[derive(Debug, Default)]
pub struct TeamReducer;

impl Reducer for TeamReducer {
    type State = TeamState;

    fn init(&self, _: u64, _: SessionId, snapshot: Option<Value>) -> Result<TeamState, CallError> {
        let mut state: TeamState = snapshot
            .filter(|value| !value.is_null())
            .map(serde_json::from_value)
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
        state.rebuild_member_index();
        Ok(state)
    }

    fn apply(
        &self,
        _: u64,
        base: Arc<TeamState>,
        events: &[Envelope],
    ) -> Result<Fold<TeamState>, CallError> {
        let has_relevant = events.iter().any(|row| {
            matches!(
                &row.event,
                Event::Extension { bundle, .. }
                    if bundle == BUNDLE_ID || bundle == CHANNELS_BUNDLE_ID
            )
        });
        if !has_relevant {
            return Ok(Fold {
                state: None,
                tool_output_overrides: Vec::new(),
            });
        }
        let mut next = base.as_ref().clone();
        let mut changed = false;
        for row in events {
            if let Event::Extension {
                bundle,
                kind,
                payload,
                ..
            } = &row.event
            {
                changed |= fold_extension(&mut next, bundle, kind, payload);
            }
        }
        Ok(Fold {
            state: (changed && next != *base).then_some(next),
            tool_output_overrides: Vec::new(),
        })
    }

    fn retained_bytes(&self, state: &TeamState) -> u64 {
        // Attribute shared allocations to each lease. Map entries account for
        // their keys and payloads, but exclude allocator and tree-node overhead.
        let mut bytes = size_of::<TeamState>();
        bytes += state.members.capacity() * size_of::<MemberProjection>();
        for row in state.members.iter() {
            bytes += row.subagent_type.as_str().len()
                + row.description.capacity()
                + row.summary.capacity()
                + row.directive.capacity();
        }
        if let Some(handoff) = &state.handoff {
            bytes += size_of::<HandoffProjection>() + handoff.doc.capacity();
        }
        for (key, row) in state.roster.iter() {
            bytes += size_of::<(String, RosterEntry)>()
                + key.capacity()
                + row.handle.capacity()
                + row.agent_type.as_str().len()
                + row.current_task.as_ref().map_or(0, String::capacity);
        }
        for (key, row) in state.archived.iter() {
            bytes += size_of::<(String, ArchivedEntry)>()
                + key.capacity()
                + row.handle.capacity()
                + row.agent_type.as_str().len();
        }
        for (key, row) in state.channels.iter() {
            bytes += size_of::<(String, ChannelView)>()
                + key.capacity()
                + row.unit.as_ref().map_or(0, String::capacity)
                + row
                    .members
                    .iter()
                    .map(|member| size_of::<String>() + member.capacity())
                    .sum::<usize>();
        }
        for (key, inbox) in state.inboxes.iter() {
            bytes += size_of::<(String, Inbox)>()
                + key.capacity()
                + inbox.mail.capacity() * size_of::<MailMessage>();
            for message in inbox.mail.iter() {
                let (MailEndpoint::Channel(to) | MailEndpoint::Handle(to)) = &message.to;
                bytes += message.from.capacity() + to.capacity() + message.body.capacity();
            }
        }
        bytes += state
            .cursors
            .keys()
            .map(|key| size_of::<(String, u64)>() + key.capacity())
            .sum::<usize>();
        bytes as u64
    }

    fn read(
        &self,
        state: &TeamState,
        fields: Option<&wire::FieldMask>,
    ) -> Result<Value, CallError> {
        let mut view =
            serde_json::to_value(state).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
        if let Some(mask) = fields
            && !mask.paths.is_empty()
            && let Value::Object(fields) = &mut view
        {
            fields.retain(|name, _| mask.paths.iter().any(|path| path == name));
        }
        Ok(view)
    }
}

/// Apply one `Event::Extension` payload to `team`; returns `true` if `team` was mutated.
pub(crate) fn fold_extension(
    team: &mut TeamState,
    bundle: &str,
    kind: &str,
    payload: &Value,
) -> bool {
    if bundle == CHANNELS_BUNDLE_ID || (bundle == BUNDLE_ID && kind == "mail_consumed") {
        if let Some(mail) = MailFact::decode(kind, payload) {
            return fold_mail(team, mail);
        }
    } else if bundle == BUNDLE_ID
        && let Some(fact) = Fact::decode(kind, payload)
    {
        return fold_fact(team, fact);
    }
    false
}

fn push_mail(team: &mut TeamState, handle: &str, mail: &MailMessage) {
    let inbox = Arc::make_mut(&mut team.inboxes)
        .entry(handle.to_owned())
        .or_default();
    Arc::make_mut(&mut inbox.mail).push(mail.clone());
}

fn acknowledge(team: &mut TeamState, handle: &str) -> bool {
    let cursor = team.cursor(handle);
    let Some(inbox) = team.inboxes.get(handle) else {
        return false;
    };
    let target = cursor.min(inbox.len());
    if target > inbox.base
        && let Some(inbox) = Arc::make_mut(&mut team.inboxes).get_mut(handle)
    {
        let drop = (target - inbox.base) as usize;
        Arc::make_mut(&mut inbox.mail).drain(..drop);
        inbox.base = target;
        return true;
    }
    false
}

fn update_roster(
    team: &mut TeamState,
    handle: &str,
    update: impl FnOnce(&mut RosterEntry),
) -> bool {
    if !team.roster.contains_key(handle) {
        return false;
    }
    if let Some(entry) = Arc::make_mut(&mut team.roster).get_mut(handle) {
        update(entry);
        return true;
    }
    false
}

fn fold_mail(team: &mut TeamState, fact: MailFact) -> bool {
    match fact {
        MailFact::ChannelCreated {
            channel,
            kind,
            unit,
            members,
        } => {
            let view = Arc::make_mut(&mut team.channels)
                .entry(channel)
                .or_default();
            view.kind = kind;
            if unit.is_some() {
                view.unit = unit;
            }
            view.members.extend(members);
            true
        }
        MailFact::Sent(message) => match &message.to {
            MailEndpoint::Handle(handle) => {
                push_mail(team, handle, &message);
                true
            }
            MailEndpoint::Channel(channel) => {
                let channels = Arc::clone(&team.channels);
                let mut pushed = false;
                if let Some(view) = channels.get(channel) {
                    for member in &view.members {
                        if team.receives_mail(member) {
                            push_mail(team, member, &message);
                            pushed = true;
                        }
                    }
                }
                pushed
            }
        },
        MailFact::Consumed { handle, through } => {
            let mut mutated = false;
            if team.cursors.get(&handle).copied().unwrap_or(0) < through {
                let cursor = Arc::make_mut(&mut team.cursors)
                    .entry(handle.clone())
                    .or_default();
                *cursor = (*cursor).max(through);
                mutated = true;
            }
            if team
                .roster
                .get(&handle)
                .is_some_and(|entry| entry.resident_cursor < through)
            {
                update_roster(team, &handle, |entry| {
                    entry.resident_cursor = entry.resident_cursor.max(through);
                });
                mutated = true;
            }
            mutated |= acknowledge(team, &handle);
            mutated
        }
    }
}

fn member_pos(team: &mut TeamState, member: MemberId) -> Option<usize> {
    if team.member_index.len() != team.members.len() {
        team.rebuild_member_index();
    }
    team.member_index.get(&member).copied().filter(|&idx| {
        team.members
            .get(idx)
            .is_some_and(|row| row.member == member)
    })
}

fn update_member(
    team: &mut TeamState,
    member: MemberId,
    update: impl FnOnce(&mut MemberProjection),
) -> bool {
    let existing = member_pos(team, member);
    let rows = Arc::make_mut(&mut team.members);
    let index = existing.unwrap_or_else(|| {
        let index = rows.len();
        rows.push(MemberProjection {
            member,
            child: None,
            subagent_type: AgentName::new(""),
            description: String::new(),
            depth: 0,
            status: MemberRunStatus::Spawning,
            summary: String::new(),
            directive: String::new(),
            tool_call: None,
        });
        Arc::make_mut(&mut team.member_index).insert(member, index);
        index
    });
    update(&mut rows[index]);
    true
}

fn fold_fact(team: &mut TeamState, fact: Fact) -> bool {
    match fact {
        Fact::MemberSpawned(spawned) => update_member(team, spawned.member, |row| {
            row.child = spawned.child;
            row.subagent_type = spawned.subagent_type;
            row.description = spawned.description;
            row.depth = spawned.depth;
            row.status = MemberRunStatus::Spawning;
            if !spawned.directive.is_empty() {
                row.directive = spawned.directive;
            }
            if spawned.tool_call.is_some() {
                row.tool_call = spawned.tool_call;
            }
        }),
        Fact::MemberStatusChanged(changed) => {
            if let Some(index) = member_pos(team, changed.member)
                && team.members[index].status == changed.status
            {
                return false;
            }
            update_member(team, changed.member, |row| row.status = changed.status)
        }
        Fact::MemberFinished(finished) => update_member(team, finished.member, |row| {
            row.status = finished.status;
            row.summary = finished.summary;
            if finished.child.is_some() {
                row.child = finished.child;
            }
        }),
        Fact::AgentRegistered(registered) => {
            let path = registered.path();
            if team.archived.contains_key(&path)
                && !team.roster.contains_key(&path)
                && let Some(parent) = &registered.parent
                && let Some(group) = team.channels.iter().find_map(|(key, view)| {
                    (view.kind == ChannelKind::Group && view.unit.as_ref() == Some(parent))
                        .then(|| key.clone())
                })
            {
                Arc::make_mut(&mut team.channels)
                    .entry(group)
                    .or_default()
                    .members
                    .insert(path.clone());
            }
            let resident_cursor = team.inbox_len(&path);
            let entry = Arc::make_mut(&mut team.roster)
                .entry(path.clone())
                .or_insert_with(|| RosterEntry {
                    handle: path.clone(),
                    session: registered.agent_session,
                    agent_type: registered.agent_type.clone(),
                    mode: registered.mode,
                    status: RosterStatus::default(),
                    current_task: None,
                    resident_cursor,
                    heartbeat_ms: 0,
                    resident_work: None,
                });
            entry.session = registered.agent_session;
            entry.agent_type = registered.agent_type;
            entry.mode = registered.mode;
            acknowledge(team, &path);
            true
        }
        Fact::AgentActivityChanged(changed) => {
            if let Some(existing) = team.roster.get(&changed.handle)
                && existing.status == changed.status
                && (changed.current_task.is_none() || existing.current_task == changed.current_task)
            {
                return false;
            }
            update_roster(team, &changed.handle, |entry| {
                entry.status = changed.status;
                if changed.current_task.is_some() {
                    entry.current_task = changed.current_task;
                }
            })
        }
        Fact::ResidentWorkStarted(started) => {
            let eligible = team.roster.get(&started.handle).is_some_and(|entry| {
                entry.session == started.actor_session && entry.mode.is_resident()
            });
            if !eligible {
                return false;
            }
            update_roster(team, &started.handle, |entry| {
                entry.status = RosterStatus::Busy;
                entry.resident_work = Some(ResidentWorkProjection {
                    epoch: started.epoch,
                    inbox_through: started.inbox_through,
                });
            })
        }
        Fact::ResidentWorkFinished(finished) => {
            if team
                .roster
                .get(&finished.handle)
                .and_then(|entry| entry.resident_work)
                .is_some_and(|work| work.epoch == finished.epoch)
            {
                update_roster(team, &finished.handle, |entry| {
                    entry.resident_work = None;
                    entry.resident_cursor = entry.resident_cursor.max(finished.inbox_through);
                });
                acknowledge(team, &finished.handle);
                true
            } else {
                false
            }
        }
        Fact::AgentHeartbeat(heartbeat) => {
            if !team
                .roster
                .get(&heartbeat.handle)
                .is_some_and(|entry| heartbeat.heartbeat_ms > entry.heartbeat_ms)
            {
                return false;
            }
            update_roster(team, &heartbeat.handle, |entry| {
                entry.heartbeat_ms = entry.heartbeat_ms.max(heartbeat.heartbeat_ms);
            })
        }
        Fact::SubagentReported(reported) => update_member(team, reported.member, |row| {
            row.status = match reported.outcome {
                ReportOutcome::Done => MemberRunStatus::Done,
                ReportOutcome::Failed => MemberRunStatus::Failed,
            };
            row.summary = reported.report;
        }),
        Fact::HandoffCommitted(handoff) => {
            team.handoff = Some(Arc::new(HandoffProjection {
                generation: handoff.generation,
                doc: handoff.doc,
                degraded: handoff.degraded,
            }));
            true
        }
        Fact::AgentArchived(archived) => {
            let mut mutated = false;
            if team.roster.contains_key(&archived.handle)
                && let Some(entry) = Arc::make_mut(&mut team.roster).remove(&archived.handle)
            {
                Arc::make_mut(&mut team.archived).insert(
                    archived.handle.clone(),
                    ArchivedEntry {
                        handle: archived.handle.clone(),
                        session: archived.child,
                        agent_type: entry.agent_type,
                        reason: archived.reason,
                    },
                );
                mutated = true;
            }
            if team.channels.values().any(|view| {
                view.kind == ChannelKind::Group && view.members.contains(&archived.handle)
            }) {
                for view in Arc::make_mut(&mut team.channels)
                    .values_mut()
                    .filter(|view| view.kind == ChannelKind::Group)
                {
                    mutated |= view.members.remove(&archived.handle);
                }
            }
            mutated
        }
        Fact::AgentRestarted(restarted) => {
            if !team.archived.contains_key(&restarted.handle) {
                return false;
            }
            Arc::make_mut(&mut team.archived)
                .remove(&restarted.handle)
                .is_some()
        }
    }
}

#[cfg(test)]
#[path = "fold_tests.rs"]
mod tests;
