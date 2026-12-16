//! Offline compatibility gate for the published v3 wire and C contracts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::mem::{align_of, offset_of, size_of};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use hya_native_v3_wire::ffi::*;
use hya_native_v3_wire::lifecycle::{Interface, Ledger, Lifecycle, release_minor};
use prost::Message;
use prost_types::{DescriptorProto, FileDescriptorSet};
use regex::Regex;
use serde::Deserialize;

use crate::gen_native::{self, END, HEADER, START, Service};

pub(crate) const LEDGER_PATH: &str = "crates/hya-native-v3-wire/src/lifecycle.json";
const BASELINE: &[u8] = include_bytes!("baseline.pb");
const C_SIGNATURE: &str = include_str!("signature.h");

pub(crate) struct Policy {
    ledger: Ledger,
}

impl Policy {
    pub(crate) fn load(root: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct Versions {
            version: String,
        }
        let v: Versions = toml::from_str(&fs::read_to_string(root.join("versions.toml"))?)?;
        let ver = semver::Version::parse(&v.version)?;
        ensure!(
            ver.major == 0,
            "expected a 0.x host release for the Native ABI v3 ledger"
        );
        let ledger: Ledger = serde_json::from_str(&fs::read_to_string(root.join(LEDGER_PATH))?)?;
        let (mut ids, mut names) = (BTreeSet::new(), BTreeSet::new());
        for e in &ledger.interfaces {
            ensure!(
                e.id != 0 && ids.insert(e.id) && names.insert(&e.name),
                "duplicate or zero interface in ledger: {} ({})",
                e.name,
                e.id
            );
            ensure!(e.revision > 0, "{} has a zero revision", e.name);
            let intro =
                check_lifecycle(e.lifecycle(), ver.minor).with_context(|| e.name.clone())?;
            let (mut mids, mut mnames) = (BTreeSet::new(), BTreeSet::new());
            for m in &e.methods {
                let name = format!("{}.{}", e.name, m.name);
                ensure!(
                    m.id != 0 && mids.insert(m.id) && mnames.insert(&m.name),
                    "duplicate or zero method in ledger: {name} ({})",
                    m.id
                );
                ensure!(
                    (1..=e.revision).contains(&m.revision),
                    "{name} invalid method revision {}",
                    m.revision
                );
                let mi = check_lifecycle(m.lifecycle(), ver.minor).with_context(|| name.clone())?;
                ensure!(mi >= intro, "{name} predates its interface");
            }
        }
        Ok(Self { ledger })
    }

    fn iface(&self, id: u32, name: &str) -> Option<&Interface> {
        self.ledger
            .interfaces
            .iter()
            .find(|r| r.id == id && r.name == name)
    }
    pub(crate) fn retired_interface(&self, id: u32, name: &str) -> bool {
        self.iface(id, name).is_some_and(|r| r.retired)
    }
    pub(crate) fn retired_method(&self, id: u32, name: &str, mid: u32, mname: &str) -> bool {
        self.iface(id, name).is_some_and(|r| {
            r.methods
                .iter()
                .any(|m| m.id == mid && m.name == mname && m.retired)
        })
    }

    fn check_live(&self, live: &BTreeMap<u32, (String, Service)>) -> Result<()> {
        for (&id, (pkg, svc)) in live {
            let name = format!("{pkg}.{}", svc.name);
            let e = self
                .ledger
                .interfaces
                .iter()
                .find(|r| r.id == id)
                .with_context(|| format!("missing ledger entry for {name} (interface ID {id})"))?;
            ensure!(
                !e.retired,
                "reused retired interface ID {id} ({name}, formerly {})",
                e.name
            );
            ensure!(
                e.name == name,
                "ledger assignment differs for {name} (interface ID {id})"
            );
            let rev = svc
                .options
                .as_ref()
                .context("missing interface assignment")?
                .revision();
            ensure!(e.revision == rev, "{name} ledger revision must be {rev}");
            for m in &svc.methods {
                let opt = m.options.as_ref().context("missing method assignment")?;
                let row = e.methods.iter().find(|r| r.id == opt.id).with_context(|| {
                    format!(
                        "missing ledger entry for {name}.{} (method ID {})",
                        m.name, opt.id
                    )
                })?;
                ensure!(
                    !row.retired,
                    "reused retired method ID {} in {name}",
                    opt.id
                );
                ensure!(
                    row.name == m.name && row.revision == opt.revision(),
                    "ledger assignment differs for {name}.{} (method ID {})",
                    m.name,
                    opt.id
                );
            }
        }
        for e in self.ledger.interfaces.iter().filter(|e| !e.retired) {
            let (_, svc) = live.get(&e.id).with_context(|| {
                format!("ledger interface {} is absent without retirement", e.name)
            })?;
            for row in &e.methods {
                let present = svc
                    .methods
                    .iter()
                    .any(|m| m.options.as_ref().is_some_and(|a| a.id == row.id));
                ensure!(
                    present || row.retired,
                    "ledger method {}.{} is absent without retirement",
                    e.name,
                    row.name
                );
            }
        }
        Ok(())
    }
}

fn check_lifecycle(lc: Lifecycle<'_>, host_minor: u64) -> Result<u64> {
    let parse = |r: &str| {
        release_minor(r)
            .with_context(|| format!("expected canonical host release 0.<minor>.0, got {r}"))
    };
    let intro = parse(lc.introduced_in)?;
    ensure!(
        intro <= host_minor.saturating_add(1),
        "introduced_in is after the next shipping host minor"
    );
    match (lc.deprecated_in, lc.remove_after) {
        (Some(dep), Some(rem)) => {
            let (dep, rem) = (parse(dep)?, parse(rem)?);
            ensure!(
                (intro..=host_minor).contains(&dep),
                "deprecated_in must be between introduced_in and the current host minor"
            );
            ensure!(
                rem.checked_sub(dep).is_some_and(|d| d >= 3),
                "remove_after must be at least three host minor releases after deprecated_in"
            );
            ensure!(
                !lc.retired || host_minor > rem,
                "retirement requires a host release after 0.{rem}.0"
            );
        }
        (None, None) => ensure!(
            !lc.retired,
            "retirement requires deprecated_in and remove_after"
        ),
        _ => bail!("deprecated_in and remove_after must be set together"),
    }
    Ok(intro)
}

pub fn run(args: Vec<String>) -> Result<()> {
    ensure!(args.is_empty(), "usage: cargo run -p xtask -- check-abi-v3");
    let (ifaces, methods) = check(&crate::root(), BASELINE)?;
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
    for (name, tags) in &policy.ledger.reserved_fields {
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
        BundleTable => hya_v3_bundle_table_t { abi_major, struct_size, ctx, bootstrap_encoding, call, cancel, conduit_notify, grant, release_handles, finish, invoke, cancel_call, binary_driver };
    }
    for (n, v) in [
        ("HOST_TABLE_V3_0_SIZE", HOST_TABLE_V3_0_SIZE),
        ("BUNDLE_TABLE_V3_0_SIZE", BUNDLE_TABLE_V3_0_SIZE),
        ("CALL_HEADER_V3_0_SIZE", CALL_HEADER_V3_0_SIZE),
        ("BINARY_BEGIN", BINARY_BEGIN as usize),
        ("BINARY_FINISH", BINARY_FINISH as usize),
        ("BINARY_MAX_ROUTE", BINARY_MAX_ROUTE),
        ("BINARY_MAX_PAYLOAD", BINARY_MAX_PAYLOAD),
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
    let dir = crate::root().join(HEADER);
    check_c_layout(
        dir.parent().context("C include dir")?,
        "c++",
        "c++",
        "c++17",
    )
}

#[cfg(test)]
mod tests;
