#!/usr/bin/env bash
# Local equivalent of the TUI CI job; generated artifacts live under ~/data.
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
check_dir="${HYA_TUI_CHECK_DIR:-$HOME/data/hya-tui-check}"
mkdir -p "$check_dir/tmp"
export TMPDIR="$check_dir/tmp"
export HYA_TUI_EXP_OUTPUT_DIR="$check_dir/results"
export HYA_TUI_EXP_WORKERS="${HYA_TUI_TEST_WORKERS:-6}"
export BUN_INSTALL_CACHE_DIR="${BUN_INSTALL_CACHE_DIR:-$check_dir/bun-cache}"

# Install hya-tui first to populate shared Bun cache entries cleanly, then the rest in parallel.
(cd "$repo_root/packages/hya-tui" && bun install --frozen-lockfile --network-concurrency=16)
install_pids=()
for package in packages/hya-tui-web crates/hya-plugin-bun/adapter crates/hya-plugin-claude/adapter packages/hya-tui-sdk; do
  (cd "$repo_root/$package" && bun install --frozen-lockfile --network-concurrency=16) &
  install_pids+=($!)
done
for pid in "${install_pids[@]}"; do wait "$pid"; done

check_pids=()
for package in packages/hya-tui packages/hya-tui-web crates/hya-plugin-bun/adapter crates/hya-plugin-claude/adapter packages/hya-tui-sdk; do
  (cd "$repo_root/$package" && bun run typecheck) &
  check_pids+=($!)
  if [[ "$package" == packages/hya-tui-web ]]; then
    (cd "$repo_root/$package" && bun test ./test) &
  else
    (cd "$repo_root/$package" && bun test) &
  fi
  check_pids+=($!)
done
check_rc=0
for pid in "${check_pids[@]}"; do wait "$pid" || check_rc=1; done
(( check_rc == 0 )) || exit "$check_rc"

cd "$repo_root"
# As in CI, the suite runs the precompiled TUI; the build is removed again so a
# later `bun src/main.ts` does not run stale code after source edits.
trap 'rm -rf "${repo_root:?}/packages/hya-tui/dist"' EXIT
(cd packages/hya-tui && bun run build) &
build_pid=$!
cargo build --locked -p hya-backend --bin hya -p xtask --bin xtask
wait "$build_pid"
export HYA_BIN="$repo_root/target/debug/hya"
cd packages/hya-tui-web
bun run test:tui-exp
