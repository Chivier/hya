pub use crate::provider::compat::{MaxTokensField, ModelCompat, ModelCost, ReasoningField};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::LazyLock,
};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct RegistryLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u32>,
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct RegistryModalities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<String>>,
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct RegistryModel {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "is_default")]
    pub limit: RegistryLimits,
    #[serde(
        deserialize_with = "registry_cost",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost: Option<ModelCost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(skip_serializing_if = "is_default")]
    pub modalities: RegistryModalities,
    #[serde(rename = "tool_call", skip_serializing_if = "Option::is_none")]
    pub tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_caching: Option<bool>,
    #[serde(skip_serializing_if = "is_default")]
    pub compat: ModelCompat,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Family {
    models: BTreeMap<String, RegistryModel>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ModelRegistry(HashMap<String, Family>);

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

fn registry_cost<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<ModelCost>, D::Error> {
    #[derive(Deserialize)]
    struct R {
        input: f64,
        output: f64,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
    }
    Ok(Option::<R>::deserialize(de)?
        .and_then(|r| ModelCost::checked(r.input, r.output, r.cache_read, r.cache_write)))
}

pub fn parse_models_dev_json(raw: &str) -> Result<ModelRegistry, serde_json::Error> {
    parse_registry(raw, None)
}

#[doc(hidden)]
pub fn parse_models_dev_json_for_families(
    raw: &str,
    f: &BTreeSet<&str>,
) -> Result<ModelRegistry, serde_json::Error> {
    parse_registry(
        raw,
        Some(&f.iter().map(|k| canonical_family_key(k)).collect()),
    )
}

#[must_use]
pub fn embedded_registry() -> &'static ModelRegistry {
    static REG: LazyLock<ModelRegistry> =
        LazyLock::new(
            || match parse_models_dev_json(include_str!("registry.json")) {
                Ok(r) => r,
                Err(e) => panic!("invalid embedded model registry: {e}"),
            },
        );
    &REG
}

#[doc(hidden)]
#[must_use]
pub fn canonical_family_key(f: &str) -> &str {
    match f {
        "grok" | "x-ai" | "grok-build" => "xai",
        "openai-compatible" | "openai-completion" => "openai",
        _ => f,
    }
}

fn parse_registry(
    raw: &str,
    families: Option<&BTreeSet<&str>>,
) -> Result<ModelRegistry, serde_json::Error> {
    #[derive(Deserialize)]
    struct RawFam<'a> {
        #[serde(borrow)]
        models: HashMap<String, &'a RawValue>,
    }
    fn obj<'a, T: Deserialize<'a>>(r: &'a RawValue) -> Option<T> {
        r.get()
            .starts_with('{')
            .then(|| serde_json::from_slice(r.get().as_bytes()).ok())
            .flatten()
    }
    let mut reg = HashMap::new();
    for (id, raw_fam) in serde_json::from_slice::<HashMap<String, &RawValue>>(raw.as_bytes())? {
        if families.is_some_and(|f| !f.contains(id.as_str())) {
            continue;
        }
        let Some(fam) = obj::<RawFam<'_>>(raw_fam) else {
            continue;
        };
        let models: BTreeMap<_, _> = fam
            .models
            .into_iter()
            .filter_map(|(mid, raw_m)| {
                let mut m = obj::<RegistryModel>(raw_m)?;
                m.compat.headers.clear();
                m.name = m.name.and_then(|mut s| {
                    s.retain(|c| !c.is_control());
                    let t = s.trim().to_owned();
                    (!t.is_empty()).then_some(t)
                });
                Some((mid, m))
            })
            .collect();
        if !models.is_empty() {
            reg.insert(id, Family { models });
        }
    }
    Ok(ModelRegistry(reg))
}

fn strip_model_qualifiers(id: &str) -> &str {
    let head = id
        .rsplit_once('#')
        .filter(|(_, v)| !v.is_empty())
        .map_or(id, |(h, _)| h);
    head.split_once('@')
        .filter(|(h, _)| !h.is_empty())
        .map_or(head, |(h, _)| h)
}

impl ModelRegistry {
    pub fn models(&self, family: &str) -> impl Iterator<Item = (&str, &RegistryModel)> {
        self.0
            .get(canonical_family_key(family))
            .into_iter()
            .flat_map(|f| f.models.iter().map(|(id, m)| (id.as_str(), m)))
    }

    #[must_use]
    pub fn get(&self, family: &str, id: &str) -> Option<&RegistryModel> {
        let fk = canonical_family_key(family);
        if let Some(m) = self.0.get(fk).and_then(|f| f.models.get(id)) {
            return Some(m);
        }
        let clean = strip_model_qualifiers(id);
        if clean != id
            && let Some(m) = self.0.get(fk).and_then(|f| f.models.get(clean))
        {
            return Some(m);
        }
        if let Some((v, b)) = clean.split_once('/') {
            let vf = canonical_family_key(v.trim_start_matches('~'));
            if let Some(m) = self
                .0
                .get(vf)
                .and_then(|f| f.models.get(b))
                .or_else(|| self.0.get(fk)?.models.get(b))
            {
                return Some(m);
            }
            if let Some((v2, b2)) = b.rsplit_once('/') {
                let vf2 = canonical_family_key(v2.trim_start_matches('~'));
                return self
                    .0
                    .get(vf2)
                    .and_then(|f| f.models.get(b2))
                    .or_else(|| self.0.get(fk)?.models.get(b2));
            }
            return None;
        }
        let mut bare = self
            .0
            .get(fk)?
            .models
            .iter()
            .filter(|(k, _)| k.split_once('/').is_some_and(|(_, b)| b == clean));
        let first = bare.next()?.1;
        bare.next().is_none().then_some(first)
    }

    #[must_use]
    pub fn get_by_model_id(&self, id: &str) -> Option<&RegistryModel> {
        let clean = strip_model_qualifiers(id);
        if let Some((v, b)) = clean.rsplit_once('/')
            && let Some(m) = self.get(v.trim_start_matches('~'), b)
        {
            return Some(m);
        }
        let bare = clean.rsplit_once('/').map_or(clean, |(_, tail)| tail);
        for preferred in [
            "deepseek",
            "openai",
            "anthropic",
            "google",
            "xai",
            "ollama",
            "lmstudio",
        ] {
            if let Some(m) = self.0.get(preferred).and_then(|f| f.models.get(bare)) {
                return Some(m);
            }
        }
        self.0.get("openrouter")?.models.get(clean)
    }
}
