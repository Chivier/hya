import { defineTuiExtension, transcriptNode, type TuiExtensionApi } from "@hya/tui-sdk";

function text(value: unknown): string | undefined {
  return typeof value === "string" && value ? value : undefined;
}

function record(value: unknown): Record<string, unknown> {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
}

/** The `task` card: a header line, then the child session's live transcript. */
export default defineTuiExtension({
  activate(api: TuiExtensionApi): void {
    api.registerToolRenderer({
      id: "mini-task",
      tools: ["task"],
      render: (call) => {
        const input = record(call.input);
        const output = record(call.output);
        const agent = text(input.agent) ?? "hya-bare";
        const header = [agent, text(input.description)].filter(Boolean).join(" · ");
        const child = text(output.child_session_id);
        const error = text(output.error);
        return {
          summary: header,
          expandedByDefault: true,
          body: {
            kind: "column",
            children: [
              { kind: "text", text: error ? `${header} · failed: ${error}` : header },
              ...(child ? [transcriptNode(child)] : []),
            ],
          },
        };
      },
    });
  },
});
