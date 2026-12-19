//! Terminal reports (ADR-0015): accepted mid-turn, executed at rest.

use std::collections::BTreeMap;

use crate::runtime_types::HostError;
use hya_bus::{ActorClaim, PartProjection, Projection, Role, SessionId};

use super::team::Team;
use super::{Supervisor, handle_in, lineage, mail};
use crate::model::{ReportOutcome, TeamState, scope};
use crate::store;
use crate::wait::REPORT_ALREADY_ACCEPTED;

/// A report accepted from `report` (or a final answer), executed at rest.
#[derive(Clone, Debug)]
pub(crate) struct PendingReport {
    pub(crate) outcome: ReportOutcome,
    pub(crate) report: String,
}

/// The report gate: live, inbox drained, no live children.
pub(crate) fn report_gate(team: &TeamState, handle: &str) -> Result<(), HostError> {
    let entry = team.roster.get(handle).ok_or_else(|| {
        HostError::InvalidInput(format!("resident `{handle}` is not on the roster"))
    })?;
    let read_through = entry.read_through();
    if team.unread(handle, read_through).next().is_some() {
        return Err(HostError::InvalidInput(unread_mail_rejection(
            team,
            handle,
            read_through,
        )));
    }
    if team
        .roster
        .keys()
        .any(|path| scope::parent_path(path) == Some(handle))
    {
        return Err(HostError::InvalidInput(format!(
            "report rejected: `{handle}` still has live children; archive them first"
        )));
    }
    Ok(())
}

/// Names each channel holding unread mail and the call that reads it.
fn unread_mail_rejection(team: &TeamState, handle: &str, read_through: u64) -> String {
    let unread: Vec<_> = team.unread(handle, read_through).collect();
    let mut per_channel: BTreeMap<String, usize> = BTreeMap::new();
    let mut notices = 0usize;
    for message in &unread {
        match message.channel() {
            Some(channel) => *per_channel.entry(channel.to_owned()).or_default() += 1,
            None => notices += 1,
        }
    }
    let mut holders: Vec<String> = per_channel
        .iter()
        .map(|(channel, count)| format!("#{channel} ({count})"))
        .collect();
    if notices > 0 {
        holders.push(format!("{notices} harness notice(s)"));
    }
    let reads: Vec<String> = per_channel
        .iter()
        .map(|(channel, count)| {
            if *count > 1 {
                format!("`read channel://{channel}?last={count}`")
            } else {
                format!("`read channel://{channel}`")
            }
        })
        .collect();
    let read_hint = if reads.is_empty() {
        "Call `list_channel`: pending notices arrive with the next tool result as `[NEW MAIL]`"
            .to_owned()
    } else {
        format!(
            "Read it with {} (`list_channel` lists every channel with unread counts)",
            reads.join(" and ")
        )
    };
    format!(
        "report rejected: `{handle}` has {} unread mail message(s) on {}; answer them first. \
         {read_hint}, reply with `send` if the sender needs an answer, then call `report` \
         again — or call `wait` to block until more mail arrives.",
        unread.len(),
        holders.join(", ")
    )
}

/// Text parts of the last assistant message ("" when none).
pub(crate) fn last_assistant_text(projection: &Projection) -> String {
    projection
        .session
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .map(|message| {
            message
                .parts
                .iter()
                .filter_map(|part| match part {
                    PartProjection::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        })
        .unwrap_or_default()
}

impl Supervisor {
    /// The `report` tool: gate now, archive once the member is at rest.
    /// A second report in the same episode is refused.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] for gate failures, a lead, or a repeat.
    pub async fn submit_report(
        &self,
        session: SessionId,
        outcome: ReportOutcome,
        report: String,
    ) -> Result<(), HostError> {
        let host = self.host()?;
        let (root, _) = lineage(host.as_ref(), session).await?;
        let team = store::team(host.as_ref(), root).await?;
        let handle = handle_in(&team, root, session)?;
        if !super::inbox::report_allowed(super::inbox::policy(host.as_ref(), session).await) {
            return Err(HostError::InvalidInput(
                "channel policy denies report for this agent".into(),
            ));
        }
        report_gate(&team, &handle)?;
        let live = self.team(root).ok_or_else(|| {
            HostError::InvalidInput(format!("resident `{handle}` has no live team"))
        })?;
        let mut state = live.lock();
        let slot = state
            .slots
            .values_mut()
            .find(|slot| slot.handle == handle)
            .ok_or_else(|| HostError::InvalidInput(format!("resident `{handle}` is not live")))?;
        if slot.is_main {
            return Err(HostError::InvalidInput(
                "the main actor cannot report".into(),
            ));
        }
        if slot.report.is_some() {
            return Err(HostError::InvalidInput(REPORT_ALREADY_ACCEPTED.into()));
        }
        slot.report = Some(PendingReport { outcome, report });
        slot.notify.notify_one();
        Ok(())
    }
}

impl Team {
    /// A member whose turn ended with a text answer, no report, and nothing
    /// queued reports that answer (`done`) the same way as `report`.
    pub(crate) async fn report_final_answer(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        handle: &str,
    ) -> Result<(), HostError> {
        let eligible = |slot: &super::team::Slot| {
            slot.claim() == claim
                && !slot.is_main
                && !slot.user_stopped
                && slot.ending.is_none()
                && slot.report.is_none()
                && slot.activation.is_none()
        };
        if !self.lock().slots.get(&session).is_some_and(eligible) {
            return Ok(());
        }
        let host = self.supervisor().ok_or(HostError::Cancelled)?.host()?;
        let answer = last_assistant_text(&*store::projection(host.as_ref(), session).await?);
        let answer = answer.trim();
        if answer.is_empty() {
            return Ok(());
        }
        match report_gate(&store::team(host.as_ref(), self.root).await?, handle) {
            Ok(()) => {}
            Err(HostError::InvalidInput(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        if let Some(slot) = self
            .lock()
            .slots
            .get_mut(&session)
            .filter(|slot| eligible(slot))
        {
            slot.report = Some(PendingReport {
                outcome: ReportOutcome::Done,
                report: answer.to_owned(),
            });
        }
        Ok(())
    }

    /// The gate refused at rest: drop the report and tell the member why.
    pub(crate) async fn refuse_report(
        &self,
        session: SessionId,
        claim: ActorClaim,
        notice: String,
    ) {
        let handle = {
            let mut state = self.lock();
            let Some(slot) = state
                .slots
                .get_mut(&session)
                .filter(|slot| slot.claim() == Some(claim))
            else {
                return;
            };
            slot.report = None;
            slot.handle.clone()
        };
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        let by_mail = match mail::channels_loaded(host.as_ref()).await {
            Ok(true) => match mail::notice(host.as_ref(), self.root, &handle, &notice).await {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(%session, %error, "report refusal notice not mailed");
                    false
                }
            },
            _ => false,
        };
        if !by_mail
            && let Some(slot) = self
                .lock()
                .slots
                .get_mut(&session)
                .filter(|slot| slot.claim() == Some(claim))
        {
            slot.initial = Some((scope::HARNESS_HANDLE.to_owned(), notice));
            slot.notify.notify_one();
        }
    }
}
