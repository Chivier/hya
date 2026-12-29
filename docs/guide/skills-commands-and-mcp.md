# Skills, Commands & MCP

Teach Hya a project workflow, save a prompt you use often, or connect tools from an external service.

| What you want to do | Use | Example |
| --- | --- | --- |
| Apply a checklist when a task calls for it | [Skills](#domain-playbooks-with-skills-skillmd) | Review a database migration |
| Run a reusable prompt by name | [Commands](#reusable-commands-in-hyacommands) | Review a branch with `/check-pr` |
| Give Hya access to a service | [MCP](#external-tool-servers-with-mcp) | Look up an issue on GitHub |

For conventions that apply to every session, use [`AGENTS.md`](context-and-memory.md) instead.

## Domain playbooks with Skills (`SKILL.md`)

A skill is a folder containing a `SKILL.md` file and optional references or helper scripts. Hya includes the name and description in the model's catalog. It loads the instructions when the model selects the skill or you invoke it directly.

### Browsing and invoking Skills

<div class="docs-tabs" data-label="Skill workflow">

<div id="use-a-skill" data-tab="Use a skill">

Enter `/skills` in Hya to search installed skills, check their source paths, and review warnings. Highlight a skill and press `u` to insert it into the composer, then add your request.

If you already know the name, type `/skill:<name>` followed by your request. For example, with `db-migrations` installed, enter the following in chat.

```text
/skill:db-migrations Add an index on orders(customer_id, created_at)
```

</div>

<div id="create-a-skill" data-tab="Create a skill">

Save this example as `.hya/skills/db-migrations/SKILL.md` in a trusted project. For a personal skill, use `~/.config/hya/skills/db-migrations/SKILL.md`.

```markdown
---
name: db-migrations
description: Review PostgreSQL schema changes and plan rollbacks.
---

1. Check existing indexes before adding a new one.
2. Explain how the change affects writes.
3. Include a rollback step and a verification query.
```

Run `/reload-skills` after saving, then search for `db-migrations` in `/skills`. See [Authoring Skills, Commands & Workflows](../developers/authoring-skills-and-workflows.md) for frontmatter fields and supporting files.

</div>

</div>

### Automatic discovery across tools

Hya also discovers skills from Claude Code, Codex, and shared agent folders. Project skills require [checkout trust](projects-and-permissions.md#checkout-trust-on-new-folders) set to `all`. When names overlap, the first match wins.

<details class="guide-detail">
<summary>Skill search order and duplicate names</summary>

Hya looks for `<name>/SKILL.md` in the immediate subdirectories of each location. For Project locations, it checks the working directory before additional Project roots.

| Order | Location |
| --- | --- |
| 1 | `<project>/.hya/skills/` |
| 2 | `~/.config/hya/skills/` |
| 3 | `~/.claude/skills/` |
| 4 | `<project>/.agents/skills/` |
| 5 | `~/.codex/skills/` |
| 6 | `~/.agents/skills/` |
| 7 | Built-in fallback skills |

If two skills in the same location declare the same name, or a file has invalid frontmatter, check the warnings in `/skills`. Fix the file and run `/reload-skills`.

</details>

## Reusable `/commands` in `.hya/commands/`

Hya includes `/init` to draft an `AGENTS.md` file and `/review` to review uncommitted changes. For a prompt you repeat, save a Markdown template. Its filename becomes the command name.

| Scope | Save the file in |
| --- | --- |
| Project | `.hya/commands/` in a repository with checkout trust set to `all` |
| Personal | `~/.config/hya/commands/` for use across projects |

<div class="docs-tabs" data-label="Command templates">

<div id="check-pr" data-tab="Review a branch">

Save `check-pr.md` in the directory for your chosen scope. `$ARGUMENTS` passes the full text after `/check-pr` to the prompt.

```markdown
---
description: Review branch changes against main
---
Run `git diff main...HEAD` and review the changed files.
List edge cases and missing tests before merging.

Extra focus: $ARGUMENTS
```

In an open session, enter these commands one at a time.

```text
/reload-commands
/check-pr focus on null handling and SQL queries
```

</div>

<div id="write-tests" data-tab="Write tests">

Save `write-tests.md` in the directory for your chosen scope. The first argument selects a file. The second supplies a test focus and defaults to boundary values if omitted.

```markdown
---
description: Write unit tests for a file
argument-hint: "<file> [focus]"
---
Write unit tests for @$1.
Focus on ${2:-boundary values}.
Run the tests and report any failures.
```

Enter these commands one at a time. Quotes keep the focus together as one argument.

```text
/reload-commands
/write-tests src/parser.rs "empty input and invalid UTF-8"
```

</div>

</div>

<details class="guide-detail">
<summary>How Hya expands command arguments</summary>

| Placeholder | Value inserted into the prompt |
| --- | --- |
| `$ARGUMENTS` or `$@` | All text after the command name |
| `$1`, `$2` | Individual arguments, with quoted strings kept together |
| `${1:-default}` | First argument, or the fallback when omitted |
| `${@:-default}` | All arguments, or the fallback when none are supplied |
| `${@:2}` | All arguments starting with the second |
| `${@:2:3}` | Up to three arguments starting with the second |

</details>

## External tool servers with MCP

The **Model Context Protocol (MCP)** connects Hya to tools such as issue trackers, database inspectors, and documentation search. Choose the connection type your server supports and add its `[mcp.<name>]` section to `~/.config/hya/config.toml`.

<div class="docs-tabs" data-label="MCP transport">

<div id="mcp-stdio" data-tab="Local stdio">

Use `command` when Hya starts the server as a local process. This example requires `npx` and reads the GitHub token from the `GITHUB_TOKEN` environment variable available to the Hya server.

```toml
[mcp.github]
command = ["npx", "-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "{env:GITHUB_TOKEN}" }
description = "GitHub repositories, issues, and pull requests"
```

<details class="guide-detail">
<summary>Running an SSH-backed server without a terminal</summary>

Hya starts stdio servers and plugins in separate sessions without a controlling terminal. They cannot prompt on `/dev/tty`. Load your key into `ssh-agent` and configure host trust before connecting. Pass `-o BatchMode=yes` to SSH so it fails immediately if it needs input.

</details>

</div>

<div id="mcp-http" data-tab="HTTP">

For a Streamable HTTP server, replace the example URL with the MCP endpoint supplied by the service.

```toml
[mcp.docs]
url = "https://mcp.example.com/mcp"
transport = "http"
```

</div>

<div id="mcp-sse" data-tab="SSE">

Choose this transport when the service provides a classic Server-Sent Events (SSE) endpoint. Replace the example URL with its event stream URL.

```toml
[mcp.docs]
url = "https://mcp.example.com/sse"
transport = "sse"
```

</div>

</div>

#### Authenticate to a remote server

If an HTTP or SSE server needs a token, set `headers`. Hya sends them with every request to that server and refuses redirects to another origin.

```toml
[mcp.docs]
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer {env:DOCS_TOKEN}" }
```

Keep the token itself out of `config.toml`. `{env:VAR}` reads an environment variable of the Hya server, and `{file:/absolute/path}` reads a file. If the variable is not set or the file cannot be read, the server is not contacted and `/mcp` shows the reason. After you change a token, restart the daemon.

After saving the configuration, restart the Hya daemon from your terminal to load the new entries.

```sh
hya server restart
```

`hya server` answers while its MCP servers are still connecting. A local `hya exec` run waits for them before its first request, so the model always sees their tools. A server that fails to connect is reported on stderr and the run goes on without it. `timeout_ms` limits how long a server that does not answer can hold a run up (default 30 seconds for each step).

### Managing servers live with `/mcp`

Enter `/mcp` in Hya to check connection health. Select a server and press **Enter** to confirm that the tools you expect are available.

| Key | Action |
| --- | --- |
| `c` | Connect the selected server. |
| `x` | Disconnect it. |
| `a` | Open browser OAuth sign-in when required. |
| `r` | Refresh the server list. |

Tools use the name `mcp__<server>__<tool>`, such as `mcp__github__list_issues`. Normal [permission modes and rules](projects-and-permissions.md) apply. Use the original tool name when writing rules, even if the model sees a shortened name.

<details class="guide-detail">
<summary>Long tool names, aliases, and skipped tools</summary>

For names over 64 characters, Hya keeps the `mcp__<server>__` prefix and the start of the tool name, then adds an underscore and a stable 10-character hash of the full name. If the retained part ends in an underscore, Hya uses a hyphen before the hash to avoid an extra `__` separator.

Calls still reach the original tool. Permission rules match the full original name, and `tool_exposure` keys use the original tool name. For example, `allow = ["mcp__demo__*"]` covers every tool on the `demo` server, including aliased tools.

If a name needs shortening but the server name has 46 or more characters, no alias fits. Hya also skips tool names containing characters outside ASCII letters, digits, `_`, and `-`. It logs a warning and keeps the remaining tools available.

</details>

### Keeping big MCP catalogs lean with REPL Mode

For large catalogs, [REPL Mode](../advanced/profiles-and-bundles.md) lets Hya find and call tools from sandboxed TypeScript [scripts](../reference/tools-and-bundles.md#repl-mode-scripts) without sending every tool schema on every turn.

<details class="guide-detail">
<summary>How a server is exposed, and how to offer its tools directly</summary>

REPL Mode is on by default, and scripts are then the way to call MCP tools: `exposure` defaults to `"code"`. To offer the tools of a server directly to the model, as Hya does with `tools.code.mode = "normal"`, set `exposure = "direct"`. This example uses a documentation server.

```toml
[mcp.docs]
url = "https://mcp.example.com/mcp"
description = "Search product documentation"
exposure = "direct"
```

Without `exposure`, Hya lists only the server namespace and description in the prompt. The model can discover tools and call them in parallel from a script. See the [Configuration Reference](../reference/configuration.md) for per-tool overrides.

</details>
