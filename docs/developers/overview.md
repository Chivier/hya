# Developer Basics

Choose an extension point, build a client, or contribute to Hya.

- [Extending Hya](extending-overview.md) — Choosing the right extension layer, from `AGENTS.md` and Skills up to Native ABI v3 bundles.
- [Authoring Skills, Commands & Workflows](authoring-skills-and-workflows.md) — Writing `SKILL.md` guides, `.hya/commands/*.md` templates, and multi-stage agent scripts.
- [Building & Publishing Bundles](bundles.md) — Packaging `.hyabundle` archives, `bundle.yaml` manifests, and static registries.
- [Plugins & Hooks](plugins-and-hooks.md) — Extending tool execution and lifecycle events with out-of-process plugins and hooks.
- [TUI Extensions](tui-extensions.md) — Building sandboxed custom panels, status items, and slash commands with `@hya/tui-sdk`.
- [hya-bus](hya-bus.md) — Publishing, discovering and invoking versioned capabilities across native plugins.
- [Native Runtime ABI v3](native-abi.md) — Authoring compiled Rust and C bundles against the versioned ABI v3 boundary.
- [Protocol & SDK](protocol-and-sdk.md) — Integrating custom clients over `/v2` HTTP/SSE/WebSocket, gRPC, and the Rust `hya-sdk`.
- [ACP Session Steering](acp-steering.md) — Pre-standard `_session/steering` contract for injecting a user message into an active ACP prompt.
- [Generated API Reference](../protocol/api-reference.md) — Complete `hya.v2` service, endpoint, and message schemas.
- [Contributing to Hya](contributing.md) — Workspace architecture, crate boundaries, local development loop, and testing standards.
