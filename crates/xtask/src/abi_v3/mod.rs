//! Offline compatibility gate for the published v3 wire and C contracts.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::mem::{align_of, offset_of, size_of};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use hya_native_v3_wire::ffi::*;
use prost::Message;
use prost_types::{DescriptorProto, FileDescriptorSet};
use regex::Regex;

use crate::gen_native::{self, END, HEADER, START};
use crate::native_policy::Policy;

const BASELINE: &[u8] = include_bytes!("baseline.pb");
const C_SIGNATURE: &str = include_str!("signature.h");

pub fn run(args: Vec<String>) -> Result<()> {
    ensure!(args.is_empty(), "usage: cargo run -p xtask -- check-abi-v3");
    let (ifaces, methods) = check(&crate::workspace::root(), BASELINE)?;
    println!(
        "Native ABI v3 compatibility OK ({ifaces} live interfaces, {methods} live methods; descriptor, lifecycle ledger and C ABI)"
    );
    Ok(())
}

fn check(root: &Path, baseline: &[u8]) -> Result<(usize, usize)> {
    let staging = tempfile::tempdir()?;
    let bytes = gen_native::compile_descriptor(root, staging.path())?;
    check_with_descriptor(root, baseline, &bytes, true)
}

fn check_with_descriptor(
    root: &Path,
    baseline: &[u8],
    bytes: &[u8],
    run_c_layout: bool,
) -> Result<(usize, usize)> {
    let (live, policy) = (gen_native::interfaces(bytes)?, Policy::load(root)?);
    gen_native::check_compat(baseline, bytes, &live, &policy)?;
    policy.check_live(&live)?;
    let desc = FileDescriptorSet::decode(bytes)?;
    let mut msgs = BTreeMap::new();
    for f in &desc.file {
        collect_messages(f.package(), &f.message_type, &mut msgs);
    }
    for (name, tags) in policy.reserved_fields() {
        let msg = msgs
            .get(name)
            .with_context(|| format!("missing message {name} for reserved field ledger"))?;
        for &tag in tags {
            let ok = tag > 0
                && msg
                    .reserved_range
                    .iter()
                    .any(|r| r.start() <= tag && tag < r.end());
            ensure!(ok, "field tag {tag} in {name} must remain reserved");
        }
    }
    let (_, exp_disp) = gen_native::dispatch_sources(&live)?;
    let hdr = root.join(HEADER);
    check_header(
        &fs::read_to_string(&hdr).context("read Native ABI v3 C header")?,
        &exp_disp,
    )?;
    if run_c_layout {
        check_c_layout(
            hdr.parent().context("C header has no include dir")?,
            "cc",
            "c",
            "c11",
        )?;
    }
    Ok((
        live.len(),
        live.values().map(|(_, s)| s.methods.len()).sum(),
    ))
}

fn collect_messages<'a>(
    scope: &str,
    entries: &'a [DescriptorProto],
    out: &mut BTreeMap<String, &'a DescriptorProto>,
) {
    for m in entries {
        let name = format!("{scope}.{}", m.name());
        collect_messages(&name, &m.nested_type, out);
        out.insert(name, m);
    }
}

fn check_header(header: &str, expected_dispatch: &str) -> Result<()> {
    let (prefix, rest) = header
        .split_once(START)
        .context("missing dispatch start marker")?;
    let (dispatch, suffix) = rest
        .split_once(END)
        .context("missing dispatch end marker")?;
    ensure!(
        dispatch == expected_dispatch,
        "C dispatch IDs differ from protobuf assignments; run gen-native"
    );
    let (comments, tokens) = (
        Regex::new(r"(?s)/\*.*?\*/|//[^\n]*")?,
        Regex::new(r"[A-Za-z_0-9]+|[^\s]")?,
    );
    let norm = |src: &str| {
        let mut sig = Vec::new();
        for l in comments.replace_all(&src.replace("\\\n", ""), " ").lines() {
            sig.extend(tokens.find_iter(l).map(|t| t.as_str().to_owned()));
            if l.trim_start().starts_with('#') {
                sig.push("\n".into());
            }
        }
        sig
    };
    let (actual, expected) = (norm(&format!("{prefix}{suffix}")), norm(C_SIGNATURE));
    if actual != expected {
        let i = actual
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(expected.len()));
        let slice = |v: &[String]| {
            v.iter()
                .skip(i.saturating_sub(5))
                .take(12)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        };
        bail!(
            "changed C ABI signature near token {i}: expected `{}`, found `{}`",
            slice(&expected),
            slice(&actual)
        );
    }
    Ok(())
}

fn check_c_layout(include_dir: &Path, compiler: &str, lang: &str, std: &str) -> Result<()> {
    let mut src = String::from(
        "#include \"hya_bundle.h\"\n#ifdef __cplusplus\n#define ASSERT(e) static_assert((e), #e)\n#define ALIGN(t) alignof(t)\n#else\n#define ASSERT(e) _Static_assert((e), #e)\n#define ALIGN(t) _Alignof(t)\n#endif\n",
    );
    macro_rules! layout { ($($rust:ty => $c:ident { $($f:ident),+ };)*) => { $(
        writeln!(src, "ASSERT(sizeof({}) == {}); ASSERT(ALIGN({}) == {});", stringify!($c), size_of::<$rust>(), stringify!($c), align_of::<$rust>())?;
        $(writeln!(src, "ASSERT(offsetof({}, {}) == {});", stringify!($c), stringify!($f), offset_of!($rust, $f))?;)+
    )* }; }
    layout! {
        Bytes => hya_v3_bytes_t { ptr, len };
        Attachment => hya_v3_attachment_t { kind, bytes, slab_id, media };
        Attachments => hya_v3_attachments_t { ptr, len };
        Status => hya_v3_status_t { code, message, detail };
        CallHeader => hya_v3_call_header_t { struct_size, call_id, interface_id, method_id, encoding, deadline_mono_ns, budget_ns, context_token, request, attachments };
        ConduitDesc => hya_v3_conduit_desc_t { struct_size, direction, delivery_class, encoding, session_byte_cap, message_type, filter };
        ConduitGrant => hya_v3_conduit_grant_t { id, conduit_cap, max_record_bytes };
        ConduitRecord => hya_v3_conduit_record_t { kind, seq, conflation_key, payload, dropped, attachments };
        ConduitBatch => hya_v3_conduit_batch_t { ptr, len };
        ConduitPushResult => hya_v3_conduit_push_result_t { accepted, dropped, conflated, credit_bytes };
        ConduitCloseResult => hya_v3_conduit_close_result_t { undelivered_lossless };
        ConduitConfig => hya_v3_conduit_config_t { struct_size, direction, delivery_class, record_kind, session_byte_cap, global_byte_cap, session_record_cap, global_record_cap };
        ConduitRecordHeader => hya_v3_conduit_record_header_t { header_size, kind, flags, session_id, stream_id, conflation_key, seq, slab_id, slab_offset, payload_len };
        ConduitPushBatchResult => hya_v3_conduit_push_batch_result_t { consumed, dropped, conflated };
        ConduitRead => hya_v3_conduit_read_t { header, payload };
        HostTable => hya_v3_host_table_t { abi_major, struct_size, ctx, call, cancel, alloc_batch_buf, release_batch_buf, conduit_open, conduit_push, conduit_drain, conduit_close, log, grant, release_handles, release_batch_bufs, invoke, cancel_call, conduit_open_batch, conduit_push_batch, conduit_drain_batch };
        BundleTable => hya_v3_bundle_table_t { abi_major, struct_size, ctx, bootstrap_encoding, call, cancel, conduit_notify, grant, release_handles, finish, invoke, cancel_call, binary_driver, json_driver };
    }
    for (n, v) in [
        ("HOST_TABLE_V3_0_SIZE", HOST_TABLE_V3_0_SIZE),
        ("BUNDLE_TABLE_V3_0_SIZE", BUNDLE_TABLE_V3_0_SIZE),
        ("CALL_HEADER_V3_0_SIZE", CALL_HEADER_V3_0_SIZE),
        ("BINARY_BEGIN", BINARY_BEGIN as usize),
        ("BINARY_FINISH", BINARY_FINISH as usize),
        ("BINARY_MAX_ROUTE", BINARY_MAX_ROUTE),
        ("BINARY_MAX_PAYLOAD", BINARY_MAX_PAYLOAD),
        ("BUS_MAX_PAYLOAD", BUS_MAX_PAYLOAD),
        ("JSON_BEGIN", JSON_BEGIN as usize),
        ("JSON_FINISH", JSON_FINISH as usize),
        ("JSON_MISSING", JSON_MISSING as usize),
        ("JSON_TEXT", JSON_TEXT as usize),
        ("JSON_TRUE", JSON_TRUE as usize),
        ("JSON_FALSE", JSON_FALSE as usize),
        ("JSON_OTHER", JSON_OTHER as usize),
        ("JSON_MAX_STDOUT", JSON_MAX_STDOUT),
    ] {
        writeln!(src, "ASSERT(HYA_V3_{n} == {v});")?;
    }
    let std_flag = format!("-std={std}");
    let args = [
        "-x",
        lang,
        &std_flag,
        "-Wall",
        "-Wextra",
        "-Werror",
        "-pedantic",
        "-fsyntax-only",
        "-I",
    ];
    let mut child = Command::new(compiler)
        .args(args)
        .arg(include_dir)
        .arg("-")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(&mut child.stdin.take().context("stdin")?, src.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "{compiler}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn cxx_matches_rust_layout() -> Result<()> {
    let dir = crate::workspace::root().join(HEADER);
    check_c_layout(
        dir.parent().context("C include dir")?,
        "c++",
        "c++",
        "c++17",
    )
}

#[cfg(test)]
mod tests;
