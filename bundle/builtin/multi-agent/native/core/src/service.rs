//! The bundle's registered [`NativeService`] and the team reads its tools
//! and endpoints share (member rows, archived-child search, team root).
//!
//! All host interactions flow exclusively through `Arc<dyn HostRuntime>`.

use std::sync::Arc;

use crate::runtime_types::{HostError, HostRuntime};
use hya_bus::SessionId;

use crate::claims::MULTI_AGENT_BUNDLE_ID;
use crate::model::{ArchivedEntry, MemberProjection, RosterEntry, TeamState, scope};

/// Canonical service id exported to the host.
pub const MULTI_AGENT_SERVICE_ID: &str = "multi-agent";

const MAX_LINEAGE_DEPTH: usize = 64;

/// Snapshot returned by `GET /members` for a session and its team.
#[derive(Clone, Debug, PartialEq)]
pub struct MembersSnapshot {
    /// Queried session id.
    pub session: SessionId,
    /// Owning team root session id.
    pub root: SessionId,
    /// Spawned member rows recorded on `session`'s log.
    pub members: Vec<MemberProjection>,
    /// Live team roster entries on `root`.
    pub roster: Vec<RosterEntry>,
    /// Archived team entries on `root`.
    pub archived: Vec<ArchivedEntry>,
}

/// One row of `search_agent`: an archived direct child's handoff digest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchivedAgentRow {
    /// Canonical handle the agent had while live.
    pub handle: String,
    /// Agent type / stable id.
    pub agent_type: String,
    /// Session id string.
    pub session: String,
    /// `Goal` section digest of the latest handoff.
    pub goal: String,
    /// `Pending tasks` section digest.
    pub pending: String,
    /// Whether the handoff was degraded (or is missing).
    pub degraded: bool,
}

/// Resolve `(team_root, depth)` for `session` by walking parent links.
pub async fn session_lineage(
    runtime: &dyn HostRuntime,
    session: SessionId,
) -> Result<(SessionId, u32), HostError> {
    let mut current = session;
    let mut depth: u32 = 0;
    for _ in 0..MAX_LINEAGE_DEPTH {
        let Some(meta) = runtime.session_store().session_metadata(current).await? else {
            break;
        };
        match meta.parent {
            Some(parent) if parent != current => {
                current = parent;
                depth = depth.saturating_add(1);
            }
            _ => break,
        }
    }
    Ok((current, depth))
}

/// Resolve the team root session id for `session`.
pub async fn team_root(
    runtime: &dyn HostRuntime,
    session: SessionId,
) -> Result<SessionId, HostError> {
    Ok(session_lineage(runtime, session).await?.0)
}

/// Read folded subagent members, live team roster, and archived entries for `session`.
pub async fn list_members(
    runtime: &dyn HostRuntime,
    session: SessionId,
) -> Result<MembersSnapshot, HostError> {
    if !runtime.session_store().session_exists(session).await? {
        return Err(HostError::NotFound(format!("session not found: {session}")));
    }
    let root = team_root(runtime, session).await?;
    let session_proj = runtime.session_store().read_projection(session).await?;
    let session_team = TeamState::of(&session_proj)?;
    let (members, roster, archived) = if root == session {
        (
            session_team.members.as_ref().clone(),
            session_team.roster.values().cloned().collect(),
            session_team.archived.values().cloned().collect(),
        )
    } else {
        let root_proj = runtime.session_store().read_projection(root).await?;
        let root_team = TeamState::of(&root_proj)?;
        (
            session_team.members.as_ref().clone(),
            root_team.roster.values().cloned().collect(),
            root_team.archived.values().cloned().collect(),
        )
    };
    Ok(MembersSnapshot {
        session,
        root,
        members,
        roster,
        archived,
    })
}

/// `search_agent` rows (ADR-0015 §7): `session`'s own archived DIRECT
/// children, digested from each child's latest handoff and filtered by a
/// case-insensitive `query` over goal, pending tasks, and agent type (empty
/// lists all). Sorted by handle.
pub async fn search_archived(
    runtime: &dyn HostRuntime,
    session: SessionId,
    query: &str,
) -> Result<Vec<ArchivedAgentRow>, HostError> {
    let store = runtime.session_store();
    let root = team_root(runtime, session).await?;
    let team = TeamState::of(&*store.read_projection(root).await?)?;
    let handle = match team.roster.values().find(|entry| entry.session == session) {
        Some(entry) => entry.handle.as_str(),
        None if session == root => scope::ROOT_HANDLE,
        None => {
            return Err(HostError::InvalidInput(
                "this agent has no team handle yet; it must be spawned as a team member to search archived agents"
                    .to_string(),
            ));
        }
    };
    let needle = query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();
    for (path, entry) in team.archived.iter() {
        if scope::parent_path(path) != Some(handle) {
            continue;
        }
        let child = store.read_projection(entry.session).await?;
        let (goal, pending, degraded) = match TeamState::of(&child)?.handoff {
            Some(handoff) => (
                handoff_section(&handoff.doc, "Goal"),
                handoff_section(&handoff.doc, "Pending tasks"),
                handoff.degraded,
            ),
            None => ("(no handoff)".to_string(), String::new(), true),
        };
        if !needle.is_empty()
            && !format!("{goal} {pending} {}", entry.agent_type)
                .to_ascii_lowercase()
                .contains(&needle)
        {
            continue;
        }
        rows.push(ArchivedAgentRow {
            handle: path.clone(),
            agent_type: entry.agent_type.as_str().to_string(),
            session: entry.session.to_string(),
            goal,
            pending,
            degraded,
        });
    }
    // `archived` is a BTreeMap keyed by handle, so rows are already sorted.
    Ok(rows)
}

/// One numbered section's text (heading name first) from a six-section
/// handoff document, capped at 200 chars.
fn handoff_section(doc: &str, heading: &str) -> String {
    let mut take = false;
    let mut out = String::new();
    for line in doc.lines() {
        let trimmed = line.trim_start();
        let numbered = trimmed
            .split_once(". ")
            .filter(|(num, rest)| num.len() <= 2 && rest.starts_with(|c: char| c.is_uppercase()));
        if let Some((_, rest)) = numbered {
            take = trimmed.contains(heading);
            if take {
                out.push_str(rest);
                out.push(' ');
            }
            continue;
        }
        if take {
            out.push_str(trimmed);
            out.push(' ');
        }
    }
    out.trim().chars().take(200).collect()
}

/// The bundle's registered [`NativeService`]: binds the team
/// [`crate::supervisor::Supervisor`] to the host with the limits of the
/// bundle config and the `HYA_SUBAGENT_*` overrides, and stops it at
/// shutdown.
pub struct SupervisorService {
    supervisor: Arc<crate::supervisor::Supervisor>,
}

impl SupervisorService {
    /// The service over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<crate::supervisor::Supervisor>) -> Self {
        Self { supervisor }
    }
}

impl SupervisorService {
    pub(crate) async fn start(&self, runtime: Arc<dyn HostRuntime>) -> Result<(), HostError> {
        let config = runtime
            .catalog_reader()
            .bundle_config(MULTI_AGENT_BUNDLE_ID)
            .await?;
        let limits = crate::governor::limits_from(&config, |name| std::env::var(name).ok())?;
        let handoff_max_tokens =
            crate::handoff::handoff_max_tokens(&config, |name| std::env::var(name).ok());
        self.supervisor
            .start(runtime, limits, handoff_max_tokens)
            .await
    }

    pub(crate) async fn stop(&self) -> Result<(), HostError> {
        let host = self.supervisor.host()?;
        let cause = host.turn_runner().drain_cause().await;
        self.supervisor
            .stop(
                cause
                    .as_ref()
                    .ok()
                    .copied()
                    .flatten()
                    .unwrap_or(hya_bus::FinishCause::Shutdown),
            )
            .await;
        cause.map(drop)
    }

    pub(crate) fn is_started(&self) -> bool {
        self.supervisor.host().is_ok()
    }
}
