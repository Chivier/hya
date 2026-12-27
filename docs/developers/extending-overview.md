# Extending Hya

Customize how Hya works in a repository, connect tools, or build your own client without recompiling Hya.

[Try a slash command](#extend-command) · [Package an extension](#extend-package) · [Import a Claude Code plugin](#extend-claude)

## Choose the Lightest Tool for the Job

<div class="docs-tabs" data-label="Extension options by task">

<div id="extend-prompts" data-tab="Markdown">

Use Markdown for instructions, reusable prompts and multi-stage tasks.

| Extension | When to use it |
| --- | --- |
| [`AGENTS.md`](../guide/context-and-memory.md) | Set conventions for a repository in `<repo>/AGENTS.md` or personal defaults in `~/.config/hya/AGENTS.md`. |
| [Slash command](authoring-skills-and-workflows.md#custom-slash-commands-hyacommandsnamemd) | Turn a prompt into a shortcut such as `/review-file` with `.hya/commands/<name>.md`. |
| [Skill](authoring-skills-and-workflows.md#writing-skills-skillmd) | Load a playbook and its supporting files on demand from `.hya/skills/<name>/SKILL.md`. |
| [Workflow](authoring-skills-and-workflows.md#multi-stage-workflows-hyamd) | Hand work between agents with a `flowchart TD` stage graph in `.hya/workflows/*.hya.md`. |

<details class="guide-detail">
<summary>Which instructions belong in a skill?</summary>

Keep rules that apply across tasks in `AGENTS.md`. Put a detailed release checklist in a skill so Hya can load it for releases. If a reviewer needs a separate session to check the implementation, give that review its own workflow stage.

</details>

</div>

<div id="extend-tools" data-tab="Tools">

Connect an existing server or implement behavior that runs during a session.

| Extension | When to use it |
| --- | --- |
| [MCP server](../guide/skills-commands-and-mcp.md) | Expose existing tools from a database, browser or code host through `[mcp.<name>]` in `config.toml`. |
| [Sidecar plugin](plugins-and-hooks.md) | Add tools, HTTP routes or lifecycle hooks in a Bun module or a subprocess using newline-delimited JSON-RPC 2.0 over stdio. |
| [Native ABI v3](native-abi.md) | Build a Rust `cdylib` with `hya-bundle-sdk` for compiled tools, projection reducers, hooks, conduits, services or model providers. |
| [`hya-bus`](hya-bus.md) | Connect a capability provider to a session-scoped consumer through a versioned contract. |

<details class="guide-detail">
<summary>Permissions and tool hooks</summary>

For approval rules, start with [Project permissions](../guide/projects-and-permissions.md). A sidecar can inspect a call in `tool.execute.before` when the decision requires custom logic. See [plugin hooks](plugins-and-hooks.md) for the request and response formats.

</details>

</div>

<div id="extend-ui" data-tab="UI & clients">

Choose where the interface runs.

| Extension | When to use it |
| --- | --- |
| [TUI extension](tui-extensions.md) | Register sandboxed TypeScript under `tui:` in `bundle.yaml`. Use `@hya/tui-sdk` v2 to add panes, status badges, commands or tool-call cards. |
| [Client API](protocol-and-sdk.md) | Drive sessions from a bot, CLI or application backend with `hya.v2` over HTTP/JSON, SSE, WebSocket or gRPC. |
| [Rust client](protocol-and-sdk.md#rust-client-sdk-hya-api--direct-grpc) | Enable the `client` feature on `hya-api` for the typed HTTP/SSE SDK and generated gRPC clients. |

<details class="guide-detail">
<summary>Connecting a browser application</summary>

Call the daemon from your application backend. Hya rejects direct browser requests, including WebSocket upgrades. Review [host and directory scoping](protocol-and-sdk.md#host-allowlist--directory-scoping) and the [API reference](../protocol/api-reference.md) before opening a session.

</details>

</div>

</div>

## Start Small, Grow Only When You Need Code

For a code review, start with a prompt you can run on one file. Add a workflow when the task needs separate sessions. Package the result when other projects need the same setup.

<div class="docs-tabs" data-label="Build and share a code review extension">

<div id="extend-command" data-tab="Command">

In a [trusted project](../guide/projects-and-permissions.md), save this template as `.hya/commands/review-file.md`.

```markdown
---
description: Review a file for regressions
argument-hint: "<file>"
---
Review @$1 for behavior changes and missing tests.
Report each finding with a line number and a way to reproduce it.
Leave the file unchanged.
```

In the TUI, run `/reload-commands`, then `/review-file src/parser.rs` with a file from your project. The command should appear in autocomplete and expand `$1` to the supplied path.

<details class="guide-detail">
<summary>If the command is missing</summary>

Check that the project root contains `.hya/commands/review-file.md` and the session can load project resources. A nested file such as `.hya/commands/git/review-file.md` registers as `/git/review-file`. See [command discovery](authoring-skills-and-workflows.md#command-discovery--frontmatter).

</details>

</div>

<div id="extend-flow" data-tab="Workflow">

For independent review, create a [workflow](authoring-skills-and-workflows.md#multi-stage-workflows-hyamd) with three stages.

1. **Plan** the change and list the behaviors to preserve.
2. **Implement** the change and record the tests that ran.
3. **Review** the diff in a separate session using the plan and test results.

<details class="guide-detail">
<summary>What to pass to the reviewer</summary>

Include the intended behavior, changed paths and exact test commands. Ask the reviewer to report reproducible failures. See [stage inputs and handoffs](authoring-skills-and-workflows.md#stage-dag-inputs--upstream-handoffs).

</details>

</div>

<div id="extend-package" data-tab="Bundle">

Use [Creating & Publishing Bundles](bundles.md) to put the command and workflow in a versioned package. Start with `bundle.yaml` (`schema_version: 2`) or a single-file `bundle.hya.md`.

Once you have a bundle directory, replace `./my-bundle` and the example archive name with your own. Verify it before and after packing.

```sh
hya bundle verify --strict ./my-bundle
hya bundle pack ./my-bundle ./acme-review-1.0.0.hyabundle
hya bundle verify --strict ./acme-review-1.0.0.hyabundle
```

<details class="guide-detail">
<summary>What else can a bundle contain?</summary>

A `.hyabundle` can also carry agents, skills, MCP configuration, JavaScript or native tools, CLI commands and TUI components. Distribute it as a file or publish it to a [static registry](bundles.md#publishing-to-a-static-registry-v2-catalog).

</details>

</div>

</div>

## First-Party Parity & Claude Code Compatibility

<div class="docs-tabs" data-label="Built-in features and plugin compatibility">

<div id="extend-builtins" data-tab="Built-in bundles">

First-party bundles use the public [Native ABI v3](native-abi.md) and [TUI SDK](tui-extensions.md) contracts. To compare a regular session with the core agent and no bundles, run

```sh
hya --bare
```

<details class="guide-detail">
<summary>What still loads in bare mode?</summary>

`--bare` keeps `AGENTS.md`, disk skills, MCP servers and plugins. Combine it with `--pure` to exclude those inputs too. See [CLI options](../reference/cli.md) and [built-in tools and bundles](../reference/tools-and-bundles.md).

</details>

</div>

<div id="extend-claude" data-tab="Claude Code">

Review the plugin and its hooks before installing it. Replace the example directory with the path to the plugin.

```sh
hya bundle install --claude ./my-claude-plugin
```

<details class="guide-detail">
<summary>Imported files and hook mappings</summary>

Hya imports `agents/*.md`, `skills/*/SKILL.md`, `commands/*.md`, `.mcp.json` and supported command hooks.

| Claude Code hook | Hya event |
| --- | --- |
| `PreToolUse` | `tool.execute.before` |
| `PostToolUse` | `tool.execute.after` |
| `PreCompact` | `compaction.before` |
| `SessionStart` | `session.start` |
| `SessionEnd` | `session.end` |
| `SubagentStart` | `hya/multi-agent:spawn` |

See [Importing Claude Code plugins](bundles.md#importing-claude-code-plugins) for marketplace entries and custom hook aliases.

</details>

</div>

</div>
