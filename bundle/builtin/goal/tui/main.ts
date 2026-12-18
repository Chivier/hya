/**
 * `/goal` slash command contributed by `hya/goal`.
 * Starts, reads, and stops the goal of the open session through the bundle's
 * `POST /start`, `GET /state`, and `POST /stop` routes.
 */
import { defineTuiExtension, type ExtensionContext, type HandlerResult, type TuiExtensionApi } from "@hya/tui-sdk";

type RunState = { status?: string; summary?: string; outcome?: string };

const usage = "Usage: /goal <condition> | /goal status | /goal stop";

function describe(state: RunState | undefined): string {
  switch (state?.status) {
    case "running":
      return `Goal running: ${state.summary ?? ""}`;
    case "finished":
      return `Goal ${state.outcome ?? "finished"}`;
    case "failed":
      return `Goal failed: ${state.outcome ?? "unknown error"}`;
    default:
      return `No goal in this session. ${usage}`;
  }
}

export default defineTuiExtension({
  activate(api: TuiExtensionApi): void {
    api.registerCommand({
      name: "goal",
      description: "Work toward a goal until an independent reviewer confirms it",
      argumentHint: "<condition> | status | stop",
      execute: async ({ args }, context: ExtensionContext): Promise<HandlerResult> => {
        const text = args.trim();
        const sessionId = context.session?.id;
        if (!sessionId) return { notice: "Open a session before setting a goal" };
        try {
          if (!text || text === "status") {
            return { notice: describe(await api.bundleApi.get<RunState>("/state", { sessionId })) };
          }
          if (text === "stop") {
            const reply = await api.bundleApi.post<{ stopping?: boolean }>("/stop", {}, { sessionId });
            return { notice: reply?.stopping ? "Stopping the goal" : "No goal is running in this session" };
          }
          const state = await api.bundleApi.post<RunState>("/start", { goal: text }, { sessionId });
          return { notice: `Goal started: ${state?.summary ?? text}` };
        } catch (error) {
          return { notice: `Goal: ${error instanceof Error ? error.message : String(error)}` };
        }
      },
    });
  },
});
