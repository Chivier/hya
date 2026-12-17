#!/usr/bin/env python3
"""Classify changed repository paths into on-demand GitHub Actions CI scopes.

Design principles:
1. Asymmetric dependency (Frontend -> Backend):
   - Pure Bun/TUI frontend changes (including existing `packages/*/package.json`
     dependency edits; ring rules are validated in `changes` by
     `check_repo_text.py`) run `frontend` + `build-bin` (cache-restored when
     Rust inputs are unchanged) + `tui` and skip heavy Rust-only checks
     (`lint`, `test`, `e2e`).
   - Pure Rust internal changes run `lint`, `test`, `build-bin`, `e2e`, and
     keep `tui` (real `hya` binary <-> precompiled TUI integration) so implicit
     backend behavioral breaks are always caught, while skipping mock-backend
     `frontend` unit tests unless a cross-boundary contract/adapter path changed.
   - Cross-boundary contract/adapter paths (`proto/`, `hya-api`, the
     `hya-domain`, `hya-backend` server/plugin/frontend/permission
     seams, `hya-plugin*`, `versions.toml`, generated contract files, or any
     new unmapped `packages/*/package.json`) trigger both Rust and Frontend.
2. Pages (`public/` + `docs/`) isolation:
   - `public/**` and `docs/**` form one GitHub Pages site (`dist-pages`).
     Static assets and site configuration run only the `docs` job. Markdown
     under `docs/`, generated protocol files and embedded public schemas also
     need Rust tests for TOML samples, code generation or config validation.
   - Pure repository meta-docs (`README.md`, `AGENTS.md`, `.agents/**`, etc.)
     skip all heavy jobs and let `ci-gate` pass immediately.
3. Fail-safe default:
   - Any unrecognised file not explicitly classified as non-CI falls back to
     running Rust + Frontend checks so new code directories are never skipped.
"""

from __future__ import annotations

import argparse
from collections.abc import Mapping
import os
import posixpath
import subprocess
import sys
from dataclasses import dataclass

ZERO_SHA = "0" * 40


@dataclass(frozen=True)
class ScopeResult:
    rust: bool = False
    frontend: bool = False
    docs: bool = False
    abi_v3: bool = False

    @property
    def build_bin(self) -> bool:
        return self.rust or self.frontend

    @property
    def tui(self) -> bool:
        return self.rust or self.frontend

    def as_dict(self) -> dict[str, bool]:
        return {
            "rust": self.rust,
            "frontend": self.frontend,
            "build_bin": self.build_bin,
            "tui": self.tui,
            "docs": self.docs,
            "abi_v3": self.abi_v3,
        }


ALL_SCOPES = ScopeResult(rust=True, frontend=True, docs=True, abi_v3=True)

# Files that trigger EVERY CI scope (workflow/classifier changes).
FULL_CI_FILES = {
    ".github/workflows/ci.yml",
    ".github/scripts/ci_changes.py",
}

# Exact repository files that never affect any CI gate.
IGNORED_EXACT_FILES = {
    ".gitattributes",
    ".gitignore",
    ".github/PULL_REQUEST_TEMPLATE.md",
    ".github/scripts/release_ci.py",
    ".github/workflows/install-smoke.yml",
    ".github/workflows/nightly.yml",
    ".github/workflows/release.yml",
    "AGENTS.md",
    "CLAUDE.md",
    "CONTEXT.md",
    "README.md",
    "THIRD_PARTY_NOTICES",
    "opencode.json",
}

# Directories that never affect the main `ci.yml` gate (meta-docs).
IGNORED_PREFIXES = (
    ".agent-docs/",
    ".agents/",
    ".planning/",
)

# Generated docs checked by both `xtask gen-api` drift check and the docs site.
GENERATED_PROTOCOL_DOCS = {
    "docs/protocol/api-reference.md",
    "docs/protocol/openapi.json",
}

# Cross-boundary Rust crates / plugin adapters where backend & frontend meet.
# Internal `crates/hya-backend/` modules (store, provider, engine, bundle,
# relay_net, code_mode, etc.) still trigger `rust=True` and real-binary `tui`
# integration tests; they only skip mock-backend `frontend` unit tests.
CONTRACT_PREFIXES = (
    "proto/hya/native/v3/",
    "crates/hya-api/",
    "crates/hya-backend/src/server/",
    "crates/hya-server/",
    "crates/hya-plugin-host/src/plugin/",
    "crates/hya-plugin-wire/src/",
    "crates/hya-backend/src/frontend.rs",
    "crates/hya-tool-runtime/src/tool/permission/",
    "crates/hya-backend/tests/fixtures/plugin/",
    "tests/fixtures/hook-wire.json",
    "packages/hya-plugin-protocol/",
    "crates/hya-plugin-bun/",
    "crates/hya-plugin-claude/",
    "crates/hya-domain/src/",
    ".github/actions/setup-bun/",
)

# Specific files whose contents are checked across Rust (`xtask`) and Frontend.
CONTRACT_EXACT_FILES = {
    "versions.toml",
    "crates/hya-native-v3-wire/include/hya_bundle.h",
    "packages/hya-tui/frontend-version.ts",
    "packages/hya-tui/src/operations.json",
    "crates/xtask/src/gen_api.rs",
    "crates/hya-protojson/src/lib.rs",
    "crates/hya-proto-build/src/protojson.rs",
    "crates/xtask/src/gen_plugin.rs",
}

# Existing client package manifests whose ring boundaries are validated in
# `changes` (`check_repo_text.py`) and whose runtime/build behavior is covered
# by `frontend` + `tui` without needing full Rust `lint`/`test`/`e2e`.
KNOWN_FRONTEND_PACKAGE_MANIFESTS = {
    "packages/hya-tui/package.json",
    "packages/hya-tui-web/package.json",
    "packages/hya-tui-sdk/package.json",
}

ABI_V3_PREFIXES = (
    ".cargo/",
    "proto/hya/native/v3/",
    "crates/hya-native-v3-wire/",
    "crates/hya-protojson/",
    "crates/hya-proto-build/",
    "crates/hya-domain/",
    "crates/hya-native-v3-host/",
    "crates/hya-native-v3-transport/",
    "crates/hya-abi-v3-conformance/",
    "crates/xtask/src/abi_v3/",
    "crates/hya-bundle-sdk/",
    "crates/hya-bus/",
    "crates/hya-runtime-catalog/src/hya_bus",
    "crates/hya-runtime-catalog/src/runtime_registry/directory",
    "crates/hya-engine/src/engine/engine/hya_bus",
    "crates/hya-engine/src/engine/generation_tests/hya_bus",
    "crates/hya-app/tests/fixtures/bus/",
    "crates/hya-app/src/app/native_rpc",
    "crates/hya-app/src/app/native_generation",
    "crates/hya-app/tests/fixtures/test_v3_host_peer",
    "crates/hya-app/tests/fixtures/test_v3_provider_peer",
    "crates/hya-app/src/app/native_v3",
    "crates/hya-app/src/app/host_runtime",
    "crates/hya-tool-runtime/src/tool/host_runtime",
    "crates/hya-backend/src/bundle_tooling/registry/",
    "crates/hya-backend/tests/fixtures/cli-driver-example/",
    "crates/hya-bundle-catalog/src/bundle/native_v3",
    ".github/actions/setup-rust/",
)

ABI_V3_FILES = {
    ".github/scripts/abi-v3-matrix.sh",
    ".github/scripts/abi-v3-source.py",
    ".github/scripts/abi-v3-release-matrix.py",
    ".github/scripts/release_ci.py",
    ".github/workflows/release.yml",
    "Cargo.lock",
    "Cargo.toml",
    "rust-toolchain.toml",
    "versions.toml",
    "tests/fixtures/bus_contract.rs",
    "crates/hya-app/Cargo.toml",
    "crates/hya-app/src/app/native_test_support.rs",
    "crates/hya-app/src/app/bundle_runtime.rs",
    "crates/hya-app/src/app/provider_loader.rs",
    "crates/xtask/src/package_abi_v3_sdk.rs",
    "crates/xtask/src/gen_native.rs",
    "crates/xtask/src/native_policy.rs",
    "crates/xtask/src/workspace.rs",
}

# Pure Rust / backend directories and root files (internal changes still keep
# `tui` via `rust=True` so implicit backend <-> TUI regressions are caught).
RUST_ONLY_PREFIXES = (
    ".cargo/",
    ".config/",
    ".github/actions/setup-nextest/",
    ".github/actions/setup-rust/",
    "crates/",
    "proto/",
    "scripts/",
    "tests/",
    "vendor/",
)

RUST_ONLY_EXACT_FILES = {
    ".github/scripts/clippy-workspace-wrapper.sh",
    "CHANGELOG.md",
    "Cargo.lock",
    "Cargo.toml",
    "clippy.toml",
    "install.sh",
    "rust-toolchain.toml",
    "rustfmt.toml",
}


def normalize_path(raw: str) -> str:
    cleaned = raw.strip().replace("\\", "/")
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    return posixpath.normpath(cleaned) if cleaned else ""


def is_unknown_package_manifest(path: str) -> bool:
    parts = path.split("/")
    return (
        len(parts) == 3
        and parts[0] == "packages"
        and parts[2] == "package.json"
        and path not in KNOWN_FRONTEND_PACKAGE_MANIFESTS
    )


def classify_paths(paths: list[str]) -> ScopeResult:
    rust = False
    frontend = False
    docs = False
    abi_v3 = False

    for raw in paths:
        path = normalize_path(raw)
        if not path or path == ".":
            continue

        # 1. CI self-changes -> run everything.
        if path in FULL_CI_FILES:
            return ALL_SCOPES

        if path in ABI_V3_FILES or path.startswith(ABI_V3_PREFIXES):
            abi_v3 = True

        # 2. Classifier unit tests run inside `changes` itself; no extra job needed.
        if path == ".github/scripts/test_ci_changes.py":
            continue

        # 3. GitHub Pages site (`public/` landing page + `docs/` Starlight site).
        # `public/schema/` is embedded into `hya-app` via `include_str!`,
        # so schema edits must trigger both Rust and Docs.
        if path == "scripts/hya-install.sh":
            docs = True  # Also run the normal code checks below.
        if path.startswith("public/schema/"):
            rust = True
            docs = True
            continue
        if (
            path == ".github/scripts/check_web.py"
            or path == ".github/workflows/docs.yml"
            or path.startswith("public/")
        ):
            docs = True
            continue
        if path in GENERATED_PROTOCOL_DOCS:
            rust = True
            docs = True
            continue
        if path.startswith("docs/"):
            docs = True
            # hya-backend's documented_samples_parse_and_validate walks all
            # Markdown, including files added, renamed or removed by this PR.
            if path.endswith(".md"):
                rust = True
            continue

        # 6. Explicitly ignored non-CI meta files / directories.
        if path in IGNORED_EXACT_FILES or path.startswith(IGNORED_PREFIXES):
            continue

        # 7. Proto definitions generate Rust, TUI (`operations.json` + proto),
        #    and `docs/protocol/*` -> trigger Rust, Frontend, and Docs.
        if path.startswith(("proto/hya/v2/", "proto/hya/v1/")) or path in {
            "crates/hya-proto-build/src/codegen.rs",
            "crates/hya-proto-build/src/v2_contract.rs",
        }:
            rust = True
            frontend = True
            docs = True
            continue

        # 8. Cross-boundary contract / adapter / new-package manifest files -> Rust + Frontend.
        if (
            path in CONTRACT_EXACT_FILES
            or path.startswith(CONTRACT_PREFIXES)
            or is_unknown_package_manifest(path)
        ):
            rust = True
            frontend = True
            continue

        # 9. Pure Bun / TUI frontend packages -> Frontend (+ build-bin + tui).
        if path.startswith("packages/"):
            frontend = True
            continue

        # 10. Pure Rust / backend paths -> Rust (+ build-bin + tui).
        if path in RUST_ONLY_EXACT_FILES or path.startswith(RUST_ONLY_PREFIXES):
            rust = True
            continue

        # 11. Fail-safe: any unknown top-level file triggers code checks.
        rust = True
        frontend = True

    return ScopeResult(rust=rust, frontend=frontend, docs=docs, abi_v3=abi_v3)


def scope_from_dispatch(scope: str) -> ScopeResult | None:
    mapping = {
        "all": ALL_SCOPES,
        "rust": ScopeResult(rust=True, abi_v3=True),
        "frontend": ScopeResult(frontend=True),
        "docs": ScopeResult(docs=True),
        "web": ScopeResult(docs=True),
    }
    return mapping.get(scope)


def run_git(args: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        check=False,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def commit_exists(ref: str) -> bool:
    if not ref or ref == ZERO_SHA:
        return False
    return run_git(["cat-file", "-e", f"{ref}^{{commit}}"]).returncode == 0


def diff_files(rev_spec: str) -> list[str] | None:
    res = run_git(["diff", "--no-renames", "--name-only", rev_spec])
    if res.returncode != 0:
        print(f"git diff {rev_spec} failed: {res.stderr.strip()}", file=sys.stderr)
        return None
    return [line for line in res.stdout.splitlines() if line.strip()]


def collect_changed_files(
    event_name: str,
    base_sha: str,
    head_sha: str,
    before_sha: str,
) -> tuple[list[str] | None, str]:
    if event_name == "pull_request":
        if commit_exists(base_sha) and commit_exists(head_sha):
            files = diff_files(f"{base_sha}...{head_sha}")
            if files is not None:
                return files, f"pull_request diff {base_sha[:12]}...{head_sha[:12]}"
        return None, "pull_request commits unavailable (fail-safe: run all)"

    if event_name == "push":
        if commit_exists(before_sha) and commit_exists(head_sha):
            files = diff_files(f"{before_sha}..{head_sha}")
            if files is not None:
                return files, f"push diff {before_sha[:12]}..{head_sha[:12]}"
        return None, "push base commit unavailable or initial/force push (fail-safe: run all)"

    if event_name == "workflow_dispatch":
        if commit_exists("origin/main") and commit_exists("HEAD"):
            files = diff_files("origin/main...HEAD")
            if files is not None and files:
                return files, "workflow_dispatch auto diff origin/main...HEAD"
        if commit_exists("HEAD~1") and commit_exists("HEAD"):
            files = diff_files("HEAD~1..HEAD")
            if files is not None:
                return files, "workflow_dispatch auto diff HEAD~1..HEAD"
        return None, "workflow_dispatch auto diff unavailable (fail-safe: run all)"

    return None, f"unhandled event '{event_name}' (fail-safe: run all)"


CI_BINS_CACHE_VERSION = "v2"
RUST_HASH_PATHSPECS = (
    ".cargo",
    ".config",
    ".github/actions/setup-rust",
    ".github/scripts/clippy-workspace-wrapper.sh",
    ".github/workflows/ci.yml",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "versions.toml",
    "proto",
    "vendor",
    "crates",
    "tests",
    "public/schema",
    "scripts/hya-install.sh",
    ":!crates/hya-plugin-bun/adapter/**",
    ":!crates/hya-plugin-claude/adapter/**",
)
RUST_HASH_ENV_KEYS = (
    "RUSTFLAGS",
    "CARGO_PROFILE_DEV_DEBUG",
    "CARGO_PROFILE_TEST_DEBUG",
)


def compute_rust_inputs_hash(env: Mapping[str, str] | None = None) -> str:
    """Compute a fast deterministic hash of all tracked inputs and build recipe settings affecting `ci-bins`."""
    import hashlib

    res = run_git(["ls-files", "-s", "--", *RUST_HASH_PATHSPECS])
    if res.returncode != 0 or not res.stdout.strip():
        return ""
    src = os.environ if env is None else env
    recipe_env = "\n".join(f"{key}={src.get(key, '')}" for key in RUST_HASH_ENV_KEYS)
    payload = f"{CI_BINS_CACHE_VERSION}\n{recipe_env}\n---\n{res.stdout}"
    digest = hashlib.sha256(payload.encode("utf-8")).hexdigest()
    return digest[:32]


def write_outputs(
    result: ScopeResult,
    reason: str,
    files: list[str] | None,
    rust_hash: str = "",
) -> None:
    outputs = result.as_dict()
    github_output = os.environ.get("GITHUB_OUTPUT")
    if github_output:
        with open(github_output, "a", encoding="utf-8") as fh:
            for key, val in outputs.items():
                fh.write(f"{key}={'true' if val else 'false'}\n")
            fh.write(f"rust_hash={rust_hash}\n")

    summary_lines = [
        "### CI Scope Selection",
        "",
        f"- **Source**: {reason}",
        "- **Selected jobs**: "
        + ", ".join(f"`{k}={str(v).lower()}`" for k, v in outputs.items()),
    ]
    if rust_hash:
        summary_lines.append(f"- **Rust inputs hash**: `{rust_hash}`")
    if files is not None:
        summary_lines.append(f"- **Changed files ({len(files)})**:")
        for path in files[:50]:
            summary_lines.append(f"  - `{path}`")
        if len(files) > 50:
            summary_lines.append(f"  - ... and {len(files) - 50} more")

    summary_text = "\n".join(summary_lines) + "\n"
    print(summary_text)

    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as fh:
            fh.write(summary_text)


def resolve_head_sha(env: Mapping[str, str] | None = None) -> str:
    src = os.environ if env is None else env
    return src.get("PR_HEAD_SHA") or src.get("GITHUB_SHA", "")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event", default=os.environ.get("GITHUB_EVENT_NAME", ""))
    parser.add_argument("--base", default=os.environ.get("PR_BASE_SHA", ""))
    parser.add_argument("--head", default=resolve_head_sha())
    parser.add_argument("--before", default=os.environ.get("PUSH_BEFORE_SHA", ""))
    parser.add_argument("--dispatch-scope", default=os.environ.get("DISPATCH_SCOPE") or "all")
    args = parser.parse_args(argv)

    rust_hash = compute_rust_inputs_hash()

    if args.event == "workflow_dispatch":
        explicit = scope_from_dispatch(args.dispatch_scope)
        if explicit is not None:
            write_outputs(
                explicit,
                f"workflow_dispatch scope={args.dispatch_scope}",
                None,
                rust_hash=rust_hash,
            )
            return 0

    files, reason = collect_changed_files(args.event, args.base, args.head, args.before)
    if files is None:
        write_outputs(ALL_SCOPES, reason, None, rust_hash=rust_hash)
        return 0

    result = classify_paths(files)
    write_outputs(result, reason, files, rust_hash=rust_hash)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
