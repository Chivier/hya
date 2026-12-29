# hya-bus

Use hya-bus to find a capability, call its active provider or delegate to the next layer. Hya resolves native bundles, JavaScript processes, static resources and built-in tools through one mount table.

[Inspect the bus](#bus-cli) · [Resolve a conflict](#bus-stack) · [Declare mounts](#declare-mounts-in-bundleyaml) · [Rust examples](#publish-invoke-delegate--stream-in-rust) · [ProcessBus v2](#js-sidecar-processbus-v2)

## Unified Mount Model & Namespaces

A **mount point** names a capability independently of the bundle that provides it. For example, inspect `hya.tool/read` to see which provider will handle a file read and which alternatives are available.

```sh
hya bus inspect hya.tool/read
```

<div class="docs-tabs" data-label="Mount namespaces">

<div id="bus-system" data-tab="System">

Hya reserves `hya.<kind>/<target>` for standard capabilities.

- `hya.tool/<name>` (e.g. `hya.tool/read`, `hya.tool/lsp`; `todo` and `rewrite` are reserved and unoverridable)
- `hya.hook/<point>` (e.g. `hya.hook/tool.execute.before`, `hya.hook/chat.params`, `hya.hook/provider.select_account`)
- `hya.api/<service>` (e.g. `hya.api/workspace-files`, `hya.api/agent-channels`, `hya.api/multi-agent`)

<details class="guide-detail">
<summary>Providers, drivers, resources and event topics</summary>

- `hya.provider/<kind>` and `hya.oauth/<kind>`
- `hya.uri/<scheme>` and `hya.driver/<name>` (including `hya.driver/hya.workspace.v1`)
- `hya.reducer/<namespace>`, `hya.rewriter/<id>`, `hya.post_write/<id>`
- `hya.skill/<name>`, `hya.agent/<id>`, `hya.command/<name>`
- `hya.events/<topic>`

</details>

</div>

<div id="bus-custom" data-tab="Contract">

**Extension custom contracts (`<namespace>/<operation>`)** — First segment cannot be `hya` or `host` (e.g. `loop.eval/verify`). Carries `(major, revision, schema_sha256)` contract digests.

For example, the contract `loop.eval/verify` can be selected by [mount point or exact contract](#call-a-mount-point-invoke_point-invoke_point_on).

</div>

<div id="bus-host" data-tab="Host">

**Host reverse services (`host.<service>/<method>`)** — `SessionStore`, `BundleStorage`, `TurnRunner`, `ModelCaller`, `EventBus`, `CatalogReader`, `ToolHost`, `ProviderAccounts`, and `Interactions` participate in the same permission and audit model.

</div>

</div>

### Three Multi-Mount Topologies

A topology determines whether one provider handles a call, several handlers run in sequence, or all subscribers receive an event.

<div class="docs-tabs" data-label="Mount topology">

<div id="bus-stack" data-tab="Stack">

**`ExclusiveStack`** selects one active owner. [Tools have their own priority order](#tools-with-several-providers). Other stacks rank by scope, then by `replaces` within a scope.

`hya.tool/*`, `hya.api/*`, `hya.provider/*`, `hya.oauth/*`, `hya.uri/*`, `hya.driver/*`, `hya.reducer/*`, `<ns>/<op>`

<details class="guide-detail">
<summary>Ties, fallback and frozen mounts</summary>

Each non-tool mount ranks by `ScopeTier` (`Session > Project > Profile > Global > Builtin`), then by `replaces` within a tier. Undeclared ties in the top tier **never** pick a winner by name or install time: the host reports a `MountConflict` and falls back to the highest conflict-free layer below. Without one, the mount freezes as `Conflict` and calls that name no provider return `FAILED_PRECONDITION`. To resolve a conflict, declare `replaces`, or disable or remove all but one of the bundles.

</details>

</div>

<div id="bus-pipeline" data-tab="Pipeline">

**`OrderedPipeline`** runs interceptors, rewriters and post-write normalizers in order.

`hya.hook/<intercept>`, `hya.rewriter/*`, `hya.post_write/*`

<details class="guide-detail">
<summary>Ordering constraints and pipeline cycles</summary>

Grouped by `ScopeTier` (`Session > Project > Profile > Global > Builtin`), then ordered by a Kahn topological sort over `before` / `after`. Cycles emit `PipelineCycle` and their members are skipped at runtime while acyclic peers still run; unconstrained mutable peers emit `UnlockedPipelineOrder`. Intercept hooks (`hya.hook/<point>`), named context rewriters (`hya.rewriter/<id>`), and named post-write normalizers (`hya.post_write/<id>`) all execute in this resolved order. Distinct `hya.rewriter/<id>` and `hya.post_write/<id>` mount points run in deterministic lexicographical order of `<id>`, with no synthetic or privileged default mount ID.

</details>

</div>

<div id="bus-fanout" data-tab="Fan-out">

**`FanOut`** · `hya.hook/<observe>`, `hya.events/*`

All active subscribers receive events in parallel over independent conduits without shadowing.

</div>

</div>

### Tools with several providers

Multiple providers for a tool are valid. The first available provider handles the call. If it cannot start, the next one can serve the request. Once a provider receives the call, Hya keeps its result, including errors.

```sh
hya bus priority read
```

<details class="guide-detail">
<summary>How Hya ranks tools and handles reinstalls</summary>

Bundles can provide a tool with the same name without a conflict. Their order is that of a [fully trusted Project](../reference/configuration.md#the-order-of-a-project), then the user's own order, then project bundles over global ones, any bundle over the built-in tool, and the later installed bundle over the earlier one. An update keeps the place of a bundle. Removing it and installing it again makes it the newest. `replaces` has no effect on tools.

Use `/bus` or `hya bus inspect hya.tool/read` to see active and unavailable providers. `hya bus conflicts` also lists tools with multiple providers.

</details>

## Who can call whom

Every bundle in a session's catalog can discover, call, stream to and delegate to every other one, in the server as well as in the drivers that a command such as `hya goal` launches. Nothing has to be declared or configured.

**Installing a bundle is the trust decision.** An installed bundle can send any payload to its peers and receives what they send to its mounts, which can include transcripts. Install only bundles that may do both. To take one off the bus, disable or remove it.

The bus changes no other check. Tool permissions, project trust, agent effect ceilings, cancellation, deadlines and payload limits apply as before. A project bundle is reachable only from sessions that work in its project.

<details class="guide-detail">
<summary>Legacy policy variables</summary>

`HYA_BUS_POLICY` and `HYA_BUS_DRIVER_POLICY` have no effect any more.

</details>

## Decorator Delegation (`invoke_next`) & Effect Ceiling Guard

- **Stack delegation (`bus::invoke_next`):** The owner of an `ExclusiveStack` layer passes a call to the layer directly below its own, in the **same session-pinned snapshot**. See [Calling and delegating](#calling-and-delegating).

Hya checks the agent’s effect ceiling when selecting a tool. During delegation, a lower layer above that ceiling is refused.

<details class="guide-detail">
<summary>How restricted agents select a provider</summary>

**Effect Ceiling Guard:** When a restricted or read-only agent (such as `hya-plan` or a child session constrained by `withheld_tools`) resolves `hya.tool/<name>`, the host walks down the `ExclusiveStack` to the first candidate whose static maximum `EffectClass` stays within the agent's ceiling. Over-privileged wrappers are skipped automatically in favor of a compliant lower layer (such as builtin read-only `read`), or hidden with a diagnostic if no layer complies.

</details>

## Calling and Delegating

### Call a mount point (`invoke_point`, `invoke_point_on`)

`invoke_point` calls the active owner. `invoke_point_on` can name another provider in the stack. Direct tool execution uses the tool runtime. Calling `hya.tool/<name>` by mount point returns `UNIMPLEMENTED`.

<div class="docs-tabs" data-label="Call targets">

<div id="bus-contract" data-tab="Contracts">

| Mount point | What runs |
| --- | --- |
| `<ns>/<op>` | The provider's contract with the highest `(major, revision)`. `served_by.spec` names it. |
| Exclusive system mount with a `CapabilityProvider` export | `Execute` on the mount's handle, with `mount_point` and `stack_cursor` set and `exact` absent. The reply must leave `exact` absent too. |

**Exact calls:** `bus::invoke` still selects a provider by exact contract, not by its place in the stack. Without a preferred provider, exactly one must offer that contract. If several do, the call returns `FAILED_PRECONDITION`, and the caller must name one. If a raw request also names a mount point, it must be that contract's `<ns>/<op>`, otherwise the call returns `INVALID_ARGUMENT`.

</div>

<div id="bus-api" data-tab="APIs & hooks">

| Mount point | What runs |
| --- | --- |
| Other `hya.api/<service>` | The bundle API. The payload is JSON `{method, path, session?, query?, body?}` and the reply is `{status, body}`. |
| `hya.hook/<point>` | The hook chain. The payload is JSON `{session?, input?}` and the reply is `{output}`. |

**Session:** Only hooks and the JSON bundle API path work without a session. A sessionless call to an `hya.api` mount with its own handler returns `FAILED_PRECONDITION`.

</div>

<div id="bus-unsupported" data-tab="Other mounts">

| Mount point | What runs |
| --- | --- |
| `hya.tool/<name>` | Not callable by mount point (`UNIMPLEMENTED`). |
| Any other exclusive system mount | `UNIMPLEMENTED`. |
| `hya.rewriter/*`, `hya.post_write/*`, `hya.events/*` | `NOT_FOUND`, because they have no exclusive stack. |

</div>

</div>

<details class="guide-detail">
<summary>Self-calls, inaccessible providers and status codes</summary>

- **Own layer:** A bundle cannot call its own layer by mount point, except over the JSON bundle API path.
- **Refusals:** A call by mount point returns `PERMISSION_DENIED` if the caller itself serves it, or a project bundle that the session cannot reach. An exact call or contract stream leaves those providers out, so it returns `NOT_FOUND`.
- **Provider status:** A `CapabilityProvider`'s own status code (1 to 16) reaches the caller unchanged, without its message. Any other code becomes `DATA_LOSS`.

</details>

### Delegate to the next layer (`invoke_next`)

Call `invoke_next` from a running `scoped` layer. The host selects the next layer on the same point and carries over the session, deadline, cancellation and call chain.

<div class="docs-tabs" data-label="Delegation rules">

<div id="bus-position" data-tab="Position">

- **Position:** The host records which layer is running, so the caller does not choose one. `invoke_next` runs the layer directly below it on the same point. A layer reached by exact contract or `invoke_point_on` delegates from its real position, even when it is not the active owner. Tool layers that cannot be called are passed over. Once a layer has received the call, its result stands.
- **Authority:** Owning the running layer is enough.

</div>

<div id="bus-targets" data-tab="Targets">

- **Contracts:** The next layer must offer the exact contract of the current call, including revision and schema digest. The host does not look for a compatible revision.
- **System mounts:** The next layer's `CapabilityProvider` handler runs. An `hya.api` layer without one answers through its bundle API.
- **Tools:** Inside a tool call, the payload is the JSON input of the next layer and the reply payload is its JSON output. `served_by.provider` is `builtin` or a bundle ID. The lower tool runs as a nested call with its own permission check on its own input, its own effect reservation, and before/after hooks. It can delegate further but cannot call other tools. A layer above the agent's effect ceiling is refused, not skipped.

</div>

<div id="bus-errors" data-tab="Errors">

| `invoke_next` status | Cause |
| --- | --- |
| `NOT_FOUND` | The caller is the bottom layer. |
| `UNIMPLEMENTED` | The next layer has no handler or tool for this point. |
| `FAILED_PRECONDITION` | The caller is not serving a mount point, for example a bundle API reached directly over HTTP, or the next layer lacks the exact contract. |
| `PERMISSION_DENIED` | There is no session, the request names another mount point, the next layer is a project bundle that the session cannot reach, or the next tool exceeds the effect ceiling. |
| `INVALID_ARGUMENT` | The payload for a tool or a bundle API is not valid JSON. |
| `UNAVAILABLE` | The chain has a cycle or too many hops, or a generation has retired. |

A failed lower tool keeps its kind, so a refused permission arrives as `PERMISSION_DENIED`. A `CapabilityProvider` layer passes its status through, as in a direct call.

</div>

</div>

<details class="guide-detail">
<summary>Session identity and inherited limits</summary>

**Inherited:** The session, remaining deadline, cancellation and call chain. A `pure` mount gets no session context, so only `scoped` mounts can delegate. The JSON payload for a bundle API layer may omit `session` or repeat the caller's. Any other session is `PERMISSION_DENIED`.

</details>

### Prepared events

A provider mounted as `scoped` can return prepared events from any of these calls. The host turns each one into a single-use grant for the immediate caller. A layer that delegates must offer its own events, because grants are not forwarded. An event always carries the provider's bundle ID.

<details class="guide-detail">
<summary>When a provider can return events</summary>

- A `pure` provider that offers events fails with `DATA_LOSS`. That includes a contract published only with `bus::offer`.
- A bundle API layer keeps its events only with a 2xx status.
- A caller that cannot receive events, such as a driver, gets `FAILED_PRECONDITION` after the provider has run.

</details>

## Execution Modes & Cycle Protection

**Always-on Bus:** `CapabilityDirectory` (`16@2`) is offered to every runtime bundle by default.

<div class="docs-tabs" data-label="Execution mode">

<div id="bus-pure" data-tab="Pure">

`pure`: Executes with `EXECUTE_ONLY` and supports synchronous C fast paths (`Router::binary_driver` and `Router::json_driver`) for single-operation drivers.

</div>

<div id="bus-scoped" data-tab="Scoped">

`scoped`: Grants a session-scoped `context_token` bounded by the callee's negotiated `grants` and parent write-set fence.

</div>

</div>

If a call returns `UNAVAILABLE`, check for a repeated layer or a chain longer than 16 hops.

<details class="guide-detail">
<summary>Cycle detection and hop counting</summary>

**Per-call-chain cycle guard:** One chain follows bus calls through contracts, system mounts, bundle APIs and hooks, with or without a session. A provider instance can appear once per mount point, and a chain has at most 16 hops (`MAX_BUS_HOPS`). A repeated layer or a 17th hop fails with `UNAVAILABLE`. The original caller is not a hop, delegation between tool layers adds none, and a new turn starts a new chain. Unrelated sessions that call two bundles in opposite directions do not block each other.

</details>

<details class="guide-detail">
<summary>Catalog updates and reducer replay</summary>

- **Turn-idle snapshot swap:** Bundle updates hot-reload live into the daemon catalog. Active sessions switch snapshots atomically at turn-idle boundaries (or `/reload`).
- **Reducer state takeover:** `Event::Extension` replay stays isolated by `owner_bundle` unless a replacement explicitly mounts `hya.reducer/<namespace>` with matching `(schema_version, schema_sha256)`.

</details>

## Authoring with `hya-bus` `4.0.1` (Native) & `ProcessBus` v2 (JS)

The Rust dependency below follows the [standalone SDK example](native-abi.md#1-get-hya-bundle-sdk). The SDK release, Native ABI v3 and JavaScript ProcessBus v2 have separate version numbers.

<div class="docs-tabs" data-label="Authoring environment">

<div id="bus-sdk" data-tab="Rust SDK">

Use the [independent SDK release](native-abi.md#1-get-hya-bundle-sdk) (layout 4, SDK `4.0.1`, exposing `sdk_features`: `"unified_mounts"`, `"invoke_next"`, `"bus_streams"`, `"scoped_bus"`, `"binary_driver"`, `"json_driver"`).

```toml
[dependencies]
hya-bus = { version = "4", path = "../sdk/crates/hya-bus" }
```

Adjust the path relative to your `Cargo.toml`. The source checkout used for this guide has `hya-bus` and `hya-bundle-sdk` at `5.0.0`. If using those sources, match the dependency version to that checkout.

</div>

<div id="bus-process" data-tab="JS process">

Use `runtime.kind: js` with `mode: process`. Register the offers in `initialize` and handle inbound calls through the [ProcessBus adapter](#js-sidecar-processbus-v2). See [Sidecar Plugins](plugins-and-hooks.md) for the underlying JSON-RPC transport.

</div>

</div>

### Declare mounts in `bundle.yaml`

Declare the capabilities your bundle **provides** in `mounts.exports`. Calling a peer needs no declaration. The following [manifest](bundles.md#bundleyaml-manifest--descriptors) illustrates two exports. Supply the native implementation and `tools/read.json` separately.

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
    - point: hya.api/semantic-read
      topology: exclusive
      mode: scoped
```

<details class="guide-detail">
<summary>Required exports, aliases and legacy manifests</summary>

Explicit `mounts` declarations replace legacy `ExtensionRegistry (7)` dependencies (now deprecated with `removed_after = "0.70.0"`). Legacy `schema_version: 2` manifests without `mounts` are auto-projected deterministically by the host so existing `v0.6.0` archives continue to load without recompilation.

Bundles that declare explicit `mounts` do not fall back to implicit auto-projection: `mounts.exports` must list the canonical mount point for every declared capability (`hya.tool/<name>`, `hya.hook/<id>`, `hya.skill/<id>`, `hya.command/<id>`, `hya.agent/<id>`, `hya.uri/<scheme>`, `hya.driver/<driver>`, `hya.rewriter/<name>`, `hya.post_write/<name>`, and `hya.api/<service>` derived from the bundle identity basename when APIs are declared), as well as any runtime mount or contract offer emitted by the bundle. Tool `aliases` belong to their already-mounted canonical `hya.tool/<name>` and do not need separate entries in `mounts.exports`. Incomplete explicit `mounts` are rejected at package preparation and install time. A hook point that the bundle itself declares for others to implement (`<bundle-id>:<point>`) is not an export and needs no mount.

</details>

<details class="guide-detail">
<summary>Protected tools and native registration</summary>

Protected tools (`todo`, `rewrite`, and `read`, plus any dynamically registered `protected: true` tool) cannot be aliased in manifest `resources.tools[].aliases` or tool descriptor `aliases`. `todo` and `rewrite` cannot be overridden at all; `read` may be overridden only by a tool whose canonical name is `read` and that sets `overrides: hya/bare` (manifest-level or tool-level), or the host ignores its version. A native tool runs through its `ToolRegistration`, so list its mount in `bundle.yaml` and do not `mount` it in `describe`.

</details>

### Whole-bundle fault isolation

If an already-installed bundle or plugin fails manifest/mount validation, declares a protected tool alias, collides on a canonical tool name, or emits a runtime export missing from its explicit `mounts`, the host isolates that offending source as a whole rather than failing daemon startup or reload. Higher-priority valid sources (ranked by `ScopeTier`, then install time) remain active, a warning is logged, and a `source_isolated` diagnostic appears in `hya bus conflicts`, `hya bus inspect <point>`, `/v2/bus/conflicts`, and `/bus`.

### Publish, invoke, delegate & stream in Rust

These functions belong in a native bundle. Use the shared imports with the example you choose. In a tool handler, pass the lower layer its JSON input. In a capability handler, use its contract payload.

<details class="guide-detail">
<summary>Shared Rust imports</summary>

```rust
use hya_bus::conduit::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, ConduitConfig, DELIVERY_LOSSLESS_ORDERED,
};
use hya_bus::status::STATUS_CLOSED;
use hya_bus::wire::handshake::DescribeResponse;
use hya_bus::{
    CallContext, CallError, MountBuilder, StreamTarget, invoke_next, invoke_point, mount,
    open_stream, requirement_v2,
};
```

</details>

<div class="docs-tabs" data-label="Native examples">

<div id="bus-publish" data-tab="Publish">

```rust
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
```

</div>

<div id="bus-invoke" data-tab="Call">

```rust
// Invoke a logical mount point (no hardcoded peer bundle ID):
async fn call_workspace(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    // `payload` is JSON such as {"method": "GET", "path": "/files"}.
    let reply = invoke_point(ctx, "hya.api/workspace-files", payload).await?;
    Ok(reply.payload)
}
```

</div>

<div id="bus-delegate" data-tab="Delegate">

```rust
// In Tool::execute, pass JSON tool input to the next layer (e.g. builtin read):
async fn delegate_read(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    let reply = invoke_next(ctx, payload).await?;
    Ok(reply.payload)
}
```

</div>

<div id="bus-upload" data-tab="Stream">

This example sends records to `loop.eval/verify` and reads replies after closing the upload. Use concurrent sending and receiving if the peer can reply during upload.

<details class="guide-detail">
<summary>Complete stream_eval function</summary>

```rust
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

</details>

</div>

</div>

### Streams

`open_stream` addresses a provider like a call does: by mount point (the active or preferred layer) or by exact contract. The provider must declare stream support. A provider's contract can have only a stream handler. A provider that ties on the contract's mount point holds no layer, so it receives `exact` without `mount_point` and cannot delegate.

<div class="docs-tabs" data-label="Stream lifecycle">

<div id="bus-open" data-tab="Open">

**Acceptance:** The call returns once the provider accepts, within 30 seconds or the caller's remaining deadline if that is shorter. A refusal is `FAILED_PRECONDITION`, a provider without stream support `UNIMPLEMENTED`, and a timeout `DEADLINE_EXCEEDED`.

</div>

<div id="bus-limits" data-tab="Limits">

**Limits:** Zero in `ConduitConfig` asks for the default, and other values are clamped.

| Limit | Default | Range |
| --- | --- | --- |
| `session_byte_cap` | 1 MiB | 1 KiB to 16 MiB |
| `session_record_cap` | 256 | 16 to 4096 |
| `global_byte_cap`, `global_record_cap` | Twice the session limit | Up to 64 MiB and 16384 |

A record must fit in the session byte limit with its header, and in 12,579,840 bytes when either side is a process. A larger record to or from a process ends only its own stream.

</div>

<div id="bus-close" data-tab="Close">

- **Half-close:** Closing the send conduit ends only that direction. Accepted records are still delivered, and the peer then reads `STATUS_CLOSED`, or the end of its iterator in JavaScript. `close()` returning 0 for the send side means that the host accepted the records, not that the peer read them. Closing the receive conduit discards what is queued there. The provider's next reply then fails with `STATUS_CLOSED`, unless the caller has also closed its send conduit. In that case a native provider can keep replying even after reading the last record (`STATUS_CLOSED` / input EOF); those replies are discarded until the provider closes its send conduit or the stream lifetime ends. `BusStream::close()` closes both.
- **Lifetime:** A stream belongs to the call that opened it. When that call returns or is cancelled, the stream ends at once and may lose records in transit. If the caller had already closed its send conduit, the accepted records get up to 2 seconds to reach the provider. Replies during that drain window—including replies written by a native provider after reading input EOF—are discarded until the provider closes its send conduit or the stream lifetime ends. The session no longer counts as busy, so it can start new turns. The stream also ends at once, even during those 2 seconds, when either generation retires, the session is deleted or its work is cancelled. A caller that must know that its last records arrived should read a reply or the end of the stream before it returns.

</div>

</div>

### JS sidecar `ProcessBus` v2

JavaScript process bundles use JSON-RPC over stdio. The host fixes the mount list at initialization. Use the [shared ProcessBus adapter](../../bundle/shared/hya-bus-process/README.md) to handle calls and streams.

<div class="docs-tabs" data-label="ProcessBus operations">

<div id="bus-unary" data-tab="Unary">

**Unary (`invoke`):** Runs non-blocking inside `AsyncLocalStorage` and returns `{ payload?, payload_base64? }`. Omitting `invoke` replies `-32601`, keeping `api/request` fallback seamless for `hya.api/*` bundles.

**Symmetric `invokeNext`:** JS layers delegate down `ExclusiveStack` identically to Native bundles—inside `tool/call` on `hya.tool/<name>` (with the lower tool's own permissions, effect reservation, effect-ceiling guard, and hooks), inside `api/request` or `bus/invoke` on `hya.api/<service>`, and inside `bus/invoke` on `<ns>/<op>` contracts or exclusive system mounts.

<details class="guide-detail">
<summary>Request IDs, method names and call context</summary>

JS `mode: process` bundles speak full bidirectional `ProcessBus` v2 over stdio JSON-RPC (accepting both numeric `u64` and string `"bus:<n>"` JSON-RPC request IDs). They declare mounts in their `initialize` reply, serve inbound `bus/invoke` and `bus/stream_open` calls, and call back into the host bus via `bus/discover`, `bus/invoke`, `bus/invoke_next`, and `bus/stream_open` across JS <-> Native, JS <-> JS, `hya.api/*`, `hya.hook/*`, and `hya.tool/*` stacks. Mounts cannot change after `initialize`.

**Per-call scoped tokens & `AsyncLocalStorage`:** For every inbound call (`tool/call`, `api/request`, `hook/*`, `bus/invoke`, and `bus/stream_open`), the host mints a single-call (or stream-lifetime) `host_capability` token bound to `(session, call_chain, stack_layer, deadline_mono_ns, cancel)` and revokes it on completion. The shared [`ProcessBus` adapter](../../bundle/shared/hya-bus-process/README.md) binds this context with `AsyncLocalStorage` so concurrent sessions on one sidecar automatically attach their own token to `bus.discover`, `bus.invoke`, `bus.invokeNext`, and `bus.openStream`. Forged or expired tokens fail with `PERMISSION_DENIED`; sessionless calls allow only sessionless `hya.api/*` JSON bundle APIs and `hya.hook/*`.

</details>

</div>

<div id="bus-js-stream" data-tab="Streaming">

- **Refuse (`streamOpen`):** Throw or reject before accepting. A `BusRpcError` sets the error reply (`data.bus_status` preserves `1..16`; `-32601` means unsupported).
- **Accept (`streamOpen`):** Call `stream.accept()`, use the stream, or return. Accept explicitly before slow work, because the host waits a limited time.
- **End:** `for await (const frame of stream)` ends when the peer has sent its last frame. `await stream.end()` ends only the bundle's own direction, and `stream.close()` ends both.

<details class="guide-detail">
<summary>End frames and flow control</summary>

On the wire, a `bus/stream_frame` with `"end": true` ends its sender's direction. It carries no payload, has a `seq` one above the highest that its sender has used, and neither uses nor earns credit. A later frame from that sender fails only that stream. `bus/stream_close` ends both directions, and a child that never sends `end` keeps working. Once both directions have ended, the host also sends `bus/stream_close` with code 0. The shared adapter ignores it.

Streams use **dual byte + frame flow control**: each direction allows up to 64 frames in flight (`initial_credit`) while bounding in-flight bytes by `global_byte_cap` (`initial_byte_credit`, 2 MiB default, replenished via `byte_credit` on `bus/stream_credit`). Up to 64 small frames send without round-trip stalls while large frames respect byte backpressure. Raw peers that omit `initial_byte_credit` remain supported with frame-only credit.

</details>

</div>

<div id="bus-payload" data-tab="Data & errors">

- **Payloads & prepared events:** `payload_base64` carries arbitrary binary bytes losslessly; valid UTF-8 JSON populates `payload`. Calling a Native provider that returns non-empty `prepared_events` fails with `FAILED_PRECONDITION`.
- **Error fidelity (`1..16`):** Host errors attach `data: { bus_status, status_name }` exposed on `BusRpcError.busStatus`. Throwing `BusRpcError.fromBusStatus(N, message)` (for `N` in `1..16`) from `invoke` or `streamOpen` restores `Error::Provider(N)` unchanged to Native and JS callers.

</div>

</div>

### Payload sizes & fast-path drivers

`bus::MAX_PAYLOAD` is **16 MiB per request or reply** (0–24 KiB inline in `payload`; > 24 KiB–16 MiB as one `MEDIA_OPAQUE` attachment; > 16 MiB fails with `RESOURCE_EXHAUSTED`).

<details class="guide-detail">
<summary>Synchronous drivers and directory polling</summary>

- `Router::binary_driver` and `Router::json_driver` remain supported on `mode: pure` single-operation drivers for zero-async-dispatch host-task execution.
- `bus::watch(ctx, &accepted, preferred, interval)` polls directory changes on demand (clamped to 100 ms–60 s) within the parent call lifetime.

</details>

## Inspecting the bus

Start with the mount table, then inspect a single point. Check the active provider and its scope before changing priority.

<div class="docs-tabs" data-label="Inspect the bus">

<div id="bus-cli" data-tab="CLI">

```sh
hya bus tree
hya bus inspect hya.tool/read
hya bus conflicts
```

To inspect the order for a tool, pass its short name to `hya bus priority read`. Add `--session <ID>` to `tree`, `inspect` or `conflicts` to inspect a specific session. See the [CLI reference](../reference/cli.md#hya-bus).

</div>

<div id="bus-tui" data-tab="TUI">

Open `/bus` to browse mount domains, provider order, pipelines and conflict warnings. Changing provider priority affects future calls.

| Key | Action |
| --- | --- |
| `u` / `d` | Move the selected provider up or down. |
| `a` | Restore the default order. |
| `p` | In a fully trusted Project, switch between user and Project scope. |

</div>

<div id="bus-http" data-tab="HTTP & gRPC">

Use [`hya.v2.Bus`](protocol-and-sdk.md#bus-inspection--logical-api-routing-bus) to inspect and update the bus from a client.

| Route | Purpose |
| --- | --- |
| `GET /v2/bus/mounts` | List mount points. |
| `GET /v2/bus/mounts/{point}` | Inspect one mount. |
| `GET /v2/bus/conflicts` | Review diagnostics. |
| `PUT /v2/bus/priority` | Set user or Project tool priority. |

<details class="guide-detail">
<summary>Logical API routes and provider selection</summary>

`ANY /v2/bus/apis/{service}/{path}` and `ANY /v2/sessions/{session}/bus/apis/{service}/{path}` call a logical API, optionally with `?provider=<bundle_id>`, which must be a candidate of that mount and never falls back. Legacy `/v2/.../bundles/{bundle}/...` routes reach the named bundle, or the one that replaces it or ranks above it on its `hya.api/<service>` mount (see [Protocol & SDK](protocol-and-sdk.md#bus-inspection--logical-api-routing-bus)).

</details>

</div>

</div>
