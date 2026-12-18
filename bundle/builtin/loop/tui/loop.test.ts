import { beforeAll, expect, test } from "bun:test";
import { join } from "node:path";
import { ExtensionVm, bundleExtension } from "../../../../packages/hya-tui-sdk/src/host";
import type { ExtensionContext, TuiMethod, TuiMethodMap } from "../../../../packages/hya-tui-sdk/src/wire";
import { parseStart } from "./args";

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
    extension_id: "hya/loop",
    permissions: ["tui.action", "tui.session.read", "tui.bundle_api"],
  });
  const activated = await call("tui/activate", { context });
  const run = (args: string) => call("tui/command", { name: "loop", args, raw: `/loop ${args}`.trim() });
  return { vm, run, apiCalls, contributions: activated.contributions };
}

const session: ExtensionContext = {
  terminal: { columns: 120, rows: 40 },
  session: { id: "hysec_1", title: "Dev", agent: "hya-main", busy: false },
};

test("/loop arguments: the condition takes the rest of the line", () => {
  expect(parseStart("make the tests pass")).toEqual({ target: "make the tests pass" });
  expect(parseStart("fix lint --budget 4 --until bun run lint --quiet")).toEqual({
    target: "fix lint", budget: 4, until: "bun run lint --quiet",
  });
  expect(parseStart("--while test -f todo.txt --budget 2")).toMatch(/^Usage/);
  expect(parseStart("drain the queue --while test -s queue.txt")).toEqual({
    target: "drain the queue", while: "test -s queue.txt",
  });
  expect(parseStart("fix lint --budget many")).toBe("--budget needs a positive integer");
  expect(parseStart("--until true")).toMatch(/^Usage/);
});

test("/loop starts, reads, and stops the loop of the open session", async () => {
  const { vm, run, apiCalls, contributions } = await open(session, (call) => {
    if (call.path === "/start") return { status: "running", summary: "fix lint" };
    if (call.path === "/state") return { status: "running", summary: "fix lint" };
    if (call.path === "/stop") return { stopping: false };
    return null;
  });
  try {
    expect(contributions.commands.map((c) => c.name)).toEqual(["loop"]);
    expect((await run("fix lint --until bun run lint")).notice).toBe("Loop started: fix lint");
    expect((await run("status")).notice).toBe("Loop running: fix lint");
    expect((await run("stop")).notice).toBe("No loop is running in this session");
    expect((await run("--budget 2")).notice).toMatch(/^Usage/);
    expect(apiCalls.map((c) => [c.method, c.path, c.sessionId])).toEqual([
      ["POST", "/start", "hysec_1"],
      ["GET", "/state", "hysec_1"],
      ["POST", "/stop", "hysec_1"],
    ]);
    expect(apiCalls[0]!.body).toEqual({ target: "fix lint", until: "bun run lint" });
  } finally {
    vm.dispose();
  }
});

test("/loop reports a refused start", async () => {
  const { vm, run } = await open(session, () => { throw new Error("already running in this session: fix lint"); });
  try {
    expect((await run("fix types")).notice).toBe("Loop: already running in this session: fix lint");
  } finally {
    vm.dispose();
  }
});
