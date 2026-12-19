#!/usr/bin/env python3
"""Fast repository-text checks for the CI `changes` job.

1. Repository paths named in agent-facing and contributor docs exist.
2. Every external action in `.github/workflows` is pinned to a commit SHA.
3. With `--commits <base>..<head>`: every non-merge commit subject is a
   one-line semantic message and no commit carries agent/AI attribution, and
   the release version and changelog change only in a PR labelled `release`
   (`--labels`): the maintainer decides when to release.
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
TICK = re.compile(r"`((?:crates|packages|proto|\.github|\.agents)/[A-Za-z0-9_./-]+)")
LINK = re.compile(r"\]\(([^)#\s:]+)[)#]")
# Historical notes about removed code/harnesses, kept as design record.
STALE = {
    "crates/hya-runtime-abi",
    "crates/hya-runtime-abi/src/host.rs",
    "crates/hya-runtime-abi/src/extensions.rs",
    "crates/hya-runtime-abi/src/abi.rs",
    "crates/hya-proto/build.rs",
    "crates/hya-proto/src/abi_norm.rs",
    "crates/hya-tool/src/host_runtime/scoped.rs",
    "crates/hya-backend/src/migration",
    "crates/hya-backend/tests/it/engine/perf_fanout.rs",
    "crates/hya-backend/tests/perf_request.rs",
    "crates/hya-domain/src/domain/bench.rs",
    "crates/hya-store/tests/it/perf_store.rs",
    "crates/xtask/perf-gate-baseline.json",
}
SUBJECT = re.compile(r"^(feat|fix|docs|chore|refactor|test|perf|ci|build|style|revert|release|bench)(\([^)]+\))?!?: \S")
ATTRIBUTION = re.compile(r"co-authored-by: .*(claude|codex|gpt|copilot|cursor|gemini)|generated with|🤖", re.I)


def git(*args: str) -> str:
    return subprocess.run(["git", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def checked_docs() -> list[str]:
    return [
        f
        for f in git("ls-files").splitlines()
        if f in ("AGENTS.md", "CLAUDE.md", "CONTEXT.md")
        or (f.endswith(".md") and f.startswith((".agents/", "docs/developers/")))
    ]


def broken_refs() -> list[str]:
    broken = []
    for doc in checked_docs():
        text = (ROOT / doc).read_text()
        for match in TICK.finditer(text):
            path = match.group(1).rstrip(".,:/")
            if path not in STALE and not (ROOT / path).exists():
                broken.append(f"{doc}: {path}")
        for match in LINK.finditer(text):
            if not (ROOT / doc).parent.joinpath(match.group(1)).exists():
                broken.append(f"{doc}: {match.group(1)}")
    return broken


USES = re.compile(r"^\s*-?\s*uses:\s*([^\s#]+)", re.M)


def unpinned_actions() -> list[str]:
    bad = []
    files = sorted((ROOT / ".github/workflows").glob("*.yml"))
    files += sorted((ROOT / ".github/actions").glob("*/action.yml"))
    for wf in files:
        rel = wf.relative_to(ROOT).as_posix()
        for ref in USES.findall(wf.read_text()):
            if not ref.startswith("./") and not re.search(r"@[0-9a-f]{40}$", ref):
                bad.append(f"{rel}: pin {ref} to a commit SHA")
    return bad


def package_ring_violations(root: pathlib.Path = ROOT) -> list[str]:
    """Mirror `xtask::rings` checks for `packages/*/package.json` in `changes`."""
    boundary = root / "crates/xtask/boundary.toml"
    packages_dir = root / "packages"
    if not boundary.is_file() or not packages_dir.is_dir():
        return []
    rings = tomllib.loads(boundary.read_text(encoding="utf-8")).get("rings", {})
    places: dict[str, str] = {}
    for group in ("r0", "r1", "r2", "entry", "clients", "bundle_sdk", "repo_tooling"):
        for d in rings.get(group, []):
            places[d] = {
                "crates/hya-native-v3-wire": "native_wire",
                "crates/hya-bus": "bus_facade",
            }.get(d, group)

    def may_depend_on(own: str, dep: str) -> bool:
        if own in ("repo_tooling", "entry") or (own == "bundle_sdk" and dep == "native_wire"):
            return True
        if own == "bus_facade":
            return dep == "bundle_sdk"
        if own in ("bundle_sdk", "native_wire") or dep in ("bundle_sdk", "bus_facade"):
            return False
        if dep == "native_wire":
            return True
        if own in ("r0", "r1", "r2"):
            return dep in ("r0", "r1", "r2") and int(dep[1]) <= int(own[1])
        if own == "clients":
            return dep in ("r0", "r1", "r2", "clients")
        return False

    problems: list[str] = []
    pkg_dirs = sorted(p for p in packages_dir.iterdir() if p.is_dir())
    by_pkg: dict[str, str] = {}
    parsed: list[tuple[str, dict]] = []
    for p in pkg_dirs:
        rel = f"packages/{p.name}"
        if rel not in places:
            problems.append(f"{rel}: not mapped in crates/xtask/boundary.toml [rings]")
            continue
        manifest = p / "package.json"
        if not manifest.is_file():
            continue
        try:
            data = json.loads(manifest.read_text(encoding="utf-8"))
        except json.JSONDecodeError as exc:
            problems.append(f"{rel}/package.json: invalid JSON ({exc})")
            continue
        if isinstance(data.get("name"), str):
            by_pkg[data["name"]] = places[rel]
        parsed.append((rel, data))

    root_resolved = root.resolve()
    for rel, data in parsed:
        own = places[rel]
        for sec in ("dependencies", "optionalDependencies", "peerDependencies"):
            deps = data.get(sec)
            if not isinstance(deps, dict):
                continue
            for name, spec in deps.items():
                dep = by_pkg.get(name)
                if dep is None and isinstance(spec, str) and spec.startswith("file:"):
                    target = (root / rel / spec.removeprefix("file:")).resolve()
                    try:
                        target_rel = target.relative_to(root_resolved).as_posix()
                    except ValueError:
                        target_rel = ""
                    dep = places.get(target_rel)
                if dep is not None and not may_depend_on(own, dep):
                    problems.append(f"{rel}/package.json: {own} may not depend on {name} ({dep})")
    return problems


def bad_commits(span: str) -> list[str]:
    bad = []
    for sha in git("rev-list", "--no-merges", span).split():
        subject, _, body = git("log", "-1", "--format=%B", sha).partition("\n")
        if not SUBJECT.match(subject):
            bad.append(f"{sha[:9]} subject is not `type(scope): summary`: {subject}")
        if ATTRIBUTION.search(subject + body):
            bad.append(f"{sha[:9]} carries agent/AI attribution")
    return bad


RELEASE_FILES = ("versions.toml", "CHANGELOG.md")


def unrequested_release(span: str, labels: set[str]) -> list[str]:
    if "release" in labels:
        return []
    base, head = span.split("..")
    changed = set(git("diff", "--no-renames", "--name-only", f"{base}...{head}").split())
    return [f"{f} changed without the maintainer's `release` PR label" for f in RELEASE_FILES if f in changed]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--commits", help="rev-list span, e.g. origin/main..HEAD")
    parser.add_argument("--labels", default="", help="comma-separated PR labels")
    args = parser.parse_args()
    problems = broken_refs() + unpinned_actions() + package_ring_violations()
    if args.commits:
        labels = {label.strip() for label in args.labels.split(",") if label.strip()}
        problems += bad_commits(args.commits) + unrequested_release(args.commits, labels)
    print("\n".join(problems))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
