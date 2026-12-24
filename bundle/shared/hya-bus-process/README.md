# hya-bus process adapter (ProcessBus v2)

The six JavaScript process plugins use the host's protocol v1 transport over stdin and stdout with `ProcessBus` v2 unified mount extensions. The adapter validates request envelopes, separates reverse replies by the absence of a method, and provides first-class helpers for unified mounts and credit-windowed streaming.

## ProcessBus v2 API

- `mountOffer(point, options)` / `declareMounts(offers)`: build normalized `mounts` descriptors for `initialize` responses (`PluginContributionSet.mounts`).

The host does not implement the next four calls yet. They reject with `-32601`.

- `bus.discover(params)`: query available providers on the host bus (`bus/discover`).
- `bus.invoke(params)`: invoke another bundle's logical mount point or typed contract (`bus/invoke`).
- `bus.invokeNext(params)`: delegate down an `ExclusiveStack` mount (`bus/invoke_next`).
- `bus.openStream(params)`: open a credit-windowed bidirectional stream (`bus/stream_open`).

Streams that the host opens work today:

- `streamFrame` / `streamCredit` / `streamClose`: drive a stream (`bus/stream_frame`, `bus/stream_credit`, `bus/stream_close`). The adapter lets the host send 64 frames ahead by default. How many frames the bundle may send ahead is up to the host, and can be as few as 1. `sendFrame` waits for credit.
- `for await (const frame of stream)`: read until the peer ends its direction or closes the stream normally. A close with an error code throws.
- `stream.end()`: end only the bundle's own direction, after its earlier sends. The peer reads to a normal end and can keep sending. `stream.close(code?, reason?)` ends both directions.
- `bus.serve({ streamOpen(stream, params) { ... } })`: serve streams that the host opens. The host gets its reply when the handler decides. To refuse, throw or reject before accepting. A `BusRpcError` sets the error code, message and data of the reply; any other error uses `-32603`. To accept, call `stream.accept()`, use the stream (read, send, grant credit, end or close), or return. Call `accept()` explicitly before slow work that does not use the stream, because the host stops waiting after a limited time. An error after accepting closes the stream with `-32603`.

Use `flushFrame` when a serial stream or shutdown requires a completed write. Return `true` from a request handler to close the reader. When awaiting a reverse capability or bus call, dispatch the asynchronous task and return immediately so the reader can consume the reply. Each direction has its own request IDs (`bus:<n>` is reserved for `ProcessBus` v2 reverse calls).

Edit `process.ts` here. The Anthropic build imports this module directly. Each of the five source-only extras declares a generated `hya-bus.ts` asset so that an extracted package never imports files from its neighbors. Run these commands from the repository root.

```sh
bun bundle/shared/hya-bus-process/sync.ts
bun bundle/shared/hya-bus-process/sync.ts --check
bun run --cwd bundle/builtin/provider-anthropic build
bun bundle/shared/hya-bus-process/smoke.ts
```

To test trusted local archives, unpack the six packages into separate folders named `provider-anthropic`, `disk-inspector`, `jev-model-router`, `model-fallback`, `orchestrator`, and `token-summary`. Pass the parent directory to `smoke.ts`. It starts each process, checks initialization (including `mounts`), a notification and shutdown, interleaves a token-summary reverse request with an incoming request using the same ID, and exercises `ProcessBus` v2 `invoke`, `invokeNext`, credit-windowed `openStream` / `streamFrame`, accepting or refusing a stream in `streamOpen`, and ending one direction.
