//! What `hya/agent-channels` folds into `projection.extensions["hya/agent-channels"]`:
//! its channels, mail, and read cursors, plus the roster facts of
//! `hya/multi-agent` it routes mail by (observed, see
//! [`crate::team_reducer::ChannelsTeamReducer`]). The payloads keep the JSON
//! the core wrote before the bundle owned them, so existing logs replay.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use hya_bus::CallError;
use hya_bus::{ActorEpoch, AgentName, Event, Projection, SessionId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contract::MULTI_AGENT_BUNDLE_ID;
use crate::mail::{ChannelKind, MailEndpoint, MailKind};

/// Bundle id owning the channel and mail events and the folded state.
pub const BUNDLE_CHANNELS: &str = "hya/agent-channels";

/// Team handle paths (`main/scout-ab/worker-cd`).
pub mod scope {
    /// Handle of the team lead (the root session).
    pub const ROOT_HANDLE: &str = "main";
    /// Sender of harness notices.
    pub const HARNESS_HANDLE: &str = "harness";
    /// Separator between path segments.
    pub const PATH_SEPARATOR: char = '/';

    /// Parent path, `None` for the root.
    #[must_use]
    pub fn parent_path(path: &str) -> Option<&str> {
        path.rsplit_once(PATH_SEPARATOR).map(|(parent, _)| parent)
    }

    /// Last path segment.
    #[must_use]
    pub fn leaf(path: &str) -> &str {
        path.rsplit_once(PATH_SEPARATOR)
            .map_or(path, |(_, leaf)| leaf)
    }

    /// `parent/leaf`.
    #[must_use]
    pub fn join_path(parent: &str, leaf: &str) -> String {
        format!("{parent}{PATH_SEPARATOR}{leaf}")
    }
}

/// How `hya/multi-agent` schedules a member (`transient` is the team lead).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    /// The team lead, without a resident episode.
    #[default]
    Transient,
    /// A mail-woken member.
    Resident,
}

impl SubagentMode {
    /// Whether this is a mail-woken member.
    #[must_use]
    pub fn is_resident(self) -> bool {
        self == Self::Resident
    }
}

/// A member's live activity as `hya/multi-agent` records it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterStatus {
    /// Waiting for mail.
    #[default]
    Idle,
    /// Running a turn.
    Busy,
    /// Finished; takes no more mail.
    Done,
    /// Ended by cancellation or a budget; takes no more mail.
    Failed,
}

/// A wake `hya/multi-agent` started and has not settled yet.
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentWork {
    pub epoch: ActorEpoch,
    /// Inbox length delivered to this wake.
    pub inbox_through: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// A live member of the team.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub handle: String,
    pub session: SessionId,
    #[serde(default)]
    pub mode: SubagentMode,
    #[serde(default)]
    pub status: RosterStatus,
    /// Inbox position read through: the inbox at registration, then the
    /// settled wakes and `mail_consumed`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub resident_cursor: u64,
    /// Latest harness-observed activity (Unix-epoch ms).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub heartbeat_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_work: Option<ResidentWork>,
}

impl RosterEntry {
    /// Whether the member still takes mail.
    #[must_use]
    pub fn accepts_mail(&self) -> bool {
        !self.mode.is_resident()
            || !matches!(self.status, RosterStatus::Done | RosterStatus::Failed)
    }
}

/// An archived member.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArchivedEntry {
    pub handle: String,
    pub session: SessionId,
}

/// One channel: its subscribers and the ordered log of what was posted to it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelProjection {
    /// Group broadcast pipe or DM pair.
    #[serde(default)]
    pub kind: ChannelKind,
    /// Owning unit path of a group channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Current subscriber handles.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub members: BTreeSet<String>,
    /// Indices into [`TeamProjection::mail`], in delivery order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub log: Vec<usize>,
}

/// One delivered message.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MailMessage {
    pub from: String,
    /// A channel, or a handle for a harness notice.
    pub to: MailEndpoint,
    #[serde(default)]
    pub kind: MailKind,
    pub body: String,
}

/// The folded team state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TeamProjection {
    /// Mail in fold order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mail: Arc<Vec<Arc<MailMessage>>>,
    /// Indices into `mail` per handle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inboxes: Arc<BTreeMap<String, Vec<usize>>>,
    /// Channels by minted id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: Arc<BTreeMap<String, ChannelProjection>>,
    /// `mail_consumed` cursors per handle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cursors: Arc<BTreeMap<String, u64>>,
    /// Live members by handle (observed).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roster: Arc<BTreeMap<String, RosterEntry>>,
    /// Archived members by handle (observed).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub archived: Arc<BTreeMap<String, ArchivedEntry>>,
}

impl TeamProjection {
    /// Read the folded state of `projection`, with each roster cursor raised
    /// to the handle's `mail_consumed` cursor; empty before the first event.
    ///
    /// # Errors
    /// [`CallError`] when the folded state does not decode.
    pub fn of(projection: &Projection) -> Result<Self, CallError> {
        Self::from_state(projection.extensions.get(BUNDLE_CHANNELS))
    }

    /// As [`Self::of`], from this bundle's folded `state` (`None`: no event yet).
    ///
    /// # Errors
    /// [`CallError`] when `state` does not decode.
    pub fn from_state(state: Option<&Value>) -> Result<Self, CallError> {
        let mut team: Self = match state {
            Some(value) => Self::deserialize(value).map_err(|error| {
                hya_bundle_native_v3::error(
                    hya_bus::status::STATUS_INTERNAL,
                    format!("undecodable {BUNDLE_CHANNELS} state: {error}"),
                )
            })?,
            None => Self::default(),
        };
        for (handle, cursor) in team.cursors.iter() {
            if let Some(entry) = Arc::make_mut(&mut team.roster).get_mut(handle) {
                entry.resident_cursor = entry.resident_cursor.max(*cursor);
            }
        }
        Ok(team)
    }

    /// Incoming mail past a raw inbox cursor.
    pub fn unread_incoming_mail<'a>(
        &'a self,
        handle: &'a str,
        through: u64,
    ) -> impl Iterator<Item = &'a MailMessage> {
        self.inboxes
            .get(handle)
            .into_iter()
            .flatten()
            .skip(usize::try_from(through).unwrap_or(usize::MAX))
            .map(|index| self.mail[*index].as_ref())
            .filter(move |mail| mail.from != handle)
    }

    /// Whether a channel subscriber receives mail.
    #[must_use]
    pub fn mail_recipient_is_live(&self, handle: &str) -> bool {
        self.roster
            .get(handle)
            .is_none_or(RosterEntry::accepts_mail)
    }

    /// Resolve an input handle (canonical path, leaf, or parent sentinel) to
    /// the caller's existing DM.
    #[must_use]
    pub fn resolve_dm(&self, from: &str, raw: &str) -> Option<String> {
        let raw = raw.trim();
        let peer = match raw {
            "" | "^" | "^parent" => scope::parent_path(from)?,
            other => other,
        };
        let mut matches = self.channels.iter().filter(|(_, channel)| {
            channel.kind == ChannelKind::Dm
                && channel.members.contains(from)
                && channel
                    .members
                    .iter()
                    .any(|member| member != from && (member == peer || scope::leaf(member) == peer))
        });
        match (matches.next(), matches.next()) {
            (Some((id, _)), None) => Some(id.clone()),
            _ => None,
        }
    }
}

/// The folded team state of `projection`.
///
/// # Errors
/// [`CallError`] when the folded state does not decode.
pub fn team_projection(projection: &Projection) -> Result<TeamProjection, CallError> {
    TeamProjection::of(projection)
}

/// The events this bundle writes, and the `hya/multi-agent` facts it reads.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionEvent {
    // ---- hya/agent-channels ----
    MailSent {
        session: SessionId,
        from: String,
        to: MailEndpoint,
        kind: MailKind,
        body: String,
    },
    ChannelJoined {
        session: SessionId,
        channel: String,
        member: String,
    },
    ChannelCreated {
        session: SessionId,
        channel: String,
        kind: ChannelKind,
        unit: Option<String>,
        members: Vec<String>,
    },
    MailConsumed {
        session: SessionId,
        handle: String,
        through: u64,
    },

    // ---- hya/multi-agent (observed; the lead's registration is written) ----
    AgentRegistered {
        session: SessionId,
        agent_session: SessionId,
        handle: String,
        parent: Option<String>,
        agent_type: AgentName,
        mode: SubagentMode,
    },
    AgentActivityChanged {
        session: SessionId,
        handle: String,
        status: RosterStatus,
        current_task: Option<String>,
    },
    ResidentWorkStarted {
        session: SessionId,
        actor_session: SessionId,
        handle: String,
        epoch: ActorEpoch,
        inbox_through: u64,
    },
    ResidentWorkFinished {
        session: SessionId,
        handle: String,
        epoch: ActorEpoch,
        inbox_through: u64,
    },
    AgentHeartbeat {
        session: SessionId,
        handle: String,
        heartbeat_ms: u64,
    },
    AgentArchived {
        session: SessionId,
        handle: String,
        child: SessionId,
    },
    AgentRestarted {
        session: SessionId,
        handle: String,
        child: SessionId,
        epoch: ActorEpoch,
    },
}

#[derive(Serialize, Deserialize)]
struct MailSentWire {
    from: String,
    to: MailEndpoint,
    #[serde(default)]
    kind: MailKind,
    body: String,
}

#[derive(Serialize, Deserialize)]
struct ChannelJoinedWire {
    channel: String,
    member: String,
}

#[derive(Serialize, Deserialize)]
struct ChannelCreatedWire {
    channel: String,
    #[serde(default)]
    kind: ChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct MailConsumedWire {
    handle: String,
    through: u64,
}

#[derive(Serialize, Deserialize)]
struct AgentRegisteredWire {
    agent_session: SessionId,
    handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(default)]
    agent_type: AgentName,
    #[serde(default)]
    mode: SubagentMode,
}

#[derive(Serialize, Deserialize)]
struct AgentActivityChangedWire {
    handle: String,
    status: RosterStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_task: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ResidentWorkStartedWire {
    actor_session: SessionId,
    handle: String,
    epoch: ActorEpoch,
    inbox_through: u64,
}

#[derive(Serialize, Deserialize)]
struct ResidentWorkFinishedWire {
    handle: String,
    epoch: ActorEpoch,
    inbox_through: u64,
}

#[derive(Serialize, Deserialize)]
struct AgentHeartbeatWire {
    handle: String,
    heartbeat_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct AgentArchivedWire {
    handle: String,
    child: SessionId,
}

#[derive(Serialize, Deserialize)]
struct AgentRestartedWire {
    handle: String,
    child: SessionId,
    epoch: ActorEpoch,
}

fn decode<T: DeserializeOwned>(payload: &Value) -> Option<T> {
    serde_json::from_value(payload.clone()).ok()
}

fn to_value<T: Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

impl ExtensionEvent {
    /// Decode `(bundle, kind, payload)` of an `Event::Extension` on `session`;
    /// `None` for events this bundle does not fold.
    #[must_use]
    pub fn from_parts(
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: &Value,
    ) -> Option<Self> {
        Some(match (bundle, kind) {
            (BUNDLE_CHANNELS, "mail_sent") => {
                let wire: MailSentWire = decode(payload)?;
                Self::MailSent {
                    session,
                    from: wire.from,
                    to: wire.to,
                    kind: wire.kind,
                    body: wire.body,
                }
            }
            (BUNDLE_CHANNELS, "channel_joined") => {
                let wire: ChannelJoinedWire = decode(payload)?;
                Self::ChannelJoined {
                    session,
                    channel: wire.channel,
                    member: wire.member,
                }
            }
            (BUNDLE_CHANNELS, "channel_created") => {
                let wire: ChannelCreatedWire = decode(payload)?;
                Self::ChannelCreated {
                    session,
                    channel: wire.channel,
                    kind: wire.kind,
                    unit: wire.unit,
                    members: wire.members,
                }
            }
            (BUNDLE_CHANNELS | MULTI_AGENT_BUNDLE_ID, "mail_consumed") => {
                let wire: MailConsumedWire = decode(payload)?;
                Self::MailConsumed {
                    session,
                    handle: wire.handle,
                    through: wire.through,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "agent_registered") => {
                let wire: AgentRegisteredWire = decode(payload)?;
                Self::AgentRegistered {
                    session,
                    agent_session: wire.agent_session,
                    handle: wire.handle,
                    parent: wire.parent,
                    agent_type: wire.agent_type,
                    mode: wire.mode,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "agent_activity_changed") => {
                let wire: AgentActivityChangedWire = decode(payload)?;
                Self::AgentActivityChanged {
                    session,
                    handle: wire.handle,
                    status: wire.status,
                    current_task: wire.current_task,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "resident_work_started") => {
                let wire: ResidentWorkStartedWire = decode(payload)?;
                Self::ResidentWorkStarted {
                    session,
                    actor_session: wire.actor_session,
                    handle: wire.handle,
                    epoch: wire.epoch,
                    inbox_through: wire.inbox_through,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "resident_work_finished") => {
                let wire: ResidentWorkFinishedWire = decode(payload)?;
                Self::ResidentWorkFinished {
                    session,
                    handle: wire.handle,
                    epoch: wire.epoch,
                    inbox_through: wire.inbox_through,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "agent_heartbeat") => {
                let wire: AgentHeartbeatWire = decode(payload)?;
                Self::AgentHeartbeat {
                    session,
                    handle: wire.handle,
                    heartbeat_ms: wire.heartbeat_ms,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "agent_archived") => {
                let wire: AgentArchivedWire = decode(payload)?;
                Self::AgentArchived {
                    session,
                    handle: wire.handle,
                    child: wire.child,
                }
            }
            (MULTI_AGENT_BUNDLE_ID, "agent_restarted") => {
                let wire: AgentRestartedWire = decode(payload)?;
                Self::AgentRestarted {
                    session,
                    handle: wire.handle,
                    child: wire.child,
                    epoch: wire.epoch,
                }
            }
            _ => return None,
        })
    }

    /// Decode an `Event::Extension`.
    #[must_use]
    pub fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::Extension {
                session,
                bundle,
                kind,
                payload,
            } => Self::from_parts(*session, bundle, kind, payload),
            _ => None,
        }
    }

    /// The durable event.
    #[must_use]
    pub fn into_event(self) -> Event {
        let (session, bundle, kind, payload) = match self {
            Self::MailSent {
                session,
                from,
                to,
                kind,
                body,
            } => (
                session,
                BUNDLE_CHANNELS,
                "mail_sent",
                to_value(MailSentWire {
                    from,
                    to,
                    kind,
                    body,
                }),
            ),
            Self::ChannelJoined {
                session,
                channel,
                member,
            } => (
                session,
                BUNDLE_CHANNELS,
                "channel_joined",
                to_value(ChannelJoinedWire { channel, member }),
            ),
            Self::ChannelCreated {
                session,
                channel,
                kind,
                unit,
                members,
            } => (
                session,
                BUNDLE_CHANNELS,
                "channel_created",
                to_value(ChannelCreatedWire {
                    channel,
                    kind,
                    unit,
                    members,
                }),
            ),
            Self::MailConsumed {
                session,
                handle,
                through,
            } => (
                session,
                BUNDLE_CHANNELS,
                "mail_consumed",
                to_value(MailConsumedWire { handle, through }),
            ),
            Self::AgentRegistered {
                session,
                agent_session,
                handle,
                parent,
                agent_type,
                mode,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "agent_registered",
                to_value(AgentRegisteredWire {
                    agent_session,
                    handle,
                    parent,
                    agent_type,
                    mode,
                }),
            ),
            Self::AgentActivityChanged {
                session,
                handle,
                status,
                current_task,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "agent_activity_changed",
                to_value(AgentActivityChangedWire {
                    handle,
                    status,
                    current_task,
                }),
            ),
            Self::ResidentWorkStarted {
                session,
                actor_session,
                handle,
                epoch,
                inbox_through,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "resident_work_started",
                to_value(ResidentWorkStartedWire {
                    actor_session,
                    handle,
                    epoch,
                    inbox_through,
                }),
            ),
            Self::ResidentWorkFinished {
                session,
                handle,
                epoch,
                inbox_through,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "resident_work_finished",
                to_value(ResidentWorkFinishedWire {
                    handle,
                    epoch,
                    inbox_through,
                }),
            ),
            Self::AgentHeartbeat {
                session,
                handle,
                heartbeat_ms,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "agent_heartbeat",
                to_value(AgentHeartbeatWire {
                    handle,
                    heartbeat_ms,
                }),
            ),
            Self::AgentArchived {
                session,
                handle,
                child,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "agent_archived",
                to_value(AgentArchivedWire { handle, child }),
            ),
            Self::AgentRestarted {
                session,
                handle,
                child,
                epoch,
            } => (
                session,
                MULTI_AGENT_BUNDLE_ID,
                "agent_restarted",
                to_value(AgentRestartedWire {
                    handle,
                    child,
                    epoch,
                }),
            ),
        };
        Event::Extension {
            session,
            bundle: bundle.to_owned(),
            kind: kind.to_owned(),
            payload,
        }
    }
}
