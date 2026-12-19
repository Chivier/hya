/**
 * The Sessions pane: the active Project's sessions (and temporary ones) as a
 * tree in stable creation order. A top-level session is two lines (title,
 * agent) with a rule between groups; a subagent session is one indented line
 * with its member handle. A click opens the session (a subagent row opens its
 * root); a right click opens the session's actions.
 */
import type { ExtensionContext, RenderNode, TuiExtensionApi } from "@hya/tui-sdk";
import { actionId, text, truncate } from "./text";

type Session = NonNullable<ExtensionContext["sessions"]>["items"][number];

interface SessionRow {
  readonly session: Session;
  readonly depth: number;
  /** Roots are 1-based; descendants use x.y notation. */
  readonly number: string;
}

const MAX_VISIBLE_CHILDREN = 20;

/** A running session's updates must not renumber every other session. */
function sessionTree(sessions: readonly Session[]): SessionRow[] {
  const ids = new Set<string>();
  for (const session of sessions) ids.add(session.id);
  const children = new Map<string, Session[]>();
  const roots: Session[] = [];
  for (const session of sessions) {
    if (session.parent && ids.has(session.parent) && session.parent !== session.id) {
      let group = children.get(session.parent);
      if (!group) {
        group = [];
        children.set(session.parent, group);
      }
      group.push(session);
    } else {
      roots.push(session);
    }
  }
  const stable = (a: Session, b: Session): number => (a.created ?? 0) - (b.created ?? 0) || a.id.localeCompare(b.id);
  for (const group of children.values()) group.sort(stable);
  roots.sort(stable);
  const rows: SessionRow[] = [];
  const seen = new Set<string>();
  const visit = (session: Session, depth: number, number: string): void => {
    if (seen.has(session.id)) return;
    seen.add(session.id);
    rows.push({ session, depth, number });
    let childNumber = 0;
    for (const child of children.get(session.id) ?? []) {
      childNumber += 1;
      visit(child, depth + 1, `${number}.${childNumber}`);
    }
  };
  let rootCount = 0;
  for (const session of roots) {
    if (!seen.has(session.id)) {
      rootCount += 1;
      visit(session, 0, String(rootCount));
    }
  }
  for (const session of sessions) {
    if (!seen.has(session.id)) {
      rootCount += 1;
      visit(session, 0, String(rootCount));
    }
  }
  return rows;
}

/** Pre-index child session id -> member label in O(N) so each child row lookup is O(1). */
function buildChildLabels(sessions: readonly Session[]): Map<string, string> {
  const labels = new Map<string, string>();
  for (const session of sessions) {
    for (const member of session.members ?? []) {
      if (!member.child) continue;
      const label = member.handle || member.description || member.agent;
      if (label) labels.set(member.child, label);
    }
  }
  return labels;
}

function childPriority(session: Session, selected: string | undefined): number {
  if (session.id === selected) return 0;
  if (session.waiting) return 1;
  if (session.busy) return 2;
  return 3;
}

function pageAction(data: unknown): { readonly root: string; readonly page: number } | undefined {
  if (typeof data !== "object" || data === null) return undefined;
  const record = data as Record<string, unknown>;
  if (typeof record.root !== "string" || typeof record.page !== "number" || !Number.isFinite(record.page)) {
    return undefined;
  }
  return { root: record.root, page: Math.max(0, Math.floor(record.page)) };
}

function render(state: ExtensionContext["sessions"], width: number, pageByRoot: Map<string, number>): RenderNode {
  if (!state?.ready) return text("Loading…", "fg");
  if (!state.items.length) return text("No sessions. Type a prompt or /new.", "fg");
  const rows: RenderNode[] = [];
  const row = (value: string, id: string): RenderNode => text(truncate(value, width), "fg", { name: "open", data: { id } });
  const childLabels = buildChildLabels(state.items);
  const tree = sessionTree(state.items);
  const activeRoots = new Set<string>();
  let announcedTemporary = false;

  // Group into root + descendants so large subagent fanouts stay well under RENDER_LIMITS.maxNodes.
  let idx = 0;
  while (idx < tree.length) {
    const rootEntry = tree[idx]!;
    idx += 1;
    const descendants: SessionRow[] = [];
    while (idx < tree.length && tree[idx]!.depth > 0) {
      descendants.push(tree[idx]!);
      idx += 1;
    }

    const { session, number } = rootEntry;
    activeRoots.add(session.id);
    const mark = session.id === state.selected ? "▸" : " ";
    const running = session.waiting ? " · ◌ waiting" : session.busy ? " · running" : "";
    if (session.temporary && !announcedTemporary) {
      announcedTemporary = true;
      rows.push(text(truncate("— Temporary —", width), "fg"));
    }
    if (rows.length) rows.push(text(truncate("─".repeat(Math.max(1, width)), width), "border"));
    rows.push(row(`${mark} ${number}. ${session.title || session.id}`, session.id));
    rows.push(row(`   ${session.agent}${running}${session.archived ? " · archived" : ""}`, session.id));

    if (descendants.length <= MAX_VISIBLE_CHILDREN) {
      pageByRoot.delete(session.id);
      for (const child of descendants) {
        const c = child.session;
        const cMark = c.id === state.selected ? "▸" : " ";
        const cRunning = c.waiting ? " · ◌ waiting" : c.busy ? " · running" : "";
        const label = childLabels.get(c.id) || c.agent;
        rows.push(row(`${cMark}  ${"  ".repeat(child.depth - 1)}↳ ${child.number} ${label}${cRunning}`, c.id));
      }
      continue;
    }

    let waitingCount = 0;
    let runningCount = 0;
    for (const child of descendants) {
      if (child.session.waiting) waitingCount += 1;
      else if (child.session.busy) runningCount += 1;
    }
    const idleCount = descendants.length - waitingCount - runningCount;
    const stats = [
      `${descendants.length} subagents`,
      runningCount ? `${runningCount} running` : "",
      waitingCount ? `${waitingCount} waiting` : "",
      idleCount ? `${idleCount} idle` : "",
    ].filter(Boolean).join(" · ");
    rows.push(text(truncate(`   ↳ ${stats}`, width), "muted"));

    const ordered = descendants
      .map((entry, order) => ({ entry, order, prio: childPriority(entry.session, state.selected) }))
      .sort((a, b) => a.prio - b.prio || a.order - b.order);
    const totalPages = Math.ceil(ordered.length / MAX_VISIBLE_CHILDREN);
    const page = Math.max(0, Math.min(pageByRoot.get(session.id) ?? 0, totalPages - 1));
    if (page === 0) pageByRoot.delete(session.id);
    else pageByRoot.set(session.id, page);
    const start = page * MAX_VISIBLE_CHILDREN;
    const end = Math.min(ordered.length, start + MAX_VISIBLE_CHILDREN);
    const visible = ordered.slice(start, end).sort((a, b) => a.order - b.order);

    for (const { entry: child } of visible) {
      const c = child.session;
      const cMark = c.id === state.selected ? "▸" : " ";
      const cRunning = c.waiting ? " · ◌ waiting" : c.busy ? " · running" : "";
      const label = childLabels.get(c.id) || c.agent;
      rows.push(row(`${cMark}  ${"  ".repeat(child.depth - 1)}↳ ${child.number} ${label}${cRunning}`, c.id));
    }
    if (page === 0) {
      const hidden = ordered.length - end;
      rows.push(
        text(
          truncate(`   … +${hidden} more subagents (page 1/${totalPages} · next ›)`, width),
          "link",
          { name: "page", data: { root: session.id, page: 1 } },
        ),
      );
    } else {
      const controls: RenderNode[] = [
        text("   ", "muted"),
        text("‹ prev", "link", { name: "page", data: { root: session.id, page: page - 1 } }),
        text(` · ${start + 1}–${end}/${ordered.length} (${page + 1}/${totalPages})`, "muted"),
      ];
      if (page + 1 < totalPages) {
        controls.push(
          text(" · ", "muted"),
          text(`next › (+${ordered.length - end})`, "link", { name: "page", data: { root: session.id, page: page + 1 } }),
        );
      }
      controls.push(
        text(" · ", "muted"),
        text("collapse", "link", { name: "page", data: { root: session.id, page: 0 } }),
      );
      rows.push({ kind: "row", children: controls });
    }
  }
  for (const root of pageByRoot.keys()) {
    if (!activeRoots.has(root)) pageByRoot.delete(root);
  }
  return { kind: "column", children: rows };
}

export function registerSessions(api: TuiExtensionApi): void {
  const pageByRoot = new Map<string, number>();
  api.registerPanel({
    id: "sessions",
    title: "Sessions",
    replaces: "sessions",
    render: ({ context, width }) => render(context.sessions, width, pageByRoot),
    onAction: (action) => {
      if (action.name === "page") {
        const target = pageAction(action.data);
        if (!target) return { invalidate: false };
        if (target.page === 0) pageByRoot.delete(target.root);
        else pageByRoot.set(target.root, target.page);
        return { invalidate: true };
      }
      const id = actionId(action.data);
      if (!id) return { invalidate: false };
      return { invalidate: false, commands: [action.button === "right" ? { command: "session.menu", id } : { command: "session.open", id, token: "open" }] };
    },
    onResult: (result) => result.ok ? { invalidate: false } : { invalidate: false, notice: `Open failed: ${result.error ?? "unknown error"}` },
  });
}
