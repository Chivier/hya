# Hya bundles

This workspace builds the first-party, extra, and example bundles in Hya.
`bundle/` in `chrono-foundry/hya` is the canonical source for Hya's
first-party, extra, and example bundles, superseding the archived
[`chrono-foundry/hya-bundles`](https://github.com/chrono-foundry/hya-bundles)
repository (whose historical releases remain preserved for Registry v2
provenance).
Keep `shared/bus-build.rs` relative to this nested workspace. When updating
the sources, check the runtime versions against published history and use the
matching host support for child sessions and tool permissions.

Use `hya bundle search --remote ""` to discover
packages or `hya bundle install hya-extra/jev-model-router -y` to install one.

New releases omit the temporarily deprecated `hya/hashline` override. The
signed catalog keeps its historical versions for older clients. Use the
built-in file tools and exact-text `edit` with `old` and `new`.

## Authoring with hya-bus

Choose the interface that corresponds to the bundle manifest.

- Native bundles import `hya_bus` for registration, host calls and routing.
  Keep Native ABI v3 as the library boundary. Only
  [hya-bus-transport](crates/hya-bus-transport/src/lib.rs) depends directly
  on the wire crate for media constants, decoding and the service model stream.
  Ordinary host calls and broadcast hooks do not need a capability directory.
- JavaScript processes use [ProcessBus](shared/hya-bus-process/README.md)
  over the host's ProcessBus v2 JSON-RPC protocol. Source packages carry a copy
  of the adapter as an asset. The Anthropic build inlines it.
- Resource, agent, command, TUI and MCP-only bundles use the declarative
  manifest. These have no backend entry to register or extra process to start.

The [Goal](tests/hya-bus/README.md) and [Loop](tests/hya-bus/loop-evaluator/README.md)
drivers optionally discover a provider through interface 16. All bundles in a
session's catalog can call each other, so any single installed provider with
the matching schema digest is used and receives the transcript. Installing a
bundle is the trust decision: install only providers that may read it.
Without a provider, the existing hook or model behavior remains. After
selecting a provider, a failed invocation cannot trigger a second delivery through a fallback. Loop keeps
its existing fail-open stop check. Both evaluator fixtures live outside the
official inventory.

## Building the Native ABI v3 workspace

Every official native bundle targets Native ABI v3 only; packaging rejects any
other `abi_version`. The host and SDK come from this same checkout.

Start at the repository root with Python 3.11+, PyYAML, Bun and 7-Zip:

```sh
cargo build --locked -p xtask -p hya-backend
export HYA_BIN="$PWD/target/debug/hya"
XTASK="$PWD/target/debug/xtask"
cd bundle
export CARGO_TARGET_DIR="$PWD/target"
bash scripts/setup-abi-sdk.sh --host .. --xtask "$XTASK" \
  --target "$(rustc -vV | sed -n 's/^host: //p')" --out sdk
python3 scripts/prepare-bus-sdk.py --require-release
python3 scripts/package.py "$XTASK" portable dist
python3 scripts/package.py "$XTASK" native dist .abi-sdk-v3/abi-manifest.json
python3 scripts/check-bus.py dist
python3 scripts/test-process-bundles.py dist
python3 scripts/test-bus-drivers.py .. dist "$(mktemp -d)"
python3 scripts/test-native-v3.py "$HYA_BIN" dist
python3 scripts/test-goal-review.py "$HYA_BIN" dist
python3 scripts/test-loop-review.py "$HYA_BIN" dist
python3 scripts/test-plan-command.py "$HYA_BIN" dist
```

Packaging checks each library's `hya_v3_entry` export and verifies the
archives with `HYA_BIN` when it is set. The real-host suite
uses isolated configuration, a local model, and the same archives it installs.
The host's `bundle verify --conformance` exercises its dedicated ABI
fixture, which exports a tool named `conformance`, a service, a diagnostic
stream, and the SessionStore grant. The shipped bundles use package verification
and the real-host suite to exercise their own interfaces.

### SDK compatibility

Production builds require SDK layout 4, the packaged `hya-bus` crate and the
`binary_driver` entry in `sdk_features`. CI and release builds check the
actual Goal and Loop archives on the host. Both direct binary calls and
ordinary driver invocations must succeed with a grant, fall back or return
a missing provider after revocation, and succeed again after reauthorization.
The JavaScript check needs 7-Zip and Bun. It extracts each process into its
own directory before exercising the installed adapter and reverse calls.

This repository builds only against the layout 4 SDK packaged from the same
checkout. `scripts/setup-abi-sdk.sh` and `scripts/test-bus-drivers.py` run
`prepare-bus-sdk.py --require-release`, which stops with an error for any other
layout or an SDK without `binary_driver`. No job here builds against an older
SDK. Without the flag the script still writes a local `hya-bus` re-export into
an unpacked layout 3 SDK that lacks it, such as the released 0.67.0 SDK, with
directory calls disabled; only `scripts/test-bus-gates.py` uses that path.

Run `scripts/check-bus.py` after both package builds in a single-target output
directory. It matches package IDs, runtime kinds, source directories and
versions to the manifests, checks native dependencies and process assets,
and includes all declarative bundles.

### Multi-agent stream governor defaults

When `hya/multi-agent` starts without an explicit host `[admission].streams`
override, it configures three reserved host stream tiers aligned with the
host's CPU-scaled `StreamGovernorPolicy`:

- **Depth 0 (foreground root sessions):** `64` concurrent provider streams.
- **Depth 1 (child subagents):** `(cpus * 8).clamp(16, 256)`.
- **Depth 2+ (nested subagents):** `(cpus * 6).clamp(12, 128)`.

Any explicit `[admission].streams` configuration in the host `config.toml`
takes precedence over these defaults. On older hosts whose default depth-0 step
limit is lower than `64` (e.g. `steps = [56, ...]`), effective depth-0
concurrency remains bounded by the host's step limit unless `[admission].steps`
is also raised.

## Testing and previewing bundle TUIs

The TUI tests load `@hya/tui-sdk` from the parent workspace. From `bundle/`:

```sh
bun test extra/ examples/mini-agents/tui/ builtin/
```

To see a bundle TUI while you edit it, run `bun run dev` in the hya
checkout's `packages/hya-tui`. It loads every bundle here, reloads a bundle
when you save one of its files, and offers each bundle's
`tui/*.scenario.ts` scenarios on its page. See hya's
`docs/contributing/tui-dev.md`.

## Single-file installation preview

After packaging both lanes, run from `bundle/` with an isolated home:

```sh
python3 scripts/catalog.py dist
export HYA_HOME="$(mktemp -d)"
url="file://$PWD/dist/registry.json"
"$HYA_BIN" bundle search --remote --registry "$url" ""
"$HYA_BIN" bundle install --registry "$url" --profile default -y
```

This preview is local, never official. The v1 snapshot embeds a v2 `index`,
`profiles` keyed by name and `bundles` keyed by ID. Relative artifact URLs
resolve beside the snapshot.

## Releasing bundles

Bump `version` in a bundle's `bundle.yaml` (and its `Cargo.toml`) when you
change it, then merge to main. The rest follows from that:

1. When CI is green on main, [bundle-release.yml](../.github/workflows/bundle-release.yml)
   compares the versions with the newest `bundle-v*` tag. If any differ, it tags
   the commit and starts [release-bundle.yml](../.github/workflows/release-bundle.yml).
2. After the three-platform tests, the publish job waits for one approval in the
   `release-bundles` environment. It then signs the archives, publishes a GitHub
   Release with `--latest=false`, and commits the signed `registry.json` to the
   `catalog` branch, which clients read at
   `https://raw.githubusercontent.com/chrono-foundry/hya/catalog/registry.json`.
   The proof is also kept as `proofs/<sha256>.sigstore.json`, so clients can
   verify a file that a CDN still caches from the previous release.

Only workflows write to the `catalog` branch. Clients check the signature and
refuse a lower revision, so never edit or roll back its files. To undo a
release, publish a newer version.

`scripts/versions.py` stops the two ways to forget a release:

- `versions.py bumped` runs on every PR. It fails when a bundle, or a workspace
  crate that it is built from, changed after its version was published. Tests
  and `README.md` files do not count.
- `versions.py published` runs before a stable host release. It fails while a
  bundle version on that commit is missing from the catalog.

A version is published once. Later releases keep its signed archive and drop
the rebuilt one. New versions require at least the host version in the root
`versions.toml`, because that is the host they were tested on. When a bundle
needs a host that is not released yet, write that version to
`bundle/min-host-version`.

If a publish job fails before it creates the GitHub Release, re-run it. If the
Release exists but the `catalog` branch was not updated, download
`registry.json` and its proof from the Release and run
`GITHUB_REF_NAME=<tag> bash bundle/scripts/publish.sh <directory> registry`.

### Security advisories

Add entries to `advisory-entries.json` and merge. The
[advisory workflow](../.github/workflows/bundle-advisories.yml) tags main as
`advisories-v<integer>`, signs the feed and commits it to the `catalog` branch.
It also runs every week, because clients reject a feed older than 30 days. A
failed run needs attention before that deadline.

### Setup and history

Publication requires the repository variable `BUNDLE_PUBLISH_ENABLED=true` and a
`release-bundles` environment with required reviewers. Publish the advisory feed
before the first bundle release.

The first catalog starts from `history.lock.json`, the releases of the former
registry. Their archives and proofs stay in the releases of the archived
`chrono-foundry/hya-bundles` repository. Regenerate the file from an export of
the registry with
`python3 scripts/archive-history.py /path/to/v2 --out history.lock.json`.

### Test a signed catalog

From this directory `python3 scripts/test-snapshot.py "$HYA_BIN" dist` tests
the default profile with a temporary test root. Add `--bot /path/to/bot
--cache /path/to/.deps` to test the Bot's exact historical pins and cached
offline installation. Fixture proofs must never be published.
