//! The v2 HTTP annotations and service definitions drive both documentation
//! and the host's unary gRPC bindings. Validate collisions before emitting either.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};

const HTTP_METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];
const DIRECT_RPCS: [&str; 9] = [
    "StreamSessionEvents",
    "StreamGlobalEvents",
    "OpenMcpSession",
    "StreamPty",
    "InvokeSessionBundleApi",
    "InvokeGlobalBundleApi",
    "InvokeGlobalLogicalApi",
    "InvokeSessionLogicalApi",
    "WaitTurn",
];

#[derive(Default)]
pub struct Contract {
    pub services: Vec<Service>,
    pub messages: Vec<Named<Field>>,
    pub enums: Vec<Named<(String, String, Vec<String>)>>,
}
pub struct Service {
    pub name: String,
    pub doc: Vec<String>,
    pub rpcs: Vec<Rpc>,
}
pub struct Named<T> {
    pub name: String,
    pub doc: Vec<String>,
    pub items: Vec<T>,
}
pub struct Rpc {
    pub name: String,
    pub doc: Vec<String>,
    pub method: String,
    pub path: String,
    pub input: String,
    pub output: String,
    pub streaming: bool,
}
pub struct Field {
    pub name: String,
    pub number: String,
    pub kind: String,
    pub label: String,
    pub oneof: Option<String>,
    pub doc: Vec<String>,
}

pub fn expand(m: &str) -> Vec<&str> {
    if m == "ANY" {
        HTTP_METHODS.to_vec()
    } else {
        vec![m]
    }
}

fn block_name(line: &str, kw: &str) -> Option<String> {
    line.strip_prefix(kw)?
        .strip_suffix('{')
        .map(|s| s.trim().to_owned())
}

pub fn parse_contract(protos: &[PathBuf]) -> Result<Contract> {
    enum Scope {
        Msg(usize),
        Enum(usize),
        Oneof(String),
    }
    let (mut c, mut seen) = (
        Contract::default(),
        BTreeMap::<(String, String), String>::new(),
    );
    for proto in protos {
        let (mut doc, mut http, mut depth, mut stack) = (Vec::new(), None, 0usize, Vec::new());
        for line in fs::read_to_string(proto)?.lines().map(str::trim) {
            if let Some(body) = line
                .strip_prefix("//")
                .map(|s| s.trim_start_matches('/').trim())
            {
                if let Some(m) = body.strip_prefix("hya.http:").map(str::trim) {
                    let (meth, path) = m
                        .split_once(' ')
                        .with_context(|| format!("malformed hya.http: {m}"))?;
                    ensure!(
                        meth == "ANY" || HTTP_METHODS.contains(&meth),
                        "unsupported hya.http method `{meth}`"
                    );
                    http = Some((meth.to_owned(), path.to_owned()));
                } else {
                    doc.push(body.to_owned());
                }
            } else if line.starts_with("syntax")
                || line.starts_with("package")
                || line.starts_with("import")
            {
                doc.clear();
                http = None;
            } else if let Some(name) = block_name(line, "service ") {
                c.services.push(Service {
                    name,
                    doc: std::mem::take(&mut doc),
                    rpcs: Vec::new(),
                });
                depth += 1;
            } else if let Some(rest) = line.trim_end_matches(';').trim().strip_prefix("rpc ") {
                let (head, rest) = rest.split_once('(').context("rpc (")?;
                let (input, tail) = rest.split_once(')').context("rpc )")?;
                let ret = tail.split_once("returns").context("returns")?.1.trim();
                let out = ret.trim_start_matches('(').trim_end_matches(')').trim();
                let (streaming, output) = out
                    .strip_prefix("stream ")
                    .map_or((false, out), |s| (true, s.trim()));
                let svc = c.services.last_mut().context("rpc outside service")?;
                let name = head.trim().to_owned();
                let (method, path) = http
                    .take()
                    .with_context(|| format!("rpc {}.{name} missing hya.http", svc.name))?;
                for bound in expand(&method) {
                    if let Some(prev) =
                        seen.insert((bound.into(), path.clone()), format!("{}.{name}", svc.name))
                    {
                        bail!(
                            "duplicate HTTP mapping {bound} {path}: {prev} and {}.{name}",
                            svc.name
                        );
                    }
                }
                svc.rpcs.push(Rpc {
                    name,
                    doc: std::mem::take(&mut doc),
                    method,
                    path,
                    input: input.trim().into(),
                    output: output.into(),
                    streaming,
                });
            } else if let Some(name) = block_name(line.trim_end_matches('}'), "message ") {
                c.messages.push(Named {
                    name,
                    doc: std::mem::take(&mut doc),
                    items: Vec::new(),
                });
                if !line.ends_with('}') {
                    stack.push((depth, Scope::Msg(c.messages.len() - 1)));
                    depth += 1;
                }
            } else if let Some(name) = block_name(line, "enum ") {
                c.enums.push(Named {
                    name,
                    doc: std::mem::take(&mut doc),
                    items: Vec::new(),
                });
                stack.push((depth, Scope::Enum(c.enums.len() - 1)));
                depth += 1;
            } else if let Some(name) = block_name(line, "oneof ") {
                stack.push((depth, Scope::Oneof(name)));
                depth += 1;
            } else if line == "}" || line == "};" {
                depth = depth.saturating_sub(1);
                while stack.last().is_some_and(|(d, _)| *d == depth) {
                    stack.pop();
                }
                doc.clear();
            } else if let Some((left, num)) = line.trim_end_matches(';').trim().rsplit_once('=')
                && let num = num.trim()
                && !num.is_empty()
                && num.chars().all(|ch| ch.is_ascii_digit())
            {
                let oneof = stack.iter().rev().find_map(|(_, s)| match s {
                    Scope::Oneof(n) => Some(n.clone()),
                    _ => None,
                });
                let owner = stack.iter().rev().find_map(|(_, s)| match s {
                    Scope::Msg(i) => Some(Ok(*i)),
                    Scope::Enum(i) => Some(Err(*i)),
                    Scope::Oneof(_) => None,
                });
                match owner {
                    Some(Ok(i)) => {
                        let lt = left.trim();
                        let (label, body) = ["optional ", "repeated "]
                            .into_iter()
                            .find_map(|p| lt.strip_prefix(p).map(|r| (p.trim(), r.trim())))
                            .unwrap_or(("", lt));
                        if let Some((kind, name)) = body.rsplit_once(' ')
                            && let name = name.trim()
                            && name.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
                        {
                            c.messages[i].items.push(Field {
                                name: name.into(),
                                number: num.into(),
                                kind: kind.trim().into(),
                                label: label.into(),
                                oneof,
                                doc: std::mem::take(&mut doc),
                            });
                        }
                    }
                    Some(Err(i))
                        if left.trim().starts_with(|ch: char| ch.is_ascii_alphabetic()) =>
                    {
                        c.enums[i].items.push((
                            left.trim().into(),
                            num.into(),
                            std::mem::take(&mut doc),
                        ));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(c)
}

pub fn grpc_routes(c: &Contract) -> Result<String> {
    let mut out = String::from(
        "// @generated by xtask gen-api; do not edit.\n\
         // gRPC path, HTTP method, HTTP path, request, and response of each\n\
         // unary rpc the gRPC binding answers through its HTTP route.\nroutes! {\n",
    );
    for s in &c.services {
        for r in s
            .rpcs
            .iter()
            .filter(|r| !DIRECT_RPCS.contains(&r.name.as_str()))
        {
            ensure!(
                !r.streaming && r.method != "ANY",
                "{} needs a direct gRPC implementation",
                r.name
            );
            let (mut http, mut rest) = (String::new(), r.path.as_str());
            while let Some(st) = rest.find('{') {
                let end = rest[st..].find('}').context("unclosed route parameter")? + st;
                write!(
                    http,
                    "{}{{{}}}",
                    &rest[..st],
                    heck::AsLowerCamelCase(&rest[st + 1..end])
                )?;
                rest = &rest[end + 1..];
            }
            http.push_str(rest);
            writeln!(
                out,
                "    \"/hya.v2.{}/{}\" {} {http:?} {} {};",
                s.name, r.name, r.method, r.input, r.output
            )?;
        }
    }
    out.push_str("}\n");
    Ok(out)
}
