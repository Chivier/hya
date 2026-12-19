# Extending Hya

You can customize almost every part of Hya—its repo rules, slash commands, tools, subagents, multi-step workflows, approval policies, HTTP APIs, and terminal UI—without forking or recompiling Hya itself.

Most customizations take nothing more than a Markdown file or a few lines of TOML. Write code only when you need custom runtime behavior.

## Choose the Lightest Tool for the Job

| Goal | Mechanism | What you write | Guide |
| --- | --- | --- | --- |
| Connect two native plugins through a versioned contract | hya-bus | A capability provider and a session-scoped consumer | [hya-bus](hya-bus.md) |
| Set rules that apply to **every** chat in a repo | `AGENTS.md` | Markdown in `<repo>/AGENTS.md` or `~/.config/hya/AGENTS.md` | [Context, Memory & AGENTS.md](../guide/context-and-memory.md) |
| Share domain playbooks loaded **only when needed** | `SKILL.md` | Markdown in `.hya/skills/<name>/SKILL.md` | [Authoring Skills, Commands & Workflows](authoring-skills-and-workflows.md#writing-skills-skillmd) |
| Save a reusable prompt shortcut like `/review-pr` | Slash Commands | Markdown template in `.hya/commands/<name>.md` | [Authoring Skills, Commands & Workflows](authoring-skills-and-workflows.md#custom-slash-commands-hyacommandsnamemd) |
| Run a repeatable multi-agent pipeline (`plan → code → review`) | Workflows | `*.hya.md` with a `flowchart TD` graph in `.hya/workflows/` | [Authoring Skills, Commands & Workflows](authoring-skills-and-workflows.md#multi-stage-workflows-hyamd) |
| Connect existing external tools (GitHub, DBs, browsers) | MCP Servers | `[mcp.<name>]` in `~/.config/hya/config.toml` | [Skills, Commands & MCP](../guide/skills-commands-and-mcp.md) |
| Add custom tools, lifecycle hooks, or HTTP routes in a subprocess | Sidecar Plugins | Bun JS module or any stdio NDJSON JSON-RPC 2.0 binary | [Sidecar Plugins, Custom Tools & Hooks](plugins-and-hooks.md) |
| Distribute agents, skills, commands, workflows, tools, CLI subcommands, or UI as one package | `.hyabundle` | `bundle.yaml` (`schema_version: 2`) or single-file `bundle.hya.md` | [Creating & Publishing Bundles](bundles.md) |
| Add custom workspace panes, status badges, slash commands, or tool-call cards to the TUI | `@hya/tui-sdk` v2 | Sandboxed TypeScript (`tui:` in `bundle.yaml`) | [TUI Extensions (`@hya/tui-sdk`)](tui-extensions.md) |
| Build compiled tools, projection reducers, hooks, conduits, services, or model providers | Native ABI v3 | Rust `cdylib` (`hya-bundle-sdk`, `abi_version: 3`) | [Native ABI v3 & Rust Bundle SDK](native-abi.md) |
| Drive Hya sessions from your own web app, bot, or CLI | `hya.v2` API & `hya-sdk` | HTTP/JSON + SSE, WebSocket, gRPC, or Rust `hya-sdk` | [`hya.v2` Protocol & Client SDK](protocol-and-sdk.md) · [API Reference](../protocol/api-reference.md) |

## Start Small, Grow Only When You Need Code

1. **Start with Markdown.** Most team setups need only a concise `AGENTS.md` for repo conventions, a couple of `.hya/commands/*.md` prompt shortcuts, and a `SKILL.md` for tricky subsystems like database migrations or release checklists.
2. **Step up to Workflows (`*.hya.md`) when one agent shouldn't grade its own homework.** Declare a stage graph where a dedicated reviewer session checks the implementer's work before signing off.
3. **Add a Sidecar Plugin when you need live code.** Use a small Bun script or a JSON-RPC 2.0 binary in any language to expose a custom tool, block dangerous shell commands in `tool.execute.before`, or adjust model parameters per turn.
4. **Package a `.hyabundle` when you want to share or version your setup.** One deterministic `.hyabundle` file can bundle Markdown assets, MCP configs, JS or Native ABI v3 code, CLI commands, and `@hya/tui-sdk` v2 panels—ready to install from disk or publish to a static HTTPS registry.
5. **Drop down to Native ABI v3 or `hya.v2` when building infrastructure.** Write a Rust `cdylib` against `hya-bundle-sdk` when you need zero-overhead event conduits, durable projection state, or a custom model provider; talk to `hya.v2` directly when embedding Hya inside another application.

## First-Party Parity & Claude Code Compatibility

Extensions you write have the exact same capabilities as Hya's built-in features. First-party bundles—including subagents, workflows, plan mode, and workspace sidebar panels—load through the same public [Native ABI v3](native-abi.md) and [`@hya/tui-sdk` v2](tui-extensions.md) contracts available to every bundle author. Running `hya --bare` boots the 8-tool core with zero bundles loaded so you can test or replace any higher-level capability cleanly.

Already built plugins for **Claude Code**? Install them directly as a Hya bundle without rewriting your skills, commands, agents, `.mcp.json`, or hooks:

```sh
hya bundle install --claude ./my-claude-plugin
```

See [Creating & Publishing Bundles](bundles.md) for how Claude Code plugin manifests and hook events map into a `.hyabundle`.
