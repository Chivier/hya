# Offline Mirrors & Source Builds

For standard internet-connected machines, see the one-line setup in [Installation](../getting-started/installation.md). This guide covers air-gapped deployments, custom prefixes and version pinning, installer flags, and building Hya from a Git checkout.

---

## 1. Air-gapped & offline installation

Installing Hya onto a machine with no internet access takes two steps: staging the release and bundle artifacts on a connected workstation, then pointing the installer at local `file://` paths on the target host.

### Step 1: Export a bundle mirror on a connected machine

Run `hya bundle mirror` using the same Hya release version as your destination host, specifying the destination's Rust target triple (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, or `aarch64-apple-darwin`):

```sh
hya bundle mirror \
  --profile default \
  --target x86_64-unknown-linux-gnu \
  --out ./bundle-mirror
```

This creates a self-contained static registry directory containing all prebuilt `.hyabundle` archives for that profile and target, along with index manifests, advisories, and detached Sigstore proofs.

### Step 2: Stage the release and runtime artifacts

Copy `install.sh` (from `https://hya.ed-aisys.com/install.sh`), your `./bundle-mirror` directory, and the core release assets onto your transfer drive or internal mirror:

1. **Hya release archive + checksums:** Place `hya-<version>-<target>.tar.xz`, `SHA256SUMS`, and (when published) `release-manifest.json` under `<mirror>/releases/download/v<version>/` (matching GitHub's release directory layout). A mirror is verified against its own `SHA256SUMS` only: the Sigstore check of `SHA256SUMS` and `release-manifest.json` that `hya update` runs applies to the official GitHub releases.
2. **Pinned Bun `1.4.2` and `@opentui/core` `0.5.12`:** Release `.tar.xz` archives keep downloads small by provisioning the TUI's pinned runtimes separately on first install. Supply them in either of two ways:
   - **Official archives (verified against built-in per-target SHA-256 checksums):**
     - Bun `1.4.2` zip from `oven-sh/bun` `bun-v1.4.2` (`bun-linux-x64.zip`, `bun-linux-x64-baseline.zip` for CPUs without AVX2, `bun-linux-aarch64.zip`, or `bun-darwin-aarch64.zip`) via `HYA_BUN_RELEASES_URL`.
     - `@opentui/core` `0.5.12` npm tarball (`core-linux-x64-0.5.12.tgz`, `core-linux-arm64-0.5.12.tgz`, or `core-darwin-arm64-0.5.12.tgz`) via `HYA_OPENTUI_TARBALL_URL`.
   - **Pre-extracted binaries:** Point `HYA_BUN_PATH` to a local Bun `1.4.2` executable and `HYA_OPENTUI_PATH` to a local `libopentui.so` (Linux) or `libopentui.dylib` (macOS).

### Step 3: Run the offline install on the air-gapped host

```sh
HYA_RELEASES_URL=file:///mnt/hya-media/releases \
  HYA_BUN_RELEASES_URL=file:///mnt/hya-media/bun \
  HYA_OPENTUI_TARBALL_URL=file:///mnt/hya-media/opentui/core-linux-x64-0.5.12.tgz \
  sh ./install.sh \
    --version "$HYA_VERSION" \
    --registry file:///mnt/hya-media/bundle-mirror
```

Once Bun and `@opentui/core` are provisioned under `<prefix>/lib/hya/runtimes/`, future offline `hya update` runs automatically reuse both across immutable release directories (`<prefix>/lib/hya/releases/<version>-<digest>/`) without needing them re-staged. You can also install or upgrade bundles directly from your mirror at any time:

```sh
hya bundle install --profile default --registry file:///mnt/hya-media/bundle-mirror -y
```

---

## 2. Custom prefixes, version pinning & installer options

By default, `install.sh` installs into `$HOME/.local` (`~/.local/bin/hya` and `~/.local/lib/hya`) and tracks the latest stable release.

### Pinning versions and custom install directories

```sh
# Install into a shared or custom directory with a minimal bundle profile
curl -fsSL https://hya.ed-aisys.com/install.sh | \
  sh -s -- --prefix /opt/hya --profile minimal

# Install core only (8 core tools, zero registry bundles)
curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --bare

# Upgrade, pin, or roll back an existing installation to an exact release
hya update --version v0.60.0
hya update --rollback

# Control coordinated bundle upgrades or pull from a custom mirror
hya update --bundles=compat
hya update --force
hya update --registry https://packages.internal.example/hya
```

Every `hya update` stages into a fresh immutable release directory under `<prefix>/lib/hya/releases/` and verifies daemon handoff **before** flipping the `<prefix>/lib/hya/current` symlink. If a canary daemon handoff or preflight bundle upgrade fails partway through, Hya automatically performs a reverse Tier 2 hot rollback on already-switched daemons and restores `registry.sqlite3` so active sessions and your working installation stay intact. If `hya update` is interrupted before completion, running `hya update` again safely cleans up incomplete `.staging.*` directories while leaving active `current` and `previous` releases untouched.

`hya update` uses `HYA_VERSION` when `--version` is omitted. Pass `--version ''` to select the latest release even when `HYA_VERSION` is set.

### Release installer flags & environment variables

Command-line flags always take precedence over environment variables. `--bare` and `--profile` are mutually exclusive.

| Flag | Environment variable | Default & behavior |
| --- | --- | --- |
| `--version <VER>` | `HYA_VERSION` | Release tag to install (optional leading `v`). Defaults to latest stable. |
| `--prefix <DIR>` | `HYA_INSTALL_DIR` | Installation prefix (`<DIR>/bin/hya` and `<DIR>/lib/hya`). Defaults to `$HOME/.local`. |
| `--profile <NAME>` | `HYA_PROFILE` | Distribution profile to install (`default`, `minimal`, `providers`, `tui`). Defaults to `default`. |
| `--bare` | `HYA_BARE=1` | Install core binary and runtimes only, skipping bundle bootstrap. |
| `--registry <URL>` | `HYA_REGISTRY_URL` | Bundle registry HTTPS or `file://` URL. Defaults to the official registry. |
| `--force` | — | Reinstall even when the target version is already present in `--prefix`. |
| `-h`, `--help` | — | Show installer usage and exit. |
| — | `HYA_INSTALL_SKIP_PROFILE=1` | Skip bundle installation (used internally by `hya update`). |
| — | `HYA_REPO` | GitHub release repository (`owner/repo`). Defaults to `chrono-foundry/hya`. |
| — | `HYA_RELEASES_URL` | Base URL serving `latest/download/SHA256SUMS` and `download/v<version>/` archives. Checksum-only: `hya update` checks the Sigstore signature of `SHA256SUMS` only for the official GitHub releases. |
| — | `HYA_SHA256SUMS_FILE` | Local, already verified `SHA256SUMS` used instead of downloading it (`hya update` passes the Sigstore-verified file). |
| — | `HYA_BUN_PATH` | Path to a local Bun `1.4.2` binary to copy instead of downloading. |
| — | `HYA_BUN_RELEASES_URL` | Base URL (`https://` or `file://`) serving the `oven-sh/bun` `bun-v1.4.2` zip archive. |
| — | `HYA_OPENTUI_PATH` | Path to a local `@opentui/core` `0.5.12` `libopentui.{so,dylib}` library. |
| — | `HYA_OPENTUI_TARBALL_URL` | URL (`https://` or `file://`) for the `@opentui/core-<target>@0.5.12` `.tgz` tarball. |
| — | `HYA_TARGET` | Override automatic OS/CPU detection with an explicit Rust target triple. |
| — | `TMPDIR` | Temporary staging directory during download and verification (default `/tmp`). |

---

## 3. Building Hya from source

Build from source when you are developing on Hya, testing a branch, or running on a platform without prebuilt glibc/Apple-silicon release binaries (such as Alpine `musl` Linux).

### Prerequisites

- **Git**
- **Rust `1.91+`** via [rustup.rs](https://rustup.rs) (the repository includes a `rust-toolchain.toml` that `cargo` picks up automatically)
- **Bun `1.4.2+`** on `PATH` ([bun.sh](https://bun.sh))
- **C toolchain & headers** (on Ubuntu/Debian: `sudo apt-get install -y build-essential pkg-config libssl-dev unzip`)

### Clone, build, and install

The repository's `./install.sh` builds the `hya` Rust binary, stages the production Bun packages (`tui`, `tui-web`, `tui-sdk`, `bun-adapter`, `claude-adapter`) with frozen lockfiles, and atomically swaps them into your prefix with automatic rollback on failure:

```sh
git clone https://github.com/chrono-foundry/hya.git
cd hya

# Build release binaries and install into ~/.local/bin and ~/.local/lib/hya
./install.sh --prefix "$HOME/.local"

# Install the official first-party bundles from the registry
"$HOME/.local/bin/hya" bundle install --profile default -y
```

Useful `./install.sh` source-build flags:

| Flag | Behavior |
| --- | --- |
| `--prefix <DIR>` | Install into `<DIR>/bin` and `<DIR>/lib/hya` (defaults to `/usr/local`; pass `"$HOME/.local"` for non-root installs). |
| `--bin-dir <DIR>` | Explicit `bin` path (`../lib/hya` is derived next to it); overrides `--prefix`. |
| `--profile release\|dev` | Cargo profile (`release` by default; pass `dev` for fast incremental local builds). |
| `--dry-run` | Print every build and staging command without modifying disk. |

For hacking on Hya internals, running TUI live-reload, or authoring native ABI v3 bundles, see [Contributing](../developers/contributing.md) and [Native ABI v3](../developers/native-abi.md).
