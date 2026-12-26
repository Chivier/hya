// Exercise only trusted local builds. Pass the root of extracted packages to
// verify their asset lists independently of the source checkout.
import { strict as assert } from "node:assert";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { Readable } from "node:stream";
import {
  BusRpcError,
  BusStatus,
  type BusStream,
  type BusStreamOpenParams,
  DEFAULT_STREAM_CREDIT,
  ProcessBus,
  declareMounts,
  mountOffer,
  streamClose,
  streamCredit,
  streamFrame,
} from "./process";

const unpacked = Bun.argv[2];
const entries = [
  ["provider-anthropic", "dist/main.mjs"],
  ["disk-inspector", "backend/main.ts"],
  ["jev-model-router", "router.ts"],
  ["model-fallback", "fallback.ts"],
  ["orchestrator", "runtime.ts", "workflow"],
  ["token-summary", "summary.ts"],
] as const;

function exercise(name: string, argv: string[], frames: unknown[]) {
  const kind = name === "provider-anthropic" ? "builtin" : "extra";
  const cwd = unpacked ? resolve(unpacked, name) : join(import.meta.dir, "../..", kind, name);
  const data = frames.map((frame) => JSON.stringify(frame) + "\n").join("");
  const child = Bun.spawnSync([process.execPath, "run", ...argv], {
    cwd,
    stdin: new TextEncoder().encode(data),
    stdout: "pipe",
    stderr: "pipe",
    env: { ...process.env, HYA_BUNDLE_CONFIG_FILE: undefined, HYA_BUNDLE_CONFIG_DIR: undefined },
    timeout: 5000,
  });
  assert.equal(child.exitCode, 0, name + " " + child.stderr);
  return child.stdout.toString().trim().split("\n").map((line) => JSON.parse(line));
}

const init = { jsonrpc: "2.0", id: 1, method: "initialize", params: { protocol_version: 1 } };
const stop = { jsonrpc: "2.0", id: 2, method: "shutdown", params: {} };
for (const [name, ...argv] of entries) {
  const replies = exercise(name, argv, [{ ...init, id: "start" }, { jsonrpc: "2.0", method: "event" }, stop]);
  assert.equal(replies.length, 2);
  assert.equal(replies[0].id, "start");
  assert.equal(replies[0].result.protocol_version, 1);
  assert.equal(replies[0].result.plugin.id, name);
  assert.ok(Array.isArray(replies[0].result.mounts) && replies[0].result.mounts.length > 0, `${name} missing mounts`);
  assert.deepEqual(replies[1], { jsonrpc: "2.0", id: 2, result: {} });
  console.log(name, "PASS");
}

// The host can start a request with the same ID as an outstanding reverse call.
const [reverse, reply, completed] = exercise("token-summary", ["summary.ts"], [
  { jsonrpc: "2.0", id: 83, method: "api/request", params: {
    api: "usage", method: "GET", query: { scope: "session" },
    host_capability: "test", session: "s", call: "c",
  } },
  init,
  { jsonrpc: "2.0", id: 1, error: { code: 123, message: "test error" } },
]);
assert.equal(reverse.method, "host/capability");
assert.equal(reverse.params.method, "session.usage");
assert.equal(reverse.id, init.id);
assert.equal(reply.result.plugin.id, "token-summary");
assert.equal(completed.id, 83);
assert.deepEqual(completed.result, { status: 500, body: { error: "test error" } });
console.log("interleaved reverse call PASS");

const [call, failed] = exercise("token-summary", ["summary.ts"], [
  { jsonrpc: "2.0", id: "usage", method: "api/request", params: {
    api: "usage", method: "GET", query: { scope: "session" },
    host_capability: "test", session: "s", call: "c",
  } },
  { jsonrpc: "2.0", id: 1, error: null },
]);
assert.equal(call.method, "host/capability");
assert.equal(failed.id, "usage");
assert.deepEqual(failed.result, { status: 500, body: { error: "Malformed host response" } });
console.log("malformed reverse response PASS");

// Exercise ProcessBus v2 mounts helper, invoke, invokeNext, and credit-windowed streaming.
async function exerciseBusV2(): Promise<void> {
  const mounts = declareMounts([
    mountOffer("hya.tool/example", { topology: "exclusive", mode: "scoped", supports_stream: true }),
  ]);
  assert.deepEqual(mounts, [{
    point: "hya.tool/example",
    topology: "exclusive",
    mode: "scoped",
    supports_stream: true,
  }]);

  const sent: Record<string, unknown>[] = [];
  const bus = new ProcessBus({
    write: (frame) => { sent.push(frame as Record<string, unknown>); },
    flush: async (frame) => { sent.push(frame as Record<string, unknown>); },
    defaultStreamCredit: 2,
  });

  const invokePromise = bus.invoke({ mount_point: "hya.api/workspace-files", payload: { ok: true } });
  const invokeFrame = sent.shift()!;
  assert.equal(invokeFrame.method, "bus/invoke");
  assert.equal(
    bus.dispatchBusFrame({
      jsonrpc: "2.0",
      id: invokeFrame.id,
      result: { served_by: { provider: "hya/workspace-files" }, payload: { ok: 1 } },
    }),
    true,
  );
  assert.deepEqual(await invokePromise, { served_by: { provider: "hya/workspace-files" }, payload: { ok: 1 } });

  const nextPromise = bus.invokeNext({ mount_point: "hya.tool/read", payload: { path: "README.md" } });
  const nextFrame = sent.shift()!;
  assert.equal(nextFrame.method, "bus/invoke_next");
  assert.equal(
    bus.dispatchBusFrame({
      jsonrpc: "2.0",
      id: nextFrame.id,
      result: { served_by: { provider: "builtin" }, payload: { text: "hi" } },
    }),
    true,
  );
  assert.deepEqual(await nextPromise, { served_by: { provider: "builtin" }, payload: { text: "hi" } });

  const openPromise = bus.openStream({ mount_point: "hya.api/workspace-files", initial_credit: 2 });
  const openFrame = sent.shift()!;
  assert.equal(openFrame.method, "bus/stream_open");
  const openParams = openFrame.params as { stream_id: string };
  bus.dispatchBusFrame({
    jsonrpc: "2.0",
    id: openFrame.id,
    result: { stream_id: openParams.stream_id, initial_credit: 1 },
  });
  const stream = await openPromise;
  await stream.sendFrame({ chunk: 1 });
  assert.equal(stream.peerCredit, 0);
  const blockedSend = stream.sendFrame({ chunk: 2 });
  assert.equal(sent.length, 1);
  bus.dispatchBusFrame(streamCredit(openParams.stream_id, 1));
  await blockedSend;
  assert.equal(sent.length, 2);

  const iter = stream[Symbol.asyncIterator]();
  bus.dispatchBusFrame(streamFrame(openParams.stream_id, 1, { reply: "a" }));
  const first = await iter.next();
  assert.equal(first.done, false);
  assert.deepEqual(first.value.payload, { reply: "a" });
  assert.ok(sent.some((frame) => frame.method === "bus/stream_credit"), "expected credit replenishment");
  bus.dispatchBusFrame(streamClose(openParams.stream_id));
  const ended = await iter.next();
  assert.equal(ended.done, true);
  bus.close();
  console.log("ProcessBus v2 invoke/invokeNext/stream PASS");
}

await exerciseBusV2();

// A provider decides about an incoming stream before the host gets its reply.
async function exerciseStreamOpen(): Promise<void> {
  const sent: Record<string, any>[] = [];
  const bus = new ProcessBus({
    write: (frame) => { sent.push(frame as Record<string, any>); },
    flush: async (frame) => { sent.push(frame as Record<string, any>); },
    defaultStreamCredit: 2,
  });
  const settled = () => new Promise((resolve) => setTimeout(resolve, 0));
  const open = (id: string, streamOpen: (stream: BusStream, params: BusStreamOpenParams) => void | Promise<void>) =>
    bus.dispatchBusFrame(
      { jsonrpc: "2.0", id, method: "bus/stream_open", params: { stream_id: id, initial_credit: 1 } },
      { streamOpen },
    );
  const accepted = (id: string) =>
    ({ jsonrpc: "2.0", id, result: { stream_id: id, initial_credit: 2 } });

  // A throw or a rejection refuses, and leaves no stream behind.
  let refused: BusStream | undefined;
  open("throws", () => { throw new BusRpcError(-32000, "not today", { retry: false }); });
  open("rejects", async (stream) => {
    refused = stream;
    await settled();
    throw new Error("bad metadata");
  });
  assert.equal(sent.length, 1, "no reply before the provider decides");
  await settled();
  await settled();
  assert.deepEqual(sent.splice(0), [
    { jsonrpc: "2.0", id: "throws", error: { code: -32000, message: "not today", data: { retry: false } } },
    { jsonrpc: "2.0", id: "rejects", error: { code: -32603, message: "bad metadata" } },
  ]);
  for (const id of ["throws", "rejects"]) {
    assert.equal(bus.dispatchBusFrame(streamFrame(id, 1, {})), false);
  }
  await assert.rejects(refused!.sendFrame({}), /bad metadata/);
  assert.equal(sent.length, 0);

  // Reading accepts, so a handler that runs as long as its stream still works.
  let ended = false;
  open("echo", async (stream) => {
    await settled();
    for await (const frame of stream) await stream.sendFrame(frame.payload);
    ended = true;
  });
  await settled();
  await settled();
  assert.deepEqual(sent.splice(0), [accepted("echo")]);
  for (const seq of [1, 2]) assert.equal(bus.dispatchBusFrame(streamFrame("echo", seq, { seq })), true);
  await settled();
  // The host granted one frame. The second waits for more credit.
  assert.deepEqual(sent.splice(0), [
    streamCredit("echo", 1),
    streamFrame("echo", 1, { seq: 1 }),
    streamCredit("echo", 1),
  ]);
  bus.dispatchBusFrame(streamCredit("echo", 1));
  await settled();
  assert.deepEqual(sent.splice(0), [streamFrame("echo", 2, { seq: 2 })]);
  assert.equal(ended, false);
  bus.dispatchBusFrame(streamClose("echo"));
  await settled();
  assert.equal(ended, true);
  assert.equal(sent.length, 0);

  // Sending and closing also accept first. The reply precedes their frames.
  open("sends", async (stream) => {
    await stream.sendFrame("hi");
    await stream.close();
  });
  await settled();
  assert.deepEqual(sent.splice(0), [accepted("sends"), streamFrame("sends", 1, "hi"), streamClose("sends")]);

  // The end of the peer's direction ends the loop, and replies still go out.
  let received = 0;
  open("upload", async (stream) => {
    for await (const _ of stream) received += 1;
    await stream.sendFrame({ received });
    await stream.end();
    assert.equal(stream.closed, true);
    await stream.end();
    await stream.close();
  });
  for (const seq of [1, 2, 3]) bus.dispatchBusFrame(streamFrame("upload", seq, { seq }));
  await settled();
  assert.equal(received, 3);
  assert.deepEqual(sent.splice(0).filter((frame) => frame.method === "bus/stream_frame"), []);
  assert.equal(bus.dispatchBusFrame(streamFrame("upload", 4, null, { end: true })), true);
  await settled();
  assert.deepEqual(sent.splice(0), [
    streamFrame("upload", 1, { received: 3 }),
    { jsonrpc: "2.0", method: "bus/stream_frame", params: { stream_id: "upload", seq: 2, end: true } },
  ]);
  assert.equal(bus.dispatchBusFrame(streamCredit("upload", 1)), false, "an ended stream is forgotten");

  // Ending waits for sends that lack credit, but needs none itself. Reading goes on.
  let half: BusStream | undefined;
  open("half", (stream) => { half = stream; });
  await settled();
  const sends = [half!.sendFrame(1), half!.sendFrame(2)];
  const ending = half!.end();
  await assert.rejects(half!.sendFrame(3), /ended its sending direction/);
  await settled();
  assert.deepEqual(sent.splice(0), [accepted("half"), streamFrame("half", 1, 1)]);
  bus.dispatchBusFrame(streamCredit("half", 1));
  await Promise.all([...sends, ending]);
  assert.deepEqual(sent.splice(0), [streamFrame("half", 2, 2), streamFrame("half", 3, undefined, { end: true })]);
  assert.equal(half!.closed, false);
  const reader = half![Symbol.asyncIterator]();
  bus.dispatchBusFrame(streamFrame("half", 1, "late"));
  // A frame queued before the end is still delivered.
  bus.dispatchBusFrame(streamFrame("half", 2, undefined, { end: true }));
  const queued = await reader.next();
  assert.equal(queued.value.payload, "late");
  assert.equal((await reader.next()).done, true);
  assert.equal(half!.closed, true);
  assert.equal(sent.length, 0, "no close frame after both ends");

  // Data after the end fails only that stream.
  let broken: BusStream | undefined;
  open("broken", (stream) => { broken = stream; });
  await settled();
  bus.dispatchBusFrame(streamFrame("broken", 1, undefined, { end: true }));
  bus.dispatchBusFrame(streamFrame("broken", 2, "too late"));
  await settled();
  assert.deepEqual(sent.splice(0), [
    accepted("broken"),
    streamClose("broken", -32603, "Frame after the end of its direction"),
  ]);
  await assert.rejects(broken!.sendFrame(1), /after the end/);

  // An explicit accept replies while the handler keeps working. A later failure closes.
  open("explicit", async (stream) => {
    stream.accept();
    stream.accept();
    await settled();
    throw new Error("broke later");
  });
  assert.deepEqual(sent.splice(0), [accepted("explicit")]);
  await settled();
  await settled();
  assert.deepEqual(sent.splice(0), [streamClose("explicit", -32603, "broke later")]);

  // Returning accepts, for a handler that keeps the stream for later.
  let kept: BusStream | undefined;
  open("kept", (stream) => { kept = stream; });
  await settled();
  assert.deepEqual(sent.splice(0), [accepted("kept")]);
  // A second open of a live stream fails without disturbing it.
  open("kept", () => { throw new Error("unreachable"); });
  assert.equal(sent.splice(0)[0].error.code, -32602);
  await kept!.sendFrame(1);
  assert.deepEqual(sent.splice(0), [streamFrame("kept", 1, 1)]);

  // The host may give up before the provider decides. Accepting is then too late.
  let late: BusStream | undefined;
  open("abandoned", async (stream) => {
    late = stream;
    await settled();
    stream.accept();
  });
  assert.equal(bus.dispatchBusFrame(streamClose("abandoned")), true);
  await settled();
  await settled();
  assert.equal(late!.closed, true);
  assert.deepEqual(sent.splice(0).map((frame) => [frame.id, frame.error?.code]), [["abandoned", -32000]]);
  bus.close();
  console.log("ProcessBus v2 accept/refuse/end stream PASS");
}

await exerciseStreamOpen();

// Over real pipes, an upload is answered after its end. What the host still sends
// about the finished stream does not reach the request handler.
async function exerciseUpload(): Promise<void> {
  const source = `
    import { ProcessBus, sendFrame } from ${JSON.stringify(join(import.meta.dir, "process.ts"))};
    const bus = new ProcessBus();
    await bus.serve({
      request: (frame) => { sendFrame({ request: frame.method }); return frame.method === "shutdown"; },
      streamOpen: async (stream) => {
        let received = 0;
        for await (const _ of stream) received += 1;
        await stream.sendFrame({ received });
        await stream.end();
      },
    });`;
  const child = Bun.spawn([process.execPath, "-e", source], { stdin: "pipe", stdout: "pipe", timeout: 5000 });
  const write = (frames: unknown[]) => {
    child.stdin.write(frames.map((frame) => JSON.stringify(frame) + "\n").join(""));
    child.stdin.flush();
  };
  write([
    { jsonrpc: "2.0", id: 1, method: "bus/stream_open", params: { stream_id: "s", initial_credit: 4 } },
    streamFrame("s", 1, "a"),
    streamFrame("s", 2, "b"),
    streamFrame("s", 3, undefined, { end: true }),
  ]);
  const seen: unknown[] = [];
  for await (const line of createInterface({ input: Readable.fromWeb(child.stdout as any) })) {
    seen.push(JSON.parse(line));
    if (JSON.parse(line).params?.end) {
      write([streamCredit("s", 1), streamClose("s"), { jsonrpc: "2.0", id: 2, method: "shutdown" }]);
    }
  }
  assert.equal(await child.exited, 0);
  assert.deepEqual(seen, [
    { jsonrpc: "2.0", id: 1, result: { stream_id: "s", initial_credit: 64 } },
    streamFrame("s", 1, { received: 2 }),
    streamFrame("s", 2, undefined, { end: true }),
    { request: "shutdown" },
  ]);
  console.log("ProcessBus v2 upload stream PASS");
}

await exerciseUpload();

// Exercise AsyncLocalStorage multi-session context binding, inbound bus/invoke,
// BusRpcError busStatus 1..16 fidelity, and dual byte+frame stream flow control.
async function exerciseContextInvokeAndDualCredit(): Promise<void> {
  // 1) BusRpcError busStatus 1..16 round-trip.
  for (let code = 1; code <= 16; code += 1) {
    const err = BusRpcError.fromBusStatus(code, `status-${code}`);
    assert.equal(err.busStatus, code);
    assert.equal(err.message, `status-${code}`);
  }
  assert.equal(BusRpcError.fromBusStatus(BusStatus.UNIMPLEMENTED, "x").code, -32601);
  assert.equal(BusRpcError.fromBusStatus(BusStatus.INVALID_ARGUMENT, "x").code, -32602);
  assert.equal(BusRpcError.fromBusStatus(BusStatus.PERMISSION_DENIED, "x").code, -32002);
  assert.equal(new BusRpcError(-32000, "plain").busStatus, undefined);
  assert.equal(new BusRpcError(-32002, "from-data", { bus_status: 7 }).busStatus, 7);

  // 2) Inbound bus/invoke: unhandled returns -32601; handled runs non-blocking with AsyncLocalStorage.
  const sent: Record<string, any>[] = [];
  const bus = new ProcessBus({
    write: (frame) => { sent.push(frame as Record<string, any>); },
    flush: async (frame) => { sent.push(frame as Record<string, any>); },
    defaultStreamCredit: DEFAULT_STREAM_CREDIT,
    defaultStreamByteCredit: 2048,
  });
  const settled = () => new Promise((resolve) => setTimeout(resolve, 0));

  assert.equal(
    bus.dispatchBusFrame(
      { jsonrpc: "2.0", id: 10, method: "bus/invoke", params: { mount_point: "hya.api/demo" } },
      {},
    ),
    true,
  );
  assert.deepEqual(sent.splice(0), [
    { jsonrpc: "2.0", id: 10, error: { code: -32601, message: "Method not found: bus/invoke" } },
  ]);

  // Two concurrent inbound invokes with distinct tokens/sessions must preserve their own
  // AsyncLocalStorage context across awaits, while allowing explicit overrides.
  const invoke = async (params: { payload?: unknown }) => {
    const tag = (params.payload as { tag: string; override?: string }).tag;
    const override = (params.payload as { override?: string }).override;
    await settled();
    const next = await bus.invokeNext({
      payload: { from: tag },
      ...(override ? { host_capability: override } : {}),
    });
    return { payload: { tag, lower: next.payload } };
  };
  bus.dispatchBusFrame(
    {
      jsonrpc: "2.0",
      id: 11,
      method: "bus/invoke",
      params: { host_capability: "tok-A", session: "sess-A", payload: { tag: "A" } },
    },
    { invoke },
  );
  bus.dispatchBusFrame(
    {
      jsonrpc: "2.0",
      id: 12,
      method: "bus/invoke",
      params: { host_capability: "tok-B", session: "sess-B", payload: { tag: "B", override: "tok-custom" } },
    },
    { invoke },
  );
  await settled();
  await settled();
  const reverseCalls = sent.splice(0);
  assert.equal(reverseCalls.length, 2);
  const callA = reverseCalls.find((f) => f.params.payload.from === "A")!;
  const callB = reverseCalls.find((f) => f.params.payload.from === "B")!;
  assert.equal(callA.params.host_capability, "tok-A");
  assert.equal(callA.params.session, "sess-A");
  assert.equal(callB.params.host_capability, "tok-custom");
  assert.equal(callB.params.session, "sess-B");
  bus.dispatchBusFrame({
    jsonrpc: "2.0",
    id: callA.id,
    result: { served_by: { provider: "lower" }, payload: "ok-A" },
  });
  bus.dispatchBusFrame({
    jsonrpc: "2.0",
    id: callB.id,
    result: { served_by: { provider: "lower" }, payload: "ok-B" },
  });
  await settled();
  await settled();
  const replies = sent.splice(0);
  assert.deepEqual(replies.find((r) => r.id === 11), {
    jsonrpc: "2.0",
    id: 11,
    result: { payload: { tag: "A", lower: "ok-A" } },
  });
  assert.deepEqual(replies.find((r) => r.id === 12), {
    jsonrpc: "2.0",
    id: 12,
    result: { payload: { tag: "B", lower: "ok-B" } },
  });

  // Handler throwing BusRpcError.fromBusStatus propagates bus_status in error.data.
  bus.dispatchBusFrame(
    { jsonrpc: "2.0", id: 13, method: "bus/invoke", params: {} },
    { invoke: () => { throw BusRpcError.fromBusStatus(BusStatus.ABORTED, "conflict"); } },
  );
  await settled();
  const errReply = sent.splice(0)[0];
  assert.equal(errReply.id, 13);
  assert.equal(errReply.error.data.bus_status, BusStatus.ABORTED);

  // 3) Dual byte + 64-frame stream flow control: 64 small frames send without stall,
  //    while large frames respect peer initial_byte_credit backpressure.
  const openP = bus.openStream({ mount_point: "test/dual", initial_credit: 64, initial_byte_credit: 2048 });
  const openReq = sent.shift()!;
  assert.equal(openReq.params.initial_credit, 64);
  assert.equal(openReq.params.initial_byte_credit, 2048);
  const sid = openReq.params.stream_id as string;
  bus.dispatchBusFrame({
    jsonrpc: "2.0",
    id: openReq.id,
    result: { stream_id: sid, initial_credit: 64, initial_byte_credit: 2048 },
  });
  const dual = await openP;
  // Send 64 small 8-byte frames (= 512 bytes) without any credit replenish!
  for (let i = 0; i < 64; i += 1) {
    await dual.sendFrame(undefined, { payload_base64: Buffer.alloc(8, 65).toString("base64") });
  }
  assert.equal(sent.splice(0).length, 64);
  assert.equal(dual.peerCredit, 0);
  assert.equal(dual.peerByteCredit, 2048 - 512);
  // Restore 64 frames and 512 bytes, then send 2 x 1024-byte frames; 3rd must block on bytes!
  bus.dispatchBusFrame(streamCredit(sid, 64, 512));
  assert.equal(dual.peerCredit, 64);
  assert.equal(dual.peerByteCredit, 2048);
  const big = Buffer.alloc(1024, 66).toString("base64");
  await dual.sendFrame(undefined, { payload_base64: big });
  await dual.sendFrame(undefined, { payload_base64: big });
  assert.equal(sent.splice(0).length, 2);
  assert.equal(dual.peerCredit, 62);
  assert.equal(dual.peerByteCredit, 0);
  let thirdDone = false;
  const third = dual.sendFrame(undefined, { payload_base64: big }).then(() => { thirdDone = true; });
  await settled();
  assert.equal(thirdDone, false, "3rd 1024-byte frame must block on byte credit despite 62 frame credits");
  bus.dispatchBusFrame(streamCredit(sid, 1, 1024));
  await third;
  assert.equal(thirdDone, true);
  assert.equal(sent.splice(0).length, 1);

  // 4) Variable-size byte-credit deadlock regression: on a 4096-byte window,
  //    consuming a 900-byte frame (< 4096/4 = 1024) and parking on an empty
  //    inbound queue must flush pending byte credit so a 3500-byte Frame 2
  //    never deadlocks waiting for credit.
  const varOpenP = bus.openStream({ mount_point: "test/var-byte", initial_credit: 64, initial_byte_credit: 4096 });
  const varOpenReq = sent.shift()!;
  const varSid = varOpenReq.params.stream_id as string;
  bus.dispatchBusFrame({
    jsonrpc: "2.0",
    id: varOpenReq.id,
    result: { stream_id: varSid, initial_credit: 64, initial_byte_credit: 4096 },
  });
  const varStream = await varOpenP;
  const iter = varStream[Symbol.asyncIterator]();
  const f1 = Buffer.alloc(900, 0x41).toString("base64");
  bus.dispatchBusFrame(streamFrame(varSid, 1, undefined, { payload_base64: f1 }));
  const got1 = await iter.next();
  assert.equal(got1.done, false);
  // Queue is now empty, 900 < 1024 so nothing flushed on consume alone.
  assert.equal(sent.length, 0);
  // Calling next() while queue is empty parks the receiver and MUST flush credit for the 900 bytes.
  const next2P = iter.next();
  const flushed = sent.splice(0);
  assert.deepEqual(flushed, [streamCredit(varSid, 1, 900)]);
  const f2 = Buffer.alloc(3500, 0x42).toString("base64");
  bus.dispatchBusFrame(streamFrame(varSid, 2, undefined, { payload_base64: f2 }));
  const got2 = await next2P;
  assert.equal(got2.done, false);
  assert.equal(Buffer.from(got2.value.payload_base64 ?? "", "base64").length, 3500);
  // Replenished 1 frame / 3500 bytes (> 1024 threshold) immediately on consume.
  assert.deepEqual(sent.splice(0), [streamCredit(varSid, 1, 3500)]);

  bus.close();
  console.log("ProcessBus v2 ALS/invoke/error/dual-credit PASS");
}

await exerciseContextInvokeAndDualCredit();
