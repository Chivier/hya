//! Catalog row and URL translation.
use super::{ModelCost, Protocol};
use serde_json::Value;
use std::collections::HashSet;
use thiserror::Error;

/// Model metadata extracted from one catalog row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveredModel {
    /// Provider-owned model id with surrounding whitespace removed.
    pub id: String,
    /// Provider-suggested default reasoning effort, when present.
    pub reasoning_default: Option<String>,
    /// Supported reasoning effort labels for this model.
    pub reasoning_variants: Vec<String>,
    /// Human-readable name when the catalog publishes one (`display_name`,
    /// `displayName`, or an OpenRouter-style `name`).
    pub display_name: Option<String>,
    /// Advertised context window in tokens (`context_length`,
    /// `context_window`, or Google `inputTokenLimit`), when published.
    pub context_limit: Option<u32>,
    /// Advertised max output tokens (`max_output_tokens`,
    /// `top_provider.max_completion_tokens`, or Google `outputTokenLimit`).
    pub output_limit: Option<u32>,
    /// Whether tools are advertised.
    pub tools: Option<bool>,
    /// Whether image input is advertised.
    pub image_input: Option<bool>,
    /// Pricing in USD per million tokens.
    pub cost: Option<ModelCost>,
}

/// Read the first non-empty string among `keys`.
fn first_string(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
            .map(str::to_string)
    })
}

/// Read the first positive `u32` token count among `keys` (dotted paths
/// descend one nested object).
fn first_limit(object: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|key| {
        let value = match key.split_once('.') {
            Some((outer, inner)) => object.get(outer)?.get(inner)?,
            None => object.get(*key)?,
        };
        value
            .as_u64()
            .and_then(|tokens| u32::try_from(tokens).ok())
            .filter(|tokens| *tokens > 0)
    })
}

/// Display-name keys of a model row: `name` included (OpenAI-style lists).
pub const NAME_KEYS: &[&str] = &["display_name", "displayName", "name"];
/// Display-name keys where `name` is an id or resource name, not a label.
pub const LABEL_KEYS: &[&str] = &["display_name", "displayName"];

/// Display name and token limits published next to one catalog row.
#[must_use]
pub fn row_metadata(
    object: &serde_json::Map<String, Value>,
    name_keys: &[&str],
) -> (Option<String>, Option<u32>, Option<u32>) {
    let display_name = first_string(object, name_keys);
    let context = first_limit(
        object,
        &[
            "context_length",
            "context_window",
            "max_context_length",
            "inputTokenLimit",
            "input_token_limit",
        ],
    );
    let output = first_limit(
        object,
        &[
            "max_output_tokens",
            "max_completion_tokens",
            "top_provider.max_completion_tokens",
            "outputTokenLimit",
            "output_token_limit",
        ],
    );
    (display_name, context, output)
}

/// Reasoning default and variants a model row publishes.
pub type RowReasoning = fn(&serde_json::Map<String, Value>) -> (Option<String>, Vec<String>);

/// Shape of an id-keyed model list (`{"data": [{"id": …}, …]}` and kin).
pub struct RowShape {
    /// Keys that may hold the row array; the first present one is used.
    pub arrays: &'static [&'static str],
    /// Keys that may hold the row id; the first present one is used.
    pub ids: &'static [&'static str],
    /// Display-name keys ([`NAME_KEYS`] or [`LABEL_KEYS`]).
    pub names: &'static [&'static str],
    /// Whether a bare string row is a model id.
    pub string_rows: bool,
    /// Reasoning default and variants published on a row.
    pub reasoning: RowReasoning,
}

impl RowShape {
    /// OpenAI-compatible `{"data": [{"id": …}]}` without reasoning metadata.
    pub const DATA: Self = Self {
        arrays: &["data"],
        ids: &["id"],
        names: NAME_KEYS,
        string_rows: false,
        reasoning: |_| (None, Vec::new()),
    };
}

fn first_present<'a>(
    object: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    keys.iter().find_map(|key| object.get(*key))
}

/// Parse the rows of an id-keyed model list.
///
/// # Errors
/// [`CatalogFailure::Schema`] when the payload does not have `shape`.
pub fn parse_rows(
    payload: &Value,
    shape: &RowShape,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    let array = payload
        .as_object()
        .and_then(|object| first_present(object, shape.arrays))
        .and_then(Value::as_array)
        .ok_or(CatalogFailure::Schema)?;
    let mut models = Vec::new();
    for row in array {
        if shape.string_rows
            && let Some(id) = row.as_str()
        {
            models.push(DiscoveredModel {
                id: id.to_string(),
                ..DiscoveredModel::default()
            });
            continue;
        }
        let object = row.as_object().ok_or(CatalogFailure::Schema)?;
        let id = first_present(object, shape.ids)
            .and_then(Value::as_str)
            .ok_or(CatalogFailure::Schema)?;
        let (reasoning_default, reasoning_variants) = (shape.reasoning)(object);
        let (display_name, context_limit, output_limit) = row_metadata(object, shape.names);
        models.push(DiscoveredModel {
            id: id.to_string(),
            reasoning_default,
            reasoning_variants,
            display_name: display_name.filter(|name| name.trim() != id.trim()),
            context_limit,
            output_limit,
            tools: object
                .get("tools")
                .and_then(Value::as_bool)
                .or_else(|| object.get("tool_call").and_then(Value::as_bool))
                .or_else(|| {
                    object
                        .get("supported_parameters")?
                        .as_array()
                        .map(|keys| keys.iter().any(|key| key.as_str() == Some("tools")))
                }),
            image_input: object
                .get("image_input")
                .and_then(Value::as_bool)
                .or_else(|| {
                    object
                        .get("architecture")?
                        .get("input_modalities")?
                        .as_array()
                        .map(|inputs| inputs.iter().any(|input| input.as_str() == Some("image")))
                }),
            cost: object
                .get("cost")
                .and_then(|cost| serde_json::from_value(cost.clone()).ok())
                .or_else(|| {
                    let price = object.get("pricing")?;
                    let per_million = |key| {
                        price
                            .get(key)?
                            .as_str()?
                            .parse::<f64>()
                            .ok()
                            .map(|v| v * 1_000_000.0)
                    };
                    Some(ModelCost {
                        input: per_million("prompt")?,
                        output: per_million("completion")?,
                        cache_read: per_million("input_cache_read"),
                        cache_write: per_million("input_cache_write"),
                    })
                }),
        });
    }
    Ok(models)
}

/// Safe bounded reason that a provider catalog could not be used.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum CatalogFailure {
    /// Provider URL syntax or scheme is not supported.
    #[error("invalid provider URL")]
    InvalidUrl,
    /// Provider response did not match its declared protocol shape.
    #[error("provider catalog response schema was incompatible")]
    Schema,
    /// Pagination cursor was malformed, repeated, or exceeded the bound.
    #[error("provider catalog pagination exceeded bounds")]
    PaginationLimit,
}

/// `<base>/models` (unless the path already ends in `/models`), after
/// dropping `strip_suffix` from the path; query and fragment are cleared.
///
/// # Errors
/// [`CatalogFailure::InvalidUrl`] when `base` is not a URL.
pub fn models_resource_url(
    base: &str,
    strip_suffix: Option<&str>,
) -> Result<url::Url, CatalogFailure> {
    let mut url = url::Url::parse(base).map_err(|_| CatalogFailure::InvalidUrl)?;
    let mut path = url.path().trim_end_matches('/').to_string();
    if let Some(suffix) = strip_suffix
        && path.ends_with(suffix)
    {
        path.truncate(path.len() - suffix.len());
    }
    if !path.ends_with("/models") {
        path = if path.is_empty() {
            "/models".to_string()
        } else {
            format!("{path}/models")
        };
        url.set_path(&path);
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// `url` with `key=value` appended to its query.
///
/// # Errors
/// [`CatalogFailure::InvalidUrl`] when `url` is not a URL.
pub fn append_query(url: &str, key: &str, value: &str) -> Result<String, CatalogFailure> {
    let mut url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    url.query_pairs_mut().append_pair(key, value);
    Ok(url.into())
}

/// Parse one catalog page with `protocol` and normalize its model ids.
///
/// Public for deterministic fixture tests; network requests and pagination
/// remain owned by [`discover_models`].
pub fn parse_catalog_payload(
    protocol: &dyn Protocol,
    payload: &Value,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    protocol.parse_models(payload).map(normalize_models)
}

fn normalize_models(models: Vec<DiscoveredModel>) -> Vec<DiscoveredModel> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter_map(|mut model| {
            let trimmed = model.id.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return None;
            }
            if !seen.insert(trimmed.to_string()) {
                return None;
            }
            model.id = trimmed.to_string();
            Some(model)
        })
        .collect()
}
