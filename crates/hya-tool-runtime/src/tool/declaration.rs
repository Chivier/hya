use std::{collections::HashSet, fmt::Write as _};

use hya_domain::domain::ToolSchema;
use serde_json::{Map, Value};

pub fn identifier(name: &str) -> String {
    name.char_indices()
        .map(|(i, c)| {
            if c.is_ascii_alphabetic() || matches!(c, '_' | '$') || (i > 0 && c.is_ascii_digit()) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

pub fn signature(s: &ToolSchema) -> String {
    let args = render_ty(&s.input_schema, &s.input_schema, 0, 0);
    let out = s
        .output_schema
        .as_ref()
        .map_or_else(|| "any".into(), |o| render_ty(o, o, 0, 0));
    format!(
        "{}(args: {args}): Promise<{out}>;",
        identifier(s.name.as_str())
    )
}

pub fn declaration(s: &ToolSchema) -> String {
    format!("{}{}", doc(&s.description, ""), signature(s))
}

fn doc(text: &str, indent: &str) -> String {
    let t = text.trim().replace("*/", "*\\/");
    if t.is_empty() {
        String::new()
    } else if !t.contains('\n') {
        format!("{indent}/** {t} */\n")
    } else {
        let mut out = format!("{indent}/**\n");
        for l in t.lines() {
            let _ = writeln!(out, "{indent} *{}{l}", if l.is_empty() { "" } else { " " });
        }
        let _ = writeln!(out, "{indent} */");
        out
    }
}

fn render_ty(root: &Value, schema: &Value, indent: usize, refs: usize) -> String {
    let Value::Object(map) = schema else {
        return if schema == &Value::Bool(false) {
            "never"
        } else {
            "any"
        }
        .into();
    };
    if let Some(t) = map.get("$ref").and_then(Value::as_str) {
        let resolved = t.strip_prefix("#/").and_then(|p| {
            p.split('/')
                .try_fold(root, |v, s| v.get(s.replace("~1", "/").replace("~0", "~")))
        });
        return match resolved {
            Some(x) if refs < 4 => render_ty(root, x, indent, refs + 1),
            _ => "any".into(),
        };
    }
    if let Some(c) = map.get("const") {
        return c.to_string();
    }
    if let Some(Value::Array(vs)) = map.get("enum") {
        return dedup_join(vs.iter().map(Value::to_string), " | ");
    }
    for (k, sep) in [("oneOf", " | "), ("anyOf", " | "), ("allOf", " & ")] {
        if let Some(Value::Array(vs)) = map.get(k) {
            return dedup_join(vs.iter().map(|v| render_ty(root, v, indent, refs)), sep);
        }
    }
    match map.get("type") {
        Some(Value::String(k)) => render_kind(root, k, map, indent, refs),
        Some(Value::Array(ks)) => dedup_join(
            ks.iter()
                .filter_map(Value::as_str)
                .map(|k| render_kind(root, k, map, indent, refs)),
            " | ",
        ),
        _ if map.contains_key("properties") => render_obj(root, map, indent, refs),
        _ => "any".into(),
    }
}

fn render_kind(
    root: &Value,
    kind: &str,
    map: &Map<String, Value>,
    indent: usize,
    refs: usize,
) -> String {
    match kind {
        "string" | "boolean" | "null" => kind.into(),
        "number" | "integer" => "number".into(),
        "object" => render_obj(root, map, indent, refs),
        "array" => match map.get("items") {
            Some(Value::Array(items)) => format!(
                "[{}]",
                items
                    .iter()
                    .map(|i| render_ty(root, i, indent, refs))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some(item) => {
                let t = render_ty(root, item, indent, refs);
                if t.contains(['|', '&']) && !t.starts_with('{') {
                    format!("({t})[]")
                } else {
                    format!("{t}[]")
                }
            }
            None => "any[]".into(),
        },
        _ => "any".into(),
    }
}

fn render_obj(root: &Value, map: &Map<String, Value>, indent: usize, refs: usize) -> String {
    let extra = map.get("additionalProperties");
    let Some(props) = map
        .get("properties")
        .and_then(Value::as_object)
        .filter(|p| !p.is_empty())
    else {
        return match extra {
            Some(Value::Bool(false)) => "{}".into(),
            Some(e @ Value::Object(_)) => {
                format!("Record<string, {}>", render_ty(root, e, indent, refs))
            }
            _ => "Record<string, any>".into(),
        };
    };
    let req: Vec<_> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (inner, mut out) = ("  ".repeat(indent + 1), String::from("{\n"));
    for (name, prop) in props {
        if let Some(d) = prop.get("description").and_then(Value::as_str) {
            out.push_str(&doc(d, &inner));
        }
        let key = if identifier(name) == *name {
            name.clone()
        } else {
            Value::String(name.clone()).to_string()
        };
        let opt = if req.contains(&name.as_str()) {
            ""
        } else {
            "?"
        };
        let _ = writeln!(
            out,
            "{inner}{key}{opt}: {};",
            render_ty(root, prop, indent + 1, refs)
        );
    }
    if let Some(e @ Value::Object(_)) = extra {
        let _ = writeln!(
            out,
            "{inner}[key: string]: {};",
            render_ty(root, e, indent + 1, refs)
        );
    }
    let _ = write!(out, "{}}}", "  ".repeat(indent));
    out
}

fn dedup_join(parts: impl Iterator<Item = String>, sep: &str) -> String {
    let mut seen = HashSet::new();
    let parts: Vec<_> = parts.filter(|p| seen.insert(p.clone())).collect();
    if parts.is_empty() {
        "never".into()
    } else {
        parts.join(sep)
    }
}
