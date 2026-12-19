#!/usr/bin/env bash
# Build the standalone SDK from this checkout, not a second host repository.
set -euo pipefail
usage="usage: setup-abi-sdk.sh --host <hya checkout> --xtask <path> --target <triple> --out <dir>"
host="" xtask="" target="" out=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --host) host=${2:?$usage}; shift 2 ;;
    --xtask) xtask=${2:?$usage}; shift 2 ;;
    --target) target=${2:?$usage}; shift 2 ;;
    --out) out=${2:?$usage}; shift 2 ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
done
[[ -n "$host" && -n "$xtask" && -n "$target" && -n "$out" ]] || { echo "$usage" >&2; exit 2; }
mkdir -p "$out"
host=$(realpath "$host")
xtask=$(realpath "$xtask")
out=$(realpath "$out")
cd "$(dirname "$0")/.."

"$xtask" package-abi-v3-sdk --out "$out"
archives=("$out"/hya-abi-v3-sdk-*-"$target".tar.gz)
[[ "${#archives[@]}" == 1 && -f "${archives[0]}" ]] || {
  echo "setup-abi-sdk: expected one v3 SDK for $target in $out" >&2
  exit 1
}

rm -rf .abi-sdk-v3
mkdir -p .abi-sdk-v3
# SDK revisions may keep the same crate versions and archive timestamps.
# Use fresh mtimes so Cargo rechecks path dependencies after a host change.
tar -xmzf "${archives[0]}" -C .abi-sdk-v3
python3 - .abi-sdk-v3/abi-manifest.json "$host/versions.toml" "$target" <<'PY'
import json, re, sys
manifest_path, versions_path, target = sys.argv[1:]
manifest = json.load(open(manifest_path))
abi_semver = re.search(r'^abi_version = "([^"]+)"$', open(versions_path).read(), re.M)[1]
assert manifest["abi_major"] == 3 and abi_semver.split(".")[0] == "3", (manifest, abi_semver)
assert manifest["target"] == target, f"SDK target {manifest['target']} != {target}"
print(f"ABI v3 SDK ready: abi_semver={abi_semver} sdk_version={manifest['sdk_version']} target={target}")
PY
python3 scripts/prepare-bus-sdk.py --require-release
cp .abi-sdk-v3/Cargo.lock.abi .abi-sdk-v3/Cargo.lock
# Seed the workspace lockfile with the host-tested SDK dependency versions.
cp .abi-sdk-v3/Cargo.lock.abi Cargo.lock
