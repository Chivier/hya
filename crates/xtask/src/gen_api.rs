//! `gen-api` and `gen-relay` — regenerate the hya v2 and relay protobuf contracts.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

#[path = "../../../proto/hya/v2_contract.rs"]
mod contract;

use contract::{Contract, Field, expand, grpc_routes, parse_contract};

#[cfg(test)]
pub(crate) fn workspace_root() -> Result<PathBuf> {
    Ok(crate::root())
}

fn descriptor(root: &Path, source: &str, name: &str) -> Result<Vec<PathBuf>> {
    let out = root.join("target/xtask");
    fs::create_dir_all(&out)?;
    crate::codegen::compile(root, source, &out.join(name), false)
}

pub fn run(_args: Vec<String>) -> Result<()> {
    let root = crate::root();
    let protos = descriptor(&root, "proto/hya/v2", "hya-v2-descriptor.bin")?;
    let c = parse_contract(&protos)?;
    crate::write_file(
        &root.join("target/xtask/grpc_generated.rs"),
        grpc_routes(&c)?,
    )?;
    let docs = root.join("docs/protocol");
    write_api_reference(&docs.join("api-reference.md"), &c)?;
    let tui_ops = root.join("packages/hya-tui/src/operations.json");
    write_openapi_and_tui_ops(&docs.join("openapi.json"), &tui_ops, &c)?;
    let rpcs: usize = c.services.iter().map(|s| s.rpcs.len()).sum();
    println!(
        "gen-api: {} services, {rpcs} rpcs, {} messages",
        c.services.len(),
        c.messages.len()
    );
    Ok(())
}

pub fn run_relay(_args: Vec<String>) -> Result<()> {
    descriptor(
        &crate::root(),
        "proto/hya/relay/v1",
        "hya-relay-v1-descriptor.bin",
    )?;
    println!("gen-relay: regenerated the relay descriptor");
    Ok(())
}

fn push_doc(out: &mut String, doc: &[String]) {
    for l in doc {
        let _ = writeln!(out, "{l}");
    }
}

fn write_api_reference(path: &Path, c: &Contract) -> Result<()> {
    let mut out = String::from(
        "# hya API v2 Reference\n\n\
         Generated from `proto/hya/v2` by `cargo run -p xtask -- gen-api`; do not edit by hand.\n\
         The same contract is served over HTTP/JSON+SSE and gRPC. Every rpc lists its\n\
         HTTP binding (`method path`) and its fully-qualified gRPC method\n\
         (`hya.v2.<Service>.<Rpc>`).\n\n\
         Conventions: pagination uses opaque cursors; errors use the stable code\n\
         table (`hya_api::error`); timestamps are RFC 3339 strings in JSON. An `ANY`\n\
         binding accepts GET, POST, PUT, PATCH, and DELETE on one path (the request\n\
         message names the method), and its trailing `{path}` spans every remaining\n\
         path segment.\n\n## Contents\n\n",
    );
    for s in &c.services {
        writeln!(
            out,
            "- [{} service](#service-{})",
            s.name,
            s.name.to_lowercase()
        )?;
    }
    out.push_str("- [Messages](#messages)\n- [Enums](#enums)\n\n---\n\n");
    for s in &c.services {
        writeln!(out, "## Service `{}`\n", s.name)?;
        push_doc(&mut out, &s.doc);
        out.push_str("\n| RPC | HTTP | gRPC | Request | Response |\n|---|---|---|---|---|\n");
        for r in &s.rpcs {
            let st = if r.streaming { " (stream)" } else { "" };
            let (inp, outp) = (
                r.input.trim_start_matches("hya.v2."),
                r.output.trim_start_matches("hya.v2."),
            );
            writeln!(
                out,
                "| `{}` | `{} {}{st}` | `hya.v2.{}.{}` | `{inp}` | `{outp}` |",
                r.name, r.method, r.path, s.name, r.name
            )?;
        }
        out.push('\n');
        for r in s.rpcs.iter().filter(|r| !r.doc.is_empty()) {
            writeln!(out, "### `{}.{}`\n", s.name, r.name)?;
            push_doc(&mut out, &r.doc);
            out.push('\n');
        }
    }
    out.push_str("## Messages\n\n");
    for m in &c.messages {
        writeln!(out, "### `{}`\n", m.name)?;
        push_doc(&mut out, &m.doc);
        out.push_str("\n| Field | Type | Description |\n|---|---|---|\n");
        for f in &m.items {
            let mut k = if f.label.is_empty() {
                f.kind.clone()
            } else {
                format!("{} {}", f.label, f.kind)
            };
            if let Some(o) = &f.oneof {
                k = format!("oneof `{o}`: {k}");
            }
            writeln!(
                out,
                "| `{}` ({}) | `{k}` | {} |",
                f.name,
                f.number,
                f.doc.join(" ")
            )?;
        }
        out.push('\n');
    }
    out.push_str("## Enums\n\n");
    for e in &c.enums {
        writeln!(out, "### `{}`\n", e.name)?;
        push_doc(&mut out, &e.doc);
        out.push_str("\n| Value | Number | Description |\n|---|---|---|\n");
        for (n, num, com) in &e.items {
            writeln!(out, "| `{n}` | {num} | {} |", com.join(" "))?;
        }
        out.push('\n');
    }
    crate::write_file(path, out)
}

fn write_openapi_and_tui_ops(openapi: &Path, tui_ops: &Path, c: &Contract) -> Result<()> {
    let (mut paths, mut ops) = (BTreeMap::<String, Map<String, Value>>::new(), Vec::new());
    for s in &c.services {
        for r in &s.rpcs {
            let any = r.method == "ANY";
            for m in expand(&r.method) {
                let (ml, mu) = (m.to_lowercase(), m.to_uppercase());
                let op_id = if any {
                    format!("{}.{}.{ml}", s.name, r.name)
                } else {
                    format!("{}.{}", s.name, r.name)
                };
                let mut op = json!({
                    "operationId": op_id,
                    "summary": r.doc.first().cloned().unwrap_or_default(),
                    "tags": [s.name],
                    "x-grpc-method": format!("hya.v2.{}.{}", s.name, r.name),
                    "x-server-streaming": r.streaming
                });
                if any && let Some(o) = op.as_object_mut() {
                    o.insert("x-hya-any-method".into(), Value::Bool(true));
                }
                paths.entry(r.path.clone()).or_default().insert(ml, op);
                let row = json!({"method": mu, "path": r.path, "operationId": op_id, "streaming": r.streaming});
                ops.push((r.path.clone(), mu, row));
            }
        }
    }
    let mut schemas = Map::new();
    for m in &c.messages {
        let props: Map<_, _> = m
            .items
            .iter()
            .map(|f| {
                (
                    heck::AsLowerCamelCase(&f.name).to_string(),
                    json_schema_type(f),
                )
            })
            .collect();
        schemas.insert(
            m.name.clone(),
            json!({"type": "object", "description": m.doc.join(" "), "properties": props}),
        );
    }
    for e in &c.enums {
        let vals: Vec<_> = e.items.iter().map(|(v, _, _)| v.clone()).collect();
        schemas.insert(
            e.name.clone(),
            json!({"type": "string", "description": e.doc.join(" "), "enum": vals}),
        );
    }
    let doc = json!({
        "openapi": "3.1.0",
        "info": {"title": "hya API v2", "summary": "Generated from proto/hya/v2 by cargo run -p xtask -- gen-api; do not edit by hand.", "version": "2.0.0"},
        "paths": Value::Object(paths.into_iter().map(|(k, v)| (k, Value::Object(v))).collect()),
        "components": {"schemas": Value::Object(schemas)},
    });
    crate::write_file(openapi, serde_json::to_string_pretty(&doc)?)?;
    ops.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let body = ops
        .into_iter()
        .map(|(_, _, v)| Ok(format!("  {}", serde_json::to_string(&v)?)))
        .collect::<Result<Vec<_>>>()?
        .join(",\n");
    crate::write_file(tui_ops, format!("[\n{body}\n]\n"))
}

fn json_schema_type(f: &Field) -> Value {
    let prim = |k: &str| match k {
        "bool" => Some(json!({"type": "boolean"})),
        "uint32" | "uint64" | "int32" | "int64" => {
            Some(json!({"type": "integer", "format": "int64"}))
        }
        _ => None,
    };
    let base = prim(&f.kind).unwrap_or_else(|| match f.kind.as_str() {
        "string" => json!({"type": "string"}),
        "bytes" => json!({"type": "string", "contentEncoding": "base64"}),
        "float" | "double" => json!({"type": "number"}),
        "google.protobuf.Timestamp" => json!({"type": "string", "format": "date-time"}),
        "google.protobuf.Struct" => json!({"type": "object"}),
        "google.protobuf.Value" => json!({}),
        other => other
            .strip_prefix("map<")
            .and_then(|s| s.strip_suffix('>'))
            .and_then(|s| s.split_once(','))
            .map_or_else(
                || json!({"$ref": format!("#/components/schemas/{other}")}),
                |(k, v)| json!({
                    "type": "object",
                    "additionalProperties": prim(v.trim()).unwrap_or_else(|| json!({"type": "string"})),
                    "x-map-key": if k.trim().is_empty() { "string" } else { k.trim() }
                }),
            ),
    });
    if f.label == "repeated" {
        json!({"type": "array", "items": base})
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openapi_uses_json_field_names_and_keeps_map_fields() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let proto = dir.path().join("field.proto");
        fs::write(
            &proto,
            "syntax = \"proto3\";\npackage hya.v2;\nmessage Marker {}\nmessage Fields {\n  map<string, string> form_values = 1;\n  Marker marker = 2;\n}\n",
        )?;
        let out = dir.path().join("openapi.json");
        write_openapi_and_tui_ops(
            &out,
            &dir.path().join("ops.json"),
            &parse_contract(&[proto])?,
        )?;
        let doc: Value = serde_json::from_slice(&fs::read(out)?)?;
        assert_eq!(doc["components"]["schemas"]["Marker"]["type"], "object");
        let field = &doc["components"]["schemas"]["Fields"]["properties"]["formValues"];
        assert_eq!(field["additionalProperties"]["type"], "string");
        Ok(())
    }

    #[test]
    fn any_mapping_binds_every_method_and_collides_with_explicit_ones() -> Result<()> {
        let parse = |body| -> Result<Contract> {
            let dir = tempfile::tempdir()?;
            let proto = dir.path().join("demo.proto");
            fs::write(
                &proto,
                format!("syntax = \"proto3\";\npackage hya.v2;\n{body}"),
            )?;
            parse_contract(&[proto])
        };
        let ok = parse(
            "service Demo {\n  // hya.http: ANY /v2/demo/{path}\n  rpc Invoke(A) returns (B);\n  // hya.http: GET /v2/demo\n  rpc List(A) returns (B);\n}\n",
        )?;
        assert_eq!(ok.services[0].rpcs[0].method, "ANY");
        let Err(err) = parse(
            "service Demo {\n  // hya.http: ANY /v2/demo/{path}\n  rpc Invoke(A) returns (B);\n  // hya.http: PATCH /v2/demo/{path}\n  rpc Patch(A) returns (B);\n}\n",
        ) else {
            anyhow::bail!("expected collision");
        };
        assert!(err.to_string().contains("duplicate HTTP mapping PATCH"));
        assert!(
            parse("service Demo {\n  // hya.http: HEAD /v2/demo\n  rpc Head(A) returns (B);\n}\n")
                .is_err()
        );
        Ok(())
    }
}
