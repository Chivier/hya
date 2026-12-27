# hya.v2 Protocol & Client SDK

Build a Hya client with HTTP, streaming events or gRPC. The terminal, WebUI, [ACP integration](../guide/editor-integration.md) and CLI share the `hya.v2` contract defined in `proto/hya/v2`.

[Try curl](#driving-a-session-in-4-curl-calls) · [Rust SDK](#rust-client-sdk-hya-api--direct-grpc) · [Paired devices](#paired-devices) · [Settings](#settings-endpoints-settings) · [Sign-in](#protocol-login) · [Bundles](#bundle-management--registries-catalog)

- **[Full `hya.v2` API Reference](../protocol/api-reference.md)** — Generated service, RPC, route, and message documentation.
- **[OpenAPI 3.1 Schema](../protocol/openapi.json)** — Machine-readable HTTP/JSON specification for codegen and API explorers.

---

## How `hya.v2` Works

### Single-port HTTP/JSON, SSE, WebSocket & gRPC

All transports share one daemon, TCP port and server state. Choose a transport for each operation.

<div class="docs-tabs" data-label="Client transport">

<div id="protocol-http" data-tab="HTTP/JSON">

Use `/v2/*` for request and response operations such as `POST /v2/sessions`. Send JSON with `Content-Type: application/json`.

<details class="guide-detail">
<summary>ProtoJSON field names and wire types</summary>

All HTTP/JSON bodies follow canonical **ProtoJSON**:
- `lowerCamelCase` field names; unset/default values are omitted.
- Full string enum names (e.g. `"TURN_STATE_RUNNING"`, `"SESSION_KIND_PROJECT"`).
- **64-bit integers (`int64`, `uint64`) serialize as decimal strings** (e.g. `"seq": "42"`).
- RFC 3339 timestamps and standard padded base64 for `bytes`.

</details>

</div>

<div id="protocol-stream" data-tab="SSE & WebSocket">

Open `GET /v2/sessions/{id}/events/stream` for session events or `GET /v2/events/stream` for global events. Use the WebSocket endpoint `/v2/pty/{id}/ws` for an interactive terminal. See [event recovery](#protocol-resync).

</div>

<div id="protocol-grpc" data-tab="gRPC">

Use `hya.v2.*` over HTTP/2 (`h2c`). Any request with `content-type: application/grpc*` dispatches automatically to the in-process `V2Grpc` router against the exact same live server state.

Point any `tonic`, Go, Python, or Connect/gRPC client at `http://127.0.0.1:<port>` using `proto/hya/v2` (`hya_api::v2::*_client` in Rust).

</div>

</div>

### Host allowlist & directory scoping

Use a native, Node or Bun client. Direct browser requests are rejected. For workspace operations, pass an absolute path on the daemon host.

<div class="docs-tabs" data-label="Request scope">

<div id="protocol-scope" data-tab="Directory">

The daemon has no working directory of its own. Pass an absolute `directory` path on workspace-scoped calls (`?directory=/abs/path` on `GET`/`DELETE`, `"directory": "/abs/path"` in JSON mutation bodies). Session-bound calls (`CreateTurn`, `ForkSession`, `InvokeSessionBundleApi`) inherit the session's recorded `workdir` automatically. *(Do not send the retired `x-hya-directory` header; the server rejects it with `400 invalid_argument`.)*

</div>

<div id="protocol-host" data-tab="Host & relay">

Requests must target `localhost`, `127.0.0.1`, `[::1]`, an explicit `--bind` IP, or a name passed via `--allow-host <name>`. Other `Host` headers fail immediately with `403 permission_denied`. When connecting through a local [encrypted relay bridge](../advanced/daemon-and-relay.md) (`hya relay bridge --json`), attach `x-hya-bridge-token: <token>` on every request from a native/Node/Bun client.

</div>

<div id="protocol-browser" data-tab="Browser">

The API serves no CORS. Requests with `Origin` or `Sec-Fetch-Site` fail with `403 permission_denied`, including CORS preflights and browser WebSocket upgrades. Relayed requests also fail if they carry `Sec-Fetch-Mode` or `Sec-Fetch-Dest`. Use a native, Node, or Bun client for direct calls. Direct connections accept the `Sec-Fetch-Mode: cors` header sent by Node's built-in `fetch`.

</div>

</div>

### Live `seq = 0` deltas vs. durable `seq > 0` events

`StreamSessionEvents` (`GET /v2/sessions/{id}/events/stream`) and `StreamGlobalEvents` (`GET /v2/events/stream`) emit ordered `StreamFrame` messages with live updates and durable events. Keep the last durable sequence number for recovery. ProtoJSON sends it as a decimal string. Compare sequence numbers numerically.

<div class="docs-tabs" data-label="Stream frames">

<div id="protocol-live" data-tab="Live">

**`seq == "0"` (transient live deltas):** Token/reasoning `partAppended` chunks (coalesced at ~17 ms intervals under load), `busy` transitions, `sessionGrantChanged`, `catalogUpdated`, `projectsUpdated`, and `serverStopping`. Never written to or replayed from SQLite.

</div>

<div id="protocol-durable" data-tab="Durable">

**`seq > "0"` (durable events):** Atomic SQLite commits—`partStarted`, `partReplaced`, `partDeleted`, `toolStateChanged` (carrying complete `inputJson` / output), `tokensRecorded`, `extensionEvent`, and `messageFinished`.

</div>

<div id="protocol-resync" data-tab="Resync">

**`resync`:** Sent if a slow client falls behind the in-memory ring buffer. Reconcile from `GET /v2/sessions/{id}/events?sinceSeq=<last_seq>` or re-page `GET /v2/sessions/{id}/messages`.

</div>

</div>

---

## Driving a Session in 4 `curl` Calls

These four steps use two terminals and a local daemon. Use your existing daemon URL or run `hya server run --bind 127.0.0.1:8080` in a separate shell. The examples use `curl` and `jq`. Choose a configured model from [Connect a model](../getting-started/connect-a-model.md).

### 1. Ensure a Project & create a Session

In **terminal A**, replace `/workspace/my-app` with an existing absolute directory on the daemon host. Use the same path in both requests and replace the example model with yours.

```sh
base=http://127.0.0.1:8080

# Register or look up the Project for a workspace folder
curl -sS -X POST "$base/v2/projects/ensure" \
  -H 'content-type: application/json' \
  -d '{"path": "/workspace/my-app"}'

session=$(curl -sS -X POST "$base/v2/sessions" \
  -H 'content-type: application/json' \
  -d '{"agent": "hya-main", "model": "anthropic/claude-sonnet-4-6", "workdir": "/workspace/my-app"}' | jq -er '.session.id')
printf '%s\n' "$session"
```

The second response contains `session.id`. Keep terminal A open and copy the printed ID to terminal B.

<details class="guide-detail">
<summary>Temporary sessions and UI bootstrap</summary>

Use `ephemeral: true` for automatic cleanup when unused or `tempChat: true` for a throwaway chat.

Full UIs can also call `GET /v2/bootstrap?directory=/workspace/my-app` to load models, agents, skills, slash commands, and pending prompts in one round trip.

</details>

### 2. Open the SSE event stream

In **terminal B**, use the same base URL and replace `SESSION_ID` with the ID from step 1. Leave the stream open before starting a turn so you receive the first events.

```sh
base=http://127.0.0.1:8080
session=SESSION_ID
curl -N "$base/v2/sessions/$session/events/stream"
```

### 3. Create a Turn

Back in **terminal A**, submit a prompt. This example asks the agent to run tests, which may require approval.

```sh
curl -sS -X POST "$base/v2/sessions/$session/turns" \
  -H 'content-type: application/json' \
  -d '{"prompt": {"text": "Run the unit tests and summarize any failures"}}'
```

Save `turn.id` from the response as `turn` if you want to wait, cancel or steer. Follow the SSE stream in terminal B. If you see a pending interaction, [respond in terminal A](#4-respond-to-interactions-permissions--questions).

<details class="guide-detail">
<summary>Wait for completion, cancel a turn or handle a busy session</summary>

`CreateTurn` returns immediately while events stream over SSE until `messageFinished` (`409 session_busy` if a turn is already active; `429 overloaded` if admission queues are full). Scripts that prefer blocking over streaming can wait on `POST $base/v2/sessions/$session/turns/$turn/wait?timeoutMs=60000` (or cancel with `POST .../cancel`).

</details>

### Steering an active turn

Use `POST /v2/sessions/{session}/turns/{turn}/steer` to send a follow-up to an existing prompt turn. Use the public `turn.id` from step 3. A steer never starts a new turn.

Check for `steering` in `capabilities` before showing this action. Treat a missing list as unsupported.

```sh
curl -sS "$base/v2/health"   # {"ok":true,...,"capabilities":["steering"]}
```

| `outcome` | Meaning |
| --- | --- |
| `injected` | The user message was admitted into the target turn; `messageId` is its message id. It is recorded and replayable, not necessarily read by the model yet. The original prompt keeps ownership of the turn, usage, and final state. |
| `noActiveTurn` | Nothing runs on this session, or the target is the running prompt but it takes no more input: Stop is in progress, or its run ended after a refusal or an error, or in a turn created without `awaitBackgroundWork` (`await_background_work` in gRPC). |
| `turnMismatch` | Something runs, but not the target: an earlier or unknown turn, a steer's `messageId`, the note row of a direct shell turn, or any target while a manual compaction (`CompactSession`) holds the session. |
| `notSteerable` | The target is the running turn, but it is not a steerable user prompt: any command turn, a restore, a direct shell turn, or a turn a bundle or the host runtime started, such as a background-job wake-up turn. |

<details class="guide-detail">
<summary>Request validation, idempotency and replay order</summary>

`Turn.SteerTurn` (`POST /v2/sessions/{session}/turns/{turn}/steer`) delivers a validated user prompt and attachments into an existing prompt turn; the target `turn` is the public turn id returned by `CreateTurn` (the admitted user message id). It never starts a new turn. The path session and turn are authoritative; a conflicting value in the request body fails with `invalid_argument`. The optional `clientMessageId` is an idempotency key scoped to the session: repeating it returns the original receipt, while reusing it with different content or target fails with `invalid_argument`. A prompt `CreateTurn` can record its prompt under such a key with `CreateTurnRequest.clientMessageId` (a key the session already recorded fails with `invalid_argument`); a later `SteerTurn` with that key, the same content and the new turn as target returns `injected` with `messageId` equal to `turnId` and delivers nothing. Requests that carry one key at the same time are answered as if they had arrived one after the other, and the key is never recorded twice: an input accepted under the key, such as a steer queued in the running turn or a prompt still being admitted, holds the key until it is answered, even when it is then withdrawn without a record, and a request that wrote nothing, such as one answered `turnMismatch` or `noActiveTurn` before the other input held the session, counts as the earlier one.

The answer is decided in this order: once the request itself is valid, a `clientMessageId` the session already recorded replays its receipt (or fails as above), whatever has changed in the session since, such as its model no longer taking images, a key the session has accepted for a steer but not recorded yet fails the same way when the content or target differs, while the same request waits for that steer's answer, and a key a `CreateTurn` admits its prompt under fails with `invalid_argument` from when that turn holds the session until the prompt is recorded, whatever the content and target, since a prompt is not a steer; then the target is compared with the running turn; then that turn's steerability. The running turn is the one `GetTurn` reports as `RUNNING`: a turn admitted through `CreateTurn` stays running until its result is published, also while it waits for background work or a background-job wake-up turn holds the session (a steer that names that wake-up turn itself is still answered `notSteerable`); otherwise it is the turn the engine runs, whose public id is the user message it admits or, when it admits none, the last user message it answers. The response `outcome` is one of:

</details>

<details class="guide-detail">
<summary>Session deletion, shutdown and daemon handoff</summary>

While the session is being deleted or the daemon is shutting down, `SteerTurn` fails with `409 session_busy`, like `CreateTurn`, after the recorded-key check above: a recorded `clientMessageId` still replays its receipt or fails with `invalid_argument`. A steer that has not been injected when deletion or shutdown begins, such as one accepted earlier that has not reached its turn yet, also fails with `session_busy`; it leaves no receipt, so a retry with its key fails the same way. A steer already injected keeps its `injected` answer. During a daemon handoff, a steer for a session whose turn still runs on a daemon from before steering support also fails with `session_busy`, and so does a `CreateTurn` with a `clientMessageId` that the handoff forwards to such a daemon: that daemon cannot record either, although one that also predates `awaitBackgroundWork` first rejects that field with `invalid_argument`.

</details>

<details class="guide-detail">
<summary>Transcript events and attachment handling</summary>

An accepted steer is recorded as a regular user message preceded by an `Event::Extension` with bundle `hya.steer`, kind `applied`, and payload `{turnId, messageId, assistantId, clientMessageId, digest}`; `assistantId` is `null` when the steer resumed a prompt waiting for background work, whose next assistant segment starts later, and `clientMessageId` is `null` when none was given. Transcript replay keeps the steer message and its assistant segment attached to the origin `turnId`; `GetTurn`/`WaitTurn` accept the steer's `messageId` as an alias for that origin turn. A prompt that `CreateTurn` recorded under a `clientMessageId` is not a steer: it is preceded by kind `opened` with payload `{turnId, clientMessageId, digest}`, where `turnId` is the prompt's own message id. Completion notices are recorded the same way with kind `delivered` and payload `{turnId, assistantId, noticeId, executionId}`, where `noticeId` is the `[Execution updates]` message that carried the notice; a refused turn leaves that message out of model context with the rest of the turn.

</details>

<details class="guide-detail">
<summary>Rust and gRPC support checks</summary>

Older daemons omit `capabilities`; treat that as steering unsupported. In Rust, `Sdk::supports_steering(&self).await -> bool` (and `Client::supports_steering`) checks `GetHealthResponse.capabilities` for `hya_api::CAPABILITY_STEERING` (`"steering"`) and returns `false` for older daemons and transport errors. Send steers with `Sdk::steer_turn(&self, &pb::SteerTurnRequest).await` (returns `pb::SteerTurnResponse`) or the generated gRPC `hya.v2.Turn/SteerTurn`.

</details>

### 4. Respond to Interactions (permissions & questions)

Read `request` from the `permissionRequested` or `questionRequested` event in terminal B, or look up pending requests with `GET /v2/interactions`. Set `request` to that ID in terminal A. Review the action and send only the response that matches the request.

<div class="docs-tabs" data-label="Interaction response">

<div id="protocol-permission" data-tab="Single">

Approve this call once. Setting `persist` to `true` saves an Always rule.

```sh
curl -sS -X POST "$base/v2/interactions/$request/respond" \
  -H 'content-type: application/json' \
  -d '{"permission": {"allowed": true, "persist": false}}'
```

</div>

<div id="protocol-batch" data-tab="Group">

This example allows a group with a budget of five for the session. Choose the appropriate scope (`CALL`, `STEP`, `TURN`, `SESSION` or `ALWAYS`).

```sh
curl -sS -X POST "$base/v2/interactions/$request/respond" \
  -H 'content-type: application/json' \
  -d '{"permissionGroup": {"decision": "PERMISSION_GROUP_DECISION_ALLOW", "scope": "APPROVAL_SCOPE_SESSION", "budget": 5}}'
```

</div>

<div id="protocol-question" data-tab="Questions">

Replace the sample labels with answers to `payload.questions` in request order.

```sh
curl -sS -X POST "$base/v2/interactions/$request/respond" \
  -H 'content-type: application/json' \
  -d '{"questionBatch": {"answers": [{"labels": ["staging"]}, {"labels": ["ship it"]}]}}'
```

<details class="guide-detail">
<summary>Single questions, multiple choices and invalid answers</summary>

A question request lists all its questions in `payload.questions`. `{"question": {"answer": "..."}}` answers a request that has exactly one question, and `{"question": {"rejected": true}}` rejects the whole request. Use one response form per request.

With `questionBatch.answers`, supply one entry per question in request order. A single-choice question takes exactly one label. A question with `multiple: true` takes zero or more distinct labels. A custom label must be the only label and is allowed only when the question has `custom: true`. A free-text question takes at most one entry. An invalid response fails with `400 invalid_argument` and leaves the request pending. For binary gRPC, use `RespondInteractionRequest.question_batch`. An older server rejects this batch with `INVALID_ARGUMENT`.

</details>

</div>

</div>

---

## Rust Client SDK (`hya-api`) & Direct gRPC

In Rust, enable the `client` feature on `crates/hya-api` to get both the typed HTTP/SSE SDK (`hya_api::sdk`) and generated `tonic` gRPC stubs (`hya_api::v2`):

```toml
[dependencies]
futures = "0.3"
hya-api = { path = "crates/hya-api", features = ["client"] }
reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

### Streaming a turn with `Sdk` and `SessionMirror`

`hya_api::sdk` provides three core types:
- **`Sdk`** — Directory-scoped HTTP/SSE client (`Sdk::for_local_daemon` disables env proxies and sets a 5 s connect / 30 s call timeout while leaving `wait_turn`, `steer_turn`, `stream_session`, and `*_unbounded` bundle calls unbounded).
- **`Client`** — Low-level unscoped HTTP client (`Client::with_http_client(base_url, http)` lets you attach default headers like `x-hya-bridge-token`).
- **`SessionMirror`** — Deterministic reducer that reconciles live `seq = 0` part deltas, durable `seq > 0` updates, `ExtensionEvent` frames, and `SessionInfo.extensions` snapshots without duplicating parts.

Subscribe before submitting the prompt. If the mirror requests a resync, load every message page before rebuilding it. This example uses `hya/offline` to demonstrate events without a provider. The final API call requires `hya/workflow`.

<details class="guide-detail">
<summary>Complete Rust example with pagination and mirror recovery</summary>

```rust
use futures::StreamExt;
use hya_api::sdk::{Sdk, SessionMirror};
use hya_api::v2 as pb;
use reqwest::Method;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sdk = Sdk::for_local_daemon("http://127.0.0.1:8080", "/workspace/my-app")?;

    let session = sdk
        .create_session(pb::CreateSessionRequest {
            agent: "hya-main".into(),
            model: "hya/offline".into(),
            workdir: Some("/workspace/my-app".into()),
            ..Default::default()
        })
        .await?;

    // Open SSE before creating the turn, then fold frames into SessionMirror
    let mut stream = sdk.stream_session(&session.id, session.last_seq).await?;
    let mut mirror = SessionMirror::from_session(&session, Vec::new());

    sdk.create_turn(
        &session.id,
        pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
            text: "Summarize Cargo.toml".into(),
            ..Default::default()
        }),
    )
    .await?;

    while let Some(frame) = stream.next().await {
        let frame = frame?;
        if mirror.apply(&frame) {
            // True on `resync` or `sessionReverted`: re-page full transcript before re-seeding
            let refreshed = sdk.get_session(&session.id).await?;
            let mut all_msgs = Vec::new();
            let mut cursor = String::new();
            loop {
                let page = sdk
                    .list_messages_page(&session.id, &pb::PageRequest { limit: 50, cursor })
                    .await?;
                all_msgs.extend(page.messages);
                match page.page {
                    Some(info) if info.has_more => cursor = info.next_cursor,
                    _ => break,
                }
            }
            mirror = SessionMirror::from_session(&refreshed, all_msgs);
            continue;
        }
        if let Some(pb::stream_frame::Frame::Event(ev)) = &frame.frame
            && let Some(pb::stream_event::Payload::MessageFinished(fin)) = &ev.payload
            && fin.finish != pb::FinishReason::ToolCalls as i32
            && mirror.message(&fin.message).is_some_and(|m| m.role == pb::Role::Assistant as i32)
        {
            break;
        }
    }

    println!("Mirrored messages: {}", mirror.messages().len());
    let workflows = sdk
        .invoke_global_bundle_api("hya/workflow", Method::GET, "/workflows", None, None)
        .await?;
    println!("Workflows: {workflows}");
    Ok(())
}
```

</details>

### Direct gRPC & error codes (`x-hya-error-code`)

Use the same daemon endpoint as the [gRPC transport](#protocol-grpc).

HTTP errors return `{"error": {"code": "...", "message": "..."}}`. Because multiple wire error codes share a gRPC status (for example, both `session_busy` and `failed_precondition` use gRPC `FailedPrecondition`), **every gRPC error also carries the exact wire code in the `x-hya-error-code` ASCII trailing metadata header**:

<div class="docs-tabs" data-label="Protocol errors">

<div id="protocol-errors" data-tab="Request">

| `error.code` (`x-hya-error-code`) | HTTP | gRPC | Meaning |
| --- | ---: | --- | --- |
| `invalid_argument` | `400` | `InvalidArgument` | Malformed JSON, missing `directory`, or invalid cursor. |
| `permission_denied` | `403` | `PermissionDenied` | Disallowed `Host` header, browser over relay, or workspace boundary violation. |
| `not_found` / `session_not_found` | `404` | `NotFound` | Unknown resource or deleted session. |

</div>

<div id="protocol-conflict" data-tab="Conflict">

| `error.code` (`x-hya-error-code`) | HTTP | gRPC | Meaning |
| --- | ---: | --- | --- |
| `session_busy` | `409` | `FailedPrecondition` | Turn already active on this session (queue follow-ups client-side), or the session is being deleted or the daemon is shutting down. |
| `failed_precondition` / `conflict` | `409` | `FailedPrecondition` | Resource in use or stale revision. |

</div>

<div id="protocol-load" data-tab="Availability">

| `error.code` (`x-hya-error-code`) | HTTP | gRPC | Meaning |
| --- | ---: | --- | --- |
| `overloaded` | `429` | `ResourceExhausted` | Server step capacity and admission queue full; retry later. |
| `unavailable` | `503` | `Unavailable` | Daemon shutting down or relay disconnected. |

</div>

</div>

*(For one-shot CLI scripting without a persistent client, run `hya exec --json "..."` to read committed JSONL events from `stdout`; see [Automation & Headless Mode](../advanced/automation.md).)*

---

### Paired devices

The `RemoteAccess` service and `/v2/remote/*` have the same typed contract.
See [the generated reference](../protocol/api-reference.md) for request and
response messages. JSON encodes uint64 fields as decimal strings. The
workstation enforces the effective grant from the authenticated connection
before HTTP or gRPC dispatch. A caller cannot supply it as a request field.

Keep pairing responses, bridge credentials and device tickets out of logs.

<div class="docs-tabs" data-label="Paired device clients">

<div id="protocol-bridge" data-tab="Bridge">

Start `hya remote bridge NAME --json --exit-with-stdin` as a supervised
child. Keep stdin open. Read one private JSON record from stdout, then
build `hya_api::sdk::RemoteTarget::new(url, token)?.sdk()`. The SDK
accepts a numeric loopback endpoint, disables proxies and redirects, and
includes `x-hya-bridge-token` on ordinary and streaming calls. Do not
expose the bridge to a browser or proxy its credentials.

Read `remote_me()` before showing a workspace. Keep one SDK and bridge
per window. Use the normal session, message, event, and turn methods.
A visitor PTY request names a permitted session. Use the returned PTY's
connect token for its stream. Requesting an unrelated resource fails.

</div>

<div id="protocol-visitor" data-tab="Visitor UI">

`HydrateTuiResponse.remoteVisitor` is true for paired visitors. Subscribe
to the selected session without `includeDescendants`, skip workstation
extensions and use the scoped catalog in the response. The host enforces
the grant independently of the UI.

Call `unlock_remote()` only after a user confirms remote management.
The returned SDK has a short-lived capability for the same authenticated
device session. Use `lock_remote()` to invalidate it early. Keep that
SDK confined to the management view. The original SDK stays locked.

</div>

<div id="protocol-device" data-tab="Native">

Native clients can use `Device::claim` and `Device::open_in` directly.
Store the device identity and resulting ticket as secrets. A claim binds
a single device to a new room and the first authenticated open activates
the grant. A saved ticket alone cannot sign the next handshake. Generate
a fresh random session identifier per client window, shared by its streams.
In-process clients must verify the successful grant before using its data.
Never log a pairing response, bridge record, registration key or unlock token.

<details class="guide-detail">
<summary>Device signing and provider identity</summary>

A local device uses an Ed25519 signing key. `RelayHost::set_identity_provider`
accepts an implementation of `hya_relay_net::relay_net::device::IdentityProvider`
before initialization. Verify the full challenge transcript, including
its TLS exporter, and return a stable, distinct device subject. Keep the
namespace stable across restarts. A stored provider mismatch fails closed.
No account lookup or identity claim received from the relay authorizes a call.

</details>

</div>

</div>

<details class="guide-detail">
<summary>Connection setup and handshake requirements</summary>

Connection establishment uses outer gRPC or WebSocket transport, the existing
Noise NKpsk0 tunnel, then end-to-end TLS 1.3 with ALPN `hya-remote/2`,
X25519MLKEM768 and `TLS_AES_256_GCM_SHA384`. The invitation pins the
certificate digest. TLS resumption and early data are disabled. The signature
covers the room purpose, grant or invitation identifier, fresh nonce, device
public key and label, session identifier, and TLS exporter. Endpoints reject
other key exchange groups or ALPNs. Hybrid key establishment does not
upgrade the classical signature schemes to post-quantum authentication.

</details>

## Settings Endpoints (`Settings`)

Settings UIs read and edit the user's own `config.toml` and `permissions.toml` (the files `hya config paths` names) through `GET /v2/settings` and `PATCH /v2/settings` (`Sdk::get_settings`, `Sdk::update_settings`).

<div class="docs-tabs" data-label="Settings lifecycle">

<div id="protocol-read" data-tab="Read">

`GET /v2/settings` returns each file as stored (`values`: its own keys, no defaults and no other layers), its `path`, whether it `exists`, and an `error` when it cannot be read or fails validation. Secret values (keys named like API keys, tokens, passwords, credentials or cookies, and every value under `env` and `headers`) read as `"<redacted>"`; `{env:VAR}` and `{file:path}` references are shown. `overrides` lists the `config.toml` keys a profile, environment variable or command-line flag sets for this process (`source`: `profile:<name>`, `env:<VAR>`, `cli:<flag>`), so editing the base file would not change them. `profile` is the active profile.

</div>

<div id="protocol-edit" data-tab="Edit">

This request changes the saved context cap. A missing or `null` value deletes a key. Never send `<redacted>` back as a value.

```sh
curl -sS -X PATCH "$base/v2/settings" \
  -H 'content-type: application/json' \
  -d '{"file": "SETTINGS_FILE_CONFIG", "edits": [{"path": ["context", "compact_max_context"], "value": 200000}]}'
```

<details class="guide-detail">
<summary>Patch semantics, numeric limits and validation</summary>

`PATCH /v2/settings` takes `file` (`SETTINGS_FILE_CONFIG` or `SETTINGS_FILE_PERMISSIONS`) and `edits`, each a key `path` from the file's root and a `value`; a missing or `null` value removes the key and prunes tables it leaves empty. A JSON object becomes a TOML table (an existing inline table stays inline), and numbers without a fraction become integers. Replacing a table removes omitted keys and preserves the order and comments of surviving keys. Integers must be between −9,007,199,254,740,991 and 9,007,199,254,740,991. A larger magnitude produces a file error on read and an omitted override value. Saving unchanged values leaves the file untouched. The edits apply together under the file's lock and are validated with the startup rules: an invalid result returns `invalid_argument` and writes nothing. `schema_version` cannot be edited, and a value containing `"<redacted>"` is refused.

</details>

</div>

<div id="protocol-reload" data-tab="Apply">

`permissions.toml` edits apply live. The daemon reloads direct edits to `default_agent`, `reasoning`, `context.compact_max_context` and `bundles.session_idle_secs` for new turns. Other config edits (and all config edits on servers without live reload) set `restartRequired` until restart to guarantee full application. Some changes can take effect earlier. The saved values reflect the edit immediately. The active profile, overrides and permissions file path stay those of the running server until restart. Trusted projects reload the saved preset against the running permissions file. Keep the pending preset in both files when switching paths until restart.

</div>

</div>

---

## Provider Setup & Sign-in (`Catalog`, `Auth`)

Clients that let people add model providers use the catalog and auth endpoints (all on `Sdk`):

<div class="docs-tabs" data-label="Provider setup">

<div id="protocol-providers" data-tab="Providers">

`GET /v2/providers` (`list_providers`) lists configured providers and the registered protocol kinds. `PUT /v2/providers/{id}` (`upsert_provider`) creates or updates a `models.toml` entry from `kind`, `baseUrl` and an optional `apiKey`, then fetches its models. `DELETE /v2/providers/{id}` (`remove_provider`) removes the entry with its saved credentials and cached models, like `hya provider remove`; `references` lists `config.toml` keys that still name one of its models. `POST /v2/providers/{id}/refresh` and `POST /v2/providers/{id}/test` refetch models and probe one.

</div>

<div id="protocol-types" data-tab="Types">

`GET /v2/auth/provider-types` (`list_provider_types`) lists what can be added, as a client builds its "Add provider" picker: presets (`preset:<id>`, only when their protocol is registered), a custom endpoint per protocol (`protocol:<kind>` or `bundle:<kind>` for a process provider), each process provider that handles its own connection (`bundle:<kind>`, including legacy subscription providers with no OAuth or endpoint declaration), and each registered sign-in flow (`sign-in:<oauth type>`, including flows from bundles). `bundleId` names the bundle that registered a type's protocol or flow (empty for hya's built-in protocol and presets); types follow the bundle catalog, so a client re-reads this list after a bundle change. Each type carries `auth` (`API_KEY`, `NONE` or `SIGN_IN`), the `kind` to write, a `suggestedProviderId`, and `fields`: the form to render, each with a `key`, `label`, `help`, `kind` (`TEXT`, `SECRET`, `URL`, `CHOICE`), `required`, `defaultValue` and `placeholder`. Use the returned fields to render the form. When the process handles its own connection, the form omits `base_url` and `upsert_provider` accepts an empty URL. For process providers, `API_KEY` means the form accepts a key. A provider that handles its own sign-in can leave this field empty. A model that overrides the protocol with an HTTP protocol still needs a provider URL.

</div>

<div id="protocol-login" data-tab="Sign-in">

Start a login with a supported `oauthType`. Remote clients must hide flows marked `requiresLoopback`. Keep verification codes and login responses private.

```sh
id=$(curl -sS -X POST "$base/v2/auth/logins" -H 'content-type: application/json' \
  -d '{"providerId": "anthropic", "oauthType": "claude-plan"}' | jq -r .loginId)
```

Replace `after=1` with the latest revision on each poll. Render the requested step while the state is `WAITING`.

```sh
curl -sS "$base/v2/auth/logins/$id?after=1&waitMs=10000" | jq '{state, revision, step}'
```

<details class="guide-detail">
<summary>Callback, polling, answers and cancellation</summary>

`POST /v2/auth/logins` (`start_provider_login`) starts the flow named by `oauthType` for `providerId`, running it inside the server, and returns a `ProviderLogin`. Set `local: true` only if the browser can reach the server's loopback listener. A remote client must hide flows marked `requiresLoopback`. The server rejects those flows when `local` is false. Other flows can offer a pasted code or device polling. Starting a sign-in cancels the previous flow if it has not begun saving. Follow it with `GET /v2/auth/logins/{id}?after=<revision>&waitMs=<ms>` (`get_provider_login`), which waits up to `waitMs` (at most 30000) for a newer `revision`. While `state` is `WAITING`, `step` says what to show: the `url` to open (the server never opens a browser; the client does, when `openBrowser` is set), a `verificationCode` to display, and `wait`: `CALLBACK` (the browser returns to hya by itself), `POLL` (the provider is polled until the person approves), or `ANSWER` (render `step.fields`, today a single secret `code`, and send them with `POST …/answer`, `answer_provider_login`). `POST …/cancel` stops a flow before saving. Once saving begins, cancellation returns the current state and the client keeps polling until the result is final. The session ends `SUCCEEDED` with `result` (account, endpoint, models and the rebuilt `provider`), `FAILED` with `error`, or `CANCELLED`; finished sessions are kept for 10 minutes.

</details>

<details class="guide-detail">
<summary>Submit a code for an ANSWER step</summary>

Only send fields requested by the current step. The placeholder represents a secret code. Use a private client input for the actual value.

```sh
curl -sS -X POST "$base/v2/auth/logins/$id/answer" -H 'content-type: application/json' \
  -d '{"values": {"code": "<code#state from the page>"}}'
```

</details>

</div>

</div>

---

## Bundle Management & Registries (`Catalog`)

Installing, uninstalling, enabling or disabling a bundle refreshes the scope and returns a `BundleChange`. Clients can then reload `GET /v2/auth/provider-types`. A process provider appears as `bundle:<kind>` and a custom endpoint as `protocol:<kind>`. Both identify their source with `bundleId` when registered by a bundle.

<div class="docs-tabs" data-label="Bundle management">

<div id="protocol-installed" data-tab="Installed">

`GET /v2/bundles?directory=<dir>` (`list_bundles`) lists bundles with `scope`, `state`, `enabled`, `removable` and `components`, like `hya bundle list`. `POST /v2/bundles:install` (`install_bundle`) installs a `.hyabundle` from an absolute path on the server's machine; `POST /v2/bundles:uninstall` (`uninstall_bundle`) and `POST /v2/bundles:set-enabled` (`set_bundle_enabled`) remove and switch bundles; `POST /v2/bundles:refresh` (`refresh_bundles`) re-reads the catalog.

</div>

<div id="protocol-registries" data-tab="Registries">

Editing the registry list takes effect on the next search or install. Adding a registry returns `BundleRegistryInfo`. Removing one returns the remaining entries in `RemoveBundleRegistryResponse`. Neither action refreshes installed bundles.

`GET /v2/bundle-registries` (`list_bundle_registries`) lists the registries installs try, in order: `official` first (unless removed), then added ones, like `hya bundle registry list`. `PUT /v2/bundle-registries/{name}` (`add_bundle_registry`) adds one or changes its `url` (`https://`, loopback `http://`, or `file://`); `DELETE /v2/bundle-registries/{name}` (`remove_bundle_registry`) removes one and returns the rest. Removing `official` turns hya's registry off until it is added again. The list is the user's `bundle-registries.json` beside `config.toml`, shared with the CLI and every profile.

<details class="guide-detail">
<summary>Search across registries and handle partial results</summary>

`GET /v2/registry-bundles?query=<text>&registry=<name>` (`search_registry_bundles`) lists what the registries' indexes offer, matching `query` against id, summary, tags and capabilities (empty lists everything). Each `RegistryBundle` carries `latestVersion`, `runtimeKind`, `trustTier`, `capabilities`, `supportedTargets`, the `registry` listing it, and `installedVersion` when it is in the user registry. A registry that cannot be read is reported in `errors` while the others are listed.

The SDK lets `search_registry_bundles` wait for each registry's own timeout so that it can return partial results. The 30-second local daemon timeout also excludes `install_bundle`, `install_registry_bundle`, `update_bundles` and `refresh_bundles`. When a registry is unreachable, an install without a registry name continues to the next registry. A malformed manifest stops resolution.

</details>

</div>

<div id="protocol-install" data-tab="Install">

`POST /v2/bundles:install-from-registry` (`install_registry_bundle`) installs `bundle` (`publisher/name`, optionally `@version`) from `registry` (empty tries every registry) into the user registry, like `hya bundle install [--registry NAME] ID -y`: it resolves prerequisites, downloads and verifies archives for the server's platform, runs install self-checks, and refreshes. A newer version replaces the installed one, so this also upgrades. The request is the confirmation: show the bundle, its registry and `trustTier` before sending it. An unknown bundle or registry is `NOT_FOUND`; a bundle without an archive for this platform is `INVALID_ARGUMENT`.

Registry installs and updates leave user profile files unchanged. Use the CLI for profile setup.

<details class="guide-detail">
<summary>Batch installation and updates</summary>

`POST /v2/bundles:update` (`update_bundles`) accepts `bundles`, a list of releases such as `publisher/name@1.2.3`, and an optional `registry`. New bundles can be installed alongside upgrades. For each release, the server uses the first registry offering the requested ID and version, or only the named registry. Omitting a version selects the newest compatible release in the first matching registry. The server resolves prerequisites, verifies archives, and commits all bundles in one registry transaction. A missing release, namespace conflict or failed self-check leaves all versions unchanged. The server then refreshes the scope once and returns `bundleIds` in request order and the `refresh` result. An empty list, duplicate ID or invalid ID returns `INVALID_ARGUMENT`. An unknown registry returns `NOT_FOUND`.

</details>

<details class="guide-detail">
<summary>Example registry registration, lookup and installation</summary>

This example modifies the registry list and installs a third-party bundle. Review the source before running it. The search uses `jq`.

```sh
curl -sS -X PUT "$base/v2/bundle-registries/anyin233-agy" -H 'content-type: application/json' \
  -d '{"url": "https://raw.githubusercontent.com/anyin233/hya-agy/main/registry"}'
curl -sS "$base/v2/registry-bundles?query=agy" | jq '.bundles[] | {id, latestVersion, trustTier}'
curl -sS -X POST "$base/v2/bundles:install-from-registry" -H 'content-type: application/json' \
  -d '{"bundle": "anyin233/agy", "registry": "anyin233-agy"}' | jq .bundleId
```

</details>

</div>

</div>

---

## Bus Inspection & Logical API Routing (`Bus`)

The **`hya.v2.Bus`** service exposes the unified `hya-bus` mount table, conflict inspection, and logical API dispatch over both HTTP/JSON and gRPC (`Sdk::list_bus_mounts`, `Sdk::inspect_bus_mount`, `Sdk::list_bus_conflicts`):

<div class="docs-tabs" data-label="Bus routes">

<div id="protocol-mounts" data-tab="Mounts">

| Route | gRPC Method | Purpose |
| --- | --- | --- |
| `GET /v2/bus/mounts` | `Bus.ListMounts` | List mounts in the `session`, `directory`, or global scope (filter with `?kind=...` and `?conflictsOnly=true`), including active owners, provider and pipeline order, and diagnostics. The `candidates` of a tool are its full provider order. `active` marks the one that serves and `unavailable` those that cannot be called. |
| `GET /v2/bus/mounts/{point}` | `Bus.InspectMount` | Inspect one percent-encoded mount point (for example `GET /v2/bus/mounts/hya.tool%2Fread`). |

</div>

<div id="protocol-priority" data-tab="Priority">

| Route | gRPC Method | Purpose |
| --- | --- | --- |
| `GET /v2/bus/conflicts` | `Bus.ListConflicts` | List unresolved mount conflicts in `conflicts`, tools with more than one provider in `sharedTools`, and pipeline diagnostics. Shared tools have an order and are no conflicts. |
| `PUT /v2/bus/priority` | `Bus.SetToolPriority` | Set the order of a tool's providers (`{"tool":"grep","providers":["acme/search"]}`) or return the tool to hya (`{"tool":"grep","auto":true}`). Providers left out follow in the default order. With `"project":true` and an absolute `directory`, the call changes the [Project's own order](../reference/configuration.md#the-order-of-a-project) instead, which needs checkout trust `all`. `project` in the answer of `GET /v2/bus/mounts` is the root that can have one, or empty. The daemon answers with the new entry once new turns use it. `setBy` and `providerOrder` of a mount entry show the order. |

</div>

<div id="protocol-routes" data-tab="Routing">

| Route | gRPC Method | Purpose |
| --- | --- | --- |
| `ANY /v2/bus/apis/{service}/{path}` | `Bus.InvokeGlobalLogicalApi` | Invoke the active `hya.api/<service>` mount owner globally, or in the catalog of `?directory=<path>`, which the provider also receives. Pass `?provider=<bundle_id>` to address a shadowed or tied candidate explicitly. |
| `ANY /v2/sessions/{session}/bus/apis/{service}/{path}` | `Bus.InvokeSessionLogicalApi` | Invoke the active `hya.api/<service>` mount owner in a session snapshot; pass `?provider=<bundle_id>` to address a shadowed candidate explicitly. |

</div>

</div>

## Bundle Endpoints (`BundleApi`) & `ExtensionEvent`s

Core `hya.v2` services stay free of bundle-specific RPCs. Instead, [native](native-abi.md) and [JS/plugin](bundles.md) bundles expose HTTP/gRPC endpoints through **`hya.v2.BundleApi`** (percent-encoding `/` as `%2F` in `{bundle}`), which reaches the named bundle. If another bundle replaces it or ranks above it on the `hya.api/<service>` mount, that owner answers instead. An optional `?provider=<bundle_id>` selects another candidate of the same mount:

| Route | gRPC Method | Purpose |
| --- | --- | --- |
| `GET /v2/bundle-apis` | `BundleApi.ListBundleApis` | List bundle endpoints active in the given `session` or `directory`. |
| `ANY /v2/sessions/{session}/bundles/{bundle}/{path}` | `BundleApi.InvokeSessionBundleApi` | Call a session-scoped bundle route (e.g. `hya%2Fmulti-agent/steer`, `hya%2Fworkflow/state`, `hya%2Fagent-channels/inbox`). |
| `ANY /v2/bundles/{bundle}/api/{path}` | `BundleApi.InvokeGlobalBundleApi` | Call a workspace/global route (e.g. `GET /v2/bundles/hya%2Fworkspace-files/api/fs/find?directory=...&pattern=**/*.rs` or `hya%2Fcoding-extras/api/lsp/symbols`). |

Durable domain events emitted by bundles stream inside `StreamEvent.extensionEvent` (`{ sessionId, bundle, kind, payload }`), while each bundle's folded `ProjectionReducer` snapshot is returned on `SessionInfo.extensions["<bundle-id>"]` (accessible via `mirror.extension("hya/workflow")` in Rust).

<details class="guide-detail">
<summary>Model round retries and the round_retry event</summary>

The engine itself emits one extension event, under bundle `hya/engine`. Kind
`round_retry` records that a model round failed with a transient provider error
and will be sent again. Its payload is
`{ message, attempt, max_attempts, wait_ms, error }`: the assistant message
whose round is retried, the 1-based retry number, the retries allowed for the
turn, the wait before the round is sent again, and the provider error (at most
500 characters). The retry has ended once the session starts a new part or
finishes the message. In Rust, read it with
`hya_engine::core_kernel::kernel::round_retry::RoundRetry::parse`.

</details>

Explore every message, query parameter, and enum in the **[Full `hya.v2` API Reference](../protocol/api-reference.md)** and **[OpenAPI 3.1 Schema](../protocol/openapi.json)**.
