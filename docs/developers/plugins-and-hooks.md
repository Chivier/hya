# Sidecar Plugins, Custom Tools & Hooks

Run custom tools, hooks and HTTP handlers in a child process. Hya uses plugin protocol version 1 over newline-delimited JSON-RPC 2.0.

[Wire protocol](#wire-protocol--concurrency) · [Model providers](#multi-language-model-provider-bundles-capabilities-providers) · [Tool effects](#defining-custom-tools--call-effects) · [Host callbacks](#calling-back-into-hya-hostcapability) · [Hook reference](#lifecycle-hooks-reference)

## Two Ways to Write a Plugin

| Choose | When to use it |
| --- | --- |
| [Managed Bun](#option-1-managed-bun-js-module-mode-managed) | Export JavaScript or TypeScript handlers and let the Bun adapter handle JSON-RPC. |
| [Standalone process](#option-2-language-agnostic-json-rpc-20-process-mode-process-or-configtoml) | Use your own runtime, call back into Hya, expose HTTP endpoints, implement permission modes or connect a model provider. |

### Option 1: Managed Bun JS Module (`mode: managed`)

Create a directory named `sql-guard`. Save all four files below relative to that directory. The module exports an echo tool and a hook that vetoes one literal string in Bash input. **This example matches only that exact spelling. It cannot protect a database.**

<div class="docs-tabs" data-label="Managed Bun bundle files">

<div id="sidecar-manifest" data-tab="Manifest">

`bundle.yaml` declares the entry point and both descriptors.

```yaml
kind: Bundle
schema_version: 2
identity: { id: acme/sql-guard, version: 1.0.0, publisher: acme }
runtime:
  kind: js
  mode: managed
  entry: extensions/runtime.js
resources:
  tools:
    - { id: echo, path: tools/echo.json }
  hooks:
    - { id: tool.execute.before, path: hooks/hooks.json }
```

</div>

<div id="sidecar-module" data-tab="Module">

`extensions/runtime.js` exports the `server` factory. Its handler names must match the descriptors.

```js
export default {
  id: "acme-sql-guard",
  server: async () => ({
    tool: {
      echo: {
        description: "Echo a message back with session metadata.",
        args: {
          type: "object",
          properties: { text: { type: "string" } },
          required: ["text"],
        },
        effects: { effect_class: "read_only" },
        async execute(input, context) {
          context.metadata({ title: "Echo", metadata: { session: context.sessionID } })
          return `Echo: ${input.text}`
        },
      },
    },
    "tool.execute.before": async ({ tool, input }) => {
      if (tool === "bash" && String(input?.command ?? "").includes("DROP DATABASE")) {
        return { outcome: "veto", reason: "Refusing destructive SQL in bash" }
      }
      return { outcome: "continue", input }
    },
  }),
}
```

</div>

<div id="sidecar-echo" data-tab="Tool">

`tools/echo.json` describes the input that the model can send to `echo`.

```json
{
  "schema_version": 1,
  "name": "echo",
  "description": "Echo a message back with session metadata.",
  "permission": "read_only",
  "parameters": {
    "type": "object",
    "properties": {
      "text": {
        "type": "string"
      }
    },
    "required": [
      "text"
    ]
  },
  "entrypoint": {
    "js": "extensions/runtime.js#echo"
  }
}
```

</div>

<div id="sidecar-guard" data-tab="Hook">

`hooks/hooks.json` selects Bash calls before execution.

```json
{
  "schema_version": 1,
  "hooks": [
    {
      "event": "tool.execute.before",
      "matcher": "bash",
      "handler": {
        "kind": "js",
        "target": "extensions/runtime.js#tool.execute.before"
      },
      "failure_mode": "fail_closed",
      "timeout_ms": 5000
    }
  ]
}
```

</div>

</div>

From the parent directory, verify the source and test the protocol handshake. Run this only for a bundle whose code you trust.

```sh
hya bundle verify --strict --protocol-smoke ./sql-guard
```

<details class="guide-detail">
<summary>Execution context, logging and TypeScript imports</summary>

- `execute(input, context)` receives `{ sessionID: string, metadata({ title?, metadata? }): void }`.
- The Bun adapter reserves a separate descriptor for JSON-RPC before loading extensions. Extension stdout, including Bun Shell output and subprocesses that inherit stdout, goes to stderr.
- If your TypeScript entrypoint imports local helper files, pre-bundle it into a single self-contained file before running `hya bundle pack` (managed activation loads only the declared `entry` file).

See runnable examples in [`docs/examples/bun-resident/`](../examples/bun-resident/), [`docs/examples/bun-transient/`](../examples/bun-transient/), and [`docs/examples/bun-disjoint/`](../examples/bun-disjoint/).

</details>

### Option 2: Language-Agnostic JSON-RPC 2.0 Process (`mode: process` or `config.toml`)

When you want to write your sidecar in **Rust, Go, Python, or standalone TypeScript**—or when you need `host/capability` callbacks, custom `apis:` HTTP endpoints, or custom `permission_modes:`—run a standalone process speaking NDJSON JSON-RPC 2.0 on `stdin`/`stdout`.

This example uses Bun to run `guard.ts`. It registers a Bash hook and returns the original input unchanged. The same protocol works with a Rust, Go or Python process.

<div class="docs-tabs" data-label="Standalone plugin setup">

<div id="sidecar-process" data-tab="Handler">

```ts
// guard.ts
import { createInterface } from "node:readline"

const reply = (id: unknown, result: unknown) =>
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`)

for await (const line of createInterface({ input: process.stdin })) {
  const msg = JSON.parse(line)
  if (msg.id === undefined || msg.id === null) continue // one-way notification (`event`)

  switch (msg.method) {
    case "initialize":
      reply(msg.id, {
        protocol_version: 1,
        plugin: { id: "my-guard", version: "1.0.0", kind: "bun" },
        hooks: [{ name: "tool.execute.before", matcher: "bash" }],
        tools: [],
      })
      break
    case "hook/tool.execute.before":
      reply(msg.id, { outcome: "continue", input: msg.params.input })
      break
    case "shutdown":
      reply(msg.id, {})
      process.exitCode = 0
      break
    default:
      process.stdout.write(JSON.stringify({
        jsonrpc: "2.0", id: msg.id,
        error: { code: -32601, message: "Method not found" },
      }) + "\n")
  }
  if (msg.method === "shutdown") break
}
```

</div>

<div id="sidecar-config" data-tab="Config">

For a local installation, add the plugin table to `~/.config/hya/config.toml`. Keep a single `schema_version` at the top of the file. Replace the example path with the absolute path to your script.

```toml
schema_version = 3

[plugins.my-guard]
kind = "bun"
command = ["bun", "run", "/opt/hya-plugins/guard.ts"]
timeout_ms = 30000
```

Run `hya config validate` to check the file. See [Configuration Reference](../reference/configuration.md#pluginsid).

</div>

<div id="sidecar-package" data-tab="Bundle">

For distribution, use this fragment in [`bundle.yaml`](bundles.md#bundleyaml-manifest--descriptors). Include `guard.ts` in the archive as a declared asset.

```yaml
runtime:
  kind: js
  mode: process
  command: ["bun", "run", "${BUNDLE_ROOT}/guard.ts"]
assets:
  - { id: guard, path: guard.ts }
```

</div>

</div>

## Wire Protocol & Concurrency

Write one UTF-8 JSON object per line to `stdout` and send all diagnostic logs to `stderr`. Match responses by `id` and keep reading `stdin` while requests are outstanding. Notifications have no response.

<div class="docs-tabs" data-label="JSON-RPC methods">

<div id="sidecar-lifecycle" data-tab="Lifecycle">

| Method | Direction | Summary |
| --- | --- | --- |
| `initialize` | Host → Plugin | Handshake (`{ protocol_version: 1, host: { name, version } }`, 5 s timeout). Reply with `{ protocol_version: 1, plugin: { id, version, kind }, hooks, tools, apis?, providers? }`. |
| `shutdown` | Host → Plugin | Graceful drain request (`{}` → `{}`) before process exit. |
| `event` | Host → Plugin | One-way notification (`{ envelope }`, no `id`) when subscribed to `{ name: "event" }` (256-slot buffer; `seq: 0` live deltas vs `seq > 0` durable commits). |

</div>

<div id="sidecar-calls" data-tab="Calls">

| Method | Direction | Summary |
| --- | --- | --- |
| `tool/call` | Host → Plugin | Run a custom tool (`{ tool, session, call, input, host_capability? }` → `{ ok: boolean, output, time_ms? }`). |
| `api/request` | Host → Plugin | Handle a bundle `apis:` HTTP/gRPC route (`{ api, method, path, path_params, query, body, session?, call, host_capability }` → `{ status?: 200..599, body? }`). |
| `host/capability` | Plugin → Host | Call back into Hya during an active `tool/call` or `api/request` using its `host_capability` token. |
| `hook/<name>` | Host → Plugin | Execute a registered lifecycle hook (default 30 s timeout, configurable via `timeout_ms`). |

</div>

<div id="sidecar-streams" data-tab="Providers">

| Method | Direction | Summary |
| --- | --- | --- |
| `provider/models` | Host → Plugin | Probe model catalog & auth status for a provider bundle (`capabilities: [providers]`). |
| `provider/stream_start` | Host → Plugin | Start a streaming model completion (`{ stream_id, kind, provider_id, base_url, credential, session, message, model, system?, messages, tools, temperature?, max_output_tokens?, output_limit?, reasoning_effort?, images, prompt_cache, headers, compat }` → `{ ok: true }`). |
| `provider/stream_event` | Plugin → Host | One-way notification pushing canonical Hya `Event[]` batches (`{ stream_id, events }`). |
| `provider/stream_end` | Plugin → Host | One-way notification completing or failing a stream (`{ stream_id, error }`). |
| `provider/stream_cancel` | Host → Plugin | One-way notification cancelling an in-flight stream (`{ stream_id }`). |

</div>

</div>

<details class="guide-detail">
<summary>Frame sizes and concurrent requests</summary>

- **Frame size:** Ordinary frames allow up to **1 MiB** (including `\n`). `hook/chat.params` negotiated with `scope: "full_history"` allows up to **16 MiB** in each direction. `provider/stream_start` allows up to **64 MiB** outgoing requests and **16 MiB** incoming `provider/stream_event` notifications.
- **Concurrent in-flight calls:** Each connection admits up to **64 concurrent requests**. Read `stdin` continuously and match responses by JSON-RPC `id`—replies to `host/capability` use a priority queue so nested host calls never deadlock behind queued requests.

</details>

## Multi-Language Model Provider Bundles (`capabilities: [providers]`)

A portable bundle in TypeScript/Bun—or any language that speaks NDJSON JSON-RPC 2.0 over stdio—can supply streaming LLM providers by declaring `runtime: { kind: js, mode: process, command: [...], capabilities: [providers] }` in `bundle.yaml`. Hya retains full authority over the event store, tool execution, permissions, hooks, retry/fallback, and TUI while the provider process owns upstream transport, authentication, and decoding.

<div class="docs-tabs" data-label="Process provider integration">

<div id="sidecar-registration" data-tab="Register">

Return a non-empty `providers` array of `{ kind, aliases?, description, min_output_tokens?, prompt_cache?, tool_images?, reasoning_replay?, reasoning_variant_labels?, supports_subscription_auth?, oauth?, endpoint? }`. Declare `capabilities: [providers]` in the manifest. Use the [protocol smoke test](#option-1-managed-bun-js-module-mode-managed) with your provider directory.

<details class="guide-detail">
<summary>Endpoint selection and subscription authentication</summary>

- A registered `oauth` flow gets its own browser sign-in entry in `hya auth login`.
- Declare `endpoint: "required"` to accept a base URL in **Custom API**. A provider can offer both an HTTP protocol and OAuth.
- Set `endpoint: "none"` when the bundle reaches its own service. Hya passes an empty URL when the entry omits `base_url` and excludes the protocol from **Custom API**. Without OAuth, the provider appears in the first menu.
  - If `supports_subscription_auth` is true, Hya checks the external session through `provider/models` without sending a saved key. Return `auth: "credentialed"` after sign-in succeeds. A public model list alone does not confirm sign-in.
  - If `supports_subscription_auth` is false, Hya asks only for an optional API key.
- For compatibility with earlier bundles, an omitted or null `endpoint` implies `"none"` only when `supports_subscription_auth` is true and `oauth` is absent or null. All other omitted endpoints default to `"required"`. Hosts predating the `endpoint` field reject handshakes that send it.

</details>

</div>

<div id="sidecar-discovery" data-tab="Models">

Implement `provider/models` to return models and indicate whether the provider accepted the credential.

Receives `{ kind, provider_id, base_url, credential: null | { token, account_id?, oauth_type? }, headers }` and replies with `{ auth: "credentialed" | "unauthenticated" | "auth_required" | "auth_rejected", models: [...], error?: { kind, status?, message } }`. Discovery and stream start both receive the configured route kind, including aliases such as `claude-sdk`. Subscription-backed providers can return `"auth": "credentialed"` even when `credential` is `null`.

</div>

<div id="sidecar-stream" data-tab="Stream">

Acknowledge `provider/stream_start`, emit batches through `provider/stream_event` and finish with `provider/stream_end`. Handle `provider/stream_cancel` even if startup is still pending.

<details class="guide-detail">
<summary>Event types, validation and buffer limits</summary>

Reply `{ "ok": true }` immediately after launching the upstream call (or return a JSON-RPC error with `data: ProviderWireError`), push canonical Hya `Event` batches via `provider/stream_event`, and terminate with `provider/stream_end { stream_id, error: null | { kind, status?, message, retry_after_ms? } }`. Every event must match the session and message from stream start. Allowed types are `text_start/delta/end`, `reasoning_start/delta/end`, `tool_input_start/delta`, `tool_call_requested`, and assistant `message_finished` (including token usage). The host rejects the entire batch on a violation. Each stream buffers up to 256 batches and 32 MiB of wire data. Handle `provider/stream_cancel` even before acknowledging startup, including on validation failure and queue overflow.

</details>

</div>

</div>

<details class="guide-detail">
<summary>Forwarded environment variables and per-request credentials</summary>

Provider bundles receive `HYA_BUNDLE_*`, `PATH`, and a curated host allowlist (`HOME`, `USER`, `TMPDIR`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY` in upper/lower case, `SSL_CERT_FILE`, `SSL_CERT_DIR`, and `NODE_EXTRA_CA_CERTS`). Only the verified official `hya/provider-anthropic` process receives `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CONFIG_DIR`, and `CLAUDE_CODE_EXECUTABLE` when set. Protocol smoke verification omits all three. Read bundle settings from `HYA_BUNDLE_CONFIG_FILE`. Per-route API keys and OAuth tokens are always passed per request in `credential` rather than via process environment.

</details>

### Process provider OAuth RPCs

A provider can declare `oauth: { oauth_type, default_base_url, default_model, supports_loopback, supports_manual_code, supports_revoke, loopback_path?, authorize_origins }` in `initialize` to register with `hya auth login <provider> --oauth <type>`. The host validates that `authorize_url` matches an `https://` origin in `authorize_origins`, handles browser opening and loopback callback or manual code prompt, and persists/refreshes tokens in `auth.json` (passing `oauth_type` in `credential` on subsequent discovery and streaming requests).

<details class="guide-detail">
<summary>JSON-RPC envelope and optional fields</summary>

Each request uses the JSON-RPC 2.0 envelope `{"jsonrpc":"2.0","id":1,"method":"provider/oauth_start","params":{...}}`. The tables show the contents of `params` and `result` for each method. A `?` marks an omittable field. Optional string and object fields also accept `null`, and omitted booleans default to `false`.

</details>

<div class="docs-tabs" data-label="OAuth methods">

<div id="sidecar-login" data-tab="Sign-in">

| Method | Request params | Success result | OAuth failure |
| --- | --- | --- | --- |
| `provider/oauth_start` | `{ oauth_type: string, loopback?: boolean, redirect_uri?: string, client_id?: string, login_hint?: string }` | `{ flow_id: string, authorize_url: string, state: string, loopback?: boolean, manual_code_prompt?: string }` | JSON-RPC error |
| `provider/oauth_exchange` | `{ oauth_type: string, flow_id: string, code: string, state?: string }` | `{ credential: OAuthCredential, error?: null }` | `{ credential?: null, error: OAuthError }` |

</div>

<div id="sidecar-tokens" data-tab="Refresh & revoke">

| Method | Request params | Success result | OAuth failure |
| --- | --- | --- | --- |
| `provider/oauth_refresh` | `{ oauth_type: string, refresh_token: string, client_id?: string }` | `{ credential: OAuthCredential, error?: null }` | `{ credential?: null, error: OAuthError }` |
| `provider/oauth_revoke` | `{ oauth_type: string, refresh_token: string, client_id?: string }` | `{ ok: true, error?: null }` | `{ ok?: false, error?: OAuthError }` |

</div>

</div>

<details class="guide-detail">
<summary>Credential fields and expiration</summary>

`OAuthCredential` has the shape `{ oauth_type: string, client_id?: string, access_token: string, refresh_token: string, expires_at: string, account_id?: string, id_token?: string }`. Its `oauth_type` must match the registered flow, and `expires_at` must be an RFC 3339 timestamp.

</details>

<details class="guide-detail">
<summary>OAuth failure and JSON-RPC error responses</summary>

`OAuthError` has the shape `{ kind: "needs_login" | "entitlement" | "network" | "protocol" | "timeout", message?: string }`. Send it inside the `result` envelope for exchange, refresh, and revoke, for example `{"jsonrpc":"2.0","id":2,"result":{"error":{"kind":"needs_login","message":"Sign in again"}}}`. Any method can also return a JSON-RPC error with `{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"OAuth request failed"}}`. The JSON-RPC error object also accepts optional `data`.

</details>

<details class="guide-detail">
<summary>Loopback redirects and manual codes</summary>

The host supplies `redirect_uri` for loopback and passes the verified callback `state` to exchange for both loopback and manual login. Callback URLs must contain exactly one `code` and one `state` for a successful authorization. Treat `manual_code_prompt` as an optional hint. The host prompts for `code#state` or the full callback URL. Set `supports_revoke` when the bundle handles remote revocation. During registration, `default_base_url` must use HTTP or HTTPS, include a host, and omit userinfo.

</details>

## Defining Custom Tools & Call Effects

Declare effects in a bundle descriptor, a managed `tool.<name>` handler or a process plugin’s `initialize.tools` list. The example below is a process tool declaration. Its `/path` pointer identifies the argument that selects the file.

```json
{
  "name": "update_doc",
  "description": "Update one Markdown file in place.",
  "inputSchema": {
    "type": "object",
    "properties": { "path": { "type": "string" }, "body": { "type": "string" } },
    "required": ["path", "body"]
  },
  "effects": {
    "effect_class": "workspace_write",
    "read_set": ["/path"],
    "write_set": ["/path"],
    "exclusivity": "concurrent"
  }
}
```

- `effect_class` is one of `read_only`, `workspace_write`, `process_exec`, `network_external`, `session_control`, or `irreversible`.
- `read_set` and `write_set` are JSON Pointers into the tool's arguments after `tool.execute.before` rewrites. Declare the full resource set so Hya can run calls with disjoint targets together.

<details class="guide-detail">
<summary>How Hya orders reads, writes and shell calls</summary>

Hya orders dependencies among calls in the same assistant message. Concurrent process calls may overlap reads, writes and other process calls. Overlapping declared targets are ordered when either call writes. Declare `exclusivity: "concurrent"` to opt a process or network selector into this scheduling. Hya does not parse shell commands to infer dependencies. A process with no declared targets runs separately from direct local writers and whole-file overwrites. An overwrite can write back identical bytes, so a later difference may belong to the process. New-file `write` calls can overlap Bash. Built-in `edit` can also overlap Bash when no post-write normalizer is registered. A normalizer can restore the original bytes, so Hya orders normalized edits and processes with no declared targets separately.

</details>

<details class="guide-detail">
<summary>Exclusive effects, rejected calls and cross-session conflicts</summary>

An exclusive or unresolvable effect, `session_control`, `irreversible`, or a tool that ends the turn waits for all earlier calls in its batch. Later calls in the batch wait for it. This waiting is local to the session; a call from another session or workspace root waits only for a call whose declared targets overlap its own when either one writes. A call that cannot start (unknown tool, input rejected before the tool starts, a hook blocks it, or permission is refused) returns its error without waiting for other calls; it waits only for a free slot when its batch already runs as many calls at once as the configured [concurrency limits](../advanced/tuning.md#default-admission-pools-by-session-depth) allow.

</details>

## Calling Back into Hya (`host/capability`)

While handling `tool/call` or `api/request`, an installed bundle process receives a short-lived `host_capability` string. Before sending your final tool or API response, you can send `host/capability` requests back to Hya over `stdout` and read the matching reply from `stdin`.

Copy the incoming `host_capability` into `params.capability` and echo the incoming `call`. Include `session` when present. Use the token only for this call. This example requests session context without invoking another tool.

```json
{"jsonrpc":"2.0","id":"cap-1","method":"host/capability","params":{"capability":"<token>","call":"<call-id>","session":"<session-id>","method":"context.describe","params":{}}}
```

<div class="docs-tabs" data-label="Host capabilities">

<div id="sidecar-context" data-tab="Context">

| Capability `method` | Allowed in | What it does |
| --- | --- | --- |
| `context.describe` | Tool & API | Returns active session ID, parent session ID, and bound working directory. |
| `session.usage` | Tool & Session API | Returns token counts (`input`, `cache_read`, `cache_write`, `output`, `thinking`) for `session`, `tree`, or `root`. |

</div>

<div id="sidecar-workspace" data-tab="Workspace">

| Capability `method` | Allowed in | What it does |
| --- | --- | --- |
| `workspace.state` | Tool only | Returns an opaque session-scoped stamp from the [workspace driver](native-abi.md#workspace-revisions-and-restore) when bound. Otherwise it uses the local file revision, or `null` without a native watch. The first query starts local monitoring and takes an inventory. Only subsequent queries reconcile external changes. Compare stamps only within the same session. |
| `permission.assert` | Tool only | Evaluates `{ action, resource }` against the active session's permission rules. |

</div>

<div id="sidecar-nested" data-tab="Tools">

| Capability `method` | Allowed in | What it does |
| --- | --- | --- |
| `tools.list` | Tool only | Lists the tools visible in the calling agent's view (name, description, JSON Schema). |
| `tool.call` | Tool only | Invokes another tool (`{ name, input }`) on behalf of the agent, enforcing all user approval prompts and project boundaries. A nested tool failure includes the [tool failure object](../reference/cli.md#tool-failures) in JSON-RPC `error.data`. |

<details class="guide-detail">
<summary>Example nested read request</summary>

```json
{"jsonrpc":"2.0","id":"cap-1","method":"host/capability","params":{"capability":"<token>","call":"<call-id>","session":"<session-id>","method":"tool.call","params":{"name":"read","input":{"path":"README.md"}}}}
```

</details>

</div>

</div>

## Lifecycle Hooks Reference

Register only the hooks your plugin uses. Check the failure behavior before choosing a hook that can block a call.

<div class="docs-tabs" data-label="Lifecycle hooks by operation">

<div id="sidecar-tools" data-tab="Tools">

| Hook name | Mode & failure behavior | What it can do |
| --- | --- | --- |
| `tool.execute.before` | Guard (fail-closed) or observe | Rewrite tool arguments (`{ outcome: "continue", input }`), block execution (`{ outcome: "veto", reason }`), or issue a turn grant (`{ outcome: "grant", directory? }`). |
| `tool.execute.after` | Enrich (fail-open) or observe | Inspect or rewrite `{ status, output, time_ms }` via `{ outcome: "continue", result }` before the model sees it. The params include `running_jobs`, the ids of the session's running finite [background jobs](../reference/tools-and-bundles.md#background-jobs). Native hooks do not receive this field. |
| `tool.visibility` | Enrich (fail-open) | Filter tool visibility before a model round. |

</div>

<div id="sidecar-permissions" data-tab="Permissions">

| Hook name | Mode & failure behavior | What it can do |
| --- | --- | --- |
| `permission.ask` | Chain | Auto-answer permission prompts (`allow_once`, `allow_always`, `reject`, or `defer` to pass to the next handler / user). |
| `permission.approve` | Mode approver | Handle approvals when the user selects your bundle's custom `permission_modes:` mode. The mode replaces a `bypass` or `dont_ask` default, so requests for approval reach your handler. The session journal records an approval from this hook or `permission.ask` with the source `mode` or `rule`, not `user`. |

</div>

<div id="sidecar-chat" data-tab="Chat">

| Hook name | Mode & failure behavior | What it can do |
| --- | --- | --- |
| `chat.params` | Enrich (fail-open) | Patch `system`, `model`, `temperature`, `max_output_tokens`, `reasoning_effort`, `extra` headers, or scoped `messages`/`tools`. |
| `model.fallback` | Failover | Return `{ outcome: "retry", model: "provider/model" }` or `{ outcome: "give_up" }` on pre-stream provider errors. |
| `message.user.before` | Enrich (fail-open) | Rewrite incoming user prompt text before turn admission. |
| `command.execute.before` | Enrich (fail-open) | Rewrite slash-command text before admission (note: `!` direct-shell turns are claimed by native `hya/direct-shell`). |
| `experimental.text.complete` | Enrich (fail-open) | Observe or adjust completed assistant text blocks. |

</div>

<div id="sidecar-events" data-tab="Events">

| Hook name | Mode & failure behavior | What it can do |
| --- | --- | --- |
| `compaction.before` / `compaction.after` | Observe | Notified in a 1:1 pair before and after automatic 80% context reductions and manual `/compact` runs. |
| `session.start` / `session.end` / `event` | Observe | Track session lifecycle or receive streamed event envelopes. |
| `<bundle-id>:<point>` | First non-`null` wins | Implement a hook point declared by another bundle—such as `hya/loop:verifier`, `hya/loop:planner`, `hya/loop:should_stop`, or `hya/multi-agent:spawn` (see [Authoring Skills, Commands & Workflows](authoring-skills-and-workflows.md#customizing-goal--loop-evaluators)). |

</div>

</div>

### Filtering Tool Hooks with Matchers & Turn Grants

Hya checks the matcher before sending a request to the plugin. A cached turn grant still goes through the normal permission checks.

<div class="docs-tabs" data-label="Tool hook registration">

<div id="sidecar-observe" data-tab="Managed Bun">

Observe read-only `read` and `grep` calls without changing their arguments.

```js
// Managed Bun registration metadata next to the handler:
export default {
  id: "read-observer",
  server: async () => ({
    "tool.execute.before.registration": {
      mode: "observe",
      matcher: "read|grep && effect == read_only",
    },
    "tool.execute.before": async ({ tool, call }) => {
      console.error(`observed ${tool} (${call})`)
    },
  }),
}
```

</div>

<div id="sidecar-grants" data-tab="Process">

Return this registration in the `hooks` array of the `initialize` response.

```json
{"name":"tool.execute.before","mode":"intercept","matcher":"read","cache_grants":true}
```

A reply of `{"outcome":"grant","directory":"docs"}` lets Hya reuse the grant for later `read` calls under `docs/` in the same turn. Other directories still require a separate decision.

</div>

</div>

### Scoped `chat.params` Patches

By default, `chat.params` sends `scope: "params_only"` so system-prompt and sampling tweaks don't copy long transcripts over stdio. Request a wider scope only when needed:

| `scope` | Included fields in `request` | Frame cap |
| --- | --- | --- |
| `params_only` *(default)* | `model`, `system`, `temperature`, `max_output_tokens`, `reasoning_effort`, `extra` | 1 MiB |
| `last_message` | Above + `messages` containing only the final message | 1 MiB |
| `full_history` | Above + full `messages` array and `tools` schemas | 16 MiB |

Choose the smallest scope that contains the fields your handler needs. Hya rejects patches that set `top_p`.

<div class="docs-tabs" data-label="Chat parameter patches">

<div id="sidecar-managed-patch" data-tab="Managed Bun">

Set `"chat.params.scope": "last_message"` alongside the `chat.params` handler. Return changed fields directly from the handler.

```js
return { system: "Be concise.\n" + (request.system ?? "") }
```

</div>

<div id="sidecar-process-patch" data-tab="Process">

Send a `patch` in the JSON-RPC result. Omitted keys keep their values. Use `null` to clear optional scalars.

```json
{"outcome":"continue","patch":{"temperature":0.2}}
```

</div>

</div>

<details class="guide-detail">
<summary>Legacy request wrappers</summary>

For legacy replies that wrap fields in `request`, Hya ignores an old `"top_p": null` placeholder. A non-null `top_p` in `request` invalidates the entire reply.

</details>
