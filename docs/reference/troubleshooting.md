# Troubleshooting, Paths & Environment

File locations, environment variables, and quick symptom-to-fix answers for local, headless, remote relay, and WSL 2 setups.

---

## Part 1: File locations & environment variables

### User directory roots (`HYA_HOME` & XDG)

Hya uses four per-user directories. Setting a non-empty `HYA_HOME` relocates all four under one root (`HYA_HOME=/srv/hya hya config paths --json`).

| Root | With `HYA_HOME` | XDG override | Default path |
| --- | --- | --- | --- |
| **Config** | `$HYA_HOME/config` | `$XDG_CONFIG_HOME/hya` | `~/.config/hya` |
| **Data** | `$HYA_HOME/data` | `$XDG_DATA_HOME/hya` | `~/.local/share/hya` |
| **State** | `$HYA_HOME/state` | `$XDG_STATE_HOME/hya` | `~/.local/state/hya` |
| **Cache** | `$HYA_HOME/cache` | `$XDG_CACHE_HOME/hya` | `~/.cache/hya` |

### Key files on disk

| Root | Relative path | Purpose |
| --- | --- | --- |
| **Config** | `config.toml` | Core backend configuration (`schema_version = 3`). `--config` overrides `$HYA_CONFIG`. |
| **Config** | `models.toml` | Provider endpoints and model overrides (`schema_version = 1`). |
| **Config** | `permissions.toml` | Saved `allow`/`ask`/`deny` rules, named presets, remembered grants, and checkout trust (`schema_version = 1`). |
| **Config** | `profiles/*.toml` | Standalone configuration profiles (`--profile <name>` or `$HYA_PROFILE`). |
| **Config** | `bundles/<publisher>/<name>.toml` | Per-bundle TOML settings (merged underneath inline `[bundles."..."]` tables). |
| **Config** | `tui.toml` | Declarative TUI layout, theme, statusline, and shortcut defaults (`version = 2`). |
| **Config** | `bundle-registries.json` | Custom static Registry v2 roots (`hya bundle registry ...`). |
| **Config** | `skills/`, `commands/`, `workflows/` | User-level `SKILL.md` directories, `/command` Markdown templates, and `*.hya.md` Workflows. |
| **Data** | `auth.json` | Saved API keys and OAuth tokens (`0600` file mode inside a `0700` directory). |
| **Data** | `auth-registrations.json` | Issued OAuth client registrations preserved across `hya auth logout` (removed by `--forget`). |
| **Data** | `bundles/{registry.sqlite3,archives/,native/}` | Installed user bundles, verified `.hyabundle` archives (keep `archives/` with `registry.sqlite3` when backing up), and extracted native libraries. |
| **State** | `profiles/<name>/` | Everything below, for a non-default configuration profile (`hya --profile <name>`); `default` uses the state directory itself. Hya creates the state directory and each profile directory with mode `0700` and narrows wider directories that the current user owns. |
| **State** | `sessions.db` | SQLite WAL event log and registered Projects (`--db` overrides this path). The server uses `0600` for the database and new `-wal`/`-shm` files. It also narrows existing database permissions and those of regular sidecars owned by the server user. |
| **State** | `sessions.db.{server.json,runtime-owner.lock,server.log}` | Daemon discovery metadata, single-writer OS lock, and daemon log (`0600`; follow `--db`). When opening the log, Hya narrows the current log and any retained `.1` file that are regular files it owns. |
| **State** | `sessions.db.relay-identity.json` | Relay room identity and pre-shared key (`0600`; follows `--db`). |
| **State** | `tui-state.json` | Interactive TUI state (theme, `/keybind` overrides, pane layout, extension trust). |
| **State** | `prompt-history/<hash>.jsonl` | TUI prompt history per launch directory (`0600`; stored under `<state>/prompt-history/` for `default` and `<state>/profiles/<name>/prompt-history/` for non-default profiles; see [Prompt history](../guide/interactive.md#prompt-history)). |
| **State** | `hya.log` | Terminal launcher and WebUI host log (`0600`; rotates at 4 MiB). The same permission rules apply as for the daemon log. |
| **Cache** | `models-registry.json`, `models-litellm.json`, `models-discovered/` | Cached `models.dev` catalog, cached LiteLLM price catalog, and per-provider `/models` discovery results. |
| **Cache** | `registry/`, `scratch/<session_id>/` | Verified bundle download cache and temporary `--temp` session directories. |

### Project-local folder (`<project-root>/.hya/`)

Loaded only for registered Project roots whose checkout trust is set to `all` (see [Configuration Reference](configuration.md#profiles-and-registered-projects)):

| Path | Purpose |
| --- | --- |
| `<root>/AGENTS.md` | Project instructions loaded into session context. |
| `<root>/.hya/config.toml`, `config.local.toml` | Shared and gitignored machine-local Project config overrides. |
| `<root>/.hya/skills/<name>/SKILL.md` (or `.agents/skills/`) | Project skills. |
| `<root>/.hya/commands/**/*.md` | Project slash commands. |
| `<root>/.hya/workflows/*.hya.md` | Project Workflows. |
| `<root>/.hya/bundles/<dir>/` | Project-scoped bundles and their `config.toml`. |
| `<root>/.hya/plugins/<name>/plugin.toml` | Project-scoped sidecar plugins. |

### Environment variables

#### Paths, configuration & runtime selection

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_HOME` | — | Unified parent directory for `config`, `data`, `state`, and `cache`. |
| `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME` | `~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache` | Standard XDG base directories (`hya/` appended). |
| `HYA_CONFIG` | `<config>/config.toml` | Base backend config file (overridden by `--config`). |
| `HYA_PROFILE` | `config.toml` `profile` or `default` | Active standalone profile name (overridden by `--profile`). |
| `HYA_MODELS_CONFIG` | Sibling `models.toml` | Override `models.toml` path. |
| `HYA_PERMISSIONS_CONFIG` | Sibling `permissions.toml` | Override `permissions.toml` path. |
| `HYA_TUI_TOML` / `HYA_TUI_STATE` | `<config>/tui.toml` / `<profile state>/tui-state.json` | Explicit paths for declarative `tui.toml` and interactive `tui-state.json`. |
| `HYA_MODEL` | `config.toml` `default_model` | Default `provider/model` when `--model` is omitted. |
| `HYA_BUILTIN_BUNDLES` | `config.toml` `[bundles.builtin]` | Bundle selection spec (same syntax as `--bundles`; overridden by `--bare` / `--bundles`). |
| `HYA_RELAY_LINK` | — | Secret `hya://...` link consumed by `hya attach` and `hya relay bridge` (scrubbed from child processes). |
| `SSL_CERT_FILE` | System + WebPKI roots | Custom PEM CA bundle for outbound HTTPS calls behind corporate TLS proxies. |
| `VISUAL` / `EDITOR` | `vi` | External editor used by `/editor` and `/config edit`. |

#### Catalog, tuning & offline/installer overrides

| Variable | Default | Effect |
| --- | --- | --- |
| `HYA_DISABLE_MODELS_FETCH` | `0` | Set `1` to disable the remote `models.dev` and LiteLLM catalogs: Hya fetches neither and ignores their cached copies, including cached LiteLLM prices. |
| `HYA_DISABLE_LOCAL_DISCOVERY` | `0` | Set `1` to skip automatic local Ollama / LM Studio discovery. |
| `HYA_REGISTRY_URL` | Official GitHub registry | Override default `official` Registry v2 URL, or point it at a [single-file catalog](../advanced/profiles-and-bundles.md#single-file-catalogs-registryjson) `registry.json`. The catalog replaces the `official` registry, so it must carry the chrono-foundry/hya release signature. |
| `HYA_REGISTRY_NO_CACHE` | `0` | Set `1` to bypass the bundle artifact download cache. |
| `HYA_TOKEN_ACCOUNTING` | `auto` | Override `context.token_accounting` (`auto`, `provider`, `estimate`). |
| `HYA_COMPACT_MAX_CONTEXT` | `400000` | Override `context.compact_max_context` (`0` disables the compaction window cap). |
| `HYA_COMPACTION_KEEP_RECENT` | `6` | Override `compaction.keep_recent` in `hya/compaction`. |
| `HYA_COMPACTION_SUMMARY_MAX_TOKENS` | `4096` | Override subagent terminal handoff `summary_max_tokens` in `hya/multi-agent`. |
| `HYA_PROVIDER_RETRY_MAX_ATTEMPTS`, `HYA_PROVIDER_RETRY_BACKOFF_BASE_MS`, `HYA_PROVIDER_RETRY_BACKOFF_MAX_MS` | Engine defaults | Override provider retry attempts and backoff durations (ms). |
| `HYA_SUBAGENT_BUDGET`, `HYA_SUBAGENT_TURN_BUDGET`, `HYA_SUBAGENT_MESSAGE_BUDGET` | `1024` | Override `per_run_budget`, `per_team_turn_budget`, and `per_team_message_budget` in `hya/multi-agent`. |
| `HYA_INSTALL_DIR` / `HYA_VERSION` / `HYA_TARGET` | `~/.local` / latest / auto | Installer prefix, release version tag, and target triple for `install.sh` (see [Offline Mirrors & Source Builds](../advanced/offline-and-source.md)). |
| `HYA_GRPC_BIND` / `HYA_EVENT_BUS_CAPACITY` / `HYA_STARTUP_TRACE` | — / `8192` / off | Extra gRPC listener, live event ring capacity, or JSON startup timing output on `stderr` (`1`). |

---

## Part 2: Quick symptom → fix guide

### Startup, port & daemon issues

| Symptom | Cause & fix |
| --- | --- |
| **Bare `hya` prints a banner and exits `0`** | `stdin` or `stdout` is not an interactive TTY (e.g. inside a pipe, cron job, or CI script). Use `hya exec "..."` or `hya -p "..."` for non-interactive runs. |
| **`WebUI unavailable: port 3250 is in use`** | Another process (often a second `hya` window) already bound port `3250`. The terminal TUI still works; pass `hya --web-port 3251` or `hya --web-port 0` (check `/status` for the assigned URL) if you also want a WebUI. |
| **`database ... is already in use` (exit code `75`)** | Only one server can own a `.db` file (`<db>.runtime-owner.lock`), or you passed `--bare` / `--bundles` / `--pure` while a daemon already owns `--db`. Run `hya --ephemeral ...` or `--db ./other.db` for isolated flags, or force-restart a hung daemon with `hya server stop --force && hya server start` *(never delete `.runtime-owner.lock` manually)*. |
| **`backend 0.x != tui 0.y · hya server restart`** | `hya` was updated while an older daemon was still running. Run `hya server restart` — open TUI sessions reconnect automatically. |
| **`Backend stopped · /reconnect starts it again`** | The daemon was stopped in another terminal. Run `/reconnect` in the TUI or `hya server start`. |
| **`Not sent · the backend is not connected · /reconnect to try again`** | The TUI lost its backend and could not attach to the replacement (`Connection failed: … · /reconnect to try again`), or you declined trust for the project. The composer keeps your draft; run `/reconnect` once the backend is reachable, then send it again. |
| **`Bun is required` or `the TUI is not installed`** | You copied `~/.local/bin/hya` without `~/.local/lib/hya`, or ran `./target/debug/hya` without frontend dependencies. Re-run `hya update --force` (or `bun install --frozen-lockfile` inside `packages/hya-tui` and `packages/hya-tui-web` for source builds). |
| **Need daemon or TUI crash logs** | Run `hya doctor`, inspect the daemon log with `hya server logs -n 50` (`-f` to follow), or check `~/.local/state/hya/hya.log` (`~/.local/state/hya/profiles/<name>/hya.log` under `--profile <name>`) for TUI/WebUI launcher errors. |

#### Daemon holds the database but does not answer

Use the same `--db` path as the ACP client. Before restarting, record the time, the last successful probe and the output of these commands.

```sh
hya server status --db "$DB"
hya server logs -n 100 --db "$DB"
```

If HTTP health fails for a discovered daemon, `status` also asks its Unix control socket for status with a one-second timeout. A reply from the holder PID shows that the control socket still works. HTTP is required for ACP, so the command still exits with code 1. On macOS, set `PID` to the holder PID and run `sample "$PID" 5 -file threads.txt` to capture thread stacks. Check logs and samples for private data before sharing them.

The daemon allows 30 seconds for the first request headers, gaps between HTTP request body frames and the opening control message. Stalled clients can temporarily exhaust file descriptors. Retry `status` after 30 seconds. If it still fails, try `hya server restart --timeout 12 --db "$DB"`. During final shutdown, the server gives outstanding TCP connections two seconds to drain. If restart still times out, `hya server stop --force --db "$DB"` followed by `hya server start --db "$DB"` can recover the server but may interrupt running work.

### Model, auth & permission issues

| Symptom | Cause & fix |
| --- | --- |
| **Hya uses `hya/offline` and echoes prompts back** | No live provider credentials were detected. Open **`/key`** in the TUI (or run `hya provider list` and `hya auth list`) to connect an API key or OAuth account. If using `{env:VAR}` in `models.toml`, ensure the variable is exported *before* the daemon starts, then run `hya server restart`. |
| **`unknown provider for model` or `401` auth errors** | Run `hya model list --refresh` to sync available `provider/model` IDs, `hya config validate` to catch `models.toml` typos, and `hya auth login <provider>` (or `/key`) to refresh an expired or invalid credential. |
| **Edits or `bash` commands fail immediately in `hya exec` / `goal` / `loop`** | Headless runs have no interactive user to answer `"ask"` prompts, so unapproved writes and shell commands are denied automatically. Add narrow `allow` rules in `permissions.toml` (see [Projects, Permissions & Safety](../guide/projects-and-permissions.md)), or pass `--yolo` only inside an isolated container. |
| **Edits to `permissions.toml` have no effect** | The running daemon keeps enforcing the last valid file if it cannot read, parse, or validate the current one. The scope catalog diagnostics then report `permissions.toml invalid; enforcing last valid policy: <error>` until the file is fixed; `hya config validate` shows the same error. |

### Network, `403` host check, remote relay & WSL 2

| Symptom | Cause & fix |
| --- | --- |
| **`403 permission_denied: Host "..." is not an allowed name`** | DNS-rebinding protection allows only `localhost`, `127.0.0.1`, and `[::1]` by default — even when bound to `0.0.0.0`. Explicitly allow your LAN IP, Tailscale name, or reverse-proxy hostname: `hya server restart --allow-host my-box.ts.net` (or `hya server run --bind 0.0.0.0:8080 --allow-host 192.168.1.20`). |
| **`503 unavailable: remote backend is offline, or the relay link was rotated`** | 1. On the remote host, check `hya relay status` and reconnect with `hya relay connect <proxy-url>` if offline.<br>2. If `hya relay rotate` was run, fetch the new secret link via `hya relay link`.<br>3. Behind nginx, Caddy, or Cloudflare Tunnel, run `hya relay doctor https://relay.example.com`; if gRPC trailers are stripped by the proxy, connect with `--transport ws` (see [Daemon & Remote Relay](../advanced/daemon-and-relay.md)). |
| **Slow file reads / searches on Windows (WSL 2)** | Your repository is on `/mnt/c/...` across the 9P Windows mount. Clone or move repositories inside the Linux filesystem (`~/code/...`) for native ext4 speed. |
| **TUI mouse-drag copy doesn't reach Windows clipboard (WSL 2)** | Use **Windows Terminal** (legacy `conhost.exe` lacks OSC 52 clipboard support), or open `http://localhost:3250` in your Windows browser. |
