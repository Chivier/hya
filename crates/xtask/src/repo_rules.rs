//! Repository rules checked by `cargo test -p xtask repo_rules`.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::OnceLock;

fn read(path: &str) -> String {
    std::fs::read_to_string(crate::workspace::root().join(path)).unwrap()
}
fn toml_file(path: &str) -> toml::Table {
    toml::from_str(&read(path)).unwrap()
}

fn tracked_files() -> &'static [String] {
    static FILES: OnceLock<Vec<String>> = OnceLock::new();
    FILES.get_or_init(|| {
        let root = crate::workspace::root();
        let out = Command::new("git")
            .args(["ls-files", "--cached", "--others", "--exclude-standard"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "git ls-files failed");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|f| root.join(f).is_file())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    })
}

fn get<'a>(table: &'a toml::Table, dotted: &str) -> Option<&'a toml::Value> {
    let mut parts = dotted.split('.');
    let mut val = table.get(parts.next()?)?;
    for part in parts {
        val = val.as_table()?.get(part.trim_matches('"'))?;
    }
    Some(val)
}

#[test]
fn foundation_crates_have_no_feature_splits() {
    for crate_name in [
        "hya-backend",
        "hya-database-paths",
        "hya-daemon",
        "hya-domain",
        "hya-engine",
        "hya-handoff",
        "hya-install-layout",
        "hya-native-v3-host",
        "hya-native-v3-loader",
        "hya-native-v3-transport",
        "hya-relay-host",
        "hya-relay-net",
        "hya-relay-profiles",
        "hya-session",
        "hya-sqlite-migrations",
        "hya-store",
        "hya-bundle-package",
        "hya-builtins",
        "hya-model",
        "hya-tool-runtime",
        "hya-bundle-registry",
        "hya-bundle-trust",
        "hya-code-mode",
        "hya-plugin-host",
        "hya-plugin-wire",
        "hya-providers",
        "hya-tools",
        "hya-version",
    ] {
        let m = toml_file(&format!("crates/{crate_name}/Cargo.toml"));
        assert!(
            m.get("features")
                .and_then(toml::Value::as_table)
                .is_none_or(toml::Table::is_empty),
            "{crate_name} must not split features"
        );
    }
}

// Inspect each root separately. A workspace build would unify host features
// into the SDK, and direct edges alone would miss a transitive dependency.
fn normal_tree(package: &str) -> String {
    dependency_tree(package, &["--edges", "normal"])
}

fn dependency_tree(package: &str, options: &[&str]) -> String {
    let out = Command::new(env!("CARGO"))
        .args([
            "tree", "--locked", "-p", package, "--prefix", "none", "--format", "{p} {f}",
        ])
        .args(options)
        .current_dir(crate::workspace::root())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{package}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8(out.stdout).unwrap();
    assert_eq!(tree.split_whitespace().next(), Some(package));
    tree
}

fn normal_dependencies(package: &str) -> BTreeSet<String> {
    normal_tree(package)
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect()
}

// Cargo permits some dev-dependency cycles. Check all declared local edges
// together, including renamed, optional, build and target-specific ones.
#[test]
fn declared_workspace_dependencies_are_acyclic() {
    use std::collections::BTreeMap;

    let workspace = crate::metadata::workspace();
    let members: BTreeMap<_, _> = workspace
        .packages
        .iter()
        .map(|p| (p.manifest_path.parent().unwrap(), p.name.as_str()))
        .collect();
    let graph: BTreeMap<_, BTreeSet<_>> = workspace
        .packages
        .iter()
        .map(|p| {
            let edges = p
                .dependencies
                .iter()
                .filter_map(|d| members.get(d.path.as_deref()?).copied())
                .collect();
            (p.name.as_str(), edges)
        })
        .collect();
    if let Some(path) = crate::module_boundary::cycle(&graph) {
        panic!("workspace cycle: {path}");
    }
}

#[test]
fn domain_is_independent_of_host_and_transport() {
    for name in normal_dependencies("hya-domain") {
        assert!(
            !name.starts_with("hya-")
                && !name.starts_with("prost")
                && !name.starts_with("sqlx")
                && !matches!(name.as_str(), "tokio" | "tokio-util" | "libloading"),
            "unexpected domain dependency {name}"
        );
    }
    let wire = normal_dependencies("hya-native-v3-wire");
    assert!(wire.contains("hya-domain"));
    assert!(
        wire.iter()
            .all(|p| !p.starts_with("hya-") || matches!(p.as_str(), "hya-domain" | "hya-protojson"))
    );
}

#[test]
fn protocol_helpers_are_independent() {
    for package in ["hya-protojson", "hya-api", "hya-proto-build"] {
        for dep in normal_dependencies(package) {
            assert!(
                !dep.starts_with("hya-") || (package == "hya-api" && dep == "hya-protojson"),
                "{package} pulled in {dep}"
            );
        }
    }
}

#[test]
fn core_crates_do_not_build_the_native_transport() {
    for package in [
        "hya-session",
        "hya-store",
        "hya-bundle-catalog",
        "hya-bundle-package",
        "hya-builtins",
        "hya-model",
        "hya-tool-runtime",
        "hya-code-mode",
        "hya-plugin-host",
        "hya-plugin-wire",
        "hya-providers",
        "hya-tools",
        "hya-daemon",
        "hya-engine",
        "hya-runtime-catalog",
    ] {
        let dependencies = normal_dependencies(package);
        assert!(
            dependencies.contains("hya-domain"),
            "{package} must use the shared domain"
        );
        for name in dependencies {
            assert!(
                !name.starts_with("prost")
                    && !matches!(
                        name.as_str(),
                        "hya-native-v3-wire"
                            | "hya-native-v3-host"
                            | "hya-native-v3-transport"
                            | "hya-native-v3-loader"
                            | "hya-abi-v3-conformance"
                            | "hya-bundle-sdk"
                            | "hya-backend"
                    ),
                "{package} depends on {name} through its normal dependency graph"
            );
        }
    }
}

#[test]
fn engines_and_contracts_do_not_build_provider_or_plugin_adapters() {
    for package in [
        "hya-model",
        "hya-tool-runtime",
        "hya-engine",
        "hya-runtime-catalog",
        "hya-native-v3-host",
        "hya-native-v3-loader",
        "hya-native-v3-transport",
    ] {
        for dependency in normal_dependencies(package) {
            assert!(
                !matches!(
                    dependency.as_str(),
                    "hya-tools"
                        | "hya-builtins"
                        | "png"
                        | "gif"
                        | "image-webp"
                        | "zune-jpeg"
                        | "hya-plugin-host"
                        | "hya-plugin-wire"
                        | "hya-code-mode"
                        | "hya-providers"
                        | "reqwest"
                        | "rquickjs"
                        | "oxc_parser"
                ),
                "{package} pulled in implementation {dependency}"
            );
        }
    }
}

#[test]
fn catalog_binding_has_no_turn_or_session_dependencies() {
    for dependency in normal_dependencies("hya-runtime-catalog") {
        assert!(
            !matches!(
                dependency.as_str(),
                "hya-session" | "hya-engine" | "hya-app" | "hya-backend"
            ),
            "hya-runtime-catalog pulled in {dependency}"
        );
    }
}

#[test]
fn session_contracts_and_runtime_build_without_sqlite() {
    for package in [
        "hya-database-paths",
        "hya-engine",
        "hya-runtime-catalog",
        "hya-session",
        "hya-native-v3-host",
        "hya-native-v3-loader",
        "hya-native-v3-transport",
        "hya-daemon",
    ] {
        for dep in normal_dependencies(package) {
            assert!(
                !dep.starts_with("sqlx") && !matches!(dep.as_str(), "libsqlite3-sys" | "hya-store"),
                "{package} pulled in {dep}"
            );
        }
    }
}

#[test]
fn packages_and_catalogs_are_separate_from_the_database() {
    for package in [
        "hya-bundle-package",
        "hya-bundle-catalog",
        "hya-bundle-trust",
    ] {
        for dep in normal_dependencies(package) {
            assert!(
                !dep.starts_with("sqlx") && dep != "hya-store",
                "{package} pulled in {dep}"
            );
        }
    }
    for package in [
        "hya-store",
        "hya-engine",
        "hya-runtime-catalog",
        "hya-native-v3-host",
        "hya-native-v3-loader",
        "hya-native-v3-transport",
        "hya-bundle-catalog",
    ] {
        for dep in normal_dependencies(package) {
            assert!(
                !matches!(
                    dep.as_str(),
                    "sevenz-rust2" | "hya-bundle-trust" | "hya-bundle-package" | "sigstore-verify"
                ),
                "{package} pulled in {dep}"
            );
        }
    }
}

#[test]
fn adapters_build_without_their_siblings() {
    let implementations = [
        "hya-native-v3-host",
        "hya-builtins",
        "hya-plugin-host",
        "hya-providers",
        "hya-code-mode",
    ];
    for package in implementations {
        for dependency in normal_dependencies(package) {
            assert!(
                !implementations.contains(&dependency.as_str()) && dependency != "hya-tools",
                "{package} depends on {dependency}"
            );
        }
    }
    for dep in normal_dependencies("hya-plugin-wire") {
        assert!(
            !matches!(dep.as_str(), "tokio" | "reqwest")
                && (!dep.starts_with("hya-") || matches!(dep.as_str(), "hya-model" | "hya-domain")),
            "plugin messages depend on {dep}"
        );
    }
    assert!(!normal_dependencies("hya-backend").contains("hya-tools"));
}

#[test]
fn implementations_are_imported_via_cargo() {
    for path in tracked_files()
        .iter()
        .filter(|p| p.starts_with("crates/") && p.ends_with(".rs"))
    {
        if path.ends_with("/xtask/src/repo_rules.rs") {
            continue;
        }
        let source = read(path);
        for line in source.lines().map(str::trim_start) {
            if line.starts_with("#[path") || line.starts_with("include!(") {
                let target = line.split('"').nth(1).unwrap_or_default();
                assert!(
                    !target.contains("../hya-") && !target.contains("/crates/"),
                    "{path} compiles a different package's sources: {line}"
                );
            }
        }
        assert!(
            !source.contains("hya-native-v3-wire/src/codec"),
            "{path} must use the wire crate, not compile a private copy of its codec"
        );
    }
}

#[test]
fn package_registry_does_not_load_packages_or_open_a_session_store() {
    for dep in normal_dependencies("hya-bundle-registry") {
        assert!(
            !matches!(
                dep.as_str(),
                "hya-app"
                    | "hya-backend"
                    | "hya-daemon"
                    | "hya-engine"
                    | "hya-runtime-catalog"
                    | "hya-native-v3-host"
                    | "hya-native-v3-transport"
                    | "hya-native-v3-loader"
                    | "hya-session"
                    | "hya-store"
                    | "hya-tool-runtime"
                    | "hya-model"
                    | "hya-providers"
                    | "hya-plugin-host"
                    | "hya-builtins"
            ),
            "package registry pulled in {dep}"
        );
    }
}

#[test]
fn migration_helper_is_independent_of_application_schemas() {
    for dep in normal_dependencies("hya-sqlite-migrations") {
        assert!(!dep.starts_with("hya-"), "migration helper pulled in {dep}");
    }
}

#[test]
fn release_layout_is_independent_of_daemon_and_database() {
    for dep in normal_dependencies("hya-install-layout") {
        assert!(
            !dep.starts_with("hya-") && !dep.starts_with("sqlx") && dep != "tokio",
            "release layout pulled in {dep}"
        );
    }
}

#[test]
fn adapter_features_do_not_leak_into_portable_hosts_or_the_engine() {
    for (package, allowed) in [
        ("hya-bundle-catalog", &["tool-descriptors"][..]),
        (
            "hya-app",
            &["default", "builtins", "code-mode", "native-v3"][..],
        ),
        (
            "hya-server",
            &["default", "builtins", "code-mode", "native-v3", "relay"][..],
        ),
    ] {
        let manifest = toml_file(&format!("crates/{package}/Cargo.toml"));
        let names: BTreeSet<_> = manifest["features"]
            .as_table()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(names, allowed.iter().copied().collect(), "{package}");
    }

    let tree = normal_tree("hya-engine");
    assert!(
        !tree
            .lines()
            .any(|r| r.starts_with("hya-bundle-catalog ") && r.contains("tool-descriptors"))
    );
    for package in ["hya-app", "hya-server"] {
        let default = normal_tree(package);
        assert!(
            default
                .lines()
                .any(|r| r.starts_with("hya-native-v3-host ")),
            "{package} lost native support by default"
        );
        assert!(
            default.lines().any(|r| r.starts_with("hya-code-mode ")),
            "{package} lost code mode by default"
        );
        assert!(
            default.lines().any(|r| r.starts_with("hya-builtins ")),
            "{package} lost built-in tools by default"
        );
        assert_eq!(
            default.lines().any(|r| r.starts_with("hya-relay-host ")),
            package == "hya-server",
            "only the server attaches the relay by default",
        );
        let selections = ["builtins", "code-mode", "native-v3"]
            .into_iter()
            .chain((package == "hya-server").then_some("relay"));
        for feature in selections {
            let selected = dependency_tree(
                package,
                &[
                    "--no-default-features",
                    "--features",
                    feature,
                    "--edges",
                    "normal",
                ],
            );
            for (name, adapter) in [
                ("builtins", "hya-builtins"),
                ("code-mode", "hya-code-mode"),
                ("native-v3", "hya-native-v3-host"),
                ("native-v3", "hya-native-v3-transport"),
                ("native-v3", "hya-native-v3-wire"),
                ("relay", "hya-relay-host"),
                ("relay", "hya-relay-profiles"),
                ("relay", "hya-relay-net"),
            ] {
                let included = selected
                    .lines()
                    .any(|line| line.split_whitespace().next() == Some(adapter));
                assert_eq!(
                    included,
                    name == feature,
                    "{package} with only {feature}: {adapter}"
                );
            }
        }
        // Test fixtures and build scripts must also work without the adapters.
        let portable = dependency_tree(
            package,
            &["--no-default-features", "--edges", "normal,build,dev"],
        );
        for line in portable.lines() {
            let name = line.split_whitespace().next().unwrap();
            assert!(
                !matches!(
                    name,
                    "hya-native-v3-loader"
                        | "hya-native-v3-host"
                        | "hya-native-v3-transport"
                        | "hya-native-v3-wire"
                        | "hya-abi-v3-conformance"
                        | "hya-code-mode"
                        | "hya-builtins"
                        | "hya-relay-host"
                        | "hya-relay-profiles"
                        | "hya-relay-net"
                        | "rquickjs"
                        | "rquickjs-sys"
                ) && !name.starts_with("oxc_"),
                "{package} without default features still builds {name}"
            );
        }
    }
}

#[test]
fn handoff_contracts_need_only_domain_values() {
    for name in normal_dependencies("hya-handoff") {
        assert!(
            !name.starts_with("hya-") || name == "hya-domain",
            "unexpected handoff dependency {name}"
        );
    }
}

#[test]
fn relay_host_accepts_streams_without_application_or_server() {
    let tree = normal_tree("hya-relay-host");
    for row in tree.lines() {
        let name = row.split_whitespace().next().unwrap();
        if name == "hya-api" {
            assert!(
                !row.split([',', ' '])
                    .any(|s| matches!(s, "client" | "server")),
                "relay host must only need API messages"
            );
        }
        if name.starts_with("hya-") {
            assert!(
                matches!(
                    name,
                    "hya-api"
                        | "hya-domain"
                        | "hya-handoff"
                        | "hya-protojson"
                        | "hya-relay-host"
                        | "hya-relay-net"
                        | "hya-relay-profiles"
                ),
                "relay host pulled in {name}"
            );
        }
    }
    let packages = &crate::metadata::workspace().packages;
    let server = packages.iter().find(|p| p.name == "hya-server").unwrap();
    for pkg in packages
        .iter()
        .filter(|p| matches!(p.name.as_str(), "hya-relay-net" | "hya-relay-profiles"))
    {
        assert!(
            !server
                .dependencies
                .iter()
                .any(|d| d.path.as_deref() == pkg.manifest_path.parent()),
            "server must use hya-relay-host instead of {}",
            pkg.name
        );
    }
}

#[test]
fn server_is_independent_of_the_executable_daemon_and_sqlite() {
    let tree = normal_tree("hya-server");
    for row in tree.lines() {
        let name = row.split_whitespace().next().unwrap();
        assert!(
            !matches!(
                name,
                "hya-backend"
                    | "hya-daemon"
                    | "hya-database-paths"
                    | "hya-store"
                    | "hya-bundle-registry"
                    | "hya-sqlite-migrations"
                    | "libsqlite3-sys"
                    | "rusqlite"
            ) && !name.starts_with("sqlx"),
            "server transport must not require {name}"
        );
    }
}

#[test]
fn application_bootstrap_is_independent_of_transport_daemon_and_databases() {
    let tree = normal_tree("hya-app");
    for row in tree.lines() {
        let name = row.split_whitespace().next().unwrap();
        assert!(
            !matches!(
                name,
                "hya-backend"
                    | "hya-relay-host"
                    | "hya-relay-net"
                    | "hya-relay-profiles"
                    | "axum"
                    | "hya-store"
                    | "hya-daemon"
                    | "hya-bundle-registry"
                    | "hya-sqlite-migrations"
                    | "hya-database-paths"
                    | "libsqlite3-sys"
                    | "rusqlite"
            ) && !name.starts_with("sqlx"),
            "application bootstrap must not require {name}"
        );
        if name == "hya-api" {
            assert!(
                !row.split([',', ' '])
                    .any(|f| matches!(f, "client" | "server")),
                "application bootstrap must use transport-independent API types: {row}"
            );
        }
    }
}

#[test]
fn native_loader_is_assembled_outside_the_engine() {
    for package in [
        "hya-native-v3-host",
        "hya-native-v3-loader",
        "hya-native-v3-transport",
        "hya-abi-v3-conformance",
    ] {
        assert!(!normal_dependencies(package).contains("hya-engine"));
    }
    for (name, imports) in [
        (
            "hya-native-v3-host",
            &[
                "hya-native-v3-wire",
                "hya-native-v3-transport",
                "hya-tool-runtime",
            ][..],
        ),
        (
            "hya-native-v3-loader",
            &["hya-native-v3-host", "hya-abi-v3-conformance"][..],
        ),
        (
            "hya-backend",
            &["hya-native-v3-host", "hya-abi-v3-conformance"][..],
        ),
    ] {
        let manifest = toml_file(&format!("crates/{name}/Cargo.toml"));
        for import in imports {
            assert!(
                get(&manifest, &format!("dependencies.{import}")).is_some(),
                "{name} must depend on {import}"
            );
        }
    }
}

#[test]
fn native_transport_is_shared_without_building_the_other_consumer() {
    for root in [
        "hya-native-v3-host",
        "hya-app",
        "hya-server",
        "hya-abi-v3-conformance",
    ] {
        let deps = normal_dependencies(root);
        assert!(
            deps.contains("hya-native-v3-transport"),
            "{root} missing shared transport"
        );
        let forbidden = if root == "hya-abi-v3-conformance" {
            "hya-native-v3-host"
        } else {
            "hya-abi-v3-conformance"
        };
        for dependency in [forbidden, "hya-native-v3-loader"] {
            assert!(!deps.contains(dependency), "{root} pulled in {dependency}");
        }
    }
    for dep in normal_dependencies("hya-native-v3-transport") {
        assert!(
            !dep.starts_with("hya-")
                || matches!(
                    dep.as_str(),
                    "hya-native-v3-transport"
                        | "hya-native-v3-wire"
                        | "hya-domain"
                        | "hya-protojson"
                ),
            "native transport pulled in {dep}"
        );
    }
}

// Check the standalone bundle graph, not a workspace build unified with the host.
// Either feature makes enable_io retain a signal socketpair per resident cdylib.
#[test]
fn native_bundle_runtime_has_no_tokio_signal_driver() {
    let tree = normal_tree("hya-bundle-sdk");
    let mut tokio = tree
        .lines()
        .filter(|line| line.starts_with("tokio v"))
        .peekable();
    assert!(tokio.peek().is_some());
    for line in tokio {
        assert!(
            !line.contains("signal") && !line.contains("process"),
            "{line}"
        );
    }
}

#[test]
fn dev_profile_and_workspace_lints_stay_strict() {
    let cargo = toml_file("Cargo.toml");
    for (k, v) in [
        ("profile.dev.debug", toml::Value::from("line-tables-only")),
        ("profile.dev.codegen-units", toml::Value::from(32)),
        ("profile.dev.package.\"*\".debug", toml::Value::from(0)),
        ("profile.dev.build-override.debug", toml::Value::from(0)),
        (
            "profile.dev.build-override.codegen-units",
            toml::Value::from(32),
        ),
        ("profile.dev-full.debug", toml::Value::from(2)),
        (
            "profile.dev-full.split-debuginfo",
            toml::Value::from("unpacked"),
        ),
    ] {
        assert_eq!(get(&cargo, k), Some(&v), "Cargo.toml {k}");
    }
    for f in tracked_files().iter().filter(|f| {
        f.starts_with("crates/") && f.ends_with("/Cargo.toml") && !f.contains("/tests/fixtures/")
    }) {
        assert_eq!(
            get(&toml_file(f), "lints.workspace"),
            Some(&toml::Value::from(true)),
            "{f}: add `[lints] workspace = true`"
        );
    }
}

#[test]
fn integration_tests_are_consolidated() {
    let isolated: BTreeSet<&str> = BTreeSet::new();
    let extra: Vec<_> = tracked_files()
        .iter()
        .filter(|f| {
            let p: Vec<_> = f.split('/').collect();
            matches!(p.as_slice(), ["crates", _, "tests", file] if file.ends_with(".rs"))
                || matches!(p.as_slice(), ["crates", _, "tests", dir, "main.rs"] if *dir != "it")
        })
        .filter(|f| !isolated.contains(f.as_str()))
        .collect();
    assert!(
        extra.is_empty(),
        "move into tests/it/ as a module: {extra:?}"
    );
}

#[test]
fn single_frontend_js_toolchain_and_no_pixel_baselines() {
    let lock = read("Cargo.lock");
    for banned in ["ratatui", "crossterm", "termion", "cursive"] {
        assert!(
            !lock.contains(&format!("name = \"{banned}\"")),
            "{banned}: TUI lives in packages/hya-tui"
        );
    }
    for f in tracked_files() {
        let name = f.rsplit('/').next().unwrap();
        assert!(
            !matches!(name, "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml")
                || f.starts_with("docs/site/"),
            "{f}: use bun"
        );
        if f.starts_with("packages/") {
            assert!(!f.ends_with(".png"), "{f}: do not commit screenshots");
            if f.ends_with(".ts") || f.ends_with(".tsx") {
                assert!(
                    !read(f).contains("toHaveScreenshot"),
                    "{f}: assert on buffer, not pixels"
                );
            }
        }
    }
}
