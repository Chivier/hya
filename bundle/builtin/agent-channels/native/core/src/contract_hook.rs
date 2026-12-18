//! The lead's unread mail as headless pending work.

use crate::model::{scope, team_projection};
use hya_bus::CallError;

/// Unread mail of the lead (`main`) on `root`'s log.
///
/// # Errors
/// [`CallError`] when the folded team state does not decode.
pub fn unread_root_mail(projection: &hya_bus::Projection) -> Result<u64, CallError> {
    let team = team_projection(projection)?;
    let cursor = team
        .roster
        .get(scope::ROOT_HANDLE)
        .map_or(0, |entry| entry.resident_cursor);
    Ok(team
        .unread_incoming_mail(scope::ROOT_HANDLE, cursor)
        .count() as u64)
}

/// The `run.headless` line for the lead's unread mail.
#[must_use]
pub fn unread_mail_line(unread: u64) -> Option<String> {
    (unread != 0).then(|| {
        format!(
            "Your inbox has {unread} unread message(s).\n  → Read and integrate the new mail before completing the run."
        )
    })
}
