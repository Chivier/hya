//! One provider manager owns its serialized edits, current generation and sign-ins.
//! Keeping the handle separate lets hosts share it without depending on config edits.
use crate::app::{provider_login::ProviderLogins, provider_registry::ProviderKinds};
use crate::engine::SessionEngine;
use arc_swap::ArcSwap;
use std::{path::PathBuf, sync::Arc};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ModelsRev(pub(super) PathBuf, pub(super) Option<String>);

#[derive(Clone)]
pub struct ProviderManager {
    pub(super) state: Arc<ProviderState>,
}

pub(super) struct ProviderState {
    pub(super) engine: Arc<SessionEngine>,
    pub(super) config_file: PathBuf,
    pub(super) kinds: Arc<ArcSwap<ProviderKinds>>,
    pub(super) lock: tokio::sync::Mutex<Option<ModelsRev>>,
    pub(super) logins: ProviderLogins,
}
