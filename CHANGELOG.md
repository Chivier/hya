# 0.68.5

## Behavior changes

- **Subagents start without asking (#728).** Starting a subagent no longer prompts in any permission mode, as the documentation already said. Each action of a subagent is still checked. Add `Task` or `Task(<agent>)` to `ask` or `deny` in `permissions.toml` to control which subagents may start. In Auto mode the reviewer now sees what a subagent does and not its start; `ask = ["Task"]` brings that review back. `hya/multi-agent` 0.2.10 also lets subagents hand in their reports without a prompt.
- **File denies also cover paths that a shell command names (#733).** With `Read(.env)` in `deny`, `cat .env` and `head < .env` are refused, in `bypass` too. `Edit(...)` and `Write(...)` denies block redirections such as `> .env`. This can refuse commands that ran before, such as `ls -l .env`. Only literal paths count, so this is no sandbox. See [permission rules](https://hyagent.ai/docs/guide/projects-and-permissions/).

## Changes

- **Start every new session in a bundle's permission mode (#732).** Set `default_mode = "Auto"` or `default_mode = "<bundle-id>/<mode-id>"` in `permissions.toml`. Existing sessions keep their mode. If the bundle is missing or disabled, the session asks.
- **Give a third-party bundle every tool (#731).** `full_tool_plane = ["<bundle-id>"]` under `[bundles]` lets the agents of that bundle use your MCP servers, your skills and the tools of other bundles. Permission rules still apply. Name only bundles you trust with those tools.
- **Model rounds no longer wait for a scan of the working directory (#727).** Monitoring starts with the first `workspace.state` query. Changes made and undone before that query have no history.

## Fixes

- **`hya exec` waits for MCP servers before its first request (#729).** The model did not see their tools in the first request. A server that does not answer holds the run up for at most its `timeout_ms` per step (30 seconds by default).
- **Bundles that did not load are listed as `failed` (#730).** `hya bundle list`, the API and the TUI showed them as active. They now give the reason.
- **Results of background executions survive a restart (#735).** After a restart, the model is told about background executions that finished or were lost before it had been notified.
