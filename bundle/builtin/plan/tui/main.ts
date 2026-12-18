/**
 * `hya/plan` TUI extension (`@hya/tui-sdk` v2):
 * - Renders `plan_exit` (and alias `plan`) tool calls as a dedicated approval card.
 * - Contributes a `Plan` status badge while the open session runs the `hya-plan` agent.
 * - Contributes `/plan`: plan a request read-only, then implement it once approved.
 */
import { defineTuiExtension, unwrapToolOutput, type ExtensionContext, type HandlerResult, type ToolCardPresentation, type ToolCallInput, type TuiExtensionApi } from "@hya/tui-sdk";

type RunState = { status?: string; summary?: string; outcome?: string };

const usage = "Usage: /plan <request> | /plan status | /plan stop";

function describe(state: RunState | undefined): string {
  switch (state?.status) {
    case "running":
      return `Planning: ${state.summary ?? ""}`;
    case "finished":
      return `Plan: ${state.outcome ?? "finished"}`;
    case "failed":
      return `Plan failed: ${state.outcome ?? "unknown error"}`;
    default:
      return `No plan run in this session. ${usage}`;
  }
}

function renderPlanExitCard(input: ToolCallInput): ToolCardPresentation {
  const statusMeta = (() => {
    switch (input.status) {
      case "completed":
        return "approved";
      case "error":
        return "rejected";
      case "running":
        return "awaiting approval of the plan";
      default:
        return "preparing plan exit";
    }
  })();

  const result = unwrapToolOutput(input.output);
  const detail = typeof result === "string" && result.trim()
    ? result.trim()
    : input.status === "completed"
      ? "The user approved the plan."
      : input.status === "running"
        ? "Confirm in the prompt dock to approve the plan."
        : input.summary || "Asking for approval of the plan.";

  return {
    summary: "Plan Approval",
    statusChip: statusMeta,
    expandedByDefault: true,
    ...(input.error ? {} : { body: { kind: "text", text: detail, style: { color: "muted" } } }),
  };
}

export default defineTuiExtension({
  activate(api: TuiExtensionApi): void {
    api.registerToolRenderer({
      id: "plan-exit-card",
      tools: ["plan_exit", "plan", "plan__plan_exit"],
      priority: 10,
      render: (input) => renderPlanExitCard(input),
    });

    api.registerCommand({
      name: "plan",
      description: "Plan a request read-only, then implement it once you approve the plan",
      argumentHint: "<request> | status | stop",
      execute: async ({ args }, context: ExtensionContext): Promise<HandlerResult> => {
        const text = args.trim();
        const sessionId = context.session?.id;
        if (!sessionId) return { notice: "Open a session before planning" };
        try {
          if (!text || text === "status") {
            return { notice: describe(await api.bundleApi.get<RunState>("/state", { sessionId })) };
          }
          if (text === "stop") {
            const reply = await api.bundleApi.post<{ stopping?: boolean }>("/stop", {}, { sessionId });
            return { notice: reply?.stopping ? "Stopping the plan run" : "No plan run in this session" };
          }
          const state = await api.bundleApi.post<RunState>("/start", { request: text }, { sessionId });
          return { notice: `Planning: ${state?.summary ?? text}` };
        } catch (error) {
          return { notice: `Plan: ${error instanceof Error ? error.message : String(error)}` };
        }
      },
    });

    api.registerStatusItem({
      id: "plan-mode",
      label: "Plan",
      priority: 2,
      render: ({ context }) => {
        const agent = context.session?.agent ?? "";
        if (agent === "hya-plan" || agent === "plan") {
          return "PLAN (read-only)";
        }
        return null;
      },
    });
  },
});
