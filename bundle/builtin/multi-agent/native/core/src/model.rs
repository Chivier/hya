//! Durable `hya/multi-agent` payloads and the folded team state.
//!
//! The kinds and JSON shapes are the ones the core supervisor wrote, so
//! existing logs replay unchanged. Mail facts come from `hya/agent-channels`
//! events this bundle observes (`mail_sent`, `mail_consumed`,
//! `channel_created`); this crate decodes them without depending on that
//! bundle.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::runtime_types::HostError;
use hya_bus::{ActorEpoch, AgentName, Event, MemberId, Projection, SessionId, ToolCallId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bundle id owning these events and the folded state.
pub const BUNDLE_ID: &str = "hya/multi-agent";
/// Bundle id whose mail events this bundle observes.
pub const CHANNELS_BUNDLE_ID: &str = "hya/agent-channels";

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

    /// Whether `path` lies strictly below `ancestor`.
    #[must_use]
    pub fn is_below(path: &str, ancestor: &str) -> bool {
        path.strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with(PATH_SEPARATOR))
    }

    /// Number of separators (depth below the root).
    #[must_use]
    pub fn depth(path: &str) -> usize {
        path.matches(PATH_SEPARATOR).count()
    }
}

/// Member row lifecycle on the parent log.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRunStatus {
    /// Being created.
    Spawning,
    /// Running a turn.
    Running,
    /// Finished successfully.
    Done,
    /// Failed.
    Failed,
    /// Cancelled.
    Cancelled,
}

/// How a roster entry is scheduled.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    /// The team lead (no episode).
    #[default]
    Transient,
    /// A mail-woken member episode.
    Resident,
}

impl SubagentMode {
    /// Whether this is a member episode.
    #[must_use]
    pub fn is_resident(self) -> bool {
        self == Self::Resident
    }
}

/// Roster activity.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RosterStatus {
    /// Parked.
    #[default]
    Idle,
    /// Running or owing a turn.
    Busy,
    /// Finished.
    Done,
    /// Terminated.
    Failed,
}

/// Terminal report outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportOutcome {
    /// Task done.
    Done,
    /// Task failed.
    Failed,
}

/// Why a member left the live roster.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveReason {
    /// Report accepted.
    Reported,
    /// Legacy `kill` (old logs) or a budget kill.
    Killed,
    /// Root teardown.
    RootTeardown,
    /// Archived by its parent or an ancestor.
    ArchivedByParent,
    /// Graceful stop.
    Shutdown,
}

/// A mail target as `hya/agent-channels` records it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum MailEndpoint {
    /// A handle (harness notices).
    Handle(String),
    /// A channel id.
    Channel(String),
}

/// Mail kind as `hya/agent-channels` records it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailKind {
    /// Chatter.
    #[default]
    Message,
    /// Channel-wide notice.
    Announcement,
}

/// Channel kind as `hya/agent-channels` records it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// Unit broadcast.
    #[default]
    Group,
    /// Parent/child pair.
    Dm,
}

macro_rules! facts {
    ($( $variant:ident($wire:ident) = $kind:literal ),* $(,)?) => {
        /// One `hya/multi-agent` durable fact (the payload of an `Event::Extension`).
        #[derive(Clone, Debug, PartialEq)]
        #[allow(missing_docs)]
        pub enum Fact { $( $variant($wire), )* }

        impl Fact {
            /// Event kind string.
            #[must_use]
            pub fn kind(&self) -> &'static str {
                match self { $( Self::$variant(_) => $kind, )* }
            }

            /// Event payload JSON.
            #[must_use]
            pub fn payload(&self) -> Value {
                match self {
                    $( Self::$variant(wire) => serde_json::to_value(wire).unwrap_or(Value::Null), )*
                }
            }

            /// Decode a payload of `kind`; `None` for unknown kinds or bad payloads.
            #[must_use]
            pub fn decode(kind: &str, payload: &Value) -> Option<Self> {
                match kind {
                    $( $kind => decode(payload).map(Self::$variant), )*
                    _ => None,
                }
            }
        }
    };
}

facts! {
    MemberSpawned(MemberSpawned) = "member_spawned",
    MemberStatusChanged(MemberStatusChanged) = "member_status_changed",
    MemberFinished(MemberFinished) = "member_finished",
    AgentRegistered(AgentRegistered) = "agent_registered",
    AgentActivityChanged(AgentActivityChanged) = "agent_activity_changed",
    ResidentWorkStarted(ResidentWorkStarted) = "resident_work_started",
    ResidentWorkFinished(ResidentWorkFinished) = "resident_work_finished",
    AgentHeartbeat(AgentHeartbeat) = "agent_heartbeat",
    SubagentReported(SubagentReported) = "subagent_reported",
    HandoffCommitted(HandoffCommitted) = "handoff_committed",
    AgentArchived(AgentArchived) = "agent_archived",
    AgentRestarted(AgentRestarted) = "agent_restarted",
}

impl Fact {
    /// The durable event recording this fact on `session`'s log.
    #[must_use]
    pub fn into_event(self, session: SessionId) -> Event {
        Event::Extension {
            session,
            bundle: BUNDLE_ID.to_owned(),
            kind: self.kind().to_owned(),
            payload: self.payload(),
        }
    }

    /// Decode a `hya/multi-agent` extension event.
    #[must_use]
    pub fn from_event(event: &Event) -> Option<(SessionId, Self)> {
        match event {
            Event::Extension {
                session,
                bundle,
                kind,
                payload,
            } if bundle == BUNDLE_ID => Self::decode(kind, payload).map(|fact| (*session, fact)),
            _ => None,
        }
    }
}

fn decode<T: DeserializeOwned>(payload: &Value) -> Option<T> {
    T::deserialize(payload).ok()
}

/// `member_spawned` on the parent log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemberSpawned {
    pub member: MemberId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<SessionId>,
    pub subagent_type: AgentName,
    pub description: String,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub directive: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<ToolCallId>,
}

/// `member_status_changed` on the parent log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemberStatusChanged {
    pub member: MemberId,
    pub status: MemberRunStatus,
}

/// `member_finished` on the parent log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemberFinished {
    pub member: MemberId,
    pub status: MemberRunStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<SessionId>,
}

/// `agent_registered` on the root log; `handle` is the leaf under `parent`.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentRegistered {
    pub agent_session: SessionId,
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default)]
    pub agent_type: AgentName,
    #[serde(default)]
    pub mode: SubagentMode,
}

impl AgentRegistered {
    /// Canonical path of the registered agent.
    #[must_use]
    pub fn path(&self) -> String {
        self.parent.as_deref().map_or_else(
            || self.handle.clone(),
            |parent| scope::join_path(parent, &self.handle),
        )
    }
}

/// `agent_activity_changed` on the root log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentActivityChanged {
    pub handle: String,
    pub status: RosterStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
}

/// `resident_work_started` on the root log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResidentWorkStarted {
    pub actor_session: SessionId,
    pub handle: String,
    pub epoch: ActorEpoch,
    pub inbox_through: u64,
}

/// `resident_work_finished` on the root log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResidentWorkFinished {
    pub handle: String,
    pub epoch: ActorEpoch,
    pub inbox_through: u64,
}

/// `agent_heartbeat` on the root log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentHeartbeat {
    pub handle: String,
    pub heartbeat_ms: u64,
}

/// `subagent_reported` on the parent log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubagentReported {
    pub member: MemberId,
    pub child: SessionId,
    pub handle: String,
    pub outcome: ReportOutcome,
    pub report: String,
}

/// `handoff_committed` on the member's own log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandoffCommitted {
    pub handle: String,
    pub generation: u32,
    pub doc: String,
    #[serde(default)]
    pub degraded: bool,
}

/// `agent_archived` on the root log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentArchived {
    pub handle: String,
    pub child: SessionId,
    pub reason: ArchiveReason,
}

/// `agent_restarted` on the root log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentRestarted {
    pub handle: String,
    pub child: SessionId,
    pub epoch: ActorEpoch,
}

/// Observed `hya/agent-channels` facts.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq)]
pub enum MailFact {
    Sent(MailMessage),
    ChannelCreated {
        channel: String,
        kind: ChannelKind,
        unit: Option<String>,
        members: Vec<String>,
    },
    Consumed {
        handle: String,
        through: u64,
    },
}

#[derive(Deserialize)]
struct ChannelCreatedWire {
    channel: String,
    #[serde(default)]
    kind: ChannelKind,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    members: Vec<String>,
}

#[derive(Deserialize)]
struct MailConsumedWire {
    handle: String,
    through: u64,
}

impl MailFact {
    /// Decode an observed `hya/agent-channels` payload.
    #[must_use]
    pub fn decode(kind: &str, payload: &Value) -> Option<Self> {
        match kind {
            "mail_sent" => decode(payload).map(Self::Sent),
            "channel_created" => {
                decode::<ChannelCreatedWire>(payload).map(|wire| Self::ChannelCreated {
                    channel: wire.channel,
                    kind: wire.kind,
                    unit: wire.unit,
                    members: wire.members,
                })
            }
            "mail_consumed" => decode::<MailConsumedWire>(payload).map(|wire| Self::Consumed {
                handle: wire.handle,
                through: wire.through,
            }),
            _ => None,
        }
    }

    /// Decode an observed `hya/agent-channels` extension event (or a
    /// `hya/multi-agent`-emitted `mail_consumed` acknowledgement).
    #[must_use]
    pub fn from_event(event: &Event) -> Option<(SessionId, Self)> {
        match event {
            Event::Extension {
                session,
                bundle,
                kind,
                payload,
            } if bundle == CHANNELS_BUNDLE_ID
                || (bundle == BUNDLE_ID && kind == "mail_consumed") =>
            {
                Self::decode(kind, payload).map(|fact| (*session, fact))
            }
            _ => None,
        }
    }
}

/// Latest handoff on a member's own log.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandoffProjection {
    pub generation: u32,
    pub doc: String,
    #[serde(default)]
    pub degraded: bool,
}

/// A spawned member as seen from its parent.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemberProjection {
    pub member: MemberId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<SessionId>,
    pub subagent_type: AgentName,
    pub description: String,
    pub depth: u32,
    pub status: MemberRunStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub directive: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<ToolCallId>,
}

/// An admitted wake not yet settled.
#[allow(missing_docs)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentWorkProjection {
    pub epoch: ActorEpoch,
    pub inbox_through: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// A live team member.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RosterEntry {
    pub handle: String,
    pub session: SessionId,
    #[serde(default)]
    pub agent_type: AgentName,
    #[serde(default)]
    pub mode: SubagentMode,
    #[serde(default)]
    pub status: RosterStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub resident_cursor: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub heartbeat_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_work: Option<ResidentWorkProjection>,
}

impl RosterEntry {
    /// Whether the member still receives mail.
    #[must_use]
    pub fn accepts_mail(&self) -> bool {
        !self.mode.is_resident()
            || !matches!(self.status, RosterStatus::Done | RosterStatus::Failed)
    }

    /// Inbox position the current wake has read through.
    #[must_use]
    pub fn read_through(&self) -> u64 {
        self.resident_work.map_or(self.resident_cursor, |work| {
            self.resident_cursor.max(work.inbox_through)
        })
    }
}

/// An archived member.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArchivedEntry {
    pub handle: String,
    pub session: SessionId,
    #[serde(default)]
    pub agent_type: AgentName,
    pub reason: ArchiveReason,
}

/// One delivered mail message.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MailMessage {
    pub from: String,
    pub to: MailEndpoint,
    #[serde(default)]
    pub kind: MailKind,
    pub body: String,
}

impl MailMessage {
    /// The channel the message was posted on, if channel-addressed.
    #[must_use]
    pub fn channel(&self) -> Option<&str> {
        match &self.to {
            MailEndpoint::Channel(channel) => Some(channel),
            MailEndpoint::Handle(_) => None,
        }
    }
}

/// Channel membership mirrored from `hya/agent-channels` to route inboxes.
#[allow(missing_docs)]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChannelView {
    #[serde(default)]
    pub kind: ChannelKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub members: BTreeSet<String>,
}

/// One handle's inbox: its length and the messages past `base`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Inbox {
    /// Messages before this position were acknowledged and dropped.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub base: u64,
    /// Messages from `base` on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mail: Arc<Vec<MailMessage>>,
}

impl Inbox {
    /// Total number of messages ever delivered.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.base + self.mail.len() as u64
    }

    /// Whether nothing was ever delivered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Messages at and after position `through`.
    pub fn after(&self, through: u64) -> impl Iterator<Item = &MailMessage> {
        let skip = through.saturating_sub(self.base);
        self.mail
            .iter()
            .skip(usize::try_from(skip).unwrap_or(usize::MAX))
    }
}

/// State folded under `projection.extensions["hya/multi-agent"]`.
#[allow(missing_docs)]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TeamState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Arc<Vec<MemberProjection>>,
    #[serde(skip)]
    pub(crate) member_index: Arc<HashMap<MemberId, usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<Arc<HandoffProjection>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roster: Arc<BTreeMap<String, RosterEntry>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub archived: Arc<BTreeMap<String, ArchivedEntry>>,
    /// Observed channel membership.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: Arc<BTreeMap<String, ChannelView>>,
    /// Observed inboxes by handle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inboxes: Arc<BTreeMap<String, Inbox>>,
    /// Observed `mail_consumed` cursors by handle.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cursors: Arc<BTreeMap<String, u64>>,
}

impl PartialEq for TeamState {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.members, &other.members) || self.members == other.members)
            && match (&self.handoff, &other.handoff) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                _ => false,
            }
            && (Arc::ptr_eq(&self.roster, &other.roster) || self.roster == other.roster)
            && (Arc::ptr_eq(&self.archived, &other.archived) || self.archived == other.archived)
            && (Arc::ptr_eq(&self.channels, &other.channels) || self.channels == other.channels)
            && (Arc::ptr_eq(&self.inboxes, &other.inboxes) || self.inboxes == other.inboxes)
            && (Arc::ptr_eq(&self.cursors, &other.cursors) || self.cursors == other.cursors)
    }
}

impl TeamState {
    /// Rebuild the in-memory `MemberId -> index` lookup table from `members`.
    pub(crate) fn rebuild_member_index(&mut self) {
        if self.members.is_empty() {
            if !self.member_index.is_empty() {
                self.member_index = Arc::default();
            }
            return;
        }
        let mut index = HashMap::with_capacity(self.members.len());
        for (pos, row) in self.members.iter().enumerate() {
            index.insert(row.member, pos);
        }
        self.member_index = Arc::new(index);
    }
    /// Read the folded state of `projection`; empty before the first event.
    ///
    /// # Errors
    /// [`HostError::Internal`] when the folded state does not decode.
    /// Decode `TeamState` from the raw `hya/multi-agent` extension value.
    pub fn from_extension(value: Option<&serde_json::Value>) -> Result<Self, HostError> {
        value.map_or_else(
            || Ok(Self::default()),
            |value| {
                Self::deserialize(value).map_err(|error| {
                    HostError::Internal(format!("undecodable {BUNDLE_ID} state: {error}"))
                })
            },
        )
    }

    /// Decode `TeamState` from `projection`'s `hya/multi-agent` extension slot.
    pub fn of(projection: &Projection) -> Result<Self, HostError> {
        Self::from_extension(projection.extensions.get(BUNDLE_ID))
    }

    /// Inbox length of `handle`.
    #[must_use]
    pub fn inbox_len(&self, handle: &str) -> u64 {
        self.inboxes.get(handle).map_or(0, Inbox::len)
    }

    /// Acknowledged cursor of `handle` (roster cursor and `mail_consumed`).
    #[must_use]
    pub fn cursor(&self, handle: &str) -> u64 {
        let roster = self
            .roster
            .get(handle)
            .map_or(0, |entry| entry.resident_cursor);
        roster.max(self.cursors.get(handle).copied().unwrap_or(0))
    }

    /// Mail to `handle` from others at and after `through`.
    pub fn unread<'a>(
        &'a self,
        handle: &'a str,
        through: u64,
    ) -> impl Iterator<Item = &'a MailMessage> + 'a {
        self.inboxes
            .get(handle)
            .into_iter()
            .flat_map(move |inbox| inbox.after(through))
            .filter(move |mail| mail.from != handle)
    }

    /// Whether a channel subscriber receives mail.
    #[must_use]
    pub fn receives_mail(&self, handle: &str) -> bool {
        self.roster
            .get(handle)
            .is_none_or(RosterEntry::accepts_mail)
    }

    /// The DM channel between `a` and `b`, if any.
    #[must_use]
    pub fn dm_between(&self, a: &str, b: &str) -> Option<&str> {
        self.channels
            .iter()
            .find(|(_, channel)| {
                channel.kind == ChannelKind::Dm
                    && channel.members.len() == 2
                    && channel.members.contains(a)
                    && channel.members.contains(b)
            })
            .map(|(id, _)| id.as_str())
    }

    /// Live handles strictly below `handle`.
    pub fn live_below<'a>(&'a self, handle: &'a str) -> impl Iterator<Item = &'a RosterEntry> {
        self.roster
            .values()
            .filter(move |entry| scope::is_below(&entry.handle, handle))
    }

    /// Handle of `session` on the live roster (the root is `main`).
    #[must_use]
    pub fn handle_of(&self, root: SessionId, session: SessionId) -> Option<String> {
        if session == root {
            return Some(scope::ROOT_HANDLE.to_owned());
        }
        self.roster
            .values()
            .find(|entry| entry.session == session)
            .map(|entry| entry.handle.clone())
    }
}
