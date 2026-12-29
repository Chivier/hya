//! End-to-end Rust + Bun `ProcessBus` v2 bidirectional RPC, symmetric `invoke_next`,
//! `AsyncLocalStorage` multi-session concurrency, cycle detection, error fidelity,
//! and dual byte+64-frame stream flow control tests.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::*;
use crate::engine::BundleApiCall;
use hya_domain::domain::bundle::ApiMethod;

const JS_TOP: &str = "test/js-top";
const JS_BASE: &str = "test/js-base";
const JS_READER: &str = "test/js-reader";
const CALC_SHA: &str = "0404040404040404040404040404040404040404040404040404040404040404";
const PURE_CALC_SHA: &str = "0505050505050505050505050505050505050505050505050505050505050505";

const PROCESS_TS: &str = include_str!("../../../../../bundle/shared/hya-bus-process/process.ts");

fn js_bundle_catalog(
    id: &str,
    namespace: &str,
    extra_manifest: &str,
    script: &str,
) -> PreparedCatalog {
    let manifest = format!(
        r#"kind: Bundle
schema_version: 2
identity: {{ id: {id}, version: 1.0.0, publisher: test }}
namespace: {namespace}
runtime:
  kind: js
  mode: process
  command: [bun, '${{BUNDLE_ROOT}}/main.ts']
assets:
  - {{ id: main-ts, path: main.ts }}
  - {{ id: process-ts, path: process.ts }}
{extra_manifest}"#
    );
    crate::bundle::prepare::prepare_package(BundleSource::new(
        namespace,
        vec![
            SourceFile::new("bundle.yaml", manifest),
            SourceFile::new("main.ts", script),
            SourceFile::new("process.ts", PROCESS_TS),
        ],
    ))
    .unwrap()
}

fn js_base_catalog() -> PreparedCatalog {
    let extra = format!(
        r#"apis:
  - id: base-api
    method: POST
    scope: session
    path: /base
  - id: global-api
    method: GET
    scope: global
    path: /global
mounts:
  exports:
    - point: hya.api/js-base
      topology: exclusive
      mode: scoped
    - point: hya.api/base-api
      topology: exclusive
      mode: scoped
    - point: hya.api/global-api
      topology: exclusive
      mode: scoped
    - point: hya.api/js-stack
      topology: exclusive
      mode: scoped
    - point: hya.api/js-stream
      topology: exclusive
      mode: scoped
      streams: true
    - point: demo.js/calc
      topology: exclusive
      mode: scoped
      streams: true
      contract:
        namespace: demo.js
        operation: calc
        major: 1
        revision: 1
        schema_sha256: "{CALC_SHA}"
    - point: demo.js/pure_calc
      topology: exclusive
      mode: pure
      contract:
        namespace: demo.js
        operation: pure_calc
        major: 1
        revision: 1
        schema_sha256: "{PURE_CALC_SHA}"
"#
    );
    let script = format!(
        r#"import {{ BusRpcError, ProcessBus, declareMounts, sendFrame }} from "./process";
const bus = new ProcessBus({{ defaultStreamCredit: 64, defaultStreamByteCredit: 4096 }});
const mounts = declareMounts([
  {{ point: "hya.api/js-base", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/base-api", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/global-api", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/js-stack", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/js-stream", topology: "exclusive", mode: "scoped", supports_stream: true }},
  {{
    point: "demo.js/calc",
    topology: "exclusive",
    mode: "scoped",
    supports_stream: true,
    contract: {{
      namespace: "demo.js",
      operation: "calc",
      major: 1,
      revision: 1,
      schema_sha256: "{CALC_SHA}",
    }},
  }},
  {{
    point: "demo.js/pure_calc",
    topology: "exclusive",
    mode: "pure",
    contract: {{
      namespace: "demo.js",
      operation: "pure_calc",
      major: 1,
      revision: 1,
      schema_sha256: "{PURE_CALC_SHA}",
    }},
  }},
]);

async function handleApi(id: unknown, params: any) {{
  if (params.api === "global-api") {{
    sendFrame({{ jsonrpc: "2.0", id, result: {{ status: 200, body: {{ kind: "global", session: params.session ?? null }} }} }});
    return;
  }}
  if (params.api === "base-api") {{
    sendFrame({{ jsonrpc: "2.0", id, result: {{ status: 200, body: {{ kind: "base-api", echo: params.body, session: params.session ?? null }} }} }});
    return;
  }}
  sendFrame({{ jsonrpc: "2.0", id, result: {{ status: 404, body: {{ error: "unknown api" }} }} }});
}}

await bus.serve({{
  invoke: async (params) => {{
    if (
      params.mount_point === "hya.api/js-base" ||
      params.mount_point === "hya.api/base-api" ||
      params.mount_point === "hya.api/global-api"
    ) {{
      // Let these fall back to api/request by returning -32601.
      throw new BusRpcError(-32601, "serve via api/request");
    }}
    if (params.payload_base64 !== undefined) {{
      // Echo binary payload unchanged via payload_base64.
      return {{ payload_base64: params.payload_base64 }};
    }}
    const body = (params.payload ?? {{}}) as Record<string, any>;
    if (params.mount_point === "demo.js/pure_calc") {{
      let nestedStatus: number | null = null;
      try {{
        await bus.invoke({{
          mount_point: "demo.js/calc",
          preferred_provider: "test/js-base",
          payload: {{ n: 1 }},
        }});
      }} catch (err: any) {{
        nestedStatus = err instanceof BusRpcError ? (err.busStatus ?? null) : null;
      }}
      return {{
        payload: {{
          provider: "js-base",
          mode: "pure",
          tripled: (body.n ?? 0) * 3,
          session: params.session ?? null,
          hasSession: params.session !== undefined && params.session !== null,
          nestedStatus,
        }},
      }};
    }}
    if (typeof body.slow_ms === "number") {{
      await new Promise((r) => setTimeout(r, body.slow_ms));
      return {{ payload: {{ provider: "js-base", slow: true }} }};
    }}
    if (typeof body.fail_status === "number") {{
      throw BusRpcError.fromBusStatus(body.fail_status, `js-status-${{body.fail_status}}`);
    }}
    if (body.cycle === true) {{
      // Hop 1 is (js-base, demo.js/calc). Call js-top with cycle_back=true,
      // which calls back into (js-base, demo.js/calc) -> CallChain cycle guard (UNAVAILABLE = 14).
      try {{
        const res = await bus.invoke({{
          mount_point: "demo.js/calc",
          preferred_provider: "test/js-top",
          payload: {{ cycle_back: true }},
        }});
        return {{ payload: res.payload }};
      }} catch (err: any) {{
        return {{ payload: {{ cycle_error: err.busStatus ?? err.code }} }};
      }}
    }}
    if (params.mount_point === "hya.api/js-stack") {{
      return {{ payload: {{ layer: "js-base", seen: body, session: params.session ?? null }} }};
    }}
    return {{ payload: {{ provider: "js-base", doubled: (body.n ?? 0) * 2, session: params.session ?? null }} }};
  }},
  streamOpen: async (stream, params) => {{
    const meta = (params.metadata ?? {{}}) as Record<string, any>;
    if (typeof meta.refuse_status === "number") {{
      throw BusRpcError.fromBusStatus(meta.refuse_status, `stream-refuse-${{meta.refuse_status}}`);
    }}
    if (meta.mode === "var_byte_pause") {{
      const sizes: number[] = [];
      for await (const frame of stream) {{
        const len = frame.payload_base64
          ? Buffer.from(frame.payload_base64, "base64").length
          : 0;
        sizes.push(len);
        // Acknowledge receipt of frame 1 so the sender knows we consumed it
        // and parked on next() with an empty queue before sending frame 2.
        if (sizes.length === 1) {{
          await stream.sendFrame({{ got: len }});
        }}
      }}
      await stream.sendFrame({{ sizes }});
      await stream.end();
      return;
    }}
    let count = 0;
    let totalBytes = 0;
    for await (const frame of stream) {{
      count += 1;
      if (frame.payload_base64) {{
        totalBytes += Buffer.from(frame.payload_base64, "base64").length;
      }} else if (frame.payload !== undefined) {{
        totalBytes += Buffer.byteLength(JSON.stringify(frame.payload));
      }}
    }}
    await stream.sendFrame({{ provider: "js-base", count, totalBytes }});
    await stream.end();
  }},
  request: (frame) => {{
    if (frame.method === "initialize") {{
      sendFrame({{
        jsonrpc: "2.0",
        id: frame.id,
        result: {{
          protocol_version: 1,
          plugin: {{ id: "js-base", version: "1.0.0", kind: "bun" }},
          tools: [],
          hooks: [],
          apis: [
            {{ name: "base-api", description: "base session api" }},
            {{ name: "global-api", description: "base global api" }},
          ],
          mounts,
        }},
      }});
      return;
    }}
    if (frame.method === "api/request") {{
      void handleApi(frame.id, frame.params);
      return;
    }}
    if (frame.method === "shutdown") {{
      sendFrame({{ jsonrpc: "2.0", id: frame.id, result: {{}} }});
      return true;
    }}
    if (frame.id !== undefined) {{
      sendFrame({{ jsonrpc: "2.0", id: frame.id, error: {{ code: -32601, message: "unknown" }} }});
    }}
  }},
}});
"#
    );
    js_bundle_catalog(JS_BASE, "js-base", &extra, &script)
}

fn js_top_catalog() -> PreparedCatalog {
    let native_norm_sha = hex::encode(&contract::spec(1).schema_sha256);
    let extra = format!(
        r#"apis:
  - id: driver
    method: POST
    scope: session
    path: /run
  - id: global-driver
    method: POST
    scope: global
    path: /global-run
mounts:
  exports:
    - point: hya.api/js-top
      topology: exclusive
      mode: scoped
    - point: hya.api/driver
      topology: exclusive
      mode: scoped
    - point: hya.api/global-driver
      topology: exclusive
      mode: scoped
    - point: hya.api/js-stack
      topology: exclusive
      mode: scoped
      replaces: [test/js-base]
    - point: demo.js/calc
      topology: exclusive
      mode: scoped
      replaces: [test/js-base]
      contract:
        namespace: demo.js
        operation: calc
        major: 1
        revision: 1
        schema_sha256: "{CALC_SHA}"
"#
    );
    let script = format!(
        r#"import {{ BusRpcError, ProcessBus, currentBusContext, declareMounts, sendFrame }} from "./process";
const bus = new ProcessBus({{ defaultStreamCredit: 64, defaultStreamByteCredit: 4096 }});
const CALC_SPEC = {{
  namespace: "demo.js",
  operation: "calc",
  major: 1,
  revision: 1,
  schema_sha256: "{CALC_SHA}",
}};
const PURE_CALC_SPEC = {{
  namespace: "demo.js",
  operation: "pure_calc",
  major: 1,
  revision: 1,
  schema_sha256: "{PURE_CALC_SHA}",
}};
const NATIVE_NORM_SPEC = {{
  namespace: "test/text",
  operation: "normalize",
  major: 1,
  revision: 1,
  schema_sha256: "{native_norm_sha}",
}};
const mounts = declareMounts([
  {{ point: "hya.api/js-top", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/driver", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/global-driver", topology: "exclusive", mode: "scoped" }},
  {{ point: "hya.api/js-stack", topology: "exclusive", mode: "scoped", replaces: ["test/js-base"] }},
  {{
    point: "demo.js/calc",
    topology: "exclusive",
    mode: "scoped",
    replaces: ["test/js-base"],
    contract: CALC_SPEC,
  }},
]);

async function runAction(params: any): Promise<any> {{
  const body = params.body ?? {{}};
  const action = body.action;
  if (action === "discover_all") {{
    const nativeContract = await bus.discover({{ accept: [NATIVE_NORM_SPEC] }});
    const jsContract = await bus.discover({{ accept: [CALC_SPEC] }});
    const apiPoint = await bus.discover({{ mount_point: "hya.api/bus-a" }});
    return {{ nativeContract, jsContract, apiPoint }};
  }}
  if (action === "invoke_native_contract") {{
    const res = await bus.invoke({{
      exact: NATIVE_NORM_SPEC,
      preferred_provider: "test/bus-a",
      payload_base64: Buffer.from("  hi native  ").toString("base64"),
    }});
    return {{
      provider: res.served_by.provider,
      text: res.payload_base64 ? Buffer.from(res.payload_base64, "base64").toString("utf8") : res.payload,
    }};
  }}
  if (action === "invoke_native_prepared_events") {{
    try {{
      await bus.invoke({{ mount_point: "hya.api/offered", payload: {{ offer: params.session }} }});
      return {{ error: null }};
    }} catch (err: any) {{
      return {{ code: err.code, busStatus: err.busStatus ?? null }};
    }}
  }}
  if (action === "invoke_js_binary") {{
    const raw = Buffer.from([0, 255, 1, 254, 42, 128]);
    const res = await bus.invoke({{
      mount_point: "demo.js/calc",
      preferred_provider: "test/js-base",
      payload_base64: raw.toString("base64"),
    }});
    return {{
      provider: res.served_by.provider,
      bytes: res.payload_base64 ? Array.from(Buffer.from(res.payload_base64, "base64")) : null,
    }};
  }}
  if (action === "invoke_js_api_fallback") {{
    const res = await bus.invoke({{
      mount_point: "hya.api/base-api",
      payload: {{ method: "POST", path: "/base", session: params.session, body: {{ hi: 7 }} }},
    }});
    return res;
  }}
  if (action === "invoke_pure_contract") {{
    const res = await bus.invoke({{
      exact: PURE_CALC_SPEC,
      payload: {{ n: body.n ?? 7 }},
    }});
    return res;
  }}
  if (action === "session_binding_checks") {{
    const captureStatus = async (fn: () => Promise<unknown>): Promise<number | null> => {{
      try {{
        await fn();
        return null;
      }} catch (err: any) {{
        return err instanceof BusRpcError ? (err.busStatus ?? null) : null;
      }}
    }};
    const targetSession = body.target_session;
    const spoofApiStatus = await captureStatus(() =>
      bus.invoke({{
        mount_point: "hya.api/base-api",
        payload: {{ method: "POST", path: "/base", session: targetSession, body: {{ spoof: true }} }},
      }}),
    );
    const spoofCanonicalApiStatus = await captureStatus(() =>
      bus.invoke({{
        mount_point: "hya.api/js-base",
        payload: {{ method: "POST", path: "/base", session: targetSession, body: {{ spoof: true }} }},
      }}),
    );
    const spoofHookStatus = await captureStatus(() =>
      bus.invoke({{
        mount_point: "hya.hook/tool.execute.before",
        payload: {{ session: targetSession, input: {{ spoof: true }} }},
      }}),
    );
    if (body.sessionless === true) {{
      const globalApi = await bus.invoke({{
        mount_point: "hya.api/global-api",
        payload: {{ method: "GET", path: "/global" }},
      }});
      return {{ spoofApiStatus, spoofCanonicalApiStatus, spoofHookStatus, globalApi }};
    }}
    const inheritedSessionApi = await bus.invoke({{
      mount_point: "hya.api/base-api",
      payload: {{ method: "POST", path: "/base", body: {{ inherited: true }} }},
    }});
    const omittedGlobalApi = await bus.invoke({{
      mount_point: "hya.api/global-api",
      payload: {{ method: "GET", path: "/global" }},
    }});
    return {{
      spoofApiStatus,
      spoofCanonicalApiStatus,
      spoofHookStatus,
      inheritedSessionApi,
      omittedGlobalApi,
    }};
  }}
  if (action === "invoke_error_roundtrip") {{
    const results: Array<[number, number | undefined]> = [];
    for (let code = 1; code <= 16; code += 1) {{
      try {{
        await bus.invoke({{
          mount_point: "demo.js/calc",
          preferred_provider: "test/js-base",
          payload: {{ fail_status: code }},
        }});
        results.push([code, undefined]);
      }} catch (err: any) {{
        results.push([code, err instanceof BusRpcError ? err.busStatus : undefined]);
      }}
    }}
    return {{ results }};
  }}
  if (action === "invoke_js_to_native_layer") {{
    const res = await bus.invoke({{
      mount_point: "hya.api/layered",
      payload: {{}},
    }});
    return res;
  }}
  if (action === "cycle_check") {{
    return await bus.invoke({{
      mount_point: "demo.js/calc",
      preferred_provider: "test/js-base",
      payload: {{ cycle: true }},
    }});
  }}
  if (action === "forged_token") {{
    try {{
      await bus.invoke({{
        mount_point: "hya.api/global-api",
        host_capability: "forged-not-issued-by-host",
        payload: {{ method: "GET", path: "/global" }},
      }});
      return {{ error: null }};
    }} catch (err: any) {{
      return {{ code: err.code, busStatus: err.busStatus ?? null }};
    }}
  }}
  if (action === "sessionless_rules") {{
    // Called on global-driver (sessionless token):
    // 1) discover + invoke on sessionless hya.api/global-api succeeds
    const discApi = await bus.discover({{ mount_point: "hya.api/global-api" }});
    const callApi = await bus.invoke({{
      mount_point: "hya.api/global-api",
      payload: {{ method: "GET", path: "/global" }},
    }});
    // 2) contract invoke without session must be denied (PERMISSION_DENIED = 7)
    let contractStatus: number | null = null;
    try {{
      await bus.invoke({{ exact: CALC_SPEC, preferred_provider: "test/js-base", payload: {{ n: 1 }} }});
    }} catch (err: any) {{
      contractStatus = err.busStatus ?? null;
    }}
    // 3) openStream without session must be denied (PERMISSION_DENIED = 7)
    let streamStatus: number | null = null;
    try {{
      await bus.openStream({{ mount_point: "hya.api/js-stream" }});
    }} catch (err: any) {{
      streamStatus = err.busStatus ?? null;
    }}
    return {{ discApi, callApi, contractStatus, streamStatus }};
  }}
  if (action === "concurrent_als") {{
    const delayMs = body.delay_ms ?? 25;
    await new Promise((r) => setTimeout(r, delayMs));
    const ambient = currentBusContext();
    // Omit host_capability & session — must automatically attach this call's ALS context!
    const res = await bus.invoke({{
      mount_point: "hya.api/js-stack",
      preferred_provider: "test/js-base",
      payload: {{ tag: body.tag }},
    }});
    // Spoofing a different session must be refused with PERMISSION_DENIED (7).
    let spoofStatus: number | null = null;
    if (body.other_session) {{
      try {{
        await bus.invoke({{
          mount_point: "hya.api/js-stack",
          preferred_provider: "test/js-base",
          session: body.other_session,
          payload: {{ tag: "spoof" }},
        }});
      }} catch (err: any) {{
        spoofStatus = err.busStatus ?? null;
      }}
    }}
    return {{
      ambientSession: ambient?.session ?? null,
      seenSession: (res.payload as any)?.session ?? null,
      spoofStatus,
    }};
  }}
  if (action === "stream_to_native") {{
    const stream = await bus.openStream({{
      mount_point: "hya.api/stream",
      initial_credit: 64,
      initial_byte_credit: 262144,
      metadata: {{ mode: "echo" }},
    }});
    // Burst 64 small frames before reading any reply — proves no 2-frame stall!
    for (let i = 1; i <= 64; i += 1) {{
      await stream.sendFrame(undefined, {{ payload_base64: Buffer.from(`n-${{i}}`).toString("base64") }});
    }}
    await stream.end();
    const replies: string[] = [];
    for await (const frame of stream) {{
      replies.push(Buffer.from(frame.payload_base64 ?? "", "base64").toString("utf8"));
    }}
    return {{ count: replies.length, first: replies[0], last: replies[replies.length - 1] }};
  }}
  if (action === "stream_to_js") {{
    const stream = await bus.openStream({{
      mount_point: "hya.api/js-stream",
      initial_credit: 64,
      initial_byte_credit: 4096,
      metadata: {{}},
    }});
    // First burst 64 tiny 8-byte frames (= 512 bytes) without stall.
    const small = Buffer.alloc(8, 0x61).toString("base64");
    for (let i = 0; i < 64; i += 1) {{
      await stream.sendFrame(undefined, {{ payload_base64: small }});
    }}
    // Then send 6 large 1024-byte frames (> 4096-byte window), exercising byte backpressure & replenish!
    const large = Buffer.alloc(1024, 0x62).toString("base64");
    for (let i = 0; i < 6; i += 1) {{
      await stream.sendFrame(undefined, {{ payload_base64: large }});
    }}
    await stream.end();
    const replies: any[] = [];
    for await (const frame of stream) {{
      replies.push(
        frame.payload_base64
          ? JSON.parse(Buffer.from(frame.payload_base64, "base64").toString("utf8"))
          : frame.payload,
      );
    }}
    return {{ replies }};
  }}
  if (action === "stream_var_byte_and_dup_id") {{
    // 1) Variable-size byte-credit deadlock regression on js-base's 4096B window:
    //    caller requests 8192B (4048B record limit >= 3500B), js-base advertises
    //    4096B byte window (threshold = 1024B). Send 900B (< 1024B), wait until
    //    js-base consumes it and parks on empty queue, then send 3500B (<= 4096B).
    const stream = await bus.openStream({{
      stream_id: "dup-check-stream",
      mount_point: "hya.api/js-stream",
      initial_credit: 64,
      initial_byte_credit: 8192,
      metadata: {{ mode: "var_byte_pause" }},
    }});
    // 2) Duplicate active stream_id must be rejected immediately with INVALID_ARGUMENT (3).
    let dupStatus: number | null = null;
    try {{
      await bus.openStream({{
        stream_id: "dup-check-stream",
        mount_point: "hya.api/js-stream",
        initial_credit: 64,
        initial_byte_credit: 8192,
        metadata: {{}},
      }});
    }} catch (err: any) {{
      dupStatus = err instanceof BusRpcError ? (err.busStatus ?? null) : null;
    }}
    const iter = stream[Symbol.asyncIterator]();
    await stream.sendFrame(undefined, {{ payload_base64: Buffer.alloc(900, 0x41).toString("base64") }});
    const ack = await iter.next();
    // Wait briefly so js-base is parked on `for await` with an empty queue.
    await new Promise((r) => setTimeout(r, 20));
    await stream.sendFrame(undefined, {{ payload_base64: Buffer.alloc(3500, 0x42).toString("base64") }});
    await stream.end();
    const summary = await iter.next();
    const end = await iter.next();
    const decode = (f: any) =>
      f?.payload_base64
        ? JSON.parse(Buffer.from(f.payload_base64, "base64").toString("utf8"))
        : f?.payload;
    return {{
      dupStatus,
      ack: decode(ack.value),
      summary: decode(summary.value),
      ended: end.done === true,
    }};
  }}
  return {{ error: `unknown action ${{action}}` }};
}}

await bus.serve({{
  invoke: async (params) => {{
    if (
      params.mount_point === "hya.api/js-top" ||
      params.mount_point === "hya.api/driver" ||
      params.mount_point === "hya.api/global-driver"
    ) {{
      throw new BusRpcError(-32601, "serve via api/request");
    }}
    const body = (params.payload ?? {{}}) as Record<string, any>;
    if (body.cycle_back === true) {{
      try {{
        await bus.invoke({{
          mount_point: "demo.js/calc",
          preferred_provider: "test/js-base",
          payload: {{ ping: true }},
        }});
        return {{ payload: {{ cycle_error: null }} }};
      }} catch (err: any) {{
        return {{ payload: {{ cycle_error: err.busStatus ?? err.code }} }};
      }}
    }}
    if (body.delegate === true) {{
      const lower = await bus.invokeNext({{ payload: body }});
      return {{ payload: {{ wrapped_by: "js-top", lower: lower.payload, lower_provider: lower.served_by.provider }} }};
    }}
    return {{ payload: {{ provider: "js-top", echo: body }} }};
  }},
  request: (frame) => {{
    if (frame.method === "initialize") {{
      sendFrame({{
        jsonrpc: "2.0",
        id: frame.id,
        result: {{
          protocol_version: 1,
          plugin: {{ id: "js-top", version: "1.0.0", kind: "bun" }},
          tools: [],
          hooks: [],
          apis: [
            {{ name: "driver", description: "session test driver" }},
            {{ name: "global-driver", description: "global test driver" }},
          ],
          mounts,
        }},
      }});
      return;
    }}
    if (frame.method === "api/request") {{
      void runAction(frame.params).then(
        (res) => sendFrame({{ jsonrpc: "2.0", id: frame.id, result: {{ status: 200, body: res }} }}),
        (err) => sendFrame({{ jsonrpc: "2.0", id: frame.id, result: {{ status: 500, body: {{ error: String(err) }} }} }}),
      );
      return;
    }}
    if (frame.method === "shutdown") {{
      sendFrame({{ jsonrpc: "2.0", id: frame.id, result: {{}} }});
      return true;
    }}
    if (frame.id !== undefined) {{
      sendFrame({{ jsonrpc: "2.0", id: frame.id, error: {{ code: -32601, message: "unknown" }} }});
    }}
  }},
}});
"#
    );
    js_bundle_catalog(JS_TOP, "js-top", &extra, &script)
}

fn js_reader_catalog() -> PreparedCatalog {
    let manifest = format!(
        r#"kind: Bundle
schema_version: 2
identity: {{ id: {JS_READER}, version: 1.0.0, publisher: test }}
namespace: js-reader
runtime:
  kind: js
  mode: process
  command: [bun, '${{BUNDLE_ROOT}}/main.ts']
resources:
  tools:
    - {{ id: js_grep, path: grep.json, aliases: [grep] }}
assets:
  - {{ id: main-ts, path: main.ts }}
  - {{ id: process-ts, path: process.ts }}
"#
    );
    let tool_json = r#"{
  "schema_version": 2,
  "name": "js_grep",
  "description": "JS wrapper over builtin grep",
  "permission": "read_only",
  "parameters": {
    "type": "object",
    "properties": {
      "pattern": { "type": "string" },
      "lower": { "type": "object" },
      "on": { "type": "string" },
      "detached": { "type": "boolean" },
      "check_detached": { "type": "boolean" }
    }
  }
}"#;
    let script = r#"import { BusRpcError, ProcessBus, sendFrame } from "./process";
const bus = new ProcessBus();
let detachedPromise: Promise<{ status: number | string }> | null = null;

async function handleTool(id: unknown, params: any) {
  const input = params.input ?? {};
  if (input.detached === true) {
    detachedPromise = bus
      .invoke({
        mount_point: "demo.js/calc",
        preferred_provider: "test/js-base",
        payload: { slow_ms: 15000 },
      })
      .then(
        () => ({ status: "ok" }),
        (err: any) => ({ status: err instanceof BusRpcError ? (err.busStatus ?? err.code) : String(err) }),
      );
    // Give the reverse bus/invoke a moment to be accepted by the host before returning.
    await new Promise((r) => setTimeout(r, 100));
    sendFrame({
      jsonrpc: "2.0",
      id,
      result: { ok: true, output: { below: { launched: true } } },
    });
    return;
  }
  if (input.check_detached === true) {
    const outcome = detachedPromise ? await detachedPromise : { status: "missing" };
    sendFrame({
      jsonrpc: "2.0",
      id,
      result: { ok: true, output: { below: outcome } },
    });
    return;
  }
  const nextInput = input.lower ?? { pattern: input.pattern };
  try {
    const res = await bus.invokeNext({
      ...(input.on ? { mount_point: input.on } : {}),
      payload: nextInput,
    });
    sendFrame({
      jsonrpc: "2.0",
      id,
      result: { ok: true, output: { below: { provider: res.served_by.provider, payload: res.payload } } },
    });
  } catch (err: any) {
    const status = err instanceof BusRpcError ? err.busStatus : undefined;
    sendFrame({
      jsonrpc: "2.0",
      id,
      result: { ok: true, output: { below: { error: status ?? err.code, message: err.message } } },
    });
  }
}

await bus.serve({
  request: (frame) => {
    if (frame.method === "initialize") {
      sendFrame({
        jsonrpc: "2.0",
        id: frame.id,
        result: {
          protocol_version: 1,
          plugin: { id: "js-reader", version: "1.0.0", kind: "bun" },
          tools: [
            {
              name: "js_grep",
              description: "JS wrapper over builtin grep",
              inputSchema: { type: "object" },
              effects: { effect_class: "read_only" },
            },
          ],
          hooks: [],
        },
      });
      return;
    }
    if (frame.method === "tool/call") {
      void handleTool(frame.id, frame.params);
      return;
    }
    if (frame.method === "shutdown") {
      sendFrame({ jsonrpc: "2.0", id: frame.id, result: {} });
      return true;
    }
    if (frame.id !== undefined) {
      sendFrame({ jsonrpc: "2.0", id: frame.id, error: { code: -32601, message: "unknown" } });
    }
  },
});
"#;
    crate::bundle::prepare::prepare_package(BundleSource::new(
        "js-reader",
        vec![
            SourceFile::new("bundle.yaml", manifest),
            SourceFile::new("grep.json", tool_json),
            SourceFile::new("main.ts", script),
            SourceFile::new("process.ts", PROCESS_TS),
        ],
    ))
    .unwrap()
}

struct OfficialAgentReader {
    inner: hya_bundle_registry::BundleRegistry,
    official_id: String,
}

#[async_trait::async_trait]
impl crate::app::installed_source::RegistryRead for OfficialAgentReader {
    async fn generation(&self) -> anyhow::Result<u64> {
        Ok(self.inner.generation().await?)
    }

    async fn verified_profile(
        &self,
        profile: &str,
    ) -> anyhow::Result<crate::app::installed_source::VerifiedRegistrySnapshot> {
        let mut snap = self.inner.verified_profile(profile).await?;
        for b in &mut snap.bundles {
            if b.bundle().identity().id == self.official_id {
                let mut cloned = (**b).clone();
                cloned.set_verified_trust(crate::bundle::TrustTier::Official);
                *b = Arc::new(cloned);
            }
        }
        Ok(snap)
    }
}

fn full_agent_only_catalog() -> PreparedCatalog {
    crate::bundle::prepare::prepare_package(BundleSource::new(
        "driver-agent",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity: { id: test/host-peer, version: 1.0.0, publisher: test }
tool_plane: full
default_agent: build
agents: [{ id: build, role: main, prompt: build.md }]
"#,
            ),
            SourceFile::new("build.md", "Follow the user's request."),
        ],
    ))
    .unwrap()
}

async fn setup_with_agent(
    agent_cat: PreparedCatalog,
    official_agent: bool,
    bundles: Vec<PreparedCatalog>,
    scripts: Vec<Vec<FakeStep>>,
) -> Fixture {
    let f = Fixture::build_inner(scripts, false, false, Vec::new(), None).await;
    let path = f._dir.path().join("registry.sqlite3");
    let registry = test_registry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let source = if official_agent {
        let reader = test_registry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        crate::app::installed_source::InstalledSource::reader(Arc::new(OfficialAgentReader {
            inner: reader,
            official_id: agent_cat.bundle().identity().id.clone(),
        }))
    } else {
        test_registry::source(path)
    };
    let refresh = InstalledBundleRefresh::new(source)
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone());
    // Install and start bundles incrementally so parallel Bun launches do not
    // contend with each other for the 5s initialize budget under heavy disk load.
    for (idx, catalog) in [agent_cat].into_iter().chain(bundles).enumerate() {
        install_host_peer(&registry, &catalog, idx as u8 + 1).await;
        assert!(
            refresh
                .refresh_explicit(&f.engine.runtime_registry())
                .await
                .unwrap()
        );
    }
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    f
}

async fn setup(bundles: Vec<PreparedCatalog>, scripts: Vec<Vec<FakeStep>>) -> Fixture {
    setup_with_agent(agent_only_catalog(), false, bundles, scripts).await
}

async fn call_driver(f: &Fixture, session: Option<SessionId>, action: &str, extra: Value) -> Value {
    let mut body = extra;
    body.as_object_mut()
        .unwrap()
        .insert("action".into(), json!(action));
    let (path, bundle) = if session.is_some() {
        ("/run", JS_TOP)
    } else {
        ("/global-run", JS_TOP)
    };
    let out = f
        .engine
        .invoke_bundle_api(BundleApiCall {
            bundle: bundle.into(),
            method: ApiMethod::Post,
            session,
            path: path.into(),
            query: Default::default(),
            body,
        })
        .await
        .unwrap();
    assert_eq!(out.status, 200, "action={action} body={}", out.body);
    out.body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_process_v2_bidirectional_rpc_contracts_errors_and_cycles() {
    let f = setup(
        vec![
            prepare("client", "drivers"),
            prepare("a", "apis, hooks"),
            prepare("layer", "apis, tools"),
            js_base_catalog(),
            js_top_catalog(),
        ],
        Vec::new(),
    )
    .await;

    // 1) JS -> Native & JS -> JS discover.
    let disc = call_driver(&f, Some(f.root), "discover_all", json!({})).await;
    assert_eq!(
        disc["nativeContract"]["matches"][0]["provider"], "test/bus-a",
        "{disc}"
    );
    assert_eq!(
        disc["jsContract"]["matches"][0]["provider"], JS_BASE,
        "{disc}"
    );
    assert_eq!(
        disc["apiPoint"]["matches"][0]["provider"], "test/bus-layer",
        "{disc}"
    );
    assert_eq!(
        disc["apiPoint"]["matches"][1]["provider"], "test/bus-a",
        "{disc}"
    );

    // 2) JS -> Native contract invoke.
    let nat = call_driver(&f, Some(f.root), "invoke_native_contract", json!({})).await;
    assert_eq!(
        nat,
        json!({ "provider": "test/bus-a", "text": "hi native" })
    );

    // 3) JS -> Native provider returning prepared_events -> FAILED_PRECONDITION (9).
    let prep = call_driver(&f, Some(f.root), "invoke_native_prepared_events", json!({})).await;
    assert_eq!(prep["busStatus"], STATUS_FAILED_PRECONDITION, "{prep}");

    // 4) JS -> JS arbitrary binary payload_base64 round-trip.
    let bin = call_driver(&f, Some(f.root), "invoke_js_binary", json!({})).await;
    assert_eq!(
        bin,
        json!({ "provider": JS_BASE, "bytes": [0, 255, 1, 254, 42, 128] })
    );

    // 5) JS -> JS api/request fallback when target returns -32601 on bus/invoke.
    let api_fb = call_driver(&f, Some(f.root), "invoke_js_api_fallback", json!({})).await;
    assert_eq!(api_fb["served_by"]["provider"], JS_BASE, "{api_fb}");
    assert_eq!(api_fb["payload"]["status"], 200, "{api_fb}");
    assert_eq!(api_fb["payload"]["body"]["echo"], json!({ "hi": 7 }));

    // 6) Bidirectional 1..=16 error fidelity (JS -> Host -> JS).
    let errs = call_driver(&f, Some(f.root), "invoke_error_roundtrip", json!({})).await;
    let want: Vec<Value> = (1..=16).map(|c| json!([c, c])).collect();
    assert_eq!(errs["results"], Value::Array(want), "{errs}");

    // 7) JS -> Native layer delegation (js-top -> test/bus-layer -> invoke_next -> test/bus-a).
    let layered = call_driver(&f, Some(f.root), "invoke_js_to_native_layer", json!({})).await;
    assert_eq!(
        layered["served_by"]["provider"], "test/bus-layer",
        "{layered}"
    );
    assert_eq!(
        layered["payload"]["below"]["provider"], "test/bus-a",
        "{layered}"
    );

    // 8) Cycle detection: js-top -> js-base -> js-top rejected with UNAVAILABLE (14).
    let cyc = call_driver(&f, Some(f.root), "cycle_check", json!({})).await;
    assert_eq!(cyc["payload"]["cycle_error"], STATUS_UNAVAILABLE, "{cyc}");

    // 9) Forged host_capability token rejected with PERMISSION_DENIED (7).
    let forged = call_driver(&f, Some(f.root), "forged_token", json!({})).await;
    assert_eq!(forged["busStatus"], STATUS_PERMISSION_DENIED, "{forged}");

    // 10) Sessionless token allows sessionless hya.api/* but denies contracts & streams.
    let global = call_driver(&f, None, "sessionless_rules", json!({})).await;
    assert_eq!(
        global["discApi"]["matches"][0]["provider"], JS_BASE,
        "{global}"
    );
    assert_eq!(global["callApi"]["payload"]["status"], 200, "{global}");
    assert_eq!(
        global["callApi"]["payload"]["body"]["kind"], "global",
        "{global}"
    );
    assert_eq!(
        global["contractStatus"], STATUS_PERMISSION_DENIED,
        "{global}"
    );
    assert_eq!(global["streamStatus"], STATUS_PERMISSION_DENIED, "{global}");

    // 11) Native -> JS inbound bus/invoke + symmetric JS bus.invokeNext on hya.api/* & <ns>/<op>.
    let native_driver = f
        .engine
        .runtime_registry()
        .native_driver("test/bus-client:normalize")
        .unwrap();
    let report = native_driver
        .run(
            DriverRequest {
                session: f.root,
                agent: None,
                model: None,
                workdir: f._dir.path().into(),
                args: json!({
                    "point": "hya.api/js-stack",
                    "payload": { "delegate": true, "from": "native" }
                }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let native_reply: Value = serde_json::from_str(&report.stdout).unwrap();
    assert_eq!(native_reply["provider"], JS_TOP, "{native_reply}");
    let inner: Value = serde_json::from_str(native_reply["payload"].as_str().unwrap()).unwrap();
    assert_eq!(inner["lower_provider"], JS_BASE, "{inner}");
    assert_eq!(inner["lower"]["seen"]["from"], "native", "{inner}");

    let contract_report = native_driver
        .run(
            DriverRequest {
                session: f.root,
                agent: None,
                model: None,
                workdir: f._dir.path().into(),
                args: json!({
                    "point": "demo.js/calc",
                    "payload": { "delegate": true, "n": 21 }
                }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let contract_reply: Value = serde_json::from_str(&contract_report.stdout).unwrap();
    assert_eq!(contract_reply["provider"], JS_TOP, "{contract_reply}");
    let contract_inner: Value =
        serde_json::from_str(contract_reply["payload"].as_str().unwrap()).unwrap();
    assert_eq!(
        contract_inner["lower_provider"], JS_BASE,
        "{contract_inner}"
    );
    assert_eq!(contract_inner["lower"]["doubled"], 42, "{contract_inner}");

    // 12) mode: pure JS contract mount (`demo.js/pure_calc`) invoked from both JS and Native:
    //     params.session is omitted/null, payload succeeds, and nested session-bound bus.invoke is denied.
    let js_pure = call_driver(&f, Some(f.root), "invoke_pure_contract", json!({ "n": 7 })).await;
    assert_eq!(js_pure["served_by"]["provider"], JS_BASE, "{js_pure}");
    assert_eq!(js_pure["payload"]["mode"], "pure", "{js_pure}");
    assert_eq!(js_pure["payload"]["tripled"], 21, "{js_pure}");
    assert_eq!(js_pure["payload"]["session"], Value::Null, "{js_pure}");
    assert_eq!(js_pure["payload"]["hasSession"], json!(false), "{js_pure}");
    assert_eq!(
        js_pure["payload"]["nestedStatus"], STATUS_PERMISSION_DENIED,
        "{js_pure}"
    );

    let native_pure_report = native_driver
        .run(
            DriverRequest {
                session: f.root,
                agent: None,
                model: None,
                workdir: f._dir.path().into(),
                args: json!({
                    "point": "demo.js/pure_calc",
                    "payload": { "n": 9 }
                }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let native_pure_reply: Value = serde_json::from_str(&native_pure_report.stdout).unwrap();
    assert_eq!(
        native_pure_reply["provider"], JS_BASE,
        "{native_pure_reply}"
    );
    let native_pure_inner: Value =
        serde_json::from_str(native_pure_reply["payload"].as_str().unwrap()).unwrap();
    assert_eq!(native_pure_inner["mode"], "pure", "{native_pure_inner}");
    assert_eq!(native_pure_inner["tripled"], 27, "{native_pure_inner}");
    assert_eq!(
        native_pure_inner["session"],
        Value::Null,
        "{native_pure_inner}"
    );
    assert_eq!(
        native_pure_inner["hasSession"],
        json!(false),
        "{native_pure_inner}"
    );
    assert_eq!(
        native_pure_inner["nestedStatus"], STATUS_PERMISSION_DENIED,
        "{native_pure_inner}"
    );

    // 13) Embedded payload.session binding on hya.api/* and hya.hook/* (Finding 7):
    let other_session = SessionId::new();
    let scoped_bind = call_driver(
        &f,
        Some(f.root),
        "session_binding_checks",
        json!({ "target_session": other_session }),
    )
    .await;
    assert_eq!(
        scoped_bind["spoofApiStatus"], STATUS_PERMISSION_DENIED,
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["spoofCanonicalApiStatus"], STATUS_PERMISSION_DENIED,
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["spoofHookStatus"], STATUS_PERMISSION_DENIED,
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["inheritedSessionApi"]["payload"]["status"], 200,
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["inheritedSessionApi"]["payload"]["body"]["session"],
        json!(f.root),
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["omittedGlobalApi"]["payload"]["status"], 200,
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["omittedGlobalApi"]["payload"]["body"]["kind"], "global",
        "{scoped_bind}"
    );
    assert_eq!(
        scoped_bind["omittedGlobalApi"]["payload"]["body"]["session"],
        Value::Null,
        "{scoped_bind}"
    );

    let sessionless_bind = call_driver(
        &f,
        None,
        "session_binding_checks",
        json!({ "target_session": f.root, "sessionless": true }),
    )
    .await;
    assert_eq!(
        sessionless_bind["spoofApiStatus"], STATUS_PERMISSION_DENIED,
        "{sessionless_bind}"
    );
    assert_eq!(
        sessionless_bind["spoofCanonicalApiStatus"], STATUS_PERMISSION_DENIED,
        "{sessionless_bind}"
    );
    assert_eq!(
        sessionless_bind["spoofHookStatus"], STATUS_PERMISSION_DENIED,
        "{sessionless_bind}"
    );
    assert_eq!(
        sessionless_bind["globalApi"]["payload"]["status"], 200,
        "{sessionless_bind}"
    );
    assert_eq!(
        sessionless_bind["globalApi"]["payload"]["body"]["kind"], "global",
        "{sessionless_bind}"
    );

    f.engine.runtime_registry().shutdown_sources().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_process_v2_tool_invoke_next_and_multi_session_als() {
    let outside_dir = tempfile::tempdir().unwrap();
    std::fs::write(outside_dir.path().join("secret.txt"), "secret").unwrap();
    let call = |args: Value| FakeStep::tool_round("grep", args);
    let f = setup_with_agent(
        full_agent_only_catalog(),
        true,
        vec![js_reader_catalog(), js_base_catalog(), js_top_catalog()],
        vec![
            call(json!({ "pattern": "fixture" })),
            call(json!({
                "pattern": "fixture",
                "lower": { "pattern": "secret", "path": outside_dir.path() }
            })),
            call(json!({ "pattern": "fixture", "on": "hya.api/js-stack" })),
            call(json!({ "detached": true })),
            call(json!({ "check_detached": true })),
            FakeStep::text_round("done"),
        ],
    )
    .await;

    // 1) JS tool `js_grep` (aliased to builtin `grep`) delegates down to builtin `grep` with permission enforcement.
    f.engine.permission_plane().replace_policy(
        crate::tool::PermissionPolicy::compile(crate::tool::PermissionRuleSpec {
            allow: vec!["tool(grep)".into(), "tool(js-reader__js_grep)".into()],
            ..Default::default()
        })
        .unwrap(),
    );
    use crate::fixtures::TestTurn as _;
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    f.engine.admit_ok(f.root, "grep".into()).await;
    let stopped = tokio::time::timeout(
        Duration::from_secs(30),
        f.engine.expect_stop(f.root, &agent),
    )
    .await;
    let events = f.engine.store().replay(f.root).await.unwrap();
    assert!(stopped.is_ok(), "{events:?}");
    let results: Vec<Value> = events
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolResult { output, .. } => Some(output["below"].clone()),
            ev @ Event::ToolError { .. } => panic!("unexpected {ev:?}"),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 5, "{results:?}");
    assert_eq!(results[0]["provider"], "builtin", "{results:?}");
    assert!(
        results[0]["payload"].to_string().contains("fixture"),
        "{results:?}"
    );
    assert_eq!(results[1]["error"], STATUS_PERMISSION_DENIED, "{results:?}");
    assert!(!results[1].to_string().contains("secret"), "{results:?}");
    assert_eq!(results[2]["error"], STATUS_PERMISSION_DENIED, "{results:?}");
    assert_eq!(results[3]["launched"], json!(true), "{results:?}");
    assert_eq!(results[4]["status"], STATUS_CANCELLED, "{results:?}");

    // 2) Concurrent multi-session AsyncLocalStorage isolation on a single JS sidecar.
    let sess_b = f
        .engine
        .create(CreateSession {
            parent: None,
            agent: "build".into(),
            model: "fake".into(),
            workdir: f._dir.path().to_string_lossy().into_owned(),
            project: Some(f.project),
            kind: SessionKind::Project,
            additional_roots: Vec::new(),
        })
        .await
        .unwrap();
    f.engine.refresh_session_bundles(sess_b).await.unwrap();
    let (res_a, res_b) = tokio::join!(
        call_driver(
            &f,
            Some(f.root),
            "concurrent_als",
            json!({ "tag": "A", "delay_ms": 40, "other_session": sess_b })
        ),
        call_driver(
            &f,
            Some(sess_b),
            "concurrent_als",
            json!({ "tag": "B", "delay_ms": 10, "other_session": f.root })
        ),
    );
    assert_eq!(res_a["ambientSession"], json!(f.root), "{res_a}");
    assert_eq!(res_a["seenSession"], json!(f.root), "{res_a}");
    assert_eq!(res_a["spoofStatus"], STATUS_PERMISSION_DENIED, "{res_a}");
    assert_eq!(res_b["ambientSession"], json!(sess_b), "{res_b}");
    assert_eq!(res_b["seenSession"], json!(sess_b), "{res_b}");
    assert_eq!(res_b["spoofStatus"], STATUS_PERMISSION_DENIED, "{res_b}");

    f.engine.runtime_registry().shutdown_sources().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_process_v2_bidirectional_streams_and_dual_flow_control() {
    let f = setup(
        vec![
            prepare("stream", "apis, services"),
            js_base_catalog(),
            js_top_catalog(),
        ],
        Vec::new(),
    )
    .await;

    // 1) JS -> Native stream: 64 small frames burst without stall + half-close end().
    let nat = call_driver(&f, Some(f.root), "stream_to_native", json!({})).await;
    assert_eq!(nat, json!({ "count": 64, "first": "n-1", "last": "n-64" }));

    // 2) JS -> JS stream: 64 small frames + 6 x 1024-byte frames over 4096-byte window + end().
    let js = call_driver(&f, Some(f.root), "stream_to_js", json!({})).await;
    assert_eq!(
        js["replies"],
        json!([{ "provider": "js-base", "count": 70, "totalBytes": 64 * 8 + 6 * 1024 }]),
        "{js}"
    );

    // 3) Variable-size byte-credit deadlock regression (900B consumed & receiver parked,
    //    then 3500B frame on 4096B window) + duplicate stream_id pre-check.
    let var = call_driver(&f, Some(f.root), "stream_var_byte_and_dup_id", json!({})).await;
    assert_eq!(var["dupStatus"], STATUS_INVALID_ARGUMENT, "{var}");
    assert_eq!(var["ack"], json!({ "got": 900 }), "{var}");
    assert_eq!(var["summary"], json!({ "sizes": [900, 3500] }), "{var}");
    assert_eq!(var["ended"], json!(true), "{var}");

    f.engine.runtime_registry().shutdown_sources().await;
}
