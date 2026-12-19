import { beforeAll, expect, test } from "bun:test";
import { join } from "node:path";
import { ExtensionVm, bundleExtension } from "../../../../packages/hya-tui-sdk/src/host";
import type { ExtensionContext, RenderNode, TuiMethod, TuiMethodMap } from "../../../../packages/hya-tui-sdk/src/wire";

const entry = join(import.meta.dir, "main.ts");
let script = "";
beforeAll(async () => { script = await bundleExtension(entry); });

function lines(node: RenderNode | null | undefined): string[] {
  if (!node) return [];
  if (node.kind === "text") return [node.text];
  if (node.kind === "row") return [node.children.map((c: RenderNode) => (c.kind === "text" ? c.text : "")).join("")];
  if (node.kind === "column" || node.kind === "box") return node.children.flatMap(lines);
  return [];
}

async function open(context: ExtensionContext) {
  const vm = await ExtensionVm.create(script);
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
  await call("tui/initialize", {
    api_version: 2,
    sdk_version: "2.0.0",
    extension_id: "hya/basic-tui-components",
    permissions: [
      "tui.panel", "tui.action", "tui.keys", "tui.session.read", "tui.sessions.read",
      "tui.projects.read", "tui.todos.read", "tui.status.read", "tui.session.control", "tui.project.control",
    ],
  });
  const activated = await call("tui/activate", { context });
  return { vm, call, contributions: activated.contributions };
}

test("basic-tui-components registers jobs panel replacing built-in jobs and renders live activity", async () => {
  const ctx: ExtensionContext = {
    terminal: { columns: 100, rows: 30 },
    session: { id: "s1", title: "Main Work", agent: "hya-main", busy: true },
    sessions: {
      ready: true,
      selected: "s1",
      items: [
        { id: "s1", title: "Main Work", agent: "hya-main", temporary: false, archived: false, busy: true, waiting: false, members: [{ child: "s1_c", handle: "hya-scout-1" }] },
        { id: "s1_c", agent: "hya-scout", parent: "s1", temporary: false, archived: false, busy: true, waiting: false },
        { id: "s2", title: "Background", agent: "hya-main", temporary: false, archived: false, busy: true, waiting: false },
        { id: "s3", title: "Approval Needed", agent: "hya-main", temporary: false, archived: false, busy: false, waiting: true },
      ],
    },
  };
  const { vm, call, contributions } = await open(ctx);
  try {
    const jobsPanel = contributions.panels.find((p) => p.id === "jobs");
    expect(jobsPanel).toBeDefined();
    expect(jobsPanel?.replaces).toBe("jobs");
    expect(jobsPanel?.placement).toBe("pane");

    const rendered = await call("tui/render", { surface: { kind: "panel", id: "jobs" }, width: 60, height: 15, now: 0 });
    expect(lines(rendered.root)).toEqual([
      "● Main Work · turn running",
      "↳ hya-scout-1 · running",
      "● Background · busy",
      "◌ Approval Needed · waiting for input",
    ]);

    const clicked = await call("tui/action", {
      surface: { kind: "panel", id: "jobs" },
      action: { name: "open", data: { id: "s2" }, button: "left" },
    });
    expect(clicked.commands).toEqual([{ command: "session.open", id: "s2", token: "open" }]);

    await call("tui/context", {
      context: {
        terminal: { columns: 100, rows: 30 },
        session: { id: "s1", title: "Main Work", agent: "hya-main", busy: false },
        sessions: { ready: true, selected: "s1", items: [] },
      },
    });
    const idle = await call("tui/render", { surface: { kind: "panel", id: "jobs" }, width: 60, height: 15, now: 0 });
    expect(lines(idle.root)[0]).toContain("No active jobs");
  } finally {
    vm.dispose();
  }
});

function countNodes(node: RenderNode | null | undefined): number {
  if (!node) return 0;
  if (node.kind === "row" || node.kind === "column" || node.kind === "box") {
    return 1 + node.children.reduce((sum, child) => sum + countNodes(child), 0);
  }
  return 1;
}

test("sessions and jobs panels window 250 subagents well below maxNodes", async () => {
  const members = Array.from({ length: 250 }, (_, i) => ({
    child: `c_${i}`,
    handle: `main/hya-task-${i}`,
  }));
  const children = Array.from({ length: 250 }, (_, i) => ({
    id: `c_${i}`,
    agent: "hya-task",
    parent: "root",
    temporary: false,
    archived: false,
    busy: i < 200,
    waiting: i === 249,
  }));
  const ctx: ExtensionContext = {
    terminal: { columns: 100, rows: 30 },
    session: { id: "root", title: "Root", agent: "hya-main", busy: true },
    sessions: {
      ready: true,
      selected: "c_248",
      items: [
        { id: "root", title: "Root", agent: "hya-main", temporary: false, archived: false, busy: true, waiting: false, members },
        ...children,
      ],
    },
  };
  const { vm, call } = await open(ctx);
  try {
    const sessionsView = await call("tui/render", { surface: { kind: "panel", id: "sessions" }, width: 80, height: 30, now: 0 });
    expect(countNodes(sessionsView.root)).toBeLessThan(100);
    const sessionLines = lines(sessionsView.root).join("\n");
    expect(sessionLines).toContain("250 subagents");
    expect(sessionLines).toContain("main/hya-task-248");
    expect(sessionLines).toContain("main/hya-task-249");
    expect(sessionLines).toContain("+230 more subagents");

    const jobsView = await call("tui/render", { surface: { kind: "panel", id: "jobs" }, width: 80, height: 30, now: 0 });
    expect(countNodes(jobsView.root)).toBeLessThan(100);
    const jobLines = lines(jobsView.root).join("\n");
    expect(jobLines).toContain("main/hya-task-249 · waiting for input");
    expect(jobLines).toContain("+181 more active subagents");
  } finally {
    vm.dispose();
  }
});

function findTextNode(node: RenderNode | null | undefined, needle: string): Extract<RenderNode, { kind: "text" }> | undefined {
  if (!node) return undefined;
  if (node.kind === "text") return node.text.includes(needle) ? node : undefined;
  if (node.kind === "row" || node.kind === "column" || node.kind === "box") {
    for (const child of node.children) {
      const found = findTextNode(child, needle);
      if (found) return found;
    }
  }
  return undefined;
}

test("sessions panel paginates past 20 sub-sessions so members 21+ can be navigated to and opened", async () => {
  const members = Array.from({ length: 25 }, (_, i) => ({
    child: `c_${i}`,
    handle: `main/hya-task-${i}`,
  }));
  const children = Array.from({ length: 25 }, (_, i) => ({
    id: `c_${i}`,
    agent: "hya-task",
    parent: "root",
    temporary: false,
    archived: false,
    busy: false,
    waiting: false,
    created: i + 1,
  }));
  const ctx: ExtensionContext = {
    terminal: { columns: 100, rows: 30 },
    session: { id: "root", title: "Root", agent: "hya-main", busy: false },
    sessions: {
      ready: true,
      selected: "root",
      items: [
        { id: "root", title: "Root", agent: "hya-main", temporary: false, archived: false, busy: false, waiting: false, created: 0, members },
        ...children,
      ],
    },
  };
  const { vm, call } = await open(ctx);
  try {
    // Default page shows first 20 children and hides index 20..24 behind a clickable pagination control.
    const page1 = await call("tui/render", { surface: { kind: "panel", id: "sessions" }, width: 80, height: 30, now: 0 });
    expect(countNodes(page1.root)).toBeLessThan(100);
    const page1Text = lines(page1.root).join("\n");
    expect(page1Text).toContain("main/hya-task-0");
    expect(page1Text).toContain("main/hya-task-19");
    expect(page1Text).not.toContain("main/hya-task-20");
    expect(page1Text).not.toContain("main/hya-task-22");

    const moreNode = findTextNode(page1.root, "+5 more subagents");
    expect(moreNode?.action).toEqual({ name: "page", data: { root: "root", page: 1 } });

    // Clicking the pagination control advances to page 2 and reveals members 21..25.
    const nextResult = await call("tui/action", {
      surface: { kind: "panel", id: "sessions" },
      action: { ...moreNode!.action!, button: "left" },
    });
    expect(nextResult.invalidate).toBe(true);

    const page2 = await call("tui/render", { surface: { kind: "panel", id: "sessions" }, width: 80, height: 30, now: 0 });
    expect(countNodes(page2.root)).toBeLessThan(100);
    const page2Text = lines(page2.root).join("\n");
    expect(page2Text).not.toContain("main/hya-task-0");
    expect(page2Text).toContain("main/hya-task-20");
    expect(page2Text).toContain("main/hya-task-22");
    expect(page2Text).toContain("main/hya-task-24");

    // Member beyond index 20 can be clicked to open or right-clicked for menu.
    const member22 = findTextNode(page2.root, "main/hya-task-22");
    expect(member22?.action).toEqual({ name: "open", data: { id: "c_22" } });
    const opened = await call("tui/action", {
      surface: { kind: "panel", id: "sessions" },
      action: { ...member22!.action!, button: "left" },
    });
    expect(opened.commands).toEqual([{ command: "session.open", id: "c_22", token: "open" }]);
    const menu = await call("tui/action", {
      surface: { kind: "panel", id: "sessions" },
      action: { ...member22!.action!, button: "right" },
    });
    expect(menu.commands).toEqual([{ command: "session.menu", id: "c_22" }]);

    // Clicking collapse returns to the default 20-row collapsed view.
    const collapseNode = findTextNode(page2.root, "collapse");
    expect(collapseNode?.action).toEqual({ name: "page", data: { root: "root", page: 0 } });
    const collapsed = await call("tui/action", {
      surface: { kind: "panel", id: "sessions" },
      action: { ...collapseNode!.action!, button: "left" },
    });
    expect(collapsed.invalidate).toBe(true);

    const backToPage1 = await call("tui/render", { surface: { kind: "panel", id: "sessions" }, width: 80, height: 30, now: 0 });
    const backText = lines(backToPage1.root).join("\n");
    expect(backText).toContain("main/hya-task-0");
    expect(backText).not.toContain("main/hya-task-22");
  } finally {
    vm.dispose();
  }
});
