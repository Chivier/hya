# Configuration Reference

Find the TOML file for a setting, check which value takes precedence, and validate your changes.

## File overview & precedence

### Configuration files

All user configuration files default to `~/.config/hya/` (or `$XDG_CONFIG_HOME/hya` / `$HYA_HOME/config`; see [Troubleshooting, Paths & Environment](troubleshooting.md)).

<div class="docs-tabs" data-label="Configuration files by scope">

<div id="cfg-user" data-tab="User">

| File | Purpose |
| --- | --- |
| [`config.toml`](#top-level-keys) | Default model and agent, roles, tools, context and concurrency limits. |
| [`models.toml`](#provider-and-model-declarations-modelstoml) | Providers, model discovery, compatibility and model metadata. |
| [`permissions.toml`](#user-local-permissions-and-project-trust) | Permission rules, presets, remembered grants and Project trust. |
| [`tui.toml`](#tui-configuration-tuitoml) | Terminal layout, theme, statusline, composer and shortcuts. |
| [`tool-priority.toml`](#tool-provider-order-tool-prioritytoml) | Provider order when several bundles supply the same tool. |

</div>

<div id="cfg-overlays" data-tab="Profiles & bundles">

| File | Purpose |
| --- | --- |
| [`profiles/<name>.toml`](#standalone-profiles-profilestoml) | Composable overrides (`extends = "default"`) selected via `--profile <name>` or `$HYA_PROFILE`. |
| [`bundles/<publisher>/<name>.toml`](#per-bundle-configuration) | External per-bundle settings merged underneath inline `[bundles."<publisher>/<name>"]` tables. |

</div>

<div id="cfg-project" data-tab="Project">

| File | Purpose |
| --- | --- |
| [`<project>/.hya/config.toml`](#project-hyaconfigtoml--hyaconfiglocaltoml) | Shared repository overrides (loaded only when Project checkout trust is `all`). |
| [`<project>/.hya/config.local.toml`](#project-hyaconfigtoml--hyaconfiglocaltoml) | Machine-local gitignored repository overrides (loaded only when Project checkout trust is `all`). |
| [`<project>/.hya/tool-priority.toml`](#the-order-of-a-project) | The Project's own [order of tool providers](#the-order-of-a-project), used only when Project checkout trust is `all`. |

</div>

</div>

Run `hya config paths` to locate your files. After editing, [validate the configuration](#json-schemas--validation) and check the [effective settings](#merge--layer-precedence-lowest--highest).

### Merge & layer precedence (lowest → highest)

1. External bundle defaults (`bundles/<publisher>/<name>.toml`)
2. User base `config.toml` (`--config` > `$HYA_CONFIG` > `<config-dir>/config.toml`)
3. Active `profiles/<name>.toml` chain (parent `extends` first, selected profile last)
4. Registered Project `.hya/config.toml` (`all` trust only; primary root last)
5. Registered Project `.hya/config.local.toml` (`all` trust only; primary root last)
6. Environment variables (`$HYA_MODEL`, `$HYA_BUILTIN_BUNDLES`, `$HYA_TOKEN_ACCOUNTING`, etc.)
7. CLI flags (`--model`, `--bare`, `--bundles`, `--yolo`, `--profile`)

Tables merge recursively. Scalars and arrays replace values from lower layers. To see the final value of each key and where it came from, run

```sh
hya config show --effective
```

### Live server reload

The daemon watches `config.toml`, `tool-priority.toml` and the selected models and permissions files. Running turns keep their pinned settings. Changes to `default_agent` apply to new sessions.

<details class="guide-detail">
<summary>Manual reload, errors and API responses</summary>

```sh
hya server reload
```

The API equivalent is `POST /v2/server:reload` with body `{}`. Automatic reload keeps the last valid settings if a file is invalid. An explicit reload returns HTTP 400 (`invalid_argument`) in that case.

An invalid `tool-priority.toml` is an exception. The request returns HTTP 200 with the reason in `errors`. Other files still apply and the last valid provider order stays in effect.

Successful changes advance the server generation and publish `CatalogUpdated`. `GET /v2/config` returns redacted effective settings under `values`. Settings UIs edit the user's `config.toml` and `permissions.toml` through the `Settings` endpoints (`/v2/settings`; see [Protocol & SDK](../developers/protocol-and-sdk.md#settings-endpoints-settings)).

</details>

---

## Core backend configuration (`config.toml`)

`config.toml` requires `schema_version = 3` and rejects unknown keys outside bundle and plugin config tables. First-run startup creates a starter file automatically when missing.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = "anthropic/claude-sonnet-4-6"
reasoning = "medium"
```

### Top-level keys

<div class="docs-tabs" data-label="Top-level configuration keys">

<div id="cfg-defaults" data-tab="Defaults">

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `schema_version` | `u32` | **Required (`3`)** | Base configuration schema version. |
| `default_model` | `string` | First live model, else `hya/offline` | Default `provider/model` (`#effort` suffix or `@role` allowed) when no agent pin or `--model` applies. |
| `default_agent` | `string` | `hya-main` (or `hya-bare` under `--bare`) | Default root agent ID for new sessions. |
| `reasoning` | `string` | — | Fallback reasoning effort (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`). An [unsupported level](../guide/models-and-auth.md#unsupported-effort-levels) is lowered with a warning. |
| `profile` | `string` | `"default"` | Default standalone profile when `--profile` and `$HYA_PROFILE` are unset. |
| `models_file` | `string` | Sibling `models.toml` | Path override for model and provider declarations (`$HYA_MODELS_CONFIG` wins). |
| `permissions_file` | `string` | Sibling `permissions.toml` | Path override for permission rules and Project trust (`$HYA_PERMISSIONS_CONFIG` wins). |
| `permission_preset` | `string` | — | Active `[presets.<name>]` entry from `permissions.toml`. |

</div>

<div id="cfg-tools" data-tab="Agents & tools">

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `roles` | `map<name, string \| string[]>` | `{}` | Named `@role` aliases mapping to a model or ordered failover list (up to 8 alias levels). Use `roles`; top-level `categories` is not accepted. |
| `agents` | `map<id, {model?, reasoning?}>` | `{}` | Per-agent model and reasoning effort pins. |
| `bundles` | `table` | `{builtin = {profile = "full"}, session_idle_secs = 3600, full_tool_plane = []}` | Installed bundle selection, idle reload interval, third-party bundles with [every tool](#bundlesfull_tool_plane), and inline `[bundles."<publisher>/<name>"]` overrides. |
| `mcp` | `map<name, Mcp>` | `{}` | Local stdio and remote HTTP/SSE MCP tool servers (`[A-Za-z0-9_-]+` server names). |
| `plugins` | `map<id, Plugin>` | `{}` | Sidecar JSON-RPC plugins (`rust`, `bun`, `claude`, `other`) and Project plugin overrides. |
| `tools` | `{code?: CodeToolConfig}` | `{code = {mode = "normal"}}` | Core REPL Mode (`repl-mode__run`), its stateless variant and optional Jev classifier settings. |

</div>

<div id="cfg-runtime" data-tab="Runtime">

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `context` | `{token_accounting?, compact_max_context?}` | `{token_accounting = "auto", compact_max_context = 400000}` | Context window occupancy accounting and auto-compaction window cap. |
| `provider_retry` | `{max_attempts?, backoff_base_ms?, backoff_max_ms?}` | Engine defaults | Global retry budget for upstream provider routes. |
| `catalog_scopes` | `{directory_max?, project_max?, max?, idle_ttl_secs?}` | `{directory_max = 1024, project_max = 32, idle_ttl_secs = 1800}` | Cached Directory and Project catalog overlay limits. |
| `projection_cache_budget_bytes` | `u64` (`>= 1`) | `1610612736` (1.5 GiB) | In-memory byte budget for folded session projections. |
| `admission` | `AdmissionFile` | See [`admission`](#admission) | Depth-reserved concurrency pools for streams, steps, and leaf tools. |

</div>

</div>

### `bundles.builtin`

Control which installed bundles load at startup (see [Built-in Tools, Agents & Bundles](tools-and-bundles.md)):

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `bundles.builtin.profile` | `"full" \| "bare"` | `"full"` | `"full"` enables all installed bundles; `"bare"` starts empty. |
| `bundles.builtin.enable` | `string[]` | `[]` | Bundle IDs (`publisher/name`) to add when `profile = "bare"`. |
| `bundles.builtin.disable` | `string[]` | `[]` | Bundle IDs to exclude (e.g. `["hya/network"]` for air-gapped hosts or `["hya/hashline"]` for core file tools). |

<details class="guide-detail">
<summary>Select a bundle profile and disable individual bundles</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[bundles]
session_idle_secs = 3600

[bundles.builtin]
profile = "full"
enable = []
disable = ["hya/network", "hya/session-title"]
```

</details>

### `bundles.full_tool_plane`

`bundles.full_tool_plane` (`string[]`, default `[]`) names installed third-party bundles whose agents may use the tools of your `[mcp]` servers, your skills, and the tools and skills that other bundles and plugins provide. Without it they get Hya's built-in tools and their own.

```toml
[bundles]
full_tool_plane = ["acme/bot"]
```

**Name only bundles you trust with those tools.** Permission rules and prompts apply to them as to any other agent. The grant follows the bundle ID through upgrades. It applies to installed bundles, not to a Project bundle with the same ID, and a Project file cannot set it. A running daemon applies a change from the next turn. Official bundles that ask for these tools have them already.

### `bundles.session_idle_secs`

`bundles.session_idle_secs` (`u64`, default `3600`) sets how many seconds a session tree must remain idle before its next root turn automatically activates newly published stateless bundles (`0` activates after any idle pause; `/reload` activates immediately when idle).

### Calls between bundles

There is nothing to configure. All bundles in a session's catalog can call each other over [hya-bus](../developers/hya-bus.md#who-can-call-whom), so installing a bundle is the trust decision. `HYA_BUS_POLICY` and `HYA_BUS_DRIVER_POLICY` have no effect any more.

### Roles & `agents.<id>`

Define `@role` aliases with ordered failover candidates and pin specific agents to models or roles:

<details class="guide-detail">
<summary>Assign model roles to the main agent, planner and scout</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = "@coding"

[roles]
coding = ["anthropic/claude-sonnet-4-6", "openai/gpt-5"]
deep = ["anthropic/claude-opus-4-6#high", "openai/gpt-5#high"]
fast = "openai/gpt-5-mini"

[agents.hya-main]
model = "@coding"
reasoning = "medium"

[agents.hya-plan]
model = "@deep"

[agents.hya-scout]
model = "@fast"
reasoning = "low"
```

</details>

### `mcp.<server>`

Connect stdio or HTTP/SSE MCP servers (see [Skills, Custom Commands & MCP](../guide/skills-commands-and-mcp.md)). Server names may use ASCII letters, digits, `-`, and `_`.

<div class="docs-tabs" data-label="MCP settings">

<div id="cfg-transport" data-tab="Connection">

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `command` | `string[]` | — | Command and arguments for a local stdio MCP server. |
| `url` | `string` | — | Endpoint URL for a remote HTTP/SSE MCP server. |
| `headers` | `map<string, string>` | `{}` | HTTP headers sent with every request to `url`, such as `Authorization`. `{env:VAR}` and `{file:path}` also work inside a value, as in `"Bearer {env:TOKEN}"`. |
| `transport` | `string` | Auto | Optional transport hint (e.g. `"sse"`). |
| `env` | `map<string, string>` | `{}` | Environment variables for stdio servers (supports `{env:VAR}` and `{file:path}`). |
| `enabled` | `bool` | `true` | Enable or disable this server. |
| `timeout_ms` | `u64` | `30000` | Per-request timeout in milliseconds (up to 64 concurrent requests per connection). |

</div>

<div id="cfg-exposure" data-tab="Tool exposure">

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `description` | `string` | — | Shown to the model next to the server's namespace in the `repl-mode__run` description, where REPL Mode is offered. |
| `exposure` | `"code" \| "direct" \| "hidden"` | `"code"` | `"code"` exposes tools through `repl-mode__run` when REPL Mode is active (or directly when REPL Mode is `"normal"`). `"direct"` always advertises tools directly to the model. `"hidden"` suppresses registration. |
| `tool_exposure` | `map<pattern, exposure>` | `{}` | Per-tool or `*` glob override on top of `exposure` (exact names beat globs; longer globs beat shorter ones). |

</div>

</div>

<details class="guide-detail">
<summary>Response size limits for stdio, HTTP and SSE</summary>

Stdio replies and Streamable HTTP POST response bodies (JSON or SSE) are capped at 16 MiB. Exceeding the limit fails the request. For Streamable HTTP with SSE, the limit counts all bytes read from the POST response body, including events before the matching reply. Classic SSE uses a separate event stream outside this limit.

</details>

<details class="guide-detail">
<summary>Configure a local server and a remote endpoint</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[mcp.memory]
command = ["npx", "-y", "@modelcontextprotocol/server-memory"]
env = { API_TOKEN = "{env:MEMORY_TOKEN}" }
timeout_ms = 30000

[mcp.github]
url = "https://api.githubcopilot.com/mcp/"
headers = { Authorization = "Bearer {env:GITHUB_TOKEN}" }
description = "GitHub repositories, issues, and pull requests"
exposure = "code"
tool_exposure = { search_code = "direct", "delete_*" = "hidden" }
```

</details>

### `tools.code` and `tools.code.judge`

Configure native TypeScript REPL Mode (`repl-mode__run`) and the optional Jev classifier (`models.classify`):

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `tools.code.mode` | `"normal" \| "with_tools" \| "only"` | `"with_tools"` | `"normal"` disables REPL Mode, and is the default of the bare kernel (`--bare`); `"with_tools"` offers `repl-mode__run` alongside standard tools; `"only"` offers `repl-mode__run` as the sole tool. |
| `tools.code.repl` | `bool` | `true` | `true` keeps variables for the later scripts of a session. `false` selects the traditional Code Mode: the tool is `code-mode__run` instead and every script starts empty. A change applies after a restart. |
| `tools.code.judge.endpoint` | `string` | `"https://api.typesafe.ai/v1/systemone"` | Non-blank Jev request URL. |
| `tools.code.judge.model` | `string` | `"jev-1.14.0"` | Non-blank Jev model ID. |
| `tools.code.judge.api_key` | `string` | — | Literal key, `{env:VAR}`, or `{file:path}` (set **exactly one** of `api_key` or `api_key_file`). |
| `tools.code.judge.api_key_file` | `string` | — | Absolute path to a UTF-8 key file (`<= 64` KiB; mutually exclusive with `api_key`). |
| `tools.code.judge.timeout_ms` | `u64` (`1..=3000000`) | `20000` | Classifier timeout in milliseconds. |

<details class="guide-detail">
<summary>Configure the judge</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[tools.code.judge]
api_key = "{env:JEV_API_KEY}"
timeout_ms = 20000
```

</details>

Limits on a single run are set by the script itself, see [REPL Mode scripts](tools-and-bundles.md#repl-mode-scripts).

### `plugins.<id>`

Configure sidecar JSON-RPC 2.0 plugins (`kind` = `"rust"`, `"bun"`, `"claude"`, or `"other"`, `command` or `plugin_dir`, `enabled`, `timeout_ms`, `env`, and arbitrary `config` passed via `HYA_PLUGIN_CONFIG_JSON`; see [Plugins & Hooks](../developers/plugins-and-hooks.md)):

<details class="guide-detail">
<summary>Start a Bun plugin with custom settings</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[plugins.analyzer]
kind = "bun"
command = ["bun", "run", "/opt/plugins/analyzer.ts"]
enabled = true
timeout_ms = 15000

[plugins.analyzer.config]
strict = true
max_files = 500
```

</details>

### `context` & `provider_retry`

Control context window occupancy accounting, automatic compaction thresholds (60% Goal checkpoint, 80% auto-compaction), and upstream provider retry budgets:

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[context]
token_accounting = "auto"      # "auto" | "provider" | "estimate"
compact_max_context = 400000   # 0 disables the cap and uses raw model max_context

[provider_retry]
max_attempts = 4
backoff_base_ms = 500
backoff_max_ms = 10000
```

Set `max_attempts = 1` to disable request-level retries for transient failures. A 401 or 403
can still trigger one credential refresh for the same account, including during
compaction. The request is retried only if the token changes.

A failed model round can still retry independently if it produced no text or tool call.

<details class="guide-detail">
<summary>Round retry schedule and client notifications</summary>

If a model round still fails with a transient error, such as a connection that
cannot be opened, a 5xx response, or an interrupted stream, Hya waits and sends
the round again: after 5, 10, 20, and 40 seconds, then every minute, for up to
8 retries per turn. A round that already produced text or a tool call is not
retried. Each retry records a `hya/engine` `round_retry` event, so clients can
show why the turn is waiting: the TUI shows a countdown on its working line,
ACP editors receive a warning notice, and `hya exec` prints a line to stderr.
Errors that cannot succeed on retry, such as a 400 for insufficient credits,
end the turn at once with the provider's message.

</details>

A request rejected because the model does not support its thinking effort is
sent again at once with the next lower level, without using up a retry. The
session records a `hya/engine` `effort_fallback` event: the TUI shows a warning
in the transcript, ACP editors receive a warning notice, and `hya exec` prints a
line to stderr. See
[Unsupported effort levels](../guide/models-and-auth.md#unsupported-effort-levels).

#### `effort_fallback` event

<details class="guide-detail">
<summary>Event payload, session updates and API behavior</summary>

Clients receive it as a `StreamEvent.extensionEvent` with the payload
`{ model, requested_effort, effective_effort, reason }`: the model reference
without its `#effort` suffix, the requested level, the level sent instead
(`none` when no effort is sent and the provider's default applies), and the
provider's error (at most 300 characters), or a fixed text when the model's
catalog row excludes the level. `model` can be a failover model rather than the session's own.
Creating or updating a session with an effort its model does not list records
it too. `PUT /v2/model-effort-preferences/{provider_id}/{model_id}` records no
event: its response has the level that was saved. In Rust, read the event with
`hya_engine::core_kernel::kernel::effort_fallback::EffortFallback::parse`.

</details>

### `catalog_scopes`

Bound cached Directory/Project catalog overlays and in-memory folded session projections (see [Limits & Tuning](../advanced/tuning.md)):

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `projection_cache_budget_bytes` | `u64` (`>= 1`) | `1610612736` | Byte budget (1.5 GiB default) for cached session projections; evicts LRU idle sessions first. |
| `catalog_scopes.directory_max` | `usize` | `1024` | Maximum cached idle Directory overlays. |
| `catalog_scopes.project_max` | `usize` | `32` | Maximum cached idle Project overlays (evicting an idle Project stops its sidecars). |
| `catalog_scopes.max` | `usize` | — | Fallback capacity for any tier without an explicit limit. |
| `catalog_scopes.idle_ttl_secs` | `u64` | `1800` | Seconds before an idle overlay expires (`0` reclaims on next sweep). |

<details class="guide-detail">
<summary>Set cache budgets and idle time</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
projection_cache_budget_bytes = 2147483648

[catalog_scopes]
directory_max = 2048
project_max = 16
idle_ttl_secs = 600
```

</details>

### `admission`

Reserve independent concurrency pools for root sessions (depth `0`), direct child subagents (depth `1`), and grandchildren (depth `2`) so busy subagents can never starve root turns:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `streams` | `[u32; 3]` (`>= 1`) | `64` at depth 0, CPU-scaled at depths 1–2 | Concurrent upstream model streams at `[depth0, depth1, depth2]`. |
| `steps` | `[u32; 3]` (`>= 1`) | `128` at depth 0, CPU-scaled at depths 1–2 | Concurrent turn steps at `[depth0, depth1, depth2]` (keep `>= streams`). |
| `tools` | `[u32; 3]` (`>= 1`) | `128` at depth 0, CPU-scaled at depths 1–2 | Concurrent leaf tool executions at `[depth0, depth1, depth2]`. |
| `session_tools` | `u32` (`>= 1`) | `32` | Maximum concurrent leaf tools within a single session. |
| `queue_capacity` | `u32` (`>= 0`) | `4096` | Waiting queue slots per depth (`0` fails fast with `429 overloaded`). |
| `wait_timeout_ms` | `u32` (`>= 1`) | `30000` | Queue deadline in milliseconds. At the default only root requests time out. Other values apply to every depth. |

See [default admission pools](../advanced/tuning.md#default-admission-pools-by-session-depth) for the CPU formulas.

<details class="guide-detail">
<summary>Override the default concurrency pools and queue limits</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[admission]
streams = [64, 128, 64]
steps = [128, 256, 128]
tools = [64, 128, 64]
session_tools = 8
queue_capacity = 256
wait_timeout_ms = 15000
```

</details>

---

## Profiles and registered Projects

### Standalone profiles (`profiles/*.toml`)

Profiles live in `~/.config/hya/profiles/<name>.toml` (see [Profiles & Bundles](../advanced/profiles-and-bundles.md)). They accept every `config.toml` key **except** `schema_version` and `profile`, plus `description` and `extends` (up to 8 inheritance levels, cycle-checked). `default` is selected automatically and its file is optional. Create a profile with `hya profile create <name>`. Each profile keeps its session database, server, and TUI state in its own state directory (`<state>/profiles/<name>/`; `default` uses `<state>` itself); a Project's `profile` key selects only the config overlay, not the state directory.

<div class="docs-tabs" data-label="Profile examples">

<div id="cfg-base" data-tab="Default">

```toml
#:schema https://hya.ed-aisys.com/schema/v3/profile.json
description = "Everyday default profile"
default_model = "anthropic/claude-sonnet-4-6"
reasoning = "medium"
```

</div>

<div id="cfg-review" data-tab="Review">

Extend the default profile with a review permission preset and a different main agent model.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/profile.json
description = "Read-only code review profile"
extends = "default"
permission_preset = "review"
reasoning = "high"

[agents.hya-main]
model = "anthropic/claude-opus-4-6"
```

</div>

<div id="cfg-offline" data-tab="Offline">

Disable the built-in network bundle for this profile.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/profile.json
description = "Air-gapped profile with network tools disabled"
extends = "default"

[bundles.builtin]
profile = "full"
disable = ["hya/network"]

[bundles."hya/network"]
webfetch = { enabled = false }
```

</div>

</div>

### Project `.hya/config.toml` & `.hya/config.local.toml`

Loaded only from registered Project roots with saved `trust = "all"` (`trust = "none"` on any root blocks opening the Project).

- **Allowed keys:** `default_model`, `default_agent`, `reasoning`, `profile`, `roles`, `agents`, `mcp`, `tools`, `context`, `bundles`, and `plugins`.
- Project files cannot set `permissions_file`, `permission_preset` or permission rules.

<details class="guide-detail">
<summary>Restrictions on profiles, bundles and plugins</summary>

- Neither file can select a user `profile` whose `permission_preset` switches to `bypass` or sets `bypass_ignores_deny = true`. A bypass preset set in your own base config still applies when a Project file selects a profile without a preset.
- Under `bundles.builtin`, Project files may only add known first-party IDs to `enable` (cannot change `profile` or set `disable`).
- Under `plugins.<id>`, Project files may only set `enabled` and `config` for plugins already declared by the user or a Project plugin manifest.

</details>

---

## Provider and model declarations (`models.toml`)

For guided setup before editing this file, see [Connect a model](../getting-started/connect-a-model.md).

`~/.config/hya/models.toml` uses `schema_version = 1` (see [Models & Auth](../guide/models-and-auth.md)). Credentials saved via `/key` or `hya auth login` (`auth.json`) always take precedence over `api_key` in `models.toml`.

### Built-in provider presets

When `<id>` matches a preset below, `kind`, `base_url`, and environment variable lookup work out of the box without declaring a table unless you want custom overrides:

| Preset ID | Protocol `kind` | Default `base_url` | Auto-detected env vars |
| --- | --- | --- | --- |
| `anthropic` | `anthropic` | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `openai` | `openai` | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `google` | `google` | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `grok` | `openai` | `https://api.x.ai/v1` | `XAI_API_KEY` |
| `openrouter` | `openai` | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| `ollama` | `openai` | `http://127.0.0.1:11434/v1` | *(local discovery)* |
| `lmstudio` | `openai` | `http://127.0.0.1:1234/v1` | *(local discovery)* |

### `[catalog]` & `[providers.<id>]` keys

<div class="docs-tabs" data-label="Provider configuration keys">

<div id="cfg-provider" data-tab="Connection">

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `providers.<id>.kind` | `string` | Preset default | Protocol codec (`anthropic`, `openai`, `google`, `grok`, etc.). Required for custom provider IDs. |
| `providers.<id>.base_url` | `string` | Preset default | Upstream API base URL. Required for custom provider IDs except when a process bundle handles its own connection. This includes `endpoint: "none"` and older subscription providers that omit both `endpoint` and `oauth`. |
| `providers.<id>.api_key` | `string` | — | Literal key, `{env:VAR}`, or `{file:path}` (`auth.json` takes priority). |
| `providers.<id>.enabled` | `bool` | `true` | Enable or disable this provider route. |
| `providers.<id>.headers` | `map<string, string>` | `{}` | Extra request headers. Account headers override matching names regardless of case for discovery, probes and completions. |
| `providers.<id>.proxy` | `string` | — | `http://` or `https://` proxy for every request made for this provider (inference, model discovery, sign-in and token refresh). Overrides `HTTPS_PROXY` / `HTTP_PROXY` and `NO_PROXY`; SOCKS is not supported. Credentials in the URL (`http://user:pass@host:port`) are sent to the proxy and shown redacted by the API. |

</div>

<div id="cfg-catalog" data-tab="Catalog">

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `catalog.models_dev` | `bool` | `true` | Sync model metadata from `models.dev`. |
| `catalog.litellm` | `bool` | `true` | Use the LiteLLM price catalog as a last fallback. Set to `false` to disable it. |
| `catalog.refresh_ttl_hours` | `u64` | `24` | Cache TTL in hours for the models.dev and LiteLLM catalogs. |
| `catalog.discover_local` | `bool` | `true` | Probe local Ollama and LM Studio endpoints automatically. |

</div>

<div id="cfg-models" data-tab="Models & retries">

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `providers.<id>.include` / `exclude` | `string[]` | `[]` | Glob filters (`*`, `?`) applied to discovered model IDs. |
| `providers.<id>.prompt_cache` | `bool` | Kind default | Override route-level prompt caching. |
| `providers.<id>.retry` | `ProviderRetryFile` | Inherits `[provider_retry]` | Per-provider `max_attempts`, `backoff_base_ms`, `backoff_max_ms`. |
| `providers.<id>.compat` | `Compat` | — | Wire compatibility flags (`reasoning_field`, `max_tokens_field`, `require_reasoning_replay`, `disable_thinking_on_off`, `supports_stream_options`, `supports_developer_role`, `headers`). `require_reasoning_replay = true` puts the reasoning field on every assistant message, empty when the message had no reasoning; `false` never sends it. By default Hya does so for known DeepSeek, GLM, Kimi, QwQ, MiniMax and Muse models unless the effort is `off`, and for any model once the history holds its reasoning. |
| `providers.<id>.models` | `array` or `table` | — | Model IDs/objects array or `[providers.<id>.models."<model-id>"]` override tables (`name`, `kind`, `limit`, `reasoning`, `modalities`, `tools`, `prompt_cache`, `cost`, `compat`). |

If an OpenAI Chat Completions endpoint requires `"thinking": {"type": "disabled"}` to turn off reasoning, set `compat = { disable_thinking_on_off = true }` on that provider or model. The flag defaults to `false`. A model setting overrides the provider setting. Hya sends the switch only for explicit `off` or `none` requests. The setting applies to every caller using that route. To limit it to [Auto](../guide/auto-review.md), configure a separate reviewer route.

</div>

</div>

### `models.toml` examples

<div class="docs-tabs" data-label="Model declaration examples">

<div id="cfg-cloud" data-tab="Cloud">

Use the Anthropic preset and refresh the catalog daily.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

[catalog]
models_dev = true
litellm = true
refresh_ttl_hours = 24
discover_local = true

[providers.anthropic]
api_key = "{env:ANTHROPIC_API_KEY}"
models = [
  "claude-sonnet-4-6",
  { id = "claude-opus-4-6", reasoning = true, limit = { context = 200000, output = 32000 } },
]
```

</div>

<div id="cfg-gateway" data-tab="Gateway">

Filter models and adjust request fields for an OpenAI-compatible endpoint.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

[providers.corp]
kind = "openai"
base_url = "https://llm.corp.example.com/v1"
api_key = "{env:CORP_LLM_KEY}"
include = ["gpt-*", "qwen-*"]
exclude = ["*-preview"]
headers = { "X-Team" = "platform" }
compat = { reasoning_field = "reasoning_content", max_tokens_field = "max_completion_tokens" }
retry = { max_attempts = 5, backoff_base_ms = 400 }
```

</div>

<div id="cfg-local" data-tab="Local">

Pin a model served by Ollama.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

[providers.ollama]
models = ["qwen3-coder:30b"]
```

</div>

<div id="cfg-metadata" data-tab="Metadata">

Set token limits, reasoning levels, input formats and prices for a single model.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

[providers.corp]
kind = "openai"
base_url = "https://llm.corp.example.com/v1"

[providers.corp.models."deepseek-r1"]
name = "DeepSeek R1 (Internal)"
limit = { context = 131072, output = 16384 }
reasoning = { default = "high", variants = ["low", "medium", "high"] }
modalities = { input = ["text"], output = ["text"] }
tools = true
prompt_cache = true
cost = { input = 0.55, output = 2.19, cache_read = 0.14 }
```

</div>

</div>

<details class="guide-detail">
<summary>How Hya resolves model prices and cache costs</summary>

Model prices are in USD per million tokens. Hya checks these sources in order:

1. The model's `cost = { ... }` in `models.toml`.
2. The provider's `/models` discovery response.
3. The synced [models.dev](https://models.dev/) registry.
4. The offline model registry bundled with Hya.
5. The [LiteLLM price catalog](https://models.litellm.ai/), if `catalog.litellm` is enabled.

A `cost = { ... }` on any model, including a built-in provider's model, overrides every fetched price: each rate it sets wins. LiteLLM only prices a model when none of the earlier sources has a price. Its lookup matches the provider ID (not the protocol `kind`) and tries the provider-qualified model ID before the bare model ID. It only uses base-tier rates; tiered, batch, flex, and priority rates are ignored.

The first source with a price supplies `input` and `output`. A cache rate that source omits (`cache_read`, `cache_write`) comes from the next source in the list that has it. LiteLLM fills a missing cache rate only for a `cost = { ... }` override. If no source has the cache rate, Hya prices those cache tokens at the `input` rate, so set `cache_read` and `cache_write` in an override when the provider bills them differently.

</details>

<details class="guide-detail">
<summary>When tool results include images</summary>

For protocols that support tool-result images, Hya forwards images from tools such as `read` on the next model request when `modalities.input` includes `image` or the model's image support is unknown. An explicit input list without `image`, such as `modalities.input = ["text"]`, disables this forwarding. A custom model can have unknown image support when `catalog.models_dev = false` and `modalities.input` is omitted.

</details>

---

## Tool provider order (`tool-priority.toml`)

Several bundles can provide a tool with the same name. All of them stay installed, and the first available one in this order serves the name:

1. The order of [the Project](#the-order-of-a-project), if it has one for that tool and you fully trust it.
2. Your order in `tool-priority.toml`, if you set one for that tool.
3. Project bundles, then globally installed ones, then the built-in tool. Within one level, the bundle you installed later comes first.

`hya` maintains `tool-priority.toml` next to `config.toml`. It lists every tool name that several installed bundles, plugins or `hya` itself provide:

```toml
[grep]
providers = ["acme/semantic-grep", "builtin"]
set_by = "auto"

[glob]
providers = ["builtin", "acme/fast-glob"]
set_by = "user"
```

| Key | Type | Description |
| --- | --- | --- |
| `<tool>.providers` | `string[]` | The providers of the tool, highest first: a bundle ID, `plugin:<id>`, or `builtin`. |
| `<tool>.set_by` | `"auto"` or `"user"` | Who decides the order. An entry without this key is yours. |

- **To change an order**, run [`hya bus priority <tool> <provider>...`](cli.md#hya-bus), press `u` or `d` on a provider in `/bus`, or move the names in `providers` yourself. `hya` then sets `set_by = "user"` and keeps your order. You can also add an entry yourself.
- **To return a tool to `hya`**, run `hya bus priority <tool> --auto`, press `a` in `/bus`, set `set_by` to `"auto"`, or delete the entry. To return every tool, delete or empty the file. `hya` waits a second before it writes a new one, because some editors empty a file before they save it.
<details class="guide-detail">
<summary>Automatic and manual ordering</summary>

- **`auto` entries** follow the default order, so a newly installed bundle goes first. The entry disappears when only one provider is left.
- **`user` entries** never change their order. New providers go to the end. Absent ones keep their place, and the entry stays when only one provider is left.

</details>

<details class="guide-detail">
<summary>Reloads, invalid files and profile changes</summary>

An edit applies to the running daemon without a restart. Active turns keep the order they started with. Your comments stay. If the file is a symbolic link, `hya` writes the file it points to. If the file is invalid, `hya` reports the path and the key and does not write to it. A running daemon keeps the last valid order, and a new one starts with the default order. `hya config validate` checks the file, and `hya config paths` prints its location.

The file covers everything that is installed, so it stays the same when you disable a bundle or switch profiles. Runs with `--bare`, `--pure` or `--bundles` never write it, and `--pure` does not read it. If the directory is read-only, `hya` logs a warning and still applies your order. `hya` keeps its own record of the last written order in `.tool-priority.json`; do not edit that one.

</details>

<details class="guide-detail">
<summary>Project bundles and installation order</summary>

Project bundles are not listed. Inside their project, they come first by default. If you set an order for a tool, they follow the providers you listed. You can add the ID of a project bundle to your entry to rank it.

Updating a bundle keeps its place. Removing it and installing it again makes it the newest. For project bundles, `hya` records install times in `.hya/bundles/.install-times.json`. Commit this file to share the order. A bundle that you copied there by hand has no time, so it ranks below the others, by ID.

</details>

<details class="guide-detail">
<summary>Provider fallback and the protected read tool</summary>

If a provider cannot be called, the next one serves: it is disabled or removed, its library does not load, or its process does not start. The next provider checks the arguments and asks for permission itself. Later turns show its description of the tool. `hya bundle refresh` gives the first one another try. Once a provider has received a call, its result stands: an error, a timeout or a crash never runs the next provider.

`read` is protected. A bundle can only replace it with a native tool that declares `overrides` for the built-in one. Other bundles with a `read` tool are not listed.

</details>

### The order of a Project

A Project can have its own order in `<project>/.hya/tool-priority.toml`. It applies only when the Project's checkout trust is `all` (`hya trust all <path>`), and then completely. With any other trust level the file has no effect. When you lower the trust, the order ends with the next turn.

```toml
[grep]
providers = ["acme/semantic-grep"]
```

The file holds only what you set. `hya` never adds entries and never writes the file unless you ask for a change, so nothing changes in a repository by itself. Every entry is yours, so the file has no `set_by`. With that key, the file is invalid.

- **To change it**, add `--project` to [`hya bus priority`](cli.md#hya-bus) in the Project's directory, press `p` in `/bus` to save your changes for the Project, or edit the file.
- **To remove an entry**, run `hya bus priority <tool> --auto --project`. Without entries or comments of your own, the file goes away.
- **Providers it does not list** follow in the order that applies without the entry: your own order, then the default one. A provider that is not installed is no error and keeps its place.

<details class="guide-detail">
<summary>Multiple roots, nested directories and live changes</summary>

The order applies to the sessions of this Project only. It is found like `.hya/config.toml`: in the registered roots of the Project, also for sessions in a directory below them or opened through a link. In a Project with several roots, the first fully trusted root with an entry for the tool decides. A change goes to the root that contains the directory, and is refused if an earlier root already sets the tool.

An edit applies to the running daemon without a restart, while active turns keep their order. An invalid file is reported with its path and key and is never overwritten. The last valid order stays in use. After a restart, the order without the file applies until you fix it. If the file is a symbolic link, `hya` writes the file it points to, and neither reads nor writes one outside the Project. `--pure` ignores it.

</details>

---

## User-local permissions and Project trust

`~/.config/hya/permissions.toml` uses `schema_version = 1` (see [Projects, Permissions & Safety](../guide/projects-and-permissions.md)). Rules evaluate in strict **`deny` → `ask` → `allow`** order across global, active preset, and matching Project layers.

| Key | Type | Default | Description |
| --- | --- | --- | --- |
| `schema_version` | `u32` | **Required (`1`)** | Permissions file schema version. |
| `default_mode` | `string` | `"default"` or [local headless fallback](../advanced/automation.md#headless-checkout-trust-and-permissions) | An explicit value suppresses automatic headless bypass. Initial permission mode (`default`, `accept_edits`, `plan`, `dont_ask`, `bypass`). Aliases: `manual`, `acceptEdits`, `auto_edits`, `dontAsk`, `yolo`, `danger`, `bypassPermissions`. `"Auto"` or a bundle mode `<bundle-id>/<mode-id>` applies to [new sessions](../guide/projects-and-permissions.md); any other value is rejected. |
| `bypass_ignores_deny` | `bool` | `false` | When `true`, `bypass` (`--yolo`) also skips explicit `deny` rules. |
| `allow`, `ask`, `deny` | `string[]` | `[]` | Rule patterns such as `"Bash(git status)"`, `"Bash(git push *)"`, `"Read(.env)"`, `"WebFetch"`, `"Task(hya-scout)"`, `"mcp__docs__*"`. |
| `additional_directories` | `string[]` | `[]` | Extra absolute directories granted workspace read/search access. |
| `remembered` | `RememberedRule[]` | `[]` | Daemon-managed `"Always allow"` entries (`{rule, action, pattern?}`). |
| `[presets.<name>]` | `table` | — | Named policy (`default_mode`, `bypass_ignores_deny`, `allow`, `ask`, `deny`, `additional_directories`) selected via `permission_preset`. |
| `[projects."<canonical-path>"]` | `table` | — | Per-root policy with preset fields plus `trust` (`"none" \| "limited" \| "all"`), `updated_at`, and `remembered`. A key that no longer resolves, or that resolves to a root another key names exactly, is kept as written, logs a warning, and applies to no Project. |

<div class="docs-tabs" data-label="Permission examples">

<div id="cfg-rules" data-tab="Global">

```toml
#:schema https://hya.ed-aisys.com/schema/v3/permissions.json
schema_version = 1
default_mode = "default"
allow = ["Bash(git status)", "Bash(git diff *)"]
ask = ["Bash(git push *)"]
deny = ["Read(.env)", "Read(*.pem)"]
additional_directories = ["/opt/shared-schemas"]
```

</div>

<div id="cfg-presets" data-tab="Presets">

```toml
#:schema https://hya.ed-aisys.com/schema/v3/permissions.json
schema_version = 1

[presets.review]
default_mode = "plan"
allow = ["Bash(cargo check *)", "Bash(git log *)"]
deny = ["Write", "Edit"]

[presets.ci]
default_mode = "dont_ask"
allow = ["Edit", "Write", "Bash(cargo test *)"]
deny = ["Read(.env)"]
```

</div>

<div id="cfg-trust" data-tab="Project">

Replace the example paths with canonical checkout paths. Grant `all` only to repositories you trust.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/permissions.json
schema_version = 1

[projects."/workspace/src/hya-app"]
trust = "all"
default_mode = "accept_edits"
allow = ["Bash(bun test *)", "mcp__docs__search"]
ask = ["WebFetch"]
remembered = [{ rule = "Bash(git status *)", action = "bash_simple" }]

[projects."/workspace/Downloads/untrusted-repo"]
trust = "limited"
```

</div>

</div>

---

## TUI configuration (`tui.toml`)

`~/.config/hya/tui.toml` declares layout, theme, statusline, composer, and keybinding defaults (`version = 2`; see [Interactive Mode](../guide/interactive.md)). Run `/config init` in the TUI to create a starter file and `/config reload` after edits. Interactive runtime toggles (`/theme`, `/vim`, `/keybind`, pane splits) are saved separately in `~/.local/state/hya/tui-state.json` and override `tui.toml` field by field.

<div class="docs-tabs" data-label="TUI settings and examples">

<div id="cfg-interface" data-tab="General">

| Key / Table | Values / Fields | Description |
| --- | --- | --- |
| `version` | `2` | TUI config schema version. |
| `preset` | `"statusline"`, `"minimal"`, `"dock"`, `"workspace"`, or custom `[presets.<name>]` | Active layout preset. |
| `theme` | `"auto" \| "hya" \| "light" \| "contrast" \| "ember"` | Color theme. |
| `vim` | `bool` | Enable Vim modal editing in the composer. |
| `notifications` | `bool` | Desktop notifications when background turns finish or request approval. |
| `permission_mode` | `string` | Initial TUI permission mode override. |
| `[startup]` | `enabled`, `resources` (`"compact" \| "full"`), `sections` (`context`, `skills`, `commands`, `mcp`, `bundles`, `extensions`), `quiet` | Startup banner visibility and resource summary. |

<details class="guide-detail">
<summary>Full layout example with startup, statusline and composer settings</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/tui.json
version = 2
preset = "statusline"
theme = "hya"
vim = true
notifications = true
permission_mode = "default"

[startup]
enabled = true
resources = "compact"
sections = ["context", "skills", "commands", "mcp", "bundles", "extensions"]
quiet = false

[statusline]
enabled = true
placement = "below"
segments = ["model", "mode", "cwd", "git", "ctx", "tokens", "jobs"]

[composer]
style = "box"
border_info = []

[composer.paste]
collapse_lines = 10
collapse_chars = 1000
wrap = true
image_resize = true

[todos]
enabled = true
max_rows = 4

[sidebar]
enabled = false

[commands]
skill_commands = true
```

</details>

</div>

<div id="cfg-layout" data-tab="Layout">

| Key / Table | Values / Fields | Description |
| --- | --- | --- |
| `[statusline]` | `enabled`, `placement` (`"below" \| "band"`), `segments` (`model`, `mode`, `ctx`, `connection`, `agent`, `cwd`, `git`, `tokens`, `jobs`, `session`) | Bottom status bar placement and ordered segments (`model`, `mode`, `ctx`, `connection` stay pinned on narrow terminals). `jobs` shows the number of running background jobs and is hidden when none runs. |
| `[composer]` | `style` (`"box" \| "band"`), `border_info` (`Segment[]`), `paste` (`collapse_lines`, `collapse_chars`, `wrap`, `image_resize`) | Prompt box framing and large-paste folding behavior. |
| `[todos]` | `enabled` (`bool`), `max_rows` (`1..=6`) | Inline open-todo preview above the composer. |
| `[subagents]` / `[sidebar]` | `enabled` (`bool`) | Toggle subagent bar or right session sidebar (`sidebar.enabled = true` activates tiled workspace mode). |
| `[presets.<name>]` | `extends` + component/pane tables | Custom named layout presets (up to 8 `extends` levels). |

<details class="guide-detail">
<summary>Create a focus preset that extends dock</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/tui.json
version = 2
preset = "focus"

[presets.focus]
extends = "dock"
statusline = { placement = "band", segments = ["model", "connection", "ctx"] }

[presets.focus.startup]
quiet = true

[presets.focus.todos]
max_rows = 6
```

</details>

</div>

<div id="cfg-shortcuts" data-tab="Keys & panes">

| Key / Table | Values / Fields | Description |
| --- | --- | --- |
| `[keys]` | `<Key> = { command = "/...", scope = "workspace" \| "conversation" }` | Declarative keyboard shortcuts (overridden if `tui-state.json` has saved `/keybind` customizations). |
| `[commands]` | `skill_commands` (`bool`) | Include `/skill:<name>` entries in the `/` completion menu. |
| `[panes."<bundle>#<pane>"]` | `enabled` (`bool`) | Enable or disable dynamic panes contributed by TUI v2 bundles. |

<details class="guide-detail">
<summary>Bind shortcuts and enable the subagent pane</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/tui.json
version = 2

[keys]
F6 = { command = "/layout focus left", scope = "workspace" }
"Alt+G" = { command = "/diff", scope = "conversation" }

[panes."hya/multi-agent#subagents"]
enabled = true
```

</details>

</div>

</div>

---

## Per-bundle configuration

Configure any bundle either in its own file at `~/.config/hya/bundles/<publisher>/<name>.toml` (or `<project>/.hya/bundles/<dir>/config.toml` for Project bundles) or inline under `[bundles."<publisher>/<name>"]` in `config.toml` / `profiles/*.toml`. Inline values merge on top of external files; `{env:VAR}` and `{file:path}` references resolve when read.

| Official Bundle | External File | Supported Settings |
| --- | --- | --- |
| [`hya/auto-review`](../guide/auto-review.md) | `bundles/hya/auto-review.toml` | `model` (defaults to the session model), `timeout_secs` (default `90`), `trusted_destinations` (default `[]`) |
| `hya/network` | `bundles/hya/network.toml` | `webfetch = { enabled = true, allow_private_networks = false }`, `websearch = { enabled = true, provider = "exa" \| "parallel", endpoint?, key? }` |
| `hya/coding-extras` | `bundles/hya/coding-extras.toml` | `formatter = bool \| map<name, { command, extensions, environment?, disabled? }>`, `lsp = bool \| map<name, { command, extensions, disabled?, env?, initialization? }>` |
| `hya/workspace-files` | `bundles/hya/workspace-files.toml` | `references = map<name, path_or_git>` (mounted into prompts as `<available_references>` with automatic external-directory read access) |
| `hya/compaction` | `bundles/hya/compaction.toml` | `compaction = { keep_recent = 6 }` |
| `hya/multi-agent` | `bundles/hya/multi-agent.toml` | `subagents = { max_concurrency?, per_run_budget = 1024, per_team_turn_budget = 1024, per_team_message_budget = 1024 }`, `summary_max_tokens = 4096` |
| `hya/loop` | `bundles/hya/loop.toml` | `loop = { evaluator_model? = "provider/model" }` (Loop still reads the legacy `goal.evaluator_model` setting as a fallback) |

<div class="docs-tabs" data-label="Bundle configuration examples">

<div id="cfg-network" data-tab="Network">

Example `~/.config/hya/bundles/hya/network.toml`

```toml
[webfetch]
enabled = true
allow_private_networks = false

[websearch]
enabled = true
provider = "exa"
key = "{env:EXA_API_KEY}"
```

</div>

<div id="cfg-coding" data-tab="Coding extras">

Example `~/.config/hya/bundles/hya/coding-extras.toml`

```toml
[formatter.rustfmt]
command = ["rustfmt", "$FILE"]
extensions = [".rs"]

[lsp.rust-analyzer]
command = ["rust-analyzer"]
extensions = [".rs"]
```

</div>

</div>

---

## JSON Schemas & validation

Validate the files for your current directory before reloading. Check the effective settings to confirm which overrides won.

```sh
hya config validate --dir "$PWD"
hya config show --effective
```

<details class="guide-detail">
<summary>Editor schemas and local schema export</summary>

Add a `#:schema` header with the matching URL for autocompletion and validation in Taplo or Even Better TOML.

| File | Version field | Schema URL |
| --- | --- | --- |
| `config.toml` | `schema_version = 3` | `https://hya.ed-aisys.com/schema/v3/config.json` |
| `models.toml` | `schema_version = 1` | `https://hya.ed-aisys.com/schema/v3/models.json` |
| `permissions.toml` | `schema_version = 1` | `https://hya.ed-aisys.com/schema/v3/permissions.json` |
| `profiles/*.toml` | None | `https://hya.ed-aisys.com/schema/v3/profile.json` |
| `tui.toml` | `version = 2` | `https://hya.ed-aisys.com/schema/v3/tui.json` |

To export the configuration schema locally, run

```sh
hya config schema config --output config.schema.json
```

</details>
