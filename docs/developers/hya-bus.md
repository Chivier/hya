# hya-bus

**hya-bus** is Hya's unified, D-Bus-style dynamic mount plane across every bundle runtime—Native ABI v3 (`hya-bus` `2.1.0`), JS sidecar processes (`ProcessBus` v2), static declarative resources (`skills`, `agents`, `commands`, `MCP`), and host `Builtin` fallbacks. Every capability mounts into one `BusMountTable` with deterministic multi-mount topologies, explicit conflict reporting, decorator delegation (`bus::invoke_next`), per-call-chain cycle detection, and unified unary + streaming conduits.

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
2. **Extension custom contracts (`<namespace>/<operation>`)** — First segment cannot be `hya` or `host` (e.g. `loop.eval/verify`). Carries `(major, revision, schema_sha256)` contract digests.
3. **Host reverse services (`host.<service>/<method>`)** — `SessionStore`, `BundleStorage`, `TurnRunner`, `ModelCaller`, `EventBus`, `CatalogReader`, `ToolHost`, `ProviderAccounts`, and `Interactions` participate in the same permission and audit model.

### Three Multi-Mount Topologies

| Topology | Mount kinds | Resolution rule |
| --- | --- | --- |
| **`ExclusiveStack`** | `hya.tool/*`, `hya.api/*`, `hya.provider/*`, `hya.oauth/*`, `hya.uri/*`, `hya.driver/*`, `hya.reducer/*`, `<ns>/<op>` | Ordered active stack from highest precedence to lowest: `AdminEnvLock ($HYA_BUS_POLICY) > User [bus.mounts] owner/priority > ScopeTier (Session > Project > Profile > Global > Builtin) > same-tier replaces DAG`. Undeclared same-tier ties **never** guess by alphabetical order or install time: the host emits a `MountConflict` and deterministically falls back to the highest conflict-free lower tier (or freezes as `Conflict` returning `FAILED_PRECONDITION` when no lower tier exists). |
| **`OrderedPipeline`** | `hya.hook/<intercept>`, `hya.rewriter/*`, `hya.post_write/*` | Explicit `[bus.mounts."<point>"].order` wins; otherwise partitioned by `ScopeTier` and ordered via Kahn topological sort over `before` / `after`. Cycles are isolated with diagnostics; unconstrained mutable peers emit `UnlockedPipelineOrder`. |
| **`FanOut`** | `hya.hook/<observe>`, `hya.events/*` | All active, trust-eligible subscribers receive events in parallel over independent conduits without shadowing. |

---

## Decorator Delegation (`invoke_next`) & Effect Ceiling Guard

- **Stack delegation (`bus::invoke_next`):** An `ExclusiveStack` owner handles a call at `stack_cursor = 0` and can delegate downward via `bus::invoke_next(ctx, payload)`. The host advances to `stack_cursor + 1` inside the **same session-pinned snapshot**, inheriting `SessionId`, `call_chain_id`, remaining `deadline_mono_ns`, cancellation token, and approved `ToolCallContext` write-set fences. Once a stack top starts executing, errors or panics propagate to the caller without silent retry against lower layers.
- **Effect Ceiling Guard:** When a restricted or read-only agent (such as `hya-plan` or a child session constrained by `withheld_tools`) resolves `hya.tool/<name>`, the host walks down the `ExclusiveStack` to the first candidate whose static maximum `EffectClass` stays within the agent's ceiling. Over-privileged wrappers are skipped automatically in favor of a compliant lower layer (such as builtin read-only `read`), or hidden with a diagnostic if no layer complies.

---

## Execution Modes, Routes & Cycle Protection

- **Always-on Bus:** `CapabilityDirectory` (`16@2`) is offered to every runtime bundle by default. Within a trusted scope, targets pre-declared in a caller's `bundle.yaml` `mounts.consumes` are allowed automatically; undeclared dynamic probing is denied unless explicitly allowed by `[[bus.routes]]` in `config.toml` (or overridden by `$HYA_BUS_POLICY`).
- **Dual execution modes (`pure` vs `scoped`):**
  - `pure`: Executes with `EXECUTE_ONLY` and supports synchronous C fast paths (`Router::binary_driver` and `Router::json_driver`) for single-operation drivers.
  - `scoped`: Grants a session-scoped `context_token` bounded by the callee's negotiated `grants` and parent write-set fence; durable cross-bundle events use single-use `PreparedEventCapability` offers (`prepared_event_offers` / `prepared_events`).
- **Per-call-chain cycle guard:** Every root invocation allocates a 16-byte `CallChainId` and tracks visited `(instance_id, MountPoint)` hops up to `MAX_BUS_HOPS = 16`. Cycles within the same call chain fail with `STATUS_UNAVAILABLE`; unrelated concurrent sessions invoking two bundles in opposite directions do not block each other.
- **Turn-idle snapshot swap:** Global mount policy and bundle updates hot-reload live into the daemon catalog. Active sessions switch snapshots atomically at turn-idle boundaries (or `/reload`), while `action = "deny"` route revocations take effect immediately before every dispatch.
- **Reducer state takeover:** `Event::Extension` replay stays isolated by `owner_bundle` unless a replacement explicitly mounts `hya.reducer/<namespace>` with matching `(schema_version, schema_sha256)`.

---

## Authoring with `hya-bus` `2.1.0` (Native) & `ProcessBus` v2 (JS)

Use the [independent SDK release](native-abi.md#1-get-hya-bundle-sdk) (layout 4, SDK `2.1.0`, exposing `sdk_features`: `"unified_mounts"`, `"invoke_next"`, `"bus_streams"`, `"scoped_bus"`, `"binary_driver"`, `"json_driver"`).

```toml
[dependencies]
hya-bus = { version = "2.1", path = "../sdk/crates/hya-bus" }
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
mounts:
  exports:
    - point: hya.tool/read
      topology: exclusive
      mode: scoped
      replaces: ["builtin"]
  consumes:
    - point: hya.api/workspace-files
      optional: true
```

### Publish, invoke, delegate & stream in Rust

```rust,ignore
use hya_bus::{
    CallContext, CallError, ConduitConfig, MountBuilder, StreamTarget,
    invoke_next, invoke_point, mount, open_stream,
};

// In BundleAuthor::describe:
mount(
    &mut desc,
    MountBuilder::exclusive("hya.tool/read", 1)
        .scoped_mode()
        .replaces(["builtin"])
        .with_streams(),
);

// Invoke a logical mount point (no hardcoded peer bundle ID):
async fn call_workspace(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    let reply = invoke_point(ctx, "hya.api/workspace-files", payload).await?;
    Ok(reply.payload)
}

// Delegate down the ExclusiveStack to the next active layer (e.g. builtin read):
async fn delegate_read(ctx: &CallContext<'_>, payload: Vec<u8>) -> Result<Vec<u8>, CallError> {
    let reply = invoke_next(ctx, payload).await?;
    Ok(reply.payload)
}

// Open a streaming bus conduit (Native Slab <-> JS ProcessBus credit-windowed stream):
async fn stream_eval(ctx: &CallContext<'_>) -> Result<(), CallError> {
    let _stream = open_stream(ctx, StreamTarget::Point("loop.eval/verify"), ConduitConfig::default()).await?;
    Ok(())
}
```

### JS sidecar `ProcessBus` v2

JS `mode: process` bundles speak `ProcessBus` v2 over stdio JSON-RPC (`bus/offer`, `bus/discover`, `bus/invoke`, `bus/invoke_next`, `bus/stream_open`, `bus/stream_frame`, `bus/stream_credit`, `bus/stream_close` with a 64-frame sliding credit window). When a Native bundle streams to or from a JS bundle, `hya-app` bridges host Slab Conduits (`conduit_*_batch`) to JSON-RPC frames transparently.

### Payload sizes & fast-path drivers

- `bus::MAX_PAYLOAD` is **16 MiB per request or reply** (0–24 KiB inline in `payload`; > 24 KiB–16 MiB as one `MEDIA_OPAQUE` attachment; > 16 MiB fails with `RESOURCE_EXHAUSTED`).
- `Router::binary_driver` and `Router::json_driver` remain supported on `mode: pure` single-operation drivers for zero-async-dispatch host-task execution.
- `bus::watch(ctx, &accepted, preferred, interval)` polls directory changes on demand (clamped to 100 ms–60 s) within the parent call lifetime.

---

## Policy, CLI, HTTP/gRPC & TUI Control Surfaces

Configure target-level pinning, priorities, pipeline ordering, and cross-bundle route overrides in `[bus]` in `config.toml` (layered across base → profile → trusted project `.hya/config.toml` → `.hya/config.local.toml`, with optional `$HYA_BUS_POLICY` administrator lock on top; see [Configuration Reference](../reference/configuration.md#bus)).

- **CLI (`hya bus`):** Inspect and edit mounts from any terminal (`hya bus tree`, `hya bus inspect <mount-point>`, `hya bus conflicts`, `hya bus pin <mount-point> <bundle-id> [--project]`, `hya bus unpin <mount-point> [--project]`, `hya bus order <mount-point> <bundle-id...> [--project]`, `hya bus routes`; see [CLI Reference](../reference/cli.md#hya-bus)).
- **HTTP/gRPC (`hya.v2.Bus`):** `GET /v2/bus/mounts`, `GET /v2/bus/mounts/{point}`, `GET /v2/bus/conflicts`, `POST /v2/bus/policy`, and logical API invocation `ANY /v2/bus/apis/{service}/{path}` + `ANY /v2/sessions/{session}/bus/apis/{service}/{path}` (supporting `?provider=<bundle_id>`). Legacy `/v2/.../bundles/{bundle}/...` routes transparently map through `hya.api/<service>` mount stacks (see [Protocol & SDK](protocol-and-sdk.md#bus-control--logical-api-routing-bus)).
- **Interactive TUI (`/bus`):** Opens the domain-grouped mount tree showing Active Owner, Shadowed stack, Pipeline order, Conflict banner, and one-key `p` (`pin`) / `u` (`unpin`) + live reload.
