# Hya Basics

Learn how Hya runs a session, where it stores your work, and how to choose a model.

## Get started

1. **[Installation](installation.md)** — Install on Linux, macOS, or Windows (WSL 2). For AI agents, use the [Markdown installation guide](../../public/install.md).
2. **[Connect a model](connect-a-model.md)** — Connect a provider or local server and verify your first response.
3. **[5-Minute Quickstart](quickstart.md)** — Open Hya in a project, edit files with `@file`, approve prompts, and `/undo` changes.

<a id="local-first-and-private-by-design"></a>

## How Hya works

Run `hya` in a project directory to start a session. The local server (`hya server`) manages the session and stores conversations, tool runs, and snapshots in `sessions.db` on the machine running Hya.

### Models and providers

With `hya/offline` selected, Hya echoes messages locally so you can explore the interface without credentials. For AI responses, open `/model` and select a model from a configured provider.

You can use an API key, sign in with a supported account, or run a local server such as Ollama or vLLM. Hya sends prompts and relevant project context directly to your chosen provider. You don't need a Hya account. See [Models, Providers & Auth](../guide/models-and-auth.md) for configuration options.

<a id="terminal-and-browser-backed-by-one-local-server"></a>

### Terminal and browser

The terminal and browser show the same session. A task started in one can continue in the other. See [Interactive Mode](../guide/interactive.md) for switching interfaces and resuming sessions, or [Background Server & Relay](../advanced/daemon-and-relay.md) for remote access.

![Hya Architecture](../assets/hya-architecture.svg)

<a id="what-makes-hya-different-in-daily-work"></a>

For everyday work, see how to [review permissions](../guide/projects-and-permissions.md), [manage long sessions](../guide/context-and-memory.md), or [delegate tasks](../guide/subagents-and-workflows.md).

## Ways to run Hya

| Goal | Command |
| --- | --- |
| Interactive coding in your terminal and browser (`http://127.0.0.1:3250`) | `hya` |
| Use Hya inside Zed or another ACP v1 code editor | `hya acp` ([Editor Integration](../guide/editor-integration.md)) |
| Run one prompt from a script, pipe, or CI job and exit | `hya exec "summarize recent changes"` |
| Work iteratively until an independent judge confirms completion | `hya goal "add unit tests for auth and pass cargo test"` |
| Repeat until a shell check (tests, typecheck, or linter) passes | `hya loop --target "fix all lint errors" --until "npm run lint"` |

## Next steps

Follow the [5-Minute Quickstart](quickstart.md) for a guided edit or explore [Basic Usage](../guide/overview.md) for everyday tasks.
