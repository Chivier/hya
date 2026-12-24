#!/usr/bin/env python3
"""Run the narrow checks for the components changed against a base ref.

Usage: python3 scripts/check-changed.py [--base main] [--dry-run]

Changed crates get `cargo fmt --check`, `cargo test -p` and `cargo clippy -p`; changed Bun
packages get their typecheck and tests. Shared schema changes check each consuming generator.
Direct dependents of a changed public API are not run automatically: list
them with `cargo tree --workspace -i <crate> --depth 1 -e normal,dev --prefix none`.
CI runs the full suite.
"""

import argparse
from fnmatch import fnmatchcase
import os
from pathlib import Path
import subprocess
import sys

CRATES = Path(__file__).resolve().parents[1] / "crates"

BUN = {
    "crates/hya-plugin-bun/adapter": "bun run typecheck && bun test",
    "crates/hya-plugin-claude/adapter": "bun run typecheck && bun test",
    "packages/hya-tui-sdk": "bun run typecheck && bun test",
    "packages/hya-tui": "bun run typecheck && bun test",
    "packages/hya-tui-web": "bun run typecheck && bun test ./test",
}
# Bun packages whose tests run another package's sources, which then need
# that package's dependencies installed (as CI installs them).
BUN_TEST_DEPS = {
    "packages/hya-tui": ["packages/hya-tui-sdk"],
}


# Compiled inputs outside a consumer's crate directory, including test fixtures.
NATIVE_HEADER = "crates/hya-native-v3-wire/include/hya_bundle.h"
CONSUMERS = {
    "packages/hya-plugin-protocol/*": ("xtask",),
    "public/schema/v3/*.json": ("hya-app", "hya-backend",),
    "scripts/hya-install.sh": ("hya-backend", "xtask"),
    "versions.toml": ("hya-version", "xtask"),
    NATIVE_HEADER: ("hya-abi-v3-conformance", "hya-native-v3-host", "hya-native-v3-transport"),
    # Changes on either side of the directory must exercise the real cdylibs.
    "crates/hya-bus/*": ("hya-bundle-sdk", "hya-app", "xtask"),
    "crates/hya-bundle-sdk/src/bus*": ("hya-bus", "hya-app"),
    "crates/hya-runtime-catalog/src/hya_bus.rs": ("hya-engine", "hya-app"),
    "crates/hya-engine/src/engine/*hya_bus*": ("hya-app",),
    "crates/hya-runtime-catalog/src/runtime_registry/directory.rs": ("hya-app",),
    "crates/hya-app/src/app/native_v3/bus*": ("hya-engine", "hya-native-v3-host"),
    "crates/hya-app/src/app/host_runtime/bus*": ("hya-engine",),
    "crates/hya-app/src/app/native_generation/bus.rs": ("hya-native-v3-host",),
    "crates/hya-app/src/app/native_rpc/instance.rs": ("hya-native-v3-host",),
    "crates/hya-app/tests/fixtures/bus/*": ("hya-abi-v3-conformance", "hya-bus", "hya-bundle-sdk"),
    "crates/hya-abi-v3-conformance/tests/fixtures/bus/*": ("hya-app", "hya-bus", "hya-bundle-sdk"),
    "tests/fixtures/bus_contract.rs": ("hya-app", "hya-abi-v3-conformance", "hya-bus"),
    "proto/hya/native/v3/*": ("hya-abi-v3-conformance", "hya-native-v3-host", "hya-bundle-sdk", "hya-bus", "hya-app"),
    "crates/hya-domain/src/*": ("hya-native-v3-wire", "xtask"),
    "crates/hya-native-v3-transport/src/*": ("hya-native-v3-host", "hya-abi-v3-conformance"),
    "crates/hya-native-v3-host/src/*": ("hya-app", "hya-backend"),
    "crates/hya-abi-v3-conformance/src/*": ("hya-backend",),
    "crates/hya-tool-runtime/src/tool/host_runtime*": ("hya-native-v3-host", "hya-app", "hya-backend", "hya-engine", "hya-runtime-catalog"),
    "crates/hya-native-v3-wire/src/codec*": ("hya-abi-v3-conformance", "hya-native-v3-host", "hya-native-v3-transport"),
    "packages/hya-tui/src/operations.json": ("hya-backend",),
    "tests/fixtures/benchmark.rs": ("hya-backend", "hya-e2e"),
    "tests/fixtures/bundle_source.rs": ("hya-backend", "hya-bundle-package"),
    "tests/fixtures/counting_allocator.rs": ("hya-builtins", "hya-store"),
    "tests/fixtures/hook-wire.json": ("hya-backend",),
    "tests/fixtures/event_script.rs": ("hya-backend", "hya-native-v3-wire"),
    "tests/fixtures/stand_ins.rs": ("hya-backend", "hya-engine", "hya-runtime-catalog"),
    "tests/fixtures/sigstore.rs": ("hya-bundle-registry", "hya-backend"),
    "tests/fixtures/offline_catalogs.rs": ("hya-app", "hya-backend", "hya-server"),
    "tests/fixtures/private_home.rs": ("hya-app", "hya-server"),
    "tests/fixtures/native_package.rs": ("hya-bundle-registry", "hya-backend", "hya-bundle-package"),
    "tests/fixtures/tool_schema.rs": (
        "hya-app", "hya-backend", "hya-engine", "hya-native-v3-host", "hya-runtime-catalog",
    ),
    "tests/fixtures/memory_journal.rs": ("hya-app", "hya-engine", "hya-server"),
    "tests/fixtures/memory_application.rs": ("hya-app", "hya-server"),
    "tests/fixtures/engine*.rs": ("hya-app", "hya-backend", "hya-engine", "hya-native-v3-host"),
    "tests/fixtures/events.rs": ("hya-backend", "hya-engine", "hya-native-v3-wire", "hya-store"),
    "tests/fixtures/store.rs": ("hya-backend", "hya-store"),
    "tests/fixtures/provider_test_support.rs": ("hya-app", "hya-backend",),
    "tests/fixtures/fake_provider.rs": ("hya-app", "hya-backend", "hya-engine"),
    "tests/fixtures/native_library.rs": ("hya-app", "hya-backend", "hya-e2e"),
    "tests/fixtures/catalogs*": ("hya-backend", "hya-engine", "hya-runtime-catalog", "hya-store"),
}


def changed(base: str) -> list[str]:
    def git(*args: str) -> list[str]:
        return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.split("\n")

    files = git("diff", "--name-only", f"{base}...HEAD") + git("diff", "--name-only", "HEAD")
    files += git("ls-files", "--others", "--exclude-standard")
    return sorted({f for f in files if f})


def commands(files: list[str]) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    shared_protocol = "tests/fixtures/hook-wire.json" in files or any(
        f.startswith("packages/hya-plugin-protocol/") for f in files
    )
    for pkg, cmd in BUN.items():
        if (shared_protocol and pkg.startswith("crates/hya-plugin-")) or any(f.startswith(pkg + "/") for f in files):
            deps = "".join(f"(cd {os.path.relpath(d, pkg)} && bun install --frozen-lockfile --network-concurrency=16) && "
                           for d in BUN_TEST_DEPS.get(pkg, []))
            out.append((pkg, f"{deps}bun install --frozen-lockfile --network-concurrency=16 && {cmd}"))
    if "scripts/check-changed.py" in files or any(f.startswith(".github/scripts/") and f.endswith(".py") for f in files):
        out.append((".", "python3 -m unittest discover -s .github/scripts -p 'test_*.py'"))
    # SQL migrations, native test sources and include_str!/include_bytes!
    # assets belong to the crate just like its Rust sources.
    crates = {f.split("/")[1] for f in files if f.startswith("crates/") and f.count("/") >= 2
              and not f.endswith(".md") and not any(f.startswith(p + "/") for p in BUN)}
    # Deleted inputs still affect their consumers. Only select a package itself
    # if its manifest survives the diff.
    crates = {name for name in crates if (CRATES / name / "Cargo.toml").is_file()}
    for pattern, consumers in CONSUMERS.items():
        if any(fnmatchcase(f, pattern) for f in files):
            crates.update(consumers)
    # The backend suite already runs the installed-program probes. Exercise
    # them independently on adapter-only changes without rebuilding the CLI.
    installer_inputs = {"install.sh", "tests/install_script.sh", "crates/xtask/src/release_staging.rs"}
    if "hya-backend" not in crates and (
        installer_inputs.intersection(files)
        or any(f.startswith(("packages/hya-plugin-protocol/src/", "crates/hya-plugin-bun/adapter/src/",
                             "crates/hya-plugin-claude/adapter/src/")) for f in files)
    ):
        out.append((".", "bash tests/install_script.sh"))
    if "hya-backend" not in crates and any(f.startswith("docs/") and f.endswith(".md") for f in files):
        out.append((".", "cargo test -p hya-backend --test it app::config_schema::documented_samples_parse_and_validate"))
    if "crates/hya-e2e/matrix.toml" in files:
        out.append((".", "cargo run -p xtask -- matrix-check"))
    # Exercise the generators as well as the shared build-time libraries.
    shared = bool({"crates/hya-proto-build/src/codegen.rs", "crates/hya-proto-build/src/lib.rs",
                   "crates/hya-proto-build/Cargo.toml"}.intersection(files))
    if shared or "crates/hya-proto-build/src/v2_contract.rs" in files or any(f.startswith("proto/hya/v2/") for f in files):
        out.append((".", "cargo run -p xtask -- gen-api"))
        crates.update(("xtask", "hya-api"))
    if shared or any(f.startswith("proto/hya/relay/v1/") for f in files):
        out.append((".", "cargo run -p xtask -- gen-relay"))
        crates.update(("xtask", "hya-relay-net"))
    if "crates/hya-proto-build/src/protojson.rs" in files or "hya-protojson" in crates:
        crates.update(("hya-api", "hya-native-v3-wire"))
    if shared or any(f.startswith(("proto/hya/native/v3/", "crates/xtask/src/abi_v3/")) for f in files) or {
        NATIVE_HEADER,
        "crates/hya-proto-build/src/dispatch.rs",
        "crates/xtask/src/gen_native.rs",
        "crates/xtask/src/native_policy.rs",
        "crates/hya-native-v3-wire/src/lifecycle.json",
        "crates/hya-native-v3-wire/src/lifecycle.rs",
        "crates/hya-native-v3-wire/src/gen/descriptor.bin",
    }.intersection(files):
        out.append((".", "cargo run -p xtask -- check-native"))
        out.append((".", "cargo run -p xtask -- check-abi-v3"))
        crates.update(("xtask", "hya-native-v3-wire"))
    for crate in sorted(crates):
        if crate == "hya-e2e":
            out.append((".", "echo 'hya-e2e: run the touched module: cargo test -p hya-e2e --test it <pNN_module>::'"))
            continue
        if crate == "hya-native-v3-wire":
            out.append((".", "cargo test -p hya-native-v3-wire --features bundle-runtime --test it"))
        if crate == "hya-app":
            out.append((".", "cargo build -p hya-app -p hya-abi-v3-conformance --example test_v3_host_peer --example test_v3_provider_peer "
                        "--example test_bus_client --example test_bus_a --example test_bus_b --example test_bus_layer --example test_bus_stream"))
        features = " --all-features" if crate in {"xtask", "hya-api", "hya-proto-build", "hya-bundle-catalog"} else ""
        out.append((".", f"cargo fmt -p {crate} --check && cargo test -p {crate}{features} && cargo clippy -p {crate} --all-targets{features} -- -D warnings"))
        if crate in {"hya-app", "hya-server"}:
            out.append((".", f"cargo test -p {crate} --no-default-features && cargo clippy -p {crate} --no-default-features --all-targets -- -D warnings"))
        if crate == "hya-app":
            # Native hook tests must work without the standard tool executors.
            flags = "--no-default-features --features native-v3"
            out.append((".", f"cargo test -p {crate} {flags} && cargo clippy -p {crate} {flags} --all-targets -- -D warnings"))
    if any(f.endswith(("Cargo.toml", "Cargo.lock", ".md")) or "/tests/" in f or f.startswith("packages/")
           for f in files):
        out.append((".", "cargo test -p xtask --bin xtask -- repo_rules boundary"))
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--base", default="main")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    failed = 0
    for cwd, cmd in commands(changed(args.base)):
        print(f"[{cwd}] {cmd}", flush=True)
        if not args.dry_run:
            failed |= subprocess.run(cmd, shell=True, cwd=cwd).returncode != 0
    return failed


if __name__ == "__main__":
    sys.exit(main())
