//! Which mail wakes a slot, and the team's reaction to new mail.

use crate::runtime_types::HostRuntime;
use hya_bus::{ActorClaim, SessionId};

use super::ending::Ending;
use super::team::Team;
use crate::contract::{BIT_FOLLOW_UP, BIT_RESIDENT_MAIL, CHANNEL_POLICY_KEY};
use crate::model::{CHANNELS_BUNDLE_ID, ChannelKind, MailEndpoint, MailMessage, TeamState, scope};

/// A session's channel policy bits as `hya/agent-channels` publishes them.
pub use crate::contract::ChannelPolicySnapshot as PolicySnapshot;

/// Result of reading a session's channel policy snapshot from transient state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyState {
    /// `hya/agent-channels` published a valid policy snapshot.
    Snapshot(PolicySnapshot),
    /// No snapshot is stored (e.g. `hya/agent-channels` is disabled or has not
    /// published a snapshot for this session yet).
    Absent,
    /// Storage failed or the stored snapshot was corrupt/malformed; callers
    /// must fail closed.
    Corrupt,
}

/// Read the published policy snapshot of `session`, distinguishing deliberate
/// absence from storage/decode errors so corrupt policy state fails closed.
pub async fn policy(host: &dyn HostRuntime, session: SessionId) -> PolicyState {
    match host
        .bundle_storage()
        .get_transient_state(CHANNELS_BUNDLE_ID, session, CHANNEL_POLICY_KEY)
        .await
    {
        Ok(None) => PolicyState::Absent,
        Ok(Some(value)) => match serde_json::from_value::<PolicySnapshot>(value) {
            Ok(snapshot) => PolicyState::Snapshot(snapshot),
            Err(error) => {
                tracing::warn!(%session, %error, "corrupt channel policy snapshot; failing closed");
                PolicyState::Corrupt
            }
        },
        Err(error) => {
            tracing::warn!(%session, %error, "unreadable channel policy state; failing closed");
            PolicyState::Corrupt
        }
    }
}

/// Whether `policy` lets `session` report (allows when deliberately absent,
/// fails closed on corrupt/unreadable state).
#[must_use]
pub const fn report_allowed(policy: PolicyState) -> bool {
    match policy {
        PolicyState::Snapshot(snapshot) => snapshot.report_allowed(),
        PolicyState::Absent => true,
        PolicyState::Corrupt => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    UnitLeader,
    UnitMember,
    Parent,
    Child,
}

fn recipient_role(team: &TeamState, mail: &MailMessage, recipient: &str) -> Option<(bool, Role)> {
    if let MailEndpoint::Channel(channel) = &mail.to
        && let Some(view) = team.channels.get(channel)
        && view.kind == ChannelKind::Group
    {
        let role = if view.unit.as_deref() == Some(recipient) {
            Role::UnitLeader
        } else {
            Role::UnitMember
        };
        return Some((true, role));
    }
    let sender = mail.from.as_str();
    let own_dm = match &mail.to {
        MailEndpoint::Handle(_) => false,
        MailEndpoint::Channel(channel) => team.channels.get(channel).is_some_and(|view| {
            view.kind == ChannelKind::Dm
                && view.members.len() == 2
                && view.members.contains(recipient)
                && view.members.contains(sender)
        }),
    };
    if !own_dm {
        return None;
    }
    if scope::parent_path(recipient) == Some(sender) {
        Some((false, Role::Child))
    } else if scope::parent_path(sender) == Some(recipient) {
        Some((false, Role::Parent))
    } else {
        None
    }
}

/// Whether `mail` wakes `recipient` under `policy`.
pub fn wakes(team: &TeamState, mail: &MailMessage, recipient: &str, policy: PolicyState) -> bool {
    if mail.from == scope::HARNESS_HANDLE {
        return true;
    }
    let Some((unit, role)) = recipient_role(team, mail, recipient) else {
        return false;
    };
    // The direct parent's own DM is the member's mandatory work address.
    if !unit && role == Role::Child {
        return true;
    }
    let snapshot = match policy {
        PolicyState::Snapshot(snapshot) => snapshot,
        PolicyState::Absent => return true,
        PolicyState::Corrupt => return false,
    };
    let bits = match role {
        Role::UnitLeader => snapshot.unit_leader,
        Role::UnitMember => snapshot.unit_member,
        Role::Parent => snapshot.dm_parent,
        Role::Child => snapshot.dm_child,
    };
    bits & BIT_RESIDENT_MAIL != 0 && bits & BIT_FOLLOW_UP != 0
}

/// Mail recipients of a `mail_sent`, excluding the sender.
fn recipients(team: &TeamState, from: &str, to: &MailEndpoint) -> Vec<String> {
    match to {
        MailEndpoint::Handle(handle) => vec![handle.clone()],
        MailEndpoint::Channel(channel) => team
            .channels
            .get(channel)
            .map(|view| {
                view.members
                    .iter()
                    .filter(|member| member.as_str() != from)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    }
}

impl Team {
    /// One `mail_sent` for this team: charge the message budget, count the
    /// work, and wake every slot it reaches (never the sender).
    pub(crate) async fn on_mail(&self, from: &str, to: &MailEndpoint) {
        let Some(supervisor) = self.supervisor() else {
            return;
        };
        let Ok(host) = supervisor.host() else { return };
        let exceeded = {
            let mut state = self.lock();
            if state.phase.killed() {
                return;
            }
            state.messages_used = state.messages_used.saturating_add(1);
            state.work_seq = state.work_seq.saturating_add(1);
            let limit = supervisor.limits().per_team_message_budget;
            limit != 0 && state.messages_used > limit
        };
        if exceeded {
            self.kill(Ending::Killed("per-team message budget exceeded".into()))
                .await;
            return;
        }
        let Ok(team) = crate::store::team(host.as_ref(), self.root).await else {
            return;
        };
        let handles = recipients(&team, from, to);
        let targets: Vec<(SessionId, String, Option<ActorClaim>)> = {
            let state = self.lock();
            handles
                .iter()
                .filter_map(|handle| {
                    let session = if handle == scope::ROOT_HANDLE {
                        self.root
                    } else {
                        team.roster.get(handle)?.session
                    };
                    let slot = state.slots.get(&session)?;
                    Some((session, slot.handle.clone(), slot.claim()))
                })
                .collect()
        };
        self.deliver(host.as_ref(), &team, targets).await;
    }

    /// After a bus lag: re-arm every slot with unconsumed deliverable mail.
    pub(crate) async fn recover(&self) {
        let Some(supervisor) = self.supervisor() else {
            return;
        };
        let Ok(host) = supervisor.host() else { return };
        let root_read_epoch = self.lock().mirror.dirty_epoch;
        let read = async {
            let projection = crate::store::projection(host.as_ref(), self.root).await?;
            Ok::<_, crate::runtime_types::HostError>((TeamState::of(&projection)?, projection))
        };
        let (team, projection) = match read.await {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(root = %self.root, %error, "inbox recovery could not read the team");
                return;
            }
        };
        let (targets, dirty_members) = {
            let mut state = self.lock();
            if state.phase.killed() {
                return;
            }
            state
                .mirror
                .sync_from_store(team.clone(), projection.last_seq, root_read_epoch);
            let dirty_members = state.mirror.dirty_member_sessions();
            state.routing_mail.retain(|seq| *seq > projection.last_seq);
            let targets = state
                .slots
                .iter()
                .map(|(session, slot)| (*session, slot.handle.clone(), slot.claim()))
                .collect();
            (targets, dirty_members)
        };
        for member_session in dirty_members {
            let member_read_epoch = self.lock().mirror.dirty_epoch;
            match crate::store::team_with_seq(host.as_ref(), member_session).await {
                Ok((member_team, member_seq)) => {
                    self.lock().mirror.sync_member_from_store(
                        member_session,
                        member_team,
                        member_seq.0,
                        member_read_epoch,
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        root = %self.root,
                        session = %member_session,
                        %error,
                        "event-gap recovery could not reload nested member projection"
                    );
                }
            }
        }
        self.notify_waiters();
        self.deliver(host.as_ref(), &team, targets).await;
        supervisor.retire_team(self);
    }

    async fn deliver(
        &self,
        host: &dyn HostRuntime,
        team: &TeamState,
        targets: Vec<(SessionId, String, Option<ActorClaim>)>,
    ) {
        let mut consumed = Vec::new();
        for (session, handle, claim) in targets {
            let policy = policy(host, session).await;
            let mut state = self.lock();
            let Some(slot) = state
                .slots
                .get_mut(&session)
                .filter(|slot| slot.claim() == claim)
            else {
                continue;
            };
            let len = team.inbox_len(&handle);
            slot.observed_inbox_len = slot.observed_inbox_len.max(len);
            let cursor = slot.cursor.max(team.cursor(&handle));
            if team
                .unread(&handle, cursor)
                .any(|mail| wakes(team, mail, &handle, policy))
            {
                slot.pending = true;
                slot.notify.notify_one();
            } else if !slot.pending && len > cursor {
                consumed.push((session, claim, handle, len));
            }
        }
        for (session, claim, handle, through) in consumed {
            if self
                .acknowledge(host, claim, &handle, through)
                .await
                .is_ok()
                && let Some(slot) = self
                    .lock()
                    .slots
                    .get_mut(&session)
                    .filter(|slot| slot.handle == handle && slot.claim() == claim)
            {
                slot.cursor = slot.cursor.max(through);
                if slot.activation.is_some() {
                    slot.notify.notify_one();
                }
            }
        }
    }

    /// Acknowledge `handle`'s inbox through `through` without a turn.
    pub(crate) async fn acknowledge(
        &self,
        host: &dyn HostRuntime,
        claim: Option<ActorClaim>,
        handle: &str,
        through: u64,
    ) -> Result<(), crate::runtime_types::HostError> {
        crate::store::commit(
            host,
            claim,
            Vec::new(),
            vec![(self.root, mail_consumed(self.root, handle, through))],
        )
        .await
        .map(drop)
    }
}

/// The inbox acknowledgement event emitted under `hya/multi-agent`'s own
/// namespace (both `hya/multi-agent` and `hya/agent-channels` reducers fold
/// `mail_consumed` from either bundle for backward compatibility).
pub fn mail_consumed(root: SessionId, handle: &str, through: u64) -> hya_bus::Event {
    hya_bus::Event::Extension {
        session: root,
        bundle: crate::model::BUNDLE_ID.to_owned(),
        kind: "mail_consumed".to_owned(),
        payload: serde_json::json!({ "handle": handle, "through": through }),
    }
}
