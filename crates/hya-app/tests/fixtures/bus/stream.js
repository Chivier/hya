// A ProcessBus v2 child with the frames of
// bundle/shared/hya-bus-process/process.ts. `metadata` selects the behaviour.
const { createInterface } = require("node:readline");
const { renameSync, writeFileSync } = require("node:fs");

const WINDOW = 4; // Smaller than the host's.
const streams = new Map();
const send = (frame) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
const note = (method, params) => send({ method, params });

/** Tell the test how a stream ended. */
function ended(s, params) {
  if (!s?.meta.marker) return;
  writeFileSync(s.meta.marker + ".tmp", JSON.stringify({ ...params, seen: s.seen, granted: s.granted, granted_bytes: s.granted_bytes, end: s.end }));
  renameSync(s.meta.marker + ".tmp", s.meta.marker);
}

function flush(id) {
  const s = streams.get(id);
  while (s && s.credit > 0 && s.queue.length > 0) {
    s.credit -= 1;
    note("bus/stream_frame", { stream_id: id, ...s.queue.shift() });
  }
  if (s && s.ending !== undefined && s.queue.length === 0) {
    note("bus/stream_frame", { stream_id: id, seq: s.ending, end: true });
    s.ending = undefined;
  }
  if (s && s.closing !== undefined && s.queue.length === 0) {
    streams.delete(id);
    const close = { stream_id: id, code: s.closing, reason: "finished" };
    note("bus/stream_close", close);
    ended(s, close);
  }
}

function open(id, params) {
  const meta = params.metadata ?? {};
  if (meta.mode === "refuse") return send({ id, error: { code: -32000, message: "not today" } });
  if (meta.mode === "missing") return send({ id, error: { code: -32601, message: "unknown method" } });
  if (meta.mode === "silent") return;
  const key = params.stream_id;
  const granted = params.initial_credit;
  const granted_bytes = params.initial_byte_credit;
  const s = { credit: granted, granted, granted_bytes, queue: [], held: [], seen: 0, consumed: 0, meta };
  streams.set(key, s);
  send({ id, result: { stream_id: key, initial_credit: WINDOW } });
  for (let seq = 1; seq <= (meta.push ?? 0); seq++) {
    const payload = meta.bytes ? Buffer.alloc(meta.bytes) : Buffer.from(`push ${seq}`);
    s.queue.push({ seq, flags: 2, payload_base64: payload.toString("base64") });
  }
  if (meta.release) {
    // Every other stream gets one more frame and a normal end.
    for (const [other, o] of streams) {
      if (other === key) continue;
      o.queue.push({ seq: 1, payload_base64: "" });
      o.closing = 0;
      flush(other);
    }
  }
  s.closing = meta.code;
  // This side sends no more, but still counts what it receives.
  if (meta.mode === "half") s.ending = (meta.push ?? 0) + 1;
  flush(key);
}

createInterface({ input: process.stdin, terminal: false }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  const s = streams.get(params?.stream_id);
  switch (method) {
    case "initialize":
      return send({
        id,
        result: {
          protocol_version: 1,
          plugin: { id: "bus-js", version: "0.1.0", kind: "bun" },
          tools: [],
          hooks: [],
          mounts: [
            { point: "hya.api/js-stream", supports_stream: true },
            {
              point: "test/js/echo",
              supports_stream: true,
              contract: {
                namespace: "test/js",
                operation: "echo",
                major: 1,
                revision: 1,
                schema_sha256: "03".repeat(32),
              },
            },
          ],
        },
      });
    case "shutdown":
      send({ id, result: {} });
      return process.exit(0);
    case "bus/stream_open":
      return open(id, params);
    case "bus/stream_frame":
      if (!s) return;
      if (params.end) {
        s.end = params.seq;
        if (s.meta.mode === "sink" || s.meta.mode === "half") return;
        const finish = () => {
          s.queue.push(...s.held);
          s.closing = 0;
          flush(params.stream_id);
        };
        if (s.meta.delay) setTimeout(finish, s.meta.delay);
        else finish();
        return;
      }
      s.seen += 1;
      s.consumed += 1;
      if (s.meta.mode !== "sink" && s.meta.mode !== "half") {
        const reply = () => {
          // One that collects replies only after its input has ended.
          const replies = s.meta.mode === "collect" ? s.held : s.queue;
          replies.push({ seq: params.seq, flags: params.flags, payload_base64: params.payload_base64 });
          flush(params.stream_id);
        };
        if (s.meta.delay) setTimeout(reply, s.meta.delay);
        else reply();
      }
      // An idle sink stops granting credit, so its window stays full.
      if (s.meta.mode !== "sink" && s.consumed >= WINDOW / 2) {
        note("bus/stream_credit", { stream_id: params.stream_id, credit: s.consumed });
        s.consumed = 0;
      }
      return;
    case "bus/stream_credit":
      if (s) s.credit += params.credit;
      return flush(params.stream_id);
    case "bus/stream_close":
      streams.delete(params.stream_id);
      return ended(s, params);
    default:
      if (id !== undefined) send({ id, error: { code: -32601, message: "unknown method" } });
  }
});
