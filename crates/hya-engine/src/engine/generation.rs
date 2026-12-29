//! Immutable, lock-free runtime generations for zero-overhead hot-reload isolation.
//!
//! Every hot-reload of bundles, providers, stateful reducers, or server runtime
//! configuration atomically publishes a new `Arc<RuntimeGeneration>` via
//! `ArcSwap`. Active session trees keep their pinned `Arc<RuntimeGeneration>`
//! (and pass it to any subagents they spawn) with zero hot-path locking, until
//! an explicit `/reload` or an interrupt followed by restart.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::model_binding::{CodeTool, ProviderSnapshot};
use crate::bundle::BundleCatalog;
use crate::core_kernel::CoreError;
use crate::engine::agent_catalog::AgentCatalog;
use crate::engine::category::CategoryRegistry;
use crate::engine::hooks::HookChain;
use crate::engine::permission_mode::PublishedPermissionMode;
use crate::engine::runtime_registry::{BundleCommandTemplate, RuntimeSnapshot};
use crate::provider::{ModelRouting, ProviderCatalogSnapshot, ReasoningEffort};
use crate::store::ReducerRegistry;
use crate::tool::ToolRegistrySnapshot;
use hya_domain::domain::{ConfigGeneration, ModelRef, ToolSchema};
use hya_runtime_catalog::bundle_apis::PublishedBundleApis;
use std::time::Duration;

/// Monotonic identifier of a published [`RuntimeGeneration`].
pub type GenerationId = u64;

/// Generation state reported for a session (root or child).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionGenerationInfo {
    /// Generation pinned to this session tree (`latest_generation` if unpinned).
    pub runtime_generation: u64,
    /// Latest published generation in the engine.
    pub latest_generation: u64,
    /// Whether this session is marked to rebind on its next start (after an
    /// interrupt or `/reload` requested while active).
    pub reload_pending: bool,
}

/// Errors returned by [`crate::engine::SessionEngine::rebind_session_generation`].
#[derive(Debug, thiserror::Error)]
pub enum SessionRebindError {
    /// The session tree has active turns, subagent turns, or service work.
    #[error("session tree has active work; interrupt or wait for idle before rebinding")]
    Busy,
    /// The target session does not exist.
    #[error("session not found")]
    NotFound,
    /// Underlying engine or storage error.
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// Optional configuration fields updated atomically in a Tier 1 reload.
#[derive(Clone, Default)]
pub struct RuntimeConfigUpdate {
    /// Replacement cross-model fallback chains.
    pub model_fallbacks: Option<HashMap<ModelRef, Vec<ModelRef>>>,
    /// Replacement global reasoning effort default.
    pub global_reasoning: Option<Option<ReasoningEffort>>,
    /// Replacement maximum compaction context in tokens.
    pub compact_max_context: Option<u32>,
    /// Replacement bundle session idle duration.
    pub bundle_session_idle: Option<Duration>,
    /// Installed bundles whose agents get the full tool plane by the user's choice.
    pub full_plane_grants: Option<std::collections::BTreeSet<String>>,
    /// Replacement code tool configuration `(name, exclusive)`.
    pub code_tool: Option<Option<(String, bool)>>,
    /// Replacement model category registry.
    pub model_categories: Option<Arc<CategoryRegistry>>,
    /// Replacement process-level hook chain.
    pub base_hooks: Option<Arc<HookChain>>,
}

// Borrow every field, replace only those supplied and clone each final value once.
macro_rules! generation {
    ($(#[$doc:meta])* pub struct RuntimeGeneration {
        $($(#[$attr:meta])* $vis:vis $field:ident: $ty:ty,)+
    }) => {
        $(#[$doc])*
        pub struct RuntimeGeneration {
            $($(#[$attr])* $vis $field: $ty,)+
        }

        pub(super) struct GenerationRefs<'a> {
            $(pub $field: &'a $ty,)+
        }

        impl RuntimeGeneration {
            #[inline(always)]
            pub(super) fn fields(&self) -> GenerationRefs<'_> {
                GenerationRefs { $($field: &self.$field,)+ }
            }
        }

        impl GenerationRefs<'_> {
            #[inline(always)]
            pub(super) fn snapshot(self) -> Arc<RuntimeGeneration> {
                Arc::new(RuntimeGeneration { $($field: Clone::clone(self.$field),)+ })
            }
        }
    };
}

// Build the change inside the RCU retry so it always borrows the winning snapshot.
macro_rules! publish_generation {
    (advance $target:expr, $($field:ident: $value:expr),+ $(,)?) => {{
        let previous = publish_generation!(@apply $target, 1, $($field: $value),+);
        previous.id + 1
    }};
    ($target:expr, $($field:ident: $value:expr),+ $(,)?) => {
        publish_generation!(@apply $target, 0, $($field: $value),+);
    };
    (@apply $target:expr, $advance:literal, $($field:ident: $value:expr),+ $(,)?) => {
        $target.rcu(|cur| {
            let id = cur.id + $advance;
            let mut fields = cur.fields();
            fields.id = &id;
            $(if let Some(v) = $value { fields.$field = v; })+
            fields.snapshot()
        })
    };
}
pub(super) use publish_generation;

generation! {
    /// Complete, immutable runtime generation snapshot pinned to session trees.
    ///
    /// Holding an `Arc<RuntimeGeneration>` keeps all bundle runtimes (including
    /// native ABI v3 `cdylib` instances, services, tools, hooks, rewriters,
    /// providers, and stateful reducers) alive until the last pinned session
    /// tree unpins or finishes.
    #[derive(Clone)]
    pub struct RuntimeGeneration {
        /// Monotonic generation ID.
        pub id: GenerationId,
        pub(crate) snapshot: Arc<RuntimeSnapshot>,
        pub(crate) providers: Arc<ProviderSnapshot>,
        pub(crate) reducers: ReducerRegistry,
        pub(crate) model_fallbacks: Arc<HashMap<ModelRef, Vec<ModelRef>>>,
        pub(crate) global_reasoning: Option<ReasoningEffort>,
        pub(crate) compact_max_context: u32,
        pub(crate) bundle_session_idle: Duration,
        pub(crate) code_tool: Option<CodeTool>,
        pub(crate) model_categories: Arc<CategoryRegistry>,
        pub(crate) known_bundle_tools: Arc<BTreeSet<String>>,
        pub(crate) base_hooks: Arc<HookChain>,
    }
}

impl RuntimeGeneration {
    /// Monotonic runtime generation ID.
    #[must_use]
    pub fn id(&self) -> GenerationId {
        self.id
    }

    /// Underlying `RuntimeRegistry` `ConfigGeneration`.
    #[must_use]
    pub fn config_generation(&self) -> ConfigGeneration {
        self.snapshot.generation()
    }

    /// Bundle catalog belonging to this generation (for session-scoped bundle
    /// listings, TUI extensions, etc.).
    #[must_use]
    pub fn bundle_catalog(&self) -> &BundleCatalog {
        self.snapshot.bundle_catalog()
    }

    /// Agent catalog belonging to this generation.
    #[must_use]
    pub fn agent_catalog(&self) -> &AgentCatalog {
        self.snapshot.agent_catalog()
    }

    /// Tool registry snapshot belonging to this generation.
    #[must_use]
    pub fn tools(&self) -> &ToolRegistrySnapshot {
        self.snapshot.tools()
    }

    /// Tool schemas offered by this generation.
    #[must_use]
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.snapshot.tools().schemas()
    }

    /// Provider router + catalog snapshot belonging to this generation.
    #[must_use]
    pub fn provider_snapshot(&self) -> &Arc<ProviderSnapshot> {
        &self.providers
    }

    /// Provider router belonging to this generation.
    #[must_use]
    pub fn provider_router(&self) -> &Arc<dyn ModelRouting> {
        self.providers.router_arc()
    }

    /// Provider catalog snapshot belonging to this generation.
    #[must_use]
    pub fn provider_catalog(&self) -> &Arc<ProviderCatalogSnapshot> {
        self.providers.catalog_arc()
    }

    /// Bundle stateful reducers belonging to this generation.
    #[must_use]
    pub fn reducers(&self) -> &ReducerRegistry {
        &self.reducers
    }

    /// Bundle APIs published in this generation.
    #[must_use]
    pub fn published_bundle_apis(&self) -> Vec<PublishedBundleApis> {
        self.snapshot.published_bundle_apis()
    }

    /// Permission modes published in this generation.
    #[must_use]
    pub fn published_permission_modes(&self) -> Vec<PublishedPermissionMode> {
        self.snapshot.published_permission_modes()
    }

    /// Bundle slash command templates belonging to this generation.
    #[must_use]
    pub fn bundle_commands(&self) -> Vec<BundleCommandTemplate> {
        self.snapshot.bundle_commands()
    }

    /// Model categories belonging to this generation.
    #[must_use]
    pub fn model_categories(&self) -> &Arc<CategoryRegistry> {
        &self.model_categories
    }

    /// Cross-model fallback chains belonging to this generation.
    #[must_use]
    pub fn model_fallbacks(&self) -> &HashMap<ModelRef, Vec<ModelRef>> {
        &self.model_fallbacks
    }

    /// Global reasoning effort default belonging to this generation.
    #[must_use]
    pub fn global_reasoning(&self) -> Option<ReasoningEffort> {
        self.global_reasoning
    }

    /// Maximum compaction context in tokens belonging to this generation.
    #[must_use]
    pub fn compact_max_context(&self) -> u32 {
        self.compact_max_context
    }

    /// Bundle session idle duration belonging to this generation.
    #[must_use]
    pub fn bundle_session_idle(&self) -> Duration {
        self.bundle_session_idle
    }

    /// Configured code tool name, if any.
    #[must_use]
    pub fn code_tool_name(&self) -> Option<&str> {
        self.code_tool.as_ref().map(|c| &*c.name)
    }

    /// Base process-level hook chain belonging to this generation.
    #[must_use]
    pub fn base_hooks(&self) -> &Arc<HookChain> {
        &self.base_hooks
    }

    /// Known bundle tool names belonging to this generation.
    #[must_use]
    pub fn known_bundle_tools(&self) -> &Arc<BTreeSet<String>> {
        &self.known_bundle_tools
    }
}
