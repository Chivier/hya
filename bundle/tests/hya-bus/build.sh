#!/usr/bin/env bash
# Build only the trusted packages needed by the isolated Goal test.
set -euo pipefail
if [[ $# -ne 2 ]]; then
    echo "usage: tests/hya-bus/build.sh <xtask> <package-dir>" >&2
    exit 2
fi
xtask=$(realpath "$1")
mkdir -p "$2"
out=$(realpath "$2")
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
mkdir -p "$CARGO_TARGET_DIR"
CARGO_TARGET_DIR=$(realpath "$CARGO_TARGET_DIR")
provider=tests/hya-bus/goal-evaluator
python3 - <<'PY'
from pathlib import Path
import json
sdk = json.loads(Path(".abi-sdk-v3/abi-manifest.json").read_bytes())
if sdk.get("sdk_layout", 1) < 3 or not Path(".abi-sdk-v3/crates/hya-bus/src/lib.rs").is_file():
    raise SystemExit("Install an SDK with the hya-bus directory with scripts/setup-abi-sdk.sh first")
PY
cp .abi-sdk-v3/Cargo.lock.abi "$provider/native/Cargo.lock"
cargo build -p hya-goal -p hya-provider-openai
cargo test --locked -p hya-goal -p hya-bundle-goal-evaluation
cargo build --manifest-path "$provider/native/Cargo.toml"
cargo test --locked --manifest-path "$provider/native/Cargo.toml"
case "$(uname -s)" in
    Darwin) suffix=dylib ;;
    Linux) suffix=so ;;
    *) echo "This integration fixture requires a Unix native host." >&2; exit 1 ;;
esac
scratch=$(mktemp -d "$out/images.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT
pack() {
    local image="lib$2.$suffix"
    local library="$CARGO_TARGET_DIR/debug/$image"
    # Work on copies so a package never changes Cargo's build outputs.
    if [[ "$suffix" == dylib ]]; then
        strip -x -o "$scratch/$image" "$library"
        codesign --force --sign - --timestamp=none "$scratch/$image"
    else
        strip --strip-unneeded -o "$scratch/$image" "$library"
    fi
    "$xtask" package-native-tool-library "$1" "$scratch/$image" "$out/$3.hyabundle"
}
pack builtin/goal hya_goal goal
pack "$provider" goal_evaluator_fixture evaluator
pack builtin/provider-openai hya_provider_openai openai
if [[ -n "${HYA_BIN:-}" ]]; then
    "$HYA_BIN" bundle pack builtin/core-agents "$out/agents.hyabundle"
else
    "$xtask" package-bundle builtin/core-agents "$out/agents.hyabundle"
fi
python3 - "$out/scenario.json" <<'PY'
import hashlib, json, sys
from pathlib import Path
root = Path("tests/hya-bus")
case = json.loads((root / "scenario.json").read_bytes())
sdk = json.loads(Path(".abi-sdk-v3/abi-manifest.json").read_bytes())
if "binary_driver" in sdk.get("sdk_features", []):
    # Independent golden vectors for the host test. No business codec in the host.
    schema = Path("shared/goal-evaluation/v2.json").read_bytes()
    goal = case["args"]["prompt"].encode()
    request = len(goal).to_bytes(4, "little") + goal + b"[Assistant] verified-42"
    case["binary"] = {
        "schema_sha256": hashlib.sha256(schema).hexdigest(),
        "provider": "test/goal-evaluator",
        "revision": 2,
        "request_hex": request.hex(),
        "response_hex": (bytes([1]) + b"independent binary verdict").hex(),
    }
Path(sys.argv[1]).write_text(json.dumps(case, indent=2) + "\n")
PY
