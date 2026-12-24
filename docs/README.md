# Hya Documentation

Hya is an open-source, local-first AI coding runtime that works inside your terminal, browser, and code editor while keeping your files and session history on your own machine. Bring any model provider you choose—or explore offline right away—and scale from everyday interactive edits to verified multi-agent workflows.

## Get Started

- **[What is Hya?](getting-started/introduction.md)** — How Hya works, local-first privacy, shared terminal and browser views, and ways to run it.
- **[Installation](getting-started/installation.md)** — One-line install on Linux, macOS, and Windows (WSL 2), bundle profiles, updates, and uninstalling.
- **[5-Minute Quickstart](getting-started/quickstart.md)** — Open Hya in a project, connect a model, edit files with `@file`, approve prompts, and `/undo` changes.

## Everyday Guides

- **[Interactive Mode](guide/interactive.md)** — Working in the Terminal TUI and Browser WebUI, `@file` mentions, `!shell` commands, `/diff`, `/undo`, and session branches.
- **[Models & Authentication](guide/models-and-auth.md)** — Connecting Anthropic, OpenAI, Gemini, Grok, OpenRouter, or local servers with API keys, OAuth, and model roles.
- **[Migrating from Claude Code, Codex & Pi](guide/migrating-to-hya.md)** — Importing providers, credentials, MCP servers, commands, skills, and instruction files with `hya migrate`.
- **[Projects & Permissions](guide/projects-and-permissions.md)** — Multi-root projects, repository checkout trust, permission modes, and `permissions.toml` rules.
- **[Context & Memory](guide/context-and-memory.md)** — Teaching Hya project conventions with `AGENTS.md` and how automatic 80% context compaction works.
- **[Skills, Commands & MCP](guide/skills-commands-and-mcp.md)** — Using `SKILL.md` playbooks, custom `/commands`, Model Context Protocol servers, and Code Mode.
- **[Subagents & Workflows](guide/subagents-and-workflows.md)** — Delegating parallel tasks to isolated subagents and running multi-stage `*.hya.md` workflows.
- **[Editor Integration](guide/editor-integration.md)** — Driving Hya inside Zed and other Agent Client Protocol (ACP v1) code editors via `hya acp`.

## Advanced & Operations

- **[Headless & Automation](advanced/automation.md)** — Scripting and CI runs with `hya exec`, `-p`, judge-verified `hya goal`, and command-verified `hya loop`.
- **[Background Daemon & Remote Relay](advanced/daemon-and-relay.md)** — Managing `hya server` and pairing owner and visitor devices over a self-hosted server or Cloudflare Worker.
- **[Profiles & Bundles](advanced/profiles-and-bundles.md)** — Composing configuration profiles (`profiles/*.toml`), distribution profiles, and `.hyabundle` packages.
- **[Offline Mirrors & Source Builds](advanced/offline-and-source.md)** — Air-gapped installations, bundle mirrors, installer environment overrides, and building from source.
- **[Limits & Tuning](advanced/tuning.md)** — Concurrency caps, storage budgets, diagnostics, and runtime tuning.

## Reference

- **[CLI Reference](reference/cli.md)** — Every `hya` command, subcommand, global flag, and exit code.
- **[Configuration Reference](reference/configuration.md)** — `config.toml`, `models.toml`, `permissions.toml`, `tool-priority.toml`, `tui.toml`, profiles, and file locations.
- **[Slash Commands & Keybindings](reference/commands-and-keybindings.md)** — Interactive `/commands`, keyboard shortcuts, and custom keybindings.
- **[Tools & Bundles](reference/tools-and-bundles.md)** — Core tools, built-in agent roles, the 21 bundles in the `default` profile, and optional bundles.
- **[Troubleshooting](reference/troubleshooting.md)** — Fixes for common daemon, port, permission, auth, and relay issues.

## Extending & Developing

- **[Extending Hya: Overview](developers/extending-overview.md)** — Choosing the right extension layer, from `AGENTS.md` and Skills up to Native ABI v3 bundles.
- **[Authoring Skills, Commands & Workflows](developers/authoring-skills-and-workflows.md)** — Writing `SKILL.md` guides, `.hya/commands/*.md` templates, and `*.hya.md` pipelines.
- **[Building & Publishing Bundles](developers/bundles.md)** — Packaging `.hyabundle` archives, `bundle.yaml` manifests, and static registries.
- **[Plugins & Hooks](developers/plugins-and-hooks.md)** — Extending tool execution and lifecycle events with out-of-process plugins and hooks.
- **[TUI Extensions](developers/tui-extensions.md)** — Building sandboxed custom panels, status items, and slash commands with `@hya/tui-sdk`.
- **[hya-bus](developers/hya-bus.md)** — Publishing, discovering and invoking versioned capabilities across native plugins.
- **[Native Runtime ABI v3](developers/native-abi.md)** — Authoring compiled Rust and C bundles against the versioned ABI v3 boundary.
- **[Protocol & SDK](developers/protocol-and-sdk.md)** — Integrating custom clients over `/v2` HTTP/SSE/WebSocket, gRPC, and the Rust `hya-sdk`.
- **[ACP Session Steering](developers/acp-steering.md)** — Pre-standard `_session/steering` contract for injecting a user message into an active ACP prompt.
- **[Generated API Reference](protocol/api-reference.md)** — Complete `hya.v2` service, endpoint, and message schemas.
- **[Contributing to Hya](developers/contributing.md)** — Workspace architecture, crate boundaries, local development loop, and testing standards.
