//! Mailbox delivery, channel queries,
//! unread-mail steering preparation, and team status for `hya/agent-channels`.
//!

use std::collections::HashSet;

use crate::mail::{ChannelKind, ChannelPolicySnapshot, MailKind};
use crate::model::{
    BUNDLE_CHANNELS, ChannelProjection, ExtensionEvent, RosterStatus, TeamProjection, scope,
    team_projection,
};
use hya_bus::{CallContext, CallError, Event, SessionId, wire::SessionFence};

use crate::mail::{
    ChannelHistoryRead, ChannelRow, MAIN_HANDLE, MemberStatusRow, SteeredMail, mail_preview,
};
use crate::policy::{BIT_SEND, allows_steer_message, channel_topology};
use crate::template::ChannelTemplateKind;

/// Canonical bundle id for `hya/agent-channels`.
pub const AGENT_CHANNELS_BUNDLE_ID: &str = BUNDLE_CHANNELS;
/// Service id registered with ABI v3.
pub const AGENT_CHANNELS_SERVICE_ID: &str = "agent-channels";

const MAX_LINEAGE_DEPTH: usize = 64;

/// Read-only inbox summary returned by the `GET /inbox` bundle API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxSummary {
    /// Acting agent's canonical handle.
    pub handle: String,
    /// Durable acknowledged cursor.
    pub cursor: u64,
    /// Total messages ever appended to this handle's inbox.
    pub total: usize,
    /// Unread incoming messages past `cursor`.
    pub unread: Vec<SteeredMail>,
}

/// Prepared unread-mail steer notice plus the inbox acknowledgement to stage
/// with the tool result.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedSteerNotice {
    /// Model-facing notice text to splice into the tool result, if any mail
    /// should be shown to the agent (`None` when only self-sent or
    /// policy-filtered messages need cursor advancement).
    pub notice: Option<String>,
    /// `mail_consumed` extension event for the team root's log.
    pub ack: Event,
    /// Host mail watermark read before the inbox snapshot.
    pub mark: u64,
    /// Whether incoming (non-self) unread mail was consumed.
    pub consumed_incoming: bool,
}

/// The mailbox queries and commands for a scoped host call.
pub struct AgentChannelsService;

impl AgentChannelsService {
    /// Whether `session`'s team root currently has any registered members or channels.
    ///
    /// # Errors
    /// Propagates host session-store or projection decode errors.
    pub async fn has_active_channels(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<bool, CallError> {
        let root = Self::team_root(runtime, session).await?;
        let projection = crate::rpc::read_team(runtime, root).await?;
        let team = team_projection(&projection)?;
        Ok(!team.roster.is_empty() || !team.channels.is_empty())
    }

    /// Resolve the team-root session by walking `parent` links.
    pub async fn team_root(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<SessionId, CallError> {
        let mut current = session;
        for _ in 0..MAX_LINEAGE_DEPTH {
            let Some(meta) =
                hya_bundle_native_v3::session::session_metadata(runtime, current).await?
            else {
                break;
            };
            match meta
                .parent
                .as_deref()
                .map(crate::rpc::parse_session)
                .transpose()?
            {
                Some(parent) if parent != current => current = parent,
                _ => break,
            }
        }
        Ok(current)
    }

    /// Resolve `session` to `(root, handle, team)` with a single read-only
    /// root-projection lookup. The root session is always `main`, even before
    /// `hya/multi-agent` registers any team member; read-only queries never
    /// emit events into another bundle's namespace.
    pub(crate) async fn resolve_team_handle(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<(SessionId, String, TeamProjection), CallError> {
        let root = Self::team_root(runtime, session).await?;
        let projection = crate::rpc::read_team(runtime, root).await?;
        let team = team_projection(&projection)?;
        if let Some(entry) = team.roster.values().find(|entry| entry.session == session) {
            return Ok((root, entry.handle.clone(), team));
        }
        if session == root {
            return Ok((root, MAIN_HANDLE.to_string(), team));
        }
        Err(hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT,
            "this agent has no team handle yet; it must be spawned as a team member to use the mailbox"
                .to_string(),
        ))
    }

    /// Resolve `session` to its canonical team handle (read-only).
    pub async fn resolve_handle(
        runtime: &CallContext<'_>,
        root: SessionId,
        session: SessionId,
    ) -> Result<String, CallError> {
        let projection = crate::rpc::read_team(runtime, root).await?;
        if let Some(entry) = team_projection(&projection)?
            .roster
            .values()
            .find(|entry| entry.session == session)
        {
            return Ok(entry.handle.clone());
        }
        if session == root {
            return Ok(MAIN_HANDLE.to_string());
        }
        Err(hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT,
            "this agent has no team handle yet; it must be spawned as a team member to use the mailbox"
                .to_string(),
        ))
    }

    /// List visible channels (group pipes + live-peer DMs) with unread counts.
    pub async fn list_channels(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<Vec<ChannelRow>, CallError> {
        let (_root, handle, team) = Self::resolve_team_handle(runtime, session).await?;
        let cursor = effective_cursor(&team, &handle);
        let unread_indices: HashSet<_> = team
            .inboxes
            .get(&handle)
            .into_iter()
            .flatten()
            .skip(usize::try_from(cursor).unwrap_or(usize::MAX))
            .copied()
            .filter(|&index| team.mail[index].from != handle)
            .collect();
        let mut rows = Vec::new();
        for (id, channel) in team.channels.iter() {
            if !channel.members.contains(&handle) {
                continue;
            }
            let unread = channel
                .log
                .iter()
                .filter(|index| unread_indices.contains(*index))
                .count();
            match channel.kind {
                ChannelKind::Group => rows.push(ChannelRow {
                    id: id.clone(),
                    kind: ChannelKind::Group,
                    can_speak: channel.unit.as_deref() == Some(handle.as_str()),
                    peer: None,
                    unread,
                }),
                ChannelKind::Dm => {
                    let peer = channel
                        .members
                        .iter()
                        .find(|member| *member != &handle)
                        .cloned();
                    let peer_live = peer
                        .as_ref()
                        .is_some_and(|peer| team.roster.contains_key(peer));
                    if peer_live {
                        rows.push(ChannelRow {
                            id: id.clone(),
                            kind: ChannelKind::Dm,
                            can_speak: true,
                            peer,
                            unread,
                        });
                    }
                }
            }
        }
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(rows)
    }

    /// Direct-child liveness rows for the acting agent (ADR-0002).
    pub async fn team_status(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<Vec<MemberStatusRow>, CallError> {
        let (_root, handle, team) = Self::resolve_team_handle(runtime, session).await?;
        let now = u64::try_from(hya_bus::now_millis()).unwrap_or(0);
        let mut rows = Vec::new();
        for (path, entry) in team.roster.iter() {
            if scope::parent_path(path) != Some(handle.as_str()) {
                continue;
            }
            rows.push(MemberStatusRow {
                handle: path.clone(),
                status: roster_status_label(entry.status).to_string(),
                last_active_seconds: (entry.heartbeat_ms > 0)
                    .then(|| now.saturating_sub(entry.heartbeat_ms) / 1_000),
            });
        }
        rows.sort_by(|left, right| left.handle.cmp(&right.handle));
        Ok(rows)
    }

    /// Read-only inbox overview for bundle API consumers (never consumes unread mail).
    pub async fn inbox_summary(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<InboxSummary, CallError> {
        let (_root, handle, team) = Self::resolve_team_handle(runtime, session).await?;
        let cursor = effective_cursor(&team, &handle);
        let total = team.inboxes.get(&handle).map_or(0, Vec::len);
        let unread = team
            .unread_incoming_mail(&handle, cursor)
            .map(|message| SteeredMail {
                from: message.from.clone(),
                body: message.body.clone(),
                channel: message.to.channel().map(str::to_string),
            })
            .collect();
        Ok(InboxSummary {
            handle,
            cursor,
            total,
            unread,
        })
    }

    /// Read one channel's recent history WITHOUT advancing the caller's inbox cursor
    /// (for read-only UI/API inspection).
    pub async fn peek_channel_history(
        runtime: &CallContext<'_>,
        session: SessionId,
        channel: &str,
        last: Option<usize>,
    ) -> Result<ChannelHistoryRead, CallError> {
        let (_root, handle, team) = Self::resolve_team_handle(runtime, session).await?;
        let (normalized, channel_state, warning) = resolve_channel_read(&team, &handle, channel)?;
        let last_n = last.unwrap_or(20).clamp(1, 100);
        let messages = recent_channel_messages(&team, &channel_state, last_n);
        let cursor = effective_cursor(&team, &handle);
        let unread_remaining = team.unread_incoming_mail(&handle, cursor).count();
        Ok(ChannelHistoryRead {
            channel: normalized,
            messages,
            unread_remaining,
            warning,
        })
    }

    /// Read one channel's recent history for the acting agent (ADR-0016 `channel://`
    /// read), marking the caller's current inbox as seen.
    pub async fn read_channel_history(
        runtime: &CallContext<'_>,
        actor_claim: Option<SessionFence>,
        session: SessionId,
        channel: &str,
        last: Option<usize>,
    ) -> Result<ChannelHistoryRead, CallError> {
        // Taken before the projection snapshot: mail arriving later stays owed.
        let mark = crate::team_contract::mail_mark(runtime, session).await?;
        let (root, handle, team) = Self::resolve_team_handle(runtime, session).await?;
        let (normalized, channel_state, warning) = resolve_channel_read(&team, &handle, channel)?;
        let last_n = last.unwrap_or(1).clamp(1, 50);
        let messages = recent_channel_messages(&team, &channel_state, last_n);
        let inbox_len = team
            .inboxes
            .get(&handle)
            .map_or(0, |inbox| inbox.len() as u64);
        let cursor = effective_cursor(&team, &handle);
        let mut unread = team.unread_incoming_mail(&handle, cursor).peekable();
        let incoming = unread.peek().is_some();
        let showed_all_unread = unread.all(|unread| {
            messages
                .iter()
                .any(|(from, body)| *from == unread.from && *body == unread.body)
        });
        drop(unread);
        if cursor < inbox_len {
            append_extension(
                runtime,
                root,
                ExtensionEvent::MailConsumed {
                    session: root,
                    handle: handle.clone(),
                    through: inbox_len,
                },
                actor_claim,
            )
            .await?;
            if showed_all_unread && let Some(mark) = mark {
                crate::team_contract::mail_consumed(runtime, session, mark, incoming).await;
            }
        }
        Ok(ChannelHistoryRead {
            channel: normalized,
            messages,
            unread_remaining: 0,
            warning,
        })
    }

    /// Inspect `session`'s durable inbox past its acknowledged cursor and prepare
    /// an in-turn `[NEW MAIL]` steer notice plus its `mail_consumed` acknowledgement.
    ///
    /// Returns `Ok(None)` when `session` is not registered on a team roster or
    /// has no unread entries past its durable cursor.
    pub async fn prepare_unread_steer(
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<Option<PreparedSteerNotice>, CallError> {
        let Ok(root) = Self::team_root(runtime, session).await else {
            return Ok(None);
        };
        let mark = crate::team_contract::mail_mark(runtime, session)
            .await?
            .unwrap_or(0);
        let projection = crate::rpc::read_team(runtime, root).await?;
        let team = team_projection(&projection)?;
        let Some(entry) = team.roster.values().find(|entry| entry.session == session) else {
            return Ok(None);
        };
        let handle = entry.handle.clone();
        let baseline = entry.resident_work.map_or(entry.resident_cursor, |work| {
            entry.resident_cursor.max(work.inbox_through)
        });
        let Some(inbox) = team.inboxes.get(&handle) else {
            return Ok(None);
        };
        let through = baseline.max(inbox.len() as u64);
        if through <= baseline {
            return Ok(None);
        }
        let policy = crate::team_contract::policy(runtime, session).await?;
        let (_, channel_roles) = channel_topology(&team, &handle);
        let consumed_incoming = team
            .unread_incoming_mail(&handle, baseline)
            .next()
            .is_some();
        let shown: Vec<SteeredMail> = team
            .unread_incoming_mail(&handle, baseline)
            .filter(|message| {
                allows_steer_message(policy, &channel_roles, &message.from, &message.to)
            })
            .map(|message| SteeredMail {
                from: message.from.clone(),
                body: message.body.clone(),
                channel: message.to.channel().map(str::to_string),
            })
            .collect();
        let ack = ExtensionEvent::MailConsumed {
            session: root,
            handle,
            through,
        }
        .into_event();
        let notice = if shown.is_empty() {
            None
        } else {
            Some(format_steer_notice(&shown))
        };
        Ok(Some(PreparedSteerNotice {
            notice,
            ack,
            mark,
            consumed_incoming,
        }))
    }
}

/// Format one or more steered messages into the model-facing `[NEW MAIL]` footer.
#[must_use]
pub fn format_steer_notice(shown: &[SteeredMail]) -> String {
    let mut notice = String::from("\n\n--- [NEW MAIL · answer or acknowledge via dm] ---");
    for mail in shown {
        let body = mail_preview(&mail.body);
        let channel = mail
            .channel
            .as_ref()
            .map_or(String::new(), |id| format!(" @{id}"));
        notice.push_str(&format!("\n[mail from {}{channel}] {}", mail.from, body));
    }
    notice.push_str("\n(history: read channel://<id>?last=N · unread overview: list_channel)");
    notice
}

pub(crate) enum MailAuthOutcome {
    Allowed { kind: MailKind, recipients: usize },
    ReviveDirectChild { target: String },
}

/// Authorize mail from `from` on channel `key`. Members in `fenced` take
/// their fences in the caller's own batch: they count as fenced.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn authorize_channel_mail(
    runtime: &CallContext<'_>,
    root: SessionId,
    team: &TeamProjection,
    from: &str,
    key: &str,
    kind: MailKind,
    policy: Option<ChannelPolicySnapshot>,
    fenced: &[SessionId],
) -> Result<MailAuthOutcome, CallError> {
    if from != scope::ROOT_HANDLE && !team.roster.contains_key(from) {
        return Err(mail_rejected(from, key, "sender is not on the live roster"));
    }
    let state = team
        .channels
        .get(key)
        .ok_or_else(|| mail_rejected(from, key, "channel does not exist"))?;
    if !state.members.contains(from) {
        return Err(mail_rejected(from, key, "sender is not a channel member"));
    }
    let group = state.kind == ChannelKind::Group;
    if group && state.unit.as_deref() != Some(from) {
        return Err(mail_rejected(
            from,
            key,
            "only the unit leader may announce",
        ));
    }
    let bits = policy.map(|policy| {
        if group {
            policy.unit_leader
        } else if state
            .members
            .iter()
            .any(|peer| scope::parent_path(peer) == Some(from))
        {
            policy.dm_parent
        } else {
            policy.dm_child
        }
    });
    if bits.is_some_and(|bits| bits & BIT_SEND == 0) {
        return Err(mail_rejected(from, key, "direction denied by policy"));
    }
    if !group {
        for peer in state.members.iter().filter(|peer| peer.as_str() != from) {
            if team.archived.contains_key(peer) && !team.roster.contains_key(peer) {
                if scope::parent_path(peer) == Some(from) {
                    return Ok(MailAuthOutcome::ReviveDirectChild {
                        target: peer.clone(),
                    });
                }
                return Err(mail_rejected(
                    from,
                    key,
                    "archived recipient is not a direct child",
                ));
            }
        }
        for member in &state.members {
            if !team.mail_recipient_is_live(member) {
                return Err(mail_rejected(from, key, "recipient is stopped or terminal"));
            }
            if let Some(entry) = team.roster.get(member)
                && entry.session != root
                && entry.mode.is_resident()
                && !fenced.contains(&entry.session)
            {
                let claim = crate::rpc::read_claim(runtime, entry.session).await?;
                if claim.is_none() {
                    return Err(mail_rejected(
                        from,
                        key,
                        "recipient has no active actor claim",
                    ));
                }
            }
        }
    }
    let recipients = state
        .members
        .iter()
        .filter(|member| team.mail_recipient_is_live(member))
        .count();
    let kind = if group { MailKind::Announcement } else { kind };
    Ok(MailAuthOutcome::Allowed { kind, recipients })
}

pub(crate) async fn append_extension(
    runtime: &CallContext<'_>,
    session: SessionId,
    event: ExtensionEvent,
    actor_claim: Option<SessionFence>,
) -> Result<hya_bus::Envelope, CallError> {
    crate::rpc::append_batch(runtime, session, None, actor_claim, [event.into_event()])
        .await?
        .pop()
        .ok_or_else(|| {
            hya_bundle_native_v3::error(
                hya_bus::status::STATUS_INTERNAL,
                "mail append returned no envelope",
            )
        })
}

fn effective_cursor(team: &TeamProjection, handle: &str) -> u64 {
    team.roster
        .get(handle)
        .map_or(0, |entry| entry.resident_cursor)
}

fn resolve_channel_read(
    team: &TeamProjection,
    handle: &str,
    channel: &str,
) -> Result<(String, ChannelProjection, Option<String>), CallError> {
    let normalized = channel.trim().trim_start_matches('#');
    let mut warning = (normalized != channel)
        .then(|| format!("normalized channel id `{channel}` → `{normalized}`"));
    let (normalized, channel_state) = match team.channels.get(normalized) {
        Some(state) if state.members.contains(handle) => (normalized.to_string(), state.clone()),
        Some(_) => return Err(unknown_channel(team, handle, normalized)),
        None => {
            let Some((id, state)) = dm_with_handle(team, handle, normalized) else {
                return Err(unknown_channel(team, handle, normalized));
            };
            let alias = format!(
                "`#{normalized}` is a member handle, not a channel: showing your DM with it, `{id}` (read it as `read channel://{id}`)"
            );
            warning = Some(match warning {
                Some(earlier) => format!("{earlier}; {alias}"),
                None => alias,
            });
            (id, state)
        }
    };
    Ok((normalized, channel_state, warning))
}

fn recent_channel_messages(
    team: &TeamProjection,
    channel_state: &ChannelProjection,
    last_n: usize,
) -> Vec<(String, String)> {
    channel_state
        .log
        .iter()
        .rev()
        .take(last_n)
        .map(|index| {
            let message = &team.mail[*index];
            (message.from.clone(), message.body.clone())
        })
        .collect()
}

fn dm_with_handle(
    team: &TeamProjection,
    caller: &str,
    raw: &str,
) -> Option<(String, ChannelProjection)> {
    let id = team.resolve_dm(caller, raw)?;
    let state = team.channels.get(&id)?.clone();
    Some((id, state))
}

fn unknown_channel(team: &TeamProjection, caller: &str, raw: &str) -> CallError {
    const LISTED: usize = 8;
    let mut mine: Vec<String> = team
        .channels
        .iter()
        .filter(|(_, channel)| channel.members.iter().any(|member| member == caller))
        .map(|(id, channel)| {
            let peer = (channel.kind == ChannelKind::Dm)
                .then(|| channel.members.iter().find(|member| *member != caller))
                .flatten();
            match peer {
                Some(peer) => format!("`{id}` (DM with {peer})"),
                None => format!("`{id}`"),
            }
        })
        .collect();
    mine.sort();
    let more = mine.len().saturating_sub(LISTED);
    mine.truncate(LISTED);
    let yours = if mine.is_empty() {
        "you have no channels".to_string()
    } else if more > 0 {
        format!("your channels: {} and {more} more", mine.join(", "))
    } else {
        format!("your channels: {}", mine.join(", "))
    };
    hya_bundle_native_v3::error(
        hya_bus::status::STATUS_INVALID_ARGUMENT,
        format!(
            "unknown channel `#{raw}`; {yours}. Read one with `read channel://<id>`; `list_channel` lists them with unread counts."
        ),
    )
}

pub(crate) fn mail_rejected(sender: &str, channel: &str, reason: &str) -> CallError {
    hya_bundle_native_v3::error(
        hya_bus::status::STATUS_INVALID_ARGUMENT,
        format!("mail authorization rejected for `{sender}` on `{channel}`: {reason}"),
    )
}

fn roster_status_label(status: RosterStatus) -> &'static str {
    match status {
        RosterStatus::Idle => "idle",
        RosterStatus::Busy => "busy",
        RosterStatus::Done => "done",
        RosterStatus::Failed => "failed",
    }
}

/// Validate that `kind` is allowed for a channel send when using `ChannelTemplateKind`.
#[must_use]
pub const fn channel_kind_template(kind: ChannelKind) -> ChannelTemplateKind {
    match kind {
        ChannelKind::Group => ChannelTemplateKind::Unit,
        ChannelKind::Dm => ChannelTemplateKind::ParentDm,
    }
}
