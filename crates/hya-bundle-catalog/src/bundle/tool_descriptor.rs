//! Decode prepared tool metadata without opening a runtime or a shared library.

use hya_domain::domain::{bundle::PreparedResource, effects::EffectSelector};
use serde_json::Value;

/// Resolve a single tool or its named entry in a multi-tool descriptor.
pub fn tool_descriptor_value(resource: &PreparedResource) -> Result<Value, String> {
    let path = &resource.source_path;
    let mut value: Value = if path.ends_with(".json") {
        serde_json::from_slice(resource.content.as_bytes()).map_err(|e| format!("{path}: {e}"))?
    } else {
        serde_norway::from_str(&resource.content).map_err(|e| format!("{path}: {e}"))?
    };
    if let Some(tools) = value.get_mut("tools") {
        return tools
            .as_array_mut()
            .and_then(|t| {
                t.iter_mut()
                    .find(|v| v.get("name").and_then(Value::as_str) == Some(&resource.local_id))
            })
            .map(Value::take)
            .ok_or_else(|| format!("{path}: no entry for `{}`", resource.local_id));
    }
    Ok(value)
}

/// Read the alias names declared by a tool descriptor in a prepared bundle.
pub fn tool_descriptor_aliases(resource: &PreparedResource) -> Result<Vec<String>, String> {
    let path = resource.source_path.as_str();
    if !(path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")) {
        return Ok(Vec::new());
    }
    let val = tool_descriptor_value(resource)?;
    Ok(extract_descriptor_aliases(&val))
}

pub(crate) fn extract_descriptor_aliases(value: &Value) -> Vec<String> {
    let Some(arr) = value.get("aliases").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("name").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .collect()
}

/// Read the effects declared by a tool descriptor in a prepared bundle.
pub fn tool_effect_selector(resource: &PreparedResource) -> Result<Option<EffectSelector>, String> {
    let path = resource.source_path.as_str();
    if !(path.ends_with(".json") || path.ends_with(".yaml") || path.ends_with(".yml")) {
        return Ok(None);
    }
    match tool_descriptor_value(resource)?.get_mut("effects") {
        Some(value) => serde_json::from_value(value.take()).map_err(|e| format!("{path}: {e}")),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_domain::domain::effects::EffectClass;

    fn resource(path: &str, content: &str) -> PreparedResource {
        PreparedResource {
            local_id: "read".into(),
            stable_id: "example/read".into(),
            source_path: path.into(),
            content: content.into(),
            digest: String::new(),
            binary_base64: None,
            aliases: Vec::new(),
            overrides: None,
        }
    }

    #[test]
    fn process_and_native_descriptors_select_the_same_effects() -> Result<(), String> {
        let json = resource(
            "read.json",
            r#"{"name":"read","effects":{"effect_class":"read_only"}}"#,
        );
        let yaml = resource(
            "tools.yaml",
            "tools:\n  - name: write\n  - name: read\n    effects: {effect_class: read_only}\n",
        );
        let effects = tool_effect_selector(&json)?.ok_or("missing read effects")?;
        assert_eq!(effects.effect_class, EffectClass::ReadOnly);
        assert_eq!(tool_effect_selector(&yaml)?, Some(effects));
        assert_eq!(
            tool_effect_selector(&resource("tool.ts", "export default {}")),
            Ok(None)
        );
        assert!(tool_effect_selector(&resource("tools.yml", "tools: []")).is_err());
        assert!(tool_effect_selector(&resource("bad.json", r#"{"effects":{}}"#)).is_err());
        let json_aliases = resource(
            "read.json",
            r#"{"name":"read","aliases":["r",{"name":"inspect","visibility":"hidden"}]}"#,
        );
        assert_eq!(
            tool_descriptor_aliases(&json_aliases)?,
            vec!["r".to_owned(), "inspect".to_owned()]
        );
        let yaml_aliases = resource(
            "tools.yaml",
            "tools:\n  - name: read\n    aliases:\n      - name: cat\n",
        );
        assert_eq!(
            tool_descriptor_aliases(&yaml_aliases)?,
            vec!["cat".to_owned()]
        );
        Ok(())
    }
}
