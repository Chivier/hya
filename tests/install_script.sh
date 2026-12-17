#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

contains() {
  local haystack=$1
  local needle=$2
  [[ "$haystack" == *"$needle"* ]] || fail "expected output to contain: $needle"
}

not_contains() {
  local haystack=$1
  local needle=$2
  [[ "$haystack" != *"$needle"* ]] || fail "expected output not to contain: $needle"
}


help=$(bash ./install.sh --help)
[[ -x ./install.sh ]] || fail "install.sh must be executable"
script=$(<./install.sh)
ci_workflow=$(<.github/workflows/ci.yml)
release_workflow=$(<.github/workflows/release.yml)
contains "$script" "set -Eeuo pipefail"
contains "$script" "stage-bun-programs"
contains "$release_workflow" "stage-release"
not_contains "$script" "compat"
not_contains "$release_workflow" "compat-adapter"
not_contains "$script" "hya-tui-ts"
not_contains "$release_workflow" "hya-tui-ts"
not_contains "$ci_workflow" "hya-tui-ts"

# Local actions (`./…`) are versioned with this commit; the external actions
# they use are checked like the workflows' own.
local_actions=""
for action in .github/actions/*/action.yml; do
  [[ -e "$action" ]] && local_actions+=$(<"$action")$'\n'
done
for workflow in "$ci_workflow" "$release_workflow" "$local_actions"; do
  while IFS= read -r line; do
    [[ "$line" =~ uses:[[:space:]]*([^[:space:]#]+) ]] || continue
    ref=${BASH_REMATCH[1]}
    [[ "$ref" == ./* ]] && continue
    [[ "$ref" =~ @[0-9a-f]{40}$ ]] || fail "workflow action is not pinned to a commit: $ref"
  done <<<"$workflow"
done

contains "$help" "--prefix DIR"
contains "$help" "--bin-dir DIR"
contains "$help" "--profile release|dev|debug"
contains "$help" "--dry-run"
contains "$help" "bin/hya "
not_contains "$help" "hya-migration"
not_contains "$help" "hya-backend"
contains "$help" "lib/hya/bun-adapter"
contains "$help" "lib/hya/tui "
contains "$help" "lib/hya/tui-web"
not_contains "$help" "compat"

dry_run=$(bash ./install.sh --dry-run --prefix /tmp/hya-install-test --profile debug)
contains "$dry_run" "Permission preflight: /tmp/hya-install-test/bin /tmp/hya-install-test/lib/hya"
[[ "$dry_run" == *"Bun preflight: bun"*"cargo build --locked -p hya-backend --bin hya"* ]] || fail "Bun preflight must run before cargo build"
contains "$dry_run" "cargo build --locked -p hya-backend --bin hya"
contains "$dry_run" "stage-bun-programs --package-root"
not_contains "$dry_run" "--profile debug"
contains "$dry_run" "/tmp/hya-install-test/bin/.hya.tmp"
contains "$dry_run" "/tmp/hya-install-test/bin/.hya.bak"
not_contains "$dry_run" "hya-migration"
contains "$dry_run" "/tmp/hya-install-test/lib/hya/.hya-programs.tmp"
contains "$dry_run" 'lib/hya/.<program>.bak'
contains "$dry_run" "/tmp/hya-install-test/bin/hya"
contains "$dry_run" "/tmp/hya-install-test/lib/hya/bun-adapter"
contains "$dry_run" "/tmp/hya-install-test/lib/hya/tui/src/main.ts"
contains "$dry_run" "/tmp/hya-install-test/lib/hya/tui-web/src/main.ts"
contains "$dry_run" "PATH check: command -v hya must resolve to /tmp/hya-install-test/bin/hya"
contains "$dry_run" "rm -f /tmp/hya-install-test/bin/hya-backend (legacy executable name, if present)"
[[ ! -e /tmp/hya-install-test ]] || fail "dry run created /tmp/hya-install-test"
repo=$(pwd -P)
relative_dry_run=$(bash ./install.sh --dry-run --bin-dir bin --profile debug)
contains "$relative_dry_run" "PATH check: command -v hya must resolve to $repo/bin/hya"
contains "$relative_dry_run" "$repo/lib/hya/bun-adapter"
if bash ./install.sh --dry-run --bin-dir /tmp/hya-install-test/tools >/dev/null 2>&1; then
  fail "installer accepted a --bin-dir outside the supported layout"
fi

contains "$dry_run" 'XDG_CONFIG_HOME/hya/config.toml'
contains "$dry_run" 'hya auth login anthropic --api-key-stdin'
contains "$dry_run" "hya model list"
contains "$dry_run" "hya server start"

fixture=$(mktemp -d "${TMPDIR:-/tmp}/hya-install-test.XXXXXX")
trap 'rm -rf "$fixture"' EXIT
fake_bin="$fixture/fake-bin"
target="$fixture/target"
mkdir -p "$fake_bin"

# Fake cargo: supplies a scripted backend and staged fixtures for transaction tests.
cat >"$fake_bin/cargo" <<'FAKE_CARGO'
#!/usr/bin/env bash
set -euo pipefail
test -f "${HYA_BUN_PREFLIGHT_MARKER:?}"
if [[ " $* " == *" stage-bun-programs "* ]]; then
  [[ "$*" == *"--package-root "* ]] || exit 1
  root="${@: -1}"/lib/hya
  for name in bun-adapter claude-adapter tui tui-web tui-sdk; do
    mkdir -p "$root/$name/src"
    touch "$root/$name/"{package.json,bun.lock,src/main.ts}
  done
  [[ "${HYA_FAIL_ADAPTER_INSTALL:-0}" != 1 ]] || exit 1
  # Match the source staging layout. Both adapters receive the shared wire
  # sources in place of checkout-only re-exports before they are installed.
  for plugin in bun claude; do
    dest="$root/$plugin-adapter/src"
    cp -R "crates/hya-plugin-$plugin/adapter/src/." "$dest/"
    cp packages/hya-plugin-protocol/src/*.ts "$dest/"
  done
  mkdir -p "$root/bun-adapter/node_modules" "$root/tui/node_modules/@opentui/core" \
    "$root/tui-web/web" "$root/tui-web/node_modules/@xterm/xterm"
  touch "$root/tui/"{bunfig.toml,tsconfig.json,frontend-version.ts} \
    "$root/tui-web/"{tsconfig.json,web/index.html}
  exit 0
fi
profile=debug
[[ " $* " == *" --profile release "* ]] && profile=release
out="${CARGO_TARGET_DIR:?}/$profile"
mkdir -p "$out"
[[ " $* " == *" --bin hya "* ]] || exit 0
cat >"$out/hya" <<'FAKE_BACKEND'
#!/usr/bin/env bash
set -euo pipefail
[[ "${HYA_INSTALL_SMOKE_FAIL:-}" != hya ]] || exit 91
case "${1:-}" in
  --help|--version) exit 0 ;;
esac
exit 2
FAKE_BACKEND
chmod +x "$out/hya"
FAKE_CARGO
chmod +x "$fake_bin/cargo"

cat >"$fake_bin/bun" <<'FAKE_BUN'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "--version" ]]; then
  : >"${HYA_BUN_PREFLIGHT_MARKER:?}"
  printf '%s\n' 1.4.2
  exit 0
fi
# The installer probes the installed TUI and WebUI host entry points.
if [[ "${2:-}" == "--help" && "${1:-}" == */src/main.ts ]]; then
  test -f "$1"
  [[ -z "${HYA_BUN_CWD_LOG:-}" ]] || printf '%s %s\n' "$(ls -ld . | cut -c1-10)" "$PWD" >>"$HYA_BUN_CWD_LOG"
  exit 0
fi
exit 1
FAKE_BUN
chmod +x "$fake_bin/bun"

run_install() {
  local root=$1
  shift
  PATH="$fake_bin:$root/bin:$PATH" CARGO_TARGET_DIR="$target" \
    HYA_BUN_PREFLIGHT_MARKER="$fixture/bun-ready" \
    "$@" bash ./install.sh --prefix "$root" --profile debug
}

no_leftovers() {
  local root=$1
  ! compgen -G "$root/bin/.*.tmp.*" >/dev/null &&
    ! compgen -G "$root/bin/.*.bak.*" >/dev/null &&
    ! compgen -G "$root/lib/hya/.*.tmp.*" >/dev/null &&
    ! compgen -G "$root/lib/hya/.*.bak.*" >/dev/null
}

install_root="$fixture/install"
mkdir -p "$install_root/bundles"
printf 'unrelated\n' >"$install_root/bundles/other.txt"
mkdir -p "$install_root/bin"
printf 'legacy-binary\n' >"$install_root/bin/hya-backend"
mkdir -p "$fixture/tmp"
run_install "$install_root" env TMPDIR="$fixture/tmp" HYA_BUN_CWD_LOG="$fixture/bun-cwd" >/dev/null
# Bun runs the installed programs from a fresh private directory, removed afterwards.
while read -r mode dir; do
  [[ "$mode" == drwx------ ]] || fail "Bun verification ran in $dir with mode $mode"
  [[ "$dir" == "$fixture/tmp/"* ]] || fail "Bun verification ran outside TMPDIR: $dir"
  [[ ! -e "$dir" ]] || fail "installer left its verification directory: $dir"
done <"$fixture/bun-cwd"
[[ $(wc -l <"$fixture/bun-cwd") -eq 2 ]] || fail "expected two Bun verification runs"
[[ -x "$install_root/bin/hya" ]] || fail "missing installed binary: hya"
[[ ! -e "$install_root/bin/hya-migration" ]] || fail "installer created retired hya-migration link"
[[ ! -e "$install_root/bin/hya-backend" ]] || fail "installer kept the legacy hya-backend executable"
[[ ! -e "$install_root/bundles/hya-core-agents.hyabundle" ]] || fail "source install staged a bundle"
[[ $(<"$install_root/bundles/other.txt") == unrelated ]] || fail "installer touched an unrelated bundles/ file"
bun_adapter="$install_root/lib/hya/bun-adapter"
for path in package.json bun.lock src/main.ts node_modules; do
  [[ -e "$bun_adapter/$path" ]] || fail "missing installed Bun adapter path: $path"
done
for path in package.json bun.lock src/main.ts; do
  [[ -f "$install_root/lib/hya/claude-adapter/$path" ]] || fail "missing installed Claude adapter path: $path"
done
for path in package.json bun.lock bunfig.toml tsconfig.json frontend-version.ts src/main.ts node_modules/@opentui/core; do
  [[ -e "$install_root/lib/hya/tui/$path" ]] || fail "missing installed TUI path: $path"
done
for path in package.json bun.lock tsconfig.json src/main.ts web/index.html node_modules/@xterm/xterm; do
  [[ -e "$install_root/lib/hya/tui-web/$path" ]] || fail "missing installed WebUI host path: $path"
done
no_leftovers "$install_root" || fail "installer left temporary or backup paths after a successful install"

seed_previous_install() {
  local root=$1
  mkdir -p "$root/bin" "$root/lib/hya/bun-adapter" "$root/lib/hya/claude-adapter" "$root/bundles"
  printf 'old-binary\n' >"$root/bin/hya"
  printf 'old-adapter\n' >"$root/lib/hya/bun-adapter/marker"
  printf 'old-claude\n' >"$root/lib/hya/claude-adapter/marker"
  printf 'old-core-agents\n' >"$root/bundles/hya-core-agents.hyabundle"
}

assert_previous_install() {
  local root=$1
  local reason=$2
  [[ $(<"$root/bin/hya") == old-binary ]] || fail "$reason replaced the previous binary"
  [[ $(<"$root/lib/hya/bun-adapter/marker") == old-adapter ]] || fail "$reason replaced the previous Bun adapter"
  [[ $(<"$root/lib/hya/claude-adapter/marker") == old-claude ]] || fail "$reason replaced the previous Claude adapter"
  [[ $(<"$root/bundles/hya-core-agents.hyabundle") == old-core-agents ]] ||
    fail "$reason replaced the previous first-party bundle"
  [[ ! -e "$root/bundles/hya-core-skills.hyabundle" ]] || fail "$reason left a new first-party bundle"
  no_leftovers "$root" || fail "installer left temporary or backup paths after $reason"
}

# A failed adapter dependency install must abort before placement.
failed_install="$fixture/install-failed-adapter"
seed_previous_install "$failed_install"
if run_install "$failed_install" env HYA_FAIL_ADAPTER_INSTALL=1 >/dev/null 2>&1; then
  fail "installer accepted a failed Bun adapter dependency install"
fi
assert_previous_install "$failed_install" "a failed dependency install"

# A post-placement smoke failure must roll every component back.
rollback_root="$fixture/rollback"
seed_previous_install "$rollback_root"
if run_install "$rollback_root" env HYA_INSTALL_SMOKE_FAIL=hya >/dev/null 2>&1; then
  fail "install should fail when a post-placement smoke fails"
fi
assert_previous_install "$rollback_root" "a post-placement rollback"

# A prefix that is not on PATH keeps the verified install and only warns.
off_path_root="$fixture/off-path"
seed_previous_install "$off_path_root"
off_path_err=$(PATH="$fake_bin:$PATH" CARGO_TARGET_DIR="$target" \
  HYA_BUN_PREFLIGHT_MARKER="$fixture/bun-ready" \
  bash ./install.sh --prefix "$off_path_root" --profile debug 2>&1 >/dev/null) ||
  fail "installer failed because its prefix is not on PATH"
contains "$off_path_err" "hya is not first on PATH. Add this to your shell profile: export PATH=\"$off_path_root/bin:\$PATH\""
[[ $(<"$off_path_root/bin/hya") != old-binary ]] || fail "installer rolled back the binary of an off-PATH prefix"
[[ ! -e "$off_path_root/lib/hya/bun-adapter/marker" ]] || fail "installer rolled back the Bun adapter of an off-PATH prefix"
no_leftovers "$off_path_root" || fail "installer left temporary or backup paths for an off-PATH prefix"

# Probe both staged adapters from outside the checkout. Do not patch installed
# files here. A missing staged module must fail initialization.
if real_bun=$(command -v bun); then
  probe="$fixture/adapter-probe"
  mkdir -p "$probe"
  printf '%s\n' '{"format_version":1,"skills":[],"hookGroups":{}}' >"$probe/runtime.json"
  check_adapter() {
    local result
    result=$(
      cd "$probe"
      env -u HYA_BUN_ADAPTER_DIR -u HYA_CLAUDE_ADAPTER_DIR \
        "$real_bun" run "$@" <<'ADAPTER_REQUESTS'
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":1,"host":{"name":"hya","version":"test"}}}
{"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}}
ADAPTER_REQUESTS
    )
    contains "$result" '"protocol_version":1'
    contains "$result" '"hooks":[]'
    contains "$result" '"tools":[]'
    contains "$result" '"id":2,"result":{}'
  }
  check_adapter "$bun_adapter/src/main.ts"
  check_adapter "$install_root/lib/hya/claude-adapter/src/main.ts" --bundle-runtime "$probe/runtime.json"
else
  echo "install_script: no bun on PATH; skipped the installed adapter probes"
fi

echo "install_script: ok"
