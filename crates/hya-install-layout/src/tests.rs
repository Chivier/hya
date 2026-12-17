use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use crate::gc::gc_releases;
use crate::leases::{acquire_release_leases, has_other_active_release_leases};
use crate::manifest::{ReleaseManifest, read_release_manifest};
use crate::migration::{atomic_symlink_swap, migrate_legacy_prefix_if_needed};
use crate::paths::{
    COMPLETE_MARKER, LEASE_FILE, RELEASE_MANIFEST_FILE, STAGING_PREFIX, active_release_for_exe,
    active_release_root_in_prefix, current_link, previous_link, release_root_for_exe, releases_dir,
    resolve_install_prefix, runtimes_dir,
};

fn create_fake_release(prefix: &Path, id: &str, complete: bool) -> PathBuf {
    let rel = releases_dir(prefix).join(id);
    fs::create_dir_all(rel.join("bin")).unwrap();
    fs::create_dir_all(rel.join("lib/hya/bin")).unwrap();
    fs::create_dir_all(rel.join("lib/hya/tui/node_modules/@opentui")).unwrap();
    fs::write(rel.join("bin/hya"), "#!/bin/sh\necho hya 0.65.0\n").unwrap();
    fs::set_permissions(rel.join("bin/hya"), fs::Permissions::from_mode(0o755)).unwrap();
    File::create(rel.join(LEASE_FILE)).unwrap();
    if complete {
        fs::write(rel.join(COMPLETE_MARKER), "ok\n").unwrap();
    }
    rel
}

#[test]
fn resolve_install_prefix_supports_immutable_and_legacy_paths() {
    let p = Path::new("/opt/hya-prefix");
    assert_eq!(resolve_install_prefix(&p.join("bin/hya")).unwrap(), p);
    assert_eq!(
        resolve_install_prefix(&p.join("lib/hya/releases/0.65.0-abcd1234/bin/hya")).unwrap(),
        p
    );
    assert_eq!(
        resolve_install_prefix(&p.join("lib/hya/current/bin/hya")).unwrap(),
        p
    );
    assert_eq!(
        resolve_install_prefix(&p.join("lib/hya/previous/bin/hya")).unwrap(),
        p
    );
    assert!(resolve_install_prefix(&p.join("lib/hya/v")).is_err());
    assert!(resolve_install_prefix(Path::new("/tmp/target/debug/hya")).is_err());

    assert_eq!(
        release_root_for_exe(&p.join("lib/hya/releases/0.65.0-abcd1234/bin/hya")),
        Some(p.join("lib/hya/releases/0.65.0-abcd1234"))
    );
    assert_eq!(release_root_for_exe(&p.join("bin/hya")), None);
}

#[test]
fn flat_binary_ignores_stale_current_link() {
    let tmp = tempfile::tempdir().unwrap();
    let prefix = tmp.path().canonicalize().unwrap();
    let old = create_fake_release(&prefix, "old", true);
    let new = create_fake_release(&prefix, "new", true);
    let link = current_link(&prefix);
    symlink("releases/new", &link).unwrap();
    let bin = prefix.join("bin/hya");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    symlink("../lib/hya/current/bin/hya", &bin).unwrap();

    // An immutable binary continues to track the active release after a switch.
    let expected = Some((link, new));
    assert_eq!(active_release_for_exe(&old.join("bin/hya")), expected);
    assert_eq!(active_release_for_exe(&bin), expected);

    // A source install replaces only bin/hya. The old release still exists.
    fs::remove_file(&bin).unwrap();
    fs::write(&bin, b"source build").unwrap();
    assert_eq!(active_release_for_exe(&bin), None);
    assert!(active_release_root_in_prefix(&prefix).is_some());
}

#[test]
fn release_manifest_roundtrip_and_serde_defaults() {
    let minimal = r#"{"version":"0.65.0"}"#;
    let parsed: ReleaseManifest = serde_json::from_str(minimal).unwrap();
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.version, "0.65.0");
    assert!(parsed.frontend.tui_build_id.is_empty());
    assert!(parsed.handoff.capabilities.is_empty());

    let full = serde_json::json!({
        "schema_version": 1,
        "version": "0.65.0",
        "tag": "v0.65.0",
        "published_at": "2026-12-15T00:00:00Z",
        "minimum_backend_version": "0.56.0",
        "abi": { "major": 3, "version": "3.0.0", "revisions": { "host": 2, "tool": 1 } },
        "handoff": {
            "min_protocol_version": 1,
            "max_protocol_version": 2,
            "event_codec_version": 2,
            "capabilities": ["update_freeze", "tui_web_build_id"]
        },
        "store_schema": {
            "version": 9,
            "min_online_handoff_from_version": 8,
            "migration_class": "online_additive"
        },
        "frontend": {
            "tui_build_id": "0.65.0-9c4f2a10e8b1",
            "tui_web_build_id": "0.65.0-31d7ab02f540",
            "tui_sdk_version": "2.1.0"
        },
        "bundles": {
            "default_profile": "default",
            "recommended_registry": "https://bundles.hya.ed-aisys.com",
            "min_official_versions": { "hya/basic-tui-components": "0.65.0" }
        },
        "future_unknown_field": true
    });
    let manifest: ReleaseManifest = serde_json::from_value(full).unwrap();
    assert_eq!(manifest.frontend.tui_build_id, "0.65.0-9c4f2a10e8b1");
    assert_eq!(manifest.frontend.tui_web_build_id, "0.65.0-31d7ab02f540");
    assert_eq!(manifest.store_schema.version, 9);
    assert_eq!(
        manifest
            .bundles
            .min_official_versions
            .get("hya/basic-tui-components")
            .map(String::as_str),
        Some("0.65.0")
    );

    let dir = tempfile::tempdir().unwrap();
    assert!(read_release_manifest(dir.path()).unwrap().is_none());
    fs::write(
        dir.path().join(RELEASE_MANIFEST_FILE),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let reloaded = read_release_manifest(dir.path()).unwrap().unwrap();
    assert_eq!(reloaded, manifest);
}

#[test]
fn atomic_symlink_swap_replaces_existing_symlink_and_file() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("current");

    atomic_symlink_swap(&link, Path::new("releases/0.64.0")).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("releases/0.64.0"));

    atomic_symlink_swap(&link, Path::new("releases/0.65.0")).unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("releases/0.65.0"));

    let file_link = dir.path().join("bin/hya");
    fs::create_dir_all(file_link.parent().unwrap()).unwrap();
    fs::write(&file_link, "old").unwrap();
    atomic_symlink_swap(&file_link, Path::new("../lib/hya/current/bin/hya")).unwrap();
    assert_eq!(
        fs::read_link(&file_link).unwrap(),
        Path::new("../lib/hya/current/bin/hya")
    );
}

#[test]
fn leases_block_gc_and_release_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().canonicalize().unwrap();

    let bun_old = runtimes_dir(&prefix).join("bun/1.4.1-old");
    let bun_cur = runtimes_dir(&prefix).join("bun/1.4.2-cur");
    let ot_old = runtimes_dir(&prefix).join("opentui/0.5.11-old");
    for rt in [&bun_old, &bun_cur, &ot_old] {
        fs::create_dir_all(rt.join("bin")).unwrap();
        File::create(rt.join(LEASE_FILE)).unwrap();
    }
    fs::write(bun_old.join("bin/bun"), "old").unwrap();
    fs::write(bun_cur.join("bin/bun"), "cur").unwrap();
    fs::write(ot_old.join("libopentui.so"), "old").unwrap();

    let r_old_leased = create_fake_release(&prefix, "0.62.0-leased", true);
    symlink(
        "../../../../../runtimes/bun/1.4.1-old/bin/bun",
        r_old_leased.join("lib/hya/bin/bun"),
    )
    .unwrap();
    symlink(
        "../../../../../../../runtimes/opentui/0.5.11-old",
        r_old_leased.join("lib/hya/tui/node_modules/@opentui/core-linux-x64"),
    )
    .unwrap();

    let r_old_dead = create_fake_release(&prefix, "0.61.0-dead", true);
    let r_prev = create_fake_release(&prefix, "0.63.0-prev", true);
    let r_cur = create_fake_release(&prefix, "0.64.0-cur", true);
    symlink(
        "../../../../../runtimes/bun/1.4.2-cur/bin/bun",
        r_cur.join("lib/hya/bin/bun"),
    )
    .unwrap();
    let r_incomplete = create_fake_release(&prefix, "0.65.0-incomplete", false);
    let r_orphan_stage = releases_dir(&prefix).join(format!("{STAGING_PREFIX}99999999"));
    fs::create_dir_all(&r_orphan_stage).unwrap();

    atomic_symlink_swap(&current_link(&prefix), Path::new("releases/0.64.0-cur")).unwrap();
    atomic_symlink_swap(&previous_link(&prefix), Path::new("releases/0.63.0-prev")).unwrap();

    // Acquire leases on r_old_leased (release + bun_old + ot_old).
    let leases = acquire_release_leases(&r_old_leased);
    assert_eq!(leases.len(), 3);
    assert!(has_other_active_release_leases(&prefix));

    let report1 = gc_releases(&prefix).unwrap();
    assert!(report1.removed_releases.contains(&"0.61.0-dead".to_owned()));
    assert!(
        report1
            .removed_releases
            .contains(&"0.65.0-incomplete".to_owned())
    );
    assert!(
        report1
            .removed_releases
            .contains(&format!("{STAGING_PREFIX}99999999"))
    );
    assert_eq!(
        report1.skipped_leased_releases,
        vec!["0.62.0-leased".to_owned()]
    );
    assert!(r_old_leased.exists());
    assert!(!r_old_dead.exists());
    assert!(!r_incomplete.exists());
    assert!(!r_orphan_stage.exists());
    assert!(r_prev.exists());
    assert!(r_cur.exists());
    assert!(bun_old.exists());
    assert!(ot_old.exists());
    assert!(bun_cur.exists());

    // Drop leases -> GC now reclaims r_old_leased and its unreferenced runtimes.
    drop(leases);
    assert!(!has_other_active_release_leases(&prefix));

    let report2 = gc_releases(&prefix).unwrap();
    assert_eq!(report2.removed_releases, vec!["0.62.0-leased".to_owned()]);
    assert_eq!(
        report2.removed_runtimes,
        vec!["bun/1.4.1-old".to_owned(), "opentui/0.5.11-old".to_owned()]
    );
    assert!(!r_old_leased.exists());
    assert!(!bun_old.exists());
    assert!(!ot_old.exists());
    assert!(bun_cur.exists());
    assert!(r_prev.exists());
    assert!(r_cur.exists());
}

#[test]
fn migrate_legacy_prefix_preserves_inodes_and_creates_immutable_layout() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().canonicalize().unwrap();
    fs::create_dir_all(prefix.join("bin")).unwrap();
    fs::create_dir_all(prefix.join("lib/hya/tui")).unwrap();
    fs::create_dir_all(prefix.join("lib/hya/bun-adapter/src")).unwrap();
    fs::write(prefix.join("bin/hya"), "#!/bin/sh\necho hya 0.63.1\n").unwrap();
    fs::set_permissions(prefix.join("bin/hya"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        prefix.join("lib/hya/tui/frontend-version.ts"),
        "export const frontendVersion = \"0.63.1\"\n",
    )
    .unwrap();
    fs::write(prefix.join("lib/hya/bun-adapter/src/main.ts"), "adapter\n").unwrap();

    let migrated = migrate_legacy_prefix_if_needed(&prefix).unwrap().unwrap();
    assert_eq!(migrated, releases_dir(&prefix).join("0.63.1-legacy"));
    assert!(migrated.join(COMPLETE_MARKER).is_file());
    assert!(migrated.join(LEASE_FILE).is_file());
    assert!(migrated.join("bin/hya").is_file());
    assert!(migrated.join("lib/hya/bun-adapter/src/main.ts").is_file());
    assert_eq!(
        fs::read_link(current_link(&prefix)).unwrap(),
        Path::new("releases/0.63.1-legacy")
    );
    assert_eq!(
        fs::read_link(prefix.join("bin/hya")).unwrap(),
        Path::new("../lib/hya/current/bin/hya")
    );
    assert_eq!(
        active_release_root_in_prefix(&prefix),
        Some(migrated.canonicalize().unwrap())
    );

    // Second call is a no-op.
    assert!(migrate_legacy_prefix_if_needed(&prefix).unwrap().is_none());
}
