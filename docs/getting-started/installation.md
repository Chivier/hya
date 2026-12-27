# Installation

Install Hya on Linux, macOS, or Windows with WSL 2. The release installer includes the runtime, so you don't need to install Rust, Node.js, or Bun.

<div class="agent-install">

**For AI agents** · [Read install.md](../../public/install.md)

</div>

## Prepare your terminal

Choose your platform, then keep the same terminal open for the installation steps below.

<div class="docs-tabs" data-label="Operating system">

<div id="install-on-linux" data-tab="Linux">

On **Linux**, use an x86_64 or ARM64 machine with a glibc distribution such as Ubuntu, Debian, Fedora, or Arch. Prebuilt releases don't support musl Linux.

Check for the tools used to download and extract the release. You can use `python3` or `bsdtar` in place of `unzip`.

```sh
command -v curl tar xz unzip
```

</div>

<div id="install-on-macos" data-tab="macOS">

On **macOS**, open Terminal and check the architecture. A native Apple silicon shell prints `arm64`.

```sh
uname -m
```

If you see `x86_64`, check **About This Mac**. On Apple silicon, reopen Terminal without Rosetta. Prebuilt releases aren't available for Intel Macs.

</div>

<div id="install-on-windows-wsl-2" data-tab="Windows (WSL 2)">

On **Windows**, run Hya inside Ubuntu or Debian on WSL 2. If you already use WSL 2, open your Linux terminal. Otherwise, open **PowerShell as Administrator** and install Ubuntu.

```powershell
wsl --install -d Ubuntu
```

Restart Windows if prompted. Create your Linux username and password when Ubuntu opens. In PowerShell, check that the distribution shows version `2`.

```powershell
wsl -l -v
```

**Switch to Ubuntu or Debian for all remaining commands.** Keep projects under `~/code` for faster file watching and Git operations. You can open the WebUI at `http://localhost:3250` in your Windows browser while Hya is running.

</div>

</div>

<div data-linux-packages>

**Ubuntu and Debian, including WSL 2.** If any download or extraction tools are missing, install them first.

```sh
sudo apt update && sudo apt install -y curl tar xz-utils unzip ca-certificates
```

</div>

<a id="install-on-linux-or-macos"></a>

## Install Hya

Run this command in your Linux, macOS, or WSL 2 terminal. To install fewer bundles, [choose a different profile](#choose-a-bundle-profile) instead.

```sh
curl -fsSL https://get.hyagent.ai/install.sh | sh
```

The installer verifies release checksums, installs Hya at `~/.local/bin/hya`, and verifies the official `default` bundles with Sigstore. It doesn't require `sudo` or edit your shell configuration.

## Verify the installation

Check the executable directly in the same shell. These examples use the default install location. If you chose a custom prefix, replace `$HOME/.local` with that prefix.

```sh
"$HOME/.local/bin/hya" --version
"$HOME/.local/bin/hya" bundle list --scope user --json
```

- **Core** — The first command should print a version. For an intentional `--bare` install, this is enough.
- **Bundles** — For a standard install, check that the JSON includes every name in the [default profile](https://raw.githubusercontent.com/chrono-foundry/hya-registry/main/v2/profiles/default.json). For a lightweight install, use the [minimal profile](https://raw.githubusercontent.com/chrono-foundry/hya-registry/main/v2/profiles/minimal.json). Extra user bundles are fine. If a bundle is inactive, read its `error` field before reinstalling.

### Make Hya available on PATH

Run `command -v hya`. If it prints nothing, make the command available in this shell now.

```sh
export PATH="$HOME/.local/bin:$PATH"
```

To keep the change for new interactive shells, add that line once to `~/.zshrc` for Zsh or `~/.bashrc` for Bash. On Windows, edit the file inside WSL 2.

```sh
command -v hya
hya --version
```

Check that the path and version match the installation above. Next, [connect a model](connect-a-model.md) to send your first message. Already connected? Go straight to the [5-Minute Quickstart](quickstart.md).

## Troubleshooting

<details>
<summary>Command not found or the wrong version runs</summary>

If the absolute path works, [check PATH](#make-hya-available-on-path). If `command -v hya` points elsewhere, check for an older installation before changing the search order. In isolated agent shells, use the absolute path for each command.

</details>

<details>
<summary>Missing download or extraction tools</summary>

Check for `curl`, `tar`, `xz` and one of `unzip`, `python3` or `bsdtar`. You also need a checksum utility such as `sha256sum`, `shasum` or `openssl`. See [platform prerequisites](#prepare-your-terminal) for the Ubuntu and Debian package command. Run the installer as your regular user.

</details>

<details>
<summary>Unsupported platform or architecture</summary>

Check `uname -s` and `uname -m` in the target shell. Prebuilt releases support glibc Linux on x86_64 or ARM64 and Apple silicon Macs. On Windows, [use WSL 2](#install-on-windows-wsl-2). For other targets, check [source build requirements](../advanced/offline-and-source.md).

</details>

<details>
<summary>Installer download or registry unavailable</summary>

If only `get.hyagent.ai` is unreachable, fetch the same installer from GitHub Pages.

```sh
curl -fsSL https://chrono-foundry.github.io/hya/install.sh | sh
```

This changes the installer URL only. If release or registry access is blocked, restore access or use an [offline mirror](../advanced/offline-and-source.md). Stop on TLS, signature or checksum errors and investigate the failure before retrying.

</details>

<details>
<summary><strong>Hya</strong> reports a version but the bundle profile failed</summary>

The installer can skip bundle setup when the same core version is already present. After registry access returns, retry just the missing profile. Replace `default` with `minimal` if that was your original choice.

```sh
"$HOME/.local/bin/hya" bundle install --profile default --require-official -y
"$HOME/.local/bin/hya" bundle list --scope user --json
```

[Check the profile again](#verify-the-installation). A successful version check alone cannot confirm that the bundles installed.

</details>

## Choose a bundle profile

By default, the installer sets up the bundles in the `default` profile (model providers, TUI components, subagents, `goal`/`loop`/workflows, and coding tools). If you want a lighter footprint, pass `--profile` or `--bare`:

```sh
# Lightweight coding setup (TUI presets, model providers, and file tools)
curl -fsSL https://get.hyagent.ai/install.sh | sh -s -- --profile minimal

# Minimal 8-tool core runtime only (install bundles later with `hya bundle install`)
curl -fsSL https://get.hyagent.ai/install.sh | sh -s -- --bare
```

| Profile | What gets installed |
| --- | --- |
| `default` | Official first-party bundles (recommended). `hya/hashline` is temporarily deprecated and disabled |
| `minimal` | Core coding extras, TUI presets, and Anthropic/OpenAI/Gemini/Grok providers |
| `--bare` | Core `hya` runtime only, with zero external bundles |

You can install, enable, or switch profiles anytime after installing—see [Profiles & Bundles](../advanced/profiles-and-bundles.md).

> **Air-gapped machines, custom install paths, or building from source?** See [Offline Mirrors & Source Builds](../advanced/offline-and-source.md) for `hya bundle mirror`, installer flags, and local Rust/Bun build steps.

## Update Hya

Upgrade to the latest verified release—with **zero daemon downtime**, immutable versioned release directories (`<prefix>/lib/hya/releases/<version>-<digest>/`), lease-gated cleanup, and instant rollback—by running:

```sh
hya update
```

You can also check, apply, or roll back releases directly from an open TUI session using `/update` (`/update check`, `/update apply`, `/update rollback`).

Need to pin a specific release, control coordinated bundle upgrades, roll back to the previous release, or reinstall cleanly?

```sh
hya update --version v1.0.0                 # Pin or intentionally downgrade to a signed release
hya update --bundles=profile                # Default: also upgrade every installed official bundle
hya update --bundles=compat                 # Only replace ABI-incompatible native bundles
hya update --bundles=all                    # Combine host update + `hya bundle upgrade --all` in one transaction
hya update --no-bundles                     # Core binary + TUI/WebUI only (aborts if native bundles are incompatible)
hya update --rollback                       # Flip back to `previous` with reverse Tier 2 hot handoff
hya update --force                          # Reinstall even if the target version matches the running release
```

By default, `hya update` also upgrades every installed official bundle to its newest compatible release, even when Hya itself is already up to date. This includes bundles you disabled, which stay disabled. If a new release of a bundle requires another bundle, Hya installs that too. Official bundles you haven't installed are not added. Third-party bundles are upgraded only with `--bundles=all`, or when they are native bundles that the new Hya can't load.

If a bundle can't be upgraded, for example because its download fails, it keeps its installed version while Hya and the other bundles are updated. Hya lists these bundles with the reason. Run `hya update` again to retry. The update stops only if the new Hya can't run with the installed version.

Each release lives in its own immutable directory under `<prefix>/lib/hya/releases/`, with `<prefix>/lib/hya/current` and `<prefix>/lib/hya/previous` symlinks and shared content-addressed runtimes under `<prefix>/lib/hya/runtimes/`. Running daemons and active sessions stay pinned to their old release directory (protected by OS `flock` leases) while new sessions launch immediately on the new release; once draining processes finish and exit, old unreferenced releases are garbage-collected automatically.

For official releases, `hya update` verifies `SHA256SUMS` (and `release-manifest.json` when published) before downloading an archive. It requires the keyless Sigstore `messageSignature` (`SHA256SUMS.sigstore.json` / `release-manifest.json.sigstore.json`) that hya's release workflow produces with `cosign sign-blob`. It rejects DSSE provenance attestations and releases published without the signature. To install an unsigned release, use the one-line installer with `--version`.

With no version specified, `hya update` compares the verified release tag with the running Hya version using semantic version precedence. It refuses older releases and selects only an archive for the verified tag. To downgrade intentionally to a signed release, pass `--version <VERSION>`. Mirrors set through `HYA_RELEASES_URL` or `HYA_REPO` use their own `SHA256SUMS` and are checksum-only.

Re-running the one-line installer over an existing installation also updates it. Before it installs the release's bundles, it switches every running daemon to the new release. A daemon of Hya 0.64.0 or newer keeps its sessions and the turns that are running. An older daemon is restarted, which cancels a running turn. If a daemon cannot be switched, the installer stops before it installs any bundle and prints how to continue.

## Retired official bundles

Re-running the release installer, `hya update`, and `hya bundle upgrade --all` (alias: `hya bundle update --all`) check installed, verified official bundles even when Hya is already up to date. Pass a bundle ID instead of `--all` to check and upgrade only that bundle. A bundle is retired only if both its entry in the official index and its manifest are gone. A failed lookup or removal from a profile doesn't count. `--bare`, `--no-bundles`, update checks and rollbacks skip this step.

Hya disables a newly retired bundle in existing profiles and prints a notice. The retirement check never waits for input or removes a bundle. You can act on the notice later:

```sh
hya bundle enable <BUNDLE_ID>   # Keep using it in this profile, including after future updates
hya bundle remove <BUNDLE_ID>   # Remove it for all profiles
```

Hya remembers retirement locally per profile. If the bundle returns, Hya clears that marker without changing your enable/disable choice. A later retirement will trigger a new notice.

## Uninstall

Stop the background server first, then remove the installed binary and runtime directory:

```sh
hya server stop
rm -f  ~/.local/bin/hya
rm -rf ~/.local/lib/hya
```

Your configuration (`~/.config/hya`), session history (`~/.local/state/hya`), and installed bundles (`~/.local/share/hya`) stay untouched in case you reinstall later—delete those folders too if you want a complete wipe.
