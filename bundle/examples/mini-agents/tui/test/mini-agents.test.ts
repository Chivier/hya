import { beforeAll, expect, test } from "bun:test";
import { join } from "node:path";
import { ExtensionVm, bundleExtension } from "../../../../../packages/hya-tui-sdk/src/host";
import type { TuiMethod, TuiMethodMap } from "../../../../../packages/hya-tui-sdk/src/wire";

let script = "";
beforeAll(async () => { script = await bundleExtension(join(import.meta.dir, "..", "main.ts")); });

test("the task card embeds the child session's transcript", async () => {
  const vm = await ExtensionVm.create(script, { hostCall: async () => null });
  let id = 0;
  const call = async <M extends TuiMethod>(method: M, params: TuiMethodMap[M]["params"]): Promise<TuiMethodMap[M]["result"]> => {
    id += 1;
    const reply = JSON.parse(await vm.handle(JSON.stringify({ jsonrpc: "2.0", id, method, params }), id)) as {
      result?: TuiMethodMap[M]["result"];
      error?: { message: string };
    };
    if (reply.error || reply.result === undefined) throw new Error(reply.error?.message ?? `${method}: no result`);
    return reply.result;
  };
  try {
    await call("tui/initialize", {
      api_version: 2,
      sdk_version: "2.1.0",
      extension_id: "example/mini-agents",
      permissions: ["tui.render", "tui.transcript.read", "tui.transcript.embed"],
    });
    const { contributions } = await call("tui/activate", { context: { terminal: { columns: 100, rows: 30 } } });
    expect(contributions.renderers.find((renderer) => renderer.id === "mini-task")?.tools).toEqual(["task"]);
    const card = await call("tui/render", {
      surface: { kind: "renderer", id: "mini-task" },
      width: 100, height: 30, now: 0,
      input: {
        id: "call", tool: "task", status: "completed", summary: "",
        input: { description: "inspect routes", prompt: "look" },
        output: { child_session_id: "hysec_child", output_text: "CHILD_OK", error: null },
      },
    });
    expect(card.card?.summary).toBe("hya-bare · inspect routes");
    expect(card.root).toEqual({
      kind: "column",
      children: [
        { kind: "text", text: "hya-bare · inspect routes" },
        { type: "transcript", sessionId: "hysec_child" },
      ],
    });
  } finally {
    vm.dispose();
  }
});
