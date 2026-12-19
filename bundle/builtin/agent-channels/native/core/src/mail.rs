//! Mail address, channel id, preview, channel row, and channel history types for
//! `hya/agent-channels` (ADR-0001, ADR-0016, ADR-0039).

use serde::{Deserialize, Serialize};

use crate::model::scope;

/// A request alias or persisted mailbox target.
///
/// Adjacently tagged so the wire form is unambiguous and self-describing:
/// `{"kind":"handle","id":"reviewer-lappland"}` / `{"kind":"channel","id":"build"}`.
/// Channel ids are stored without the leading `#`; the `#` is a UI/address
/// convention parsed at the tool boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum MailEndpoint {
    /// A handle alias in requests; only harness notices persist this variant.
    Handle(String),
    /// A channel id; every eligible subscriber receives the message.
    Channel(String),
}

impl MailEndpoint {
    /// Parse an address string as written by a model: a leading `#` marks a
    /// channel, anything else is a handle. Surrounding whitespace is trimmed and
    /// the `#` prefix is stripped from the stored channel id.
    #[must_use]
    pub fn parse(addr: &str) -> Self {
        let addr = addr.trim();
        match addr.strip_prefix('#') {
            Some(channel) => MailEndpoint::Channel(channel.to_string()),
            None => MailEndpoint::Handle(addr.to_string()),
        }
    }

    /// The channel id if this address is a channel, else `None`.
    #[must_use]
    pub fn channel(&self) -> Option<&str> {
        match self {
            MailEndpoint::Channel(name) => Some(name),
            MailEndpoint::Handle(_) => None,
        }
    }

    /// The handle if this address is a direct handle, else `None`.
    #[must_use]
    pub fn handle(&self) -> Option<&str> {
        match self {
            MailEndpoint::Handle(name) => Some(name),
            MailEndpoint::Channel(_) => None,
        }
    }
}

/// The intent of a message, carried for rendering/policy (parity with the old
/// `MailKind`). `Announcement` marks channel-wide notices; `Message` is the
/// default 1:1/channel chatter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailKind {
    /// Ordinary 1:1 or channel chatter (default when kind is omitted).
    #[default]
    Message,
    /// Channel-wide notice; render/policy may treat it as higher priority than chatter.
    Announcement,
}

impl MailKind {
    /// Parse a model-supplied kind string, defaulting to [`MailKind::Message`]
    /// for empty/unknown input so a missing `kind` is never an error.
    #[must_use]
    pub fn parse(kind: &str) -> Self {
        match kind.trim().to_ascii_lowercase().as_str() {
            "announcement" | "announce" => MailKind::Announcement,
            _ => MailKind::Message,
        }
    }
}

/// Scheduling-plane channel kinds (ADR-0016).
///
/// A minted id is its own canonical key (globally unique within a team root),
/// unlike legacy unit-qualified channel names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// Leader-only broadcast pipe for one unit (`announce-{8}`).
    #[default]
    Group,
    /// Persistent two-member vertical pair channel (`DM-{8}`).
    Dm,
}

/// Length of the random suffix in a minted channel id.
pub const CHANNEL_RANDOM_LEN: usize = 8;

const GROUP_CHANNEL_PREFIX: &str = "announce-";
const DM_CHANNEL_PREFIX: &str = "DM-";

/// Alphabet for minted channel ids: 62 ASCII letters+digits, sampled without
/// bias by rejecting `248..=255` (same scheme as `hysec_` session suffixes).
const CHANNEL_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Mint one channel id as an event fact (ADR-0016): `announce-{8}` for a unit
/// group channel, `DM-{8}` for a vertical pair channel. The id is stored
/// without the leading `#`; collisions are the caller's to re-mint against the
/// team-root channel table.
#[must_use]
pub fn mint_channel_id(kind: ChannelKind) -> String {
    let prefix = match kind {
        ChannelKind::Group => GROUP_CHANNEL_PREFIX,
        ChannelKind::Dm => DM_CHANNEL_PREFIX,
    };
    let mut id = String::with_capacity(prefix.len() + CHANNEL_RANDOM_LEN);
    id.push_str(prefix);
    let mut entropy = [0u8; 16];
    fill_os_random(&mut entropy);
    let mut idx = 0usize;
    while id.len() < prefix.len() + CHANNEL_RANDOM_LEN {
        if idx >= entropy.len() {
            fill_os_random(&mut entropy);
            idx = 0;
        }
        let byte = entropy[idx];
        idx += 1;
        if byte < 248 {
            id.push(CHANNEL_ALPHABET[(byte as usize) % CHANNEL_ALPHABET.len()] as char);
        }
    }
    id
}

/// Whether `key` is a minted channel id (`announce-{8}` / `DM-{8}`) and hence
/// its own canonical channel key — never unit-qualified, never joinable.
#[must_use]
pub fn is_minted_channel_id(key: &str) -> bool {
    let Some((prefix, suffix)) = key
        .strip_prefix(GROUP_CHANNEL_PREFIX)
        .map(|suffix| (GROUP_CHANNEL_PREFIX, suffix))
        .or_else(|| {
            key.strip_prefix(DM_CHANNEL_PREFIX)
                .map(|suffix| (DM_CHANNEL_PREFIX, suffix))
        })
    else {
        return false;
    };
    let _ = prefix;
    suffix.len() == CHANNEL_RANDOM_LEN && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn fill_os_random(dest: &mut [u8]) {
    use rand_core::{OsRng, RngCore, TryRngCore};
    OsRng.unwrap_err().fill_bytes(dest);
}

/// Actor-specific channel capability snapshot captured from an admitted turn binding.
pub use hya_bundle_team_contract::ChannelPolicySnapshot;

/// Maximum preview character length for mail bodies in steer notices and `wait`.
pub const MAIL_PREVIEW_CHARS: usize = 600;

/// Stable canonical handle for a team's root/main agent.
pub const MAIN_HANDLE: &str = scope::ROOT_HANDLE;

/// One `channel://` read result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelHistoryRead {
    /// Channel id that was read (after normalization).
    pub channel: String,
    /// Newest-first `(from, body)` pairs.
    pub messages: Vec<(String, String)>,
    /// Unread messages remaining in the caller's inbox after this read.
    pub unread_remaining: usize,
    /// Set when the caller's id spelling was normalized or resolved via a
    /// member-handle DM alias.
    pub warning: Option<String>,
}

/// One row of `list_channel`: what the acting agent can see. Group channels
/// never expose a member list (ADR-0016); DM channels always name their peer.
#[derive(Clone, Debug)]
pub struct ChannelRow {
    /// Channel id (`announce-{8}` / `DM-{8}`).
    pub id: String,
    /// Group broadcast pipe or DM pair.
    pub kind: ChannelKind,
    /// Whether the acting agent may post (group: unit leader only; dm: yes).
    pub can_speak: bool,
    /// DM peer identity; `None` for group channels.
    pub peer: Option<String>,
    /// Unread message count for the acting agent.
    pub unread: usize,
}

/// One team row of `list_channel`: a direct child's live status and harness
/// heartbeat freshness, so the parent can tell a busy child that is really
/// progressing (fresh heartbeat) from one that has stalled.
#[derive(Clone, Debug)]
pub struct MemberStatusRow {
    /// Canonical handle of the direct child.
    pub handle: String,
    /// Live roster status: `idle` / `busy` / `done` / `failed`.
    pub status: String,
    /// Seconds since the child's last harness-observed activity; `None` when
    /// no heartbeat was ever observed.
    pub last_active_seconds: Option<u64>,
}

/// One steered unread message: sender, body, and the channel it arrived through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteeredMail {
    /// Sender canonical handle.
    pub from: String,
    /// Message body.
    pub body: String,
    /// Channel id the message was delivered through (`DM-{8}` / `announce-{8}`);
    /// `None` for harness notices.
    pub channel: Option<String>,
}

/// Bound a mail body to [`MAIL_PREVIEW_CHARS`] characters with a trailing `…`.
#[must_use]
pub fn mail_preview(text: &str) -> String {
    match text.char_indices().nth(MAIL_PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn endpoint_parse_and_json_round_trip() {
        let cases = [
            ("reviewer-3", MailEndpoint::Handle("reviewer-3".to_string())),
            (" #build ", MailEndpoint::Channel("build".to_string())),
        ];
        for (raw, expected) in cases {
            assert_eq!(MailEndpoint::parse(raw), expected);
            let json = serde_json::to_string(&expected).unwrap();
            let back: MailEndpoint = serde_json::from_str(&json).unwrap();
            assert_eq!(expected, back);
        }
    }

    #[test]
    fn kind_parse_defaults_to_message() {
        assert_eq!(MailKind::parse("announcement"), MailKind::Announcement);
        assert_eq!(MailKind::parse(""), MailKind::Message);
        assert_eq!(MailKind::parse("whatever"), MailKind::Message);
    }

    /// Minted channel ids follow the plane spec (ADR-0016): `announce-{8}` /
    /// `DM-{8}` over `[A-Za-z0-9]`, effectively unique, and recognized as their
    /// own canonical keys.
    #[test]
    fn minted_channel_ids_match_the_plane_spec() {
        use std::collections::BTreeSet;
        for kind in [ChannelKind::Group, ChannelKind::Dm] {
            let prefix = match kind {
                ChannelKind::Group => "announce-",
                ChannelKind::Dm => "DM-",
            };
            let mut seen = BTreeSet::new();
            for _ in 0..64 {
                let id = mint_channel_id(kind);
                let suffix = id
                    .strip_prefix(prefix)
                    .unwrap_or_else(|| panic!("minted id {id} must carry the {prefix} prefix"));
                assert_eq!(suffix.len(), CHANNEL_RANDOM_LEN, "suffix length in {id}");
                assert!(
                    suffix.bytes().all(|b| b.is_ascii_alphanumeric()),
                    "suffix charset in {id}"
                );
                assert!(is_minted_channel_id(&id), "self-recognition of {id}");
                seen.insert(id);
            }
            assert_eq!(seen.len(), 64, "minted ids must be effectively unique");
        }
        assert!(!is_minted_channel_id("announce-short"), "too short");
        assert!(!is_minted_channel_id("announce-aB12Cd34x"), "too long");
        assert!(!is_minted_channel_id("announce-aB1!Cd34"), "bad charset");
        assert!(!is_minted_channel_id("build"), "legacy name");
        assert!(
            !is_minted_channel_id("main#announce-aB12Cd34"),
            "qualified key"
        );
    }

    /// Wire form is snake_case; a missing `kind` on an old log defaults to the
    /// group interpretation, which is what legacy unit channels were.
    #[test]
    fn channel_kind_round_trips_snake_case_and_defaults_to_group() {
        assert_eq!(
            serde_json::to_string(&ChannelKind::Group).unwrap(),
            "\"group\""
        );
        assert_eq!(serde_json::to_string(&ChannelKind::Dm).unwrap(), "\"dm\"");
        let back: ChannelKind = serde_json::from_str("\"dm\"").unwrap();
        assert_eq!(back, ChannelKind::Dm);
        assert_eq!(ChannelKind::default(), ChannelKind::Group);
    }
}
