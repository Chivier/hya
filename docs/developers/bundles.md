# Creating & Publishing Bundles (.hyabundle)

Package agents, skills, commands, workflows and executable extensions in a `.hyabundle` archive. Develop from a directory, verify the package locally, then publish it to a static HTTPS registry.

[Build your first bundle](#quickstart-your-first-bundle) · [Manifest fields](#bundleyaml-manifest--descriptors) · [Verify and pack](#verifying--packing) · [Test a registry](#bundle-local)

## Quickstart: Your First Bundle

Put exactly one manifest in the bundle directory. Choose `bundle.hya.md` for a single agent or `bundle.yaml` for a collection of files.

<div class="docs-tabs" data-label="Bundle source format">

<div id="bundle-single" data-tab="Single agent">

Create a directory named `sql-helper`. Save the following as `sql-helper/bundle.hya.md`. This agent can read and search files.

```markdown
---
kind: Bundle
schema_version: 2
identity:
  id: acme/sql-helper
  version: 1.0.0
  publisher: acme
agents:
  - id: sql-helper
    description: Reviews SQL queries and schema migrations safely.
    role: main
    resource_view:
      allow:
        - harness:tool/read
        - harness:tool/grep
---
You are a PostgreSQL specialist. Inspect queries and migration files carefully, flag lock hazards or missing indexes, and explain fixes clearly.
```

From the parent directory, verify the source, pack it and check the resulting archive.

```sh
hya bundle verify --strict ./sql-helper
hya bundle pack ./sql-helper ./acme-sql-helper-1.0.0.hyabundle
hya bundle verify --strict ./acme-sql-helper-1.0.0.hyabundle
```

<details class="guide-detail">
<summary>Install the verified archive and check the agent</summary>

When you are ready to install the bundle for your user, run

```sh
hya bundle install ./acme-sql-helper-1.0.0.hyabundle
hya bundle list
```

Look for `acme/sql-helper` at version `1.0.0`. See the [single-file example](../examples/bundle.hya.md) for a smaller manifest.

</details>

</div>

<div id="bundle-multi" data-tab="Multiple files">

Save this manifest as `review-pack/bundle.yaml`. Create the referenced skill, command, prompt and workflow before verifying it. The optional `check.command` in this example runs Bun.

```yaml
kind: Bundle
schema_version: 2
identity:
  id: acme/review-pack
  version: 1.0.0
  publisher: acme
check:
  command: [bun, test, --pass-with-no-tests]
  timeout_secs: 120
resources:
  skills:
    - { id: review-checklist, path: skills/review-checklist/SKILL.md }
  commands:
    - { id: review-pr, path: commands/review-pr.md }
agents:
  - id: acme-reviewer
    description: Security and correctness code reviewer
    role: subagent
    prompt: prompts/reviewer.md
    model_policy: { category: deep, reasoning: high }
    resource_view:
      allow: [harness:tool/read, harness:tool/grep, harness:tool/skill, review-checklist]
assets:
  - { id: review-flow, path: workflows/review-flow.hya.md }
```

<details class="guide-detail">
<summary>Files required by this manifest</summary>

```text
review-pack/
├── bundle.yaml
├── skills/review-checklist/SKILL.md
├── commands/review-pr.md
├── prompts/reviewer.md
└── workflows/review-flow.hya.md
```

Use [Authoring Skills, Commands & Workflows](authoring-skills-and-workflows.md) to create the resources. Match the workflow name to the asset ID `review-flow`.

</details>

```sh
hya bundle verify --strict ./review-pack
```

</div>

</div>

## Runtime Kinds & Directory Layout

Choose one `runtime.kind`. Any runtime can include a [TUI extension](tui-extensions.md) through the `tui` block.

<div class="docs-tabs" data-label="Bundle runtime">

<div id="bundle-static" data-tab="Static">

Use the default `static` runtime for agents, skills, commands, workflows, channel templates, MCP configuration and standalone TUI bundles. The runtime loads declarative files without starting an extra process. Publish with `target: any`.

</div>

<div id="bundle-js" data-tab="JavaScript">

Use `js` for tools, hooks, HTTP APIs, permission modes or portable model providers. Publish with `target: any`.

| Mode | Execution |
| --- | --- |
| `managed` | Run a self-contained JavaScript or TypeScript entry point in Bun. |
| `process` | Start a JSON-RPC 2.0 child process. Declare `capabilities: [providers]` for a model provider. |
| `claude` | Run an [imported Claude Code plugin](#importing-claude-code-plugins). |

See [Sidecar Plugins, Tools & Hooks](plugins-and-hooks.md).

</div>

<div id="bundle-native" data-tab="Native">

Use `native` with `abi_version: 3` for compiled tools, reducers, conduits, rewriters, services, drivers and model providers. Build a `.so` or `.dylib` for each supported Rust target triple. See [Native ABI v3](native-abi.md).

</div>

</div>

<details class="guide-detail">
<summary>Directory layout and files included by the packer</summary>

Include only the subdirectories your bundle uses:

```text
my-bundle/
├── bundle.yaml                 # Manifest (schema_version: 2; unknown fields rejected)
├── tools/<id>.json             # Tool descriptors (schema, permission, effects, entrypoint)
├── hooks/hooks.json            # Hook descriptors
├── mcp/<server-id>.json        # Local stdio or remote HTTP/SSE MCP server descriptors
├── agents/<agent-id>.md        # Standalone Markdown agents (or prompts/*.md)
├── skills/<skill-id>/SKILL.md  # On-demand skills (<= 256 KiB each)
├── commands/<cmd-id>.md        # Slash command templates
├── workflows/<id>.hya.md       # Workflows (listed under `assets:` with id = workflow name)
├── tui/main.ts                 # TUI extension entrypoint (@hya/tui-sdk v2, listed in `assets:`)
├── src/index.ts                # JS runtime entrypoint (self-contained single file for `managed`)
└── native/                     # Rust cdylib crate (`hya-bundle-sdk`, `abi_version: 3`)
```

`hya bundle pack` includes **only** the manifest and declared resource/asset closure (plus `.hya-prepared.json`), ignoring `*.test.ts`, `README.md`, or `native/src/*.rs`.

</details>

## `bundle.yaml` Manifest & Descriptors

`bundle.yaml` enforces `schema_version: 2` and rejects unknown keys (`deny_unknown_fields`) so typos fail immediately at verify time.

<div class="docs-tabs" data-label="Manifest keys">

<div id="bundle-identity" data-tab="Identity">

| Key | Purpose |
| --- | --- |
| `kind` / `schema_version` | Required: `kind: Bundle` and `schema_version: 2`. |
| `identity` | Required `{ id: "<publisher>/<name>", version: "<semver>", publisher: "<name>" }`. |
| `namespace` | Optional tool/schema prefix (defaults to `<name>`; cannot be `mcp`, `harness`, `builtin`, or `plugin`). |
| `requires` / `overrides` | Prerequisite `<publisher>/<name>` bundle IDs, or the bundle ID whose tools/commands this bundle replaces (e.g. `overrides: hya/bare`; `todo` and `rewrite` are reserved). |
| `default_agent` | Optional ID of a non-private `role: main` agent in this bundle to make the default primary agent. |
| `profile` | Optional `{ name, description?, default_agent?, config? }` for a dedicated [configuration profile](../advanced/profiles-and-bundles.md#set-up-a-profile-from-a-bundle). The name uses ASCII letters, digits, dots, underscores or hyphens. It must be nonempty, cannot start with a dot, cannot contain `..`, and cannot be `default`. The optional default agent is a non-private main agent of this bundle. `config` is a map of TOML-compatible values written under the bundle ID. |

</div>

<div id="bundle-runtime" data-tab="Runtime">

| Key | Purpose |
| --- | --- |
| `services` | Optional `{ run_in: all \| server }` for a native runtime with the `services` capability. `all` is the default. `server` skips service startup and eager loading for services in short-lived CLI hosts. |
| `tool_plane` | `internal_public` *(default)* or `full` (`full` requires verified `official` Sigstore provenance). |
| `runtime` | `{ kind: static \| js \| native, ... }`. For `js`: `mode` (`managed` \| `process` \| `claude`), `entry` or `command`, `timeout_ms`, optional `capabilities: [providers]` (requires `mode: process`). For `native`: `abi_version: 3`, `encoding` (`protobuf` \| `protojson`), `library`, `crate_dir`, `capabilities`, `required_interfaces`, `optional_interfaces`. |
| `check` | Optional `{ command: [...], timeout_secs?: 1..600 }` self-check. Source-directory `verify` runs the check in the source directory. Archive `verify` and `install` run it in an isolated `0o700` temporary directory. A `bun` command uses a non-empty `$BUN` override first, then `<prefix>/lib/hya/bin/bun` if present, and otherwise launches bare `bun`. Relative `$BUN` paths with a directory component resolve against the invoking working directory. The OS looks up bare names on `PATH` when launching the self-check. |

</div>

<div id="bundle-resources" data-tab="Files">

| Key | Purpose |
| --- | --- |
| `resources` | `{ tools, hooks, mcp, skills, commands }` entries (`{ id, path, aliases?, overrides? }`). |
| `agents` | List of `{ path: "agents/<id>.md" }` files or inline agent definitions (`id`, `role`, `prompt`, `model_policy`, `resource_view`, `can_spawn`, `handoff`, `hook_refs`). |
| `assets` | Runtime data files (`[{ id, path }]`): JSON schemas, TUI sources, `workflows/<id>.hya.md`, and `channels/<id>.yaml`. |
| `tui` | `{ api_version: 2, entry: "tui/main.ts", sdk: "2.1.0", permissions: [...] }` ([guide](tui-extensions.md)). |

</div>

<div id="bundle-interfaces" data-tab="APIs">

| Key | Purpose |
| --- | --- |
| `apis` / `schemas` | Custom `hya.v2` HTTP/gRPC routes (`scope: global \| session`, `method`, `path`, optional JSON schemas) and custom URI schemes (`scheme`, `tool`, `writable?`). |
| `permission_modes` | Custom `/permissions` modes (`[{ id, title, description? }]`) backed by `hook/permission.approve`. |
| `cli` | Custom `hya` CLI subcommands (`name`, optional `parent: [...]`, `driver:` or `api:`, `database: false \| true \| read`, `args`). Displayed in `--help` with `[from: <publisher/name>]`. |
| `mounts` | Optional `{ exports: [...] }` declaring unified [hya-bus](hya-bus.md) mount points (`point`, `topology`: `exclusive \| pipeline \| fan_out`, `mode`: `pure \| scoped`, `replaces`, `before`, `after`, `contract`, `streams`). Calling another bundle needs no declaration. Legacy `schema_version: 2` manifests without `mounts` are auto-projected deterministically on load (`todo` and `rewrite` remain reserved and cannot be replaced). |

</div>

</div>

### Agent tool views

An agent's `resource_view` decides which tools, skills and MCP servers it is offered. Name an agent in `can_spawn` only if you trust it with its full view.

<div class="docs-tabs" data-label="Agent resource views">

<div id="bundle-access" data-tab="Access">

- With no `allow` list the agent gets everything in its tool plane, including the tools of every bundle installed later. `deny` then removes entries.
- With an `allow` list the agent gets only what the list names. Skills and MCP servers are left out unless listed. `harness:skill/*` selects every skill when the agent keeps `harness:tool/skill`; without that tool, or when its `deny` removes it, the wildcard selects only the skills of the agent's own bundle.

<details class="guide-detail">
<summary>Tool names, aliases and unavailable providers</summary>

- `harness:tool/<name>` names the tool that answers to `<name>` in the agent's plane, also a plugin tool that takes over a builtin's name or has it as an alias.
- `deny` works by name. For a tool that serves several names, `deny: [harness:tool/edit]` removes `edit` and leaves the others. The whole tool goes when `deny` names the tool itself (`harness:tool/acme__edit`) or every shared name it has. A built-in tool and its aliases count as one name: a view that denies `shell` has neither `shell` nor `bash`, whichever bundles are installed.
- An `allow` entry `harness:tool/<name>` for a tool that is not installed selects nothing, so an agent can list tools from optional bundles. A `deny` entry is skipped only when a known bundle declares the tool; a name that no known bundle declares is an error, because a mistyped `deny` would remove nothing.
- Each name in a view means one tool. A view whose aliases, tools or MCP servers give one name to two of them does not compile, also when the name is one a bundle's MCP server expands to (`<server>__<tool>`).

</details>

</div>

<div id="bundle-limits" data-tab="Restrictions">

- A view left without the file `read`, by its own lists or by the refusals below, gets a `read` that serves only the registered URI schemes (such as `channel://`), when any are registered.

<details class="guide-detail">
<summary>Effect limits and coordination tools</summary>

- **Effect Ceiling Guard:** When a restricted or read-only agent (such as `hya-plan`) resolves `hya.tool/<name>` from an `ExclusiveStack`, any stack-top replacement whose static maximum `EffectClass` exceeds the agent's ceiling is skipped in favor of the highest compliant lower layer (such as builtin read-only `read`), or hidden with a diagnostic if no layer complies.
- The harness adds its coordination tools on its own: `report` for subagents, `wait`, `send` and `list_channel`, plus `task` and `archive` for an agent with `can_spawn`. Do not list them.

</details>

</div>

<div id="bundle-children" data-tab="Subagents">

A spawned session is also limited by the sessions above it, through every generation. Each session above counts as its own agent, because every turn of a session, fenced or not, runs as that agent. A child is refused:

- every tool the session that spawned it was refused;
- every name and tool the spawning agent's `deny` removes, by the same rule, also from a plugin tool that replaces a denied builtin. A bundle's MCP server is refused as a whole and only by its id, whatever names the child gives its tools;
- every other tool the spawning agent's view leaves out, unless the spawning agent names the child's agent in `can_spawn`. Naming an agent there hands it the view its own `resource_view` grants. `can_spawn: ["*"]` names no agent.

<details class="guide-detail">
<summary>Example with hya-plan, hya-scout and hya-task</summary>

`hya-plan` names only `hya-scout`, so a `hya-task` started from it cannot write, and neither can anything that `hya-task` starts. An orchestrator that names its workers gives each one the tools its own `allow` list grants. Two things are outside the last rule: the coordination tools above, and tools the spawning agent could never have been offered, such as a tool private to the child's own bundle. Name in `can_spawn` only agents you trust with their full view.

</details>

</div>

</div>

### Standardized Descriptor Examples

Both JS and Native bundles declare tools, hooks, and MCP servers with the same static JSON/YAML descriptors so Hya can validate schemas and permissions before starting any code.

<div class="docs-tabs" data-label="Resource descriptors">

<div id="bundle-tool" data-tab="Tool">

`tools/webfetch.json`

```json
{
  "schema_version": 1,
  "name": "webfetch",
  "description": "Fetch a web page and extract readable text.",
  "permission": "tool",
  "effects": { "effect_class": "network_external" },
  "parameters": {
    "type": "object",
    "properties": { "url": { "type": "string" } },
    "required": ["url"]
  },
  "entrypoint": { "js": "src/index.ts#webfetch", "native": "webfetch" }
}
```

<details class="guide-detail">
<summary>Array schemas and strict verification</summary>

Hya sends `parameters` to the model provider exactly as written, so give every `"type": "array"` an `items` schema, including nested arrays. Gemini rejects the whole request when any array omits `items`. `hya bundle verify` warns about each array without `items`, and `hya bundle verify --strict` fails on the first one.

</details>

</div>

<div id="bundle-hook" data-tab="Hook">

`hooks/hooks.json`

```json
{
  "schema_version": 1,
  "hooks": [
    {
      "event": "tool.execute.before",
      "matcher": "^bash$",
      "handler": { "kind": "js", "target": "src/index.ts#guardBash" },
      "failure_mode": "fail_closed",
      "timeout_ms": 5000
    }
  ]
}
```

</div>

<div id="bundle-mcp" data-tab="MCP">

**`mcp/local-search.json`** (expands `${BUNDLE_ROOT}`, `${BUNDLE_CONFIG_FILE}`, `${BUNDLE_CONFIG_DIR}`, and `${env:VAR}`):

```json
{
  "transport": "stdio",
  "command": ["bun", "run", "${BUNDLE_ROOT}/mcp/server.ts"],
  "env": { "CONFIG_PATH": "${BUNDLE_CONFIG_FILE}" },
  "timeout_ms": 60000,
  "enabled": true
}
```

</div>

</div>

Native tools register under their bare `name`; JS bundle tools qualify as `<namespace>__<name>`, and MCP tools qualify as `mcp__<server>__<name>`.

### User-Owned Bundle Configuration

Never put API keys or secrets inside a bundle (`hya bundle verify --strict` scans for secrets and rejects them). Users configure installed bundles in TOML outside the archive.

- **User scope:** `~/.config/hya/bundles/<namespace>/<name>.toml`
- **Project scope:** `<project-root>/.hya/bundles/<dir>/config.toml`

```toml
# ~/.config/hya/bundles/acme/weather.toml
units = "metric"
cache_ttl_secs = 900
```

<details class="guide-detail">
<summary>How runtimes locate the configuration file</summary>

Hya passes the resolved path via `HYA_BUNDLE_CONFIG_FILE` / `HYA_BUNDLE_CONFIG_DIR` to sidecar and MCP processes, and exposes it to Native ABI v3 bundles via `CatalogReader.BundleConfig`.

</details>

## Local Development, Verification & Precedence

### Verifying & Packing

Run checks only on source you trust. Verification can execute a manifest’s `check.command`. Replace the example paths with your source directory or compiled library.

<div class="docs-tabs" data-label="Verification commands">

<div id="bundle-pack" data-tab="Package">

Run strict validation before packing and verify the final archive. The compressed limit is 128 MiB and the uncompressed limit is 256 MiB.

```sh
hya bundle verify --strict ./my-bundle
hya bundle pack ./my-bundle ./acme-my-bundle-1.0.0.hyabundle
hya bundle verify --strict ./acme-my-bundle-1.0.0.hyabundle
```

</div>

<div id="bundle-smoke" data-tab="JS lifecycle">

Exercise the JSON-RPC handshake in addition to checking descriptors and scanning for secrets.

```sh
hya bundle verify --strict --protocol-smoke ./my-bundle
```

</div>

<div id="bundle-abi" data-tab="Native ABI">

Check the host interfaces and run conformance checks against the compiled library.

```sh
hya abi info --json
hya bundle verify --conformance ./my-bundle/native/libacme_weather.so
```

</div>

</div>

<details class="guide-detail">
<summary>Archive naming and version conflicts</summary>

Name portable archives `<publisher>-<name>-<version>.hyabundle` and native archives `<publisher>-<name>-<version>-<target-triple>.hyabundle`. Pre-bundle multi-file TypeScript modules into a single file before packing `mode: managed` JS bundles.

A version names one content. Reinstalling a repacked archive with the same version and different content fails with `BUNDLE_CONTENT_CONFLICT`. In user scope, bump the version or run `hya bundle remove <publisher/name>` before installing again; `--overwrite` does not replace a user-scope version's content. In `--scope project`, `--overwrite` replaces it.

</details>

### Importing Claude Code Plugins

Review the plugin source and hooks before installing. Hya converts the plugin into a JavaScript bundle with `mode: claude`.

<div class="docs-tabs" data-label="Claude Code import source">

<div id="bundle-folder" data-tab="Folder">

Install a local plugin for your user.

```sh
hya bundle install --claude ./my-claude-plugin
```

</div>

<div id="bundle-market" data-tab="Marketplace">

Install a marketplace entry for the current project.

```sh
hya bundle install --scope project --claude './marketplace#code-review'
```

A marketplace entry with a `git` source is cloned over `https` or `ssh` only (including `git@host:path`); `file://`, local paths, `ext::`, and other git transports are refused whatever your git config allows.

</div>

</div>

<details class="guide-detail">
<summary>Imported resources and hook mappings</summary>

Hya imports `agents/*.md`, `skills/*/SKILL.md`, `commands/*.md`, `.mcp.json`, and command hooks (`PreToolUse` → `tool.execute.before`, `PostToolUse` → `tool.execute.after`, `PreCompact` → `compaction.before`, `SessionStart` → `session.start`, `SessionEnd` → `session.end`, `SubagentStart` → `hya/multi-agent:spawn`, plus custom `hook_aliases` in `hooks/hooks.json`).

</details>

### Loading Precedence & Hot Refresh

Hya resolves bundles in order from highest to lowest priority:

1. **Project `.hya/bundles/<dir>/`** — Loaded only when the repository's checkout trust is `all` in `permissions.toml` (see [Projects, Permissions & Trust](../guide/projects-and-permissions.md)). Always confined to `tool_plane: internal_public`, and shadows user-installed bundles with the same ID or namespace.
2. **User registry (`~/.local/share/hya/bundles/`)** — Installed from registries or local `.hyabundle` archives (`hya bundle enable` / `disable` / `upgrade` / `remove`).

After editing project files, run `hya bundle refresh` or `hya server reload`. Use `/reload` in the TUI to load the new generation in the current session.

<details class="guide-detail">
<summary>Which sessions pick up changes?</summary>

Installing, upgrading, or removing a `.hyabundle` publishes a new immutable runtime generation into the running daemon automatically (and editing project bundles or TOML configs on disk can be picked up immediately via `hya bundle refresh`, `hya server reload`, or `/reload` in the TUI). Active sessions and subagents they spawn stay pinned to their old generation — including native ABI v3 `cdylib` instances, `ProjectionReducer`s, tools, commands, skills, and TUI extensions — while newly created sessions, interrupted-and-restarted sessions, and explicitly `/reload`ed sessions pick up the new generation cleanly. Use `hya --bundles <spec>` for per-run selection or `hya --bare` to disable all bundles (see [Bundle Profiles & REPL Mode](../advanced/profiles-and-bundles.md)).

</details>

<details class="guide-detail">
<summary>When several bundles provide the same tool</summary>

Two bundles can provide a tool with the same name. This never blocks an install. The order of a [fully trusted Project](../reference/configuration.md#the-order-of-a-project) comes first, then the user's order in [`tool-priority.toml`](../reference/configuration.md#tool-provider-order-tool-prioritytoml), then project bundles over global ones, any bundle over the built-in tool, and the later installed bundle over the earlier one. `replaces` has no effect on tools. The next provider serves only while a higher one cannot be called. A call, alias or `allow` entry that names a provider, such as `harness:tool/acme__search`, never falls back to another one. A tool that comes first for several names is offered under each of them.

</details>

<details class="guide-detail">
<summary>Native calls between bundles</summary>

For native plugin-to-plugin calls, use [hya-bus](hya-bus.md). Every bundle in a session's catalog can discover and call every other one, without any declaration or configuration, so installing a bundle is the trust decision. `HYA_BUS_POLICY` and `HYA_BUS_DRIVER_POLICY` have no effect any more. The directory follows the same session reload boundary.

</details>

## Publishing to a Static Registry v2 Catalog

Serve the registry directory from a static HTTPS host such as GitHub Pages, S3, R2 or an internal server. The example publishes `acme/weather` for Linux x86-64. Paths are relative to the registry root.

```text
https://packages.example.org/hya/
├── .well-known/hya-registry-v2.json     # Discovery document (protocol_version: 2)
├── v2/
│   ├── index.json                       # Searchable catalog index (ETag-cacheable)
│   ├── bundles/acme/weather.json        # Release & artifact manifest per bundle
│   └── profiles/starter.json            # Optional named bundle collection
└── artifacts/acme/weather/1.0.0/
    └── acme-weather-1.0.0-x86_64-unknown-linux-gnu.hyabundle
```

### Registry v2 JSON Files

Keep the bundle ID, version and supported targets consistent across files. Replace the example URLs, commit, timestamps, checksum and byte count with values from your release.

<div class="docs-tabs" data-label="Registry v2 documents">

<div id="bundle-discovery" data-tab="Discovery">

`.well-known/hya-registry-v2.json` tells clients where to find the index, releases and profiles.

```json
{
  "protocol_version": 2,
  "name": "acme",
  "display_name": "Acme Hya Bundles",
  "index_url": "v2/index.json",
  "bundle_url_template": "v2/bundles/{publisher}/{name}.json",
  "profile_url_template": "v2/profiles/{name}.json"
}
```

</div>

<div id="bundle-index" data-tab="Index">

`v2/index.json` lists searchable metadata. Advertise only targets with matching artifacts.

```json
{
  "schema_version": 2,
  "generated_at": "2026-12-01T12:00:00Z",
  "profiles": ["starter"],
  "bundles": [
    {
      "id": "acme/weather",
      "publisher": "acme",
      "name": "weather",
      "summary": "Forecast lookup tool and agent.",
      "runtime_kind": "native",
      "has_tui": false,
      "trust_tier": "local",
      "capabilities": ["tools"],
      "latest_version": "1.0.0",
      "tags": ["weather", "tools"],
      "supported_targets": ["x86_64-unknown-linux-gnu"],
      "supports_source_build": true
    }
  ]
}
```

</div>

<div id="bundle-release" data-tab="Release">

`v2/bundles/acme/weather.json` describes the downloadable archive and optional source build.

<details class="guide-detail">
<summary>Portable targets, native interfaces and prerequisites</summary>

Use `"target": "any"` for portable `static` and `js` bundles. For `native` ABI v3 bundles, publish one artifact per Rust target triple with `"abi_major": 3` and the manifest's `encoding`, `required_interfaces`, and `optional_interfaces` (check host interface IDs via `hya abi info --json`), plus an optional pinned `source` recipe for `--from-source` builds. Every prerequisite in `bundle.yaml`'s `requires` must also be listed in the release's `requires` array.

</details>

```json
{
  "schema_version": 2,
  "id": "acme/weather",
  "publisher": "acme",
  "trust_tier": "local",
  "homepage": "https://github.com/acme/hya-weather",
  "versions": [
    {
      "version": "1.0.0",
      "published_at": "2026-12-01T12:00:00Z",
      "hya_version_req": ">=0.58.0",
      "requires": [],
      "runtime_kind": "native",
      "artifacts": [
        {
          "target": "x86_64-unknown-linux-gnu",
          "abi_major": 3,
          "encoding": "protobuf",
          "required_interfaces": [{ "interface_id": 1, "min_revision": 1 }],
          "filename": "acme-weather-1.0.0-x86_64-unknown-linux-gnu.hyabundle",
          "download_url": "artifacts/acme/weather/1.0.0/acme-weather-1.0.0-x86_64-unknown-linux-gnu.hyabundle",
          "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
          "size_bytes": 524288
        }
      ],
      "source": {
        "git_url": "https://github.com/acme/hya-weather.git",
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "crate_dir": "native",
        "abi_version": 3,
        "encoding": "protobuf",
        "required_interfaces": [{ "interface_id": 1, "min_revision": 1 }]
      }
    }
  ]
}
```

</div>

<div id="bundle-profile" data-tab="Profile">

`v2/profiles/starter.json` is optional. If you omit it, remove `starter` from the index and install by bundle ID.

```json
{
  "schema_version": 2,
  "name": "starter",
  "version": "1.0.0",
  "description": "Acme starter bundle set",
  "bundles": ["acme/weather@1.0.0"]
}
```

</div>

</div>

### Sigstore Provenance, Advisories & Testing Your Registry

Hya verifies provenance before assigning trust. A `trust_tier` label alone cannot grant official status. Review the archive and its source before installation.

<details class="guide-detail">
<summary>Community registries and optional advisories</summary>

If you publish a feed, add `"advisories_url": "v2/advisories.json"` to the discovery document.

**`local`:** Community registries, local `.hyabundle` files, `--from-source` builds, and `--scope project` bundles. Runs in `tool_plane: internal_public`. Community HTTPS registries may serve an unsigned `v2/advisories.json` (`{ "schema_version": 1, "generated_at": "...", "advisories": [{ "bundle_id", "version", "sha256", "severity", "reason" }] }`) or omit `advisories_url`. HTTPS registries can never downgrade resolved URLs to plain HTTP.

</details>

<details class="guide-detail">
<summary>Official signatures, advisory signers and mirror policy</summary>

**`official`:** Verified offline against Hya's pinned Sigstore root, Rekor transparency log, and GitHub Actions OIDC X.509 certificate policy (`sigstore_bundle_url` + signed advisories), as published by [chrono-foundry/hya](https://github.com/chrono-foundry/hya) on a GitHub-hosted runner, or by [chrono-foundry/hya-bundles](https://github.com/chrono-foundry/hya-bundles) (archived; retained for historical Registry v2 releases) and [chrono-foundry/hya-registry](https://github.com/chrono-foundry/hya-registry). From chrono-foundry/hya, packages must be signed by `release-bundle.yml` at a `bundle-v*` tag. Each advisory feed accepts one signer: a Registry v2 root's feed must be signed by `release-advisories.yml` in chrono-foundry/hya-registry, with its proof at `/v2/advisories.json.sigstore.json`; a [single-file catalog](../advanced/profiles-and-bundles.md#single-file-catalogs-registryjson)'s feed must be signed by `bundle-advisories.yml` in chrono-foundry/hya at an `advisories-v*` tag, with `advisories.json.sigstore.json` beside `registry.json`. A `hya bundle mirror` export of a catalog keeps the catalog's feed and declares `"catalog_advisories": true` in its discovery; Hya accepts that declaration only from a `file://` or loopback root that is not the `official` registry. The advisory rollback state of each registry name records which signer set it, so a registry first used with one feed signer refuses a feed of the other. Eligible for `tool_plane: full` and required by `--require-official`.

</details>

<div class="docs-tabs" data-label="Test a registry and install a release">

<div id="bundle-local" data-tab="Local directory">

From the parent of `registry-out`, check that the catalog lists `acme/weather`.

```sh
hya bundle search --remote --registry "file://$PWD/registry-out" ""
```

The example targets Linux x86-64. On a compatible host, install the pinned release to test the artifact.

```sh
hya bundle install --registry "file://$PWD/registry-out" acme/weather@1.0.0
```

</div>

<div id="bundle-https" data-tab="HTTPS">

Upload the directory with its `.well-known` folder intact. Replace the example URL and register the live catalog.

```sh
hya bundle registry add acme https://packages.example.org/hya
hya bundle search --remote --registry acme "weather"
```

If the search returns the expected release and you published the optional profile, install it with

```sh
hya bundle install --registry acme --profile starter
```

</div>

</div>

For disconnected environments, see [Offline Mirrors & Source Builds](../advanced/offline-and-source.md).
