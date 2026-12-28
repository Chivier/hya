# CLI Reference

Run `hya` to open the terminal and browser interfaces. Use subcommands to automate work, manage sessions, or configure the local server.

## Quick command summary

| Task | Commands |
| --- | --- |
| Start or resume a chat | [`hya`](#bare-hya) · [`hya attach`](#hya-attach) · [`hya acp`](#hya-acp) |
| Run a prompt or automate a task | [`exec` / `-p`](#hya-exec-and-hya--p) · [`goal`](#hya-goal-from-hyagoal) · [`loop`](#hya-loop-from-hyaloop) · [`workflow`](#hya-workflow) |
| Manage the daemon and remote access | [`server`](#hya-server) · [`remote`](#hya-remote) · [`relay`](#hya-relay) |
| Configure an environment | [`config`](#cli-config) · [`profile`](#cli-profile) · [`migrate`](#cli-migrate) · [`trust`](#cli-trust) · [`permissions`](#cli-permissions) |
| Connect a model | [`auth`](#hya-auth) · [`provider`](#hya-provider) · [`model`](#hya-model--hya-agent) |
| Inspect agents and history | [`agent`](#hya-model--hya-agent) · [`session`](#hya-session) |
| Manage extensions | [`bundle`](#hya-bundle) · [`bus`](#hya-bus) |
| Check or update Hya | [`doctor`, `abi info`](#cli-doctor) · [`completions`](#cli-completions) · [`update`](#cli-update) |
| Diagnose a failed invocation | [Flag compatibility](#shared-flags) · [Tool errors](#tool-failures) · [Exit codes](#database-lock--exit-codes) |

Use `hya --help` to list available commands or `hya <command> --help` for a specific command. In the syntax below, replace `<NAME>` with a value, omit the brackets around optional arguments, and choose one alternative separated by `|`.

## Global & root flags

```text
hya [OPTIONS] [COMMAND]
```

### Root-only options (bare `hya` and `-p`)

Use these options when launching Hya without a named subcommand. Some subcommands define their own versions of these flags.

| Flag | Default | Description |
| --- | --- | --- |
| `-p, --print <PROMPT>` | — | Single-turn headless shortcut for `hya exec <PROMPT>`. Pass `-` to read from `stdin`. |
| `-c, --continue` | `false` | Resume the most recent session for the current directory in bare `hya` (conflicts with `-r`). |
| `-r, --resume [<ID>]` | — | Reopen session `<ID>` in bare `hya`, or open the interactive session picker when `<ID>` is omitted. |
| `--web-port <PORT>` | `3250` | Local browser WebUI port on `127.0.0.1` (`0` picks any free port). |
| `--allow-host <HOST>` | Loopback only | Extra `Host` header name accepted by an auto-started daemon (repeatable, e.g. `--allow-host hya.lan`). |

### Shared flags

Global flags work before or after core subcommands. For bundle-contributed commands, put `--config` and `--profile` before the bundle subcommand. You can also set `HYA_CONFIG` and `HYA_PROFILE`. Each command accepts only the flags it supports.

<div class="docs-tabs" data-label="Shared options">

<div id="global-settings" data-tab="Settings">

| Flag | Default | Description |
| --- | --- | --- |
| `--config <PATH>` | `$HYA_CONFIG` or `config.toml` | Base backend configuration file (propagates to bundle CLI discovery and auto-started daemons). |
| `--profile <NAME>` | `$HYA_PROFILE`, `config.toml`, or `default` | Select a standalone profile from `profiles/<NAME>.toml`. |
| `--db <PATH>` | The active profile's `sessions.db` (`~/.local/state/hya/sessions.db` for `default`, `~/.local/state/hya/profiles/<name>/sessions.db` otherwise) | SQLite database path (`:memory:` for an in-memory store). |

</div>

<div id="global-model" data-tab="Model">

| Flag | Default | Description |
| --- | --- | --- |
| `-m, --model <MODEL>` | Config `default_model` | Override the active model (`provider/model`, `provider/model#effort`, or `@role`). |
| `--effort <EFFORT>` | Model/agent default | Reasoning effort (`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`). An [unsupported level](../guide/models-and-auth.md#unsupported-effort-levels) is lowered with a warning. Requires `--model` without a `#effort` suffix. |

</div>

<div id="global-policy" data-tab="Permissions">

| Flag | Default | Description |
| --- | --- | --- |
| `--trust <all\|limited>` | Saved decision, else `limited` | One-off checkout trust override for headless runs (`exec`, `-p`, `goal`, `loop`, `workflow`) without saving to `permissions.toml`. |
| `--yolo` | `false` | Switch permission mode to `bypass` (skips interactive prompts; explicit `deny` rules still apply unless `bypass_ignores_deny = true`). |

</div>

<div id="global-tools" data-tab="Bundles">

| Flag | Default | Description |
| --- | --- | --- |
| `--bare` | `false` | Run with zero bundles (`hya-bare` agent and core tools only; conflicts with `--bundles`). Keeps `AGENTS.md`, disk skills, MCP, and plugins. |
| `--bundles <SPEC>` | `$HYA_BUILTIN_BUNDLES` or `config.toml` | Enable a specific subset of installed bundles for this run (conflicts with `--bare`). |
| `--pure` | `false` | Ignore external context (`AGENTS.md`, MCP servers, user/project bundles and plugins, disk skills, and REPL Mode). Combinable with `--bare` or `--bundles`. |

</div>

</div>

<details class="guide-detail">
<summary>Which shared flags does each command accept?</summary>

| Command group | `--model` / `--effort` | `--yolo` | `--bare` / `--bundles` / `--pure` | `--db` | `--trust` |
| --- | :---: | :---: | :---: | :---: | :---: |
| `exec`, `-p` | yes | yes | yes | yes | yes |
| bare `hya`, `server run\|start\|restart` | yes | yes | yes | yes | no |
| `goal`, `loop` | yes | yes | yes | no | yes |
| `acp` | yes | no | yes | yes | no |
| `attach` | yes | no | no | no | no |
| `config show` | yes | yes | `--bare` / `--bundles` | yes | no |
| `auth login\|logout`, `provider add\|list`, `model list`, `doctor`, `bus *`, `workflow list\|info` | no | no | yes | yes | `workflow` |
| `agent list`, `bundle list\|search`, `completions` | no | no | yes | no | no |
| `config validate\|paths`, `permissions *`, `server stop\|status\|reload\|upgrade\|logs`, `relay connect\|disconnect\|status\|link\|rotate`, `auth use`, `provider remove`, `session *`, `bundle install\|upgrade\|remove\|enable\|disable\|refresh`, `update` | no | no | no | yes | no |
| `config schema`, `profile *`, `migrate`, `server list`, `trust *`, `relay proxy\|bridge\|doctor`, `auth list`, `model default`, `abi info`, `bundle registry\|mirror\|info\|schema\|pack\|verify` | no | no | no | no | no |

</details>

### Built-in bundle selection (`--bundles`)

`--bundles <SPEC>` and `HYA_BUILTIN_BUNDLES=<SPEC>` select installed bundles per invocation without editing `config.toml`.

```sh
hya --bundles bare --model hya/offline exec --ephemeral "hello"
hya --bundles workflow,tui,provider-openai
hya --bundles full,-network,-multi-agent server run --bind 127.0.0.1:8080
```

<details class="guide-detail">
<summary>Selection order, group presets, and exclusions</summary>

- **Precedence:** `--bare` / `--bundles <SPEC>` > `HYA_BUILTIN_BUNDLES` > `config.toml` `[bundles.builtin]` (defaults to `full`).
- **Tokens in `<SPEC>`** (comma-separated):
  - `bare` — zero bundles.
  - `full` — all enabled bundles in the registry.
  - **Bundle ID or short name** — e.g. `workflow` (`hya/workflow`), `provider-openai` (`hya/provider-openai`).
  - **Group presets** — `static` / `presets` (`core-agents`, `core-skills`, `core-commands`), `tui` (`basic-tui-components` + `static`), `providers` (`provider-anthropic`, `provider-google`, `provider-openai`, `provider-grok`).
  - **Negation (`-<name>` or `-<preset>`)** — exclude a bundle or group (e.g. `full,-network,-multi-agent`).
- **Bundle CLI commands:** Enabled bundles can contribute CLI subcommands (labeled `[from: <publisher/name>]` in `--help`), such as `hya goal`, `hya loop`, and `hya workflow`. Bundle commands cannot shadow core commands or reserved flags; `--bare` disables built-in bundle commands and `--pure` disables user/project bundle commands.

</details>

## Interactive launch & editor integration

### Bare `hya`

Running `hya` on a TTY connects to (or auto-starts) the background daemon for `--db`, launches the local WebUI on `http://127.0.0.1:3250`, and opens the TUI in the current directory. When `stdin` or `stdout` is not a TTY, bare `hya` prints a short usage banner and exits `0`.

<div class="docs-tabs" data-label="Launch options">

<div id="start-chat" data-tab="New session">

Start in the current directory.

```sh
hya
```

</div>

<div id="resume-chat" data-tab="Resume">

Continue the latest session in this directory.

```sh
hya -c
```

Open the session picker or provide an ID from [`hya session list`](#hya-session).

```sh
hya -r                    # Open the interactive session picker
hya -r hysec_01J...       # Resume a specific session ID
```

</div>

<div id="web-port" data-tab="WebUI">

Ask Hya to choose an available port. Run `/status` in the TUI to find the URL.

```sh
hya --web-port 0
```

</div>

</div>

<details class="guide-detail">
<summary>When Hya prints a resume command on exit</summary>

On a clean exit (`/exit`, `Ctrl+C` twice, `/to-background`, or `Ctrl+D`) from a persisted, non-temporary session, bare `hya` restores the terminal and prints a copy-pasteable, shell-quoted resume hint (`Resume this session with:\nhya [flags...] --resume <ID>`). It preserves `--config`, `--profile`, `--model`, `--effort`, `--yolo`, `--bare`, `--bundles`, `--pure`, and `--db`, omits `-c`, `-r`, `--web-port`, and `--allow-host`, and resolves subagent views to their root session ID. Unused sessions, temporary chats, reloads, signals, and error exits omit the hint.

</details>

### `hya attach`

Attach the local TUI and WebUI to an explicit HTTP/gRPC server URL or a remote `hya://` relay link (`hya attach` does not auto-discover local profile daemons; use `hya --profile <name>` to attach to a local profile daemon).

```sh
hya attach [<URL | LINK | ->] [--web-port <PORT>] [-c | -r [<ID>]] [--transport auto|grpc|ws] [--ca <PEM>]
```

For a private relay link, use `hya attach -` and paste it at the hidden prompt. For a paired device, use [`hya remote attach NAME`](#remote-client).

<details class="guide-detail">
<summary>Connection options and resume hints</summary>

| Flag / Argument | Description |
| --- | --- |
| `<URL \| LINK \| ->` | `http(s)://` server URL, `hya://` relay link, `-` to prompt for a relay link with hidden echo, or omitted to read `$HYA_RELAY_LINK`. |
| `--web-port <PORT>` | Local WebUI port (`3250` default; `0` picks a free port). |
| `-c, --continue` | Continue the most recent session for this Project on the target server. |
| `-r, --resume [<ID>]` | Resume a session ID or open the picker. |
| `--transport <MODE>` | Relay transport binding (`auto`, `grpc`, `ws`; relay links only). |
| `--ca <PEM>` | Additional trusted TLS root CA PEM file (relay links only). |

On clean exit from a persisted session, `hya attach` prints a resume hint preserving non-secret flags (`--config`, `--profile`, `--model`, `--effort`, `--transport`, `--ca`) and safe credential-free `http(s)://` URLs (or `-` for stdin). Secret `hya://` relay links and URL credentials/queries/fragments are never echoed.

</details>

### `hya acp`

Runs the [Agent Client Protocol (ACP v1)](../guide/editor-integration.md) JSON-RPC 2.0 server over `stdin`/`stdout` for Zed and other ACP editors. `--temp` creates temporary sessions that are deleted when closed and never register a Project.

```sh
hya [--db <PATH>] [--model <MODEL>] acp [--temp] [--login <PROVIDER> [--api-key-stdin]]
```

<details class="guide-detail">
<summary>Terminal sign-in and API key input</summary>

`--login <PROVIDER>` signs in instead of starting the ACP server. On a terminal, it uses the configured provider's default OAuth flow if available, or prompts for an API key with input hidden. With piped stdin, it reads an API key from the first line. `--api-key-stdin` reads all of `stdin` as the API key and never prompts, like `hya auth login <PROVIDER> --api-key-stdin`. It exits with status 0 on success and nonzero on failure or cancellation. Editors that support terminal sign-in append these arguments to their existing command, for example `hya --model anthropic/claude-opus-4-6 acp --temp --login anthropic`.

</details>

## Headless & autopilot commands

Fresh local headless runs start in `bypass` unless a mode, `allow` or `ask` rule applies. Commands and file changes can run without confirmation. Explicit denies still apply to this fallback. Resumed sessions and server-routed turns keep their existing policy. See [Automation & Headless Runs](../advanced/automation.md#headless-checkout-trust-and-permissions) for CI settings and checkout trust.

### `hya exec` and `hya -p`

Run one prompt non-interactively and print the assistant reply (`-` reads the prompt from `stdin`).

```sh
hya exec [OPTIONS] <PROMPT | ->
hya -p <PROMPT | ->
```

<div class="docs-tabs" data-label="Headless options">

<div id="exec-output" data-tab="Output">

| Flag | Description |
| --- | --- |
| `--json` | Stream committed `Event` envelopes as JSONL on `stdout`. |
| `--include-subagents` | Include child and grandchild subagent events in `--json` output (in-process mode). |
| `--time-budget <SECS>` | Wall-clock deadline in seconds; injects wrap-up notices, caps per-call `bash` waits, and turns on the deliverable gate: the run does not end while an absolute path that the prompt names, and that was missing at the start, still does not exist ([details](../advanced/automation.md)). |

</div>

<div id="exec-history" data-tab="Session">

| Flag | Description |
| --- | --- |
| `-c, --continue` | Continue the latest active session on `--db` (conflicts with `-s` and `--ephemeral`). |
| `-s, --session <SESSION_ID>` | Continue a specific session ID on `--db` (conflicts with `-c` and `--ephemeral`). |
| `--ephemeral` | Run against a transient in-memory store without touching `--db`. |

</div>

<div id="exec-actions" data-tab="Actions">

| Flag | Description |
| --- | --- |
| `--actions` | Limit the model to foreground `bash(command)` and `write(path, content)`. Requires `exec --ephemeral --bare` with project instructions enabled. |
| `--actions=tables` | Experimentally pack repeated field names in large JSON record sets. Same tool and permission limits as `--actions`. |

</div>

</div>

#### Bounded workflows

Use `--actions` for a single task with a known shell interface and file deliverable. It requires `--ephemeral --bare`, keeps project instructions enabled, and cannot resume a session or run with `--pure`.

```sh
hya exec --ephemeral --bare --actions --json '<prompt>'
```

The shell can run any command your policy permits. Use a dedicated permissions file and workspace to restrict access. Prefer plain `--actions` for approval and accounting tasks.

<details class="guide-detail">
<summary>Tool restrictions, parallel calls, and write verification</summary>

Use `hya exec --ephemeral --bare --actions --json '<prompt>'` for a single
workflow with a known shell interface and a file deliverable. This profile
asks the model to group independent reads in one response, issue each as a
separate call and serialize state changes. It allows grouping changes only
when the task explicitly permits parallel changes and each remains independent
even if a peer fails. The model chooses the calls. The host still checks each
call and schedules it according to declared effects. A write receipt confirms
the write alone. The model is asked to check the result independently within
the permitted interface and report any verification limits.

The profile omits the directory skills catalog and the general coding
tool descriptions. It keeps project instructions, tool visibility and
permission checks. All parameters are required strings. Extra fields,
including background execution, are rejected. The shell can still run
any command your policy permits. Use a dedicated permissions file and
workspace to restrict access. This profile cannot resume a session or
be combined with `--pure`. Other invocations keep the usual tool set.

</details>

<details class="guide-detail">
<summary>How --actions=tables changes the model’s view of JSON</summary>

In this profile the model sees compact JSON when a successful foreground
command returns a single complete JSON object or array. It removes whitespace
outside strings. Plain `--actions` preserves record structure.

Only with `--actions=tables`, large arrays of flat records with identical
ordered keys can be shown as `$columns` and `$rows` with a legend. The
positional format can lead to misread fields and extra model turns. Prefer
plain `--actions` for approval and accounting work. This view is limited to
top-level arrays and arrays directly inside an envelope. It requires an exact
JSON round trip after whitespace removal, no conflicting field names and at
least 25% fewer bytes including the legend. Every value and row stays in order.
Number spelling, string escapes, key order and the exit marker are preserved.
Nonzero exits, timeouts, truncated output and mixed text stay intact. The
original tool events and `--json` output retain the captured text. Omit
`--actions` for tasks requiring the original document layout or syntax.

</details>

#### Tool failures

With `hya exec --ephemeral --json '<prompt>'`, match `event.call` to the tool request. Look for `event.type == "tool_error"` when a tool fails to start.

A nonzero exit status from a completed Bash command still produces
`tool_result`. Inspect `event.output.exit_code` and the command output.
A failure to start the process produces `tool_error`.

<div class="docs-tabs" data-label="Tool error format">

<div id="tool-error-fields" data-tab="Fields">

| Field under `error` | Meaning |
| --- | --- |
| `tool` | Name on the call, including any MCP or plugin namespace. |
| `type` | Broad category such as `input`, `io`, `permission`, `conflict`, `execution`, `timeout`, `network`, `overloaded`, `cancelled`, `interrupted`, `internal` or `unknown`. |
| `code` | Specific identifier for programmatic handling, such as `FILE_NOT_FOUND`, `EDIT_NO_MATCH` or `INVALID_JSON`. Handle unfamiliar codes by category. |
| `message` | Human-readable diagnostic, also in `event.message_text`. |
| `hint` (optional) | Suggested correction. |
| `retryable` (optional) | Whether repeating the same call is safe and likely to help. Missing means unknown. Check for partial effects before retrying. |
| `details` (optional) | Context specific to the error code. |

</div>

<div id="tool-error-example" data-tab="JSON example">

Hya sends `event.value` as JSON text in the tool response. Provider-specific wrappers may also mark it as an error.

```json
{
  "error": {
    "tool": "read",
    "type": "input",
    "code": "OFFSET_OUT_OF_RANGE",
    "message": "offset 8 is out of range for this file (4 lines)",
    "hint": "Use an offset between 1 and 4.",
    "retryable": false,
    "details": { "offset": 8, "total_lines": 4 }
  }
}
```

</div>

<div id="tool-error-replay" data-tab="API replay">

The v2 API exposes the full object as JSON text in `errorJson` on
`ToolCallPart` and `ToolStateChanged`. The existing `errorCode` carries
the category and `errorMessage` carries the message. Earlier sessions can
have only a message, a top-level `code`, or a type/message pair in their
stored event. Replay preserves those values. Clients should fall back to
the existing fields when `errorJson` is absent.

</div>

</div>

#### Feedback after tool calls

Hya keeps the original tool groups when sending history to the model. It can
offer a one-request reminder after every call in a step has returned. Run
`hya exec --ephemeral --json '<prompt>'` to inspect the `step_started`,
`tool_call_requested`, `tool_result` and `tool_error` events. A
`step_finished` event can precede the tool results. The reminder appears as
a system event with text beginning `[hya] Tool feedback:` and reaches the
model at user priority.

<details class="guide-detail">
<summary>When Hya sends a reminder or requests a status check</summary>

- On the first, third and sixth consecutive steps with the same recognized
  argument error, Hya points back to the interface. When available, it lists
  the offered tool's field names and marks optional fields with `?`. For a
  matching shell command, it can quote the current short user request (at
  most 4,096 UTF-8 bytes) at user priority. If the request contains one
  group of two to four short literal alternatives with the same verb,
  it can highlight the original phrases. Their conditions still apply.
  Request hooks may see this text. Hya does not copy the quote into the
  event log or conversation summary. If the initial route's context window
  would overflow, Hya drops the quote first, then the optional reminder.
  A refusal, a completed turn or a new user instruction ends the reminder.
- A batch with several identical failures counts once. Mixed outcomes, a
  permission denial, an incomplete attempt or a normal business response
  break the streak. Shell feedback requires a simple foreground command
  and a small, complete JSON object. Shell output never supplies instruction
  text for a reminder.
- A reported commitment prompts the model to retain the receipt and finish
  the requested delivery. An uncertain outcome with an operation identifier
  prompts a status check. The service remains responsible for idempotency
  and authorization. Feedback cannot grant permission, execute a retry,
  force an exit or verify the outcome.

</details>

<details class="guide-detail">
<summary>Trace time to first output</summary>

Tracing records `first_output_ms` from the start of a provider attempt to
the first nonempty text or reasoning delta, or tool input. The event is
`slow_first_output` at ten seconds or more. It is emitted on arrival and
leaves the timeout and retry policy unchanged.

</details>

### `hya goal` (`[from: hya/goal]`)

```sh
hya goal <GOAL> [--max-iterations <N>]
```

Runs iterative worker turns until the goal's reviewer agent confirms `<GOAL>` is satisfied or `--max-iterations` (default `6`) is reached. The worker reports completion with the `goal_complete` tool, and the reviewer then checks the workspace itself. Requires `hya/goal` enabled.

### `hya loop` (`[from: hya/loop]`)

```sh
hya loop --target <TARGET> [--until <CMD> | --while <CMD>] [--budget <N> | --max-iterations <N>] [--evaluator-model <MODEL>]
```

The `hya/loop` bundle runs up to 10 rounds by default. Use `--budget` or `--max-iterations` to set a limit from 1 to 100. Choose one shell check.

| Check | Exit `0` | Exit `1` |
| --- | --- | --- |
| `--until <CMD>` | Stop | Continue |
| `--while <CMD>` | Continue | Stop |

Any other exit code or a timeout aborts the loop. See [command-verified autopilot](../advanced/automation.md#3-command-verified-autopilot-hya-loop) for examples.

### `hya workflow`

Contributed by `hya/workflow` (see [Subagents & Workflows](../guide/subagents-and-workflows.md)). `list` and `info` open `--db` read-only without taking the daemon lock; `use`, `run`, and `state` execute on `--db` (routing through the running daemon when active).

<div class="docs-tabs" data-label="Workflow commands">

<div id="workflow-browse" data-tab="Browse">

```sh
hya workflow list [--json]
hya workflow info <NAME> [--json]
```

</div>

<div id="workflow-run" data-tab="Select and run">

```sh
hya [--db <PATH>] workflow use <NAME> --session <SESSION_ID> [--revision <REV>]
hya [--db <PATH>] workflow run [<NAME>] [--session <SESSION_ID>] [--input KEY=VALUE]... [--revision <REV>] [--json]
```

</div>

<div id="workflow-state" data-tab="State">

```sh
hya [--db <PATH>] workflow state --session <SESSION_ID> [--json]
```

</div>

</div>

## Background daemon & remote relay

See [Daemon & Remote Relay](../advanced/daemon-and-relay.md) for deployment setups.

### `hya server`

Operates on `--db`, which defaults to the active profile's database, so `hya --profile <name> server ...` controls that profile's daemon.

<div class="docs-tabs" data-label="Daemon commands">

<div id="server-inspect" data-tab="Inspect">

| Command | Description |
| --- | --- |
| `hya server status [--json]` | Print daemon URL, PID, version, DB path, uptime, log path, and relay status (exits `1` if stopped). |
| `hya server list [--json]` | List the running default-database daemon of `default` and every `profiles/*.toml` under the active config directory (`--config` / `HYA_CONFIG` / default): profile, PID, URL, version, and database. Reads each profile's discovery file and health-checks the server it names; starts nothing. Daemons on a custom `--db` or profiles only under another `--config` are outside this set. |
| `hya server logs [-n, --lines <N>] [-f, --follow]` | Print or follow `<db>.server.log` (default last `100` lines). |

</div>

<div id="server-lifecycle" data-tab="Start and stop">

| Command | Description |
| --- | --- |
| `hya server run [--bind 127.0.0.1:8080] [--ephemeral] [--allow-host <HOST>]... [RELAY_FLAGS]` | Run the foreground HTTP/JSON+SSE+WS and `hya.v2` gRPC server. |
| `hya server start [--allow-host <HOST>]... [RELAY_FLAGS] [--json]` | Start the detached background daemon if not already running. |
| `hya server stop [--force] [--timeout <SECS>]` | Drain active turns and stop the daemon (default timeout `45`s; `--force` sends `SIGKILL` after timeout). |
| `hya server restart [--force] [--timeout <SECS>] [--allow-host <HOST>]... [RELAY_FLAGS] [--json]` | Stop and start a fresh daemon, preserving `--allow-host` and relay settings and restoring interrupted sessions. |

</div>

<div id="server-update" data-tab="Updates">

| Command | Description |
| --- | --- |
| `hya server reload [--json]` | Hot-reload `config.toml`, providers, MCP declarations, and bundles in-process (Tier 1) without restarting the daemon or interrupting active sessions. |
| `hya server upgrade [--exe <PATH>] [--json]` | Spawn the updated `hya` binary and hand off listening sockets and SQLite write ownership online (Tier 2) so active sessions and their subagents finish uninterrupted on the old process while new sessions run natively on the new binary. |

</div>

</div>

<details class="guide-detail">
<summary>Relay flags for server run, start, and restart</summary>

**`RELAY_FLAGS` on `server run|start|restart`:** `--relay <URL>`, `--relay-transport <auto|grpc|ws>`, `--relay-ca <PEM>`, `--relay-ephemeral`, `--relay-heartbeat <SECONDS>`.

</details>

### `hya remote`

Use [paired remote access](../advanced/daemon-and-relay.md#paired-remote-access)
for device identity, scoped visitors and mandatory hybrid key exchange.
The syntax is `hya remote [--json] [--on NAME [--unlock]] COMMAND`.
By default, management commands target the local daemon. Use `--on` for
a saved workstation and `--unlock` to confirm a protected owner operation.
Device enrollment, storage, bridge and attach commands run on the client.

Both invitation commands accept `--qr`, `--require-confirmation`,
`--invite-ttl SECONDS` (default 120, maximum 600), and `--expires TTL`.
A grant has no expiry by default. TTL takes positive seconds or an integer
with a single `m`, `h`, or `d` suffix. JSON output from an invitation or
bridge contains a credential. Keep it out of logs and command histories.

<div class="docs-tabs" data-label="Paired remote access">

<div id="remote-host" data-tab="Workstation">

| Command after `hya remote` | Behavior |
| --- | --- |
| `enable --url URL [--provider server\|cloudflare] [--key-stdin]` | Start or reuse a daemon. A Worker requires its registration key on first use. |
| `disable`, `status`, `diagnose` | Suspend registrations, inspect public settings, or perform an encrypted round trip through a temporary room. |
| `pair [--role owner]` | Issue a full-access invitation. |
| `share (--session ID \| --project ID) [--allow-shell] [--allow-bash]` | Issue a scoped visitor invitation. Both execution switches default to off. |
| `pairing ID`, `approve ID REQUEST_ID`, `cancel ID` | Inspect a pending claim, accept the verified request or revoke the invitation. |

</div>

<div id="remote-client" data-tab="Client">

| Command after `hya remote` | Behavior |
| --- | --- |
| `join [-] [--name NAME] [--label LABEL] [--json --bridge]` | Read a private pairing URL from the hidden prompt or stdin. Defaults to target `workstation` and label `Hya CLI`. With `--json --bridge`, use private pipes for stdin and stdout. The command returns bridge credentials and serves the connection until stdin closes. |
| `list`, `forget NAME`, `--on NAME me` | List saved targets, remove one locally or check the effective grant. |
| `attach NAME [--web-port PORT]` | Start the TUI through a paired bridge. |
| `bridge NAME [--exit-with-stdin]` | Bind an authenticated loopback endpoint. With `--json`, use a private pipe to receive credentials. |

<details class="guide-detail">
<summary>Pair and reconnect from the local TUI</summary>

In a local TUI, run `/connect-remote --name studio` and paste the pairing
URL into the hidden field. Run `/disconnect-remote` to return to the local
daemon. Reconnect with `/connect-remote @studio`. If you omit `--name`, the
TUI generates a name and shows it when connected. `hya remote list` also
lists these saved targets.

</details>

</div>

<div id="remote-grants" data-tab="Grants">

| Command after `hya remote` | Behavior |
| --- | --- |
| `devices` | List current grants, including device and grant identifiers and revisions. |
| `update ID --revision N [--allow-shell BOOL] [--allow-bash BOOL] [--expires TTL \| --no-expiry]` | Change a visitor grant and interrupt its current connections. The revision must match. |
| `revoke-grant ID`, `revoke DEVICE_ID`, `revoke-all --confirm` | Remove one grant, all grants for a device, or all paired grants and open invitations. |

</div>

</div>

### `hya relay`

Use `hya relay proxy` to host a relay. The bearer-link commands below grant broad access through a private `hya://` link. Use [paired access](#hya-remote) for device identity and scoped sharing.

<div class="docs-tabs" data-label="Relay commands">

<div id="relay-proxy" data-tab="Proxy and bridge">

| Command | Description |
| --- | --- |
| `hya relay proxy [--bind 0.0.0.0:8766] [--tls-cert <PEM> --tls-key <PEM>] [--path-prefix <PATH>] [--trust-forwarded <HEADER>] [--max-rooms <N>] [--max-streams-per-room <N>] [--idle-timeout <SECONDS>] [--drain-timeout <SECONDS>] [--stream-rate-bytes-per-sec <BPS>]` | Run the blind, end-to-end encrypted `hya.relay.v1` rendezvous proxy. |
| `hya relay bridge [<LINK>\|-] [--bind 127.0.0.1:0] [--transport auto\|grpc\|ws] [--ca <PEM>] [--json] [--exit-with-stdin]` | Open a local loopback HTTP bridge to a remote daemon over Noise `NKpsk0`. |

</div>

<div id="relay-connect" data-tab="Connection">

| Command | Description |
| --- | --- |
| `hya relay connect <PROXY_URL> [--transport auto\|grpc\|ws] [--ca <PEM>] [--ephemeral] [--json]` | Connect the running daemon on `--db` to a relay proxy and print its `hya://` link. |
| `hya relay disconnect [--json]` | Disconnect the running daemon from its relay proxy. |
| `hya relay status [--json]` | Show relay connection state, room ID, redacted link, and active stream count. |
| `hya relay link [--json]` | Print the running daemon's full secret `hya://` link (`{"link":"..."}` with `--json`). |
| `hya relay rotate [--json]` | Rotate the pre-shared key, revoking all previous links immediately, and print the new link. |

</div>

<div id="relay-check" data-tab="Diagnostics">

| Command | Description |
| --- | --- |
| `hya relay doctor <URL_OR_LINK> [--ca <PEM>] [--timeout <SECONDS>] [--measure-idle] [--json]` | Probe TLS, gRPC, and WebSocket relay paths end-to-end and recommend a transport. Pass `-` to read the target from stdin with echo disabled in an interactive terminal. `--measure-idle` needs the full relay link and checks `GET /v2/health` after gaps of 5, 10, 20, 40, 80, then 120 s. See [relay idle measurement](#relay-idle-measurement) for the results and their scope. |

</div>

</div>

### Relay idle measurement

Use `hya relay doctor - --measure-idle --json` to test a private link through the hidden prompt. The probe checks progressively longer idle intervals.

<details class="guide-detail">
<summary>Keepalives and idle measurement fields</summary>

Between health probes, doctor sends no application traffic and disables its own relay heartbeat and HTTP/2 keepalive probes. The daemon can still send relay heartbeats on its leg. The relay and intermediaries may still send transport keepalives.

The JSON report includes `idle.scope`, the longest gap survived in `idle.survived_secs`, and the first gap in which the relay reported a stream idle timeout in `idle.cut_secs`. If the tunnel survives every gap, `idle.cut_secs` is `null`. A relay shutdown, an offline room, or a disconnect without an idle status ends the measurement with an inconclusive error. A failed or timed-out health probe also ends the measurement with an error. For a complete non-2xx response, the error includes the HTTP status.

</details>

## Configuration, profiles, trust & permissions

### Configuration and profiles

See [Configuration Reference](configuration.md) for file schemas and precedence.

<div class="docs-tabs" data-label="Configuration commands">

<div id="cli-config" data-tab="Config">

| Command | Description |
| --- | --- |
| `hya config schema [config\|models\|profile\|tui\|permissions] [-o, --output <PATH>]` | Emit the Draft 2020-12 JSON Schema for the given file kind (defaults to `config` on `stdout`). |
| `hya config validate [--dir <PATH>] [--json]` | Validate `config.toml`, profile chain, applicable registered Project configs, `models.toml`, `permissions.toml` + active preset, `tool-priority.toml`, and `tui.toml` (`version = 2`). |
| `hya config show [--effective] [--json]` | Print merged config as JSON with secrets masked as `<redacted>`. `--effective` annotates each key with its source layer (`provenance` in `--json`). |
| `hya config paths [--json]` | Print resolved XDG/`HYA_HOME` roots, config/data/state/cache file paths, the active profile's state directory (`profile_state_dir`), and active profile/Project files. |

</div>

<div id="cli-profile" data-tab="Profiles">

| Command | Description |
| --- | --- |
| `hya profile list` | List standalone `profiles/*.toml` names and descriptions. |
| `hya profile show <NAME>` | Print the profile's file path, `extends` chain, description, and merged overrides as JSON. |
| `hya profile create <NAME>` | Create an empty `profiles/<NAME>.toml` beside the active `config.toml` and print its path. Fails if it exists. Its state lives in `<state>/profiles/<NAME>/` once used. |

</div>

<div id="cli-migrate" data-tab="Migrate">

Preview changes before importing settings. This example checks a Codex migration without applying it.

```sh
hya migrate --from codex --dry-run
```

| Command | Description |
| --- | --- |
| `hya migrate [--from <pi\|codex\|claude>...] [--dry-run] [--force] [--dir <DIR>] [--scope <all\|user\|project>] [--json]` | Discover, preview (`--dry-run`), and safely import user-level and project-level configuration from Claude Code, Codex, and Pi into Hya (`config.toml`, `models.toml`, `auth.json`, `AGENTS.md`, `commands/`, `skills/`). See [Migrating from Claude Code, Codex & Pi](../guide/migrating-to-hya.md). |

</div>

</div>

### Project trust and saved permission rules

Checkout trust decisions and persistent rules live in `permissions.toml` (see [Projects, Permissions & Safety](../guide/projects-and-permissions.md)). Paths default to the current directory.

<div class="docs-tabs" data-label="Trust and permission commands">

<div id="cli-trust" data-tab="Checkout trust">

| Command | Description |
| --- | --- |
| `hya trust set <none\|limited\|all> [<PATH>]` | Save checkout trust for `<PATH>` (shorthands: `hya trust <none\|limited\|all> [<PATH>]` or `hya trust <PATH> <none\|limited\|all>`). |
| `hya trust show [<PATH>]` | Print canonical directory path, saved trust level (or `undecided`), and detected checkout artifacts. |
| `hya trust list [--json]` | List saved checkout trust entries (`[{path, trust}]` with `--json`). |

</div>

<div id="cli-permissions" data-tab="Permissions">

| Command | Description |
| --- | --- |
| `hya permissions show [--dir <PATH>] [--session <ID> [--backend <URL>]] [--json]` | Show effective `default_mode`, `bypass_ignores_deny`, `allow`/`ask`/`deny`, `additional_directories`, `trust`, and (with `--session`) `active_grants`. |
| `hya permissions list [--json]` | List saved global and Project rules (`[{id, scope, bucket, rule}]` with `--json`). |
| `hya permissions add <allow\|ask\|deny> <RULE> [--project <PATH>]` | Save a global rule or a Project-scoped rule (`--project <PATH>`). |
| `hya permissions revoke <ID_OR_RULE> [--project <PATH>]` | Delete a saved rule by its ID from `permissions list` or by exact rule text. |

</div>

</div>

## Auth, providers, models, sessions & agents

Start with [Connect a model](../getting-started/connect-a-model.md) for a guided setup. See [Models, Providers & Auth](../guide/models-and-auth.md) for account management and custom providers.

### `hya auth`

<div class="docs-tabs" data-label="Provider authentication">

<div id="auth-login" data-tab="Sign in">

| Command | Description |
| --- | --- |
| `hya auth login` | Choose an enabled bundle’s sign-in method or **Custom API** by number or name. Bundle methods can open a browser, check an external session, or ask for a key directly. Custom setup asks for a protocol, base URL, and masked API key, then saves a new provider. See [terminal setup](../guide/models-and-auth.md#sign-in-from-your-terminal). |
| `hya auth login <PROVIDER> [--api-key-stdin]` | Save an API key for `<PROVIDER>` in `auth.json` (`0600`). Prompts with hidden echo on a TTY, or reads `stdin` with `--api-key-stdin`. |

</div>

<div id="auth-oauth" data-tab="OAuth">

| Command | Description |
| --- | --- |
| `hya auth login <PROVIDER> --oauth <TYPE> [--account <ID>] [--browser\|--no-browser] [--loopback] [--register-model <MODEL_ID>] [--base-url <URL>]` | Sign in via OAuth (e.g. `hya auth login anthropic --oauth claude-plan` with `hya/provider-anthropic`, or `hya auth login chatgpt --oauth chatgpt-plan` with `hya/openai-oauth`). `hya auth login --help` lists the OAuth types the enabled bundles provide. |

For manual process-provider OAuth login, use `--no-browser` and paste `code#state` or the full callback URL containing the code and matching state.

</div>

<div id="auth-accounts" data-tab="Accounts">

| Command | Description |
| --- | --- |
| `hya auth list [<PROVIDER>] [--json]` | List saved accounts, active marker, sign-in state, auth type, and expiry (`hya auth status` is an alias). |
| `hya auth use <PROVIDER> <ACCOUNT>` | Switch the active signed-in account for `<PROVIDER>` and sync any running daemon. |
| `hya auth logout <PROVIDER> [<ACCOUNT>] [--forget]` | Clear saved tokens for an account and attempt remote revocation when the OAuth flow supports it. `--forget` also deletes saved OAuth client registration. |

Logout with `claude-plan` clears local credentials only. Hya warns if it cannot load the OAuth flow or if a remote revocation attempt fails. To disconnect ChatGPT when remote revocation is unavailable or unconfirmed, use ChatGPT Settings.

</div>

</div>

### `hya provider`

| Command | Description |
| --- | --- |
| `hya provider add [--name <ID>] [--base-url <URL>] [--protocol <KIND>] [--api-key <KEY> \| --api-key-stdin] [--proxy <URL>] [-y]` | Interactive or scripted wizard to add a provider to `models.toml`, discover models, and sync a running daemon. With `--protocol <KIND>` for a process provider declaring `endpoint: "none"`, omit `--base-url`. If it supports subscription sign-in, a key is optional. `--proxy` (`http://` or `https://`) sends the provider's requests through that proxy and saves it as `proxy`. |
| `hya provider list [--refresh] [--json]` | List configured providers with protocol, base URL, auth status, and model count. |
| `hya provider remove <ID> [-y]` | Remove a provider from `models.toml`, delete its saved credentials, and clear its model cache. |

### `hya model` & `hya agent`

| Command | Description |
| --- | --- |
| `hya model list [<PROVIDER>] [--refresh] [--json]` | List available `provider/model` IDs (`--refresh` re-fetches remote catalogs). |
| `hya model default [<MODEL>] [--json]` | Print or set `default_model` in `config.toml` (`provider/model` or `provider/model#effort`). |
| `hya agent list [--json]` | List selectable agents and roles from the active catalog. |

### `hya session`

| Command | Description |
| --- | --- |
| `hya session list [--all \| --archived] [--all-profiles] [--json]` | List the active profile's sessions (or those on `--db`) newest-first. `--all` includes subagents and archived sessions; `--archived` shows only archived sessions. `--all-profiles` lists every profile's database instead, read-only, with a `profile` column and JSON key; it skips profiles that have no database yet and cannot be combined with `--db`. |
| `hya session archive <ID>` | Archive a root session (routes through the running daemon when active). |
| `hya session unarchive <ID>` | Unarchive a root session. |
| `hya session events <ID>` | Dump a session's complete durable event log as JSONL (read-only; never locks `--db`). |

## Bundles, ABI, diagnostics & updates

### `hya bundle`

Manage `.hyabundle` packages across `builtin`, `user` (`~/.local/share/hya/bundles/registry.sqlite3`), and `project` (`<root>/.hya/bundles/`) scopes. See [Profiles & Bundles](../advanced/profiles-and-bundles.md) and [Authoring & Publishing Bundles](../developers/bundles.md). `--registry` also takes a URL; a URL whose path ends in `/registry.json` reads a [single-file catalog](../advanced/profiles-and-bundles.md#single-file-catalogs-registryjson).

<div class="docs-tabs" data-label="Bundle commands">

<div id="bundle-inspect" data-tab="Inspect">

| Command | Description |
| --- | --- |
| `hya bundle list [--scope all\|builtin\|user\|project] [--json]` | List installed bundles (`NAME VERSION AGENT STATE KIND SCOPE`). Unmet prerequisites appear as `inactive (missing ...)` or `inactive (disabled ...)`. JSON reports `state: "inactive"` with the reason in `error`. |
| `hya bundle info [--scope ...] [--registry <NAME_OR_URL>] [--json] <TARGET>` | Show manifest details and `trust_tier` for an installed bundle, `.hyabundle` archive, or remote ID. |
| `hya bundle search [--scope ...] [--remote] [--installed] [--registry <NAME_OR_URL>] [--json] <QUERY>` | Search local or remote bundles, agents, skills, and tools (pass `""` with `--remote` to list all). |
| `hya bundle schema [--scope ...] [--json] <TARGET>` | List custom URI schemes (`schemas:`) declared by a bundle. |

</div>

<div id="bundle-install" data-tab="Install">

| Command | Description |
| --- | --- |
| `hya bundle install <TARGET>... [--no-deps] [--registry <NAME>] [--scope user\|project] [--overwrite] [--sigstore <PATH>] [--require-official] [--from-source] [--auto-toolchain] [--profile-setup] [-y]` | Install one or more `.hyabundle` files, `<publisher/name[@version]>` registry targets, or `'git:<url>[?subdir=<path>]#<ref>'` sources in one batch. Add `--no-deps` to skip dependency resolution. `--sigstore` requires a single user-scope archive. `--profile-setup` creates missing configuration profiles declared by user-scope bundles. Interactive installs offer setup. `-y` alone prints a setup hint. |
| `hya bundle install --profile <NAME> [--registry <NAME>] [--scope user\|project] [--overwrite] [--require-official] [--profile-setup] [-y]` | Install a named bundle profile (`default`, `minimal`, `providers`, `tui`). After `install` or `mirror`, `--profile` names this registry distribution; give the configuration profile before `bundle` (`hya --profile auto bundle install ...`) or through `HYA_PROFILE`. |
| `hya bundle install --claude <SOURCE> [--no-deps] [--registry <NAME>] [--scope user\|project] [--overwrite] [-y]` | Convert and install a Claude Code plugin directory or `<marketplace>#<entry>`. |

</div>

<div id="bundle-manage" data-tab="Manage">

| Command | Description |
| --- | --- |
| `hya bundle upgrade <BUNDLE_ID \| --all> [--registry <NAME>] [-y]` | Upgrade one or all user-installed bundles to compatible newer releases. `hya bundle update` is an alias with the same arguments. Both check for [retired official bundles](../getting-started/installation.md#retired-official-bundles). |
| `hya bundle remove [--scope user\|project] [-y] <BUNDLE_ID>` | Remove a bundle. User-scope removal deletes its declared profile file only when the contents match what the manifest generates and no other installed user bundle declares that profile. Preserve the profile state directory. |
| `hya bundle enable <BUNDLE_ID>` / `disable <BUNDLE_ID>` | Enable or disable an installed bundle in the active configuration profile (`--profile <NAME>` picks another) without removing it. |
| `hya bundle refresh` | Reload edited project bundles and bundle TOML configs in the running daemon. |

</div>

<div id="bundle-publish" data-tab="Package">

| Command | Description |
| --- | --- |
| `hya bundle pack <SOURCE_DIR> <OUTPUT.hyabundle>` | Pack a bundle directory into a deterministic `.hyabundle` archive. |
| `hya bundle verify [--scope user\|project] [--overwrite] [--strict] [--protocol-smoke] [--json] <PACKAGE_OR_DIR>` | Dry-run package verification, schema/secret checks (`--strict`), and JS JSON-RPC lifecycle checks (`--protocol-smoke`). Tool parameter arrays without `items` produce a warning, or an error with `--strict`. |
| `hya bundle verify --conformance <CDYLIB>` | Run the [Native ABI v3](../developers/native-abi.md) conformance suite against a compiled shared library in a child process. |

</div>

</div>

<details class="guide-detail">
<summary>Registry management and offline mirror exports</summary>

For a complete transfer checklist, see [Offline Mirrors & Source Builds](../advanced/offline-and-source.md).

| Command | Description |
| --- | --- |
| `hya bundle registry list\|add\|remove\|refresh` | Manage static Registry v2 roots in `~/.config/hya/bundle-registries.json` (`list [--json]`, `add <NAME> <URL>`, `remove <NAME>`, `refresh [<NAME>]`). |
| `hya bundle mirror --profile <NAME> --target <TRIPLE> --out <DIR> [--registry <NAME>]` | Export a profile and its full artifact closure into `<DIR>` for [offline installation](../advanced/offline-and-source.md). |
| `hya bundle mirror --bundle <ID[@VERSION]> ... --registry <NAME_OR_URL> --target <TRIPLE> --out <DIR>` | Repeat `--bundle` to export a pinned set and its dependencies as the `selected` offline profile. A `registry.json` URL reads one snapshot; the output remains a v2 mirror. |

</details>

### `hya bus`

Inspect the unified [hya-bus](../developers/hya-bus.md) mount table. The commands ask the running daemon on `--db`. Without one, they show what a new daemon would load for the directory, and `--session` fails:

<div class="docs-tabs" data-label="Bus commands">

<div id="bus-inspect" data-tab="Inspect">

| Command | Description |
| --- | --- |
| `hya bus tree [--session <ID>] [--directory <DIR>] [--kind <KIND>] [--conflicts] [--json]` | Print the mounts by domain, each with its topology, status, active owner, and provider or pipeline order. `--conflicts` keeps only mounts with an unresolved conflict. |
| `hya bus inspect <MOUNT_POINT> [--session <ID>] [--directory <DIR>] [--json]` | Show one mount point: its active owner, order, conflicts and candidates (tier, runtime kind, execution mode, lazy state). For a tool such as `hya.tool/read`, this is the full provider order, with unavailable providers marked. |
| `hya bus conflicts [--session <ID>] [--directory <DIR>] [--json]` | List unresolved mount conflicts (fallback or frozen), then every tool with more than one provider, and pipeline diagnostics. A tool with several providers is no conflict: the list shows their order and the active one. |

</div>

<div id="bus-priority" data-tab="Tool priority">

| Command | Description |
| --- | --- |
| `hya bus priority <TOOL> [--json]` | Show the order of the tool's providers, who set it (`auto`, `user`, or the current `project`), the active one, and those that are unavailable or not loaded, such as a disabled bundle. |
| `hya bus priority <TOOL> <PROVIDER>... [--json]` | Set the order, highest first. A provider is a bundle ID, `plugin:<id>`, or `builtin`. Those you leave out follow in the default order. |
| `hya bus priority <TOOL> --auto [--json]` | Return the tool to the default order. |
| `hya bus priority <TOOL> <PROVIDER>...\|--auto --project [--json]` | Set or remove the [Project's own order](configuration.md#the-order-of-a-project). Without `--project`, the command changes your order for all Projects. |

<details class="guide-detail">
<summary>Priority files, project overrides, and examples</summary>

`hya bus priority` edits [`tool-priority.toml`](configuration.md#tool-provider-order-tool-prioritytoml) next to the active `config.toml` (`--config`, then `$HYA_CONFIG`). If the daemon of `--db` uses the same `config.toml`, the daemon makes the change, and the command succeeds once new turns use the order. Otherwise the command edits the file itself, unless `--pure` is set. An unknown tool, a malformed provider ID or an invalid file is an error, and nothing is written.

The answer is always the order in use in the current directory, or in `--directory <DIR>`. If you change your own order where the Project has one, `hya` saves it and tells you that the Project's order decides there.

With `--project`, the command edits `<project>/.hya/tool-priority.toml` instead. It refuses, before it writes anything, a directory in no Project that `hya` knows, and a Project whose saved checkout trust is not `all`. Run `hya trust all <path>` to trust it.

```bash
hya bus priority grep                     # show the order
hya bus priority grep builtin acme/search # your order
hya bus priority grep --auto              # back to the default
hya bus priority grep acme/search --project # only in this Project
```

</details>

</div>

</div>

### `hya doctor`, `hya abi info`, `hya completions` & `hya update`

<div class="docs-tabs" data-label="Maintenance commands">

<div id="cli-doctor" data-tab="Diagnostics">

| Command | Description |
| --- | --- |
| `hya doctor [--json]` | Check `config.toml`, `auth.json` permissions, `--db` / daemon health, enabled bundles, and Bun/TUI assets (exits `1` on failure). Inactive bundles and their reasons appear in the bundle check without failing it. |
| `hya abi info [--json]` | Report host `hya_version`, `target`, `abi_semver`, `abi_major` (`3`), and Native ABI v3 interface IDs, revisions, and lifecycle status. |

</div>

<div id="cli-completions" data-tab="Completions">

| Command | Description |
| --- | --- |
| `hya completions <bash\|zsh\|fish\|powershell>` | Print shell completions generated dynamically from core and enabled bundle commands. |

</div>

<div id="cli-update" data-tab="Updates">

Check for a new version before applying changes.

```sh
hya update --check
```

```sh
hya update [--check] [--json] [--version <VERSION>] [--prefix <DIR>] [--bundles <profile\|compat\|all\|none>] [--no-bundles] [--rollback] [--force] [--drain-timeout <SECS>] [--json-progress] [--allow-restart-in-session] [--registry <NAME_OR_URL>] [--from-source [--auto-toolchain] [-y]]
```

<details class="guide-detail">
<summary>Bundle coordination, daemon handoff, and rollback</summary>

Check (`--check [--json]`), verify, and install a host release into an immutable `<prefix>/lib/hya/releases/<ver>-<digest>/` directory, reuse shared runtimes (`runtimes/`), pre-stage compatible bundle upgrades (`--bundles=profile`, the default, covers every installed official bundle, enabled or not; `compat`, `all`, or `none`/`--no-bundles`; see [Update Hya](../getting-started/installation.md#update-hya)), and perform staged canary Tier 2 `server upgrade` handoffs across running daemons before atomically flipping `current` and `previous` symlinks. `--rollback` reverts `current` to `previous` with a reverse Tier 2 handoff. `--drain-timeout <SECS>` bounds waiting for active sessions when a schema or codec migration requires draining. `--json-progress` streams structured NDJSON progress lines (used by `/update`). Active sessions keep their old release via kernel `.lease` locks until `/reload` or turn completion; unreferenced releases are garbage-collected after draining daemons exit. Without `--db`, upgrades the running default-database daemon of every profile under the active config directory; pass `--db <PATH>` to target a custom database.

</details>

<details class="guide-detail">
<summary>Release signatures and in-session updates</summary>

Official updates require a `cosign sign-blob` message signature on `SHA256SUMS` (and `release-manifest.json` when present). A bare update refuses versions older than the running Hya version. Use `--version <VERSION>` to select an older signed release, or `--rollback` to restore the `previous` release. When invoked inside an active session (`HYA_TOOL_OWNER`), upgrades that cannot use online Tier 2 handoff refuse to self-terminate the session unless `--allow-restart-in-session` is passed. See [Update Hya](../getting-started/installation.md#update-hya).

</details>

</div>

</div>

## Database lock & exit codes

| Exit code | Meaning |
| --- | --- |
| `0` | Success (including clean daemon `SIGTERM`/`SIGINT` drain). |
| `1` | Runtime, validation, provider, verification, or `hya doctor` failure. |
| `2` | CLI flag or argument parsing error. |
| `75` | Database locked by another process (`EX_TEMPFAIL`), or per-run flag incompatible with the running daemon. |
| `130` | Interrupted by `Ctrl+C` (`SIGINT`). |
| `143` | Terminated by `SIGTERM`, or by `SIGHUP` during headless execution. |

<details class="guide-detail">
<summary>Why a command exits with code 75</summary>

Only **one writer** may hold a file-backed SQLite database (`<db>.runtime-owner.lock`) at a time:
- When a daemon owns `--db`, compatible commands (`hya exec`, `hya workflow run`, `hya session archive`) automatically route over `/v2` to that server.
- Flags that cannot apply to an already-running server (`exec --bare`, `exec --bundles`, `exec --pure`, `exec --yolo` with `--session`/`-c`, or a second `hya server run` on the same DB) fail immediately with exit code **`75`** — pass `--ephemeral` or a separate `--db` instead.
- Read-only commands (`hya session list`, `hya session events`, `hya workflow list|info`) never acquire the write lock.

</details>
