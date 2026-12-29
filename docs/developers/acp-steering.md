# ACP Session Steering

Send a correction to an active Hya prompt with `_session/steering`. The prompt keeps running and continues to own its output, usage and final response.

[Client sequence](#minimal-client-sequence) · [Request examples](#request-and-response) · [Failure reasons](#acp-failed) · [Stop behavior](#acp-stop)

`hya acp` implements the pre-standard [Codex ACP steering convention](https://github.com/agentclientprotocol/codex-acp/blob/main/docs/steering.md) with Hya-specific `_meta.hya` fields. See [Editor Integration](../guide/editor-integration.md) for setup.

## Capability negotiation

Check `_meta.steering.supported` in the `initialize` result. Show the steering action only when the value is `true`. This fragment shows the advertised capability.

```json
{"_meta":{"steering":{"supported":true}}}
```

The bound daemon must advertise `steering` in `GET /v2/health` (`hya.v2.GetHealthResponse.capabilities`). An absent flag means the client should keep the draft and use the normal prompt flow.

<details class="guide-detail">
<summary>Daemon upgrades and unavailable connections</summary>

An older or unreachable daemon can cause the adapter to omit the field. Hya checks the bound daemon at initialization and on every steering request. After a daemon upgrade, the method can work on the existing connection. Reconnect to receive a fresh `initialize` result.

If a client calls `_session/steering` when the bound daemon does not support
it, the request fails with JSON-RPC `-32601` (method not found). The adapter
does not consume the input, does not cancel the active prompt, and does not
start a turn.

</details>

## Request and response

Send one JSON object per line over stdio. Copy the request into your client and compare the reply with the expected response. Replace `S` with an open root session ID and use a fresh JSON-RPC `id` for each request.

<div class="docs-tabs" data-label="Choose a steering policy">

<div id="acp-target" data-tab="Target a turn">

Use the public turn ID when a correction applies only to a specific prompt. Here `U1` is active and accepts message `U2`.

**Request**

```json
{"jsonrpc":"2.0","id":23,"method":"_session/steering","params":{"sessionId":"S","prompt":[{"type":"text","text":"Check the connection pool first"}],"_meta":{"steering":{"idleBehavior":"promptRequired"},"hya":{"expectedTurnId":"U1","clientMessageId":"C2"}}}}
```

**Expected response**

```json
{"jsonrpc":"2.0","id":23,"result":{"outcome":"injected","_meta":{"hya":{"turnId":"U1","messageId":"U2"}}}}
```

If `U1` has ended or another turn is active, a fresh request returns `failed` with `turnMismatch`. An explicit target takes precedence over `idleBehavior`.

</div>

<div id="acp-hold" data-tab="Keep draft">

Omit `expectedTurnId` and set `idleBehavior` to `promptRequired`. An active prompt can still accept the correction. In this idle session the client retains the draft.

**Request**

```json
{"jsonrpc":"2.0","id":24,"method":"_session/steering","params":{"sessionId":"S","prompt":[{"type":"text","text":"Check the connection pool first"}],"_meta":{"steering":{"idleBehavior":"promptRequired"},"hya":{"clientMessageId":"C3"}}}}
```

**Expected response**

```json
{"jsonrpc":"2.0","id":24,"result":{"outcome":"promptRequired","reason":"noRunningTurn"}}
```

Wait for any outstanding prompt to finish before offering to send the text as a normal `session/prompt`.

</div>

<div id="acp-new" data-tab="Allow new turn">

Omit both the target and the idle policy when a new prompt is acceptable. Here the session is idle and the adapter admits the message as a new turn.

**Request**

```json
{"jsonrpc":"2.0","id":25,"method":"_session/steering","params":{"sessionId":"S","prompt":[{"type":"text","text":"Check the connection pool first"}],"_meta":{"hya":{"clientMessageId":"C4"}}}}
```

**Expected response**

```json
{"jsonrpc":"2.0","id":25,"result":{"outcome":"startedNewTurn"}}
```

The new turn reports output through `session/update`. Do not submit the same message again.

</div>

</div>

Match responses to requests by JSON-RPC `id`, even if replies arrive out of order. Use `clientMessageId` to identify the logical input across retries.

| Field | How to use it |
| --- | --- |
| `sessionId` | Required. Use an open root ACP session. Child sessions are rejected. |
| `prompt` | Required. Supply the same content blocks as `session/prompt`. |
| `_meta.steering.idleBehavior` | Optional. The only accepted policy is `"promptRequired"`. |
| `_meta.hya.expectedTurnId` | Optional. Use the admitted user message ID of the target turn, such as `U1`. |
| `_meta.hya.clientMessageId` | Optional. Reuse the key only for the same input and target. |

`_meta` may be omitted, `null` or an object. Hya treats empty strings for `expectedTurnId` and `clientMessageId` as absent.

<details class="guide-detail">
<summary>Content blocks, images and validation</summary>

`prompt` (required): the same content blocks as `session/prompt`: text, resource links, embedded text/image resources, and images. Image blocks use the ordinary attachment conversion; invalid base64, unsupported content kinds, and malformed prompts return `-32602` before anything is written. Attachment size, MIME, and model image-capability checks are performed by the daemon exactly as for a normal prompt (`invalid_argument` maps to `-32602`).

</details>

<details class="guide-detail">
<summary>Commands, shell-like text and images</summary>

Commands, including manual compaction (`/compact`), are not executed as ordinary user steering; they return `failed` with `reason: "notSteerable"`, whatever the request's `expectedTurnId` and whatever the session runs, also when no turn is running or Stop is in progress. `hya acp` has no direct shell turns: text that starts with `!` is ordinary input. Text that starts with a command name is a command, including the TUI-only `/help`, `/model`, `/clear`, and `/sessions`, which `session/prompt` rejects with `-32602`. Text sent with an image is never a command: it is steered or starts a turn as ordinary input, and `session/prompt` runs it as a prompt. A request whose `clientMessageId` the session already recorded is answered by that record instead, whatever its text: the same content returns the original receipt and other content, such as a command, returns `-32602`.

</details>

<details class="guide-detail">
<summary>How the daemon handles repeated message IDs</summary>

- `_meta.hya.clientMessageId`: optional idempotency key, recorded by the   daemon with the input, also when the adapter starts a new turn with it.   Repeating the same key returns the original receipt (`injected` with the   same IDs, or `startedNewTurn`), even after that turn has ended, and   delivers nothing again. Reusing it with different content or another   `expectedTurnId` returns `-32602`.

</details>

## Outcomes

Check for a JSON-RPC `error` first. Otherwise, read `result.outcome`. A steering response acknowledges the input. It does not signal that the model has finished.

<div class="docs-tabs" data-label="Handle a steering response">

<div id="acp-outcomes" data-tab="Outcomes">

| Outcome | Client action |
| --- | --- |
| `injected` | Keep listening to the original prompt. `_meta.hya.turnId` and `_meta.hya.messageId` identify the turn and accepted input. |
| `startedNewTurn` | Follow the new turn through ordinary updates. Its completion, usage and any failure belong to that turn. |
| `promptRequired` | The reason is `noRunningTurn`. Nothing was consumed. Keep the draft, handle pending questions or permissions and wait for any original prompt to finish. |
| `failed` | Keep the input and check the [failure reason](#acp-failed) before deciding what to do. |

</div>

<div id="acp-failed" data-tab="Failed">

**Do not retry automatically.** A failed steer never redirects the correction into a different turn.

| `reason` | What happened |
| --- | --- |
| `turnMismatch` | The specified turn expired or differs from the active turn. |
| `notSteerable` | The target cannot accept steering, or the input is a command. |
| `stopped` | Stop is in progress. |
| `sessionBusy` | The session is busy, being deleted or shutting down. No parallel turn starts. |
| `backendError` | The adapter cannot determine whether the daemon recorded the input or started a turn. |

Only `backendError` leaves delivery uncertain. If the original request included a `clientMessageId` and the user retries, preserve the key, content and target so an existing receipt can be replayed.

</div>

<div id="acp-errors" data-tab="RPC errors">

| Code | Client action |
| --- | --- |
| `-32601` | Steering is unavailable. Check capability negotiation. |
| `-32602` | Check the request shape, idle policy, attachments and any reused message key. |
| `-32002` | The session is unknown. Confirm it is open before sending more input. |
| `-32011` | The adapter could not reattach editor MCP servers before starting a new turn. No turn started. |

<details class="guide-detail">
<summary>Session changes while a request is pending</summary>

`-32002` unknown session. A steer that would start a new turn after `session/close`, `session/delete`, `session/archive`, or a `session/load` or `session/resume` of the same session answered gets this error instead, and no turn starts. A steer the daemon already holds keeps its answer.

</details>

</div>

</div>

## Idle, targeting, and ordering

The adapter captures the active prompt when the request arrives. A request waiting in the queue cannot move into a later prompt. Steering never answers pending permission requests or questions on the user’s behalf.

<div class="docs-tabs" data-label="Ordering and cancellation">

<div id="acp-targeting" data-tab="Targeting">

A recorded key replays its receipt before command handling or target checks. For fresh, ordinary input, the daemon checks the target before deciding whether the turn can be redirected.

<details class="guide-detail">
<summary>Idle admission and explicit targets</summary>

**Idle behavior:** with no running turn and no `expectedTurnId`, `idleBehavior: "promptRequired"` returns `promptRequired` / `noRunningTurn` and leaves the input with the client; an explicit target is answered first, so with `expectedTurnId` the result is `failed` / `turnMismatch`, opted in or not. Without that opt-in, the adapter starts a new turn once through ordinary admission and returns `startedNewTurn`; it never starts a parallel turn in a busy session. `_meta` is optional; an unknown `idleBehavior` is `-32602`. Steering does not use `session/cancel` as an input and never answers pending permission or question prompts on the user's behalf.

</details>

<details class="guide-detail">
<summary>Target binding, admission and validation order</summary>

**Target binding:** the request captures the active prompt identity when it arrives, not after waiting in the per-session FIFO or probing the daemon, so it cannot drift into a prompt that starts later. The target is that prompt's public turn ID; if the prompt is still being admitted, the request waits for its binding. If `expectedTurnId` is supplied and differs, the result is `failed` / `turnMismatch` and nothing is written. The target is compared before steerability: `failed` / `notSteerable` answers only a request that omits `expectedTurnId` or names the active turn, when that turn cannot be redirected. Command text is the exception: the command rule answers it `failed` / `notSteerable` before the target is compared. An explicit `expectedTurnId` that no longer matches an active turn is also `failed` / `turnMismatch` and never falls back to a new turn. Without a local active prompt but with an explicit `expectedTurnId`, the target is passed to the daemon, which still validates it atomically. A `clientMessageId` that the session already recorded targets the turn it was recorded in, before any of these rules apply, and before the command rule. Only answers that do not depend on the session's prompt or on the kind of text come first: invalid params, an unknown session, a daemon without steering, and a failure to reach the daemon or to look the key up.

</details>

</div>

<div id="acp-queue" data-tab="Queue">

**FIFO:** steering requests for one session are processed in arrival order. Requests for different sessions are independent and proceed concurrently. Waiting requests do not block the ACP message loop, `session/cancel`, or other session traffic.

A prompt waiting for background work can queue input until it resumes. Later corrections wait behind it.

<details class="guide-detail">
<summary>Settling prompts, refusals and connection closure</summary>

**Settling prompt:** after the prompt's own model run ends and before its response, for example while a background-job wake-up turn holds the session, the daemon queues the steer and answers when the prompt resumes and applies it. The adapter sets no timeout on that wait, so the response comes when the input is applied (`injected`) or withdrawn, for example by Stop, and `failed` never reports a queued input that is applied later. Later steers wait behind it. When the editor closes the connection, `hya acp` exits without waiting for that answer. A prompt whose run ended with a refusal or an error takes no more input: the steer returns `failed` / `turnMismatch` with an explicit target, else `promptRequired` when opted in, else `failed` / `sessionBusy`.

</details>

</div>

<div id="acp-stop" data-tab="Stop">

Use `session/cancel` to stop the turn. It bypasses the steering queue. An already injected message remains recorded, even if the model never reads it. A queued correction is withdrawn.

| Request during Stop | Result |
| --- | --- |
| Explicit target | `failed` / `turnMismatch` |
| No target and `promptRequired` policy | `promptRequired` / `noRunningTurn` |
| Neither option | `failed` / `stopped` |

Cancelling an individual steering RPC before dispatch withdraws that input. Cancelling the RPC after acceptance leaves the recorded message and the active turn intact.

</div>

</div>

## Events and ACP message boundaries

A steer is recorded as a normal user message inside the original turn:

`U1 (initial user) → A1 (assistant, including tool calls) → U2 (steered user) → A2 (assistant)`

Keep `U2` and `A2` under the original prompt `U1`. Attach streamed chunks and tool updates to the correct assistant segment. Both segments contribute to the same usage totals and produce one terminal prompt response.

<div class="docs-tabs" data-label="Durable steering records">

<div id="acp-applied" data-tab="Applied">

For `injected`, the daemon appends an `hya.steer` extension event immediately before the user’s `messageStarted` in the same batch.

<details class="guide-detail">
<summary>Example applied event and projection fields</summary>

```json
{
  "session": "S",
  "bundle": "hya.steer",
  "kind": "applied",
  "payload": {
    "turnId": "U1",
    "messageId": "U2",
    "assistantId": "A2",
    "clientMessageId": "C2",
    "digest": "…"
  }
}
```

`Projection.extensions["hya.steer"]` defaults to an array of
`{"kind": ..., "payload": ...}` entries and includes the `applied` record.
`assistantId` is the assistant segment opened in the same batch; it is `null`
when the steer resumed a settling prompt, whose next segment starts in a later
batch. `clientMessageId` is `null` when the client supplied none.

</details>

</div>

<div id="acp-opened" data-tab="Opened">

For `startedNewTurn` with a message key, the new prompt is the first message of its own turn. The daemon records `opened` immediately before that message’s `messageStarted`.

```json
{
  "session": "S",
  "bundle": "hya.steer",
  "kind": "opened",
  "payload": {
    "turnId": "N1",
    "clientMessageId": "C4",
    "digest": "…"
  }
}
```

</div>

</div>

## Minimal client sequence

1. Send `initialize` and check `_meta.steering.supported === true`.
2. Open a session with `session/new`, `session/load`, or `session/resume`.
3. Send the normal `session/prompt` and keep its request ID open. Optionally
   record the active target if you know its public turn ID.
4. While that prompt is unresolved, send `_session/steering` with the
   correction. Omit `expectedTurnId` to bind to the adapter's active prompt,
   or pass the recorded turn ID to detect stale targets.
5. On `injected`, keep listening to ordinary `session/update` notifications;
   do not resend the message and do not wait for a second prompt response.
6. On `failed` (for example `reason: "turnMismatch"` or `"notSteerable"`), do
   not automatically retry into a different turn. On `promptRequired`, wait
   for the original prompt to finish and send a normal `session/prompt` if the
   input should still be delivered. On `startedNewTurn`, treat the turn's
   output as ordinary session updates.
7. Use `session/cancel` to stop the turn.

<details class="guide-detail">
<summary>Checks for an editor integration</summary>

Run `hya acp` over stdio with a scripted model. Check that the client pairs replies by ID, preserves drafts after `promptRequired`, and never delivers a keyed correction twice. Test a stale target, an invalid attachment and Stop while a correction is queued. For an injected message, verify that both assistant segments stay under the same prompt and only one terminal response arrives.

</details>
