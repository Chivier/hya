//! Shared pure-data contract between `hya/multi-agent` and `hya/agent-channels`.
//!
//! Keeps transient state keys, BundleApi paths, hook point identifiers, policy
//! bitflags, and snapshot wire schemas in one place so the two native bundles
//! can never drift out of sync while remaining free of runtime cross-linkage.

use serde::{Deserialize, Serialize};

/// Canonical bundle id of `hya/multi-agent`.
pub const MULTI_AGENT_BUNDLE_ID: &str = "hya/multi-agent";
/// Canonical bundle id of `hya/agent-channels`.
pub const AGENT_CHANNELS_BUNDLE_ID: &str = "hya/agent-channels";

/// Transient `(hya/multi-agent, root, key)`: handles the user stopped.
pub const USER_STOPPED_KEY: &str = "user_stopped";
/// Transient `(hya/multi-agent, session, key)`: the team's work counter.
pub const MAIL_MARK_KEY: &str = "mail_mark";
/// Transient `(hya/agent-channels, session, key)`: `{mark, incoming}`,
/// written when the session consumed mail in-turn.
pub const MAIL_CONSUMED_KEY: &str = "mail_consumed";
/// Live event carrying the post-commit mail acknowledgement to the team supervisor.
pub const MAIL_CONSUMED_NOTICE_KIND: &str = "mail_consumed_notice";
/// Transient `(hya/agent-channels, session, key)`: the session's channel
/// policy snapshot `{unit_leader, unit_member, dm_parent, dm_child}`.
pub const CHANNEL_POLICY_KEY: &str = "channel_policy";

/// `hya/agent-channels` session-scoped endpoint sending mail as the session:
/// body `{to, kind, body}` (`user_steer: true` passes a user stop), or
/// `{to, body, harness: true}` for a harness notice to a live member of the
/// session's team; reply `{from, to, recipients}`.
pub const SEND_PATH: &str = "/send";

/// `hya/agent-channels` session-scoped endpoint deciding mail as the session
/// without sending it: body `{pending, mails}` (`pending`: roster entries
/// the caller's batch registers with their fences; `mails`: `/send`
/// bodies), reply `{events, expect, replies}` for the caller's own `append_batch`.
pub const SEND_PREPARE_PATH: &str = "/send/prepare";

/// `hya/multi-agent` session-scoped endpoint reviving an archived member:
/// body `{handle, channel, mail}`, reply `{revived, sent}`.
pub const REVIVE_PATH: &str = "/members/revive";

/// Local name of the spawn hook point `hya/multi-agent` declares.
pub const SPAWN_POINT_NAME: &str = "spawn";
/// Fully qualified name of the spawn hook point (`{parent, child}`).
pub const SPAWN_POINT: &str = "hya/multi-agent:spawn";

/// Channel policy bit: `send`.
pub const BIT_SEND: u8 = 1 << 0;
/// Channel policy bit: `report`.
pub const BIT_REPORT: u8 = 1 << 1;
/// Channel policy bit: `steer`.
pub const BIT_STEER: u8 = 1 << 2;
/// Channel policy bit: `follow_up`.
pub const BIT_FOLLOW_UP: u8 = 1 << 3;
/// Channel policy bit: `resident_mail`.
pub const BIT_RESIDENT_MAIL: u8 = 1 << 4;

/// A session's per-role channel policy bits published by `hya/agent-channels`
/// at turn admission and consumed by both `hya/agent-channels` and
/// `hya/multi-agent`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelPolicySnapshot {
    /// Unit leader bits.
    pub unit_leader: u8,
    /// Unit member bits.
    pub unit_member: u8,
    /// Parent DM endpoint bits.
    pub dm_parent: u8,
    /// Child DM endpoint bits.
    pub dm_child: u8,
}

impl ChannelPolicySnapshot {
    /// Whether this snapshot allows the member to report to its parent.
    #[must_use]
    pub const fn report_allowed(&self) -> bool {
        self.dm_child & BIT_REPORT != 0
    }
}

/// Transient notice written under [`MAIL_CONSUMED_KEY`] when a session reads
/// mail in-turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailConsumedNotice {
    /// Team work counter observed before reading the channel.
    pub mark: u64,
    /// Whether at least one unread incoming message was seen.
    pub incoming: bool,
}
