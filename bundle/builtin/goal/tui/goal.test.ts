import { beforeAll, expect, test } from "bun:test";
import { join } from "node:path";
import { ExtensionVm, bundleExtension } from "../../../../packages/hya-tui-sdk/src/host";
import type { ExtensionContext, TuiMethod, TuiMethodMap } from "../../../../packages/hya-tui-sdk/src/wire";

let script = "";
beforeAll(async () => { script = await bundleExtension(join(import.meta.dir, "main.ts")); });

type ApiCall = { method?: unknown; path?: unknown; body?: unknown; sessionId?: unknown };

async function open(context: ExtensionContext, reply: (call: ApiCall) => unknown) {
  const apiCalls: ApiCall[] = [];
  const vm = await ExtensionVm.create(script, {
    hostCall: async (_method, params) => {
      apiCalls.push(params as ApiCall);
      return reply(params as ApiCall);
    },
  });
  let id = 0;
  const call = async <M extends TuiMethod>(method: M, params: TuiMethodMap[M]["params"]): Promise<TuiMethodMap[M]["result"]> => {
    id += 1;
    const out = JSON.parse(await vm.handle(JSON.stringify({ jsonrpc: "2.0", id, method, params }), id)) as {
      result?: TuiMethodMap[M]["result"];
      error?: { message: string };
    };
    if (out.error || out.result === undefined) throw new Error(out.error?.message ?? `${method}: no result`);
    return out.result;
  };
  await call("tui/initialize", {
    api_version: 2,
    sdk_version: "2.0.0",
    extension_id: "hya/goal",
    permissions: ["tui.action", "tui.session.read", "tui.bundle_api"],
  });
  const activated = await call("tui/activate", { context });
  const run = (args: string) => call("tui/command", { name: "goal", args, raw: `/goal ${args}`.trim() });
  return { vm, run, apiCalls, contributions: activated.contributions };
}

const session: ExtensionContext = {
  terminal: { columns: 120, rows: 40 },
  session: { id: "hysec_1", title: "Dev", agent: "hya-main", busy: false },
};

test("/goal starts, reads, and stops the goal of the open session", async () => {
  const { vm, run, apiCalls, contributions } = await open(session, (call) => {
    if (call.path === "/start") return { status: "running", summary: "tests pass" };
    if (call.path === "/state") return { status: "finished", outcome: "achieved after 2 iteration(s): checked" };
    if (call.path === "/stop") return { stopping: true };
    return null;
  });
  try {
    expect(contributions.commands.map((c) => c.name)).toEqual(["goal"]);

    expect((await run("tests pass")).notice).toBe("Goal started: tests pass");
    expect((await run("")).notice).toBe("Goal achieved after 2 iteration(s): checked");
    expect((await run("status")).notice).toBe("Goal achieved after 2 iteration(s): checked");
    expect((await run("stop")).notice).toBe("Stopping the goal");

    expect(apiCalls.map((c) => [c.method, c.path, c.sessionId])).toEqual([
      ["POST", "/start", "hysec_1"],
      ["GET", "/state", "hysec_1"],
      ["GET", "/state", "hysec_1"],
      ["POST", "/stop", "hysec_1"],
    ]);
    expect(apiCalls[0]!.body).toEqual({ goal: "tests pass" });
  } finally {
    vm.dispose();
  }
});

test("/goal reports a refused start and needs a session", async () => {
  const refused = await open(session, () => { throw new Error("already running in this session: tests pass"); });
  try {
    expect((await refused.run("lint is clean")).notice).toBe("Goal: already running in this session: tests pass");
  } finally {
    refused.vm.dispose();
  }
  const none = await open({ terminal: { columns: 120, rows: 40 } }, () => null);
  try {
    expect((await none.run("tests pass")).notice).toBe("Open a session before setting a goal");
    expect(none.apiCalls).toEqual([]);
  } finally {
    none.vm.dispose();
  }
});
