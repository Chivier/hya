# 0.67.4

## Reasoning effort

- **Lower an unsupported effort instead of failing (#654).** When a model does not list the requested effort, or its provider rejects it, Hya steps down `max` → `xhigh` → `high` → `medium` → `low` and continues the turn. `minimal` steps to `low`, and `none` never becomes an active effort. This also covers failover models and the model calls that bundles make through the host. An unknown effort label is still refused.
- **Show every downgrade (#654).** The TUI shows a warning, `hya exec` prints it to stderr, and ACP editors that support notices receive one. Clients can read the `hya/engine` `effort_fallback` event. The session remembers a level the provider rejected and does not send it again. An effort set as a preference, by an agent, in `config.toml` or by a failover model stays as you set it.
- **Send effort labels unchanged (#654).** The built-in OpenAI adapter sends `max` as `max` instead of `xhigh`, and steps down only if the model refuses it.
- **Accept `ultra` and `persistent` (#653).** `/effort`, `/model`, `--effort` and `#effort` suffixes accept both levels. They step down to `max` on models that do not support them.

## Fixes

- **Open ACP sessions when an MCP server is unavailable (#646).** An MCP server that cannot be reached or is rate limited while a session opens is skipped with a warning in the log. Before, it stopped the whole session from opening. Malformed MCP responses still fail.
- **Update running daemons before their bundles (#638).** Re-running the one-line installer switches every running daemon to the new release before it installs that release's bundles. Before, an old daemon could receive bundles it did not support, and starting subagents failed until `hya server restart`.

The official bundles are released separately and do not change with this version. The effort levels that ChatGPT, Grok, Gemini, OpenAI and Claude bundles list for each model, and sending `ultra` and `persistent` to ChatGPT models, need the next official bundle release.
