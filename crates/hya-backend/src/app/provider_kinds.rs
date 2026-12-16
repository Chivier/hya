//! Provider kinds the runtime routes: core OpenAI-compatible plus enabled native and JS process bundles.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::app::files::DirGuard;
#[cfg(unix)]
use crate::app::native_v3::Negotiated;
pub use crate::app::provider_loader::configured;
use crate::bundle::Bundle;
use crate::plugin::PluginHost;
use crate::provider::http::host_codec::HostProtocol;
use crate::provider::process::ProcessProviderKind;
use crate::provider::{
    KindConflict, Protocol, ProviderKindEntry, ProviderKinds as AbiProviderKinds,
};

#[derive(Clone)]
pub struct ProviderKinds {
    kinds: AbiProviderKinds,
    aliases: BTreeMap<String, String>,
    codecs: BTreeMap<String, Arc<dyn HostProtocol>>,
    process_kinds: BTreeMap<String, Arc<ProcessProviderKind>>,
    bundles: BTreeMap<String, Arc<BundleKinds>>,
}
#[cfg(unix)]
pub(crate) struct NativeKind {
    pub(crate) entry: ProviderKindEntry,
    pub(crate) codec: Arc<dyn HostProtocol>,
    pub(crate) aliases: Vec<String>,
}
pub(crate) struct ProcessProviderHost {
    pub(crate) host: Arc<PluginHost>,
    pub(crate) official: bool,
    pub(crate) config_digest: Option<[u8; 32]>,
    pub(super) _root: DirGuard,
}

impl ProcessProviderHost {
    fn kinds(self: &Arc<Self>) -> Vec<Arc<ProcessProviderKind>> {
        let owner: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(self) as _;
        self.host
            .providers()
            .into_iter()
            .map(|(conn, info)| {
                Arc::new(ProcessProviderKind::new(conn, info).with_owner(Arc::clone(&owner)))
            })
            .collect()
    }
}

pub(crate) enum BundleKinds {
    #[cfg(unix)]
    Native {
        digest: String,
        generation: Arc<Negotiated>,
        official: bool,
    },
    #[cfg(not(unix))]
    NativeStub,
    Process {
        digest: String,
        host: Arc<ProcessProviderHost>,
        kinds: Vec<Arc<ProcessProviderKind>>,
    },
}

impl std::fmt::Debug for ProviderKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.labels()).finish()
    }
}

impl std::ops::Deref for ProviderKinds {
    type Target = AbiProviderKinds;
    fn deref(&self) -> &Self::Target {
        &self.kinds
    }
}

fn conflict(src: &str, name: &str, existing: &str) -> KindConflict {
    KindConflict {
        what: "kind",
        name: name.into(),
        bundle: src.into(),
        existing: existing.into(),
    }
}

/// Flow ids conventionally read `<vendor>-<plan>`. Suggest the same provider
/// name in the terminal and in the server's sign-in form.
pub(crate) fn suggested_oauth_id(oauth_type: &str) -> String {
    let vendor = oauth_type.split('-').next().filter(|s| !s.is_empty());
    suggested_provider_id(vendor.unwrap_or(oauth_type))
}

pub(crate) fn provider_id_chars(label: &str) -> impl Iterator<Item = char> {
    label.chars().map(|c| {
        if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '-'
        }
    })
}

/// Bundle kind and OAuth names allow more characters than provider ids.
pub(crate) fn suggested_provider_id(label: &str) -> String {
    let mut suggested: String = provider_id_chars(label).take(64).collect();
    if suggested == "hya" {
        suggested.push_str("-provider");
    }
    suggested
}

impl ProviderKinds {
    #[must_use]
    pub fn core() -> Self {
        Self {
            kinds: AbiProviderKinds::core(),
            aliases: BTreeMap::new(),
            codecs: BTreeMap::new(),
            process_kinds: BTreeMap::new(),
            bundles: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, src: &str, entry: ProviderKindEntry) -> Result<(), KindConflict> {
        for l in
            std::iter::once(entry.protocol.kind()).chain(entry.protocol.aliases().iter().copied())
        {
            if let Some(ex) = self.aliases.get(l) {
                return Err(conflict(src, l, ex));
            }
        }
        self.kinds.register(src, entry)
    }

    #[cfg(unix)]
    fn register_host(&mut self, src: &str, k: &NativeKind) -> Result<(), KindConflict> {
        let kind = k.entry.protocol.kind().to_owned();
        let mut seen = std::collections::HashSet::from([kind.as_str()]);
        for l in &k.aliases {
            if !seen.insert(l.as_str()) {
                return Err(conflict(src, l, src));
            }
            if let Some(ex) = self.protocol(l) {
                return Err(conflict(src, l, ex.kind()));
            }
        }
        self.register(src, k.entry.clone())?;
        self.aliases
            .extend(k.aliases.iter().map(|l| (l.clone(), kind.clone())));
        self.codecs.insert(kind, k.codec.clone());
        Ok(())
    }

    pub(crate) fn register_process(
        &mut self,
        src: &str,
        k: &Arc<ProcessProviderKind>,
    ) -> Result<(), KindConflict> {
        let kind = k.kind().to_owned();
        let mut seen = std::collections::HashSet::from([kind.as_str()]);
        for l in k.aliases() {
            if !seen.insert(l.as_str()) {
                return Err(conflict(src, l, src));
            }
            if let Some(ex) = self.protocol(l) {
                return Err(conflict(src, l, ex.kind()));
            }
        }
        let entry = ProviderKindEntry {
            protocol: k.protocol_facts(),
            auth_flow: k.auth_flow(),
        };
        self.register(src, entry)?;
        self.aliases
            .extend(k.aliases().iter().map(|l| (l.clone(), kind.clone())));
        self.process_kinds.insert(kind, Arc::clone(k));
        Ok(())
    }

    fn canon<'a>(&'a self, label: &'a str) -> &'a str {
        self.aliases.get(label).map_or(label, String::as_str)
    }

    pub(crate) fn protocol(&self, l: &str) -> Option<&Arc<dyn Protocol>> {
        self.kinds.protocol(self.canon(l))
    }

    /// Offered once under the protocol's own name, in menu order.
    pub(crate) fn protocols(&self) -> impl Iterator<Item = (&str, &dyn Protocol)> {
        self.labels().filter_map(|label| {
            let protocol = self.protocol(label)?;
            (protocol.kind() == label).then_some((label, protocol.as_ref()))
        })
    }

    pub(crate) fn host_codec(&self, l: &str) -> Option<&Arc<dyn HostProtocol>> {
        self.codecs.get(self.canon(l))
    }

    pub(crate) fn process_provider(&self, l: &str) -> Option<&Arc<ProcessProviderKind>> {
        self.process_kinds.get(self.canon(l))
    }

    /// Whether the process reaches its own service without a base URL.
    pub(crate) fn endpoint_optional(&self, l: &str) -> bool {
        self.process_provider(l)
            .is_some_and(|p| !p.info().effective_endpoint().is_required())
    }

    /// Process providers that need their own menu entry instead of an
    /// HTTP form. A registered OAuth flow already has a sign-in entry.
    pub(crate) fn endpointless_providers(&self) -> impl Iterator<Item = &ProcessProviderKind> {
        self.process_kinds
            .values()
            .map(Arc::as_ref)
            .filter(|p| p.info().oauth.is_none() && !p.info().effective_endpoint().is_required())
    }

    pub(crate) fn supports_oauth(&self, l: &str) -> bool {
        self.kinds.supports_oauth(self.canon(l))
    }

    pub(crate) fn labels(&self) -> impl Iterator<Item = &str> {
        let mut v: Vec<_> = self
            .kinds
            .labels()
            .chain(self.aliases.keys().map(String::as_str))
            .collect();
        v.sort_unstable();
        v.into_iter()
    }

    #[cfg(unix)]
    pub(crate) fn preloaded(&self, b: &Bundle, official: bool) -> Option<Arc<Negotiated>> {
        let l = self.bundles.get(&b.identity().id)?;
        match l.as_ref() {
            BundleKinds::Native {
                digest,
                generation,
                official: off,
            } if *digest == b.digest() && *off == official => Some(Arc::clone(generation)),
            _ => None,
        }
    }

    pub(crate) fn preloaded_process(
        &self,
        b: &Bundle,
        config_digest: Option<[u8; 32]>,
        official: bool,
    ) -> Option<Arc<ProcessProviderHost>> {
        let l = self.bundles.get(&b.identity().id)?;
        match l.as_ref() {
            BundleKinds::Process { digest, host, .. }
                if *digest == b.digest()
                    && host.config_digest == config_digest
                    && host.official == official =>
            {
                Some(Arc::clone(host))
            }
            _ => None,
        }
    }

    pub(crate) fn replacement(
        &self,
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Option<Self>, KindConflict> {
        let same = bundles.len() == self.bundles.len()
            && bundles.iter().all(|(id, n)| {
                self.bundles
                    .get(id)
                    .is_some_and(|o| BundleKinds::same_gen(o, n))
            });
        if same {
            return Ok(None);
        }
        Self::from_bundles(bundles).map(Some)
    }

    pub(super) fn mark_unavailable(&mut self, id: &str, reason: String) {
        self.kinds.mark_unavailable(id, reason);
    }

    pub(crate) fn from_bundles(
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Self, KindConflict> {
        let mut kinds = Self::core();
        for (id, b) in &bundles {
            b.mount(&mut kinds, id)?;
        }
        kinds.bundles = bundles;
        Ok(kinds)
    }
}

impl BundleKinds {
    fn same_gen(a: &Arc<Self>, b: &Arc<Self>) -> bool {
        match (a.as_ref(), b.as_ref()) {
            #[cfg(unix)]
            (
                BundleKinds::Native { generation: ag, .. },
                BundleKinds::Native { generation: bg, .. },
            ) => Arc::ptr_eq(ag, bg),
            (BundleKinds::Process { host: ah, .. }, BundleKinds::Process { host: bh, .. }) => {
                Arc::ptr_eq(ah, bh)
            }
            _ => Arc::ptr_eq(a, b),
        }
    }

    #[cfg(any(test, not(unix)))]
    pub(crate) fn load(b: &Bundle, official: bool) -> anyhow::Result<Self> {
        #[cfg(unix)]
        return Ok(Self::negotiated(
            b,
            official,
            Arc::new(Negotiated::load(b, official)?),
        ));
        #[cfg(not(unix))]
        {
            let _ = official;
            crate::tool_loader::load_bundle_v3(b)?;
            Ok(Self::NativeStub)
        }
    }

    #[cfg(unix)]
    pub(crate) fn negotiated(b: &Bundle, official: bool, generation: Arc<Negotiated>) -> Self {
        Self::Native {
            digest: b.digest().to_owned(),
            generation,
            official,
        }
    }

    pub(crate) fn process(b: &Bundle, host: Arc<ProcessProviderHost>) -> Self {
        let kinds = host.kinds();
        Self::Process {
            digest: b.digest().to_owned(),
            host,
            kinds,
        }
    }

    fn mount(&self, kinds: &mut ProviderKinds, id: &str) -> Result<(), KindConflict> {
        match self {
            #[cfg(unix)]
            BundleKinds::Native { generation, .. } => {
                for k in &generation.kinds {
                    kinds.register_host(id, k)?;
                }
            }
            #[cfg(not(unix))]
            BundleKinds::NativeStub => {}
            BundleKinds::Process { kinds: pk, .. } => {
                for k in pk {
                    kinds.register_process(id, k)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "provider_kinds_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "process_provider_tests.rs"]
mod process_provider_tests;
