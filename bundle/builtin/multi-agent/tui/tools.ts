import {
  asRecord, unwrapToolOutput,
  type ExtensionContext, type RenderNode, type ToolCallInput, type ToolCardPresentation, type TuiExtensionApi,
} from "@hya/tui-sdk";
import { buildSubagentRows, type MultiAgentUiState, type SubagentRow } from "./state";

function text(value: unknown): string | undefined {
  return typeof value === "string" ? value : undefined;
}

function preview(raw: string, max: number): string {
  const single = raw.replace(/\s+/g, " ").trim();
  return single.length <= max ? single : `${single.slice(0, max - 1)}…`;
}

const statusColors: Record<string, string> = { running: "activity", starting: "activity", waiting: "warning", done: "success", failed: "error", cancelled: "warning" };
const statusGlyphs: Record<string, string> = { running: "●", starting: "●", waiting: "◌", done: "✓", failed: "✗", cancelled: "!" };

const MAX_VISIBLE_TASK_MEMBERS = 20;

interface TaskCardEntry {
  readonly order: number;
  readonly child?: string;
  readonly who: string;
  readonly title: string;
  readonly status: string;
  readonly color: string;
  readonly badge: string;
  readonly summary?: string;
}

function taskStatusPriority(status: string): number {
  switch (status) {
    case "waiting":
      return 0;
    case "failed":
      return 1;
    case "running":
    case "starting":
      return 2;
    case "cancelled":
      return 3;
    default:
      return 4;
  }
}

function formatStatusHistogram(entries: readonly { readonly status: string }[]): string {
  const counts = new Map<string, number>();
  for (const entry of entries) {
    counts.set(entry.status, (counts.get(entry.status) ?? 0) + 1);
  }
  const order = ["running", "starting", "waiting", "failed", "done", "cancelled", "idle", "archived"];
  const parts: string[] = [];
  for (const key of order) {
    const n = counts.get(key);
    if (n) {
      parts.push(`${n} ${key}`);
      counts.delete(key);
    }
  }
  for (const [key, n] of counts) {
    if (n) parts.push(`${n} ${key}`);
  }
  return parts.join(" · ");
}

function pushEntryNodes(children: RenderNode[], entry: TaskCardEntry): void {
  const action = entry.child ? { action: { name: "open-child", data: entry.child } } : {};
  children.push(
    { kind: "row", children: [
      { kind: "text", text: `${statusGlyphs[entry.status] ?? "○"} `, style: { color: entry.color }, ...action },
      { kind: "text", text: entry.title, style: { bold: true }, ...action },
      ...(entry.who !== entry.title ? [{ kind: "text", text: ` · ${entry.who}`, style: { color: "muted" }, ...action } as const] : []),
      ...(entry.child ? [{ kind: "text", text: "  open ↗", style: { color: "focus" }, ...action } as const] : []),
    ] },
    { kind: "row", children: [
      { kind: "text", text: `  ${entry.badge}`, style: { color: entry.color } },
      ...(entry.summary ? [{ kind: "text", text: ` · ${entry.summary}`, style: { color: "muted" } } as const] : []),
    ] },
  );
}

/**
 * A `task` card: per subagent, its session's title (a click opens the
 * session) and, below, its status and what it reports doing (selectable text). Both follow the
 * subagent live: the renderer watches the session list and the bundle state.
 */
function taskCard(call: ToolCallInput, context: ExtensionContext, rows: readonly SubagentRow[]): ToolCardPresentation {
  const input = asRecord(call.input);
  const output = asRecord(call.output);
  const metadata = asRecord(output.metadata);
  const batch = Array.isArray(input.tasks) ? input.tasks : input.members;
  const specs = Array.isArray(batch) ? batch.map(asRecord) : [];
  const outcomes = Array.isArray(metadata.members) ? metadata.members.map(asRecord) : [];
  const agent = text((specs[0] ?? input).subagent_type) || text(metadata.subagent_type) || "hya-task";
  const description = text((specs[0] ?? input).description) ?? text(output.title) ?? "";
  const count = Math.max(specs.length, outcomes.length);
  const sessionById = new Map((context.sessions?.items ?? []).map((item) => [item.id, item]));
  const rowBySession = new Map(rows.map((item) => [item.sessionId, item]));
  const entries: TaskCardEntry[] = [];
  for (let index = 0; call.status !== "error" && index < (count || 1); index++) {
    const spec = count ? specs[index] ?? {} : input;
    const outcome = count ? outcomes[index] ?? {} : metadata;
    const child = text(outcome.sessionId) || text(outcome.session) || (!count ? text(output.child_session_id) : undefined);
    const handle = text(outcome.handle) || text(outcome.member);
    const who = handle || (count ? text(outcome.subagent_type) || text(spec.subagent_type) || "hya-task" : agent);
    const detail = count ? text(outcome.description) ?? text(spec.description) : description;
    const session = child ? sessionById.get(child) : undefined;
    const row = child ? rowBySession.get(child) : undefined;
    const title = session?.title || detail || who;
    // A member's live state wins; an idle row (also what a bare session yields) yields to a final report
    // (completed, error); a launch report ("running") stands in only until the session says more.
    const reported = text(outcome.status);
    const launched = reported === "running" || reported === "starting";
    const active = row?.status && row.status !== "idle" ? row.status : undefined;
    const raw = session?.waiting ? "waiting"
      : active ?? (reported && !launched ? reported
        : session ? session.busy ? "running" : "idle"
        : row?.status ?? reported ?? (call.status === "pending" ? "starting" : call.status));
    const status = raw === "completed" ? "done" : raw === "error" ? "failed" : raw;
    const color = statusColors[status] ?? "muted";
    const badge = status === "waiting" ? "waiting for approval or an answer" : status;
    // The member's summary falls back to its task, which the title already says.
    const live = row?.summary && row.summary !== title && row.summary !== detail ? row.summary : undefined;
    const summary = live ?? (count ? text(outcome.summary) : undefined);
    entries.push({
      order: index,
      ...(child ? { child } : {}),
      who,
      title,
      status,
      color,
      badge,
      ...(summary ? { summary } : {}),
    });
  }

  const children: RenderNode[] = [];
  if (entries.length <= MAX_VISIBLE_TASK_MEMBERS) {
    for (const entry of entries) pushEntryNodes(children, entry);
  } else {
    const histogram = formatStatusHistogram(entries);
    children.push({
      kind: "text",
      text: `${entries.length} subagents · ${histogram}`,
      style: { color: "heading", bold: true },
    });
    const visible = [...entries]
      .sort((a, b) => taskStatusPriority(a.status) - taskStatusPriority(b.status) || a.order - b.order)
      .slice(0, MAX_VISIBLE_TASK_MEMBERS)
      .sort((a, b) => a.order - b.order);
    for (const entry of visible) pushEntryNodes(children, entry);
    const hidden = entries.length - visible.length;
    if (hidden > 0) {
      children.push({
        kind: "text",
        text: `… +${hidden} more subagents (open /subagents to inspect all)`,
        style: { color: "muted" },
      });
    }
  }

  return {
    // A batch lists each task below; the header counts them.
    summary: [agent, count > 1 ? `${count} subagents` : description].filter(Boolean).join(" · "),
    expandedByDefault: true,
    body: { kind: "column", children },
  };
}

function reportCard(call: ToolCallInput): ToolCardPresentation {
  const args = asRecord(call.input);
  const outcome = typeof args.outcome === "string" ? args.outcome.toLowerCase() : "done";
  const lines: RenderNode[] = [];
  if (typeof args.result === "string" && args.result) {
    lines.push({ kind: "text", text: preview(args.result, 200) });
  }
  return {
    summary: `report · ${outcome}`,
    statusChip: outcome,
    expandedByDefault: true,
    body: { kind: "column", children: lines },
  };
}

export function registerToolCards(api: TuiExtensionApi, ui: MultiAgentUiState): void {
  api.registerToolRenderer({
    id: "task-card",
    tools: ["task", "multi-agent__task"],
    watch: ["sessions", "extension_state"],
    // The bundle state, which follows each member live, not the /subagents pane's last `/members` snapshot.
    render: (call, { context }) => taskCard(call, context, buildSubagentRows(context, api.extensionState.get(), { ...ui, apiSnapshot: undefined, showArchived: true })),
    onAction: ({ name, data }) => {
      if (name === "open-child" && typeof data === "string") {
        return { commands: [{ command: "session.open", id: data, exact: true }] };
      }
    },
  });
  api.registerToolRenderer({
    id: "report-card",
    tools: ["report", "multi-agent__report"],
    priority: 10,
    render: reportCard,
  });
  api.registerToolRenderer({
    id: "member-tools",
    tools: ["list_agents", "search_agent", "archive", "wait", "multi-agent__list_agents", "multi-agent__search_agent", "multi-agent__archive", "multi-agent__wait"],
    render: (call) => {
      const detail = unwrapToolOutput(call.output);
      const output = text(detail) ?? (detail === undefined ? undefined : JSON.stringify(detail, null, 2));
      return {
        summary: call.summary,
        ...(output ? { body: { kind: "text", text: output.slice(0, 2048) } } : {}),
      };
    },
  });
}
