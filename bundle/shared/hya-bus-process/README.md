# hya-bus process adapter (ProcessBus v2)

The six JavaScript process plugins use the host's protocol v1 transport over stdin and stdout with full bidirectional `ProcessBus` v2 unified mount extensions. The adapter validates request envelopes, separates reverse replies by the absence of a method, binds per-call `host_capability` tokens via `AsyncLocalStorage`, and provides first-class helpers for unified mounts, symmetric `invokeNext`, `1..16` error fidelity, and dual byte+frame credit-windowed streaming.

## ProcessBus v2 API

- `mountOffer(point, options)` / `declareMounts(offers)`: build normalized `mounts` descriptors for `initialize` responses (`PluginContributionSet.mounts`).
- `bus.discover(params)`: query available providers on the host bus (`bus/discover`).
- `bus.invoke(params)`: invoke another bundle's logical mount point or typed contract (`bus/invoke`) across JS <-> Native, JS <-> JS, `hya.api/*`, and `hya.hook/*`.
- `bus.invokeNext(params)`: delegate down an `ExclusiveStack` mount (`bus/invoke_next`) from `hya.tool/*`, `hya.api/*`, or `<ns>/<op>` layers.
- `bus.openStream(params)`: open a dual byte+frame credit-windowed bidirectional stream (`bus/stream_open`) to a Native or JS provider.
- `currentBusContext()`: inspect the ambient `{ host_capability, session }` bound via `AsyncLocalStorage` during inbound `request`, `invoke`, and `streamOpen` dispatch. All outbound `bus.*` calls attach this context automatically unless explicitly overridden in `params`.
- `BusStatus` / `BusRpcError.fromBusStatus(code, message)` / `err.busStatus`: preserve canonical `1..16` bus status codes across host <-> JS boundaries.

Inbound handlers and streaming:

- `bus.serve({ invoke(params) { ... } })`: serve inbound `bus/invoke` calls non-blocking inside `AsyncLocalStorage`, returning `{ payload?, payload_base64? }`. Omitting `invoke` replies `-32601` so `hya.api/*` bundles using `api/request` keep working seamlessly.
- `streamFrame` / `streamCredit` / `streamClose`: drive a stream (`bus/stream_frame`, `bus/stream_credit`, `bus/stream_close`). Both sides use dual byte + frame flow control: up to 64 frames in flight (`DEFAULT_STREAM_CREDIT`) while bounding in-flight bytes by `DEFAULT_STREAM_BYTE_CREDIT` (2 MiB default, negotiated via `initial_byte_credit` / `byte_credit`). `sendFrame` waits for both frame and byte credit.
- `for await (const frame of stream)`: read until the peer ends its direction or closes the stream normally. A close with an error code throws.
- `stream.end()`: end only the bundle's own direction, after its earlier sends. The peer reads to a normal end and can keep sending. `stream.close(code?, reason?)` ends both directions.
- `bus.serve({ streamOpen(stream, params) { ... } })`: serve streams that the host opens. The host gets its reply when the handler decides. To refuse, throw or reject before accepting. A `BusRpcError` sets the error code, message and data of the reply (`BusRpcError.fromBusStatus` preserves `1..16`); any other error uses `-32603`. To accept, call `stream.accept()`, use the stream (read, send, grant credit, end or close), or return. Call `accept()` explicitly before slow work that does not use the stream, because the host stops waiting after a limited time. An error after accepting closes the stream with `-32603`.

Use `flushFrame` when a serial stream or shutdown requires a completed write. Return `true` from a request handler to close the reader. When awaiting a reverse capability or bus call, dispatch the asynchronous task and return immediately so the reader can consume the reply. Each direction has its own request IDs (`bus:<n>` is reserved for `ProcessBus` v2 reverse calls).

Edit `process.ts` here. The Anthropic build imports this module directly. Each of the five source-only extras declares a generated `hya-bus.ts` asset so that an extracted package never imports files from its neighbors. Run these commands from the repository root.

```sh
bun bundle/shared/hya-bus-process/sync.ts
bun bundle/shared/hya-bus-process/sync.ts --check
bun run --cwd bundle/builtin/provider-anthropic build
bun bundle/shared/hya-bus-process/smoke.ts
```

To test trusted local archives, unpack the six packages into separate folders named `provider-anthropic`, `disk-inspector`, `jev-model-router`, `model-fallback`, `orchestrator`, and `token-summary`. Pass the parent directory to `smoke.ts`. It starts each process, checks initialization (including `mounts`), a notification and shutdown, interleaves a token-summary reverse request with an incoming request using the same ID, and exercises `ProcessBus` v2 `invoke`, `invokeNext`, `AsyncLocalStorage` concurrency, `BusRpcError` `1..16` status fidelity, dual byte+frame credit-windowed streaming, accepting or refusing a stream in `streamOpen`, and ending one direction.
