mod probe;

use super::{AppHostRuntime, ProbeRequest, bad, unavail};
use crate::app::provider_registry::ProviderKinds;
use crate::tool::host_runtime::{
    HostError, ProviderAccountCandidate, ProviderAccountProbeResult, ports,
};
use std::sync::Arc;

impl AppHostRuntime {
    // Take a snapshot for each request. An in-flight probe keeps its generation
    // even if an installed bundle is replaced before the response arrives.
    pub(crate) fn attach_provider_kinds(&self, live: Arc<arc_swap::ArcSwap<ProviderKinds>>) {
        let _ = self.probe_account.set(Box::new(move |request| {
            Box::pin(request.run(live.load_full()))
        }));
    }

    fn account_models(&self) -> Option<std::path::PathBuf> {
        // Allow saved accounts to be managed even if the profile cannot be loaded.
        self.models_file
            .clone()
            .or_else(|| crate::app::config::models_path(&self.config_file).ok())
    }
}

impl ports::ProviderAccounts for AppHostRuntime {
    host_async! { self;
        list_provider_accounts(provider: Option<&'a str>) -> Vec<(String, Vec<ProviderAccountCandidate>)> {
            let auth_file = self.auth_file.clone();
            let models_file = self.account_models();
            let filter = provider.map(str::to_owned);
            self.on_host(async move {
                crate::app::config::merged_provider_accounts(
                    auth_file.as_deref(),
                    models_file.as_deref(),
                    filter.as_deref(),
                )
                .map_err(|e| bad(e.to_string()))
            })
            .await
        }
        set_active_provider_account(provider: &'a str, account_ref: &'a str) -> ProviderAccountCandidate {
            let auth_file = self.auth_file.clone();
            let models_file = self.account_models();
            let provider = provider.to_owned();
            let account_ref = account_ref.to_owned();
            self.on_host(async move {
                crate::app::auth::validate_provider_id(&provider)
                    .map_err(|e| bad(e.to_string()))?;
                if account_ref.trim().starts_with("cfg:") {
                    return Err(bad(
                        "declarative models.toml accounts cannot be set as active in auth.json",
                    ));
                }
                let path = auth_file
                    .clone()
                    .or_else(crate::app::auth::auth_file_path)
                    .ok_or_else(|| unavail(crate::app::auth::MISSING_DATA_DIR))?;
                let store = crate::app::auth::JsonFileCredentialStore::new(path);
                let id = store.activate_by_ref(&provider, &account_ref).map_err(|e| {
                    match e.kind() {
                        std::io::ErrorKind::NotFound => HostError::NotFound(e.to_string()),
                        std::io::ErrorKind::PermissionDenied => {
                            HostError::PermissionDenied(e.to_string())
                        }
                        std::io::ErrorKind::InvalidInput => HostError::InvalidInput(e.to_string()),
                        _ => HostError::Storage(e.to_string()),
                    }
                })?;
                let groups = crate::app::config::merged_provider_accounts(
                    auth_file.as_deref(),
                    models_file.as_deref(),
                    Some(&provider),
                )
                .map_err(|e| HostError::Storage(e.to_string()))?;
                let id_str = id.to_string();
                groups
                    .into_iter()
                    .flat_map(|(_, accs)| accs)
                    .find(|a| a.account_id == id_str)
                    .ok_or_else(|| HostError::NotFound(format!("account {id} not found")))
            })
            .await
        }
        probe_provider_account(provider: &'a str, account_ref: &'a str) -> ProviderAccountProbeResult {
            let request = ProbeRequest {
                auth_file: self.auth_file.clone(),
                models_file: self.account_models(),
                provider: provider.to_owned(),
                account_ref: account_ref.to_owned(),
            };
            match self.probe_account.get() {
                Some(probe) => self.on_host(probe(request)).await,
                None => self.on_host(request.run(Arc::new(ProviderKinds::core()))).await,
            }
        }
    }
}
