# Editor Integration (ACP)

Use Hya in Zed or another [Agent Client Protocol (ACP v1)](https://agentclientprotocol.com/protocol/v1/overview) client. Your editor, terminal, and WebUI share sessions, model credentials, and permission rules through the local Hya server.

| What you want to do | Where to start |
| --- | --- |
| Set up an editor | [Connect Zed](#connect-zed) or configure your client to launch `hya acp`. |
| Use an existing provider | [Sign in](#sign-in-from-your-editor) if the editor requests credentials. |
| Separate coding chats from temporary tasks | [Configure T3 Code or Paseo](#connecting-acp-orchestrators-paseo-t3-code). |
| Resolve a connection or tool problem | [Quick troubleshooting](#quick-troubleshooting) |

## Connect Zed

[Install Hya](../getting-started/installation.md) first. Open `~/.config/zed/settings.json` and merge one of these entries into `agent_servers`. Keep any other agents you already use.

<div class="docs-tabs" data-label="Zed starting model">

<div id="zed-default" data-tab="Default model">

Use the model configured in Hya. Zed starts the local server on demand through `hya acp`.

```json
{
  "agent_servers": {
    "hya": {
      "type": "custom",
      "command": "hya",
      "args": ["acp"]
    }
  }
}
```

</div>

<div id="zed-pinned" data-tab="Specific model">

Pass `--model` before `acp`. Replace the example with a model ID available from your provider. Use a separate name such as `hya-opus` to keep the default entry.

```json
{
  "agent_servers": {
    "hya-opus": {
      "type": "custom",
      "command": "hya",
      "args": ["--model", "anthropic/claude-opus-4-6", "acp"]
    }
  }
}
```

</div>

<div id="zed-offline" data-tab="Offline">

Use the built-in echo model to test the connection without provider credentials. It repeats your input and does not generate an AI response.

```json
{
  "agent_servers": {
    "hya-offline": {
      "type": "custom",
      "command": "hya",
      "args": ["--model", "hya/offline", "acp"]
    }
  }
}
```

</div>

</div>

**Check the connection.** Open a project in Zed, select the configured entry in the Agent panel, and send a short message. If the model menu is empty, follow [Connect a model](../getting-started/connect-a-model.md).

## Sign in from your editor

If you already connected a model in Hya, the editor uses the same credentials. For a new provider, choose the sign-in method your client supports.

<div class="docs-tabs" data-label="Provider sign-in">

<div id="editor-login" data-tab="In the editor">

Choose **Sign in to `<provider>`** when prompted. The editor opens a terminal for the provider's OAuth flow or a hidden API key prompt. Complete the prompt and return to the editor.

<details class="guide-detail">
<summary>How terminal sign-in works</summary>

The editor appends `--login <PROVIDER>` to its configured Hya command. Hya offers this option for configured providers that lack usable credentials. The sign-in process exits after login without starting an ACP server.

</details>

</div>

<div id="terminal-login" data-tab="Terminal">

If your editor does not offer terminal sign-in, replace `<PROVIDER>` with the provider ID and run the following in your terminal.

```sh
hya auth login <PROVIDER>
```

See [Models, Providers & Auth](models-and-auth.md) for account and provider settings.

</div>

</div>

**Signing out affects every connected client.** Hya keeps logout in the CLI. Use [`hya auth logout <PROVIDER>`](../reference/cli.md#hya-auth) to remove the provider's credentials.

## Connecting ACP orchestrators (Paseo, T3 Code)

Use `hya acp` for coding sessions. A second entry with `--temp` keeps generated titles, branch names, and commit messages out of your saved session list.

<div class="docs-tabs" data-label="ACP orchestrator">

<div id="t3-code" data-tab="T3 Code">

Open **Settings → Providers → Add provider → Local ACP command**. Add these two entries and select the second as your **Text generation model**.

| Purpose | Command | Arguments |
| --- | --- | --- |
| Coding threads | `hya` | `acp` |
| Text generation | `hya` | `acp`, `--temp` |

</div>

<div id="paseo" data-tab="Paseo">

Add this entry to your regular ACP providers for coding sessions.

```json
{
  "hya": {
    "extends": "acp",
    "command": ["hya", "acp"]
  }
}
```

Add this entry under `agents.metadataGeneration.providers` for temporary tasks.

```json
{
  "hya-temp": {
    "extends": "acp",
    "label": "hya (temp)",
    "command": ["hya", "acp", "--temp"]
  }
}
```

</div>

</div>

## What works inside the editor

| Task | In the editor |
| --- | --- |
| Resume work | Reopen a session from the current folder to replay messages, reasoning, tools, and todos. Use `hya -c` in the same folder to continue the latest session in a terminal. |
| Organize sessions | Rename or archive a session in clients that support it. Archiving hides the session from the default list and preserves its history. |
| Follow changes | Watch streamed replies, reasoning, tool calls, inline diffs, checklists, and context usage. |
| Change settings | Use the model, reasoning effort, and [permission mode](projects-and-permissions.md) menus exposed by your client. |
| Add context | Mention files, attach images, invoke [Skills and custom commands](skills-commands-and-mcp.md), or connect editor-provided stdio, HTTP, and SSE MCP servers. |

The built-in `/help`, `/model`, `/clear`, and `/sessions` commands work only in the TUI. ACP hides them from the slash menu and rejects them before sending a prompt to the model. Use the editor's model and session menus instead. Project and user commands with the same names still work.

### Approving tool calls in the editor

Hya handles file access and shell commands in the daemon and applies your [Project boundaries](projects-and-permissions.md). The daemon records `/undo` snapshots for structured edits such as `write` and `edit`. Files changed only by shell commands stay as they are after `/undo`. Permission prompts appear in your editor panel, and Hya groups calls that share a pattern into a single prompt.

| Editor choice | What it approves |
| --- | --- |
| **Allow for this step** | The current batch of matching tool calls |
| **Allow for this turn** | Matching calls for the rest of the current turn |
| **Allow for this session** | Matching calls for this session (revoke anytime in `/rules`) |
| **Always allow** | Saves a permanent rule in `permissions.toml` (when offered) |
| **Deny** | Rejects the tool call or group |

### Answering the agent's questions

Clients with form support can show several questions together, including free text and multiple selections. Other clients can present single-choice questions one at a time. Cancelling dismisses the whole request.

<details class="guide-detail">
<summary>Form fields and compatibility with older clients</summary>

When your ACP client advertises `elicitation.form` during initialization, Hya sends
one `elicitation/create` form per request, even when the agent asks several questions
at once. The form supports free text, single-choice and multi-select questions,
and a separate custom text field when the agent allows another answer. Hya trims
custom text before using it. Blank custom fields leave selected choices in place.

Form fields use zero-based keys such as `q0` and `q0_other`. Clients that
recognize the `_other` suffix can show the text input alongside the choices.
Hya also accepts the legacy `q0_custom` key in responses. For batches of
11 or more questions, Hya pads the indices to keep each question beside its
custom field. An 11-question batch starts with `q00` and `q00_other`.

Clients without form support receive one `session/request_permission` chooser per
single-choice question. The chooser offers the declared options and a Cancel
button. Cancel dismisses the whole request. If any question in a request needs
free text or multi-select, the tool reports that the client needs `elicitation.form`.
Use a form-capable client to answer those questions, such as Paseo with
`@getpaseo/plugin` 0.18.2 or later.

</details>

### How editor sessions behave

An unused chat disappears when you close it. Closing a session cleanly cancels the turn that editor started and stops its session-scoped stdio MCP servers. If the editor process exits unexpectedly, the daemon may keep working. See [Stopping a turn after reconnecting](#stopping-a-turn-after-reconnecting).

<details class="guide-detail">
<summary>What happens after a daemon restart or Hya update</summary>

After `hya update` or `hya server restart`, the running ACP process follows the daemon to its new port on the next request. It starts a daemon if necessary. Open sessions keep receiving updates, and the next prompt reattaches editor MCP servers. The ACP process keeps its original version until your editor relaunches it.

An interrupted prompt ends with `turn_interrupted`. The new daemon tries to restore the turn.

| Restored turn | What happens to your next prompt |
| --- | --- |
| Still running | Hya reconnects and shows output and pending approvals, including subagent approvals. Your new message is not submitted. |
| Already finished | The new prompt runs normally. |
| Unavailable | You receive `restore_unavailable`. The message was not submitted. Send another prompt to start new work. |

</details>

### Context compaction

Hya compacts long sessions automatically. Use `/compact` to [compact the conversation now](context-and-memory.md#manual-compact).

<details class="guide-detail">
<summary>Compaction notifications and replay</summary>

If the client advertises `session.compaction`, Hya sends
`compaction_update` notifications: `in_progress` when compaction starts,
`completed` with the saved summary when it folds context, `cancelled` if there
was nothing to fold or the turn was cancelled, and `failed` with an `error` if
compaction is interrupted by an error. Loading a saved session replays only
completed compactions. Hya sends no compaction updates to clients without this
capability.

</details>

### Context usage and estimated cost

Session costs include subagent usage at every depth. If only some calls have known prices, the total covers only those calls. Treat the amount as an estimate.

<details class="guide-detail">
<summary>How to interpret cost and per-turn token counts</summary>

Hya includes the cumulative session cost in ACP `usage_update.cost` as
`{ "amount": ..., "currency": "USD" }` when it has priced usage. The total
includes subagents at any depth. If only some calls have a known price, the
amount covers only those calls; ACP has no separate partial marker. If no calls
have a known price, Hya omits `cost`. These are estimates based on the prices
resolved when the usage was recorded, not a provider invoice. See
[model pricing configuration](../reference/configuration.md).

The `session/prompt` response can include `usage` (an unstable ACP field). It
reports counts for that turn, not the whole conversation: `inputTokens`,
`outputTokens`, `thoughtTokens`, `cachedReadTokens`, and `cachedWriteTokens`.
`outputTokens` counts all generated tokens and already includes `thoughtTokens`.
`totalTokens` is `inputTokens + cachedReadTokens + cachedWriteTokens + outputTokens`.
Unstable ACP interfaces may change upstream.

</details>

## Additional workspace roots

To work across repositories, add a folder to a [Project](projects-and-permissions.md) or pass `additionalDirectories` for one ACP session. Use absolute paths to existing, trusted directories without `..` components.

**On load or resume, send the original `cwd` and the full directory list again.** Omitting the list or sending `[]` clears the session roots.

<details class="guide-detail">
<summary>How ACP validates, lists, and forks workspace roots</summary>

Hya advertises `sessionCapabilities.additionalDirectories`. A rejected root on `session/new`, `session/load`, or `session/resume` returns `-32602` without creating or attaching a session. A changed `cwd` on load or resume returns the same error and leaves the session unchanged.

A fork copies only roots that still validate. Missing, symlink-replaced, or no longer trusted roots are dropped without failing the fork. `session/list` returns saved session roots in `additionalDirectories`. Project roots remain active separately.

</details>

## ACP capabilities for client authors

Hya advertises the following capabilities in `initialize`. Whether they appear as
controls in your editor depends on your ACP client.

<div class="docs-tabs" data-label="ACP capabilities">

<div id="session-capabilities" data-tab="Sessions">

| Capability | Methods and behavior |
| --- | --- |
| `sessionCapabilities.systemPrompt` | [Append system-level instructions](#adding-instructions-to-a-session) on `session/new`, `session/load`, or `session/resume`. Hya advertises `{}` with no `mode.override`. |
| `sessionCapabilities.title` | `session/set_title` takes `sessionId` and `title`, and returns the stored `title`. The change is shared with the TUI, appears in `session/list`, and is sent as a `session_info_update` in `session/update`. |
| `sessionCapabilities.archive` (unstable) | `session/archive` and `session/unarchive` take `sessionId` and toggle whether the session is archived. `session/list` reports each result's `archived` flag. Set `archived` to `"exclude"` (the default), `"include"` (both), or `"only"` (archived sessions only). |
| `sessionCapabilities.status` (unstable) | `session/status` takes `sessionId` and returns `status: "open"` if the session is attached in this `hya acp` process, or `status: "saved"` if the daemon knows it but it is not attached here. An unknown ID returns `-32002` with the `sessionId`. The lookup does not attach or modify the session. |
| `sessionCapabilities.options` (unstable) | `session/options` takes an absolute `cwd` and optional `sessionId` and returns `configOptions` without creating, loading, or changing a session. Omit `sessionId` to preview options for a new session. Hya advertises this capability only when the running daemon supports it; a daemon started by an older Hya answers `-32601` until you run `hya server restart`. |

<details class="guide-detail">
<summary>Subagent session restrictions</summary>

Subagent child sessions are not available over ACP. `session/list` leaves them
out, and `session/cancel` for a child session ID is ignored. These methods
return `-32602` for a child session ID and leave the session unchanged:
`session/load`, `session/resume`, `session/fork`, `session/prompt`,
`session/close`, `session/delete`, `session/set_mode`,
`session/set_config_option`, `session/set_title`, `session/archive`, and
`session/unarchive`.

</details>

</div>

<div id="auth-capabilities" data-tab="Authentication">

| Capability | Methods and behavior |
| --- | --- |
| `agentCapabilities.auth.status` | `auth/status` returns `state` and may include `accounts`, a display-only list of saved accounts with no keys or tokens. Hya checks again on `session/new` and after `auth_required` failures, sending `auth/status_update` if the reported status changes. |

Auth state is `authenticated` if a usable model has credentials, `not_required`
if usable models exist and none require credentials (for example, with
`hya --model hya/offline acp`), or `unauthenticated` if no models are usable.

| Client capability | Behavior |
| --- | --- |
| `auth.terminal` | `initialize` returns `authMethods` with one `terminal` method for each provider declared in `models.toml` that lacks a usable credential. Its `id` is `login:<provider>`, its `name` is `Sign in to <provider>`, and its `args` are `["--login", "<provider>"]`. Providers that need no credential are not listed, including the local runtimes `ollama` and `lmstudio`. Without this capability, `authMethods` is empty. |

Hya advertises no `agent` sign-in method, so `authenticate` returns `-32602` for
every `methodId`.

</div>

<div id="update-capabilities" data-tab="Updates">

| Client capability | Behavior |
| --- | --- |
| `plan` | The todo list is sent as `plan_update` with `plan.type` set to `"items"`. `plan.planId` is the session ID, so it stays the same for the whole session. Clearing the list sends `plan_removed` with that `planId`. Clients without this capability receive whole `plan` updates, with empty `entries` after the list is cleared. |

**Streaming and replay.** Each assistant text or thought block has a stable `messageId` across streaming and `session/load`. Append chunks with the same ID to that block and display new blocks in arrival order so progress reports stay beside the relevant tool calls. User input and its attachments share one `messageId`.

When two editors share a session, each receives the other editor's prompts,
replies, and tool calls through `session/update`. If `session/load` replays a
tool call as `in_progress`, the editor receives a `tool_call_update` with the
same `toolCallId` when the call finishes.

A pending `session/request_permission` or `elicitation/create` request can be
resolved outside the editor, for example when the question is answered in the
TUI or the turn stops. Hya then sends `$/cancel_request` with the `requestId`
of that request. Hya ignores a response that arrives afterwards, so the
recorded decision does not change.

</div>

</div>

<details class="guide-detail">
<summary>Set initial session options with configOptions</summary>

Clients can also set initial options in `session/new`, `session/load`,
`session/resume`, and `session/fork`. Use the IDs and values returned by
`session/options` to populate the `configOptions` request array. After it sets
up the session, Hya applies the entries in order, like
`session/set_config_option`, and then returns the resulting `configOptions`. A
malformed entry or a duplicate `configId` returns `-32602` and changes nothing.
For example, if these values are offered, a `session/new` request can send:

```json
{
  "cwd": "/workspace/project",
  "mcpServers": [],
  "configOptions": [
    { "configId": "mode", "type": "select", "value": "plan" },
    { "configId": "model", "type": "select", "value": "hya/offline" }
  ]
}
```

</details>

### Adding instructions to a session

ACP clients can pass `systemPrompt` to `session/new`, `session/load`, or
`session/resume`. Hya supports only `append`. Use this object as the value of `systemPrompt`.

```json
{
  "mode": "append",
  "content": [{ "type": "text", "text": "Explain the tests you run." }]
}
```

<details class="guide-detail">
<summary>Instruction order, inheritance, and validation</summary>

Hya joins the text blocks with blank lines and puts the result in its own
system-level block after the kernel tool rules and the agent's configured
prompt, before the recorded environment and `AGENTS.md` context. `override`
is not supported; the kernel rules and agent prompt remain in place.

Loading or resuming without `systemPrompt` keeps the saved instructions.
Supplying different text replaces that block on the next turn, without changing
the other blocks. `session/fork` copies the saved instructions unless the
client supplies a replacement for the fork. Subagents do not inherit them.
The TUI's `/status` shows the instructions' byte length and a preview of
their first line, but does not edit them.

Requests with empty content, non-text blocks, an unsupported mode, or joined
text over 64 KiB (UTF-8, including separators) fail with `-32602` without
creating, loading, or resuming a session.

</details>

### Seeing progress while a prompt waits

If the editor exits during a tool call, reopen with `session/load` and send your next prompt once. Hya shows **Waiting for the previous turn to finish** and starts the prompt if the session becomes available within the [retry window](#busy-session-admission).

<details class="guide-detail">
<summary>Progress events while the previous turn finishes</summary>

If the editor exits during a tool call, the daemon can keep working. Reopen
with `session/load` and send your next `session/prompt` once. If it has to
wait, Hya sends **Waiting for the previous turn to finish** once through
`session/update`. Clients that advertise `session.notices` get an informational
`notice`. Other clients get an `agent_thought_chunk` so the status stays
separate from the answer.

While you wait, `tool_call_update` reports status changes under the
`toolCallId` from the replay. A `tool_call` first seen during the wait is
labelled **Previous turn tool**. These updates omit tool inputs and results.
Hya keeps the earlier reply, reasoning, permission requests and questions
out of your new prompt. If the session becomes available within the
[10-second retry window](#busy-session-admission), the prompt starts automatically.

</details>

### Busy session admission

After `session/load` or a service wake-up, the daemon may still be running a
turn in the same session. ACP retries `session/prompt` for up to 10 seconds.
If the session becomes free, the prompt starts normally. If the running turn
needs a permission or an answer, ACP returns `-32010` right away. Resolve the
request in the original client or the Hya TUI, then retry your prompt.

<details class="guide-detail">
<summary>Timeout fields and retry behavior</summary>

If the session stays busy, ACP returns `-32010` with `data.timeoutMs` set to
`10000` and `data.turnId` when the daemon confirms the running turn. Wait for
that turn to finish, then resend your prompt. Neither the timeout nor
`session/cancel` while waiting stops the other turn. The deadline limits
retries. ACP still handles the response to a request already sent to the
daemon, so a newly accepted turn remains under the editor's control.

</details>

### Stopping a turn after reconnecting

If your editor exits abruptly during a long tool call, reopen the session with
`session/load` and check the replayed work. If a new message is waiting for
that turn, **Stop** (`session/cancel`) cancels only your wait. The prompt
returns `stopReason: "cancelled"`. Hya has not submitted your message and
will not resend it automatically.

**Check before stopping the earlier turn.** Another client may still be using it. If Hya offers a stop command, send that exact command as a separate text-only prompt in the same session. Resend your original message after the command replies.

<details class="guide-detail">
<summary>How the stop command targets a specific turn</summary>

Before returning, Hya sends a `notice` to clients that support notices, or an
`agent_message_chunk` otherwise. When the daemon confirms a running turn from
the transcript, the update includes its ID and a command. Another client may
still be using that turn. If you want to stop it, send the exact command as a
new text-only `session/prompt` in the same editor session, for example
`/hya-stop-turn U1`. This requests the same cancellation as Stop in the
original editor, including the finite jobs and subagent work the turn awaits.
Resend your message to continue after the command replies.

The command accepts only the latest ID offered in this open session, once.
Missing, mismatched or reused IDs return `-32602`. If the turn ends before
the command arrives, the daemon leaves any later turn alone. The command
itself never starts a model turn. If Hya cannot verify a target, for example
after `session/resume` without replay, reload the transcript with `session/load`
and check the session again.

</details>

### Provider errors and retries

Provider errors return `-32011` with `data.code` set to `provider_error`. Hya retries transient failures for up to about six minutes. Cancel the prompt to stop retrying.

<details class="guide-detail">
<summary>Retry notifications and provider error messages</summary>

The error message includes the provider’s explanation, such as insufficient credits. A refused connection or a 5xx response can trigger a retry. If your client advertises
`sessionCapabilities.notices`, each retry sends a `notice` session update with
severity `warning`, a title such as `Model request failed; retrying in 10s
(attempt 2 of 8)`, and the provider error as its description. Cancel the prompt
to stop retrying.

</details>

<details class="guide-detail">
<summary>How refusals differ from provider errors</summary>

If the model refuses to answer, `session/prompt` succeeds with
`stopReason: "refusal"` rather than a JSON-RPC error. For built-in
OpenAI-compatible Chat Completions, Hya maps `finish_reason: "content_filter"`
to a refusal and streams any `delta.refusal` text as assistant reply text.
The TUI shows `Ready · the model refused to answer` and marks the reply with
a refusal notice.

As ACP defines `refusal`, the refused prompt and everything after it in that
turn are not part of the next prompt: Hya leaves the turn out of later model
requests. An editor may remove that turn from its thread to match, as Zed
does. The turn stays in Hya's own transcript; see
[Refused replies leave model context](context-and-memory.md#refused-replies-leave-model-context).

</details>

### Background work and the end of a prompt

An editor prompt stays open while finite [background jobs](../reference/tools-and-bundles.md#background-jobs) and subagents finish and report back. Jobs marked `service: true` do not block completion. During this time the session remains busy.

<details class="guide-detail">
<summary>When ACP returns end_turn and what cancellation stops</summary>

- The editor receives the wake-up turns' replies, tool calls, and permission
  requests as ordinary `session/update` notifications of the same prompt.
- `session/prompt` returns `end_turn` only after the last of those turns. Its
  `stopReason` comes from that turn, and `usage` includes it.
- Jobs started with `service: true` are not waited for.
- While the prompt is open, the session is busy, so another client cannot start
  a turn in it.
- Jobs end the prompt as soon as their notice has been delivered. Subagents
  end it as soon as the multi-agent supervisor reports that it owes the lead
  no wake-up turn: no member runs or owes a turn, no mail or report is on its
  way, and the team's synthesis turn has run. A slow step between a child's
  end and the lead's wake-up, such as writing the child's handoff, still
  belongs to the prompt. Older jobs and idle subagents from earlier prompts
  add no wait.
- Once this editor's prompt has started, `session/cancel` ends it with
  `cancelled`, even if only background work remains. It stops the session's
  finite jobs, which then send no completion notice, stops subagent turns, and
  cancels session service work such as title generation.
- As in the TUI, the next prompt resumes the subagent work a cancel stopped.
  That prompt then stays open until this work has finished and been reported.

</details>

<details class="guide-detail">
<summary>Compatibility with older daemons and multi-agent bundles</summary>

With `hya/multi-agent` older than 0.2.6, which does not report this, the
  prompt stays open for about half a second after the last turn or message in
  the session's subagent tree when it created or ran subagents. A wake-up
  turn that starts later than that is not part of the prompt.

With a daemon that predates background completion reporting, the
prompt ends with the model's reply, as before, and the later report is only
visible in the TUI. Run `hya server restart` to upgrade the daemon.

</details>

## Quick troubleshooting

<div class="docs-tabs" data-label="Troubleshooting">

<div id="editor-startup" data-tab="Startup">

| Symptom | Fix |
| --- | --- |
| **`hya: command not found` on launch** | Desktop GUI apps sometimes miss `~/.local/bin` in `PATH`. Run `which hya` in a terminal and put the full path (e.g. `"/absolute/path/to/hya"`) in `"command"`. |
| **Empty model dropdown or `auth_required`** | Follow [Connect a model](../getting-started/connect-a-model.md) to set up and test a provider via `hya provider add`, `hya auth login`, or `/key` in `hya` ([Models, Providers & Auth](models-and-auth.md))—or test offline with `"args": ["--model", "hya/offline", "acp"]`. |
| **Strange errors right after `hya update`** | Run `hya server restart` once so any already-running background daemon upgrades to match your new `hya` binary. |

</div>

<div id="editor-files" data-tab="Files">

| Symptom | Fix |
| --- | --- |
| **Edits in an open tab aren't seen by Hya** | Save the buffer first (`Cmd+S` / `Ctrl+S`)—Hya reads files on disk through its daemon rather than unsaved editor memory. |
| **Need access to a sibling repository** | Add the second folder as a root on your Project via `/project` in `hya` (or `additional_directories` in `permissions.toml`). |

</div>

<div id="editor-mcp" data-tab="MCP">

| Symptom | Fix |
| --- | --- |
| **A new chat fails with ``MCP server `<name>` failed during <phase>``** | One of the MCP servers your editor passes could not start, so Hya refuses to open the session (JSON-RPC error `-32012`). The message names the server and the step that failed: `initialize` or `tools/list`. Start the server by hand, or remove it from the editor's MCP settings. Malformed MCP settings, such as a relative stdio command, still fail with `-32602 Invalid params`. |
| **A chat opens, but one MCP server's tools are missing** | The server asked for a sign-in (HTTP `401` or `403`) or was rate limited, or it is an SSE server that could not be connected. Hya opened the session without it and wrote the reason only to the daemon log (`hya server logs`). Fix the sign-in or start the server, then open a new chat. |

</div>

</div>

For background server logs, custom ports, and environment variables, see [Background Server & Remote Relay](../advanced/daemon-and-relay.md) and [Troubleshooting, Paths & Environment](../reference/troubleshooting.md).
