//! Typed mailbox and roster fold for both the durable reducer and speculative mail.

use std::sync::Arc;

use hya_bundle_native_v3::error;
use hya_bus::reducer::{Fold, Reducer};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::{CallError, Envelope, SessionId, wire};
use serde_json::Value;

use crate::mail::{ChannelKind, MailEndpoint};
use crate::model::{
    ArchivedEntry, ChannelProjection, ExtensionEvent, MailMessage, ResidentWork, RosterEntry,
    RosterStatus, TeamProjection, scope,
};

/// Folds mailbox events and observes the team supervisor's roster events.
#[derive(Debug, Default)]
pub struct ChannelsTeamReducer;

impl ChannelsTeamReducer {
    /// Apply one event to a speculative overlay or isolated typed view.
    pub fn fold(state: &mut TeamProjection, event: ExtensionEvent) {
        match event {
            ExtensionEvent::ChannelJoined { .. } => {}
            ExtensionEvent::ChannelCreated {
                channel,
                kind,
                unit,
                members,
                ..
            } => {
                let view = Arc::make_mut(&mut state.channels)
                    .entry(channel)
                    .or_default();
                view.kind = kind;
                if unit.is_some() {
                    view.unit = unit;
                }
                view.members.extend(members);
            }
            ExtensionEvent::MailSent {
                from,
                to,
                kind,
                body,
                ..
            } => {
                let index = state.mail.len();
                Arc::make_mut(&mut state.mail).push(Arc::new(MailMessage {
                    from,
                    to: to.clone(),
                    kind,
                    body,
                }));
                match to {
                    MailEndpoint::Handle(handle) => Arc::make_mut(&mut state.inboxes)
                        .entry(handle)
                        .or_default()
                        .push(index),
                    MailEndpoint::Channel(channel) => {
                        let view = Arc::make_mut(&mut state.channels)
                            .entry(channel)
                            .or_default();
                        view.log.push(index);
                        for member in &view.members {
                            if state
                                .roster
                                .get(member)
                                .is_none_or(RosterEntry::accepts_mail)
                            {
                                Arc::make_mut(&mut state.inboxes)
                                    .entry(member.clone())
                                    .or_default()
                                    .push(index);
                            }
                        }
                    }
                }
            }
            ExtensionEvent::MailConsumed {
                handle, through, ..
            } => {
                let cursor = Arc::make_mut(&mut state.cursors).entry(handle).or_default();
                *cursor = (*cursor).max(through);
            }
            ExtensionEvent::AgentRegistered {
                agent_session,
                handle,
                parent,
                mode,
                ..
            } => {
                let path = parent.as_deref().map_or_else(
                    || handle.clone(),
                    |parent| scope::join_path(parent, &handle),
                );
                if Arc::make_mut(&mut state.archived).remove(&path).is_some()
                    && let Some(parent) = parent
                    && let Some(group) =
                        Arc::make_mut(&mut state.channels)
                            .values_mut()
                            .find(|view| {
                                view.kind == ChannelKind::Group
                                    && view.unit.as_ref() == Some(&parent)
                            })
                {
                    group.members.insert(path.clone());
                }
                let inbox_len = state
                    .inboxes
                    .get(&path)
                    .map_or(0, |inbox| inbox.len() as u64);
                let entry = Arc::make_mut(&mut state.roster)
                    .entry(path.clone())
                    .or_insert_with(|| RosterEntry {
                        handle: path,
                        session: agent_session,
                        mode,
                        status: RosterStatus::default(),
                        resident_cursor: inbox_len,
                        heartbeat_ms: 0,
                        resident_work: None,
                    });
                entry.session = agent_session;
                entry.mode = mode;
            }
            ExtensionEvent::AgentActivityChanged { handle, status, .. } => {
                if let Some(entry) = Arc::make_mut(&mut state.roster).get_mut(&handle) {
                    entry.status = status;
                }
            }
            ExtensionEvent::ResidentWorkStarted {
                actor_session,
                handle,
                epoch,
                inbox_through,
                ..
            } => {
                if let Some(entry) = Arc::make_mut(&mut state.roster).get_mut(&handle)
                    && entry.session == actor_session
                    && entry.mode.is_resident()
                {
                    entry.status = RosterStatus::Busy;
                    entry.resident_work = Some(ResidentWork {
                        epoch,
                        inbox_through,
                    });
                }
            }
            ExtensionEvent::ResidentWorkFinished {
                handle,
                epoch,
                inbox_through,
                ..
            } => {
                if let Some(entry) = Arc::make_mut(&mut state.roster).get_mut(&handle)
                    && entry.resident_work.is_some_and(|work| work.epoch == epoch)
                {
                    entry.resident_work = None;
                    entry.resident_cursor = entry.resident_cursor.max(inbox_through);
                }
            }
            ExtensionEvent::AgentHeartbeat {
                handle,
                heartbeat_ms,
                ..
            } => {
                if let Some(entry) = Arc::make_mut(&mut state.roster).get_mut(&handle) {
                    entry.heartbeat_ms = entry.heartbeat_ms.max(heartbeat_ms);
                }
            }
            ExtensionEvent::AgentArchived { handle, child, .. } => {
                if Arc::make_mut(&mut state.roster).remove(&handle).is_some() {
                    Arc::make_mut(&mut state.archived).insert(
                        handle.clone(),
                        ArchivedEntry {
                            handle: handle.clone(),
                            session: child,
                        },
                    );
                }
                for group in Arc::make_mut(&mut state.channels)
                    .values_mut()
                    .filter(|view| view.kind == ChannelKind::Group)
                {
                    group.members.remove(&handle);
                }
            }
            ExtensionEvent::AgentRestarted { handle, .. } => {
                Arc::make_mut(&mut state.archived).remove(&handle);
            }
        }
    }
}

impl Reducer for ChannelsTeamReducer {
    type State = TeamProjection;

    fn init(
        &self,
        _: u64,
        _: SessionId,
        snapshot: Option<Value>,
    ) -> Result<Self::State, CallError> {
        snapshot
            .map(serde_json::from_value)
            .transpose()
            .map(|state| state.unwrap_or_default())
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))
    }

    fn apply(
        &self,
        _: u64,
        base: Arc<Self::State>,
        events: &[Envelope],
    ) -> Result<Fold<Self::State>, CallError> {
        let mut next = None;
        for event in events
            .iter()
            .filter_map(|row| ExtensionEvent::from_event(&row.event))
        {
            Self::fold(next.get_or_insert_with(|| (*base).clone()), event);
        }
        Ok(Fold {
            state: next.filter(|state| state != base.as_ref()),
            tool_output_overrides: Vec::new(),
        })
    }

    fn retained_bytes(&self, state: &Self::State) -> u64 {
        let mut bytes =
            size_of::<TeamProjection>() + state.mail.capacity() * size_of::<Arc<MailMessage>>();
        for mail in state.mail.iter() {
            bytes += size_of::<MailMessage>()
                + mail.from.capacity()
                + mail.body.capacity()
                + match &mail.to {
                    MailEndpoint::Channel(target) | MailEndpoint::Handle(target) => {
                        target.capacity()
                    }
                };
        }
        bytes += state
            .inboxes
            .iter()
            .map(|(key, inbox)| {
                size_of::<(String, Vec<usize>)>()
                    + key.capacity()
                    + inbox.capacity() * size_of::<usize>()
            })
            .sum::<usize>();
        bytes += state
            .channels
            .iter()
            .map(|(key, channel)| {
                size_of::<(String, ChannelProjection)>()
                    + key.capacity()
                    + channel.unit.as_ref().map_or(0, String::capacity)
                    + channel
                        .members
                        .iter()
                        .map(|member| size_of::<String>() + member.capacity())
                        .sum::<usize>()
                    + channel.log.capacity() * size_of::<usize>()
            })
            .sum::<usize>();
        bytes += state
            .cursors
            .keys()
            .map(|key| size_of::<(String, u64)>() + key.capacity())
            .sum::<usize>();
        bytes += state
            .roster
            .iter()
            .map(|(key, entry)| {
                size_of::<(String, RosterEntry)>() + key.capacity() + entry.handle.capacity()
            })
            .sum::<usize>();
        bytes += state
            .archived
            .iter()
            .map(|(key, entry)| {
                size_of::<(String, ArchivedEntry)>() + key.capacity() + entry.handle.capacity()
            })
            .sum::<usize>();
        bytes as u64
    }

    fn read(
        &self,
        state: &Self::State,
        fields: Option<&wire::FieldMask>,
    ) -> Result<Value, CallError> {
        let mut value =
            serde_json::to_value(state).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
        if let Some(fields) = fields
            && !fields.paths.is_empty()
            && let Some(object) = value.as_object_mut()
        {
            object.retain(|name, _| fields.paths.contains(name));
        }
        Ok(value)
    }
}

#[cfg(test)]
#[tokio::test]
async fn replay_matches_v2_snapshot_and_override_bytes() -> Result<(), CallError> {
    hya_bundle_native_v3::replay::assert_v2_replay(
        "hya/agent-channels",
        ChannelsTeamReducer,
        include_str!("../tests/fixtures/v2_replay.json"),
    )
    .await
}
