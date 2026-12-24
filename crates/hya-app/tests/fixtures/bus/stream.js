// A ProcessBus v2 child with the frames of
// bundle/shared/hya-bus-process/process.ts. `metadata` selects the behaviour.
const { createInterface } = require("node:readline");
const { renameSync, writeFileSync } = require("node:fs");

const WINDOW = 4; // Smaller than the host's.
const streams = new Map();
const send = (frame) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
const note = (method, params) => send({ method, params });

function flush(id) {
  const s = streams.get(id);
  while (s && s.credit > 0 && s.queue.length > 0) {
    s.credit -= 1;
    note("bus/stream_frame", { stream_id: id, ...s.queue.shift() });
  }
  if (s && s.closing !== undefined && s.queue.length === 0) {
    streams.delete(id);
    note("bus/stream_close", { stream_id: id, code: s.closing, reason: "finished" });
  }
}

function open(id, params) {
  const meta = params.metadata ?? {};
  if (meta.mode === "refuse") return send({ id, error: { code: -32000, message: "not today" } });
  if (meta.mode === "missing") return send({ id, error: { code: -32601, message: "unknown method" } });
  if (meta.mode === "silent") return;
  const key = params.stream_id;
  const s = { credit: params.initial_credit, queue: [], seen: 0, consumed: 0, meta };
  streams.set(key, s);
  send({ id, result: { stream_id: key, initial_credit: WINDOW } });
  for (let seq = 1; seq <= (meta.push ?? 0); seq++) {
    s.queue.push({ seq, flags: 2, payload_base64: Buffer.from(`push ${seq}`).toString("base64") });
  }
  s.closing = meta.code;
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
      s.seen += 1;
      s.consumed += 1;
      if (s.meta.mode !== "sink") {
        s.queue.push({ seq: params.seq, flags: params.flags, payload_base64: params.payload_base64 });
      }
      // An idle sink stops granting credit, so its window stays full.
      if (s.meta.mode !== "sink" && s.consumed >= WINDOW / 2) {
        note("bus/stream_credit", { stream_id: params.stream_id, credit: s.consumed });
        s.consumed = 0;
      }
      return flush(params.stream_id);
    case "bus/stream_credit":
      if (s) s.credit += params.credit;
      return flush(params.stream_id);
    case "bus/stream_close":
      streams.delete(params.stream_id);
      if (s?.meta.marker) {
        writeFileSync(s.meta.marker + ".tmp", JSON.stringify({ ...params, seen: s.seen }));
        renameSync(s.meta.marker + ".tmp", s.meta.marker);
      }
      return;
    default:
      if (id !== undefined) send({ id, error: { code: -32601, message: "unknown method" } });
  }
});
