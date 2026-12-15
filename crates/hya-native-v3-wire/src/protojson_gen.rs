//! Configure prost and emit the matching ProtoJSON implementations for each package.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{Result, bail};
use heck::{ToSnakeCase, ToUpperCamelCase};
use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorSet};

pub(crate) struct Contract<'a> {
    pub(crate) pkg: &'a str,
    pub(crate) root: &'a str,
    pub(crate) deny: bool,
    pub(crate) btree: bool,
}

pub(crate) fn configure(fds: &FileDescriptorSet, ctx: Contract<'_>) -> Result<prost_build::Config> {
    let dir = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR").ok_or_else(|| anyhow::anyhow!("missing OUT_DIR"))?,
    );
    let mut config = prost_build::Config::new();
    config.out_dir(&dir);
    if ctx.btree {
        config.btree_map(["."]);
    }
    let mut serde_files = BTreeMap::<&str, String>::new();
    let prefix = format!("{}.", ctx.pkg);
    for file in &fds.file {
        let p = file.package();
        if p != ctx.pkg && !p.starts_with(&prefix) {
            continue;
        }
        let buf = serde_files.entry(p).or_default();
        for en in &file.enum_type {
            emit_enum(buf, &camel(en.name()), en)?;
        }
        let pfx = format!(".{p}");
        for msg in &file.message_type {
            visit(&ctx, msg, &pfx, &[], &mut config, buf)?;
        }
    }
    for (pkg, src) in serde_files {
        std::fs::write(dir.join(format!("{pkg}.serde.rs")), src)?;
    }
    Ok(config)
}

fn visit(
    ctx: &Contract<'_>,
    msg: &DescriptorProto,
    parent: &str,
    mods: &[String],
    config: &mut prost_build::Config,
    buf: &mut String,
) -> Result<()> {
    if msg.options.as_ref().is_some_and(|o| o.map_entry()) {
        return Ok(());
    }
    let fqn = format!("{parent}.{}", msg.name());
    let is_oneof =
        |f: &&FieldDescriptorProto| f.oneof_index.is_some() && !f.proto3_optional.unwrap_or(false);
    let oneofs: Vec<i32> = msg
        .field
        .iter()
        .filter(is_oneof)
        .filter_map(|f| f.oneof_index)
        .collect();
    let path = join(mods, &camel(msg.name()));

    if oneofs.is_empty() {
        config.type_attribute(&fqn, "#[derive(serde::Serialize)]");
        for f in &msg.field {
            config.field_attribute(format!("{fqn}.{}", f.name()), field_ser_attr(ctx, msg, f)?);
        }
        writeln!(
            buf,
            "crate::protojson::impl_de_msg!(\n    deny_unknown: {},\n    {path},\n    fields: [",
            ctx.deny
        )?;
        for f in &msg.field {
            let k = de_kind(ctx, msg, f)?;
            writeln!(
                buf,
                "        ({}, {}, {k}),",
                snake(f.name()),
                field_names(f)
            )?;
        }
        writeln!(buf, "    ]\n);")?;
    } else {
        let idx = oneofs[0];
        if oneofs.iter().any(|&i| i != idx) {
            bail!("multiple oneofs in {fqn}");
        }
        let decl = msg
            .oneof_decl
            .get(idx as usize)
            .ok_or_else(|| anyhow::anyhow!("oneof"))?;
        let mut omods = mods.to_vec();
        omods.push(snake(msg.name()));
        writeln!(
            buf,
            "crate::protojson::impl_oneof_msg!(\n    deny_unknown: {},\n    {path},\n    fields: [",
            ctx.deny
        )?;
        for f in msg.field.iter().filter(|f| !is_oneof(f)) {
            let k = oneof_kind(ctx, f, false)?;
            writeln!(
                buf,
                "        ({}, {}, {k}),",
                snake(f.name()),
                field_names(f)
            )?;
        }
        writeln!(
            buf,
            "    ],\n    oneof: {} => {} {{",
            snake(decl.name()),
            join(&omods, &camel(decl.name()))
        )?;
        for f in msg.field.iter().filter(is_oneof) {
            let k = oneof_kind(ctx, f, true)?;
            writeln!(
                buf,
                "        ({}) => {}({k}),",
                field_names(f),
                camel(f.name())
            )?;
        }
        writeln!(buf, "    }}\n);")?;
    }

    let mut nested = mods.to_vec();
    nested.push(snake(msg.name()));
    for en in &msg.enum_type {
        emit_enum(buf, &join(&nested, &camel(en.name())), en)?;
    }
    for m in &msg.nested_type {
        visit(ctx, m, &fqn, &nested, config, buf)?;
    }
    Ok(())
}

fn field_ser_attr(
    ctx: &Contract<'_>,
    msg: &DescriptorProto,
    f: &FieldDescriptorProto,
) -> Result<String> {
    let (jn, t) = (f.json_name(), f.r#type());
    let mut s = format!("rename = {jn:?}");
    let is_opt = f.proto3_optional.unwrap_or(false);
    let is_rep = f.label() == Label::Repeated;
    let map_val = is_rep.then(|| map_value(msg, f)).flatten();

    let (skip, ser): (&str, &str) = if let Some(vf) = map_val {
        let sk = if ctx.btree {
            "::std::collections::BTreeMap::is_empty"
        } else {
            "::std::collections::HashMap::is_empty"
        };
        if is_64(vf.r#type()) {
            (sk, "ser_map_str")
        } else {
            (sk, "")
        }
    } else if is_rep {
        match t {
            _ if is_64(t) => ("Vec::is_empty", "ser_vec_str"),
            Type::Bytes => ("Vec::is_empty", "ser_vec_bytes"),
            Type::Enum => ("Vec::is_empty", "E:ser_vec"),
            _ => ("Vec::is_empty", ""),
        }
    } else if is_opt || t == Type::Message {
        match t {
            _ if is_64(t) => ("Option::is_none", "ser_opt_str"),
            Type::Bytes => ("Option::is_none", "ser_opt_bytes"),
            Type::Enum => ("Option::is_none", "E:ser_opt"),
            _ => ("Option::is_none", ""),
        }
    } else {
        match t {
            Type::String => ("String::is_empty", ""),
            Type::Bool => ("crate::protojson::is_default", ""),
            _ if is_64(t) => ("crate::protojson::is_default", "ser_str"),
            _ if is_32(t) => ("crate::protojson::is_default", ""),
            Type::Float | Type::Double => ("crate::protojson::is_default", ""),
            Type::Bytes => ("Vec::is_empty", "ser_bytes"),
            Type::Enum => ("crate::protojson::is_default", "E:ser"),
            other => bail!("unsupported scalar {other:?}"),
        }
    };
    write!(s, ", skip_serializing_if = {skip:?}")?;
    if let Some(m) = ser.strip_prefix("E:") {
        let e = enum_ty(ctx, f)?;
        write!(
            s,
            ", serialize_with = \"crate::protojson::EnumField::<{e}>::{m}\""
        )?;
    } else if !ser.is_empty() {
        write!(s, ", serialize_with = \"crate::protojson::{ser}\"")?;
    }
    Ok(format!("#[serde({s})]"))
}

fn de_kind(ctx: &Contract<'_>, msg: &DescriptorProto, f: &FieldDescriptorProto) -> Result<String> {
    let t = f.r#type();
    let is_opt = f.proto3_optional.unwrap_or(false);
    let is_rep = f.label() == Label::Repeated;
    if let Some(vf) = is_rep.then(|| map_value(msg, f)).flatten() {
        let vt = vf.r#type();
        return Ok(if is_64(vt) || is_32(vt) || is_float(vt) {
            "map_num".into()
        } else if matches!(vt, Type::String | Type::Bool | Type::Message) {
            "plain".into()
        } else {
            bail!("unsupported map value type {vt:?}");
        });
    }
    if is_rep {
        return Ok(match t {
            _ if is_64(t) || is_32(t) || is_float(t) => "vec_num".into(),
            Type::Bytes => "vec_bytes".into(),
            Type::Enum => format!("vec_enum({})", enum_ty(ctx, f)?),
            _ => "plain".into(),
        });
    }
    if is_opt || t == Type::Message {
        return Ok(match t {
            _ if is_64(t) || is_32(t) || is_float(t) => "opt_num".into(),
            Type::Bytes => "opt_bytes".into(),
            Type::Enum => format!("opt_enum({})", enum_ty(ctx, f)?),
            _ => "opt_plain".into(),
        });
    }
    Ok(match t {
        Type::String | Type::Bool => "plain".into(),
        _ if is_64(t) || is_32(t) || is_float(t) => "num".into(),
        Type::Bytes => "bytes".into(),
        Type::Enum => format!("enum({})", enum_ty(ctx, f)?),
        other => bail!("unsupported scalar {other:?}"),
    })
}

fn oneof_kind(ctx: &Contract<'_>, f: &FieldDescriptorProto, variant: bool) -> Result<String> {
    let opt = !variant && (f.proto3_optional.unwrap_or(false) || f.r#type() == Type::Message);
    Ok(match (variant, opt, f.r#type()) {
        (true, _, Type::Message | Type::String | Type::Bool) => "plain".into(),
        (_, true, Type::Uint64 | Type::Fixed64) => "opt_u64".into(),
        (_, true, Type::Int64 | Type::Sint64 | Type::Sfixed64) => "opt_i64".into(),
        (_, true, t) if is_32(t) || is_float(t) => "opt_num".into(),
        (_, true, Type::Bytes) => "opt_bytes".into(),
        (_, true, Type::Enum) => format!("opt_enum({})", enum_ty(ctx, f)?),
        (_, true, _) => "opt_plain".into(),
        (_, false, Type::String) => "string".into(),
        (_, false, Type::Bool) => "bool".into(),
        (_, false, Type::Uint32 | Type::Fixed32) => "u32".into(),
        (_, false, Type::Int32 | Type::Sint32 | Type::Sfixed32) => "i32".into(),
        (_, false, Type::Uint64 | Type::Fixed64) => "u64".into(),
        (_, false, Type::Int64 | Type::Sint64 | Type::Sfixed64) => "i64".into(),
        (_, false, Type::Bytes) => "bytes".into(),
        (_, false, Type::Enum) => format!("enum({})", enum_ty(ctx, f)?),
        (_, false, o) => bail!("unsupported oneof field {o:?}"),
    })
}

fn map_value<'a>(
    m: &'a DescriptorProto,
    f: &FieldDescriptorProto,
) -> Option<&'a FieldDescriptorProto> {
    if f.r#type() != Type::Message {
        return None;
    }
    let name = f.type_name().rsplit_once(&format!(".{}.", m.name()))?.1;
    m.nested_type
        .iter()
        .find(|n| n.name() == name && n.options.as_ref().is_some_and(|o| o.map_entry()))?
        .field
        .iter()
        .find(|f| f.number() == 2)
}

fn is_64(t: Type) -> bool {
    matches!(
        t,
        Type::Int64 | Type::Uint64 | Type::Sint64 | Type::Fixed64 | Type::Sfixed64
    )
}
fn is_32(t: Type) -> bool {
    matches!(
        t,
        Type::Int32 | Type::Uint32 | Type::Sint32 | Type::Fixed32 | Type::Sfixed32
    )
}
fn is_float(t: Type) -> bool {
    matches!(t, Type::Float | Type::Double)
}

fn enum_ty(ctx: &Contract<'_>, f: &FieldDescriptorProto) -> Result<String> {
    let rest = f
        .type_name()
        .strip_prefix(&format!(".{}.", ctx.pkg))
        .ok_or_else(|| anyhow::anyhow!("external enum {}", f.type_name()))?;
    let mut parts: Vec<_> = rest.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut path = ctx.root.to_owned();
    for p in parts {
        write!(path, "::{}", snake(p))?;
    }
    write!(path, "::{}", camel(last))?;
    Ok(path)
}

fn emit_enum(buf: &mut String, ty: &str, en: &EnumDescriptorProto) -> Result<()> {
    let names: Vec<String> = en.value.iter().map(|v| format!("{:?}", v.name())).collect();
    writeln!(
        buf,
        "crate::protojson::impl_enum!({ty}, [{}]);",
        names.join(", ")
    )?;
    Ok(())
}

fn field_names(f: &FieldDescriptorProto) -> String {
    let (jn, pn) = (f.json_name(), f.name());
    if jn == pn {
        format!("{jn:?}")
    } else {
        format!("{jn:?} | {pn:?}")
    }
}

fn join(mods: &[String], name: &str) -> String {
    if mods.is_empty() {
        name.into()
    } else {
        format!("{}::{name}", mods.join("::"))
    }
}
fn snake(s: &str) -> String {
    sanitize(s.to_snake_case())
}
fn camel(s: &str) -> String {
    sanitize(s.to_upper_camel_case())
}
fn sanitize(s: String) -> String {
    match s.as_str() {
        "as" | "break" | "const" | "continue" | "else" | "enum" | "false" | "fn" | "for" | "if"
        | "impl" | "in" | "let" | "loop" | "match" | "mod" | "move" | "mut" | "pub" | "ref"
        | "return" | "static" | "struct" | "trait" | "true" | "type" | "unsafe" | "use"
        | "where" | "while" | "dyn" | "abstract" | "become" | "box" | "do" | "final" | "macro"
        | "override" | "priv" | "typeof" | "unsized" | "virtual" | "yield" | "async" | "await"
        | "try" => format!("r#{s}"),
        "_" | "super" | "self" | "Self" | "extern" | "crate" => format!("{s}_"),
        x if x.starts_with(|c: char| c.is_ascii_digit()) => format!("_{s}"),
        _ => s,
    }
}
