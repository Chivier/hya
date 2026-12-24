# hya-bus

**hya-bus** is Hya's unified, D-Bus-style dynamic mount plane across every bundle runtime—Native ABI v3 (`hya-bus` `4.0.0`), JS sidecar processes (`ProcessBus` v2), static declarative resources (`skills`, `agents`, `commands`, `MCP`), and host `Builtin` fallbacks. Every capability mounts into one `BusMountTable` with deterministic multi-mount topologies, explicit conflict reporting, decorator delegation (`bus::invoke_next`), per-call-chain cycle detection, and unified unary + streaming conduits.

---

## Unified Mount Model & Namespaces

Every mounted capability is addressed by a canonical **mount point**:

1. **System standard domains (`hya.<kind>/<target>`)** — Consumed directly by the host kernel (`kind` is a fixed set):
   - `hya.tool/<name>` (e.g. `hya.tool/read`, `hya.tool/lsp`; `todo` and `rewrite` are reserved and unoverridable)
   - `hya.hook/<point>` (e.g. `hya.hook/tool.execute.before`, `hya.hook/chat.params`, `hya.hook/provider.select_account`)
   - `hya.api/<service>` (e.g. `hya.api/workspace-files`, `hya.api/agent-channels`, `hya.api/multi-agent`, `hya.api/workflow`)
   - `hya.provider/<kind>` and `hya.oauth/<kind>`
   - `hya.uri/<scheme>` and `hya.driver/<name>` (including `hya.driver/hya.workspace.v1`)
   - `hya.reducer/<namespace>`, `hya.rewriter/<id>`, `hya.post_write/<id>`
   - `hya.skill/<name>`, `hya.agent/<id>`, `hya.command/<name>`
   - `hya.events/<topic>`
2. **Extension custom contracts (`<namespace>/<operation>`)** — First segment cannot be `hya` or `host` (e.g. `loop.eval/verify`). Carries `(major, revision, schema_sha256)` contract digests.
3. **Host reverse services (`host.<service>/<method>`)** — `SessionStore`, `BundleStorage`, `TurnRunner`, `ModelCaller`, `EventBus`, `CatalogReader`, `ToolHost`, `ProviderAccounts`, and `Interactions` participate in the same permission and audit model.

### Three Multi-Mount Topologies

| Topology | Mount kinds | Resolution rule |
| --- | --- | --- |
| **`ExclusiveStack`** | `hya.tool/*`, `hya.api/*`, `hya.provider/*`, `hya.oauth/*`, `hya.uri/*`, `hya.driver/*`, `hya.reducer/*`, `<ns>/<op>` | Ordered active stack from highest precedence to lowest: `AdminEnvLock ($HYA_BUS_POLICY) > User [bus.mounts] owner/priority > ScopeTier (Session > Project > Profile > Global > Builtin) > same-tier replaces DAG`. Undeclared same-tier ties **never** guess by alphabetical order or install time: the host emits a `MountConflict` and deterministically falls back to the highest conflict-free lower tier (or freezes as `Conflict` returning `FAILED_PRECONDITION` when no lower tier exists). |
| **`OrderedPipeline`** | `hya.hook/<intercept>`, `hya.rewriter/*`, `hya.post_write/*` | Explicit `[bus.mounts."<point>"].order` wins; otherwise partitioned by `ScopeTier` and ordered via Kahn topological sort over `before` / `after`. Cycles are isolated with diagnostics; unconstrained mutable peers emit `UnlockedPipelineOrder`. The host does [not yet run hooks in this order](../reference/configuration.md#bus). |
| **`FanOut`** | `hya.hook/<observe>`, `hya.events/*` | All active, trust-eligible subscribers receive events in parallel over independent conduits without shadowing. |

---

## Decorator Delegation (`invoke_next`) & Effect Ceiling Guard

- **Stack delegation (`bus::invoke_next`):** The owner of an `ExclusiveStack` layer passes a call to the layer directly below its own, in the **same session-pinned snapshot**. See [Calling and delegating](#calling-and-delegating).
- **Effect Ceiling Guard:** When a restricted or read-only agent (such as `hya-plan` or a child session constrained by `withheld_tools`) resolves `hya.tool/<name>`, the host walks down the `ExclusiveStack` to the first candidate whose static maximum `EffectClass` stays within the agent's ceiling. Over-privileged wrappers are skipped automatically in favor of a compliant lower layer (such as builtin read-only `read`), or hidden with a diagnostic if no layer complies.

---

## Calling and Delegating

### Call a mount point (`invoke_point`, `invoke_point_on`)

`invoke_point` calls the active owner. `invoke_point_on` can name another provider in the stack.

| Mount point | What runs |
| --- | --- |
| `<ns>/<op>` | The provider's contract with the highest `(major, revision)`. `served_by.spec` names it. |
| Exclusive system mount with a `CapabilityProvider` export | `Execute` on the mount's handle, with `mount_point` and `stack_cursor` set and `exact` absent. The reply must leave `exact` absent too. |
| Other `hya.api/<service>` | The bundle API. The payload is JSON `{method, path, session?, query?, body?}` and the reply is `{status, body}`. |
| `hya.hook/<point>` | The hook chain. The payload is JSON `{session?, input?}` and the reply is `{output}`. |
| `hya.tool/<name>` | Not callable by mount point (`UNIMPLEMENTED`). |
| Any other exclusive system mount | `UNIMPLEMENTED`. |
| `hya.rewriter/*`, `hya.post_write/*`, `hya.events/*` | `NOT_FOUND`, because they have no exclusive stack. |

- **Authority:** The caller needs a `mounts.consumes` entry for the point or an `allow` route. While `$HYA_BUS_POLICY` is set, only its routes and exact rules grant access. See [route rules](../reference/configuration.md#bus-route-rules). A bundle cannot call its own layer by mount point, except over the JSON bundle API path.
- **Session:** Only hooks and the JSON bundle API path work without a session. A sessionless call to an `hya.api` mount with its own handler returns `FAILED_PRECONDITION`.
- **Exact calls:** `bus::invoke` still selects a provider by exact contract, not by its place in the stack. Without a preferred provider, exactly one must offer that contract. If several do, the call returns `FAILED_PRECONDITION`, and the caller must name one. A provider that `[bus.mounts."<ns>/<op>"].disable` lists is hidden from discovery, calls and streams for that contract, even if it does not declare the mount. If a raw request also names a mount point, it must be that contract's `<ns>/<op>`, otherwise the call returns `INVALID_ARGUMENT`.
- **Refusals:** A refused call by mount point returns `PERMISSION_DENIED`. A refused exact call or contract stream returns `NOT_FOUND`, or `PERMISSION_DENIED` under a `discover_only` route.
- **Provider status:** A `CapabilityProvider`'s own status code (1 to 16) reaches the caller unchanged, without its message. Any other code becomes `DATA_LOSS`.

### Delegate to the next layer (`invoke_next`)

- **Position:** The host records which layer is running, so the caller does not choose one. `invoke_next` runs exactly one layer, directly below it on the same point. It never skips a layer and never retries. A layer reached by exact contract or `invoke_point_on` delegates from its real position, even when it is not the active owner.
- **Authority:** Owning the running layer is enough, without a `mounts.consumes` entry. A `deny` or `discover_only` route for the caller and point blocks it. With `$HYA_BUS_POLICY` set, delegation needs an `allow` route or, for a contract, an exact rule.
- **Inherited:** The session, remaining deadline, cancellation and call chain. A `pure` mount gets no session context, so only `scoped` mounts can delegate. The JSON payload for a bundle API layer may omit `session` or repeat the caller's. Any other session is `PERMISSION_DENIED`.
- **Contracts:** The next layer must offer the exact contract of the current call, including revision and schema digest. The host does not look for a compatible revision.
- **System mounts:** The next layer's `CapabilityProvider` handler runs. An `hya.api` layer without one answers through its bundle API.
- **Tools:** Inside a tool call, the payload is the JSON input of the next layer and the reply payload is its JSON output. `served_by.provider` is `builtin` or a bundle ID. The lower tool runs as a nested call with its own permission check on its own input, its own effect reservation, and before/after hooks. It can delegate further but cannot call other tools. A layer above the agent's effect ceiling is refused, not skipped.

| `invoke_next` status | Cause |
| --- | --- |
| `NOT_FOUND` | The caller is the bottom layer. |
| `UNIMPLEMENTED` | The next layer has no handler or tool for this point. |
| `FAILED_PRECONDITION` | The caller is not serving a mount point, for example a bundle API reached directly over HTTP, or the next layer lacks the exact contract. |
| `PERMISSION_DENIED` | There is no session, the request names another mount point, policy denies the call, or the next tool exceeds the effect ceiling. |
| `INVALID_ARGUMENT` | The payload for a tool or a bundle API is not valid JSON. |
| `UNAVAILABLE` | The chain has a cycle or too many hops, or a generation has retired. |

A failed lower tool keeps its kind, so a refused permission arrives as `PERMISSION_DENIED`. A `CapabilityProvider` layer passes its status through, as in a direct call.

### Prepared events

A provider mounted as `scoped` can return prepared events from any of these calls. The host turns each one into a single-use grant for the immediate caller. A layer that delegates must offer its own events, because grants are not forwarded. An event always carries the provider's bundle ID.

- A `pure` provider that offers events fails with `DATA_LOSS`. That includes a contract published only with `bus::offer`.
- A bundle API layer keeps its events only with a 2xx status.
- A caller that cannot receive events, such as a driver, gets `FAILED_PRECONDITION` after the provider has run.

---

## Execution Modes, Routes & Cycle Protection

- **Always-on Bus:** `CapabilityDirectory` (`16@2`) is offered to every runtime bundle by default. Within a trusted scope, targets pre-declared in a caller's `bundle.yaml` `mounts.consumes` are allowed automatically; undeclared dynamic probing is denied unless explicitly allowed by `[[bus.routes]]` in `config.toml`. `$HYA_BUS_POLICY` replaces both defaults, and `[[bus.routes]]` can then only narrow it. A `discover_only` route lets the caller discover a target but blocks every call and stream to it. Only an exact `$HYA_BUS_POLICY` rule outranks it.
- **Dual execution modes (`pure` vs `scoped`):**
  - `pure`: Executes with `EXECUTE_ONLY` and supports synchronous C fast paths (`Router::binary_driver` and `Router::json_driver`) for single-operation drivers.
  - `scoped`: Grants a session-scoped `context_token` bounded by the callee's negotiated `grants` and parent write-set fence.
- **Per-call-chain cycle guard:** One chain follows bus calls through contracts, system mounts, bundle APIs and hooks, with or without a session. A provider instance can appear once per mount point, and a chain has at most 16 hops (`MAX_BUS_HOPS`). A repeated layer or a 17th hop fails with `UNAVAILABLE`. The original caller is not a hop, delegation between tool layers adds none, and a new turn starts a new chain. Unrelated sessions that call two bundles in opposite directions do not block each other.
- **Turn-idle snapshot swap:** Global mount policy and bundle updates hot-reload live into the daemon catalog. Active sessions switch snapshots atomically at turn-idle boundaries (or `/reload`), while `action = "deny"` route revocations take effect immediately before every dispatch.
- **Reducer state takeover:** `Event::Extension` replay stays isolated by `owner_bundle` unless a replacement explicitly mounts `hya.reducer/<namespace>` with matching `(schema_version, schema_sha256)`.

---

## Authoring with `hya-bus` `4.0.0` (Native) & `ProcessBus` v2 (JS)

Use the [independent SDK release](native-abi.md#1-get-hya-bundle-sdk) (layout 4, SDK `4.0.0`, exposing `sdk_features`: `"unified_mounts"`, `"invoke_next"`, `"bus_streams"`, `"scoped_bus"`, `"binary_driver"`, `"json_driver"`).

```toml
[dependencies]
hya-bus = { version = "4", path = "../sdk/crates/hya-bus" }
```

### Declare mounts in `bundle.yaml`

Explicit `mounts` declarations replace legacy `ExtensionRegistry (7)` dependencies (now deprecated with `removed_after = "0.70.0"`). Legacy `schema_version: 2` manifests without `mounts` are auto-projected deterministically by the host so existing `v0.6.0` archives continue to load without recompilation.

```yaml
kind: Bundle
schema_version: 2
identity:
  id: acme/semantic-read
  version: "0.2.0"
  publisher: acme
runtime:
  kind: native
  abi_version: 3
  crate_dir: native
  capabilities: [tools, apis]
  optional_interfaces:
    - { interface_id: 16, min_revision: 2 }
resources:
  tools:
    - { id: read, path: tools/read.json, overrides: hya/bare }
mounts:
  exports:
    - point: hya.tool/read
      topology: exclusive
      mode: scoped
      replaces: ["builtin"]
    - point: hya.api/semantic-read
      topology: exclusive
      mode: scoped
  consumes:
    - point: hya.api/workspace-files
      optional: true
```

`replaces` only orders the stack. A native bundle that exports a tool name the host already has must also set `overrides` to that tool's current owner: `hya/bare` for a core tool, or the bundle that replaced it. Without it the bundle refresh fails. The tool runs through its `ToolRegistration`, so list its mount in `bundle.yaml` and do not `mount` it in `describe`.

### Publish, invoke, delegate & stream in Rust

```rust,ignore
use hya_bus::conduit::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, ConduitConfig, DELIVERY_LOSSLESS_ORDERED,
};
use hya_bus::status::STATUS_CLOSED;
use hya_bus::wire::handshake::DescribeResponse;
use hya_bus::{
    CallContext, CallError, MountBuilder, StreamTarget, invoke_next, invoke_point, mount,
    open_stream, requirement_v2,
};

// Call this from BundleAuthor::describe, next to the ToolRegistration for `read`.
// CapabilityProvider::execute serves the mount under handle 10.
fn declare(desc: &mut DescribeResponse) {
    desc.optional.push(requirement_v2());
    mount(
        desc,
        MountBuilder::exclusive("hya.api/semantic-read", 10)
            .scoped_mode()
            .with_streams(),
    );
}

// Invoke a logical mount point (no hardcoded peer bundle ID):
async fn call_workspace(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    // `payload` is JSON such as {"method": "GET", "path": "/files"}.
    let reply = invoke_point(ctx, "hya.api/workspace-files", payload).await?;
    Ok(reply.payload)
}

// In Tool::execute, pass JSON tool input to the next layer (e.g. builtin read):
async fn delegate_read(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    let reply = invoke_next(ctx, payload).await?;
    Ok(reply.payload)
}

// Upload records, end the upload, then read every reply. Read while sending instead
// if the provider answers before the upload ends, or both windows can fill up.
async fn stream_eval(ctx: &CallContext<'_>, upload: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>, CallError> {
    let config = ConduitConfig {
        direction: BUNDLE_TO_HOST,
        delivery_class: DELIVERY_LOSSLESS_ORDERED,
        record_kind: CONDUIT_RECORD_DATA,
        // Zero asks for the host's defaults.
        session_byte_cap: 0,
        global_byte_cap: 0,
        session_record_cap: 0,
        global_record_cap: 0,
    };
    let stream = open_stream(ctx, StreamTarget::Point("loop.eval/verify"), config).await?;
    for (seq, payload) in (1..).zip(upload) {
        // Any session ID but 0.
        stream.send_frame(1, seq, payload).await?;
    }
    stream.send_conduit().close()?;
    let mut replies = Vec::new();
    loop {
        // Session 0 reads the records of every session.
        match stream.recv_batch(0, 16).await {
            Ok(batch) => replies.extend(batch.into_iter().map(|record| record.payload)),
            Err(error) if error.code == STATUS_CLOSED => return Ok(replies),
            Err(error) => return Err(error),
        }
    }
}
```

### Streams

`open_stream` addresses a provider like a call does: by mount point (the active or preferred layer) or by exact contract. The provider must declare stream support. A provider's contract can have only a stream handler. A provider that ties on the contract's mount point holds no layer, so it receives `exact` without `mount_point` and cannot delegate.

- **Acceptance:** The call returns once the provider accepts, within 30 seconds or the caller's remaining deadline if that is shorter. A refusal is `FAILED_PRECONDITION`, a provider without stream support `UNIMPLEMENTED`, and a timeout `DEADLINE_EXCEEDED`.
- **Limits:** Zero in `ConduitConfig` asks for the default, and other values are clamped.

  | Limit | Default | Range |
  | --- | --- | --- |
  | `session_byte_cap` | 1 MiB | 1 KiB to 16 MiB |
  | `session_record_cap` | 256 | 16 to 4096 |
  | `global_byte_cap`, `global_record_cap` | Twice the session limit | Up to 64 MiB and 16384 |

  A record must fit in the session byte limit with its header, and in 12,579,840 bytes when either side is a process. A larger record to or from a process ends only its own stream.
- **Half-close:** Closing the send conduit ends only that direction. Accepted records are still delivered, and the peer then reads `STATUS_CLOSED`, or the end of its iterator in JavaScript. `close()` returning 0 for the send side means that the host accepted the records, not that the peer read them. Closing the receive conduit discards what is queued there. The provider's next reply then fails with `STATUS_CLOSED`, unless the caller has also closed its send conduit. In that case a native provider can keep replying until it has taken the last record from its conduit; replies after that can fail with `STATUS_CLOSED`, so finish handling the records it has already read. `BusStream::close()` closes both.
- **Lifetime:** A stream belongs to the call that opened it. When that call returns or is cancelled, the stream ends at once and may lose records in transit. If the caller had already closed its send conduit, the accepted records get up to 2 seconds to reach the provider. Replies during that time are discarded, and can fail with `STATUS_CLOSED` once a native provider has taken the last record. The session no longer counts as busy, so it can start new turns. The stream also ends at once, even during those 2 seconds, when either generation retires, the session is deleted or its work is cancelled. A caller that must know that its last records arrived should read a reply or the end of the stream before it returns.

### JS sidecar `ProcessBus` v2

JS `mode: process` bundles speak `ProcessBus` v2 over stdio JSON-RPC. They declare mounts in their `initialize` reply and serve streams that the host opens (`bus/stream_open`, `bus/stream_frame`, `bus/stream_credit` and `bus/stream_close`, with a sliding credit window). When a Native bundle streams to or from a JS bundle, `hya-app` bridges host Slab Conduits (`conduit_*_batch`) to JSON-RPC frames transparently.

The host does not yet accept bus calls from a JS bundle. `bus/discover`, `bus/invoke`, `bus/invoke_next` and a `bus/stream_open` sent by the bundle all fail with `-32601`, and so do the adapter's `discover`, `invoke`, `invokeNext` and `openStream`. Mounts cannot change after `initialize`.

With the shared [`ProcessBus` adapter](../../bundle/shared/hya-bus-process/README.md), a bundle serves streams in `streamOpen(stream, params)`:

- **Refuse:** Throw or reject before accepting. A `BusRpcError` sets the error reply, except that code `-32601` means that the bundle does not support streams.
- **Accept:** Call `stream.accept()`, use the stream, or return. Accept explicitly before slow work, because the host waits a limited time.
- **End:** `for await (const frame of stream)` ends when the peer has sent its last frame. `await stream.end()` ends only the bundle's own direction, and `stream.close()` ends both.

On the wire, a `bus/stream_frame` with `"end": true` ends its sender's direction. It carries no payload, has a `seq` one above the highest that its sender has used, and neither uses nor earns credit. A later frame from that sender fails only that stream. `bus/stream_close` ends both directions, and a child that never sends `end` keeps working. Once both directions have ended, the host also sends `bus/stream_close` with code 0. The shared adapter ignores it.

Each side grants the other its credit in frames. The adapter lets the host send 64 frames ahead. The host lets a child send `global_byte_cap` divided by the largest record size, between 1 and 64 frames, so that unread records stay within the stream's byte limit. With the default limits that is 2 frames. To let a child send more small records ahead, lower `session_byte_cap` or raise `global_byte_cap`.

### Payload sizes & fast-path drivers

- `bus::MAX_PAYLOAD` is **16 MiB per request or reply** (0–24 KiB inline in `payload`; > 24 KiB–16 MiB as one `MEDIA_OPAQUE` attachment; > 16 MiB fails with `RESOURCE_EXHAUSTED`).
- `Router::binary_driver` and `Router::json_driver` remain supported on `mode: pure` single-operation drivers for zero-async-dispatch host-task execution.
- `bus::watch(ctx, &accepted, preferred, interval)` polls directory changes on demand (clamped to 100 ms–60 s) within the parent call lifetime.

---

## Policy, CLI, HTTP/gRPC & TUI Control Surfaces

Configure target-level pinning, priorities, pipeline ordering, and cross-bundle route overrides in `[bus]` in `config.toml` (base, then profile, with an optional `$HYA_BUS_POLICY` administrator policy on top; see [Configuration Reference](../reference/configuration.md#bus)). `hya bus inspect`, `hya bus routes`, `hya.v2.Bus` and `/bus` list the routes that the daemon enforces, in precedence order.

- **CLI (`hya bus`):** Inspect and edit mounts from any terminal (`hya bus tree`, `hya bus inspect <mount-point>`, `hya bus conflicts`, `hya bus pin <mount-point> <bundle-id> [--project]`, `hya bus unpin <mount-point> [--project]`, `hya bus order <mount-point> <bundle-id...> [--project]`, `hya bus routes`; see [CLI Reference](../reference/cli.md#hya-bus)).
- **HTTP/gRPC (`hya.v2.Bus`):** `GET /v2/bus/mounts`, `GET /v2/bus/mounts/{point}`, `GET /v2/bus/conflicts`, `POST /v2/bus/policy`, and logical API invocation `ANY /v2/bus/apis/{service}/{path}` + `ANY /v2/sessions/{session}/bus/apis/{service}/{path}` (supporting `?provider=<bundle_id>`). `provider` must be an enabled candidate of that mount. Legacy `/v2/.../bundles/{bundle}/...` routes reach the named bundle, or the owner that replaces it on its `hya.api/<service>` mount (see [Protocol & SDK](protocol-and-sdk.md#bus-control--logical-api-routing-bus)).
- **Interactive TUI (`/bus`):** Opens the domain-grouped mount tree showing Active Owner, Shadowed stack, Pipeline order, Conflict banner, and one-key `p` (`pin`) / `u` (`unpin`) + live reload.
