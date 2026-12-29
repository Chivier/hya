# Profiles, Bundles & REPL Mode

Choose which packages to install, keep settings and sessions separate, and control how Hya calls tools.

| What you want to do | Where to start |
| --- | --- |
| Install an official set of packages | [Distribution profiles](#distribution-profiles-installing-official-bundles) |
| Keep review and development sessions separate | [Configuration profiles](#configuration-profiles-profilestoml) |
| Add a provider, skill, or command | [Manage bundles](#2-managing-hyabundle-packages) |
| Try a different set of tools for one run | [Per-run selection](#3-per-run-bundle-selection---bundles) |
| Combine multiple tool calls in TypeScript | [REPL Mode](#4-programmatic-repl-mode-toolscodemode) |

## 1. Distribution profiles vs Configuration profiles

**The position of `--profile` matters.** After `bundle install` or `bundle mirror`, it selects a package collection. Before a subcommand, it selects the settings and session history for that run.

| Profile type | Example | Effect |
| --- | --- | --- |
| Distribution | `hya bundle install --profile minimal -y` | Install the registry's `minimal` collection. |
| Configuration | `hya --profile review` | Start Hya with the settings and history for `review`. |

### Distribution profiles (installing official bundles)

Choose one collection to install. You can add packages later without reinstalling the Hya binary. The registry defines each collection in `/v2/profiles/<name>.json`. User packages go to `~/.local/share/hya/bundles/`.

<div class="docs-tabs" data-label="Distribution profile">

<div id="dist-default" data-tab="Default">

Start here for everyday development. The default set includes the coding tools, TUI, model providers, workspace files, networking, subagents, and goal and loop automation.

```sh
hya bundle install --profile default -y
```

<details class="guide-detail">
<summary>What the default collection includes</summary>

**21** official first-party bundles (core agents/skills/commands, TUI components, Anthropic/Google/OpenAI/Grok providers + OpenAI OAuth, coding extras, workspace files, multi-agent, network, agent channels, goal, loop, plan, compaction, session title, direct shell, and auto review).

`hya/hashline` is temporarily deprecated and disabled, including for existing installations. The built-in file tools remain available without a bundle.

`hya/workflow` was removed, and an installed copy no longer loads after you update Hya. Use [scripts for multi-stage work](../guide/subagents-and-workflows.md#multi-stage-work-with-scripts).

</details>

</div>

<div id="dist-minimal" data-tab="Minimal">

Install the core agents, skills, commands, TUI components, coding extras, workspace files, and all four provider bundles with OpenAI OAuth.

```sh
hya bundle install --profile minimal -y
```

</div>

<div id="dist-providers" data-tab="Providers">

Install the Anthropic, Google, OpenAI, and Grok provider bundles plus OpenAI OAuth.

```sh
hya bundle install --profile providers -y
```

</div>

<div id="dist-tui" data-tab="TUI">

Install the core agents, skills, commands, and `hya/basic-tui-components`.

```sh
hya bundle install --profile tui -y
```

</div>

</div>

### Configuration profiles (`profiles/*.toml`)

A named profile stores settings that differ from your base `config.toml`. To create a profile for code review, save the example below as `~/.config/hya/profiles/review.toml`, then validate it before starting a session.

<div class="docs-tabs" data-label="Configuration profile steps">

<div id="profile-create" data-tab="Create">

This example enables REPL Mode and disables web fetching for the review profile. It uses the `review` preset from `permissions.toml`. Define that [permission preset](../guide/projects-and-permissions.md#rules-file) first or omit the `permission_preset` line. Replace the model IDs with models you have configured.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/profile.json
description = "Strict read-heavy code review profile with REPL Mode enabled"
extends = "default"
permission_preset = "review"
reasoning = "high"

[roles]
reviewer = ["anthropic/claude-opus-4-6#high", "openai/gpt-5"]

[agents.hya-main]
model = "@reviewer"

[tools.code]
mode = "with_tools"

[bundles."hya/network".webfetch]
enabled = false
```

</div>

<div id="profile-check" data-tab="Validate">

List the available profiles and inspect the inheritance chain for `review`.

```sh
hya profile list
hya profile show review
```

Validate the configuration, then check the effective settings and where each value came from.

```sh
hya --profile review config validate
hya --profile review config show --effective
```

</div>

<div id="profile-launch" data-tab="Run">

Open an interactive session with the saved profile.

```sh
hya --profile review
```

For a [headless run](automation.md), set `HYA_PROFILE` for the command.

```sh
HYA_PROFILE=review hya exec "Review staged changes against main"
```

</div>

</div>

<details class="guide-detail">
<summary>Which settings take precedence?</summary>

Profile files accept the settings in `config.toml` except `schema_version` and `profile`. They also accept `description` and `extends`. An inheritance chain can be up to eight levels deep.

Hya applies the following sources from lowest to highest priority.

1. User `config.toml`.
2. The `extends` chain and selected profile.
3. Trusted Project files `.hya/config.toml` and `.hya/config.local.toml`.
4. Environment variables including `HYA_PROFILE`.
5. Command-line flags including `--profile`.

</details>

### Set up a profile from a bundle

Some bundles declare a dedicated profile. If `bot.hyabundle` declares `bot`, this user-scope install creates `profiles/bot.toml` beside the active `config.toml`. Hya preserves existing profile files.

```sh
hya bundle install ./bot.hyabundle --profile-setup -y
```

Interactive installs offer setup. With `-y` alone, Hya prints a hint. In a batch, `--profile-setup` applies to every user-scope bundle that declares a profile.

<details class="guide-detail">
<summary>Bundle manifest and generated profile settings</summary>

A bundle can declare a dedicated configuration profile in `bundle.yaml`:

```yaml
profile:
  name: bot
  description: Background assistant
  default_agent: bot-agent
  config:
    poll_secs: 30
services:
  run_in: server
```

The generated file uses the optional `description` and `default_agent` at the
top level and writes `config` under `[bundles."<bundle id>"]`. The profile name
must be a valid configuration profile other than `default`. The bundle defaults
to enabled in `bot`, including when you create that profile yourself. To enable
it in another profile, run `hya --profile work bundle enable <bundle-id>`.
To run its server, use `hya --profile bot server start`.

For a bundle command, place `--profile` and any `--config` override before the
bundle subcommand, as in `hya --profile bot bot-run`. You can also select the
configuration profile with `HYA_PROFILE=bot`. If the command is available in
another dedicated profile, Hya lists that profile and the command to run.

For native bundles with the `services` capability, `services.run_in: server`
limits service startup to the server. The default is `all`, which also allows
services to start in short-lived CLI processes. Drivers and APIs remain
callable when the bundle is enabled in the active profile.

</details>

<details class="guide-detail">
<summary>Project installs, upgrades, and profile removal</summary>

Project-scope installs and removals leave the user's profile files alone.
Create a project bundle's dedicated profile with `hya profile create <name>`
if you need it.

When a user-scope bundle is removed or an upgrade drops or renames its
dedicated profile, Hya removes the old profile file only if it exactly matches
the contents generated from the old manifest and no installed user-scope
bundle still declares the profile. The profile's state directory and session
history are preserved.

</details>

### One server and session history per profile

Each configuration profile has its own session database, server discovery files, locks, logs, TUI state, and prompt history. A Project's `.hya/config.toml` can change the settings for a session without moving its history.

| Configuration profile | Default state directory |
| --- | --- |
| `default` | `~/.local/state/hya/` |
| Named profile | `~/.local/state/hya/profiles/<name>/` |

Create an `auto` profile and start its [background server](daemon-and-relay.md). The final command opens the TUI for that profile.

```sh
hya profile create auto
hya --profile auto server start
hya --profile auto
```

From a second terminal, list servers and inspect sessions across profiles. Listing sessions does not start another server.

```sh
hya server list
hya session list --all-profiles
```

<details class="guide-detail">
<summary>State paths, custom databases, and older sessions</summary>

State directories follow `HYA_HOME` and `XDG_STATE_HOME`. Hya selects the state profile using `--profile` first, then `HYA_PROFILE`, then `profile` in `config.toml`. Named profiles require a matching TOML file. An explicit `--db` overrides the database path.

Each server lists and resumes sessions from its own database. Sessions created before separate profile databases were introduced remain in the default database.

Cross-profile listing, bundle refresh, and `hya update` without `--db` cover the default databases for `default` and each profile under the active config directory. Use `--config` or `HYA_CONFIG` for another directory and `--db` for a custom database.

Use `hya --profile <name>` to open a local profile. `hya attach` expects an explicit server URL or relay link. Its local TUI state still follows the active profile.

</details>

## 2. Managing `.hyabundle` packages

A `.hyabundle` archive can include agents, skills, commands, JavaScript, TypeScript or native ABI v3 tools, model providers, and TUI extensions.

### Find and install bundles

Search the remote registry for a package. An empty search string lists the full catalog.

```sh
hya bundle search --remote ""
hya bundle search --remote network
```

<div class="docs-tabs" data-label="Bundle source and scope">

<div id="bundle-registry" data-tab="Registry">

Install an official package by ID.

```sh
hya bundle install hya/network -y
```

To pin a version from a configured registry, supply the version and registry name. Replace the example ID and `acme` with your own values.

```sh
hya bundle install acme/weather@1.0.0 --registry acme -y
```

</div>

<div id="bundle-archive" data-tab="Local archive">

Install an archive for the current user. Replace the path with your downloaded file.

```sh
hya bundle install ./acme-review-pack-1.0.0.hyabundle -y
```

A single install can combine archives, Git sources, and registry IDs.

```sh
hya bundle install -y ./acme-review-pack-1.0.0.hyabundle hya/network
```

</div>

<div id="bundle-project" data-tab="Project">

Install into `.hya/bundles/` for the current project. Hya loads these packages only with [checkout trust](../guide/projects-and-permissions.md#checkout-trust-on-new-folders) set to `all`.

```sh
hya bundle install --scope project ./acme-review-pack-1.0.0.hyabundle -y
```

</div>

</div>

<details class="guide-detail">
<summary>Dependency resolution and batch verification</summary>

Hya resolves `requires` from the batch, installed packages, and configured registries. This includes reused bundles previously installed with `--no-deps`. A project install can use prerequisites from either project or user scope.

A compatible installed bundle or another target in the batch can satisfy a required ID via `overrides`. A prerequisite fetched during resolution cannot provide overrides because the registry metadata omits them. If the batch would upgrade an installed override provider needed by another target, Hya identifies the version to install first.

With `--require-official`, reused prerequisites need verified official provenance. Hya verifies the batch and runs self-checks before installation. A missing requirement stops the install before any bundle is written.

Use `--no-deps` to install only the requested targets, including Git sources and converted plugins. Distribution profiles always resolve dependencies.

</details>

### Manage installed bundles

**User-installed packages are shared across profiles.** Enabling or disabling a bundle affects only the selected configuration profile. Upgrading or removing a shared package affects other profiles that use it.

| Task | Command |
| --- | --- |
| List installed packages | `hya bundle list` |
| Inspect a package | `hya bundle info hya/network` |
| Enable a bundle in the current profile | `hya bundle enable hya/network` |
| Disable it in the current profile | `hya bundle disable hya/network` |
| Disable it only in `auto` | `hya --profile auto bundle disable hya/network` |
| Upgrade all installed bundles | `hya bundle upgrade --all -y` |
| Remove an example package | `hya bundle remove acme/weather -y` |

<details class="guide-detail">
<summary>Diagnose an inactive bundle</summary>

Installing a dependency leaves its existing disabled state intact. Check `hya bundle list`, `hya bundle info`, or `hya doctor`. The status `inactive (missing ...)` or `inactive (disabled ...)` names the dependency at the end of the chain. Invoking an inactive bundle's command also reports unmet prerequisites. The status `failed (...)` means that the running daemon could not load the bundle, and gives its reason. After you fix the cause, run `hya bundle refresh`.

Install the missing package or run `hya bundle enable <BUNDLE_ID>` in the intended profile.

Hya starts stdio plugin adapters in their own sessions without a controlling terminal. Configure the adapter and any tools it starts to run without prompts on `/dev/tty`. See [Skills, Commands & MCP](../guide/skills-commands-and-mcp.md#external-tool-servers-with-mcp) for SSH-backed servers.

</details>

<details class="guide-detail">
<summary>When running sessions pick up bundle changes</summary>

Install, upgrade, remove, enable, and disable operations refresh running daemons without interrupting active turns. After manually editing project bundle files, run `hya bundle refresh`, `hya server reload`, or `/reload`.

Active sessions and their new subagents keep the current generation of native tools, hooks, `ProjectionReducer` implementations, and TUI extensions. Use `/new`, interrupt and restart the session, or enter `/reload` to pick up changes. See [Online hot-reload and zero-interruption upgrades](daemon-and-relay.md#online-hot-reload-and-zero-interruption-upgrades).

User-scope installs, upgrades, and removals refresh the default-database servers in the active configuration directory. Custom database paths and other config directories are outside that scope.

When migrating from global disables, Hya preserves them in the default profile and every existing profile. The next bundle command that reads the registry reports them once. Older releases still read the original global disables.

</details>

### Importing Claude Code plugins (`--claude`)

Use `--claude` to convert a plugin directory or a marketplace checkout into a Hya bundle. A plugin directory must contain `plugin.json` or `.claude-plugin/plugin.json`.

<div class="docs-tabs" data-label="Claude Code plugin source">

<div id="plugin-user" data-tab="Personal">

Install a local plugin for your user account.

```sh
hya bundle install --claude ./my-claude-plugin
```

</div>

<div id="plugin-project" data-tab="Project">

Install the plugin in the current project's bundle directory.

```sh
hya bundle install --scope project --claude ./my-claude-plugin
```

</div>

<div id="plugin-marketplace" data-tab="Marketplace">

Select a plugin by name from a local marketplace checkout.

```sh
hya bundle install --claude './marketplace#code-review'
```

</div>

</div>

<details class="guide-detail">
<summary>Imported files and hook matching</summary>

Hya imports `agents/*.md`, `skills/*/SKILL.md`, `commands/*.md`, `.mcp.json`, and standard lifecycle hooks (`PreToolUse`, `PostToolUse`, `PreCompact`, `SessionStart`, `SessionEnd`) automatically.

An empty `matcher` or `*` matches every tool. Names separated by `|` or `,` match exactly. Other values are unanchored JavaScript regular expressions such as `mcp__.*` or `^Notebook`. Hya rejects invalid regular expressions.

As in Claude Code, all commands that match one hook event start at once, so a command must not depend on another running first. For `PreToolUse`, any command that fails or vetoes blocks the tool call.

</details>

### Single-file catalogs (`registry.json`)

A `registry.json` catalog combines the registry index, bundle manifests, and distribution profiles. Hya installs official bundles from [its own catalog](https://raw.githubusercontent.com/chrono-foundry/hya/catalog/registry.json) unless you choose another registry. Use these examples with a catalog at `dist/registry.json` in the current directory.

<div class="docs-tabs" data-label="Catalog operation">

<div id="catalog-install" data-tab="Install">

Install the default distribution profile from the catalog.

```sh
hya bundle install --registry "file://$PWD/dist/registry.json" --profile default -y
```

</div>

<div id="catalog-mirror" data-tab="Offline mirror">

Export a pinned version for a target platform as an offline Registry v2 mirror. Replace the version and target with values available in your catalog.

```sh
hya bundle mirror --registry "file://$PWD/dist/registry.json" \
  --bundle hya/goal@0.2.7 --target x86_64-unknown-linux-gnu --out ./bundle-mirror
```

</div>

</div>

<details class="guide-detail">
<summary>Catalog URLs, signatures, and local previews</summary>

When a registry URL ends in `/registry.json`, install, upgrade, search, info, and mirror operations read the catalog. This applies to `--registry`, saved registries, and `HYA_REGISTRY_URL`. Package download checks remain the same as for Registry v2.

A signature is required for HTTPS, the official catalog, the `official` registry, catalogs naming a `release`, and catalogs containing official bundles. `HYA_REGISTRY_URL` replaces the official registry, so it always requires a signature.

| Proof file | Expected signer in `chrono-foundry/hya` |
| --- | --- |
| `registry.json.sigstore.json` | `release-bundle.yml` at the catalog's `release.tag` |
| `advisories.json.sigstore.json` | `bundle-advisories.yml` at an `advisories-v*` tag |

Signed catalogs list only official bundles and declare `"advisories_url": "advisories.json"`. Keep both proof files alongside the catalog. Hya first looks for a proof at `proofs/<SHA-256 of the signed file>.sigstore.json`, which stays correct while a CDN still caches older files. See [Sigstore provenance](../developers/bundles.md#sigstore-provenance-advisories--testing-your-registry).

Local previews can use an unsigned `file://` or loopback `http://` catalog if it has no release or official entries and is neither the official catalog nor the official registry.

</details>

<details class="guide-detail">
<summary>Troubleshoot catalog verification errors</summary>

Hya caches each signed catalog's revision and SHA-256 digest by registry name. The official catalog and the `official` registry share the `official@catalog` cache key across URLs. This key is separate from Registry v2 and named registries. Configurations that name the former official registry, `https://raw.githubusercontent.com/chrono-foundry/hya-registry/main`, use the official catalog. Commands report the registry name.

| Error | Cause |
| --- | --- |
| `bundle catalog signature missing` | A catalog that must be signed has no `registry.json.sigstore.json`. |
| `catalog signer tag mismatch` | The proof was signed at another tag than the catalog's `release.tag`. |
| `bundle catalog rollback` | The catalog's `revision` is lower than one this cache already accepted. |
| `bundle catalog revision changed` | The catalog's content differs from an accepted catalog with the same `revision`. |
| `inconsistent catalog entry <ID>` | An index entry disagrees with its manifest, or a signed catalog lists a bundle that is not `official`. |

</details>

## 3. Per-run bundle selection (`--bundles`)

Pass `--bundles <SPEC>` or set `HYA_BUILTIN_BUNDLES` to try a selection for one session, server, or test. The selection uses installed packages and leaves the saved configuration unchanged. Use `--bundles` on its own without `--bare`.

<div class="docs-tabs" data-label="Bundle selection">

<div id="select-include" data-tab="Include only">

Start from an empty set and add the multi-agent bundle, TUI preset, and OpenAI provider.

```sh
hya --bundles multi-agent,tui,provider-openai
```

Short names such as `network` resolve to `hya/network`. Presets include `static`, `tui`, and `providers`.

</div>

<div id="select-exclude" data-tab="Exclude">

Start with all enabled bundles and remove network tools and automatic session titles. Prefix a bundle or preset with `-` to exclude it.

```sh
hya --bundles full,-network,-session-title
```

</div>

<div id="select-loop" data-tab="Headless loop">

Run a [bounded loop](automation.md#3-command-verified-autopilot-hya-loop) with the loop bundle and Anthropic provider. The shell check stops the loop when `REPORT.md` is nonempty.

```sh
hya --bundles loop,provider-anthropic loop \
  --target "Write an API summary to REPORT.md" \
  --until "test -s REPORT.md" \
  --max-iterations 4
```

</div>

</div>

<details class="guide-detail">
<summary>Save a selection for future runs</summary>

To persist the exclusions, update the [`bundles.builtin` section](../reference/configuration.md#bundlesbuiltin) in `~/.config/hya/config.toml`.

```toml
[bundles.builtin]
profile = "full"
disable = ["hya/network", "hya/session-title"]
```

</details>

## 4. Programmatic REPL Mode (`tools.code.mode`)

REPL Mode gives an agent a workspace of its own: it combines tool calls in TypeScript scripts, keeps data and functions in variables for later scripts, and returns only a short result. For example, it can search several files in parallel, filter the matches, and send only the relevant lines back to the model.

| `tools.code.mode` | Tools available to the agent |
| --- | --- |
| `"normal"` | Standard tool calls only. This is the default of the bare kernel (`--bare`). |
| `"with_tools"` | Regular tools plus `repl-mode__run`. This is the default. MCP tools are called from scripts, and the prompt holds only the namespace and description of their server, unless you set `exposure = "direct"`. |
| `"only"` | `repl-mode__run` is the only direct tool. File, shell, and MCP calls run through scripts. |

Set `tools.code.repl = false` for the traditional Code Mode. The tool is then `code-mode__run`, and every script starts empty. The two tools are never offered together. Restart Hya after a change.

**Project boundaries and permission checks still apply to every nested call.** Choose a configuration below and merge it into `~/.config/hya/config.toml`. Update existing sections in place.

<div class="docs-tabs" data-label="REPL Mode configuration">

<div id="code-basic" data-tab="Basic setup">

Scripts are available alongside regular tools without any configuration. To turn them off, set `"normal"`. To route all tool calls through scripts, set `"only"`.

```toml
[tools.code]
mode = "normal"
```

</div>

<div id="code-mcp" data-tab="With MCP">

Keep a large tool catalog out of the prompt. This example uses `npx` and reads `GITHUB_TOKEN` from the server environment. See [MCP setup](../guide/skills-commands-and-mcp.md#external-tool-servers-with-mcp) for connection options.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[tools.code]
mode = "with_tools"

[mcp.github]
command = ["npx", "-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "{env:GITHUB_TOKEN}" }
description = "GitHub repositories, issues, and pull requests"
exposure = "code"
```

</div>

</div>

Restart the server after saving. If you use a named configuration profile, put `--profile <name>` before `server` to restart that profile's daemon.

```sh
hya server restart
```

<details class="guide-detail">
<summary>How scripts discover and call tools</summary>

Hya runs scripts in an in-process QuickJS-NG sandbox with static syntax-tree validation. No separate TypeScript runtime is required.

| Script API | Purpose |
| --- | --- |
| `tools.search(...)` | Find relevant tools on demand. |
| `describeTool(name)` | Inspect a tool's TypeScript declaration. |
| `await Promise.all([tools.read(...), tools.grep(...)])` | Run independent tool calls in parallel. |

Filter large responses in the script before returning the result to the model.

</details>

See [REPL Mode scripts](../reference/tools-and-bundles.md#repl-mode-scripts) for the full script API and its limits, and [Developing & Publishing Bundles](../developers/bundles.md) to author your own `.hyabundle` packages.
