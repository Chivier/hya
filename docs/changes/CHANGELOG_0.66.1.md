# 0.66.1

## Tool failures

- **Identify the failing tool (#510).** New tool errors include the called tool name, category, specific code and message. When available, Hya also provides a correction, retry guidance and details such as the valid line range for a read. A completed Bash command with a nonzero exit status still returns a normal tool result.
- **Read the same diagnostic in scripts and clients (#510).** Inspect `event.value.error` in `hya exec --json` or parse `errorJson` on v2 tool parts and state changes. Existing clients can keep using `errorCode` and `errorMessage`. See the [tool failure reference](https://github.com/chrono-foundry/hya/blob/v0.66.1/docs/reference/cli.md#tool-failures) for the schema and how to handle older sessions.
