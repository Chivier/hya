# Install Hya for the current user

Install the official release with the `default` bundle profile unless the user requested another profile. Verify the result and report any blocked steps. Do not start an interactive session, configure credentials, or change system settings as part of this task.

## 1. Identify the target

- In Windows PowerShell, run `wsl -l -v`. Use an existing Ubuntu or Debian distribution with VERSION 2. Run the remaining steps inside that distribution as the intended Linux user. If none is available, stop and report that WSL 2 setup requires administrator access and may require a restart and first-run account setup.
- In a POSIX shell, check `uname -s`, `uname -m` and `id -un`. Linux and WSL 2 require glibc on x86_64 or ARM64 (aarch64). Check `getconf GNU_LIBC_VERSION` or inspect `ldd --version`. Stop on musl or unknown libc.
- Darwin requires Apple silicon. Under Rosetta, `sysctl -n sysctl.proc_translated` returns 1. Use a native arm64 terminal if possible. Stop on Intel Macs or any unsupported target.

## 2. Check before installing

Use the target user's home directory outside any project. Check `command -v hya` and `"$HOME/.local/bin/hya" --version` if that file exists. Respect custom prefixes and existing installations. If already installed, verify first. Do not upgrade, overwrite, or change a different profile without a request.

For a fresh default install, confirm that HOME is writable and check for HYA_INSTALL_DIR, HYA_VERSION, HYA_PROFILE, HYA_BARE, HYA_REGISTRY_URL, HYA_REPO, HYA_RELEASES_URL and HYA_INSTALL_SKIP_PROFILE overrides. If they conflict with the requested install, stop and report the variable names without exposing values.

Check for `sh`, `curl`, `tar`, `xz`, a ZIP extractor (`unzip`, `python3` or `bsdtar`) and a checksum tool (`sha256sum`, `shasum` or `openssl`). On Ubuntu or Debian, missing dependencies can be installed with `sudo apt update && sudo apt install -y curl tar xz-utils unzip ca-certificates` if system package changes are authorized. Otherwise report what is missing. Never run the Hya installer with sudo.

## 3. Install once

Run this block in the target POSIX shell. Check its exit status before continuing. Downloading first keeps a failed transfer from looking like a successful shell invocation.

```sh
(
  set -eu
  tmpdir=$(mktemp -d)
  trap 'rm -f "$tmpdir/install.sh"; rmdir "$tmpdir"' EXIT
  curl -fsSL --retry 2 https://get.hyagent.ai/install.sh -o "$tmpdir/install.sh"
  test -s "$tmpdir/install.sh"
  sh "$tmpdir/install.sh" --profile default
)
```

Only if the installer download is unreachable, substitute `https://chrono-foundry.github.io/hya/install.sh` for the download URL. Stop on checksum, signature or TLS failures. Do not bypass verification. For an explicitly requested minimal or core-only installation, replace `--profile default` with `--profile minimal` or `--bare` respectively.

## 4. Verify the binary and profile separately

Use the actual install prefix if it differs from the default below. Run each check in the same environment and inspect its output.

```sh
"$HOME/.local/bin/hya" --version
"$HOME/.local/bin/hya" bundle list --scope user --json
```

- A version confirms the core only. For `--bare`, the version suffices. Existing bundles need not be removed.
- For `default`, check every entry in the `bundles` array of the [official default profile](https://raw.githubusercontent.com/chrono-foundry/hya-registry/main/v2/profiles/default.json) against the inventory's `name` fields. For `minimal`, use [the minimal profile](https://raw.githubusercontent.com/chrono-foundry/hya-registry/main/v2/profiles/minimal.json). Compare `version` only for entries pinned as `name@version`. Allow extra user bundles. Report missing entries, pinned version differences and inactive entries with their reasons separately. If the manifest is unavailable, report the profile as unverified. Do not infer success from a fixed count.
- If the core installed but the profile failed, restore registry access and retry only the requested profile with `"$HOME/.local/bin/hya" bundle install --profile default --require-official -y` (substitute `minimal` if requested). Recheck the inventory. The same-version installer can exit successfully without repairing bundles. Never silently fall back to bare mode.

## 5. Check command discovery and report

If the binary works by absolute path but `command -v hya` finds nothing, run `export PATH="$HOME/.local/bin:$PATH"` in the current shell. Check `command -v hya` and `hya --version` again. Use the absolute path for later commands in isolated shells. If another binary shadows this one, report both paths. Only persist PATH changes when requested, without duplicating entries.

Report the platform, executable path, version, requested profile, verification result and PATH scope. If blocked or partially installed, include the failing step and the next recovery action. Omit secrets. Model authentication is a separate task.
