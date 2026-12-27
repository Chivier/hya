---
name: secure-self-update
description: >-
  Use when checking for, installing or rolling back a hya release with `hya update`, including the bundle upgrades that come with it, or when running a hya built from a source checkout. Do not use for installing or upgrading bundles on their own.
---
<!-- Trusted core Skill; its metadata and body are prepared from this bundle. -->

# Update hya

Use this skill to check for, install or roll back a hya release with
`hya update`. To install or upgrade bundles without a hya release, use
`hya bundle` instead.

`hya update --help` lists the options of the installed version. Follow it where
it differs from this skill.

## Update to a release

1. Run `hya update --check` (add `--json` for structured output). It reports the
   current and target versions and whether running daemons can switch without a
   restart. It installs nothing.
2. Run `hya update`.
3. Read the output. It lists the updated bundles, and the bundles that were not
   updated with the reason.
4. Confirm with `hya --version` and `hya server status`.

`hya update` verifies the release, stages it in its own directory under
`<prefix>/lib/hya/releases/`, upgrades bundles, hands running daemons over to
the new version, and only then makes it current. If a step fails before that,
it restores the previous bundles and daemons.

| Option | Effect |
| --- | --- |
| `--version <VERSION>` | Install this signed release. Needed for a downgrade: a plain `hya update` refuses older versions. |
| `--rollback` | Return to the previous installed release and its bundles. |
| `--force` | Reinstall the version that is already installed. |
| `--prefix <DIR>` | Update the installation in another prefix. |
| `--drain-timeout <SECONDS>` | How long to wait for active sessions when a release cannot take over while they run. |

## Bundles

`--bundles` selects which installed bundles are upgraded with hya:

| Mode | Upgrades |
| --- | --- |
| `profile` (default) | Every installed official bundle, also when hya itself is up to date. |
| `compat` | Only native bundles that the new hya cannot load. |
| `all` | Every installed bundle, third-party ones included. |
| `none`, or `--no-bundles` | None. The update stops if an installed native bundle is incompatible. |

Disabled bundles are upgraded too and stay disabled. New prerequisites are
installed. Official bundles that are not installed are not added.

A bundle that cannot be upgraded keeps its version and does not stop the update,
unless the new hya requires a newer version of it. Tell the user which bundles
were left out and why. Run `hya update` again to retry.

## From inside a hya session

Running daemons normally switch without interrupting turns. The current turn
finishes on the old version.

If a daemon can only be restarted, `hya update` refuses to do that from inside a
session, because it would end the session that runs the command. Ask the user to
run `hya update` in another terminal, or `/update apply` in the TUI when idle.
Pass `--allow-restart-in-session` only if the user agrees to the interruption.

## Hard rules

- Official releases must carry a valid Sigstore signature on `SHA256SUMS`, and
  the archive must match its checksum. If verification fails, stop and report
  it. Do not copy archives in by hand or switch to a mirror to get around it:
  mirrors set with `HYA_RELEASES_URL` or `HYA_REPO` are checked by checksum only.
- `hya update` updates only an installed hya. From a source checkout it stops
  and asks for `--prefix`. Use the flow below to run your own build.
- Do not claim that an update happened without the command's own output.

## Run a build from a source checkout

To replace the running daemon with code you changed (no release involved):

1. Build: `cargo build -p hya-backend --bin hya`.
2. Run the checks that prove the change, for example `cargo test -p <crate>`.
3. Run `./target/debug/hya server upgrade`. Active turns finish on the old
   process, and new sessions use the new build.
4. If the upgrade is refused, `./target/debug/hya server restart` starts a fresh
   process. It can interrupt active turns, including this one, so ask first. Hya
   restores interrupted sessions.
5. Check `./target/debug/hya server status`. If startup failed, read
   `./target/debug/hya server logs`, fix the failure, and run
   `./target/debug/hya server start`.

To install a source build instead of only running it, use `./install.sh` at the
root of the checkout.

## References

- Guide: `docs/getting-started/installation.md#update-hya`
- Options: `hya update` in `docs/reference/cli.md`
- Rollback and recovery: `docs/advanced/offline-and-source.md`
