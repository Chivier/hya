//! Shared route configuration, retry policy, model selection and catalog projection.
//! Transport-specific defaults are evaluated lazily, only for served models.

use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hya_domain::domain::ModelRef;
use secrecy::ExposeSecret as _;

use super::{
    Capabilities, ModelCatalogSource, ModelCompat, ModelCost, ProviderAccountCandidate,
    ProviderError, ProviderModel, ReasoningEffort, RouteCredential, SecretString,
};

const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

type BoxRes<T> = Pin<Box<dyn Future<Output = Result<T, ProviderError>> + Send>>;
pub type BearerResolver = Arc<dyn Fn() -> BoxRes<SecretString> + Send + Sync>;
pub type CredentialResolver =
    Arc<dyn Fn() -> BoxRes<(Option<RouteCredential>, bool)> + Send + Sync>;
pub type AuthRefresher = Arc<dyn Fn(SecretString) -> BoxRes<()> + Send + Sync>;

/// Merge headers in order, treating names as case insensitive. Pass provider
/// defaults first and account overrides last, as for HTTP header insertion.
pub fn merge_account_headers<'a>(
    entries: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::<String, String>::new();
    // Keep the last spelling and value, matching HeaderMap insertion order.
    for (name, value) in entries {
        headers.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
        headers.insert(name.clone(), value.clone());
    }
    headers
}

#[derive(Clone)]
pub struct ResolvedAccount {
    pub account_key: String,
    pub credential: Option<RouteCredential>,
    pub session_headers: bool,
    pub base_url_override: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
}

pub type AccountResolver = Arc<dyn Fn(Option<String>) -> BoxRes<ResolvedAccount> + Send + Sync>;
pub type AccountRefresher = Arc<dyn Fn(Option<String>, SecretString) -> BoxRes<()> + Send + Sync>;
pub type AccountLister = Arc<dyn Fn() -> Vec<ProviderAccountCandidate> + Send + Sync>;

/// The HTTP transport can also supply a bearer token and default headers.
/// Process transports leave these defaults absent.
#[derive(Default)]
pub(super) struct AuthDefaults<'a> {
    pub(super) credential: Option<&'a RouteCredential>,
    pub(super) bearer_resolver: Option<&'a BearerResolver>,
    pub(super) session_headers: bool,
}

#[derive(Default)]
pub(super) struct Accounts {
    base_url: String,
    pub(super) credential_resolver: Option<CredentialResolver>,
    pub(super) auth_refresher: Option<AuthRefresher>,
    pub(super) account_resolver: Option<AccountResolver>,
    pub(super) account_refresher: Option<AccountRefresher>,
    pub(super) account_lister: Option<AccountLister>,
}

impl Accounts {
    pub(super) fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            ..Self::default()
        }
    }

    pub(super) fn candidates(&self) -> Vec<ProviderAccountCandidate> {
        self.account_lister
            .as_ref()
            .map_or_else(Vec::new, |list| list())
    }

    pub(super) fn base_url<'a>(&'a self, account: &'a ResolvedAccount) -> &'a str {
        account
            .base_url_override
            .as_deref()
            .unwrap_or(&self.base_url)
    }

    pub(super) async fn resolve(
        &self,
        selector: Option<&str>,
        defaults: AuthDefaults<'_>,
    ) -> Result<ResolvedAccount, ProviderError> {
        if let Some(resolve) = &self.account_resolver {
            return resolve(selector.map(str::to_owned)).await;
        }
        let (credential, session_headers) = if let Some(resolve) = &self.credential_resolver {
            resolve().await?
        } else {
            let credential = if let Some(resolve) = defaults.bearer_resolver {
                let token = resolve().await?;
                (!token.expose_secret().is_empty()).then(|| RouteCredential {
                    token,
                    account_id: defaults.credential.and_then(|c| c.account_id.clone()),
                    oauth_type: defaults.credential.and_then(|c| c.oauth_type.clone()),
                })
            } else {
                defaults.credential.cloned()
            };
            (credential, defaults.session_headers)
        };
        Ok(ResolvedAccount {
            account_key: selector.unwrap_or("default").to_owned(),
            credential,
            session_headers,
            base_url_override: None,
            extra_headers: BTreeMap::new(),
        })
    }

    pub(super) fn can_refresh(&self, pinned: &ResolvedAccount) -> bool {
        if self.account_resolver.is_some() {
            self.account_refresher.is_some() && pinned.account_key != "default"
        } else {
            self.account_refresher.is_some() || self.auth_refresher.is_some()
        }
    }

    // Never resolve a missing selector against a newly active slot.
    // A retry may acquire a new token but cannot change the bound route.
    pub(super) async fn refresh(
        &self,
        pinned: &ResolvedAccount,
        base: &str,
        stale: &SecretString,
        defaults: AuthDefaults<'_>,
    ) -> Result<Option<ResolvedAccount>, ProviderError> {
        let selector = self
            .account_resolver
            .is_some()
            .then_some(pinned.account_key.as_str());
        let result = if let Some(refresh) = &self.account_refresher {
            refresh(selector.map(str::to_owned), stale.clone()).await
        } else if let Some(refresh) = &self.auth_refresher {
            refresh(stale.clone()).await
        } else {
            return Ok(None);
        };
        match result {
            Err(e @ ProviderError::AuthExpired { .. }) => return Err(e),
            Err(_) => return Ok(None),
            Ok(()) => {}
        }
        let next = self.resolve(selector, defaults).await?;
        if next.account_key != pinned.account_key
            || self.base_url(&next) != base
            || next.extra_headers != pinned.extra_headers
            || next.session_headers != pinned.session_headers
        {
            return Err(ProviderError::Http(
                "pinned account binding changed during auth refresh".into(),
            ));
        }
        Ok(Some(next))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryConfig {
    pub max_attempts: usize,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelMetadata {
    pub cost: Option<ModelCost>,
    pub modalities_input: Option<Vec<String>>,
    pub modalities_output: Option<Vec<String>>,
    pub tools: Option<bool>,
    pub prompt_cache: Option<bool>,
    pub compat: ModelCompat,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelLimitOverride {
    pub context: u32,
    pub output: u32,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            backoff_base: Duration::from_secs(1),
            backoff_max: MAX_RETRY_AFTER,
        }
    }
}

impl RetryConfig {
    #[must_use]
    pub fn normalized(self) -> Self {
        Self {
            max_attempts: self.max_attempts.max(1),
            backoff_base: self.backoff_base,
            backoff_max: self.backoff_max.max(self.backoff_base),
        }
    }
}

/// Counts only transient failures before the stream starts. A successful
/// credential refresh does not consume a retry or reset the elapsed time.
pub(super) struct Attempts {
    started: Instant,
    limit: usize,
    retries: usize,
}

impl Attempts {
    pub(super) fn new(limit: usize, skip_retry: bool) -> Self {
        Self {
            started: Instant::now(),
            limit: if skip_retry { 1 } else { limit.max(1) },
            retries: 0,
        }
    }

    pub(super) fn delay(
        &mut self,
        mut error: ProviderError,
        config: &RetryConfig,
    ) -> Result<Duration, ProviderError> {
        if !error.is_retryable_before_stream() {
            return Err(error);
        }
        let count = self.retries + 1;
        if count < self.limit {
            let delay = retry_delay(&error, self.retries, config);
            self.retries = count;
            return Ok(delay);
        }
        if self.retries > 0
            && let ProviderError::HttpStatus { message, .. } | ProviderError::Transport(message) =
                &mut error
        {
            *message = format!(
                "after {count} attempts over {:.1}s: {message}",
                self.started.elapsed().as_secs_f64()
            );
        }
        Err(error)
    }
}

fn retry_delay(error: &ProviderError, attempt: usize, retry: &RetryConfig) -> Duration {
    if let Some(d) = error.retry_after() {
        return d.min(MAX_RETRY_AFTER).min(retry.backoff_max);
    }
    let exp = u32::try_from(attempt).unwrap_or(u32::MAX).min(8);
    let base = retry
        .backoff_base
        .saturating_mul(2_u32.saturating_pow(exp))
        .min(retry.backoff_max);
    base.saturating_mul(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(100, |e| 75 + e.subsec_nanos() % 51),
    ) / 100
}

/// Per-model settings after config and catalog overrides have been merged.
#[derive(Default)]
pub struct RouteModel {
    pub metadata: ModelMetadata,
    pub reasoning_variants: Option<Vec<String>>,
    pub reasoning_default: Option<ReasoningEffort>,
    pub limit: Option<ModelLimitOverride>,
    pub reasoning_declared: Option<bool>,
    pub image_input: Option<bool>,
    pub display_name: Option<String>,
    pub source: Option<ModelCatalogSource>,
}

impl RouteModel {
    pub(super) fn apply_compat(
        &self,
        kind: &str,
        model: &ModelRef,
        reasoning: Option<ReasoningEffort>,
        headers: &mut BTreeMap<String, String>,
    ) -> ModelCompat {
        let reg = crate::provider::registry::embedded_registry();
        let reg_model = reg
            .get(kind, model.as_str())
            .or_else(|| reg.get_by_model_id(model.as_str()));
        let mut compat = reg_model.map_or_else(ModelCompat::default, |m| m.compat.clone());
        compat.overlay(&self.metadata.compat);
        if compat.require_reasoning_replay.is_none()
            && compat.reasoning_field != Some(super::ReasoningField::None)
            && reasoning != Some(ReasoningEffort::Off)
            && !crate::provider::openai::is_openai_proprietary_chat_model(model.as_str())
            && self
                .reasoning_declared
                .or_else(|| reg_model.and_then(|m| m.reasoning))
                == Some(true)
        {
            compat.require_reasoning_replay = Some(true);
        }
        let orig = std::mem::take(headers);
        *headers = compat.headers.clone();
        headers.extend(orig);
        compat
    }
}

// Setting a column for an unknown ID must not advertise it.
#[derive(Default)]
struct Row {
    served: bool,
    model: RouteModel,
}

impl Row {
    fn served(model: RouteModel) -> Self {
        Self {
            served: true,
            model,
        }
    }
}

pub(super) struct RouteModels {
    pub(super) id: String,
    models: HashMap<String, Row>,
    pub(super) prompt_caching: bool,
    pub(super) catalog_source: ModelCatalogSource,
}

impl RouteModels {
    pub(super) fn new(
        id: String,
        models: impl IntoIterator<Item = String>,
        prompt_caching: bool,
    ) -> Self {
        Self {
            id,
            models: models
                .into_iter()
                .map(|id| (id, Row::served(RouteModel::default())))
                .collect(),
            catalog_source: ModelCatalogSource::Configured,
            prompt_caching,
        }
    }

    pub(super) fn configure(&mut self, models: impl IntoIterator<Item = (String, RouteModel)>) {
        self.models = models
            .into_iter()
            .map(|(id, model)| (id, Row::served(model)))
            .collect();
    }

    fn caps_for_model(&self, model_id: &str, r: &RouteModel) -> Capabilities {
        let limit = r.limit.as_ref();
        let reg = crate::provider::registry::embedded_registry();
        let reg_context = || {
            reg.get(&self.id, model_id)
                .or_else(|| reg.get_by_model_id(model_id))
                .and_then(|m| m.limit.context)
                .filter(|&n| n > 0)
        };
        Capabilities {
            streaming_tool_calls: r.metadata.tools.unwrap_or(true),
            usage_reporting: true,
            reasoning_request: true,
            prompt_caching: r.metadata.prompt_cache.unwrap_or(self.prompt_caching),
            max_context: limit
                .map(|l| l.context)
                .filter(|&n| n > 0)
                .or_else(reg_context)
                .unwrap_or(200_000),
            max_output: limit.map_or(0, |l| l.output),
            image_input: r.image_input,
            cost: r.metadata.cost,
            modalities_input: r.metadata.modalities_input.clone(),
            modalities_output: r.metadata.modalities_output.clone(),
        }
    }

    fn served<'a>(&self, model: &'a ModelRef) -> Option<(&'a str, &RouteModel)> {
        let base = match model.as_str().rsplit_once('#') {
            Some((h, v)) if !v.is_empty() => h,
            _ => model.as_str(),
        };
        // An exact name wins even if it looks like a provider-qualified ID.
        let lookup = |name| self.models.get(name).filter(|r| r.served).map(|r| &r.model);
        if let Some(row) = lookup(base) {
            return Some((base, row));
        }
        let (provider, name) = base.split_once('/')?;
        if provider != self.id {
            return None;
        }
        Some((name, lookup(name)?))
    }

    pub(super) fn served_model_name<'a>(&self, model: &'a ModelRef) -> Option<&'a str> {
        self.served(model).map(|(name, _)| name)
    }

    pub(super) fn resolve_model(
        &self,
        model: &ModelRef,
        max_out: Option<u32>,
        sends_tool_images: impl FnOnce(&Capabilities) -> bool,
    ) -> (
        Option<&RouteModel>,
        ModelRef,
        Option<u32>,
        Option<u32>,
        bool,
    ) {
        let Some((name, row)) = self.served(model) else {
            return (None, model.clone(), None, max_out, false);
        };
        let caps = self.caps_for_model(name, row);
        let limit = (caps.max_output > 0).then_some(caps.max_output);
        let capped = limit.map_or(max_out, |l| Some(max_out.map_or(l, |m| m.min(l))));
        (
            Some(row),
            ModelRef::new(name),
            limit,
            capped,
            sends_tool_images(&caps),
        )
    }

    pub(super) fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
        let (name, row) = self.served(m)?;
        Some(self.caps_for_model(name, row))
    }

    pub(super) fn reasoning_default(&self, m: &ModelRef) -> Option<ReasoningEffort> {
        self.served(m)?.1.reasoning_default
    }

    pub(super) fn supports_reasoning_effort<'a, T: 'a + AsRef<str>>(
        &self,
        m: &ModelRef,
        e: ReasoningEffort,
        defaults: impl FnOnce() -> &'a [T],
    ) -> Option<bool> {
        let (_, row) = self.served(m)?;
        if e == ReasoningEffort::Off {
            return Some(true);
        }
        let ok = |v: &str| ReasoningEffort::parse(v) == Some(e);
        Some(match &row.reasoning_variants {
            Some(labels) => labels.iter().any(|s| ok(s)),
            None => defaults().iter().any(|s| ok(s.as_ref())),
        })
    }

    pub(super) fn catalog(&self, defaults: impl FnOnce() -> Vec<String>) -> Vec<ProviderModel> {
        let def = defaults();
        let mut rows: Vec<_> = self.models.iter().filter(|(_, r)| r.served).collect();
        rows.sort_unstable_by_key(|(id, _)| *id);
        rows.into_iter()
            .map(|(id, row)| {
                let r = &row.model;
                let mut capabilities = self.caps_for_model(id, r);
                capabilities.max_context = r.limit.as_ref().map_or(0, |l| l.context);
                ProviderModel {
                    provider_id: self.id.clone(),
                    model_id: id.clone(),
                    capabilities,
                    reasoning_variants: r.reasoning_variants.clone().unwrap_or_else(|| def.clone()),
                    reasoning_default: r.reasoning_default,
                    reasoning: r.reasoning_declared,
                    display_name: r.display_name.clone(),
                    source: r.source.unwrap_or(self.catalog_source),
                }
            })
            .collect()
    }

    // Each builder replaces one column, including values from earlier calls.
    // An override alone does not make a model available for serving.
    pub(super) fn replace<T>(
        &mut self,
        items: impl IntoIterator<Item = (String, T)>,
        mut f: impl FnMut(&mut RouteModel, Option<T>),
    ) {
        for r in self.models.values_mut() {
            f(&mut r.model, None);
        }
        for (id, v) in items {
            f(&mut self.models.entry(id).or_default().model, Some(v));
        }
    }

    pub(super) fn metadata(&mut self, entries: impl IntoIterator<Item = (String, ModelMetadata)>) {
        for (id, metadata) in entries {
            self.models.entry(id).or_default().model.metadata = metadata;
        }
    }
}

// Keep both public builder APIs inherent, so callers need no extension trait.
macro_rules! route_builders {
    (opt { $($name:ident -> $($field:ident).+ : $ty:ty;)* }
     val { $($set:ident -> $value:ident : $vty:ty;)* }
     map { $($map:ident -> $column:ident : $item:ty;)* }) => {
        $(#[must_use] pub fn $name(mut self, v: $ty) -> Self { self.$($field).+ = Some(v); self })*
        $(#[must_use] pub fn $set(mut self, v: $vty) -> Self { self.$value = v; self })*
        $(
            #[must_use]
            pub fn $map(mut self, items: impl IntoIterator<Item = (String, $item)>) -> Self {
                self.route.replace(items, |r, v| r.$column = v);
                self
            }
        )*
    };
    ( $($extra:ident -> $($field:ident).+ : $ty:ty;)* ) => {
        super::route::route_builders! {
            opt {
                $($extra -> $($field).+: $ty;)*
                with_credential_resolver -> accounts.credential_resolver: CredentialResolver;
                with_auth_refresher -> accounts.auth_refresher: AuthRefresher;
                with_account_resolver -> accounts.account_resolver: AccountResolver;
                with_account_refresher -> accounts.account_refresher: AccountRefresher;
                with_account_lister -> accounts.account_lister: AccountLister;
            }
            val {
                with_response_header_timeout -> response_header_timeout: Duration;
                with_idle_timeout -> stream_idle_timeout: Duration;
            }
            map {
                with_model_reasoning_variants -> reasoning_variants: Vec<String>;
                with_model_reasoning_declared -> reasoning_declared: bool;
                with_model_limits -> limit: ModelLimitOverride;
                with_model_image_input -> image_input: bool;
                with_model_sources -> source: ModelCatalogSource;
            }
        }

        #[must_use]
        pub fn with_retry(mut self, v: RetryConfig) -> Self {
            self.retry = v.normalized();
            self
        }

        #[must_use]
        pub fn with_catalog_source(mut self, source: ModelCatalogSource) -> Self {
            self.route.catalog_source = source;
            self
        }

        /// Replace the served catalog in one pass. A later row for the same ID wins.
        #[must_use]
        pub fn with_models(mut self, models: impl IntoIterator<Item = (String, RouteModel)>) -> Self {
            self.route.configure(models);
            self
        }

        #[must_use]
        pub fn with_model_metadata(mut self, entries: impl IntoIterator<Item = (String, ModelMetadata)>) -> Self {
            self.route.metadata(entries);
            self
        }

        #[must_use]
        pub fn with_model_reasoning_defaults(mut self, items: impl IntoIterator<Item = (String, Option<ReasoningEffort>)>) -> Self {
            let defaults = items.into_iter().filter_map(|(k, v)| v.map(|v| (k, v)));
            self.route.replace(defaults, |r, v| r.reasoning_default = v);
            self
        }

        #[must_use]
        pub fn with_model_display_names(mut self, items: impl IntoIterator<Item = (String, String)>) -> Self {
            let names = items.into_iter().filter(|(_, v)| !v.trim().is_empty());
            self.route.replace(names, |r, v| r.display_name = v);
            self
        }
    };
}
pub(super) use route_builders;
