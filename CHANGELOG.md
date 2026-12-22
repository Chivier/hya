# 0.67.4

## Reasoning effort

- **Lower an unsupported effort instead of failing (#654).** When a model does not list the requested effort, or its provider rejects it, Hya steps down `max` → `xhigh` → `high` → `medium` → `low` and continues the turn. `minimal` steps to `low`, and `none` never becomes an active effort. This also covers failover models and the model calls that bundles make through the host. An unknown effort label is still refused.
- **Show every downgrade (#654).** The TUI shows a warning, `hya exec` prints it to stderr, and ACP editors that support notices receive one. Clients can read the `hya/engine` `effort_fallback` event. The session remembers a level the provider rejected and does not send it again. `/effort` saves the level the model lists. An effort already saved as a preference, or set by an agent, in `config.toml` or by a failover model, stays as you set it.
- **Send effort labels unchanged (#654).** The built-in OpenAI adapter sends `max` as `max` instead of `xhigh`, and steps down only if the model refuses it.
- **Accept `ultra` and `persistent` (#653).** `/effort`, `/model`, `--effort` and `#effort` suffixes accept both levels. They step down to `max` on models that do not support them.

## Fixes

- **Open ACP sessions when an MCP server is rate limited (#646).** An MCP server that is rate limited while a session opens, or an SSE server that cannot be connected, is skipped with a warning in the log. Before, it stopped the whole session from opening. Other startup failures, such as an HTTP server that cannot be reached, still do.
- **Update running daemons before their bundles (#638).** Re-running the one-line installer switches every running daemon to the new release before it installs that release's bundles. Before, an old daemon could receive bundles it did not support, and starting subagents failed until `hya server restart`.

## Until the next official bundle release

The official bundles are released separately and do not change with this version. With the current bundles:

- `ultra` and `persistent` always step down, also on ChatGPT models that offer them. Do not declare them in `models.toml` yet: the current bundles then send no effort and show no warning.
- `xhigh` is lowered to `high` on Gemini, and on Grok models whose catalog lists no levels. To keep it, declare the levels in `models.toml`, for example `reasoning = { variants = ["low", "medium", "high", "xhigh"] }`.
- The `task` tool still refuses an effort that the subagent's model does not list. It does not lower it.
