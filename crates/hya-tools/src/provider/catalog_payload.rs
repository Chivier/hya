//! Stateless catalog shapes, URL construction and payload validation.
use super::ModelCost;
use serde_json::{Map, Value};
use thiserror::Error;

pub const NAME_KEYS: &[&str] = &["display_name", "displayName", "name"];
pub const LABEL_KEYS: &[&str] = &["display_name", "displayName"];
pub type RowReasoning = fn(&Map<String, Value>) -> (Option<String>, Vec<String>);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveredModel {
    pub id: String,
    pub reasoning_default: Option<String>,
    pub reasoning_variants: Vec<String>,
    pub display_name: Option<String>,
    pub context_limit: Option<u32>,
    pub output_limit: Option<u32>,
    pub tools: Option<bool>,
    pub image_input: Option<bool>,
    pub cost: Option<ModelCost>,
}
pub struct RowShape {
    pub arrays: &'static [&'static str],
    pub ids: &'static [&'static str],
    pub names: &'static [&'static str],
    pub string_rows: bool,
    pub reasoning: RowReasoning,
}

impl RowShape {
    pub const DATA: Self = Self {
        arrays: &["data"],
        ids: &["id"],
        names: NAME_KEYS,
        string_rows: false,
        reasoning: |_| (None, Vec::new()),
    };
}

#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum CatalogFailure {
    #[error("invalid provider URL")]
    InvalidUrl,
    #[error("unsafe provider URL")]
    UnsafeUrl,
    #[error("provider catalog redirected")]
    Redirect,
    #[error("provider catalog transport failed")]
    Transport,
    #[error("provider catalog timed out")]
    Timeout,
    #[error("provider catalog returned HTTP {status}")]
    HttpStatus { status: u16 },
    #[error("provider catalog response too large")]
    BodyTooLarge,
    #[error("provider catalog response was not valid JSON")]
    Decode,
    #[error("provider catalog response schema was incompatible")]
    Schema,
    #[error("provider catalog pagination exceeded bounds")]
    PaginationLimit,
}

fn first_limit(obj: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|k| {
        match k.split_once('.') {
            Some((a, b)) => obj.get(a)?.get(b)?,
            None => obj.get(*k)?,
        }
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
    })
}

#[must_use]
pub fn row_metadata(
    obj: &Map<String, Value>,
    name_keys: &[&str],
) -> (Option<String>, Option<u32>, Option<u32>) {
    (
        name_keys.iter().find_map(|k| {
            obj.get(*k)?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                .map(str::to_string)
        }),
        first_limit(
            obj,
            &[
                "context_length",
                "context_window",
                "max_context_length",
                "inputTokenLimit",
                "input_token_limit",
            ],
        ),
        first_limit(
            obj,
            &[
                "max_output_tokens",
                "max_completion_tokens",
                "top_provider.max_completion_tokens",
                "outputTokenLimit",
                "output_token_limit",
            ],
        ),
    )
}

pub fn parse_rows(
    payload: &Value,
    shape: &RowShape,
) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
    let arr = payload
        .as_object()
        .and_then(|o| shape.arrays.iter().find_map(|k| o.get(*k)))
        .and_then(Value::as_array)
        .ok_or(CatalogFailure::Schema)?;
    let mut models = Vec::new();
    for row in arr {
        if shape.string_rows
            && let Some(id) = row.as_str()
        {
            models.push(DiscoveredModel {
                id: id.into(),
                ..DiscoveredModel::default()
            });
            continue;
        }
        let obj = row.as_object().ok_or(CatalogFailure::Schema)?;
        let id = shape
            .ids
            .iter()
            .find_map(|k| obj.get(*k))
            .and_then(Value::as_str)
            .ok_or(CatalogFailure::Schema)?;
        let (reasoning_default, reasoning_variants) = (shape.reasoning)(obj);
        let (display_name, context_limit, output_limit) = row_metadata(obj, shape.names);
        let tools = obj
            .get("tools")
            .and_then(Value::as_bool)
            .or_else(|| obj.get("tool_call").and_then(Value::as_bool))
            .or_else(|| {
                obj.get("supported_parameters")?
                    .as_array()
                    .map(|a| a.iter().any(|k| k.as_str() == Some("tools")))
            });
        let image_input = obj.get("image_input").and_then(Value::as_bool).or_else(|| {
            obj.get("architecture")?
                .get("input_modalities")?
                .as_array()
                .map(|a| a.iter().any(|k| k.as_str() == Some("image")))
        });
        let cost = obj
            .get("cost")
            .and_then(|c| serde_json::from_value::<ModelCost>(c.clone()).ok())
            .map(|c| ModelCost::checked(c.input, c.output, c.cache_read, c.cache_write))
            .unwrap_or_else(|| {
                let p = obj.get("pricing")?;
                let pm = |k| {
                    p.get(k)?
                        .as_str()?
                        .parse::<f64>()
                        .ok()
                        .map(|v| v * 1_000_000.0)
                };
                ModelCost::checked(
                    pm("prompt")?,
                    pm("completion")?,
                    pm("input_cache_read"),
                    pm("input_cache_write"),
                )
            });
        models.push(DiscoveredModel {
            id: id.into(),
            reasoning_default,
            reasoning_variants,
            display_name: display_name.filter(|n| n.trim() != id.trim()),
            context_limit,
            output_limit,
            tools,
            image_input,
            cost,
        });
    }
    Ok(models)
}

pub fn models_resource_url(
    base: &str,
    strip_suffix: Option<&str>,
) -> Result<url::Url, CatalogFailure> {
    let mut url = url::Url::parse(base).map_err(|_| CatalogFailure::InvalidUrl)?;
    let mut path = url.path().trim_end_matches('/').to_string();
    if let Some(s) = strip_suffix
        && path.ends_with(s)
    {
        path.truncate(path.len() - s.len());
    }
    if !path.ends_with("/models") {
        url.set_path(&if path.is_empty() {
            "/models".into()
        } else {
            format!("{path}/models")
        });
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

pub fn append_query(url: &str, key: &str, value: &str) -> Result<String, CatalogFailure> {
    let mut url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    url.query_pairs_mut().append_pair(key, value);
    Ok(url.into())
}

pub(super) fn checked_url(url: &str) -> Result<url::Url, CatalogFailure> {
    let url = url::Url::parse(url).map_err(|_| CatalogFailure::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(CatalogFailure::InvalidUrl);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CatalogFailure::UnsafeUrl);
    }
    Ok(url)
}
