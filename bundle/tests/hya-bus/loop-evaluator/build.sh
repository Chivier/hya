#!/usr/bin/env bash
# Build an isolated pair of trusted Loop test packages, never a release inventory.
set -euo pipefail
if [[ $# -ne 2 ]]; then
    echo "usage: tests/hya-bus/loop-evaluator/build.sh <xtask> <package-dir>" >&2
    exit 2
fi
xtask=$(realpath "$1")
mkdir -p "$2"
out=$(realpath "$2")
cd "$(dirname "$0")/../../.."
fixture=tests/hya-bus/loop-evaluator
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
mkdir -p "$CARGO_TARGET_DIR"
CARGO_TARGET_DIR=$(realpath "$CARGO_TARGET_DIR")
python3 "$fixture/scenario.py" >"$out/loop-scenario.json"
cp .abi-sdk-v3/Cargo.lock.abi "$fixture/native/Cargo.lock"
cargo build -p hya-loop
cargo test --locked -p hya-loop -p hya-bundle-loop-contract
cargo build --manifest-path "$fixture/native/Cargo.toml"
case "$(uname -s)" in
    Darwin) suffix=dylib ;;
    Linux) suffix=so ;;
    *) echo "This fixture needs a Unix native host." >&2; exit 1 ;;
esac
images=$(mktemp -d "$out/loop-images.XXXXXXXX")
trap 'rm -rf "$images"' EXIT
pack() {
    local image="lib$2.$suffix"
    local library="$CARGO_TARGET_DIR/debug/$image"
    if [[ "$suffix" == dylib ]]; then
        strip -x -o "$images/$image" "$library"
        codesign --force --sign - --timestamp=none "$images/$image"
    else
        strip --strip-unneeded -o "$images/$image" "$library"
    fi
    "$xtask" package-native-tool-library "$1" "$images/$image" "$out/$3.hyabundle"
}
pack builtin/loop hya_loop loop
pack "$fixture" loop_evaluator_fixture loop-evaluator
