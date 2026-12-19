//! Shared pure-data contract between `hya/multi-agent` and `hya/agent-channels`,
//! re-exported from `hya-bundle-team-contract`.

pub use hya_bundle_team_contract::{
    AGENT_CHANNELS_BUNDLE_ID, BIT_FOLLOW_UP, BIT_REPORT, BIT_RESIDENT_MAIL, BIT_SEND, BIT_STEER,
    CHANNEL_POLICY_KEY, ChannelPolicySnapshot, MAIL_CONSUMED_KEY, MAIL_MARK_KEY,
    MULTI_AGENT_BUNDLE_ID, MailConsumedNotice, REVIVE_PATH, SEND_PATH, SEND_PREPARE_PATH,
    SPAWN_POINT, SPAWN_POINT_NAME, USER_STOPPED_KEY,
};
