// A scenario for `bun run dev` in the hya repo (docs/developers/contributing.md#tui-development):
// `task` cards that embed a child session's transcript. Each prompt starts a
// child session, streams its work, and finishes the card.
import { defineScenario } from "@hya/tui-dev";

const lead = { id: "hysec_lead", title: "Mini agents", agent: "hya-bare", workdir: "/workspace", projectId: "prj_work", kind: "SESSION_KIND_PROJECT" as const };

function said(id: string, text: string, agent = "hya-bare") {
  return { id, role: "ROLE_ASSISTANT", agent, model: "fake/model", parts: [{ id: `${id}_t`, text: { text } }], finish: "FINISH_REASON_STOP" };
}

export default defineScenario({
  name: "task-cards",
  description: "A finished task card with its child transcript; each prompt runs another task in a new child session.",
  bundles: ["example/mini-agents"],
  seed: {
    sessions: [lead, { ...lead, id: "hysec_child_1", title: "Scout", parent: "hysec_lead" }],
    messages: {
      hysec_lead: [{
        id: "m1", role: "ROLE_ASSISTANT", agent: "hya-bare", model: "fake/model", finish: "FINISH_REASON_STOP",
        parts: [{ id: "m1_task", toolCall: {
          tool: "task", state: "TOOL_EXECUTION_STATE_OK",
          inputJson: JSON.stringify({ agent: "hya-scout", description: "List the bundle folders" }),
          outputJson: JSON.stringify({ child_session_id: "hysec_child_1" }),
        } }],
      }],
      hysec_child_1: [said("c1", "builtin/, examples/, extra/, shared/", "hya-scout")],
    },
  },
  async onPrompt(ctx, prompt) {
    const child = `hysec_child_${ctx.backend.sessions.length}`;
    ctx.backend.sessions.push({ ...lead, id: child, title: prompt.text, parent: prompt.session });
    ctx.backend.messages.set(child, []);
    await Promise.all([
      ctx.toolCall("task", { agent: "hya-scout", description: prompt.text }, { runMs: 1500, output: { child_session_id: child } }),
      ctx.streamReply(`Working on: ${prompt.text}\nRead 3 files, found 2 matches.`, { session: child, delayMs: 40 }),
    ]);
    await ctx.streamReply("The scout finished.", { session: prompt.session });
  },
  actions: {
    "Fail a task": (ctx) => ctx.toolCall("task", { agent: "hya-scout", description: "Read a missing file" }, { session: "hysec_lead", runMs: 500, error: "no such file: missing.md" }),
  },
});
