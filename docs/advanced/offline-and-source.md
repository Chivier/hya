# Offline Mirrors & Source Builds

Prepare an offline installation, customize a release, or build Hya from a Git checkout. For a standard online setup, follow [Installation](../getting-started/installation.md).

| What you want to do | Where to start |
| --- | --- |
| Install on a machine without internet access | [Export a bundle mirror](#step-1-export-a-bundle-mirror-on-a-connected-machine) on a connected machine. |
| Use a custom directory or pin a version | [Configure the release installer](#pinning-versions-and-custom-install-directories). |
| Test a branch or build for a platform without a prebuilt release | [Build from source](#3-building-hya-from-source). |

## 1. Air-gapped & offline installation

You need a connected machine to prepare the files and an offline machine to run the installer. A **bundle mirror** contains the packages. Bring the **release archive, installer, and TUI runtimes** separately.

### Step 1: Export a bundle mirror on a connected machine

Use the same Hya version you plan to install. Choose the **destination** platform, even if the machine exporting the mirror uses a different CPU or operating system. Run one example from the directory where you want to create `bundle-mirror/`.

<div class="docs-tabs" data-label="Destination platform">

<div id="linux-x64" data-tab="Linux x64">

Use `x86_64-unknown-linux-gnu` for 64-bit Intel or AMD Linux with glibc.

```sh
hya bundle mirror \
  --profile default \
  --target x86_64-unknown-linux-gnu \
  --out ./bundle-mirror
```

| Runtime | Archive to bring |
| --- | --- |
| Bun 1.4.2 | `bun-linux-x64.zip` or `bun-linux-x64-baseline.zip` for CPUs without AVX2 |
| OpenTUI 0.5.12 | `core-linux-x64-0.5.12.tgz` |

</div>

<div id="linux-arm64" data-tab="Linux ARM64">

Use `aarch64-unknown-linux-gnu` for 64-bit ARM Linux with glibc.

```sh
hya bundle mirror \
  --profile default \
  --target aarch64-unknown-linux-gnu \
  --out ./bundle-mirror
```

| Runtime | Archive to bring |
| --- | --- |
| Bun 1.4.2 | `bun-linux-aarch64.zip` |
| OpenTUI 0.5.12 | `core-linux-arm64-0.5.12.tgz` |

</div>

<div id="mac-arm64" data-tab="Apple silicon">

Use `aarch64-apple-darwin` for macOS on Apple silicon.

```sh
hya bundle mirror \
  --profile default \
  --target aarch64-apple-darwin \
  --out ./bundle-mirror
```

| Runtime | Archive to bring |
| --- | --- |
| Bun 1.4.2 | `bun-darwin-aarch64.zip` |
| OpenTUI 0.5.12 | `core-darwin-arm64-0.5.12.tgz` |

</div>

</div>

The output includes the profile's prebuilt `.hyabundle` archives, index manifests, advisories, and detached Sigstore proofs. Copy the entire directory. For a smaller set, use the same [distribution profile](profiles-and-bundles.md#distribution-profiles-installing-official-bundles) during export and installation.

### Step 2: Stage the release and runtime artifacts

Download [the release installer](https://get.hyagent.ai/install.sh) as `install.sh`. Copy it and the matching files from [Hya releases](https://github.com/chrono-foundry/hya/releases) to your transfer media. The following paths are relative to the media root.

| Path | What to copy |
| --- | --- |
| `install.sh` | The downloaded release installer |
| `bundle-mirror/` | The complete output from Step 1 |
| `releases/download/v<version>/` | `hya-<version>-<target>.tar.xz`, `SHA256SUMS`, and `release-manifest.json` when published |
| `bun/` | The destination's Bun ZIP from [Bun 1.4.2](https://github.com/oven-sh/bun/releases/tag/bun-v1.4.2) |
| `opentui/` | The matching `@opentui/core` platform tarball from Step 1 |

If you already have extracted runtimes, you can bring the Bun executable and OpenTUI library in place of the last two archives. Use the **Local binaries** tab in Step 3.

**Verify the source of your mirror.** The installer checks the release against the mirror's own `SHA256SUMS`. The official GitHub release signature checks performed by `hya update` do not apply to a custom mirror.

<details class="guide-detail">
<summary>Example media layout for Linux x64</summary>

Replace `<version>` with the release number without the leading `v`. The directory name includes `v` and the archive filename omits it.

```text
hya-media/
├── install.sh
├── bundle-mirror/
├── releases/download/v<version>/
│   ├── hya-<version>-x86_64-unknown-linux-gnu.tar.xz
│   ├── SHA256SUMS
│   └── release-manifest.json
├── bun/
│   └── bun-linux-x64.zip
└── opentui/
    └── core-linux-x64-0.5.12.tgz
```

The example assumes AVX2 support. If you are unsure about the destination CPU, bring both Linux x64 Bun ZIPs. The installer chooses the matching archive and checks the pinned runtime digests.

</details>

### Step 3: Run the offline install on the air-gapped host

Open a terminal on the offline machine. Set `MEDIA` to the absolute path of the transferred directory and `HYA_VERSION` to the release number you staged. The values below are examples. Keep this terminal open for the remaining steps.

```sh
MEDIA=/mnt/hya-media
HYA_VERSION=0.68.0
```

<div class="docs-tabs" data-label="Offline runtime source">

<div id="runtime-archives" data-tab="Archives">

Set `OPENTUI_ARCHIVE` to the exact filename from Step 1. The example uses Linux x64. The installer selects the Bun ZIP from the `bun/` directory.

```sh
OPENTUI_ARCHIVE=core-linux-x64-0.5.12.tgz
HYA_RELEASES_URL="file://$MEDIA/releases" \
  HYA_BUN_RELEASES_URL="file://$MEDIA/bun" \
  HYA_OPENTUI_TARBALL_URL="file://$MEDIA/opentui/$OPENTUI_ARCHIVE" \
  sh "$MEDIA/install.sh" --version "$HYA_VERSION" \
    --profile default --registry "file://$MEDIA/bundle-mirror"
```

</div>

<div id="runtime-local" data-tab="Local binaries">

Set the paths to your extracted Bun 1.4.2 executable and OpenTUI 0.5.12 library. Use `libopentui.so` on Linux or `libopentui.dylib` on macOS.

```sh
HYA_RELEASES_URL="file://$MEDIA/releases" \
  HYA_BUN_PATH="$MEDIA/bun/bun" \
  HYA_OPENTUI_PATH="$MEDIA/opentui/libopentui.so" \
  sh "$MEDIA/install.sh" --version "$HYA_VERSION" \
    --profile default --registry "file://$MEDIA/bundle-mirror"
```

</div>

</div>

### Verify the offline installation

Check the installed version and confirm that the selected bundles are present. If a bundle is inactive, inspect its `error` field.

```sh
"$HOME/.local/bin/hya" --version
"$HOME/.local/bin/hya" bundle list --scope user --json
```

<details class="guide-detail">
<summary>Reuse runtimes and reinstall bundles from the mirror</summary>

Hya stores Bun and OpenTUI under `<prefix>/lib/hya/runtimes/`. Later releases can reuse matching runtimes across release directories. If a release changes the pinned versions, stage the matching files before updating.

To install the default bundle collection from the same media, run this command in the terminal where you set `MEDIA`.

```sh
"$HOME/.local/bin/hya" bundle install --profile default \
  --registry "file://$MEDIA/bundle-mirror" -y
```

</details>

## 2. Custom prefixes, version pinning & installer options

By default, `install.sh` installs into `$HOME/.local` (`~/.local/bin/hya` and `~/.local/lib/hya`) and tracks the latest stable release.

### Pinning versions and custom install directories

<div class="docs-tabs" data-label="Release installation">

<div id="release-prefix" data-tab="Custom prefix">

Choose a writable prefix. This example installs the `minimal` bundle collection into `/opt/hya`.

```sh
curl -fsSL https://get.hyagent.ai/install.sh | \
  sh -s -- --prefix /opt/hya --profile minimal
```

</div>

<div id="release-bare" data-tab="Core only">

Use `--bare` to install the binary and runtimes with the eight core tools. This skips registry bundles.

```sh
curl -fsSL https://get.hyagent.ai/install.sh | sh -s -- --bare
```

</div>

<div id="release-pin" data-tab="Pin a version">

Replace the example tag with the release you need. For a new installation, pass `--version` to the downloaded installer.

```sh
curl -fsSL https://get.hyagent.ai/install.sh | sh -s -- --version v0.60.0
```

For an existing installation, use the update command.

```sh
hya update --version v0.60.0
```

</div>

</div>

<details class="guide-detail">
<summary>Update options and rollback</summary>

Choose the operation you need for an existing installation.

| Command | Purpose |
| --- | --- |
| `hya update --rollback` | Return to the previous installed release. |
| `hya update --bundles=compat` | Replace only native bundles that the new Hya can't load. The default also upgrades every installed official bundle. |
| `hya update --force` | Force the update. |
| `hya update --registry https://packages.internal.example/hya` | Use your own bundle registry. |

`hya update` uses `HYA_VERSION` when `--version` is omitted. Pass `--version ''` to select the latest release even when `HYA_VERSION` is set.

Every `hya update` stages into a fresh immutable release directory under `<prefix>/lib/hya/releases/` and verifies daemon handoff **before** flipping the `<prefix>/lib/hya/current` symlink. If a canary daemon handoff or preflight bundle upgrade fails partway through, Hya automatically performs a reverse Tier 2 hot rollback on already-switched daemons and restores `registry.sqlite3` so active sessions and your working installation stay intact. If `hya update` is interrupted before completion, running `hya update` again safely cleans up incomplete `.staging.*` directories while leaving active `current` and `previous` releases untouched.

</details>

### Release installer flags & environment variables

Command-line flags always take precedence over environment variables. `--bare` and `--profile` are mutually exclusive. The release installer's `--profile` selects a bundle collection. The source build script uses that flag for the Cargo build mode.

<div class="docs-tabs" data-label="Release installer options">

<div id="release-flags" data-tab="Installer">

| Flag | Environment variable | Default & behavior |
| --- | --- | --- |
| `--version <VER>` | `HYA_VERSION` | Release tag to install (optional leading `v`). Defaults to latest stable. |
| `--prefix <DIR>` | `HYA_INSTALL_DIR` | Installation prefix (`<DIR>/bin/hya` and `<DIR>/lib/hya`). Defaults to `$HOME/.local`. |
| `--profile <NAME>` | `HYA_PROFILE` | Distribution profile to install (`default`, `minimal`, `providers`, `tui`). Defaults to `default`. |
| `--bare` | `HYA_BARE=1` | Install core binary and runtimes only, skipping bundle bootstrap. |
| `--registry <URL>` | `HYA_REGISTRY_URL` | Bundle registry HTTPS or `file://` URL. Defaults to the official registry. |
| `--force` | — | Reinstall even when the target version is already present in `--prefix`. |
| `-h`, `--help` | — | Show installer usage and exit. |

</div>

<div id="release-mirror" data-tab="Mirror">

| Flag | Environment variable | Default & behavior |
| --- | --- | --- |
| — | `HYA_INSTALL_SKIP_PROFILE=1` | Skip bundle installation (used internally by `hya update`). |
| — | `HYA_REPO` | GitHub release repository (`owner/repo`). Defaults to `chrono-foundry/hya`. |
| — | `HYA_RELEASES_URL` | Base URL serving `latest/download/SHA256SUMS` and `download/v<version>/` archives. Checksum-only: `hya update` checks the Sigstore signature of `SHA256SUMS` only for the official GitHub releases. |
| — | `HYA_SHA256SUMS_FILE` | Local, already verified `SHA256SUMS` used instead of downloading it (`hya update` passes the Sigstore-verified file). |

</div>

<div id="release-runtime" data-tab="Runtimes">

| Flag | Environment variable | Default & behavior |
| --- | --- | --- |
| — | `HYA_BUN_PATH` | Path to a local Bun `1.4.2` binary to copy instead of downloading. |
| — | `HYA_BUN_RELEASES_URL` | Base URL (`https://` or `file://`) serving the `oven-sh/bun` `bun-v1.4.2` zip archive. |
| — | `HYA_OPENTUI_PATH` | Path to a local `@opentui/core` `0.5.12` `libopentui.{so,dylib}` library. |
| — | `HYA_OPENTUI_TARBALL_URL` | URL (`https://` or `file://`) for the `@opentui/core-<target>@0.5.12` `.tgz` tarball. |
| — | `HYA_TARGET` | Override automatic OS/CPU detection with an explicit Rust target triple. |
| — | `TMPDIR` | Temporary staging directory during download and verification (default `/tmp`). |

</div>

</div>

## 3. Building Hya from source

Build from a checkout to develop Hya, test a branch, or target a platform without a prebuilt archive, such as Alpine Linux with musl. The first build needs access to Git, Rust, and Bun dependencies unless you have already staged them.

### Prerequisites

| Requirement | What to prepare |
| --- | --- |
| Git | Clone the repository or use an existing checkout. |
| Rust | Install [rustup](https://rustup.rs) and let `rust-toolchain.toml` select the pinned toolchain. The workspace declares Rust 1.91 as its minimum. |
| Bun | Put [Bun](https://bun.sh) 1.4.2 or later on `PATH`. |
| Native build tools | Install a C toolchain, development headers, `pkg-config`, and ZIP extraction support. |

<details class="guide-detail">
<summary>Install native dependencies on Ubuntu or Debian</summary>

```sh
sudo apt-get install -y build-essential pkg-config libssl-dev unzip
```

</details>

### Clone, build, and install

Start in a new checkout or open the root of an existing one.

```sh
git clone https://github.com/chrono-foundry/hya.git
cd hya
```

Use the repository's `./install.sh` for the build. Its default prefix is `/usr/local`. The examples below use `$HOME/.local` for a user installation.

<div class="docs-tabs" data-label="Source build mode">

<div id="source-release" data-tab="Release">

Build optimized binaries and install the production TUI packages.

```sh
./install.sh --prefix "$HOME/.local"
```

</div>

<div id="source-dev" data-tab="Development">

Choose `dev` for faster incremental builds. The script also accepts `debug` as an alias.

```sh
./install.sh --prefix "$HOME/.local" --profile dev
```

</div>

<div id="source-preview" data-tab="Dry run">

Print the build and staging commands without building or installing. Select **Release** or **Development** when you are ready to install.

```sh
./install.sh --prefix "$HOME/.local" --dry-run
```

</div>

</div>

After a release or development build, verify the binary. To add the default official bundles from the online registry, run the second command.

```sh
"$HOME/.local/bin/hya" --version
"$HOME/.local/bin/hya" bundle install --profile default -y
```

<details class="guide-detail">
<summary>Source installer flags and package staging</summary>

The script builds the Rust binary and stages `tui`, `tui-web`, `tui-sdk`, `bun-adapter`, and `claude-adapter` with frozen Bun lockfiles. It swaps the staged files into your prefix and rolls back on failure.

| Flag | Behavior |
| --- | --- |
| `--prefix <DIR>` | Install into `<DIR>/bin` and `<DIR>/lib/hya`. |
| `--bin-dir <DIR>` | Override the prefix with a directory named `bin`. Hya derives `../lib/hya` beside it. |
| `--profile <MODE>` | Choose `release` (default), `dev`, or `debug`. |
| `--dry-run` | Preview build and installation commands. |

</details>

For TUI live reload and native bundle development, see [Contributing](../developers/contributing.md) and [Native ABI v3](../developers/native-abi.md).
