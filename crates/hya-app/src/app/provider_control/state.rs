//! One provider manager owns its serialized edits, current generation and sign-ins.
//! Keeping the handle separate lets hosts share it without depending on config edits.
use crate::app::{provider_login::ProviderLogins, provider_registry::ProviderKinds};
use crate::provider::{ModelRouting, ProviderCatalogSnapshot};
use arc_swap::ArcSwap;
use std::{path::PathBuf, sync::Arc};

/// Router and discovery catalog from one publication. Hold both through a rebuild.
#[derive(Clone)]
pub struct PublishedProviders {
    pub router: Arc<dyn ModelRouting>,
    pub catalog: Arc<ProviderCatalogSnapshot>,
}

/// Minimal host operations for provider edits and login-driven refreshes.
/// A host must read and replace the two values together, even during reloads.
pub trait ProviderCatalogHost: Send + Sync {
    fn snapshot(&self) -> PublishedProviders;
    fn publish(&self, providers: PublishedProviders);
    /// Mark cached model bindings stale after editing provider inputs.
    fn invalidate_catalog_inputs(&self);
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ModelsRev(pub(super) PathBuf, pub(super) Option<String>);

#[derive(Clone)]
pub struct ProviderManager {
    pub(super) state: Arc<ProviderState>,
}

pub(super) struct ProviderState {
    pub(super) host: Arc<dyn ProviderCatalogHost>,
    pub(super) config_file: PathBuf,
    pub(super) kinds: Arc<ArcSwap<ProviderKinds>>,
    pub(super) lock: tokio::sync::Mutex<Option<ModelsRev>>,
    pub(super) logins: ProviderLogins,
}
