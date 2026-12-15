# 0.66.0

## Before running unattended jobs

- **Fresh local headless sessions can now run commands and change files without prompting (#507).** A new local `hya exec`, `hya -p`, `hya goal` or `hya loop` uses `bypass` when no permission mode, `allow` or `ask` rule applies. This automatic mode respects `deny` rules. Resumed sessions, server policy and checkout trust keep their previous behavior.
- To retain the previous approval policy, set `default_mode = "default"` in `permissions.toml`. For a narrow CI job, use `default_mode = "dont_ask"` with explicit allow rules. Isolate untrusted jobs at the operating system level. See the [automation guide](https://github.com/chrono-foundry/hya/blob/v0.66.0/docs/advanced/automation.md#headless-checkout-trust-and-permissions).

## Workflow execution

- **Run a focused workflow with two tools (#506).** Use `hya exec --ephemeral --bare --actions --json '<prompt>'` to expose foreground commands and file writes. Hya can group independent calls, preserves their step boundaries during replay and gives the model the outcome of each action. The [CLI reference](https://github.com/chrono-foundry/hya/blob/v0.66.0/docs/reference/cli.md) describes the optional compact view for repeated records.
- **Reuse unchanged tool results (#506).** Hya caches large rendered results within one session and keeps their original event data. It checks visibility, truncation and action settings before reusing a result.
- **Correct streamed usage totals (#508).** When a Chat provider sends cache details separately from the prompt total, Hya now counts the cached part once. This corrects reported input usage without changing the model request.
