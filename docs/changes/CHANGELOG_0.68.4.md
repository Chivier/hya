# 0.68.4

## Breaking changes

- **`hya/workflow` is removed (#715).** Scripts in REPL Mode replace workflows described in Markdown (`*.hya.md`). The `workflow` tool, `hya workflow` and `/workflow` are gone, and an installed copy no longer loads. `hya update` names the bundle and the command to remove it. See [scripts for multi-stage work](https://hyagent.ai/docs/guide/subagents-and-workflows/#multi-stage-work-with-scripts) for the replacement.
- **REPL Mode is on by default (#715).** The model can call `repl-mode__run` to run scripts whose variables last for the session. MCP tools are now offered inside scripts. To offer the tools of a server directly as before, set `exposure = "direct"` on that server, or `tools.code.mode = "normal"` for all of them. `--bare` is unchanged.

## Changes

- **Support the Auto permission mode (#719).** With the `hya/auto-review` bundle, a reviewer model assesses the tool calls that would otherwise prompt you. Choose it with `/permissions Auto` or `hya exec --permission-mode Auto`. The current mode stays as it is until you do. See [Auto permission mode](https://hyagent.ai/docs/guide/auto-review/) for its limits.
- **Bundles can find the active permission, model and profile files (#719).** `CatalogReader` is now at revision 3. `hya/auto-review` needs it and does not install on 0.68.3 or earlier.
- **Select a permission mode for one run (#719).** `hya exec --permission-mode <ID>` accepts built-in modes and the modes of installed bundles.
- **Turn off thinking on more Chat endpoints (#719).** Set `disable_thinking_on_off` in a model's `compat` table for endpoints that need an explicit switch.

## Fixes

- **Subagents are available again (#715).** Since 0.68.1, `hya/multi-agent` was skipped at startup without a message, so `task` and the other subagent tools were missing.
- **Edit endpoint URLs with the arrow keys (#722).** Prompts for a custom API endpoint no longer insert escape sequences.
- **Apply a reasoning effort with Enter (#722).** Choosing a suggestion of `/effort` or `/think` now applies it instead of asking for another argument.
