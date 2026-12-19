# ACP Session Steering

`hya acp` implements the pre-standard `_session/steering` ACP extension for
delivering a user message into the active prompt turn without cancelling it.
It follows the [Codex ACP steering
convention](https://github.com/agentclientprotocol/codex-acp/blob/main/docs/steering.md)
with Hya-specific `_meta.hya` fields. This page is the exact contract for
clients; T3 Code or any other editor is not required to use it.

## Capability negotiation

`initialize` advertises steering only when the **currently bound Hya daemon**
advertises the `steering` capability on `GET /v2/health`
(`hya.v2.GetHealthResponse.capabilities`):

```json
{"_meta":{"steering":{"supported":true}}}
```

When the daemon is older, unreachable, or does not advertise `steering`, the
field is omitted from the `initialize` result and the method is unavailable.
`hya acp` probes the daemon rather than reading the local CLI version, at
`initialize` and again on every `_session/steering` request. After a daemon
upgrade the method works on the open connection; the `initialize` result is
not sent again, so a client that gates on it needs a new ACP connection.

If a client calls `_session/steering` when the bound daemon does not support
it, the request fails with JSON-RPC `-32601` (method not found). The adapter
does not consume the input, does not cancel the active prompt, and does not
start a turn.

## Request and response

The request uses the ordinary ACP content blocks for `prompt`, plus optional
`_meta` (which may be absent or `null`):

```jsonl
{"jsonrpc":"2.0","id":23,"method":"_session/steering","params":{"sessionId":"S","prompt":[{"type":"text","text":"Check the connection pool first"}],"_meta":{"steering":{"idleBehavior":"promptRequired"},"hya":{"expectedTurnId":"U1","clientMessageId":"C2"}}}}
{"jsonrpc":"2.0","id":23,"result":{"outcome":"injected","_meta":{"hya":{"turnId":"U1","messageId":"U2"}}}}
```

Fields:

- `sessionId` (required): an open root ACP session. Subagent child sessions are
  rejected like other ACP methods.
- `prompt` (required): the same content blocks as `session/prompt`: text,
  resource links, embedded text/image resources, and images. Image blocks use
  the ordinary attachment conversion; invalid base64, unsupported content
  kinds, and malformed prompts return `-32602` before anything is written.
  Attachment size, MIME, and model image-capability checks are performed by the
  daemon exactly as for a normal prompt (`invalid_argument` maps to `-32602`).
- `_meta` (optional): omitted, `null`, or an object.
  - `_meta.steering.idleBehavior`: optional. The only accepted value is
    `"promptRequired"`. Any other value returns `-32602`.
  - `_meta.hya.expectedTurnId`: optional public target turn ID (the `turnId`
    returned by Hya, for example `U1`, which is the admitted user message ID).
  - `_meta.hya.clientMessageId`: optional idempotency key, recorded by the
    daemon with the input, also when the adapter starts a new turn with it.
    Repeating the same key returns the original receipt (`injected` with the
    same IDs, or `startedNewTurn`), even after that turn has ended, and
    delivers nothing again. Reusing it with different content or another
    `expectedTurnId` returns `-32602`.

Responses are correlated by JSON-RPC request `id`; clients must tolerate
responses arriving out of order. Commands, including manual compaction
(`/compact`), are not executed as ordinary user steering; they return `failed`
with `reason: "notSteerable"`, whatever the request's `expectedTurnId` and
whatever the session runs, also when no turn is running or Stop is in
progress. `hya acp` has no direct shell turns: text that starts with `!` is
ordinary input. Text that starts
with a command name is a command, including the TUI-only `/help`, `/model`,
`/clear`, and `/sessions`, which `session/prompt` rejects with `-32602`. Text
sent with an image is never a command: it is steered or starts a turn as
ordinary input, and `session/prompt` runs it as a prompt. A request whose
`clientMessageId` the session already recorded is answered by that record
instead, whatever its text: the same content returns the original receipt and
other content, such as a command, returns `-32602`.

## Outcomes

| `outcome` | Meaning | Side effects |
|---|---|---|
| `injected` | The input joined the active turn. `_meta.hya.turnId` and `_meta.hya.messageId` identify the target turn and the accepted user message. | The message is recorded in that turn and can be replayed. The original prompt continues to own output, usage, and its single terminal response. |
| `startedNewTurn` | No turn was running, no idle policy or target constraint applied, and the adapter admitted exactly one new turn with the steer content through normal admission. | The turn's output follows ordinary session updates; its completion, usage, and failure belong to that turn, not to this response. When the session is busy or another turn is running, no turn is started and the answer is `failed` / `sessionBusy` instead. |
| `promptRequired` | Returned with `reason: "noRunningTurn"` when the client opted into `idleBehavior: "promptRequired"`, sent no `expectedTurnId`, and the adapter has no active prompt that takes the input: none is running, or it takes no more input (see Settling prompt and Stop below). An active prompt that cannot be redirected answers `failed` / `notSteerable` instead. | Nothing is consumed or started. The client keeps the input, responds to any pending permission or question itself, waits for the original `session/prompt` response, and then sends a normal `session/prompt`. |
| `failed` | The steer could not be applied: the explicit target expired or mismatched (`reason: "turnMismatch"`), the active turn cannot be redirected (`reason: "notSteerable"`), Stop is in progress (`reason: "stopped"`), the session is still busy, is being deleted, or the daemon is shutting down (`reason: "sessionBusy"`), or the backend failed unexpectedly (`reason: "backendError"`). | No other turn is injected. The client must not retry automatically: every reason but `backendError` says the input does not fit the session's current state, and nothing was recorded. After `backendError` it is unknown whether the input was recorded or started a turn; a retry with the same `clientMessageId` cannot deliver it twice, because a recorded key replays its receipt. |

Errors that are protocol-defined use JSON-RPC errors instead of an outcome:

- `-32602` invalid params: bad JSON shape, unknown `idleBehavior`, invalid
  content block or attachment, or daemon `invalid_argument` such as an image
  rejected by the active model.
- `-32002` unknown session. A steer that would start a new turn after
  `session/close`, `session/delete`, `session/archive`, or a `session/load` or
  `session/resume` of the same session answered gets this error instead, and
  no turn starts. A steer the daemon already holds keeps its answer.
- `-32601` steering is not supported by the bound daemon.
- `-32011` before `startedNewTurn`: the session's editor MCP servers could not
  be reattached to the current daemon, as for `session/prompt`. Nothing is
  started.

## Idle, targeting, and ordering

- **Idle behavior:** with no running turn and no `expectedTurnId`,
  `idleBehavior: "promptRequired"` returns `promptRequired` / `noRunningTurn`
  and leaves the input with the client; an explicit target is answered first,
  so with `expectedTurnId` the result is `failed` / `turnMismatch`, opted in or
  not. Without that opt-in, the adapter starts a new turn once through
  ordinary admission and returns `startedNewTurn`; it never starts a parallel
  turn in a busy session. `_meta` is optional; an unknown `idleBehavior` is
  `-32602`. Steering does not use `session/cancel` as an input and never
  answers pending permission or question prompts on the user's behalf.
- **Target binding:** the request captures the active prompt identity when it
  arrives, not after waiting in the per-session FIFO or probing the daemon, so
  it cannot drift into a prompt that starts later. The target is that prompt's
  public turn ID; if the prompt is still being admitted, the request waits for
  its binding. If `expectedTurnId` is supplied and differs, the result is
  `failed` / `turnMismatch` and nothing is written. The target is compared
  before steerability: `failed` / `notSteerable` answers only a request that
  omits `expectedTurnId` or names the active turn, when that turn cannot be
  redirected. Command text is the exception: the command rule above answers
  it `failed` / `notSteerable` before the target is compared. An explicit
  `expectedTurnId` that no longer matches an active turn is also `failed` /
  `turnMismatch` and never falls back to a new turn. Without a local active
  prompt but with an explicit `expectedTurnId`, the target is passed to the
  daemon, which still validates it atomically. A `clientMessageId` that the
  session already recorded targets the turn it was recorded in, before any of
  these rules apply, and before the command rule above. Only answers that
  do not depend on the session's prompt or on the kind of text come first:
  invalid params, an unknown session, a daemon without steering, and a
  failure to reach the daemon or to look the key up.
- **FIFO:** steering requests for one session are processed in arrival order.
  Requests for different sessions are independent and proceed concurrently.
  Waiting requests do not block the ACP message loop, `session/cancel`, or
  other session traffic.
- **Settling prompt:** after the prompt's own model run ends and before its
  response, for example while a background-job wake-up turn holds the session,
  the daemon queues the steer and answers when the prompt resumes and applies
  it. The adapter sets no timeout on that wait, so the response comes when the
  input is applied (`injected`) or withdrawn, for example by Stop, and
  `failed` never reports a queued input that is applied later. Later steers
  wait behind it. When the editor closes the connection, `hya acp` exits
  without waiting for that answer. A prompt whose run ended with a refusal or an error takes no
  more input: the steer returns `failed` / `turnMismatch` with an explicit
  target, else `promptRequired` when opted in, else `failed` / `sessionBusy`.
- **Stop:** `session/cancel` follows the existing hard-cancel path and is
  never queued behind steering. A steer that arrives after Stop returns
  `failed` / `turnMismatch` with an explicit target, else `promptRequired`
  when opted in, else `failed` / `stopped`; Stop never restarts a turn. A
  steer answered `injected` before Stop stays recorded in that turn, whether
  or not the model reads it before the turn stops; one still queued when Stop
  arrives is withdrawn without a record and answered like a steer that arrives
  after Stop. Cancelling a single steering RPC before
  dispatch (for example via the ACP request cancellation notification)
  withdraws that input; cancelling the RPC after acceptance does not remove
  the recorded message or stop the turn.

## Events and ACP message boundaries

A steer is recorded as a normal user message inside the original turn:

`U1 (initial user) → A1 (assistant, including tool calls) → U2 (steered user) → A2 (assistant)`

The durable event stream contains an extension record immediately before the
steered user `messageStarted` in the same batch:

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

When the adapter answers `startedNewTurn` for a steer with `clientMessageId`,
the new turn's own prompt `N1` is not a steer. The daemon records the key
before `N1`'s `messageStarted` with kind `opened` and payload
`{"turnId": "N1", "clientMessageId": "C3", "digest": "…"}`.

Clients must attribute `U2` and the following `A2` to the original ACP
prompt/turn `U1`, not treat the new user message as a new turn. Assistant
segments have distinct message IDs (`A2` after `A1`); chunks and tool updates
must remain attached to their own segment, and usage for both assistant
segments belongs to the original prompt, which still produces exactly one
terminal response.

## Minimal client sequence

1. Send `initialize` and check `_meta.steering.supported === true`.
2. Open a session with `session/new`, `session/load`, or `session/resume`.
3. Send the normal `session/prompt` and keep its request ID open; optionally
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
7. Use `session/cancel` for Stop, not for steering.

The protocol is testable over `hya acp` stdio by sending JSONL frames exactly
as shown above; responses carry the same `id` as the request. Hya's unit tests
use an in-process fake daemon to cover capability, the four outcomes, FIFO,
Stop, attachments, and segment attribution; they do not replace an end-to-end
test against a real daemon and scripted model.
