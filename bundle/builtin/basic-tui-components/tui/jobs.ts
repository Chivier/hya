/**
 * The Jobs pane: live activity across the active turn, busy sessions,
 * waiting sessions, and running child sessions. Clicking a row opens
 * that session (or its root session).
 */
import type { ExtensionContext, RenderNode, TuiExtensionApi } from "@hya/tui-sdk";
import { actionId, text, truncate } from "./text";

type SessionItem = NonNullable<ExtensionContext["sessions"]>["items"][number];

const MAX_VISIBLE_CHILD_JOBS = 20;

function buildChildLabels(sessions: readonly SessionItem[]): Map<string, string> {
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

function render(context: ExtensionContext, width: number): RenderNode {
  const rows: RenderNode[] = [];
  const active = context.session;
  const sessions = context.sessions?.items ?? [];
  const childLabels = buildChildLabels(sessions);

  if (active?.busy && active.id) {
    const label = active.title || active.id;
    rows.push(
      text(
        truncate(`● ${label} · turn running`, width),
        "activity",
        { name: "open", data: { id: active.id } },
      ),
    );
  }

  const activeChildren: SessionItem[] = [];
  const topLevelRows: RenderNode[] = [];

  for (const session of sessions) {
    if (session.archived) continue;
    const isActiveRunning = Boolean(active?.busy && active.id === session.id);
    if (session.parent) {
      if (!session.busy && !session.waiting) continue;
      activeChildren.push(session);
      continue;
    }
    if (session.waiting) {
      topLevelRows.push(
        text(
          truncate(`◌ ${session.title || session.id} · waiting for input`, width),
          "warning",
          { name: "open", data: { id: session.id } },
        ),
      );
      continue;
    }
    if (session.busy && !isActiveRunning) {
      topLevelRows.push(
        text(
          truncate(`● ${session.title || session.id} · busy`, width),
          "warning",
          { name: "open", data: { id: session.id } },
        ),
      );
    }
  }

  if (activeChildren.length <= MAX_VISIBLE_CHILD_JOBS) {
    for (const session of activeChildren) {
      const state = session.waiting ? "waiting for input" : "running";
      const color = session.waiting ? "warning" : "activity";
      rows.push(
        text(
          truncate(`↳ ${childLabels.get(session.id) || session.agent} · ${state}`, width),
          color,
          { name: "open", data: { id: session.id } },
        ),
      );
    }
  } else {
    let waitingCount = 0;
    for (const child of activeChildren) {
      if (child.waiting) waitingCount += 1;
    }
    const runningCount = activeChildren.length - waitingCount;
    const visible = activeChildren
      .map((session, order) => ({ session, order, prio: session.waiting ? 0 : 1 }))
      .sort((a, b) => a.prio - b.prio || a.order - b.order)
      .slice(0, MAX_VISIBLE_CHILD_JOBS);
    for (const { session } of visible) {
      const state = session.waiting ? "waiting for input" : "running";
      const color = session.waiting ? "warning" : "activity";
      rows.push(
        text(
          truncate(`↳ ${childLabels.get(session.id) || session.agent} · ${state}`, width),
          color,
          { name: "open", data: { id: session.id } },
        ),
      );
    }
    const hidden = activeChildren.length - visible.length;
    const summary = [
      `… +${hidden} more active subagents`,
      runningCount ? `${runningCount} running` : "",
      waitingCount ? `${waitingCount} waiting` : "",
    ].filter(Boolean).join(" · ");
    rows.push(text(truncate(summary, width), "muted"));
  }

  rows.push(...topLevelRows);

  if (!rows.length) {
    return text("No active jobs. Busy sessions and waiting requests appear here live.", "muted");
  }

  return { kind: "column", children: rows };
}

export function registerJobs(api: TuiExtensionApi): void {
  api.registerPanel({
    id: "jobs",
    title: "Jobs",
    placement: "pane",
    replaces: "jobs",
    render: ({ context, width }) => render(context, width),
    onAction: (action) => {
      const id = actionId(action.data);
      if (!id) return { invalidate: false };
      return {
        invalidate: false,
        commands: [
          action.button === "right"
            ? { command: "session.menu", id }
            : { command: "session.open", id, token: "open" },
        ],
      };
    },
    onResult: (result) =>
      result.ok
        ? { invalidate: false }
        : { invalidate: false, notice: `Open failed: ${result.error ?? "unknown error"}` },
  });
}
