//! Generate the in-process Native ABI v3 contract and check wire compatibility.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use prost::Message;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FileDescriptorSet, field_descriptor_proto::Label,
};

use crate::native_policy::Policy;

use dispatch_gen::{PACKAGE, Service, assign};
pub(crate) use dispatch_gen::{dispatch_sources, interfaces};
use hya_proto_build::dispatch as dispatch_gen;

const SOURCE: &str = "proto/hya/native/v3";
const GENERATED: &str = "crates/hya-native-v3-wire/src/gen";
pub(crate) const HEADER: &str = "crates/hya-native-v3-wire/include/hya_bundle.h";
const EMBEDDED: &str = "descriptor.bin";
const LOCK: &str = "proto/hya/native/v3/descriptor.lock";
pub(crate) const START: &str = "/* BEGIN GENERATED DISPATCH IDS */\n";
pub(crate) const END: &str = "/* END GENERATED DISPATCH IDS */";

pub fn run(args: Vec<String>) -> Result<()> {
    ensure!(args.is_empty(), "usage: cargo run -p xtask -- gen-native");
    generate(&crate::workspace::root(), false, None)
}
pub fn run_check(args: Vec<String>) -> Result<()> {
    check(&crate::workspace::root(), &args)
}

fn check(root: &Path, args: &[String]) -> Result<()> {
    let baseline = match args {
        [] => git_baseline(root, "HEAD")?,
        [f, src] if f == "--baseline" => Some(if Path::new(src).try_exists()? {
            fs::read(src)?
        } else {
            git_baseline(root, src)?.with_context(|| format!("{src} has no {LOCK}"))?
        }),
        _ => bail!("usage: cargo run -p xtask -- check-native [--baseline <file-or-git-ref>]"),
    };
    generate(root, true, baseline.as_deref())
}

fn git_baseline(root: &Path, r: &str) -> Result<Option<Vec<u8>>> {
    let git = |a: &[&str]| {
        crate::workspace::run_cmd(Command::new("git").current_dir(root).args(a), "git")
    };
    let rev = format!("{r}^{{commit}}");
    let c = git(&["rev-parse", "--verify", "--end-of-options", &rev])?;
    let c = std::str::from_utf8(&c)?.trim();
    if git(&["ls-tree", c, "--", LOCK])?.is_empty() {
        return Ok(None);
    }
    Ok(Some(git(&["show", &format!("{c}:{LOCK}")])?))
}

fn generate(root: &Path, check: bool, baseline: Option<&[u8]>) -> Result<()> {
    let staging = tempfile::tempdir()?;
    let bytes = compile_descriptor(root, staging.path())?;
    let (ifaces, lock, policy) = (interfaces(&bytes)?, root.join(LOCK), Policy::load(root)?);
    if let Some(prior) = baseline {
        check_compat(prior, &bytes, &ifaces, &policy)
            .context("native descriptor differs incompatibly from baseline")?;
    }
    check_compat(
        &fs::read(&lock).context("read native descriptor lock")?,
        &bytes,
        &ifaces,
        &policy,
    )?;
    let dest = root.join(GENERATED);
    if check {
        output_file(&dest.join(EMBEDDED), &bytes, true)?;
    }

    let (_, c) = dispatch_sources(&ifaces)?;
    let header = root.join(HEADER);
    let orig = fs::read_to_string(&header)?;
    let (prefix, rest) = orig
        .split_once(START)
        .context("missing dispatch start marker")?;
    let (_, suffix) = rest
        .split_once(END)
        .context("missing dispatch end marker")?;
    let header_src = format!("{prefix}{START}{c}{END}{suffix}");

    if !check {
        fs::create_dir_all(&dest)?;
    }
    output_file(&header, header_src.as_bytes(), check)?;
    if !check {
        output_file(&dest.join(EMBEDDED), &bytes, false)?;
    }
    output_file(&lock, &bytes, check)?;
    let methods: usize = ifaces.values().map(|(_, s)| s.methods.len()).sum();
    let tag = if check { "check-native" } else { "gen-native" };
    println!("{tag}: {} interfaces, {methods} methods", ifaces.len());
    Ok(())
}

pub(crate) fn compile_descriptor(root: &Path, staging: &Path) -> Result<Vec<u8>> {
    let descriptor = staging.join(EMBEDDED);
    hya_proto_build::codegen::compile(root, SOURCE, &descriptor, true)?;
    Ok(fs::read(descriptor)?)
}

#[cfg(test)]
fn paths_with_ext(dir: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    crate::workspace::files_with_ext(dir, ext)
}

fn output_file(path: &Path, content: &[u8], check: bool) -> Result<()> {
    if path.try_exists()? && fs::read(path)? == content {
        return Ok(());
    }
    ensure!(
        !check,
        "{} is stale or missing; run cargo run -p xtask -- gen-native",
        path.display()
    );
    Ok(fs::write(path, content)?)
}

fn subset<T: PartialEq>(a: &[T], b: &[T]) -> bool {
    a.iter().all(|x| b.contains(x))
}

pub(crate) fn check_compat(
    old: &[u8],
    new: &[u8],
    proposed: &BTreeMap<u32, (String, Service)>,
    policy: &Policy,
) -> Result<()> {
    for (id, (pkg, before)) in interfaces(old)? {
        let label = format!("{pkg}.{}", before.name);
        let Some((new_pkg, after)) = proposed.get(&id) else {
            ensure!(
                policy.retired_interface(id, &label),
                "removed interface {label} (ID {id})"
            );
            continue;
        };
        ensure!(
            pkg == *new_pkg && before.name == after.name,
            "reassigned interface ID {id} ({label})"
        );
        let old_rev = assign(&before.options, "locked interface assignment")?.revision();
        let new_rev = assign(&after.options, "proposed interface assignment")?.revision();
        ensure!(new_rev >= old_rev, "{label} revision decreased");
        for prev in &before.methods {
            let a = assign(&prev.options, "locked method assignment")?;
            let cur = after
                .methods
                .iter()
                .find(|m| m.options.as_ref().is_some_and(|o| o.id == a.id));
            let ok = cur == Some(prev)
                || (cur.is_none() && policy.retired_method(id, &label, a.id, &prev.name));
            ensure!(
                ok,
                "changed or removed {label}.{} (method ID {})",
                prev.name,
                a.id
            );
        }
        let old_max = before
            .methods
            .last()
            .and_then(|m| m.options.as_ref())
            .map_or(0, |o| o.id);
        for added in after
            .methods
            .iter()
            .filter(|m| !before.methods.iter().any(|o| o.name == m.name))
        {
            let opt = assign(&added.options, "new method assignment")?;
            ensure!(
                opt.id > old_max,
                "{label}.{} must append its method ID",
                added.name
            );
            ensure!(
                opt.revision() > old_rev,
                "{label}.{} must be introduced in a new revision",
                added.name
            );
        }
    }
    let (old, new) = (
        FileDescriptorSet::decode(old)?,
        FileDescriptorSet::decode(new)?,
    );
    for before in old.file.iter().filter(|f| f.package().starts_with(PACKAGE)) {
        let after = new
            .file
            .iter()
            .find(|f| f.name() == before.name())
            .with_context(|| format!("removed native schema {}", before.name()))?;
        let same = before.package == after.package
            && before.syntax == after.syntax
            && before.extension == after.extension;
        ensure!(
            same,
            "changed package, syntax or option assignments in {}",
            before.name()
        );
        check_messages(&before.message_type, &after.message_type, before.package())?;
        check_enums(&before.enum_type, &after.enum_type, before.package())?;
    }
    Ok(())
}

fn check_messages(old: &[DescriptorProto], new: &[DescriptorProto], scope: &str) -> Result<()> {
    fn oneof_name(m: &DescriptorProto, i: Option<i32>) -> Option<&Option<String>> {
        i.and_then(|i| m.oneof_decl.get(i as usize))
            .map(|d| &d.name)
    }
    for before in old {
        let name = format!("{scope}.{}", before.name());
        let after = new
            .iter()
            .find(|m| before.name == m.name)
            .with_context(|| format!("removed message {name}"))?;
        let ok = before.options == after.options
            && before.extension == after.extension
            && subset(&before.oneof_decl, &after.oneof_decl)
            && subset(&before.reserved_range, &after.reserved_range)
            && subset(&before.reserved_name, &after.reserved_name);
        ensure!(ok, "changed message layout for {name}");
        for f in &before.field {
            let cur = after.field.iter().find(|e| e.number == f.number);
            let same = cur.is_some_and(|c| {
                let mut n = c.clone();
                n.oneof_index = f.oneof_index;
                n == *f && oneof_name(before, f.oneof_index) == oneof_name(after, c.oneof_index)
            });
            ensure!(
                same,
                "changed or removed field {name}.{} (tag {})",
                f.name(),
                f.number()
            );
        }
        let no_req = after
            .field
            .iter()
            .filter(|f| !before.field.iter().any(|o| o.number == f.number))
            .all(|f| f.label() != Label::Required);
        ensure!(no_req, "added required field to {name}");
        check_messages(&before.nested_type, &after.nested_type, &name)?;
        check_enums(&before.enum_type, &after.enum_type, &name)?;
    }
    Ok(())
}

fn check_enums(
    old: &[EnumDescriptorProto],
    new: &[EnumDescriptorProto],
    scope: &str,
) -> Result<()> {
    for before in old {
        let name = format!("{scope}.{}", before.name());
        let after = new
            .iter()
            .find(|i| before.name == i.name)
            .with_context(|| format!("removed enum {name}"))?;
        // Refusal is an additive terminal outcome; keep all other v3 enum
        // assignments frozen and allow only this exact append to FinishReason.
        let added_refusal = name == "hya.native.v3.FinishReason"
            && after
                .value
                .strip_prefix(before.value.as_slice())
                .is_some_and(|added| {
                    matches!(added, [value] if value.name() == "FINISH_REASON_REFUSAL"
                    && value.number() == 6 && value.options.is_none())
                });
        ensure!(
            before.value == after.value || added_refusal,
            "changed enum values for {name}"
        );
        let ok = before.options == after.options
            && subset(&before.reserved_range, &after.reserved_range)
            && subset(&before.reserved_name, &after.reserved_name);
        ensure!(ok, "changed enum assignments for {name}");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let root = crate::workspace::root();
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for p in paths_with_ext(&root.join(SOURCE), "proto")
            .unwrap()
            .into_iter()
            .chain([
                root.join(HEADER),
                root.join(LOCK),
                root.join("versions.toml"),
                root.join(crate::native_policy::LEDGER_PATH),
            ])
        {
            let dst = dir.join(p.strip_prefix(&root).unwrap());
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(p, dst).unwrap();
        }
        temp
    }

    #[test]
    fn version_metadata_matches_abi() {
        let manifest: toml::Value = toml::from_str(
            &fs::read_to_string(
                crate::workspace::root().join("crates/hya-native-v3-wire/Cargo.toml"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["package"]["version"].as_str(), Some("0.0.0"));
        assert_eq!(
            manifest["package"]["metadata"]["hya"]["version-reference"].as_str(),
            Some("abi")
        );
    }

    #[test]
    fn finish_reason_refusal_is_the_only_allowed_enum_append() {
        let t = fixture();
        let d = t.path();
        let contract = d.join(SOURCE).join("contract.proto");
        let current = fs::read_to_string(&contract).unwrap();
        let baseline = current.replace("  FINISH_REASON_REFUSAL = 6;\n", "");
        assert_ne!(current, baseline);
        fs::write(&contract, &baseline).unwrap();
        let old = compile_descriptor(d, d).unwrap();

        fs::write(&contract, &current).unwrap();
        let new = compile_descriptor(d, d).unwrap();
        let policy = Policy::load(d).unwrap();
        check_compat(&old, &new, &interfaces(&new).unwrap(), &policy).unwrap();
        assert!(check_compat(&new, &old, &interfaces(&old).unwrap(), &policy).is_err());

        let other = current.replace("  FINISH_REASON_REFUSAL = 6;", "  FINISH_REASON_OTHER = 6;");
        fs::write(&contract, other).unwrap();
        let changed = compile_descriptor(d, d).unwrap();
        assert!(check_compat(&old, &changed, &interfaces(&changed).unwrap(), &policy).is_err());
    }

    #[test]
    fn compatibility_append_only_staleness_and_baseline() {
        // Append-only method/field accepted, staleness and --baseline regressions rejected.
        // Breaking field/enum/method/interface mutations are covered exhaustively in abi_v3::tests.
        let t = fixture();
        let d = t.path();
        let orig_lock = d.join("orig.lock");
        fs::copy(d.join(LOCK), &orig_lock).unwrap();

        let host = d.join(SOURCE).join("host.proto");
        let orig_host = fs::read_to_string(&host).unwrap();
        let with_m = orig_host
            .replace("  rpc AllowedWorkspaceRoots", "  rpc AddedMethod(Empty) returns (Empty) {\n    option (hya.native.v3.method_id) = 14;\n    option (hya.native.v3.introduced_in) = 2;\n  }\n\n  rpc AllowedWorkspaceRoots")
            .replace("option (hya.native.v3.interface_id) = 1;", "option (hya.native.v3.interface_id) = 1;\n  option (hya.native.v3.interface_revision) = 2;");
        let additive = with_m.replace(
            "  bool exists = 1;",
            "  bool exists = 1;\n  string added = 2;",
        );
        fs::write(&host, &additive).unwrap();
        generate(d, false, None).unwrap();
        generate(d, true, None).unwrap();
        let embedded = fs::read(d.join(GENERATED).join(EMBEDDED)).unwrap();
        let (rust, _) = dispatch_sources(&interfaces(&embedded).unwrap()).unwrap();
        assert!(rust.contains(
            "ADDED_METHOD: added_method(crate::wire::Empty) -> crate::wire::Empty = (14, 2);"
        ));

        // Checking the original (smaller) schema against the updated additive baseline fails.
        let additive_lock = d.join("additive.lock");
        fs::copy(d.join(LOCK), &additive_lock).unwrap();
        fs::write(&host, &orig_host).unwrap();
        fs::copy(&orig_lock, d.join(LOCK)).unwrap();
        generate(d, false, None).unwrap();
        let err = format!(
            "{:#}",
            check(
                d,
                &["--baseline".into(), additive_lock.display().to_string()]
            )
            .unwrap_err()
        );
        assert!(
            err.contains("differs incompatibly from baseline"),
            "unexpected baseline error: {err}"
        );

        fs::write(d.join(GENERATED).join(EMBEDDED), b"stale").unwrap();
        assert!(
            generate(d, true, None)
                .unwrap_err()
                .to_string()
                .contains("descriptor.bin is stale")
        );
    }
}
