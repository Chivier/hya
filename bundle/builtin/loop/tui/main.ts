/**
 * `/loop` slash command contributed by `hya/loop`.
 * Starts, reads, and stops the loop of the open session through the bundle's
 * `POST /start`, `GET /state`, and `POST /stop` routes.
 */
import { defineTuiExtension, type ExtensionContext, type HandlerResult, type TuiExtensionApi } from "@hya/tui-sdk";
import { parseStart, usage } from "./args";

type RunState = { status?: string; summary?: string; outcome?: string };
function describe(state: RunState | undefined): string {
  switch (state?.status) {
    case "running":
      return `Loop running: ${state.summary ?? ""}`;
    case "finished":
      return `Loop ${state.outcome ?? "finished"}`;
    case "failed":
      return `Loop failed: ${state.outcome ?? "unknown error"}`;
    default:
      return `No loop in this session. ${usage}`;
  }
}

export default defineTuiExtension({
  activate(api: TuiExtensionApi): void {
    api.registerCommand({
      name: "loop",
      description: "Iterate toward a target until an independent verifier or a shell check stops the run",
      argumentHint: "<target> [--budget <n>] [--until <cmd> | --while <cmd>] | status | stop",
      execute: async ({ args }, context: ExtensionContext): Promise<HandlerResult> => {
        const text = args.trim();
        const sessionId = context.session?.id;
        if (!sessionId) return { notice: "Open a session before starting a loop" };
        try {
          if (!text || text === "status") {
            return { notice: describe(await api.bundleApi.get<RunState>("/state", { sessionId })) };
          }
          if (text === "stop") {
            const reply = await api.bundleApi.post<{ stopping?: boolean }>("/stop", {}, { sessionId });
            return { notice: reply?.stopping ? "Stopping the loop" : "No loop is running in this session" };
          }
          const body = parseStart(text);
          if (typeof body === "string") return { notice: body };
          const state = await api.bundleApi.post<RunState>("/start", body, { sessionId });
          return { notice: `Loop started: ${state?.summary ?? body.target}` };
        } catch (error) {
          return { notice: `Loop: ${error instanceof Error ? error.message : String(error)}` };
        }
      },
    });
  },
});
