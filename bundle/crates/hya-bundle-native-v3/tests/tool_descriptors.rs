//! Every bundle tool descriptor must declare `items` on each array schema.
//!
//! The host sends `tools/*.json` `parameters` to providers verbatim, and
//! Gemini rejects a whole request when any array schema lacks `items`.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

use serde_json::Value;

fn descriptors(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if !matches!(name, "node_modules" | "target" | "dist") {
                descriptors(&path, out);
            }
        } else if name.ends_with(".json")
            && path.parent().and_then(Path::file_name) == Some("tools".as_ref())
        {
            out.push(path);
        }
    }
}

fn is_array(schema: &Value) -> bool {
    match &schema["type"] {
        Value::String(t) => t == "array",
        Value::Array(ts) => ts.iter().any(|t| t == "array"),
        _ => false,
    }
}

fn arrays_without_items(schema: &Value, at: &str, out: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            if is_array(schema) && !map.contains_key("items") {
                out.push(at.to_owned());
            }
            for (k, v) in map {
                arrays_without_items(v, &format!("{at}.{k}"), out);
            }
        }
        Value::Array(vs) => {
            for (i, v) in vs.iter().enumerate() {
                arrays_without_items(v, &format!("{at}[{i}]"), out);
            }
        }
        _ => {}
    }
}

#[test]
fn tool_descriptor_arrays_declare_items() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bundles");
    let mut files = Vec::new();
    descriptors(&root, &mut files);
    assert!(!files.is_empty(), "no tool descriptors under {root:?}");
    let mut missing = Vec::new();
    for f in files {
        let d: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", f.display()));
        let rel = f.strip_prefix(&root).unwrap_or(&f).display().to_string();
        arrays_without_items(
            &d["parameters"],
            &format!("{rel}: parameters"),
            &mut missing,
        );
    }
    assert!(
        missing.is_empty(),
        "array schemas without items:\n{}",
        missing.join("\n")
    );
}

#[test]
fn detects_nested_array_without_items() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "ok": { "type": "array", "items": { "type": "string" } },
            "bad": { "type": "object", "properties": { "xs": { "type": ["array", "null"] } } }
        }
    });
    let mut missing = Vec::new();
    arrays_without_items(&schema, "p", &mut missing);
    assert_eq!(missing, ["p.properties.bad.properties.xs"]);
}
