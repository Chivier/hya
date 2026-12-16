//! Bind the package database to the current configuration and CLI notices.
pub use hya_bundle_registry::*;

tokio::task_local! {
    static DISPLAY_NOTICES: ();
}

fn displaying_notices() -> bool {
    DISPLAY_NOTICES.try_with(|()| ()).is_ok()
}

/// Only an interactive bundle command consumes queued notices. Other clients
/// in the same process must leave them in the registry.
pub async fn with_cli_notices<F: Future>(command: F) -> F::Output {
    DISPLAY_NOTICES.scope((), command).await
}

#[derive(Clone, Debug)]
pub struct BundleRegistry(hya_bundle_registry::BundleRegistry);

impl std::ops::Deref for BundleRegistry {
    type Target = hya_bundle_registry::BundleRegistry;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl BundleRegistry {
    pub async fn connect(path: &str) -> Result<Self, BundleRegistryError> {
        let registry = hya_bundle_registry::BundleRegistry::connect(path, || {
            super::config::profile_names(&super::config::active_config_path())
        })
        .await?;
        if displaying_notices() {
            for notice in registry.take_notices().await? {
                eprintln!("hya: {notice}");
            }
        }
        Ok(Self(registry))
    }

    pub fn plan_install_batch_empty(
        reserved_agents: &[&str],
        policy: NamespaceInstallPolicy,
        candidates: &[&VerifiedInstallCandidate],
    ) -> Result<Vec<BundleInstallPlan>, BundleRegistryError> {
        hya_bundle_registry::BundleRegistry::plan_install_batch_empty(
            reserved_agents,
            policy,
            candidates,
        )
    }

    pub fn plan_install_batch_empty_checked(
        reserved_agents: &[&str],
        policy: NamespaceInstallPolicy,
        items: &[(&VerifiedInstallCandidate, bool)],
        required_unchanged: &[RequiredUnchangedBundle],
        enforce_official_replacement: bool,
    ) -> Result<Vec<BundleInstallPlan>, BundleRegistryError> {
        hya_bundle_registry::BundleRegistry::plan_install_batch_empty_checked(
            reserved_agents,
            policy,
            items,
            required_unchanged,
            enforce_official_replacement,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{displaying_notices, with_cli_notices};

    #[tokio::test]
    async fn a_cli_command_does_not_consume_notices_in_sibling_or_later_opens() {
        assert!(!displaying_notices());
        let command = with_cli_notices(async {
            assert!(displaying_notices());
            tokio::task::yield_now().await;
            assert!(displaying_notices());
        });
        let server = async {
            assert!(!displaying_notices());
            tokio::task::yield_now().await;
            assert!(!displaying_notices());
        };
        tokio::join!(command, server);
        assert!(!displaying_notices());
    }
}
