#!/usr/bin/env bash
# Contract tests for the curl-pipe release installer (`scripts/hya-install.sh`)
# that installs unified `v<version>` releases (`.tar.xz` preferred, `.tar.gz` fallback)
# and provisions pinned Bun 1.4.2 and @opentui/core 0.5.12 when absent from the archive.
set -Eeuo pipefail

root="$(cd "$(dirname "$0")/.." && pwd -P)"
installer="$root/scripts/hya-install.sh"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/hya-install-test.XXXXXX")"
trap 'rm -rf "${scratch:?}"' EXIT
target=x86_64-unknown-linux-gnu
releases="$scratch/releases"
prefix="$scratch/prefix"
export profile_log="$scratch/profile.log"
export retirement_log="$scratch/retirement.log"
export server_log="$scratch/server.log"
unset HYA_PROFILE HYA_BARE HYA_REGISTRY_URL HYA_INSTALL_SKIP_PROFILE \
  HYA_BUN_PATH HYA_REUSE_BUN_PATH HYA_BUN_RELEASES_URL HYA_BUN_SHA256 \
  HYA_OPENTUI_PATH HYA_REUSE_OPENTUI_PATH HYA_OPENTUI_TARBALL_URL HYA_OPENTUI_SHA256 HYA_SHA256SUMS_FILE
mkdir -p "$releases"

fail() { printf 'hya installer contract: %s\n' "$*" >&2; exit 1; }
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

make_release() {
  local version=$1 reported=${2:-$1} corrupt=${3:-0} frontend_reported=${4:-$1}
  local package="hya-${version}-${target}" archive="$releases/hya-${version}-${target}.tar.gz"
  rm -rf "${scratch:?}/$package"
  mkdir -p \
    "$scratch/$package/bin" \
    "$scratch/$package/lib/hya/bin" \
    "$scratch/$package/lib/hya/bun-adapter/src" \
    "$scratch/$package/lib/hya/tui/src" \
    "$scratch/$package/lib/hya/tui/node_modules/@opentui/core-linux-x64" \
    "$scratch/$package/lib/hya/tui-web/src" \
    "$scratch/$package/lib/hya/tui-web/web" \
    "$scratch/$package/lib/hya/tui-web/node_modules" \
    "$scratch/$package/lib/hya/tui-sdk/src"
  # Like the release, bin/hya-migration is a hard link to bin/hya that answers to its name.
  cat >"$scratch/$package/bin/hya" <<EOF
#!/bin/sh
case "\${1:-}" in
  --version) printf '%s %s\\n' "\$(basename "\$0")" '$reported' ;;
  bundle)
    if [ "\$2" = update ]; then
      printf '%s\\n' "\$*" >>"\$retirement_log"
      exit 0
    fi
    printf '%s\\n' "\$0" "\$@" >"\$profile_log"
    printf '%s\\n' "\$1 \$2" >>"\$server_log"
    exit "\${PROFILE_STATUS:-0}"
    ;;
  serve) exit 1 ;;
  server)
    case "\$2" in
      list) printf '%s\\n' "\${SERVER_LIST:-no hya server is running}" ;;
      status)
        [ -n "\${SERVER_STATUS_VERSION:-}" ] || exit 1
        printf 'hya server pid 7 running at http://127.0.0.1:1\\n  version  %s\\n' "\$SERVER_STATUS_VERSION"
        ;;
    esac
    ;;
  --profile)
    printf '%s\\n' "\$*" >>"\$server_log"
    exit "\${UPGRADE_STATUS:-0}"
    ;;
  *) printf 'hya\\n' ;;
esac
EOF
  chmod 755 "$scratch/$package/bin/hya"
  ln "$scratch/$package/bin/hya" "$scratch/$package/bin/hya-migration"
  cat >"$scratch/$package/lib/hya/bin/bun" <<EOF
#!/bin/sh
if [ "\${1:-}" = --version ]; then printf '1.4.2\\n'; else printf 'bun\\n'; fi
EOF
  chmod 755 "$scratch/$package/lib/hya/bin/bun"
  printf 'legacy-opentui\n' >"$scratch/$package/lib/hya/tui/node_modules/@opentui/core-linux-x64/libopentui.so"
  printf '{"name":"@opentui/core-linux-x64","version":"0.5.12"}\n' \
    >"$scratch/$package/lib/hya/tui/node_modules/@opentui/core-linux-x64/package.json"
  printf '%s\n' backend >"$scratch/$package/lib/hya/bun-adapter/src/main.ts"
  if [[ ${5:-0} == 1 ]]; then
    mkdir -p "$scratch/$package/lib/hya/claude-adapter/src"
    printf '%s\n' claude >"$scratch/$package/lib/hya/claude-adapter/src/main.ts"
  fi
  printf 'export const frontendVersion = "%s"\n' "$frontend_reported" >"$scratch/$package/lib/hya/tui/frontend-version.ts"
  printf '%s\n' tui >"$scratch/$package/lib/hya/tui/src/main.ts"
  printf '%s\n' web >"$scratch/$package/lib/hya/tui-web/src/main.ts"
  printf '%s\n' sdk >"$scratch/$package/lib/hya/tui-sdk/src/main.ts"
  printf '%s\n' '<html></html>' >"$scratch/$package/lib/hya/tui-web/web/index.html"
  if [[ ${6:-0} != 1 ]]; then
    mkdir -p "$scratch/$package/bundles"
    printf '%s\n' "$version" >"$scratch/$package/bundles/hya-coding-extras.hyabundle"
  fi
  tar -czf "$archive" -C "$scratch" "$package"
  mkdir -p "$releases/download/v$version"
  cp "$archive" "$releases/download/v$version/"
  (cd "$releases/download/v$version" && sha256 "./$(basename "$archive")" > SHA256SUMS)
  if [[ "$corrupt" == 1 ]]; then printf '%s\n' corrupt >>"$releases/download/v$version/$(basename "$archive")"; fi
}

publish_latest() {
  local version=$1
  mkdir -p "$releases/latest/download"
  cp "$releases/download/v$version/SHA256SUMS" "$releases/latest/download/SHA256SUMS"
}

install_into() {
  local dest=$1
  shift
  env HYA_RELEASES_URL="file://$releases" HYA_TARGET="$target" HOME="$scratch/home" \
    sh "$installer" --prefix "$dest" "$@"
}

frontend_version_of() {
  local f="$1/lib/hya/current/lib/hya/tui/frontend-version.ts"
  [[ -f "$f" ]] || f="$1/lib/hya/tui/frontend-version.ts"
  awk -F '"' '/frontendVersion =/ { print $2; exit }' "$f"
}

active_lib_of() {
  if [[ -L "$1/lib/hya/current" ]]; then
    printf '%s\n' "$1/lib/hya/current/lib/hya"
  else
    printf '%s\n' "$1/lib/hya"
  fi
}

assert_profile() {
  local dest=$1 profile=$2
  shift 2
  if [[ $# -eq 0 ]]; then
    set -- --require-official -y
  else
    set -- -y "$@"
  fi
  diff -u <(printf '%s\n' "$dest/bin/hya" bundle install --profile "$profile" "$@") "$profile_log" ||
    fail 'profile invocation differs from expected arguments'
}

# Unified install places binary, bundles, Bun, adapter, TUI, WebUI, and TUI SDK while preserving foreign files.
make_release 9.9.1
publish_latest 9.9.1
mkdir -p "$prefix/lib/hya/claude-adapter" "$prefix/bundles"
printf keep >"$prefix/lib/hya/claude-adapter/marker"
printf mine >"$prefix/bundles/my-own.hyabundle"
out="$(install_into "$prefix" 2>&1)" || fail "unified install failed: $out"
assert_profile "$prefix" default
[[ ! -s "$retirement_log" ]] || fail 'fresh install ran retirement check'
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'version mismatch'
[[ "$(readlink "$prefix/bin/hya")" == '../lib/hya/current/bin/hya' ]] || fail 'bin/hya is not symlinked to current'
[[ -L "$prefix/lib/hya/current" ]] || fail 'missing lib/hya/current symlink'
[[ -f "$prefix/lib/hya/current/.complete" && -f "$prefix/lib/hya/current/.lease" ]] || fail 'missing release .complete/.lease'
[[ "$("$prefix/bin/hya-migration" --version)" == 'hya-migration 9.9.1' ]] || fail 'hya-migration version mismatch'
[[ "$(frontend_version_of "$prefix")" == '9.9.1' ]] || fail 'frontend version mismatch'
active_lib="$(active_lib_of "$prefix")"
[[ -x "$active_lib/bin/bun" ]] || fail 'missing packaged Bun'
[[ -f "$active_lib/bun-adapter/src/main.ts" && -f "$active_lib/tui/src/main.ts" && -f "$active_lib/tui-web/src/main.ts" && -f "$active_lib/tui-sdk/src/main.ts" ]] || fail 'missing runtime payload'
[[ "$(cat "$prefix/lib/hya/claude-adapter/marker")" == keep ]] || fail 'foreign lib entry changed'
[[ "$(cat "$prefix/bundles/my-own.hyabundle")" == mine ]] || fail 'foreign bundle changed'

# Releases that contain the Claude adapter install it as part of the payload.
# Older archives above still install and preserve an existing adapter.
make_release 9.9.5 9.9.5 0 9.9.5 1
out="$(install_into "$scratch/with-claude" --version 9.9.5 2>&1)" || fail "Claude adapter install failed: $out"
[[ $(<"$(active_lib_of "$scratch/with-claude")/claude-adapter/src/main.ts") == claude ]] || fail 'missing release Claude adapter'

# Reinstall is a no-op; --force installs a fresh immutable release and updates previous.
first_release="$(readlink "$prefix/lib/hya/current")"
touch "$active_lib/bun-adapter/untouched"
: >"$profile_log"
out="$(install_into "$prefix" 2>&1)" || fail "repeat install failed: $out"
grep -q 'hya 9.9.1 is already installed' <<<"$out" || fail "no-op was not reported: $out"
[[ -e "$active_lib/bun-adapter/untouched" ]] || fail 'no-op replaced files'
[[ ! -s "$profile_log" ]] || fail 'no-op ran profile installation'
[[ $(cat "$retirement_log") == 'bundle update --all --retired-only' ]] || fail 'no-op skipped retirement check'
: >"$retirement_log"
out="$(install_into "$prefix" --force 2>&1)" || fail "force install failed: $out"
second_release="$(readlink "$prefix/lib/hya/current")"
[[ "$second_release" != "$first_release" ]] || fail 'force did not create a new immutable release'
[[ "$(readlink "$prefix/lib/hya/previous")" == "$first_release" ]] || fail 'force did not record previous release'
[[ ! -e "$(active_lib_of "$prefix")/bun-adapter/untouched" ]] || fail 'force did not replace active files'
assert_profile "$prefix" default
[[ $(cat "$retirement_log") == 'bundle update --all --retired-only' ]] || fail 'reinstall skipped retirement check'

# Checksum failure must not touch the installed release.
make_release 9.9.2 9.9.2 1
if out="$(install_into "$prefix" --version 9.9.2 2>&1)"; then fail 'corrupt release installed'; fi
grep -qi checksum <<<"$out" || fail "checksum error is unclear: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'checksum failure changed installation'

# A release whose binary or frontend reports the wrong version is rejected before activation.
make_release 9.9.3 0.0.1
if out="$(install_into "$prefix" --version v9.9.3 2>&1)"; then fail 'misreporting binary installed'; fi
grep -q 'reports version' <<<"$out" || fail "version mismatch was not reported: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'failed binary changed hya'
[[ "$("$prefix/bin/hya-migration" --version)" == 'hya-migration 9.9.1' ]] || fail 'failed binary changed hya-migration'
[[ "$(cat "$prefix/bundles/hya-coding-extras.hyabundle")" == 9.9.1 ]] || fail 'failed binary changed bundles'

make_release 9.9.4 9.9.4 0 0.0.2
if out="$(install_into "$prefix" --version 9.9.4 2>&1)"; then fail 'misreporting frontend installed'; fi
grep -q 'reports version' <<<"$out" || fail "frontend mismatch was not reported: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'failed frontend changed hya'
[[ "$(frontend_version_of "$prefix")" == '9.9.1' ]] || fail 'failed frontend changed frontend'

# Pre-release versions (`vx.x.x-dev.x` and `x.x.x-dev.x`) install when pinned with --version, while latest stays stable.
make_release 9.10.0-dev.1
out="$(install_into "$scratch/prerelease" --version v9.10.0-dev.1 2>&1)" || fail "prerelease install failed: $out"
[[ "$("$scratch/prerelease/bin/hya" --version)" == 'hya 9.10.0-dev.1' ]] || fail 'prerelease version mismatch'
[[ "$(frontend_version_of "$scratch/prerelease")" == '9.10.0-dev.1' ]] || fail 'prerelease frontend mismatch'

# Retired split flags, unknown versions, and unknown targets fail without changes.
if out="$(install_into "$prefix" --backend-only 2>&1)"; then fail 'retired --backend-only accepted'; fi
if out="$(install_into "$prefix" --tui-only 2>&1)"; then fail 'retired --tui-only accepted'; fi
if out="$(install_into "$prefix" --version 1.0.0 2>&1)"; then fail 'unknown version installed'; fi
grep -q 1.0.0 <<<"$out" || fail 'unknown version error omitted version'
if out="$(env HYA_RELEASES_URL="file://$releases" HYA_TARGET=riscv64gc-unknown-linux-gnu \
  sh "$installer" --prefix "$prefix" 2>&1)"; then fail 'unknown target installed'; fi
grep -q riscv64gc-unknown-linux-gnu <<<"$out" || fail 'unknown target error omitted target'
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'failed installs changed installation'

: >"$profile_log"
out="$(HYA_PROFILE=providers install_into "$scratch/bare" --bare 2>&1)" || fail "bare install failed: $out"
[[ ! -e "$scratch/bare/bundles" ]] || fail 'bare created a bundles directory'
out="$(HYA_BARE=1 install_into "$scratch/bare-env" 2>&1)" || fail "HYA_BARE install failed: $out"
out="$(HYA_INSTALL_SKIP_PROFILE=1 install_into "$scratch/update" 2>&1)" || fail "update install failed: $out"
[[ -f "$scratch/update/bundles/hya-coding-extras.hyabundle" ]] || fail 'update lost archive bundle'
[[ ! -s "$profile_log" ]] || fail 'profile installation ran with an opt-out'
if out="$(install_into "$scratch/conflict" --bare --profile default 2>&1)"; then fail 'conflicting flags accepted'; fi
grep -q -- '--bare cannot be combined with --profile' <<<"$out" || fail "unclear conflict error: $out"

out="$(HYA_PROFILE=providers HYA_REGISTRY_URL=file:///mirror install_into "$scratch/profile-env" 2>&1)" ||
  fail "profile and registry environment install failed: $out"
assert_profile "$scratch/profile-env" providers --registry file:///mirror
out="$(HYA_PROFILE=providers HYA_REGISTRY_URL=file:///other HYA_BARE=1 \
  install_into "$scratch/profile-flags" --profile minimal --registry file:///mirror 2>&1)" ||
  fail "profile and registry flags install failed: $out"
assert_profile "$scratch/profile-flags" minimal --registry file:///mirror

make_release 9.9.6 9.9.6 0 9.9.6 0 1
(
  cd "$releases/download/v9.9.6"
  sdk="hya-abi-sdk-v2-123456789abcdef0-$target.tar.gz"
  printf 'sdk\n' >"$sdk"
  sha256 "./$sdk" >>SHA256SUMS
)
publish_latest 9.9.6
out="$(install_into "$scratch/slim" --profile=tui --registry='file:///my mirror' 2>&1)" ||
  fail "slim archive install failed: $out"
assert_profile "$scratch/slim" tui --registry 'file:///my mirror'
[[ "$("$scratch/slim/bin/hya" --version)" == 'hya 9.9.6' ]] || fail 'slim archive version mismatch'
[[ ! -e "$scratch/slim/bundles" ]] || fail 'slim install created a bundles directory'

make_release 9.9.7 0.0.1 0 9.9.7 0 1
: >"$profile_log"
if out="$(install_into "$prefix" --version 9.9.7 2>&1)"; then fail 'misreporting slim archive installed'; fi
grep -q 'reports version' <<<"$out" || fail "slim mismatch was not reported: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.1' ]] || fail 'slim failure changed hya'
[[ "$(cat "$prefix/bundles/hya-coding-extras.hyabundle")" == 9.9.1 ]] || fail 'slim failure changed bundles'
[[ ! -s "$profile_log" ]] || fail 'slim failure ran profile installation'

if out="$(PROFILE_STATUS=1 install_into "$prefix" --version 9.9.6 --registry 'file:///mirror/$release' 2>&1)"; then
  fail 'bundle installation failure returned success'
fi
grep -Fq "Hya core is installed at $prefix/bin/hya" <<<"$out" || fail "missing installed core notice: $out"
grep -Fq "\"$prefix/bin/hya\""' bundle install --profile "default" -y --registry "file:///mirror/\$release"' <<<"$out" ||
  fail "missing profile retry command: $out"
grep -Fq -- '--force --bare' <<<"$out" || fail "missing bare recovery: $out"
grep -Fq 'HYA_REGISTRY_URL=file:///path/to/mirror' <<<"$out" || fail "missing mirror recovery: $out"
[[ "$("$prefix/bin/hya" --version)" == 'hya 9.9.6' ]] || fail 'profile failure rolled back verified core'
[[ "$(cat "$prefix/bundles/my-own.hyabundle")" == mine ]] || fail 'slim archive removed a foreign bundle'

# --- .tar.xz release & installer-managed pinned Bun 1.4.2 + @opentui/core 0.5.12 tests ---

make_xz_release() {
  local version=$1 reported=${2:-$1} pins=${3:-}
  local package="hya-${version}-${target}" archive="$releases/hya-${version}-${target}.tar.xz"
  rm -rf "${scratch:?}/$package"
  mkdir -p \
    "$scratch/$package/bin" \
    "$scratch/$package/lib/hya/bun-adapter/src" \
    "$scratch/$package/lib/hya/claude-adapter/src" \
    "$scratch/$package/lib/hya/tui/dist" \
    "$scratch/$package/lib/hya/tui-web/src" \
    "$scratch/$package/lib/hya/tui-web/dist/web" \
    "$scratch/$package/lib/hya/tui-sdk/src"
  cat >"$scratch/$package/bin/hya" <<EOF
#!/bin/sh
case "\${1:-}" in
  --version) printf '%s %s\\n' "\$(basename "\$0")" '$reported' ;;
  bundle)
    printf '%s\\n' "\$0" "\$@" >"\$profile_log"
    exit "\${PROFILE_STATUS:-0}"
    ;;
  *) printf 'hya\\n' ;;
esac
EOF
  chmod 755 "$scratch/$package/bin/hya"
  ln "$scratch/$package/bin/hya" "$scratch/$package/bin/hya-migration"
  printf '{}\n' >"$scratch/$package/lib/hya/bun-adapter/package.json"
  printf '%s\n' backend >"$scratch/$package/lib/hya/bun-adapter/src/main.ts"
  printf '%s\n' claude >"$scratch/$package/lib/hya/claude-adapter/src/main.ts"
  printf 'export const frontendVersion = "%s"\n' "$reported" >"$scratch/$package/lib/hya/tui/frontend-version.ts"
  printf '%s\n' app >"$scratch/$package/lib/hya/tui/dist/app.js"
  printf '%s\n' web >"$scratch/$package/lib/hya/tui-web/src/main.ts"
  printf '%s\n' '<html></html>' >"$scratch/$package/lib/hya/tui-web/dist/web/index.html"
  printf '%s\n' sdk >"$scratch/$package/lib/hya/tui-sdk/src/main.ts"
  [[ -z $pins ]] || cp "$pins" "$scratch/$package/lib/hya/runtime-pins.sh"
  tar -cf - -C "$scratch" "$package" | xz -1 >"$archive"
  mkdir -p "$releases/download/v$version"
  cp "$archive" "$releases/download/v$version/"
  (cd "$releases/download/v$version" && sha256 "./$(basename "$archive")" >SHA256SUMS)
}

make_stub_bun() {
  local dest=$1 ver=$2 marker=${3:-stub}
  cat >"$dest" <<EOF
#!/bin/sh
# marker: $marker
if [ "\${1:-}" = --version ]; then printf '%s\\n' '$ver'; else printf 'bun\\n'; fi
EOF
  chmod 755 "$dest"
}

if [[ -r /proc/cpuinfo ]] && grep -qiw avx2 /proc/cpuinfo; then
  bun_zip_name=bun-linux-x64.zip
  bun_zip_entry=bun-linux-x64/bun
else
  bun_zip_name=bun-linux-x64-baseline.zip
  bun_zip_entry=bun-linux-x64-baseline/bun
fi

make_bun_zip() {
  local out_zip=$1 ver=$2 marker=${3:-zip}
  local staging="$scratch/bun-zip-stage"
  rm -rf "$staging"
  mkdir -p "$staging/$(dirname "$bun_zip_entry")"
  make_stub_bun "$staging/$bun_zip_entry" "$ver" "$marker"
  chmod 644 "$staging/$bun_zip_entry" # verify installer sets +x after extract
  python3 - "$staging/$bun_zip_entry" "$bun_zip_entry" "$out_zip" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[3], "w", compression=zipfile.ZIP_DEFLATED) as zf:
  zf.write(sys.argv[1], arcname=sys.argv[2])
PY
}

make_opentui_tgz() {
  local out_tgz=$1 ver=$2 marker=${3:-tgz}
  local staging="$scratch/opentui-tgz-stage"
  rm -rf "$staging"
  mkdir -p "$staging/package"
  printf 'opentui-marker: %s\n' "$marker" >"$staging/package/libopentui.so"
  printf '{"name":"@opentui/core-linux-x64","version":"%s"}\n' "$ver" >"$staging/package/package.json"
  printf 'MIT\n' >"$staging/package/LICENSE"
  tar -czf "$out_tgz" -C "$staging" package
}

good_bun="$scratch/good-bun"
old_bun="$scratch/old-bun"
make_stub_bun "$good_bun" 1.4.2 from-path
make_stub_bun "$old_bun" 1.4.1 old-version

opentui_rel="lib/hya/tui/node_modules/@opentui/core-linux-x64/libopentui.so"
good_opentui_dir="$scratch/good-opentui"
old_opentui_dir="$scratch/old-opentui"
mkdir -p "$good_opentui_dir" "$old_opentui_dir"
good_opentui="$good_opentui_dir/libopentui.so"
old_opentui="$old_opentui_dir/libopentui.so"
printf 'opentui-marker: from-path\n' >"$good_opentui"
printf '{"name":"@opentui/core-linux-x64","version":"0.5.12"}\n' >"$good_opentui_dir/package.json"
printf 'MIT\n' >"$good_opentui_dir/LICENSE"
printf 'opentui-marker: old-version\n' >"$old_opentui"
printf '{"name":"@opentui/core-linux-x64","version":"0.5.11"}\n' >"$old_opentui_dir/package.json"

# 1. .tar.xz install using HYA_BUN_PATH + HYA_OPENTUI_PATH (offline, neither in archive).
make_xz_release 10.0.1
out="$(HYA_BUN_PATH="$good_bun" HYA_BUN_RELEASES_URL="file://$scratch/missing-bun" \
  HYA_OPENTUI_PATH="$good_opentui" HYA_OPENTUI_TARBALL_URL="file://$scratch/missing-opentui.tgz" \
  install_into "$scratch/xz-path" --bare --version 10.0.1 2>&1)" ||
  fail ".tar.xz install with HYA_BUN_PATH + HYA_OPENTUI_PATH failed: $out"
[[ "$("$scratch/xz-path/bin/hya" --version)" == 'hya 10.0.1' ]] || fail '.tar.xz version mismatch'
[[ "$("$scratch/xz-path/lib/hya/current/lib/hya/bin/bun" --version)" == '1.4.2' ]] || fail '.tar.xz Bun version mismatch'
[[ -L "$scratch/xz-path/lib/hya/current/lib/hya/bin/bun" ]] || fail 'Bun is not symlinked into runtimes pool'
grep -q 'marker: from-path' "$scratch/xz-path/lib/hya/current/lib/hya/bin/bun" || fail 'HYA_BUN_PATH binary was not copied'
grep -q 'opentui-marker: from-path' "$scratch/xz-path/lib/hya/current/$opentui_rel" || fail 'HYA_OPENTUI_PATH library was not copied'
[[ -L "$scratch/xz-path/lib/hya/current/lib/hya/tui/node_modules/@opentui/core-linux-x64" ]] || fail 'OpenTUI is not symlinked into runtimes pool'
grep -q '"0.5.12"' "$scratch/xz-path/lib/hya/current/lib/hya/tui/node_modules/@opentui/core-linux-x64/package.json" || fail 'missing OpenTUI version metadata'
[[ -f "$scratch/xz-path/lib/hya/current/lib/hya/tui/node_modules/@opentui/core-linux-x64/LICENSE" ]] || fail 'missing OpenTUI LICENSE'
[[ -f "$scratch/xz-path/lib/hya/current/lib/hya/tui-web/dist/web/index.html" ]] || fail 'missing prebuilt tui-web asset'

# Run two independent installs sharing one OpenTUI pool. Hold both copies until
# both installers have observed the miss, without racing release activation.
race="$scratch/opentui-race"
mkdir -p "$race/bin" "$race/pool"
cat >"$race/bin/cp" <<'EOF'
#!/usr/bin/env bash
set -eu
if [[ "$1" == "$RACE_SOURCE" ]]; then
  : >"$RACE_ROOT/ready-$RACE_ID"
  until [[ -f "$RACE_ROOT/ready-1" && -f "$RACE_ROOT/ready-2" ]]; do
    (( SECONDS < 15 )) || exit 1
    sleep 0.05
  done
  # Make the second publish start after the first rename has completed.
  if [[ "$RACE_ID" == 2 ]]; then
    until [[ -f "$RACE_ROOT/1/bin/hya" ]]; do
      (( SECONDS < 15 )) || exit 1
      sleep 0.05
    done
  fi
fi
exec "$REAL_CP" "$@"
EOF
chmod +x "$race/bin/cp"
real_cp=$(command -v cp)
race_pids=()
for id in 1 2; do
  mkdir -p "$race/$id/lib/hya/runtimes"
  ln -s "$race/pool" "$race/$id/lib/hya/runtimes/opentui"
  REAL_CP="$real_cp" RACE_ROOT="$race" RACE_ID="$id" RACE_SOURCE="$good_opentui" PATH="$race/bin:$PATH" \
    HYA_BUN_PATH="$good_bun" HYA_OPENTUI_PATH="$good_opentui" \
    install_into "$race/$id" --bare --version 10.0.1 >"$race/$id.log" 2>&1 &
  race_pids+=("$!")
done
for pid in "${race_pids[@]}"; do
  wait "$pid" || { cat "$race"/*.log >&2; fail 'concurrent OpenTUI installation failed'; }
done
for id in 1 2; do
  [[ -f "$race/ready-$id" ]] || fail 'concurrent copy barrier was not reached'
  cmp "$good_opentui" "$race/$id/lib/hya/current/$opentui_rel" || fail 'concurrent install lost library'
done
[[ $(find "$race/pool" -type d | wc -l) -eq 2 ]] || fail 'nested or leftover OpenTUI runtime directory'
[[ $(find "$race/pool" -name libopentui.so | wc -l) -eq 1 ]] || fail 'duplicate OpenTUI runtime library'

# A damaged pool entry must not become the source of a new runtime with a new hash.
damaged="$scratch/xz-path/lib/hya/current/$opentui_rel"
printf 'truncated' >"$damaged"
out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_PATH="$good_opentui" \
  install_into "$scratch/xz-path" --bare --version 10.0.1 --force 2>&1)" ||
  fail "OpenTUI repair failed: $out"
cmp "$good_opentui" "$damaged" || fail 'truncated OpenTUI runtime reused'
[[ $(find "$scratch/xz-path/lib/hya/runtimes/opentui" -name libopentui.so | wc -l) -eq 1 ]] ||
  fail 'truncated OpenTUI library was copied to another pool entry'

# Standalone HYA_OPENTUI_PATH without sibling package.json synthesizes 0.5.12 package.json.
bare_opentui="$scratch/bare-libopentui.so"
printf 'opentui-marker: bare-file\n' >"$bare_opentui"
out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_PATH="$bare_opentui" \
  install_into "$scratch/xz-bare-opentui" --bare --version 10.0.1 2>&1)" ||
  fail "standalone HYA_OPENTUI_PATH failed: $out"
grep -q 'opentui-marker: bare-file' "$scratch/xz-bare-opentui/lib/hya/current/$opentui_rel" || fail 'standalone OpenTUI not copied'
grep -q '"0.5.12"' "$scratch/xz-bare-opentui/lib/hya/current/lib/hya/tui/node_modules/@opentui/core-linux-x64/package.json" || fail 'standalone OpenTUI missing synthesized package.json'

# Invalid HYA_BUN_PATH or HYA_OPENTUI_PATH fails clearly without touching prefix.
if out="$(HYA_BUN_PATH="$old_bun" HYA_OPENTUI_PATH="$good_opentui" install_into "$scratch/xz-bad-bun" --bare --version 10.0.1 2>&1)"; then
  fail 'wrong-version HYA_BUN_PATH succeeded'
fi
grep -Fq "expected 1.4.2" <<<"$out" || fail "unclear HYA_BUN_PATH version error: $out"
[[ ! -e "$scratch/xz-bad-bun/bin/hya" ]] || fail 'failed HYA_BUN_PATH touched target prefix'

if out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_PATH="$scratch/does-not-exist.so" install_into "$scratch/xz-bad-opentui" --bare --version 10.0.1 2>&1)"; then
  fail 'missing HYA_OPENTUI_PATH succeeded'
fi
grep -Fq 'not a readable file' <<<"$out" || fail "unclear HYA_OPENTUI_PATH error: $out"
[[ ! -e "$scratch/xz-bad-opentui/bin/hya" ]] || fail 'failed HYA_OPENTUI_PATH touched target prefix'

# 2. When both .tar.gz and .tar.xz exist in SHA256SUMS, prefer .tar.xz.
make_release 10.0.2
make_xz_release 10.0.2
(
  cd "$releases/download/v10.0.2"
  sha256 "./hya-10.0.2-$target.tar.gz" "./hya-10.0.2-$target.tar.xz" >SHA256SUMS
)
out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_PATH="$good_opentui" install_into "$scratch/xz-preferred" --bare --version 10.0.2 2>&1)" ||
  fail '.tar.xz preference install failed'
[[ -f "$scratch/xz-preferred/lib/hya/current/lib/hya/tui-web/dist/web/index.html" ]] || fail 'installer did not prefer .tar.xz over .tar.gz'

# 3. .tar.xz install fetching & SHA-256 verifying Bun zip + OpenTUI tgz from local file:// mirrors.
bun_mirror="$scratch/bun-mirror"
mkdir -p "$bun_mirror"
make_bun_zip "$bun_mirror/$bun_zip_name" 1.4.2 from-mirror
bun_zip_sha="$(sha256 "$bun_mirror/$bun_zip_name" | awk '{print $1}')"

opentui_mirror="$scratch/opentui-mirror"
mkdir -p "$opentui_mirror"
opentui_tgz="$opentui_mirror/core-linux-x64-0.5.12.tgz"
make_opentui_tgz "$opentui_tgz" 0.5.12 from-mirror
opentui_tgz_sha="$(sha256 "$opentui_tgz" | awk '{print $1}')"

# Reject Bun zip when checksum does not match the hardcoded official Bun 1.4.2 SHA-256.
if out="$(HYA_BUN_RELEASES_URL="file://$bun_mirror" HYA_OPENTUI_PATH="$good_opentui" install_into "$scratch/xz-bad-hardcoded-sha" --bare --version 10.0.1 2>&1)"; then
  fail 'mismatched hardcoded Bun SHA-256 succeeded'
fi
grep -qi 'checksum mismatch' <<<"$out" || fail "unclear Bun checksum error: $out"
[[ ! -e "$scratch/xz-bad-hardcoded-sha/bin/hya" ]] || fail 'Bun checksum failure touched prefix'

# Reject OpenTUI tgz when checksum does not match the hardcoded official @opentui/core 0.5.12 SHA-256.
if out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_TARBALL_URL="file://$opentui_tgz" install_into "$scratch/xz-bad-opentui-sha" --bare --version 10.0.1 2>&1)"; then
  fail 'mismatched hardcoded OpenTUI SHA-256 succeeded'
fi
grep -qi 'checksum mismatch' <<<"$out" || fail "unclear OpenTUI checksum error: $out"
[[ ! -e "$scratch/xz-bad-opentui-sha/bin/hya" ]] || fail 'OpenTUI checksum failure touched prefix'

# Succeed when mirrored Bun zip + OpenTUI tgz match expected SHA-256.
out="$(HYA_BUN_RELEASES_URL="file://$bun_mirror" HYA_BUN_SHA256="$bun_zip_sha" \
  HYA_OPENTUI_TARBALL_URL="file://$opentui_tgz" HYA_OPENTUI_SHA256="$opentui_tgz_sha" \
  install_into "$scratch/xz-mirror" --bare --version 10.0.1 2>&1)" ||
  fail ".tar.xz install from Bun + OpenTUI mirrors failed: $out"
[[ "$("$scratch/xz-mirror/lib/hya/current/lib/hya/bin/bun" --version)" == '1.4.2' ]] || fail 'mirrored Bun version mismatch'
grep -q 'marker: from-mirror' "$scratch/xz-mirror/lib/hya/current/lib/hya/bin/bun" || fail 'mirrored Bun binary not installed'
grep -q 'opentui-marker: from-mirror' "$scratch/xz-mirror/lib/hya/current/$opentui_rel" || fail 'mirrored OpenTUI library not installed'
[[ -f "$scratch/xz-mirror/lib/hya/current/lib/hya/tui/node_modules/@opentui/core-linux-x64/LICENSE" ]] || fail 'mirrored OpenTUI LICENSE missing'

# Reject OpenTUI tgz whose package.json reports the wrong version.
bad_opentui_tgz="$opentui_mirror/core-linux-x64-0.5.11.tgz"
make_opentui_tgz "$bad_opentui_tgz" 0.5.11 wrong-ver
bad_opentui_sha="$(sha256 "$bad_opentui_tgz" | awk '{print $1}')"
if out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_TARBALL_URL="file://$bad_opentui_tgz" HYA_OPENTUI_SHA256="$bad_opentui_sha" \
  install_into "$scratch/xz-opentui-badver" --bare --version 10.0.1 2>&1)"; then
  fail 'wrong-version mirrored OpenTUI succeeded'
fi
grep -Fq 'expected 0.5.12' <<<"$out" || fail "unclear mirrored OpenTUI version error: $out"

# Reject zip whose extracted Bun binary reports the wrong version.
bad_ver_mirror="$scratch/bun-mirror-badver"
mkdir -p "$bad_ver_mirror"
make_bun_zip "$bad_ver_mirror/$bun_zip_name" 1.4.1 wrong-ver
bad_ver_sha="$(sha256 "$bad_ver_mirror/$bun_zip_name" | awk '{print $1}')"
if out="$(HYA_BUN_RELEASES_URL="file://$bad_ver_mirror" HYA_BUN_SHA256="$bad_ver_sha" HYA_OPENTUI_PATH="$good_opentui" \
  install_into "$scratch/xz-badver" --bare --version 10.0.1 2>&1)"; then
  fail 'wrong-version mirrored Bun succeeded'
fi
grep -Fq 'expected 1.4.2' <<<"$out" || fail "unclear mirrored Bun version error: $out"

# Reject corrupted mirrored Bun zip even when HYA_BUN_SHA256 was set for the uncorrupted archive.
corrupt_mirror="$scratch/bun-mirror-corrupt"
mkdir -p "$corrupt_mirror"
cp "$bun_mirror/$bun_zip_name" "$corrupt_mirror/$bun_zip_name"
printf 'corrupt' >>"$corrupt_mirror/$bun_zip_name"
if out="$(HYA_BUN_RELEASES_URL="file://$corrupt_mirror" HYA_BUN_SHA256="$bun_zip_sha" HYA_OPENTUI_PATH="$good_opentui" \
  install_into "$scratch/xz-corrupt-zip" --bare --version 10.0.1 2>&1)"; then
  fail 'corrupted Bun zip succeeded'
fi
grep -qi 'checksum mismatch' <<<"$out" || fail "unclear corrupted Bun zip error: $out"

# Verify python3 -m zipfile fallback when unzip is absent from PATH.
no_unzip_bin="$scratch/no-unzip-bin"
mkdir -p "$no_unzip_bin"
for tool in sh awk basename cat chmod cp curl cut dirname env grep ln mkdir mktemp mv printf readlink rm sed sha256sum shasum tar tr uname xz; do
  if tool_path="$(command -v "$tool" 2>/dev/null)"; then
    ln -sf "$tool_path" "$no_unzip_bin/$tool"
  fi
done
ln -sf "$(python3 -c 'import sys; print(sys.executable)')" "$no_unzip_bin/python3"
out="$(PATH="$no_unzip_bin" HYA_BUN_RELEASES_URL="file://$bun_mirror" HYA_BUN_SHA256="$bun_zip_sha" \
  HYA_OPENTUI_PATH="$good_opentui" \
  install_into "$scratch/xz-python-zip" --bare --version 10.0.1 2>&1)" ||
  fail "python3 zipfile fallback failed: $out"
[[ "$("$scratch/xz-python-zip/lib/hya/current/lib/hya/bin/bun" --version)" == '1.4.2' ]] || fail 'python3 zipfile Bun version mismatch'

# 4. Reuse existing $prefix Bun + OpenTUI offline across upgrades.
make_xz_release 10.0.3
reuse_prefix="$scratch/xz-reuse"
out="$(HYA_BUN_PATH="$good_bun" HYA_BUN_RELEASES_URL="file://$scratch/missing-bun" \
  HYA_OPENTUI_PATH="$good_opentui" HYA_OPENTUI_TARBALL_URL="file://$scratch/missing-opentui.tgz" \
  install_into "$reuse_prefix" --bare --version 10.0.1 2>&1)" || fail "initial reuse install failed: $out"
out="$(HYA_BUN_RELEASES_URL="file://$scratch/missing-bun" \
  HYA_OPENTUI_TARBALL_URL="file://$scratch/missing-opentui.tgz" \
  install_into "$reuse_prefix" --bare --version 10.0.3 2>&1)" ||
  fail "upgrade did not reuse existing prefix Bun + OpenTUI: $out"
[[ "$("$reuse_prefix/bin/hya" --version)" == 'hya 10.0.3' ]] || fail 'reused upgrade version mismatch'
grep -q 'marker: from-path' "$reuse_prefix/lib/hya/current/lib/hya/bin/bun" || fail 'existing prefix Bun was not reused'
grep -q 'opentui-marker: from-path' "$reuse_prefix/lib/hya/current/$opentui_rel" || fail 'existing prefix OpenTUI was not reused'
[[ "$("$reuse_prefix/lib/hya/previous/bin/hya" --version)" == 'hya 10.0.1' ]] || fail 'upgrade did not preserve previous release'

# A stale current symlink passed by hya update must not bypass the pool digest check.
damaged="$scratch/xz-mirror/lib/hya/current/$opentui_rel"
printf 'truncated' >"$damaged"
out="$(HYA_INSTALL_CURRENT_PREFIX="$reuse_prefix" HYA_REUSE_BUN_PATH="$good_bun" \
  HYA_REUSE_OPENTUI_PATH="$damaged" HYA_OPENTUI_TARBALL_URL="file://$opentui_tgz" HYA_OPENTUI_SHA256="$opentui_tgz_sha" \
  install_into "$scratch/xz-stage-repair" --bare --version 10.0.1 --force 2>&1)" ||
  fail "staging from a damaged pool failed: $out"
grep -q 'opentui-marker: from-mirror' "$scratch/xz-stage-repair/$opentui_rel" ||
  fail 'hya update copied a corrupt runtime from the active release'

# 5. Reuse via HYA_REUSE_BUN_PATH + HYA_REUSE_OPENTUI_PATH (hya update staging) & self-healing fallback on version mismatch.
out="$(HYA_INSTALL_CURRENT_PREFIX="$reuse_prefix" HYA_REUSE_BUN_PATH="$good_bun" \
  HYA_REUSE_OPENTUI_PATH="$good_opentui" \
  HYA_BUN_RELEASES_URL="file://$scratch/missing-bun" \
  HYA_OPENTUI_TARBALL_URL="file://$scratch/missing-opentui.tgz" \
  install_into "$scratch/xz-stage-reuse" --bare --version 10.0.1 2>&1)" ||
  fail "HYA_REUSE_* install failed: $out"
grep -q 'marker: from-path' "$scratch/xz-stage-reuse/lib/hya/bin/bun" || fail 'HYA_REUSE_BUN_PATH binary not copied'
grep -q 'opentui-marker: from-path' "$scratch/xz-stage-reuse/$opentui_rel" || fail 'HYA_REUSE_OPENTUI_PATH library not copied'

out="$(HYA_INSTALL_CURRENT_PREFIX="$reuse_prefix" HYA_REUSE_BUN_PATH="$old_bun" \
  HYA_REUSE_OPENTUI_PATH="$old_opentui" \
  HYA_BUN_RELEASES_URL="file://$bun_mirror" HYA_BUN_SHA256="$bun_zip_sha" \
  HYA_OPENTUI_TARBALL_URL="file://$opentui_tgz" HYA_OPENTUI_SHA256="$opentui_tgz_sha" \
  install_into "$scratch/xz-stage-selfheal" --bare --version 10.0.1 2>&1)" ||
  fail "HYA_REUSE_* self-heal fallback failed: $out"
grep -q 'marker: from-mirror' "$scratch/xz-stage-selfheal/lib/hya/bin/bun" || fail 'HYA_REUSE_BUN_PATH did not fall back to mirror'
grep -q 'opentui-marker: from-mirror' "$scratch/xz-stage-selfheal/$opentui_rel" || fail 'HYA_REUSE_OPENTUI_PATH did not fall back to mirror'

# 6. hya update runs the installed release's installer: the new archive's runtime pins decide
# Bun and OpenTUI, so the current prefix's runtimes on older pins are not reused.
new_bun_mirror="$scratch/bun-mirror-new"
mkdir -p "$new_bun_mirror"
make_bun_zip "$new_bun_mirror/$bun_zip_name" 1.4.3 new-pins
new_opentui_tgz="$opentui_mirror/core-linux-x64-0.5.13.tgz"
make_opentui_tgz "$new_opentui_tgz" 0.5.13 new-pins
cat >"$scratch/runtime-pins.sh" <<EOF
bun_version=1.4.3
opentui_version=0.5.13
bun_asset_for_target() {
  bun_zip=$bun_zip_name bun_entry=$bun_zip_entry
  bun_sha256=$(sha256 "$new_bun_mirror/$bun_zip_name" | awk '{print $1}')
}
opentui_asset_for_target() {
  opentui_pkg=core-linux-x64 opentui_lib=libopentui.so opentui_url=file://$new_opentui_tgz
  opentui_sha256=$(sha256 "$new_opentui_tgz" | awk '{print $1}')
}
EOF
make_xz_release 10.0.4 10.0.4 "$scratch/runtime-pins.sh"
out="$(HYA_INSTALL_CURRENT_PREFIX="$reuse_prefix" HYA_REUSE_BUN_PATH="$reuse_prefix/lib/hya/current/lib/hya/bin/bun" \
  HYA_REUSE_OPENTUI_PATH="$reuse_prefix/lib/hya/current/$opentui_rel" HYA_BUN_RELEASES_URL="file://$new_bun_mirror" \
  install_into "$scratch/xz-new-pins" --bare --version 10.0.4 2>&1)" ||
  fail "install with the archive's runtime pins failed: $out"
[[ "$("$scratch/xz-new-pins/lib/hya/bin/bun" --version)" == '1.4.3' ]] || fail "old-pin Bun was reused: $out"
grep -q 'opentui-marker: new-pins' "$scratch/xz-new-pins/$opentui_rel" || fail "old-pin OpenTUI was reused: $out"

# 7. hya update passes the Sigstore-verified SHA256SUMS in HYA_SHA256SUMS_FILE: the origin's
# SHA256SUMS is never fetched, so an archive replaced together with it fails the checksum.
make_release 10.0.5
cp "$releases/download/v10.0.5/SHA256SUMS" "$scratch/verified-sums"
rm "$releases/download/v10.0.5/SHA256SUMS"
out="$(HYA_SHA256SUMS_FILE="$scratch/verified-sums" install_into "$scratch/verified-sums-ok" --bare --version 10.0.5 2>&1)" ||
  fail "install with HYA_SHA256SUMS_FILE fetched the origin's SHA256SUMS: $out"
make_release 10.0.5 10.0.5 0 10.0.5 1
out="$(HYA_SHA256SUMS_FILE="$scratch/verified-sums" install_into "$scratch/verified-sums-tampered" --bare --version 10.0.5 2>&1)" &&
  fail "installed an archive that does not match HYA_SHA256SUMS_FILE: $out"
grep -q 'checksum mismatch for hya-10.0.5-' <<<"$out" || fail "unexpected failure for a replaced archive: $out"

# 8. Legacy flat install migrates non-destructively into immutable release layout.
legacy_prefix="$scratch/legacy-flat"
mkdir -p "$legacy_prefix/bin" "$legacy_prefix/lib/hya/tui" "$legacy_prefix/lib/hya/bun-adapter/src"
cat >"$legacy_prefix/bin/hya" <<'EOF'
#!/bin/sh
if [ "${1:-}" = --version ]; then printf 'hya 0.63.1\n'; else printf 'legacy\n'; fi
EOF
chmod 755 "$legacy_prefix/bin/hya"
printf 'export const frontendVersion = "0.63.1"\n' >"$legacy_prefix/lib/hya/tui/frontend-version.ts"
printf 'legacy-adapter\n' >"$legacy_prefix/lib/hya/bun-adapter/src/main.ts"
out="$(HYA_BUN_PATH="$good_bun" HYA_OPENTUI_PATH="$good_opentui" \
  install_into "$legacy_prefix" --bare --version 10.0.1 2>&1)" ||
  fail "legacy migration install failed: $out"
[[ "$("$legacy_prefix/bin/hya" --version)" == 'hya 10.0.1' ]] || fail 'migrated bin/hya version mismatch'
[[ "$(readlink "$legacy_prefix/bin/hya")" == '../lib/hya/current/bin/hya' ]] || fail 'migrated bin/hya is not symlink'
[[ "$(readlink "$legacy_prefix/lib/hya/previous")" == 'releases/0.63.1-legacy' ]] || fail 'legacy release not preserved as previous'
[[ "$("$legacy_prefix/lib/hya/previous/bin/hya" --version)" == 'hya 0.63.1' ]] || fail 'legacy previous binary broken'
[[ "$(cat "$legacy_prefix/lib/hya/bun-adapter/src/main.ts")" == 'legacy-adapter' ]] || fail 'legacy migration destroyed flat files needed by draining daemon'

# 9. Standalone installer must not publish a release when a secondary bin/* entry point has a directory conflict.
conflict_prefix="$scratch/bin-conflict"
make_release 9.9.8
make_release 9.9.9
out="$(install_into "$conflict_prefix" --bare --version 9.9.8 2>&1)" || fail "initial 9.9.8 install failed: $out"
cur_before="$(readlink "$conflict_prefix/lib/hya/current")"
rm -f "$conflict_prefix/bin/hya-migration"
mkdir -p "$conflict_prefix/bin/hya-migration"
if out="$(install_into "$conflict_prefix" --bare --version 9.9.9 2>&1)"; then
  fail 'installer succeeded despite directory conflict on bin/hya-migration'
fi
[[ "$("$conflict_prefix/bin/hya" --version)" == 'hya 9.9.8' ]] || fail "failed installer changed active binary: $out"
[[ "$(readlink "$conflict_prefix/lib/hya/current")" == "$cur_before" ]] || fail 'failed installer changed current symlink'
[[ ! -L "$conflict_prefix/lib/hya/previous" ]] || fail 'failed installer unexpectedly created previous symlink'

# 10. Standalone installer must not delete live shipped bundles if backing them up fails before live swap.
backup_prefix="$scratch/bundle-backup-fail"
out="$(HYA_INSTALL_SKIP_PROFILE=1 install_into "$backup_prefix" --version 9.9.8 2>&1)" || fail "initial 9.9.8 non-bare install failed: $out"
live_bundle="$backup_prefix/bundles/hya-coding-extras.hyabundle"
[[ "$(cat "$live_bundle")" == '9.9.8' ]] || fail 'expected 9.9.8 shipped bundle before backup-failure test'
chmod 000 "$live_bundle"
if out="$(HYA_INSTALL_SKIP_PROFILE=1 install_into "$backup_prefix" --version 9.9.9 2>&1)"; then
  chmod 644 "$live_bundle"
  fail 'installer succeeded despite unreadable live shipped bundle during backup'
fi
chmod 644 "$live_bundle"
[[ "$("$backup_prefix/bin/hya" --version)" == 'hya 9.9.8' ]] || fail "backup failure changed active binary: $out"
[[ -f "$live_bundle" && "$(cat "$live_bundle")" == '9.9.8' ]] || fail 'backup failure deleted or corrupted live shipped bundle'

# 11. Standalone installer invalidates stale .last-registry-rollback.json on success, and preserves it on failure.
rb_snap="$conflict_prefix/lib/hya/.last-registry-rollback.json"
printf '{"committed_generation":2,"previous":[]}\n' >"$rb_snap"
if out="$(install_into "$conflict_prefix" --bare --version 9.9.9 2>&1)"; then
  fail 'expected directory conflict failure to preserve rollback snapshot'
fi
[[ -f "$rb_snap" ]] || fail 'failed standalone install deleted existing .last-registry-rollback.json'
rmdir "$conflict_prefix/bin/hya-migration"
out="$(install_into "$conflict_prefix" --bare --version 9.9.9 2>&1)" || fail "9.9.9 install after clearing conflict failed: $out"
[[ ! -e "$rb_snap" ]] || fail 'successful standalone install left stale .last-registry-rollback.json behind'

# 12. Standalone installer must fail BEFORE switching current/previous when .last-registry-rollback.json is a directory.
cur_999="$(readlink "$conflict_prefix/lib/hya/current")"
prev_999="$(readlink "$conflict_prefix/lib/hya/previous")"
mkdir -p "$rb_snap"
if out="$(install_into "$conflict_prefix" --bare --version 9.9.8 2>&1)"; then
  fail 'installer succeeded despite directory at .last-registry-rollback.json'
fi
[[ "$("$conflict_prefix/bin/hya" --version)" == 'hya 9.9.9' ]] || fail "directory at rollback snapshot changed active binary: $out"
[[ "$(readlink "$conflict_prefix/lib/hya/current")" == "$cur_999" ]] || fail 'directory at rollback snapshot changed current symlink'
[[ "$(readlink "$conflict_prefix/lib/hya/previous")" == "$prev_999" ]] || fail 'directory at rollback snapshot changed previous symlink'
rmdir "$rb_snap"

# 13. Standalone installer must fail BEFORE switching current/previous when .last-registry-rollback.json is a FIFO.
mkfifo "$rb_snap"
if out="$(install_into "$conflict_prefix" --bare --version 9.9.8 2>&1)"; then
  rm -f "$rb_snap"
  fail 'installer succeeded despite FIFO at .last-registry-rollback.json'
fi
[[ "$("$conflict_prefix/bin/hya" --version)" == 'hya 9.9.9' ]] || fail "FIFO at rollback snapshot changed active binary: $out"
[[ "$(readlink "$conflict_prefix/lib/hya/current")" == "$cur_999" ]] || fail 'FIFO at rollback snapshot changed current symlink'
[[ "$(readlink "$conflict_prefix/lib/hya/previous")" == "$prev_999" ]] || fail 'FIFO at rollback snapshot changed previous symlink'
rm -f "$rb_snap"

# 14. Running backends on another version are switched to the new release before its bundles
# are installed; one already on it is left alone, and no restart is asked for.
backends=$'default  pid 11  http://127.0.0.1:1  hya 9.9.8  /db\nwork     pid 12  http://127.0.0.1:2  hya 9.9.8  /work/db\nsame     pid 13  http://127.0.0.1:3  hya 9.9.9  /same/db'
handover_prefix="$scratch/handover"
: >"$server_log"
out="$(SERVER_LIST="$backends" SERVER_STATUS_VERSION=9.9.9 install_into "$handover_prefix" --version 9.9.9 2>&1)" ||
  fail "install with running backends failed: $out"
diff -u <(printf '%s\n' '--profile default server upgrade' '--profile work server upgrade' 'bundle install') "$server_log" ||
  fail 'backends were not switched before the profile installation'
! grep -q 'keeps its old version' <<<"$out" || fail "switched backend still asks for a restart: $out"

# An installed release whose backend was left on another version is switched by a re-run.
: >"$server_log"; : >"$profile_log"
out="$(SERVER_LIST="$backends" install_into "$handover_prefix" --version 9.9.9 2>&1)" || fail "re-run with running backends failed: $out"
diff -u <(printf '%s\n' '--profile default server upgrade' '--profile work server upgrade') "$server_log" ||
  fail 're-run did not switch the running backends'

# A backend that cannot be switched stops the install before any bundle reaches it.
: >"$server_log"; : >"$profile_log"
if out="$(SERVER_LIST="$backends" UPGRADE_STATUS=1 install_into "$handover_prefix" --version 9.9.9 --force 2>&1)"; then
  fail 'installer succeeded although a backend stayed on another version'
fi
grep -q 'still runs hya 9.9.8' <<<"$out" || fail "failed switch is unclear: $out"
[[ ! -s "$profile_log" ]] || fail 'profile was installed into a backend on another version'

# A release that cannot list its backends still names the restart.
out="$(SERVER_STATUS_VERSION=9.9.8 install_into "$handover_prefix" --version 9.9.9 --force 2>&1)" || fail "install failed: $out"
grep -q 'keeps its old version' <<<"$out" || fail "restart hint missing for an unswitched backend: $out"

printf 'hya installer contract: ok\n'
