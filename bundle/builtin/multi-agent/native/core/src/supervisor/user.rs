//! User actions on subagents: archive and steer.

use crate::runtime_types::HostError;
use hya_bus::SessionId;
use serde_json::Value;

use super::{Supervisor, lineage, mail};
use crate::model::scope;
use crate::store;
use crate::wait::ArchiveReceipt;

/// Prefix of user-originated steer mail.
pub const USER_STEER_PREFIX: &str = "[user] ";

impl Supervisor {
    async fn subagent_root(&self, child: SessionId) -> Result<SessionId, HostError> {
        let host = self.host()?;
        let (root, depth) = lineage(host.as_ref(), child).await?;
        if depth == 0 {
            return Err(HostError::InvalidInput(
                "this session is not a subagent; use CancelTurn or CreateTurn on it directly"
                    .into(),
            ));
        }
        Ok(root)
    }

    /// Archive the subagent running in `child` for the user.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] for a root, or as [`Self::archive_member`].
    pub async fn archive_subagent(&self, child: SessionId) -> Result<ArchiveReceipt, HostError> {
        let root = self.subagent_root(child).await?;
        self.archive_member_for_user(root, &child.to_string()).await
    }

    /// Steer the subagent in `child` with user mail on its parent's DM, then
    /// lift a user stop below it. Reply: the `/send` receipt.
    ///
    /// # Errors
    /// Empty text, a root, an archived parent, or a refused delivery.
    pub async fn steer_subagent(&self, child: SessionId, text: &str) -> Result<Value, HostError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(HostError::InvalidInput("a steer message needs text".into()));
        }
        let root = self.subagent_root(child).await?;
        let host = self.host()?;
        let team = store::team(host.as_ref(), root).await?;
        let (handle, _, _) =
            super::resolve_member(&team, root, scope::ROOT_HANDLE, &child.to_string())?;
        let parent = scope::parent_path(&handle).unwrap_or(scope::ROOT_HANDLE);
        let parent_session = if parent == scope::ROOT_HANDLE {
            root
        } else {
            team.roster
                .get(parent)
                .map(|entry| entry.session)
                .ok_or_else(|| {
                    HostError::InvalidInput(format!(
                        "`{handle}`'s parent `{parent}` is archived; steer `{parent}` first"
                    ))
                })?
        };
        let receipt = mail::steer(
            host.as_ref(),
            parent_session,
            &handle,
            &format!("{USER_STEER_PREFIX}{text}"),
        )
        .await?;
        self.resume_for_user(child).await;
        Ok(receipt)
    }
}
