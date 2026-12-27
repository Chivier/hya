# Troubleshooting, Paths & Environment

Find the files Hya uses, check environment overrides, or jump straight to a symptom.

[Startup & ports](#startup-port--daemon-issues) · [Database locks](#daemon-holds-the-database-but-does-not-answer) · [Models & permissions](#model-auth--permission-issues) · [Relay](#trouble-relay) · [WSL 2](#trouble-wsl)

Start with `hya doctor` in the affected environment. It checks configuration, credential file permissions, daemon health, bundles and TUI assets. Remove secrets, personal paths and project details before sharing diagnostic output.

```sh
hya doctor
```

## Part 1: File locations & environment variables

### User directory roots (`HYA_HOME` & XDG)

Run this from the affected project to see the resolved directories, active profile and Project files.

```sh
hya config paths --json
```

A non-empty `HYA_HOME` takes precedence over all four XDG settings. Otherwise, each root uses its own XDG variable or the default path.

<div class="docs-tabs" data-label="Directory layout">

<div id="trouble-default" data-tab="Defaults">

| Root | Directory |
| --- | --- |
| **Config** | `~/.config/hya` |
| **Data** | `~/.local/share/hya` |
| **State** | `~/.local/state/hya` |
| **Cache** | `~/.cache/hya` |

</div>

<div id="trouble-home" data-tab="HYA_HOME">

| Root | Directory |
| --- | --- |
| **Config** | `$HYA_HOME/config` |
| **Data** | `$HYA_HOME/data` |
| **State** | `$HYA_HOME/state` |
| **Cache** | `$HYA_HOME/cache` |

To preview an alternate root for one command, run

```sh
HYA_HOME=/srv/hya hya config paths --json
```

</div>

<div id="trouble-xdg" data-tab="XDG">

| Root | Directory |
| --- | --- |
| **Config** | `$XDG_CONFIG_HOME/hya` |
| **Data** | `$XDG_DATA_HOME/hya` |
| **State** | `$XDG_STATE_HOME/hya` |
| **Cache** | `$XDG_CACHE_HOME/hya` |

</div>

</div>

### Key files on disk

Paths below are relative to the selected root. For non-default profiles, look under `<state>/profiles/<name>/` for session and TUI files.

<div class="docs-tabs" data-label="Files by root">

<div id="trouble-config" data-tab="Config">

| Relative path | Purpose |
| --- | --- |
| `config.toml` | Core backend configuration (`schema_version = 3`). `--config` overrides `$HYA_CONFIG`. |
| `models.toml` | Provider endpoints and model overrides (`schema_version = 1`). |
| `permissions.toml` | Saved `allow`/`ask`/`deny` rules, named presets, remembered grants, and checkout trust (`schema_version = 1`). |
| `tool-priority.toml` | [Order of the providers](configuration.md#tool-provider-order-tool-prioritytoml) of tools with the same name. `hya` maintains it, with its own record in `.tool-priority.json`. |
| `profiles/*.toml` | Standalone configuration profiles (`--profile <name>` or `$HYA_PROFILE`). |
| `bundles/<publisher>/<name>.toml` | Per-bundle TOML settings (merged underneath inline `[bundles."..."]` tables). |
| `tui.toml` | Declarative TUI layout, theme, statusline, and shortcut defaults (`version = 2`). |

<details class="guide-detail">
<summary>Registry, skills, commands and workflows</summary>

| Relative path | Purpose |
| --- | --- |
| `bundle-registries.json` | Custom static Registry v2 roots (`hya bundle registry ...`). |
| `skills/`, `commands/`, `workflows/` | User-level `SKILL.md` directories, `/command` Markdown templates, and `*.hya.md` Workflows. |

</details>

</div>

<div id="trouble-data" data-tab="Data">

Keep authentication files private. Use [Connect a model](../getting-started/connect-a-model.md) to manage credentials.

| Relative path | Purpose |
| --- | --- |
| `auth.json` | Saved API keys and OAuth tokens (`0600` file mode inside a `0700` directory). |
| `auth-registrations.json` | Issued OAuth client registrations preserved across `hya auth logout` (removed by `--forget`). |
| `bundles/{registry.sqlite3,archives/,native/}` | Installed user bundles, verified `.hyabundle` archives (keep `archives/` with `registry.sqlite3` when backing up), and extracted native libraries. |

</div>

<div id="trouble-state" data-tab="State">

| Relative path | Purpose |
| --- | --- |
| `profiles/<name>/` | State directory for a named profile. The default profile uses the state root. |
| `sessions.db` | SQLite event log and registered Projects. Override the location with `--db`. |
| `sessions.db.{server.json,runtime-owner.lock,server.log}` | Daemon discovery, ownership lock and logs. These follow `--db`. |
| `sessions.db.relay-identity.json` | Relay room identity and pre-shared key (`0600`; follows `--db`). |
| `tui-state.json` | Interactive TUI state (theme, `/keybind` overrides, pane layout, extension trust). |
| `prompt-history/<hash>.jsonl` | TUI prompt history per launch directory (`0600`; stored under `<state>/prompt-history/` for `default` and `<state>/profiles/<name>/prompt-history/` for non-default profiles; see [Prompt history](../guide/interactive.md#prompt-history)). |
| `hya.log` | Terminal launcher and WebUI host log (`0600`; rotates at 4 MiB). The same permission rules apply as for the daemon log. |

<details class="guide-detail">
<summary>Directory, database and log permissions</summary>

Hya creates state and profile directories with mode `0700` and narrows wider directories owned by the current user. The database, new `-wal` and `-shm` files, discovery metadata, lock and daemon log use `0600`.

Hya also narrows existing database permissions and those of regular sidecars owned by the server user. When opening a log, Hya narrows the current file and any retained `.1` file if they are regular files it owns.

</details>

</div>

<div id="trouble-cache" data-tab="Cache">

| Relative path | Purpose |
| --- | --- |
| `models-registry.json`, `models-litellm.json`, `models-discovered/` | Cached `models.dev` catalog, cached LiteLLM price catalog, and per-provider `/models` discovery results. |
| `registry/`, `scratch/<session_id>/` | Verified bundle download cache and temporary `--temp` session directories. |

</div>

</div>

### Project-local folder (`<project-root>/.hya/`)

For registered Projects, check [checkout trust](../guide/projects-and-permissions.md) before troubleshooting missing files. Hya skips the repository’s `.hya/` directory under `limited` trust. See [Project overrides](configuration.md#profiles-and-registered-projects) for the settings allowed under `all`.

<div class="docs-tabs" data-label="Project files">

<div id="trouble-project" data-tab="Settings">

| Path | Purpose |
| --- | --- |
| `<root>/AGENTS.md` | Project instructions loaded into session context. |
| `<root>/.hya/config.toml`, `config.local.toml` | Shared and gitignored machine-local Project config overrides. |
| `<root>/.hya/tool-priority.toml` | The Project's own [order of tool providers](configuration.md#the-order-of-a-project). |

</div>

<div id="trouble-skills" data-tab="Skills & commands">

| Path | Purpose |
| --- | --- |
| `<root>/.hya/skills/<name>/SKILL.md` (or `.agents/skills/`) | Project skills. |
| `<root>/.hya/commands/**/*.md` | Project slash commands. |
| `<root>/.hya/workflows/*.hya.md` | Project Workflows. |

</div>

<div id="trouble-extensions" data-tab="Extensions">

| Path | Purpose |
| --- | --- |
| `<root>/.hya/bundles/<dir>/` | Project-scoped bundles and their `config.toml`. |
| `<root>/.hya/plugins/<name>/plugin.toml` | Project-scoped sidecar plugins. |

</div>

</div>

### Environment variables

#### Paths, configuration & runtime selection

<div class="docs-tabs" data-label="Runtime environment">

<div id="trouble-paths" data-tab="Paths">

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_HOME` | — | Unified parent directory for `config`, `data`, `state`, and `cache`. |
| `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` | `~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache` | Standard XDG base directories (`hya/` appended). |
| `HYA_CONFIG` | `<config>/config.toml` | Base backend config file (overridden by `--config`). |
| `HYA_MODELS_CONFIG` | Sibling `models.toml` | Override `models.toml` path. |
| `HYA_PERMISSIONS_CONFIG` | Sibling `permissions.toml` | Override `permissions.toml` path. |
| `HYA_TUI_TOML` / `HYA_TUI_STATE` | `<config>/tui.toml` / `<profile state>/tui-state.json` | Explicit paths for declarative `tui.toml` and interactive `tui-state.json`. |

</div>

<div id="trouble-runtime" data-tab="Session">

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_PROFILE` | `config.toml` `profile` or `default` | Active standalone profile name (overridden by `--profile`). |
| `HYA_MODEL` | `config.toml` `default_model` | Default `provider/model` when `--model` is omitted. |
| `HYA_BUILTIN_BUNDLES` | `config.toml` `[bundles.builtin]` | Bundle selection spec (same syntax as `--bundles`; overridden by `--bare` / `--bundles`). |
| `VISUAL` / `EDITOR` | `vi` | External editor used by `/editor` and `/config edit`. |

</div>

<div id="trouble-network" data-tab="Network">

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_RELAY_LINK` | — | Secret `hya://...` link consumed by `hya attach` and `hya relay bridge` (scrubbed from child processes). |
| `SSL_CERT_FILE` | System + WebPKI roots | Custom PEM CA bundle for outbound HTTPS calls behind corporate TLS proxies. |

</div>

</div>

#### Catalog, tuning & offline/installer overrides

<div class="docs-tabs" data-label="Catalog and runtime overrides">

<div id="trouble-catalog" data-tab="Catalog">

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_DISABLE_MODELS_FETCH` | `0` | Set `1` to disable the remote `models.dev` and LiteLLM catalogs: Hya fetches neither and ignores their cached copies, including cached LiteLLM prices. |
| `HYA_DISABLE_LOCAL_DISCOVERY` | `0` | Set `1` to skip automatic local Ollama / LM Studio discovery. |
| `HYA_REGISTRY_URL` | [Official catalog](../advanced/profiles-and-bundles.md#single-file-catalogs-registryjson) | Replace the default `official` registry with a Registry v2 URL or another single-file catalog `registry.json`. A catalog replaces the `official` registry, so it must carry the chrono-foundry/hya release signature. |
| `HYA_REGISTRY_NO_CACHE` | `0` | Set `1` to bypass the bundle artifact download cache. |

</div>

<div id="trouble-limits" data-tab="Limits">

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_TOKEN_ACCOUNTING` | `auto` | Override `context.token_accounting` (`auto`, `provider`, `estimate`). |
| `HYA_COMPACT_MAX_CONTEXT` | `400000` | Override `context.compact_max_context` (`0` disables the compaction window cap). |
| `HYA_COMPACTION_KEEP_RECENT` | `6` | Override `compaction.keep_recent` in `hya/compaction`. |
| `HYA_COMPACTION_SUMMARY_MAX_TOKENS` | `4096` | Override subagent terminal handoff `summary_max_tokens` in `hya/multi-agent`. |

<details class="guide-detail">
<summary>Provider retries and subagent budgets</summary>

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_PROVIDER_RETRY_MAX_ATTEMPTS`, `HYA_PROVIDER_RETRY_BACKOFF_BASE_MS`, `HYA_PROVIDER_RETRY_BACKOFF_MAX_MS` | Engine defaults | Override provider retry attempts and backoff durations (ms). |
| `HYA_SUBAGENT_BUDGET`, `HYA_SUBAGENT_TURN_BUDGET`, `HYA_SUBAGENT_MESSAGE_BUDGET` | `1024` | Override `per_run_budget`, `per_team_turn_budget`, and `per_team_message_budget` in `hya/multi-agent`. |

</details>

</div>

<div id="trouble-install" data-tab="Install & server">

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_INSTALL_DIR` / `HYA_VERSION` / `HYA_TARGET` | `~/.local` / latest / auto | Installer prefix, release version tag, and target triple for `install.sh` (see [Offline Mirrors & Source Builds](../advanced/offline-and-source.md)). |
| `HYA_GRPC_BIND` / `HYA_EVENT_BUS_CAPACITY` / `HYA_STARTUP_TRACE` | — / `8192` / off | Extra gRPC listener, live event ring capacity, or JSON startup timing output on `stderr` (`1`). |

</div>

</div>

---

## Part 2: Quick symptom → fix guide

### Startup, port & daemon issues

<div class="docs-tabs" data-label="Startup symptoms">

<div id="trouble-startup" data-tab="Launch">

| Symptom | Cause & fix |
| --- | --- |
| **Bare `hya` prints a banner and exits `0`** | `stdin` or `stdout` is not an interactive TTY (e.g. inside a pipe, cron job, or CI script). Use `hya exec "..."` or `hya -p "..."` for non-interactive runs. |
| **`WebUI unavailable: port 3250 is in use`** | Another process (often a second `hya` window) already bound port `3250`. The terminal TUI still works. Pass `hya --web-port 3251` or `hya --web-port 0` (check `/status` for the assigned URL) if you also want a WebUI. |
| **`Bun is required` or `the TUI is not installed`** | The launcher may be missing its runtime or frontend dependencies. Check how you installed Hya before repairing it. |

<details class="guide-detail">
<summary>Restore missing TUI files for a release or source build</summary>

For a release, keep `~/.local/bin/hya` together with `~/.local/lib/hya`. To restore the release files, run

```sh
hya update --force
```

For a source build using `./target/debug/hya`, run the following command in both `packages/hya-tui` and `packages/hya-tui-web`.

```sh
bun install --frozen-lockfile
```

</details>

</div>

<div id="trouble-daemon" data-tab="Daemon">

| Symptom | Cause & fix |
| --- | --- |
| **`database ... is already in use` (exit code `75`)** | Only one daemon can own a database. For isolated `--bare`, `--bundles` or `--pure` runs, use `--ephemeral` or `--db ./other.db`. [Check the owner](#daemon-holds-the-database-but-does-not-answer) before restarting. Never remove `.runtime-owner.lock` manually. |
| **`backend 0.x != tui 0.y · hya server restart`** | `hya` was updated while an older daemon was still running. Run `hya server restart` — open TUI sessions reconnect automatically. |
| **`Backend stopped · /reconnect starts it again`** | The daemon was stopped in another terminal. Run `/reconnect` in the TUI or `hya server start`. |
| **`Not sent · the backend is not connected · /reconnect to try again`** | The TUI lost its backend and could not attach to the replacement (`Connection failed: … · /reconnect to try again`), or you declined trust for the project. The composer keeps your draft; run `/reconnect` once the backend is reachable, then send it again. |

</div>

<div id="trouble-logs" data-tab="Logs">

Inspect the last 50 daemon log lines. Use `-f` to follow new entries.

```sh
hya server logs -n 50
```

For launcher or WebUI errors, open `hya.log` under the active [state directory](#trouble-state). The default path is `~/.local/state/hya/hya.log`. Named profiles use `~/.local/state/hya/profiles/<name>/hya.log`.

</div>

</div>

#### Daemon holds the database but does not answer

Set `DB` to the database path used by the affected client, including ACP. Record the time and the last successful probe before restarting. **Never delete the ownership lock manually.**

```sh
hya server status --db "$DB"
hya server logs -n 100 --db "$DB"
```

Retry `status` after 30 seconds. If the daemon still fails to respond, check the probe result before restarting.

<details class="guide-detail">
<summary>Interpret HTTP and control socket results</summary>

If HTTP health fails for a discovered daemon, `status` also asks its Unix control socket for status with a one-second timeout. A reply from the holder PID shows that the control socket still works. HTTP is required for ACP, so the command still exits with code 1.

The daemon allows 30 seconds for the first request headers, gaps between HTTP request body frames and the opening control message. Stalled clients can temporarily exhaust file descriptors.

</details>

<details class="guide-detail">
<summary>Capture thread stacks on macOS</summary>

Set `PID` to the holder PID. Review the sample for private data before sharing it.

```sh
sample "$PID" 5 -file threads.txt
```

</details>

<details class="guide-detail">
<summary>Restart an unresponsive daemon</summary>

Confirm that `DB` points to the affected database and that it is safe to interrupt work.

```sh
hya server restart --timeout 12 --db "$DB"
```

During shutdown the server gives outstanding TCP connections two seconds to drain. If the restart times out, a forced stop can interrupt running work. Use it only as a last resort.

```sh
hya server stop --force --db "$DB" && hya server start --db "$DB"
```

</details>

### Model, auth & permission issues

<div class="docs-tabs" data-label="Model and access symptoms">

<div id="trouble-auth" data-tab="Models & auth">

| Symptom | Cause & fix |
| --- | --- |
| **`hya/offline` echoes the prompt** | Choose a provider model in `/model`. If none appear, open `/key` and press `r` on the provider. For initial setup, see [Connect a model](../getting-started/connect-a-model.md). |
| **`unknown provider for model`** | Validate `models.toml` and refresh the catalog. Check the exact `provider/model` ID in the output. |
| **`401` authentication error** | Check that the credential belongs to the selected provider. Refresh it in `/key` or with `hya auth login <provider>`. |

```sh
hya config validate
hya model list --refresh
```

<details class="guide-detail">
<summary>Credentials supplied by environment variables</summary>

For `{env:VAR}` in `models.toml`, export the variable in the environment that starts the daemon. Run `hya server restart` after changing it. Avoid printing the value in logs.

</details>

</div>

<div id="trouble-permissions" data-tab="Permissions">

| Symptom | Cause & fix |
| --- | --- |
| **Edits or `bash` commands fail immediately in `hya exec` / `goal` / `loop`** | Headless runs have no interactive user to answer `"ask"` prompts, so unapproved writes and shell commands are denied automatically. Add narrow `allow` rules in `permissions.toml` (see [Projects, Permissions & Safety](../guide/projects-and-permissions.md)), or pass `--yolo` only inside an isolated container. |
| **Edits to `permissions.toml` have no effect** | The running daemon keeps enforcing the last valid file if it cannot read, parse, or validate the current one. The scope catalog diagnostics then report `permissions.toml invalid; enforcing last valid policy: <error>` until the file is fixed; `hya config validate` shows the same error. |

</div>

</div>

### Network, `403` host check, remote relay & WSL 2

<div class="docs-tabs" data-label="Network and platform symptoms">

<div id="trouble-host" data-tab="Host check">

**`403 permission_denied: Host "..." is not an allowed name`**

By default, the server accepts only `localhost`, `127.0.0.1` and `[::1]` as host names, even when listening on `0.0.0.0`. Allow the exact LAN address, Tailscale name or reverse-proxy host you use. Replace the example host before restarting.

```sh
hya server restart --allow-host my-box.ts.net
```

</div>

<div id="trouble-relay" data-tab="Relay">

**`503 unavailable: remote backend is offline, or the relay link was rotated`**

Check the connection on the remote host.

```sh
hya relay status
```

If offline, reconnect with `hya relay connect <proxy-url>`. If someone rotated the link, retrieve the new one with `hya relay link`. **Keep the link secret.**

<details class="guide-detail">
<summary>Diagnose nginx, Caddy or Cloudflare Tunnel</summary>

Replace the example URL with your relay endpoint.

```sh
hya relay doctor https://relay.example.com
```

If the proxy strips gRPC trailers, reconnect with `--transport ws`. See [Background Server & Relay](../advanced/daemon-and-relay.md).

</details>

</div>

<div id="trouble-wsl" data-tab="WSL 2">

| Symptom | Cause & fix |
| --- | --- |
| **Slow file reads / searches on Windows (WSL 2)** | Your repository is on `/mnt/c/...` across the 9P Windows mount. Clone or move repositories inside the Linux filesystem (`~/code/...`) for native ext4 speed. |
| **TUI mouse-drag copy doesn't reach Windows clipboard (WSL 2)** | Use **Windows Terminal** (legacy `conhost.exe` lacks OSC 52 clipboard support), or open `http://localhost:3250` in your Windows browser. |

</div>

</div>
