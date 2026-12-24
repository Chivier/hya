// A provider on bundle/shared/hya-bus-process/process.ts, which the test packs
// next to this file. `metadata` selects what a stream does.
import { renameSync, writeFileSync } from "node:fs";
import {
  BusRpcError,
  type BusStream,
  type BusStreamFrame,
  type BusStreamOpenParams,
  ProcessBus,
  declareMounts,
  sendFrame,
} from "./process";

const reply = (stream: BusStream, { flags, payload_base64 }: BusStreamFrame) =>
  stream.sendFrame(undefined, { flags, payload_base64 });

async function streamOpen(stream: BusStream, params: BusStreamOpenParams): Promise<void> {
  const meta = (params.metadata ?? {}) as Record<string, any>;
  if (meta.mode === "refuse") throw new BusRpcError(-32000, "not today");
  if (meta.mode === "reject") {
    await Bun.sleep(20);
    throw new Error("bad metadata");
  }
  let sent = 0;
  let seen = 0;
  let error: number | null = null;
  try {
    for (; sent < (meta.push ?? 0); sent++) {
      await stream.sendFrame(undefined, { payload_base64: btoa(`push ${sent}`) });
    }
    if (meta.mode === "close") return await stream.close(meta.code, "finished");
    // This side sends no more, but still reads.
    if (meta.mode === "half") await stream.end();
    const held: BusStreamFrame[] = [];
    for await (const frame of stream) {
      seen += 1;
      if (meta.mode === "collect") held.push(frame);
      else if (meta.mode !== "half") await reply(stream, frame);
    }
    for (const frame of held) await reply(stream, frame);
    await stream.end();
  } catch (e) {
    error = (e as BusRpcError).code;
  } finally {
    if (meta.marker) {
      const { closed } = stream;
      writeFileSync(meta.marker + ".tmp", JSON.stringify({ pid: process.pid, seen, sent, closed, error }));
      renameSync(meta.marker + ".tmp", meta.marker);
    }
  }
}

await new ProcessBus().serve({
  streamOpen,
  request: ({ id, method }) => {
    // The adapter must keep every frame of a finished stream to itself.
    if (method.startsWith("bus/")) process.exit(3);
    if (method === "initialize") {
      const mounts = declareMounts([{ point: "hya.api/js-stream", supports_stream: true }]);
      const plugin = { id: "bus-js", version: "1.0.0", kind: "bun" };
      sendFrame({ jsonrpc: "2.0", id, result: { protocol_version: 1, plugin, tools: [], hooks: [], mounts } });
    } else if (id !== undefined) {
      sendFrame({ jsonrpc: "2.0", id, result: {} });
    }
    return method === "shutdown";
  },
});
