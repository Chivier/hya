#!/bin/sh
# hya release installer: download, verify SHA256SUMS, install into one prefix,
# and install the selected bundle profile. Flags override HYA_* env vars.
set -eu

repo=${HYA_REPO:-chrono-foundry/hya}
releases=${HYA_RELEASES_URL:-https://github.com/$repo/releases}; releases=${releases%/}
version=${HYA_VERSION:-}; prefix=${HYA_INSTALL_DIR:-}
force=0; bare=0; profile_explicit=0
profile=${HYA_PROFILE:-default}; registry_url=${HYA_REGISTRY_URL:-}

usage() {
  cat <<'USAGE'
Usage: install.sh [--version VERSION] [--prefix DIR] [--force]
                  [--bare | --profile NAME] [--registry URL]

Install hya and its runtimes from a release, then install a bundle profile.
  --version VERSION  release to install (`0.47.0`, `v0.47.0`, or prerelease; default: latest)
  --prefix DIR       install into DIR/bin and DIR/lib/hya (default: $HOME/.local)
  --force            reinstall even when this version is already installed
  --bare             install core only (also HYA_BARE=1)
  --profile NAME     distribution profile (HYA_PROFILE; default: default)
  --registry URL     registry or file:// mirror (HYA_REGISTRY_URL)
  -h, --help         show this help
HYA_INSTALL_SKIP_PROFILE=1 skips registry installation for hya update.
HYA_SHA256SUMS_FILE names a local, already verified SHA256SUMS to use instead of
downloading it (hya update passes the Sigstore-verified file).
HYA_BUN_PATH and HYA_BUN_RELEASES_URL override pinned Bun 1.4.2 provisioning.
HYA_OPENTUI_PATH and HYA_OPENTUI_TARBALL_URL override pinned @opentui/core 0.5.12 provisioning.
USAGE
}

say() { printf '%s\n' "$*"; }
die() { printf 'hya-install: %s\n' "$*" >&2; exit 1; }
shell_quote() { printf '%s\n' "$1" | sed 's/[\\`"$]/\\&/g; 1s/^/"/; $s/$/"/'; }

while [ $# -gt 0 ]; do
  case $1 in
    --version) [ $# -ge 2 ] || die "--version needs a value"; version=$2; shift 2 ;;
    --version=*) version=${1#--version=}; shift ;;
    --prefix) [ $# -ge 2 ] || die "--prefix needs a value"; prefix=$2; shift 2 ;;
    --prefix=*) prefix=${1#--prefix=}; shift ;;
    --force) force=1; shift ;;
    --bare) bare=1; shift ;;
    --profile) [ $# -ge 2 ] || die "--profile needs a value"; profile=$2; profile_explicit=1; shift 2 ;;
    --profile=*) profile=${1#--profile=}; profile_explicit=1; shift ;;
    --registry) [ $# -ge 2 ] || die "--registry needs a value"; registry_url=$2; shift 2 ;;
    --registry=*) registry_url=${1#--registry=}; shift ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
done

if [ "$profile_explicit" -eq 1 ]; then
  [ "$bare" -eq 0 ] || die "--bare cannot be combined with --profile"
  [ -n "$profile" ] || die "--profile needs a value"
elif [ "${HYA_BARE:-0}" = 1 ]; then
  bare=1
fi

version=${version#v}
[ -n "$prefix" ] || prefix=${HOME:?HOME is not set; pass --prefix}/.local
prefix=${prefix%/}
[ -n "$prefix" ] || die "the install prefix cannot be /"

detect_target() {
  [ -z "${HYA_TARGET:-}" ] || { printf '%s\n' "$HYA_TARGET"; return; }
  os=$(uname -s); arch=$(uname -m)
  case $os in
    Linux)
      case $arch in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "no hya release for Linux on $arch (x86_64 and aarch64 are published)" ;;
      esac
      ! ldd --version 2>&1 | grep -qi musl || die "hya releases are built for glibc Linux; this system uses musl"
      printf '%s-unknown-linux-gnu\n' "$arch" ;;
    Darwin)
      case $arch in
        arm64 | aarch64) ;;
        x86_64) [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ] || die "no hya release for Intel Macs (Apple silicon is published)" ;;
        *) die "no hya release for macOS on $arch" ;;
      esac
      printf 'aarch64-apple-darwin\n' ;;
    *) die "no hya release for $os (Linux and macOS are published)" ;;
  esac
}

download() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 3 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then wget -q -O "$2" "$1"
  else die "curl or wget is required"; fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print $1}'
  else openssl dgst -sha256 -r "$1" | awk '{print $1}'; fi
}

installed_version() { "$1" --version 2>/dev/null | awk 'NR == 1 { print $NF }'; }
installed_frontend_version() { awk -F '"' '/frontendVersion =/ { print $2; exit }' "$1"; }
bun_version_of() { "$1" --version 2>/dev/null | awk 'NR == 1 { gsub(/\r$/, ""); print $1 }'; }

atomic_symlink_swap() {
  link_path=$1; target_path=$2
  link_dir=$(dirname "$link_path")
  link_base=$(basename "$link_path")
  mkdir -p "$link_dir" || return 1
  tmp_link=$link_dir/.${link_base}.tmp.$$
  rm -f "$tmp_link"
  ln -s "$target_path" "$tmp_link" || return 1
  if mv -Tf "$tmp_link" "$link_path" 2>/dev/null; then
    return 0
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import os, sys; os.replace(sys.argv[1], sys.argv[2])' "$tmp_link" "$link_path" || { rm -f "$tmp_link"; return 1; }
  else
    ln -sfn "$target_path" "$link_path" || { rm -f "$tmp_link"; return 1; }
    rm -f "$tmp_link"
  fi
}

sanitize_component() {
  printf '%s' "$1" | tr -c 'A-Za-z0-9._-' '-'
}

copy_into_legacy_release() {
  src_entry=$1; dst_entry=$2
  if [ -L "$src_entry" ]; then
    cp -P "$src_entry" "$dst_entry"
  elif [ -d "$src_entry" ]; then
    cp -R -p "$src_entry" "$dst_entry"
  else
    ln "$src_entry" "$dst_entry" 2>/dev/null || cp -p "$src_entry" "$dst_entry"
  fi
}

migrate_legacy_prefix_if_needed() {
  [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ] || return 0
  [ ! -L "$prefix/lib/hya/current" ] || return 0
  [ -f "$prefix/bin/hya" ] && [ ! -L "$prefix/bin/hya" ] || return 0
  [ -d "$prefix/lib/hya" ] || return 0

  old_ver=""
  if [ -f "$prefix/lib/hya/tui/frontend-version.ts" ]; then
    old_ver=$(installed_frontend_version "$prefix/lib/hya/tui/frontend-version.ts" || true)
  fi
  if [ -z "$old_ver" ]; then
    old_ver=$(installed_version "$prefix/bin/hya" || true)
  fi
  old_ver=$(sanitize_component "${old_ver:-unknown}")
  legacy_id="${old_ver}-legacy"
  if [ -e "$prefix/lib/hya/releases/$legacy_id" ]; then
    legacy_idx=1
    while [ -e "$prefix/lib/hya/releases/${legacy_id}-${legacy_idx}" ]; do
      legacy_idx=$((legacy_idx + 1))
    done
    legacy_id="${legacy_id}-${legacy_idx}"
  fi
  legacy_stage="$prefix/lib/hya/releases/.staging.migrate.$$"
  rm -rf "$legacy_stage"
  mkdir -p "$legacy_stage/bin" "$legacy_stage/lib/hya"
  migrated_bins=""
  for bin_name in hya hya-migration; do
    if [ -f "$prefix/bin/$bin_name" ] && [ ! -L "$prefix/bin/$bin_name" ]; then
      ln "$prefix/bin/$bin_name" "$legacy_stage/bin/$bin_name" 2>/dev/null || cp -p "$prefix/bin/$bin_name" "$legacy_stage/bin/$bin_name"
      migrated_bins="$migrated_bins $bin_name"
    fi
  done
  for entry in "$prefix/lib/hya"/*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    entry_name=$(basename "$entry")
    case $entry_name in
      releases | runtimes | current | previous) continue ;;
    esac
    copy_into_legacy_release "$entry" "$legacy_stage/lib/hya/$entry_name"
  done
  : >"$legacy_stage/.lease"
  printf '%s\n' "$old_ver" >"$legacy_stage/.complete"
  mv "$legacy_stage" "$prefix/lib/hya/releases/$legacy_id"
  atomic_symlink_swap "$prefix/lib/hya/current" "releases/$legacy_id"
  for bin_name in $migrated_bins; do
    atomic_symlink_swap "$prefix/bin/$bin_name" "../lib/hya/current/bin/$bin_name"
  done
}

extract_archive() {
  case $archive_ext in
    tar.xz)
      if ! tar -xJf "$1" -C "$2"; then
        if ! command -v xz >/dev/null 2>&1; then
          die "cannot extract $archive: xz is required for .tar.xz releases (install xz-utils / xz and retry)"
        fi
        die "failed to extract $archive"
      fi ;;
    tar.gz)
      tar -xzf "$1" -C "$2" || die "failed to extract $archive" ;;
    *)
      die "unsupported archive format: $archive" ;;
  esac
}

# BEGIN runtime pins (shipped as lib/hya/runtime-pins.sh in each release)
bun_version=1.4.2
opentui_version=0.5.12

# .github/actions/setup-bun/action.yml pins the same Bun SHA-256 values.
bun_asset_for_target() {
  case $1 in
    x86_64-unknown-linux-gnu)
      if [ -r /proc/cpuinfo ] && grep -qiw avx2 /proc/cpuinfo; then
        bun_zip=bun-linux-x64.zip
        bun_sha256=36368faef7527875d5ffa52e53cd48021741f2a83eb6208a8dd64068d422a913
        bun_entry=bun-linux-x64/bun
      else
        bun_zip=bun-linux-x64-baseline.zip
        bun_sha256=c678040f14fe0440eb839d37cbd0ce4c051a32da72806ac97de6a6aab6bf728f
        bun_entry=bun-linux-x64-baseline/bun
      fi ;;
    aarch64-unknown-linux-gnu)
      bun_zip=bun-linux-aarch64.zip
      bun_sha256=54328bbc2d9c8e0c9f892c544d66c57a83b84139e34909e5ee81758f1ac8fda7
      bun_entry=bun-linux-aarch64/bun ;;
    aarch64-apple-darwin)
      bun_zip=bun-darwin-aarch64.zip
      bun_sha256=90987a3a16d7db556d886ac3d551e7b6d3edf0a1cf43acaed622e8676be1d12f
      bun_entry=bun-darwin-aarch64/bun ;;
    *)
      die "no pinned Bun $bun_version archive for $1" ;;
  esac
}

opentui_asset_for_target() {
  case $1 in
    x86_64-unknown-linux-gnu)
      opentui_pkg=core-linux-x64
      opentui_lib=libopentui.so
      opentui_url=https://registry.npmjs.org/@opentui/core-linux-x64/-/core-linux-x64-$opentui_version.tgz
      opentui_sha256=38cd9b6be7923c076d778849b75a0ae6a82b571469c1187532022050d3f4dceb ;;
    aarch64-unknown-linux-gnu)
      opentui_pkg=core-linux-arm64
      opentui_lib=libopentui.so
      opentui_url=https://registry.npmjs.org/@opentui/core-linux-arm64/-/core-linux-arm64-$opentui_version.tgz
      opentui_sha256=e5b57c58a1278bfc3e3d6d2b450c6ad4fef6dad599e3957ec1daee70d8914ac8 ;;
    aarch64-apple-darwin)
      opentui_pkg=core-darwin-arm64
      opentui_lib=libopentui.dylib
      opentui_url=https://registry.npmjs.org/@opentui/core-darwin-arm64/-/core-darwin-arm64-$opentui_version.tgz
      opentui_sha256=7e84690918ea2c1c45225dcdefd5c0686422c15e9cbdf87bb6a4756b1dd3da70 ;;
    *)
      die "no pinned @opentui/core $opentui_version archive for $1" ;;
  esac
}
# END runtime pins

extract_bun_from_zip() {
  zip_file=$1; dest=$2; entry=$3
  if command -v unzip >/dev/null 2>&1; then
    unzip -p "$zip_file" "$entry" >"$dest" || die "failed to extract $entry from $bun_zip"
  elif command -v python3 >/dev/null 2>&1; then
    rm -rf "$tmp/bun-extract"
    mkdir -p "$tmp/bun-extract"
    python3 -m zipfile -e "$zip_file" "$tmp/bun-extract" || die "failed to extract $bun_zip with python3"
    [ -f "$tmp/bun-extract/$entry" ] || die "$bun_zip has no $entry"
    mv "$tmp/bun-extract/$entry" "$dest"
  elif command -v bsdtar >/dev/null 2>&1; then
    bsdtar -xOf "$zip_file" "$entry" >"$dest" || die "failed to extract $entry from $bun_zip"
  elif tar --version 2>/dev/null | grep -qi bsdtar; then
    tar -xOf "$zip_file" "$entry" >"$dest" || die "failed to extract $entry from $bun_zip"
  else
    die "unzip, python3, or bsdtar is required to extract $bun_zip"
  fi
}

link_or_copy_bun() {
  src_bun=$1
  mkdir -p "$package_dir/lib/hya/bin"
  if [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
    bun_hash=$(sha256_of "$src_bun" | cut -c1-16)
    rt_id="${bun_version}-${bun_hash}"
    rt_dir="$prefix/lib/hya/runtimes/bun/$rt_id"
    if [ ! -x "$rt_dir/bin/bun" ]; then
      mkdir -p "$rt_dir/bin"
      cp "$src_bun" "$rt_dir/bin/bun.tmp.$$"
      chmod 0755 "$rt_dir/bin/bun.tmp.$$"
      mv -f "$rt_dir/bin/bun.tmp.$$" "$rt_dir/bin/bun"
    fi
    : >>"$rt_dir/.lease"
    rm -f "$package_dir/lib/hya/bin/bun"
    ln -s "../../../../../runtimes/bun/$rt_id/bin/bun" "$package_dir/lib/hya/bin/bun"
  else
    cp "$src_bun" "$package_dir/lib/hya/bin/bun"
    chmod 0755 "$package_dir/lib/hya/bin/bun"
  fi
}

provision_bun() {
  bun_dest=$package_dir/lib/hya/bin/bun
  mkdir -p "$package_dir/lib/hya/bin"
  if [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
    for cand in "$prefix/lib/hya/runtimes/bun/${bun_version}-"*/bin/bun \
      "$prefix/lib/hya/current/lib/hya/bin/bun" \
      "$prefix/lib/hya/bin/bun"; do
      if [ -x "$cand" ] && [ "$(bun_version_of "$cand" || true)" = "$bun_version" ]; then
        link_or_copy_bun "$cand"
        return
      fi
    done
  elif [ -x "$prefix/lib/hya/bin/bun" ] && [ "$(bun_version_of "$prefix/lib/hya/bin/bun" || true)" = "$bun_version" ]; then
    link_or_copy_bun "$prefix/lib/hya/bin/bun"
    return
  fi
  if [ -n "${HYA_BUN_PATH:-}" ]; then
    [ -x "$HYA_BUN_PATH" ] || die "HYA_BUN_PATH ($HYA_BUN_PATH) is not executable"
    got_bun=$(bun_version_of "$HYA_BUN_PATH" || true)
    [ "$got_bun" = "$bun_version" ] || die "HYA_BUN_PATH ($HYA_BUN_PATH) reports Bun version '${got_bun:-none}', expected $bun_version"
    link_or_copy_bun "$HYA_BUN_PATH"
    return
  fi
  if [ -n "${HYA_REUSE_BUN_PATH:-}" ] && [ -x "$HYA_REUSE_BUN_PATH" ] && [ "$(bun_version_of "$HYA_REUSE_BUN_PATH" || true)" = "$bun_version" ]; then
    link_or_copy_bun "$HYA_REUSE_BUN_PATH"
    return
  fi
  bun_asset_for_target "$target"
  bun_expected=$bun_sha256
  bun_releases=${HYA_BUN_RELEASES_URL:-https://github.com/oven-sh/bun/releases/download/bun-v$bun_version}; bun_releases=${bun_releases%/}
  if [ -n "${HYA_BUN_RELEASES_URL:-}" ] && [ -n "${HYA_BUN_SHA256:-}" ]; then
    bun_expected=$HYA_BUN_SHA256
  fi
  say "Downloading Bun $bun_version ($bun_zip)"
  download "$bun_releases/$bun_zip" "$tmp/$bun_zip" || die "could not download $bun_releases/$bun_zip"
  bun_actual=$(sha256_of "$tmp/$bun_zip")
  [ "$bun_actual" = "$bun_expected" ] || die "checksum mismatch for $bun_zip: expected $bun_expected, got $bun_actual"
  extract_bun_from_zip "$tmp/$bun_zip" "$tmp/bun-extracted" "$bun_entry"
  chmod 0755 "$tmp/bun-extracted"
  got_bun=$(bun_version_of "$tmp/bun-extracted" || true)
  [ "$got_bun" = "$bun_version" ] || die "extracted $bun_zip reports Bun version '${got_bun:-none}', expected $bun_version"
  link_or_copy_bun "$tmp/bun-extracted"
}

json_version_of() {
  [ -f "$1" ] || return 1
  awk -F '"' '/"version"[[:space:]]*:/ { for (i = 1; i <= NF; i++) if ($i == "version") { print $(i + 2); exit } }' "$1"
}

copy_opentui_from() {
  src_lib=$1; dst_dir=$2
  src_dir=$(dirname "$src_lib")
  mkdir -p "$dst_dir"
  cp "$src_lib" "$dst_dir/$opentui_lib"
  for meta in "$src_dir"/package.json "$src_dir"/LICENSE* "$src_dir"/AUTHORS* "$src_dir"/PATENTS*; do
    [ -f "$meta" ] || continue
    cp "$meta" "$dst_dir/"
  done
  if [ "$(json_version_of "$dst_dir/package.json" || true)" != "$opentui_version" ]; then
    printf '{"name":"@opentui/%s","version":"%s"}\n' "$opentui_pkg" "$opentui_version" >"$dst_dir/package.json"
  fi
}

reusable_opentui() {
  [ -f "$1" ] && [ -r "$1" ] || return 1
  ot_source_dir=$(CDPATH="" cd -P "$(dirname "$1")" && pwd -P) || return 1
  [ "$(json_version_of "$ot_source_dir/package.json" || true)" = "$opentui_version" ] || return 1
  # A current release or hya update may point back into a damaged pool.
  # Never stage those bytes under a new content hash.
  case "$ot_source_dir" in
    */runtimes/opentui/*)
      ot_source_hash=$(sha256_of "$1" | cut -c1-16)
      [ "${ot_source_dir##*/}" = "${opentui_version}-${opentui_pkg}-$ot_source_hash" ] || return 1
      ;;
  esac
}

link_or_copy_opentui() {
  src_lib=$1
  if [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
    ot_digest=$(sha256_of "$src_lib")
    ot_hash=$(printf '%s' "$ot_digest" | cut -c1-16)
    rt_id="${opentui_version}-${opentui_pkg}-${ot_hash}"
    rt_dir="$prefix/lib/hya/runtimes/opentui/$rt_id"
    mkdir -p "$rt_dir"
    : >>"$rt_dir/.lease"
    if [ ! -f "$rt_dir/$opentui_lib" ] || [ "$(sha256_of "$rt_dir/$opentui_lib")" != "$ot_digest" ] ||
      [ "$(json_version_of "$rt_dir/package.json" || true)" != "$opentui_version" ]; then
      ot_tmp=$(mktemp -d "${rt_dir%/*}/.tmp.XXXXXXXX")
      copy_opentui_from "$src_lib" "$ot_tmp"
      [ "$(sha256_of "$ot_tmp/$opentui_lib")" = "$ot_digest" ] || die "OpenTUI library changed during copy"
      # Directory mv can nest a losing installer's copy inside the winner.
      # Rename individual files on the same filesystem, library last.
      for ot_file in "$ot_tmp"/*; do
        [ "$ot_file" != "$ot_tmp/$opentui_lib" ] || continue
        mv -f "$ot_file" "$rt_dir/${ot_file##*/}"
      done
      mv -f "$ot_tmp/$opentui_lib" "$rt_dir/$opentui_lib"
      rm -rf "$ot_tmp"
      ot_tmp=""
    fi
    mkdir -p "$(dirname "$opentui_dest_dir")"
    rm -rf "$opentui_dest_dir"
    ln -s "../../../../../../../runtimes/opentui/$rt_id" "$opentui_dest_dir"
  else
    copy_opentui_from "$src_lib" "$opentui_dest_dir"
  fi
}

provision_opentui() {
  opentui_asset_for_target "$target"
  opentui_rel=lib/hya/tui/node_modules/@opentui/$opentui_pkg
  opentui_dest_dir=$package_dir/$opentui_rel
  opentui_dest=$opentui_dest_dir/$opentui_lib
  if [ -f "$opentui_dest" ]; then
    return
  fi
  if [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
    for cand in "$prefix/lib/hya/runtimes/opentui/${opentui_version}-${opentui_pkg}-"*/"$opentui_lib" \
      "$prefix/lib/hya/current/$opentui_rel/$opentui_lib" \
      "$prefix/$opentui_rel/$opentui_lib"; do
      if reusable_opentui "$cand"; then
        link_or_copy_opentui "$cand"
        return
      fi
    done
  elif reusable_opentui "$prefix/$opentui_rel/$opentui_lib"; then
    link_or_copy_opentui "$prefix/$opentui_rel/$opentui_lib"
    return
  fi
  if [ -n "${HYA_OPENTUI_PATH:-}" ]; then
    [ -f "$HYA_OPENTUI_PATH" ] && [ -r "$HYA_OPENTUI_PATH" ] || die "HYA_OPENTUI_PATH ($HYA_OPENTUI_PATH) is not a readable file"
    link_or_copy_opentui "$HYA_OPENTUI_PATH"
    return
  fi
  if [ -n "${HYA_REUSE_OPENTUI_PATH:-}" ] && reusable_opentui "$HYA_REUSE_OPENTUI_PATH"; then
    link_or_copy_opentui "$HYA_REUSE_OPENTUI_PATH"
    return
  fi
  opentui_download_url=${HYA_OPENTUI_TARBALL_URL:-$opentui_url}
  opentui_expected=$opentui_sha256
  if [ -n "${HYA_OPENTUI_TARBALL_URL:-}" ] && [ -n "${HYA_OPENTUI_SHA256:-}" ]; then
    opentui_expected=$HYA_OPENTUI_SHA256
  fi
  opentui_tgz=$opentui_pkg-$opentui_version.tgz
  say "Downloading @opentui/$opentui_pkg $opentui_version"
  download "$opentui_download_url" "$tmp/$opentui_tgz" || die "could not download $opentui_download_url"
  opentui_actual=$(sha256_of "$tmp/$opentui_tgz")
  [ "$opentui_actual" = "$opentui_expected" ] || die "checksum mismatch for $opentui_tgz: expected $opentui_expected, got $opentui_actual"
  rm -rf "$tmp/opentui-extract"
  mkdir -p "$tmp/opentui-extract"
  tar -xzf "$tmp/$opentui_tgz" -C "$tmp/opentui-extract" || die "failed to extract $opentui_tgz"
  [ -f "$tmp/opentui-extract/package/$opentui_lib" ] || die "$opentui_tgz has no package/$opentui_lib"
  got_opentui=$(json_version_of "$tmp/opentui-extract/package/package.json" || true)
  [ "$got_opentui" = "$opentui_version" ] || die "$opentui_tgz reports @opentui/$opentui_pkg version '${got_opentui:-none}', expected $opentui_version"
  link_or_copy_opentui "$tmp/opentui-extract/package/$opentui_lib"
}

target=$(detect_target)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/hya-install.XXXXXX")
stage=""; swapping=0; package_dir=""; ot_tmp=""

rollback() {
  pkg_dir=$1; old=$stage/old
  while IFS= read -r name; do
    [ -e "$pkg_dir/bin/$name" ] || rm -f "$prefix/bin/$name" || return 1
    [ ! -e "$old/bin/$name" ] || mv -f "$old/bin/$name" "$prefix/bin/$name" || return 1
  done <"$stage/bin.list"
  while IFS= read -r name; do
    [ -e "$pkg_dir/lib/hya/$name" ] || rm -rf "${prefix:?}/lib/hya/$name" || return 1
    [ ! -e "$old/lib/$name" ] || mv "$old/lib/$name" "$prefix/lib/hya/$name" || return 1
  done <"$stage/lib.list"
  while IFS= read -r name; do
    [ -e "$pkg_dir/bundles/$name" ] || rm -f "$prefix/bundles/$name" || return 1
  done <"$stage/bundles.list"
  for bundle in "$old"/bundles/hya-*.hyabundle; do
    [ -e "$bundle" ] || continue
    mv -f "$bundle" "$prefix/bundles/" || return 1
  done
}

on_exit() {
  status=$1; trap - EXIT
  if [ "$status" -ne 0 ] && [ "$swapping" -eq 1 ]; then
    if (rollback "$package_dir"); then
      printf 'hya-install: restored the previous installation in %s\n' "$prefix" >&2
    else
      printf 'hya-install: rollback failed; the previous installation is in %s\n' "$stage/old" >&2
      stage=""
    fi
  fi
  [ -z "$stage" ] || rm -rf "$stage"
  [ -z "$ot_tmp" ] || rm -rf "$ot_tmp"
  rm -rf "$tmp"
  exit "$status"
}
trap 'on_exit $?' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ -n "$version" ]; then sums_url=$releases/download/v$version/SHA256SUMS; label=v$version
else sums_url=$releases/latest/download/SHA256SUMS; label=latest; fi
if [ -n "${HYA_SHA256SUMS_FILE:-}" ]; then cp "$HYA_SHA256SUMS_FILE" "$tmp/SHA256SUMS"
else download "$sums_url" "$tmp/SHA256SUMS" || die "no hya release $label at $sums_url"; fi

xz_archive=""; xz_expected=""
gz_archive=""; gz_expected=""
while read -r sum name; do
  name=${name#\*}; name=${name#./}
  case $name in
    hya-[0-9]*-"$target".tar.xz)
      if [ -z "$version" ] || [ "$name" = "hya-$version-$target.tar.xz" ]; then
        xz_archive=$name; xz_expected=$sum
      fi ;;
    hya-[0-9]*-"$target".tar.gz)
      if [ -z "$version" ] || [ "$name" = "hya-$version-$target.tar.gz" ]; then
        gz_archive=$name; gz_expected=$sum
      fi ;;
  esac
done <"$tmp/SHA256SUMS"
if [ -n "$xz_archive" ]; then
  archive=$xz_archive; expected=$xz_expected; archive_ext=tar.xz
elif [ -n "$gz_archive" ]; then
  archive=$gz_archive; expected=$gz_expected; archive_ext=tar.gz
else
  die "hya release $label has no archive for $target"
fi
release=${archive#hya-}; release=${release%-"$target.$archive_ext"}

installed_prefix=${HYA_INSTALL_CURRENT_PREFIX:-$prefix}
reinstall=0
if [ -x "$prefix/bin/hya" ] && [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ] &&
  [ "$bare" -eq 0 ] && [ "${HYA_INSTALL_SKIP_PROFILE:-0}" != 1 ]; then
  reinstall=1
fi
check_retired_bundles() {
  [ "$reinstall" -eq 1 ] || return 0
  set -- bundle update --all --retired-only
  if [ -n "$registry_url" ]; then set -- "$@" --registry "$registry_url"; fi
  "$prefix/bin/hya" "$@" </dev/null || say 'Warning: unable to check for retired official bundles'
}
# The bundles installed after this are built for this release, and a backend that still runs
# another hya would load them. Every running backend is therefore switched to this release
# first, keeping its sessions. `hya update` switches its own backends.
hand_over_backends() {
  [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ] || return 0
  "$prefix/bin/hya" server list >"$tmp/servers" 2>/dev/null </dev/null || return 0
  while read -r name word _ _ _ running _; do
    [ "$word" = pid ] && [ "$running" != "$release" ] || continue
    say "Switching the running hya backend ($name) from hya $running to hya $release..."
    "$prefix/bin/hya" --profile "$name" server upgrade </dev/null ||
      die "the hya backend ($name) still runs hya $running, so no bundles were installed. Re-run this installer with --force when its sessions are idle, or restart that backend first: hya --profile $name server restart"
  done <"$tmp/servers"
}
installed_version_file=$installed_prefix/lib/hya/current/lib/hya/tui/frontend-version.ts
if [ ! -f "$installed_version_file" ]; then
  installed_version_file=$installed_prefix/lib/hya/tui/frontend-version.ts
fi
if [ "$force" -eq 0 ] && [ -x "$installed_prefix/bin/hya" ] &&
  [ "$(installed_version "$installed_prefix/bin/hya" || true)" = "$release" ] &&
  { [ ! -f "$installed_version_file" ] || [ "$(installed_frontend_version "$installed_version_file" || true)" = "$release" ]; }; then
  say "hya $release is already installed in $installed_prefix (pass --force to reinstall)"
  hand_over_backends
  check_retired_bundles
  exit 0
fi

say "Downloading hya $release for $target"
download "$releases/download/v$release/$archive" "$tmp/$archive" || die "could not download $releases/download/v$release/$archive"
actual=$(sha256_of "$tmp/$archive")
[ "$actual" = "$expected" ] || die "checksum mismatch for $archive: expected $expected, got $actual"

mkdir -p "$prefix/bin" "$prefix/lib/hya"
if [ -z "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
  mkdir -p "$prefix/lib/hya/releases" "$prefix/lib/hya/runtimes/bun" "$prefix/lib/hya/runtimes/opentui"
  rm -rf "$tmp/extract"
  mkdir -p "$tmp/extract"
  extract_archive "$tmp/$archive" "$tmp/extract"
  [ -d "$tmp/extract/hya-$release-$target" ] || die "$archive has no hya-$release-$target"
  stage=$prefix/lib/hya/releases/.staging.$$
  rm -rf "$stage"
  mv "$tmp/extract/hya-$release-$target" "$stage"
  package_dir=$stage
  [ -f "$package_dir/bin/hya" ] || die "$archive has no hya-$release-$target/bin/hya"
  # The release's own runtime pins win: hya update runs the installer of the release it replaces.
  [ ! -f "$package_dir/lib/hya/runtime-pins.sh" ] || . "$package_dir/lib/hya/runtime-pins.sh"
  for name in bun-adapter tui tui-web; do
    [ -e "$package_dir/lib/hya/$name" ] || die "$archive has no hya-$release-$target/lib/hya/$name"
  done
  if [ ! -x "$package_dir/lib/hya/bin/bun" ]; then
    provision_bun
  fi
  [ -x "$package_dir/lib/hya/bin/bun" ] || die "$archive has no hya-$release-$target/lib/hya/bin/bun"
  provision_opentui
  [ -f "$opentui_dest" ] || die "$archive has no hya-$release-$target/$opentui_rel/$opentui_lib"

  # Verify binary and frontend versions inside staging before touching any live symlink.
  placed=$(installed_version "$package_dir/bin/hya" || true)
  [ "$placed" = "$release" ] || die "the installed hya reports version '${placed:-none}', expected $release"
  if [ -e "$package_dir/bin/hya-migration" ]; then
    placed_migration=$(installed_version "$package_dir/bin/hya-migration" || true)
    [ "$placed_migration" = "$release" ] || die "the installed hya-migration reports version '${placed_migration:-none}', expected $release"
  fi
  version_file=$package_dir/lib/hya/tui/frontend-version.ts
  if [ -f "$version_file" ]; then
    placed_frontend=$(installed_frontend_version "$version_file" || true)
    [ "$placed_frontend" = "$release" ] || die "the installed frontend reports version '${placed_frontend:-none}', expected $release"
  fi

  migrate_legacy_prefix_if_needed

  release_sha=$(printf '%s' "$actual" | cut -c1-8)
  release_id="${release}-${release_sha}"
  if [ -e "$prefix/lib/hya/releases/$release_id" ]; then
    release_id="${release_id}-r$$"
    rel_idx=1
    while [ -e "$prefix/lib/hya/releases/$release_id" ]; do
      release_id="${release}-${release_sha}-r$$-${rel_idx}"
      rel_idx=$((rel_idx + 1))
    done
  fi
  release_dir=$prefix/lib/hya/releases/$release_id
  : >"$package_dir/.lease"
  printf '%s\n' "$release" >"$package_dir/.complete"
  mv "$package_dir" "$release_dir"
  rm -rf "$stage"
  stage=""

  # Preflight entry-point and bundle destination conflicts before publishing `current`/`previous`.
  for bin_path in "$release_dir/bin"/*; do
    [ -e "$bin_path" ] || continue
    bin_name=$(basename "$bin_path")
    if [ -d "$prefix/bin/$bin_name" ] && [ ! -L "$prefix/bin/$bin_name" ]; then
      rm -rf "$release_dir"
      die "cannot replace directory $prefix/bin/$bin_name with symlink to ../lib/hya/current/bin/$bin_name"
    fi
  done
  if [ "$bare" -eq 0 ] && [ -d "$release_dir/bundles" ]; then
    if [ -e "$prefix/bundles" ] && [ ! -d "$prefix/bundles" ]; then
      rm -rf "$release_dir"
      die "cannot install shipped bundles: $prefix/bundles is not a directory"
    fi
    for new_b in "$release_dir"/bundles/hya-*.hyabundle; do
      [ -e "$new_b" ] || continue
      b_name=$(basename "$new_b")
      if [ -d "$prefix/bundles/$b_name" ] && [ ! -L "$prefix/bundles/$b_name" ]; then
        rm -rf "$release_dir"
        die "cannot replace directory $prefix/bundles/$b_name with shipped bundle"
      fi
    done
  fi
  if [ -d "$prefix/bundles" ]; then
    for old_b in "$prefix"/bundles/hya-*.hyabundle; do
      [ -e "$old_b" ] || continue
      if [ -d "$old_b" ] && [ ! -L "$old_b" ]; then
        rm -rf "$release_dir"
        die "cannot replace directory $old_b with shipped bundle"
      fi
    done
  fi
  rb_snap="$prefix/lib/hya/.last-registry-rollback.json"
  if [ -e "$rb_snap" ] || [ -L "$rb_snap" ]; then
    if [ -d "$rb_snap" ] && [ ! -L "$rb_snap" ]; then
      rm -rf "$release_dir"
      die "cannot invalidate rollback snapshot $rb_snap: Is a directory"
    elif [ ! -f "$rb_snap" ] && [ ! -L "$rb_snap" ]; then
      rm -rf "$release_dir"
      die "cannot invalidate rollback snapshot $rb_snap: unsupported file type"
    fi
  fi

  # Snapshot prior links and stage bundle copies before mutating any live path.
  has_old_current=0; old_current=""
  if [ -L "$prefix/lib/hya/current" ]; then
    has_old_current=1
    old_current=$(readlink "$prefix/lib/hya/current")
  fi
  has_old_previous=0; old_previous=""
  if [ -L "$prefix/lib/hya/previous" ]; then
    has_old_previous=1
    old_previous=$(readlink "$prefix/lib/hya/previous")
  fi

  pub_bak="$prefix/lib/hya/.hya-pub-bak.$$"
  rm -rf "$pub_bak"
  mkdir -p "$pub_bak/bin" "$pub_bak/bundles"
  staged_bundles_dir="$prefix/bundles/.hya-bundle-stage.$$"
  rm -rf "$staged_bundles_dir"
  links_modified=0
  bundles_modified=0
  rb_snap_removed=0
  rb_snap_kind=""
  rb_snap_target=""

  restore_immutable_pub() {
    if [ "$rb_snap_removed" -eq 1 ]; then
      case $rb_snap_kind in
        file) mv -f "$pub_bak/last-registry-rollback.json" "$rb_snap" 2>/dev/null || true ;;
        symlink) atomic_symlink_swap "$rb_snap" "$rb_snap_target" 2>/dev/null || true ;;
      esac
    fi
    if [ "$links_modified" -eq 1 ]; then
      if [ "$has_old_current" -eq 1 ]; then
        atomic_symlink_swap "$prefix/lib/hya/current" "$old_current" 2>/dev/null || true
      else
        rm -f "$prefix/lib/hya/current" 2>/dev/null || true
      fi
      if [ "$has_old_previous" -eq 1 ]; then
        atomic_symlink_swap "$prefix/lib/hya/previous" "$old_previous" 2>/dev/null || true
      else
        rm -f "$prefix/lib/hya/previous" 2>/dev/null || true
      fi
    fi
    for b_meta in "$pub_bak/bin"/*.state; do
      [ -e "$b_meta" ] || continue
      b_name=$(basename "$b_meta" .state)
      b_kind=$(sed -n '1p' "$b_meta")
      case $b_kind in
        absent) rm -f "$prefix/bin/$b_name" 2>/dev/null || true ;;
        symlink)
          b_target=$(sed -n '2p' "$b_meta")
          atomic_symlink_swap "$prefix/bin/$b_name" "$b_target" 2>/dev/null || true
          ;;
        file)
          mv -f "$pub_bak/bin/$b_name.file" "$prefix/bin/$b_name" 2>/dev/null || true
          ;;
      esac
    done
    if [ "$bundles_modified" -eq 1 ] && [ -d "$prefix/bundles" ]; then
      for cur_b in "$prefix"/bundles/hya-*.hyabundle; do
        [ -e "$cur_b" ] || continue
        rm -f "$cur_b" 2>/dev/null || true
      done
      for bak_b in "$pub_bak/bundles"/hya-*.hyabundle; do
        [ -e "$bak_b" ] || continue
        mv -f "$bak_b" "$prefix/bundles/$(basename "$bak_b")" 2>/dev/null || true
      done
    fi
    rm -rf "$staged_bundles_dir" "$pub_bak" "$release_dir" 2>/dev/null || true
  }

  pub_ok=1
  if [ "$bare" -eq 0 ] && [ -d "$release_dir/bundles" ]; then
    mkdir -p "$prefix/bundles" "$staged_bundles_dir" || pub_ok=0
    if [ "$pub_ok" -eq 1 ]; then
      for new_b in "$release_dir"/bundles/hya-*.hyabundle; do
        [ -e "$new_b" ] || continue
        cp -f "$new_b" "$staged_bundles_dir/$(basename "$new_b")" || { pub_ok=0; break; }
      done
    fi
  fi
  if [ "$pub_ok" -eq 1 ] && [ -d "$prefix/bundles" ]; then
    for old_b in "$prefix"/bundles/hya-*.hyabundle; do
      [ -e "$old_b" ] || continue
      cp -p "$old_b" "$pub_bak/bundles/$(basename "$old_b")" || { pub_ok=0; break; }
    done
  fi
  if [ "$pub_ok" -eq 1 ]; then
    if [ -L "$rb_snap" ]; then
      rb_snap_kind=symlink
      rb_snap_target=$(readlink "$rb_snap") || pub_ok=0
    elif [ -f "$rb_snap" ]; then
      rb_snap_kind=file
      cp -p "$rb_snap" "$pub_bak/last-registry-rollback.json" || pub_ok=0
    fi
  fi

  if [ "$pub_ok" -eq 1 ]; then
    for bin_path in "$release_dir/bin"/*; do
      [ -e "$bin_path" ] || continue
      bin_name=$(basename "$bin_path")
      dst_bin="$prefix/bin/$bin_name"
      exp_target="../lib/hya/current/bin/$bin_name"
      if [ -L "$dst_bin" ]; then
        cur_target=$(readlink "$dst_bin")
        if [ "$cur_target" = "$exp_target" ]; then
          continue
        fi
        printf 'symlink\n%s\n' "$cur_target" >"$pub_bak/bin/$bin_name.state" || { pub_ok=0; break; }
      elif [ -e "$dst_bin" ]; then
        cp -p "$dst_bin" "$pub_bak/bin/$bin_name.file" && printf 'file\n' >"$pub_bak/bin/$bin_name.state" || { pub_ok=0; break; }
      else
        printf 'absent\n' >"$pub_bak/bin/$bin_name.state" || { pub_ok=0; break; }
      fi
      atomic_symlink_swap "$dst_bin" "$exp_target" || { pub_ok=0; break; }
    done
  fi

  if [ "$pub_ok" -eq 1 ]; then
    links_modified=1
    if [ "$has_old_current" -eq 1 ] && [ "$old_current" != "releases/$release_id" ]; then
      atomic_symlink_swap "$prefix/lib/hya/previous" "$old_current" || pub_ok=0
    fi
  fi
  if [ "$pub_ok" -eq 1 ]; then
    atomic_symlink_swap "$prefix/lib/hya/current" "releases/$release_id" || pub_ok=0
  fi

  if [ "$pub_ok" -eq 1 ]; then
    if [ "$bare" -eq 0 ] && [ -d "$release_dir/bundles" ]; then
      bundles_modified=1
      for old_b in "$prefix"/bundles/hya-*.hyabundle; do
        [ -e "$old_b" ] || continue
        rm -f "$old_b" || { pub_ok=0; break; }
      done
      if [ "$pub_ok" -eq 1 ]; then
        for staged_b in "$staged_bundles_dir"/hya-*.hyabundle; do
          [ -e "$staged_b" ] || continue
          mv -f "$staged_b" "$prefix/bundles/$(basename "$staged_b")" || { pub_ok=0; break; }
        done
      fi
    elif [ -d "$prefix/bundles" ]; then
      bundles_modified=1
      for old_b in "$prefix"/bundles/hya-*.hyabundle; do
        [ -e "$old_b" ] || continue
        rm -f "$old_b" || { pub_ok=0; break; }
      done
    fi
  fi

  if [ "$pub_ok" -eq 1 ] && { [ -e "$rb_snap" ] || [ -L "$rb_snap" ]; }; then
    rm -f "$rb_snap" && rb_snap_removed=1 || pub_ok=0
  fi

  if [ "$pub_ok" -ne 1 ]; then
    restore_immutable_pub
    die "failed to publish release $release_id into $prefix"
  fi
  rm -rf "$staged_bundles_dir" "$pub_bak"
else
  stage=$prefix/.hya-install.$$
  mkdir -p "$stage/new" "$stage/old/bin" "$stage/old/lib" "$stage/old/bundles"
  extract_archive "$tmp/$archive" "$stage/new"
  package_dir=$stage/new/hya-$release-$target
  [ -f "$package_dir/bin/hya" ] || die "$archive has no hya-$release-$target/bin/hya"
  # The release's own runtime pins win: hya update runs the installer of the release it replaces.
  [ ! -f "$package_dir/lib/hya/runtime-pins.sh" ] || . "$package_dir/lib/hya/runtime-pins.sh"
  for name in bun-adapter tui tui-web; do
    [ -e "$package_dir/lib/hya/$name" ] || die "$archive has no hya-$release-$target/lib/hya/$name"
  done
  if [ ! -x "$package_dir/lib/hya/bin/bun" ]; then
    provision_bun
  fi
  [ -x "$package_dir/lib/hya/bin/bun" ] || die "$archive has no hya-$release-$target/lib/hya/bin/bun"
  provision_opentui
  [ -f "$opentui_dest" ] || die "$archive has no hya-$release-$target/$opentui_rel/$opentui_lib"
  (cd "$package_dir/bin" && for name in *; do [ -e "$name" ] && printf '%s\n' "$name" || true; done) >"$stage/bin.list"
  (cd "$package_dir/lib/hya" && for name in *; do [ -e "$name" ] && printf '%s\n' "$name" || true; done) >"$stage/lib.list"
  if [ "$bare" -eq 0 ] && [ -d "$package_dir/bundles" ]; then
    (cd "$package_dir/bundles" && for name in hya-*.hyabundle; do [ -e "$name" ] && printf '%s\n' "$name" || true; done)
  fi >"$stage/bundles.list"
  [ ! -s "$stage/bundles.list" ] || mkdir -p "$prefix/bundles"

  swapping=1
  while IFS= read -r name; do
    [ ! -e "$prefix/bin/$name" ] || mv -f "$prefix/bin/$name" "$stage/old/bin/$name"
    mv -f "$package_dir/bin/$name" "$prefix/bin/$name"
  done <"$stage/bin.list"
  while IFS= read -r name; do
    [ ! -e "$prefix/lib/hya/$name" ] || mv "$prefix/lib/hya/$name" "$stage/old/lib/$name"
    mv "$package_dir/lib/hya/$name" "$prefix/lib/hya/$name"
  done <"$stage/lib.list"
  if [ -f "$package_dir/release-manifest.json" ]; then
    mv -f "$package_dir/release-manifest.json" "$prefix/release-manifest.json"
  fi
  for bundle in "$prefix"/bundles/hya-*.hyabundle; do
    [ -e "$bundle" ] || continue
    mv -f "$bundle" "$stage/old/bundles/"
  done
  while IFS= read -r name; do
    mv -f "$package_dir/bundles/$name" "$prefix/bundles/$name"
  done <"$stage/bundles.list"

  placed=$(installed_version "$prefix/bin/hya" || true)
  [ "$placed" = "$release" ] || die "the installed hya reports version '${placed:-none}', expected $release"
  if grep -Fx hya-migration "$stage/bin.list" >/dev/null 2>&1; then
    placed_migration=$(installed_version "$prefix/bin/hya-migration" || true)
    [ "$placed_migration" = "$release" ] || die "the installed hya-migration reports version '${placed_migration:-none}', expected $release"
  fi
  version_file=$prefix/lib/hya/tui/frontend-version.ts
  if [ -n "${HYA_INSTALL_CURRENT_PREFIX:-}" ] || [ -f "$version_file" ]; then
    placed_frontend=$(installed_frontend_version "$version_file" || true)
    [ "$placed_frontend" = "$release" ] || die "the installed frontend reports version '${placed_frontend:-none}', expected $release"
  fi
  swapping=0
fi

if [ -n "${HYA_INSTALL_CURRENT_PREFIX:-}" ]; then
  say "Staged hya $release for $installed_prefix"
  exit 0
fi
say "Installed hya $release to $prefix/bin/hya"
hand_over_backends
check_retired_bundles
if [ "$bare" -eq 0 ] && [ "${HYA_INSTALL_SKIP_PROFILE:-0}" != 1 ]; then
  say "Installing hya bundle profile '$profile'..."
  if [ -z "$registry_url" ]; then set -- bundle install --profile "$profile" --require-official -y
  else set -- bundle install --profile "$profile" -y --registry "$registry_url"; fi
  if ! "$prefix/bin/hya" "$@"; then
    printf '%s\n' "hya-install: profile installation failed. Hya core is installed at $prefix/bin/hya." >&2
    printf 'Retry when the registry is reachable:\n  %s bundle install --profile %s' \
      "$(shell_quote "$prefix/bin/hya")" "$(shell_quote "$profile")" >&2
    if [ -n "$registry_url" ]; then printf ' -y --registry %s' "$(shell_quote "$registry_url")" >&2
    else printf ' --require-official -y' >&2; fi
    printf '\nOr re-run the installer with --force --bare or with --force and HYA_REGISTRY_URL=file:///path/to/mirror.\n' >&2
    exit 1
  fi
fi

real_bin=$(cd "$prefix/bin" && pwd -P); on_path=0; old_ifs=$IFS; IFS=:; set -f
for dir in ${PATH:-}; do
  [ -n "$dir" ] && [ "$(cd "$dir" 2>/dev/null && pwd -P)" = "$real_bin" ] && on_path=1 || true
done
set +f; IFS=$old_ifs
[ "$on_path" -eq 1 ] || say "Add $prefix/bin to PATH, for example: export PATH=\"$prefix/bin:\$PATH\""
# Only a release without `hya server list` leaves a backend on another version.
if status=$("$prefix/bin/hya" server status 2>/dev/null </dev/null); then
  case $status in
    *"version  $release"*) ;;
    *) say "The running hya backend keeps its old version until you run: hya server restart" ;;
  esac
fi
