use crate::provider::{OpenAiChatProtocol, Protocol, oauth::ProviderAuthFlow};
use std::{collections::BTreeMap, sync::Arc};
use thiserror::Error;

#[derive(Clone)]
pub struct ProviderKindEntry {
    pub protocol: Arc<dyn Protocol>,
    pub auth_flow: Option<Arc<dyn ProviderAuthFlow>>,
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("provider {what} `{name}` from {bundle} is already registered by {existing}")]
pub struct KindConflict {
    pub what: &'static str,
    pub name: String,
    pub bundle: String,
    pub existing: String,
}

#[derive(Clone)]
pub struct OAuthKind {
    pub protocol: Arc<dyn Protocol>,
    pub flow: Arc<dyn ProviderAuthFlow>,
}

#[derive(Clone)]
pub struct ProviderKinds {
    kinds: BTreeMap<String, (String, ProviderKindEntry)>,
    flows: BTreeMap<String, (String, OAuthKind)>,
    unavailable: Vec<(String, String)>,
}

impl ProviderKinds {
    #[must_use]
    pub fn core() -> Self {
        let mut s = Self {
            kinds: BTreeMap::new(),
            flows: BTreeMap::new(),
            unavailable: Vec::new(),
        };
        s.insert(
            "core",
            ProviderKindEntry {
                protocol: Arc::new(OpenAiChatProtocol),
                auth_flow: None,
            },
        );
        s
    }
    #[must_use]
    pub fn protocol(&self, l: &str) -> Option<&Arc<dyn Protocol>> {
        self.kinds.get(l).map(|(_, e)| &e.protocol)
    }
    #[must_use]
    pub fn auth_flow(&self, t: &str) -> Option<&Arc<dyn ProviderAuthFlow>> {
        self.oauth_kind(t).map(|k| &k.flow)
    }
    #[must_use]
    pub fn oauth_kind(&self, t: &str) -> Option<&OAuthKind> {
        self.flows.get(t).map(|(_, k)| k)
    }
    #[must_use]
    pub fn supports_oauth(&self, l: &str) -> bool {
        self.kinds
            .get(l)
            .is_some_and(|(_, e)| e.auth_flow.is_some())
    }
    pub fn labels(&self) -> impl Iterator<Item = &str> {
        self.kinds.keys().map(String::as_str)
    }
    /// Returns who registered a kind: a bundle id, or `core` for hya's
    /// built-in OpenAI-compatible protocol.
    #[must_use]
    pub fn source(&self, l: &str) -> Option<&str> {
        self.kinds.get(l).map(|(src, _)| src.as_str())
    }
    /// Returns who registered a sign-in flow: a bundle id.
    #[must_use]
    pub fn flow_source(&self, t: &str) -> Option<&str> {
        self.flows.get(t).map(|(src, _)| src.as_str())
    }
    pub fn oauth_types(&self) -> impl Iterator<Item = &str> {
        self.flows.keys().map(String::as_str)
    }
    pub fn mark_unavailable(&mut self, s: &str, r: impl Into<String>) {
        self.unavailable.push((s.into(), r.into()));
    }
    pub fn unavailable(&self) -> impl Iterator<Item = (&str, &str)> {
        self.unavailable
            .iter()
            .map(|(s, r)| (s.as_str(), r.as_str()))
    }

    pub fn register(&mut self, src: &str, entry: ProviderKindEntry) -> Result<(), KindConflict> {
        let err = |what, name: &str, existing: &str| KindConflict {
            what,
            name: name.into(),
            bundle: src.into(),
            existing: existing.into(),
        };
        for l in labels_of(entry.protocol.as_ref()) {
            if let Some((e, _)) = self.kinds.get(l) {
                return Err(err("kind", l, e));
            }
        }
        if let Some(f) = &entry.auth_flow
            && let Some((e, _)) = self.flows.get(f.oauth_type())
        {
            return Err(err("OAuth type", f.oauth_type(), e));
        }
        self.insert(src, entry);
        Ok(())
    }

    fn insert(&mut self, src: &str, entry: ProviderKindEntry) {
        for l in labels_of(entry.protocol.as_ref()) {
            self.kinds.insert(l.into(), (src.into(), entry.clone()));
        }
        if let Some(f) = &entry.auth_flow {
            self.flows.insert(
                f.oauth_type().into(),
                (
                    src.into(),
                    OAuthKind {
                        protocol: Arc::clone(&entry.protocol),
                        flow: Arc::clone(f),
                    },
                ),
            );
        }
    }
}

fn labels_of(p: &dyn Protocol) -> impl Iterator<Item = &str> {
    std::iter::once(p.kind()).chain(p.aliases().iter().copied())
}
