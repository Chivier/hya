# Projects, Permissions & Trust

Choose which repository settings Hya loads, which folders it can work in, and when it needs your approval.

## Checkout trust on new folders

When you open an unfamiliar checkout, start with **Limited** to inspect the project before loading its extensions. Checkout trust controls what Hya loads. Your permission mode controls what tools can do.

| Trust level | What Hya loads |
| --- | --- |
| `limited` (Limited) | Your personal configuration and skills. Hya skips the repository's `.hya/` folder. |
| `all` (Trust All) | Personal settings plus the repository's configuration, extensions, and [tool provider order](../reference/configuration.md#the-order-of-a-project). |
| `none` | Hya blocks access to the checkout. |

<div class="docs-tabs" data-label="Checkout trust">

<div id="trust-in-hya" data-tab="In Hya">

Choose a trust level when Hya first asks about a folder. Run `/trust` to review or change the saved decision later.

</div>

<div id="trust-terminal" data-tab="Terminal">

Check the current folder and list saved decisions.

```sh
hya trust show .
hya trust list
```

To save **Limited** for the current folder, run the following command.

```sh
hya trust set limited .
```

</div>

</div>

**Headless runs** use `limited` for undecided folders with `hya exec`, `hya goal`, and `hya loop`. Passing `--trust all` enables repository settings for that run.

<details>
<summary>Which files does checkout trust affect?</summary>

With **Trust All**, Hya can load `.hya/config.toml`, optional `.hya/config.local.toml` overrides, `.hya/tool-priority.toml`, and the `bundles/`, `plugins/`, `commands/`, and `skills/` directories under `.hya/`.

Personal skills remain available in **Limited** mode from `~/.config/hya/skills`, `~/.claude/skills`, `~/.codex/skills`, and `~/.agents/skills`.

</details>

## Multi-root Projects & folder boundaries (`/project`)

A **Project** groups your chat history and workspace folders. Use a Project for repositories you regularly work on together. Add a session root when only one conversation needs another folder.

<div class="docs-tabs" data-label="Workspace scope">

<div id="project-roots" data-tab="Project">

Open `/project` to manage folders shared by the Project's sessions. For a frontend and backend you maintain together, press `n` and add both paths. The first path becomes the primary working directory.

| Key | Action |
| --- | --- |
| `Enter` | Switch to the selected Project and reopen its latest session. |
| `n` | Create a Project with one or more roots. Press `Tab` to complete paths. |
| `e` | Add, remove, or reorder roots. |
| `t` | Start a temporary session outside any Project. |

A root with `none` trust blocks the entire Project. Only roots marked `all` contribute repository `.hya/` files.

</div>

<div id="per-session-workspace-roots" data-tab="Session">

Use `/status` to inspect session roots in a Project or temporary chat. Add or change them through `hya.v2`. Session roots do not load bundles, `AGENTS.md`, or project configuration.

**Approvals stay in this session.** Even an “always” approval for a path in a session-only root becomes a session grant. It survives a server restart and appears in `GET /v2/permissions/grants` for review and revocation.

<details>
<summary>Set or clear session roots through hya.v2</summary>

| Operation | Request field |
| --- | --- |
| Create | `"additionalRoots": ["/absolute/dir"]` |
| Replace on update | `"additionalRoots": {"roots": ["/absolute/dir"]}` |
| Keep on update | Omit `additionalRoots`. |
| Clear on update | `"additionalRoots": {"roots": []}` |

Hya resolves paths and removes duplicates and folders already covered by another root or the working directory. Invalid paths return `invalid_argument`. Untrusted paths return `project_untrusted`.

Subagents see the root session's current folders at the start of each turn. Hya skips deleted, moved, or symlink-replaced roots from the next turn. Forks copy only roots that still resolve to the saved path.

</details>

</div>

</div>

File tools such as `read`, `edit`, `write`, and `grep` resolve symlinks and check paths against the working directory, Project roots, then session roots. Access outside these folders requires approval or an explicit `additional_directories` or `ExternalDir` rule.

## Permission modes (`Shift+Tab` & `/permissions`)

Press **Shift+Tab** to cycle modes or enter `/permissions` to choose one directly. For example, `/permissions accept_edits` lets Hya edit files inside the Project while still asking about shell commands.

| Mode | Behavior after explicit rules |
| --- | --- |
| `default` | Read and search inside the Project. Ask before edits, shell commands, or web requests. |
| `accept_edits` | Also allow edits and writes within Project roots. Ask before shell commands. |
| `plan` | Explore and plan with read-only tools. Ask before making changes. |
| `dont_ask` | Allow read-only tools and explicitly allowed actions. Deny anything that would prompt. |
| `bypass` | Confirm once when switching in, then skip prompts. Explicit denies still apply by default. |
| [Auto](auto-review.md) | Let the `hya/auto-review` bundle decide tool requests that would prompt you. Choose the reviewer in `config.toml`. |

**Every mode starts subagents without asking.** Each action of a subagent is still checked. Add `Task` or `Task(<agent>)` to `ask` or `deny` to control which subagents may start, also those started from a REPL Mode script.

**Headless runs can edit files and run commands without a prompt.** Fresh local runs start in `bypass` when no mode, `allow` rule, or `ask` rule applies. Set `default_mode = "dont_ask"` to decline actions that would require approval. This leaves [checkout trust](../advanced/automation.md#headless-checkout-trust-and-permissions) unchanged.

<details>
<summary>Mode aliases and bundle-defined modes</summary>

| Mode | Accepted aliases |
| --- | --- |
| `default` | `manual` |
| `accept_edits` | `acceptEdits`, `auto_edits` |
| `dont_ask` | `dontAsk` |
| `bypass` | `yolo`, `danger`, `bypassPermissions` |

Session modes and `permissions.toml` accept these aliases. Hya reports the canonical name and rejects unknown modes.

For sessions, `/permissions Auto` and `/permissions auto` select `hya/auto-review/auto`.

To start every new session in a bundle mode, set `default_mode = "Auto"` or `default_mode = "<bundle-id>/<mode-id>"` in `permissions.toml`, globally, in a preset or for a Project. Sessions that already exist keep their mode. If the bundle is not installed or enabled, the session uses `default` and asks.

Bundles can register `<bundle-id>/<mode-id>`. Your rules apply first. In a bundle mode, the bundle handles remaining approval decisions even if `default_mode` is `bypass` or `dont_ask`. Unresolved requests go to you or are declined in unattended runs.

</details>

## Answering grouped approvals & writing `permissions.toml` rules

When several calls match the same pattern, Hya groups them above the empty composer. Press `Space` to expand or collapse the list, `x` to move through entries, and `PgUp` or `PgDn` to scroll.

| Key | Decision |
| --- | --- |
| `1` | Allow this step. |
| `2` | Allow for the rest of the turn. |
| `3` | Allow for this session. |
| `4` | Save a permanent rule in `permissions.toml` when offered. Session-only paths stay session-scoped. |
| `5` or `Esc` | Deny the group. |
| `6` | Review each call separately. |

### Custom rules in `permissions.toml`

Across global, preset, and Project scopes, Hya checks **deny → ask → allow**. A global deny for `.env` takes precedence over a Project allow.

<div class="docs-tabs" data-label="Manage permission rules">

<div id="rules-in-hya" data-tab="In Hya">

Open `/rules` to inspect active grants and saved rules. Select an active grant and press `d` to revoke it immediately. To delete a saved rule, press `d` and confirm with **Enter**.

</div>

<div id="rules-terminal" data-tab="Terminal">

Inspect the effective settings for the current folder and list saved rules.

```sh
hya permissions show --dir .
hya permissions list
```

For example, allow `git status` in the current Project.

```sh
hya permissions add allow 'Bash(git status)' --project .
```

To remove that rule, use its exact text or its ID from `hya permissions list`.

```sh
hya permissions revoke 'Bash(git status)' --project .
```

</div>

<div id="rules-file" data-tab="Config file">

Edit `~/.config/hya/permissions.toml` to combine personal rules, presets, and Project settings. Replace the example paths with your own and review the trust level before saving.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/permissions.json
schema_version = 1
default_mode = "accept_edits"
bypass_ignores_deny = false

deny = ["Read(.env)", "Read(.env.*)", "Bash(rm -rf *)"]
ask = ["Bash(git push *)", "Bash(git reset *)"]
allow = ["Bash(git status)", "Bash(git diff *)", "Bash(cargo test *)"]
additional_directories = ["/workspace/shared-specs"]

[presets.review]
default_mode = "plan"
allow = ["Bash(git log *)"]

[projects."/workspace/work/api"]
trust = "all"
allow = ["WebFetch(domain:docs.rs)", "mcp__github__*"]
```

</div>

</div>

**Shell rules cannot isolate a process.** Hya cannot reliably check commands built at runtime with `$cmd` or `eval`, the contents of scripts, or every Bash syntax variation. Use a sandbox when you need isolation.

**File denies also cover paths that a shell command names.** `Read(.env)` in `deny` blocks `cat .env`, `head < .env` and `cp .env copy`, in `bypass` too. `Edit(...)` and `Write(...)` block redirections such as `> .env`. Only literal paths count, resolved from the working directory of the session: `cat $file`, `cat *.env` and a script that opens the file still run. `Read`, `Read(*)` and other rules on every file limit the file tools only.

<details>
<summary>Shell patterns and approval limits</summary>

| Match | Example |
| --- | --- |
| Exact command | `Bash(git status)` |
| Prefix glob | `Bash(cargo check *)` |
| Regular expression | `Bash(re:^git (status\|diff)$)` |

Prefix allow rules cover plain literal commands and chains separated by `&&`, `||`, `;`, `|`, or a newline. Each command must match an allow rule. Expansions, substitutions, redirections, assignments, comments, and control flow require an exact or regex allow rule for the full command or approval. Prefix rules never approve text the `job` tool types into an interactive shell.

**Deny and ask** rules inspect commands extracted from the Bash syntax tree, including pipelines, compound commands, function bodies, command and process substitutions, and here-documents with unquoted delimiters. Hya parses a subset of Bash with extglob off, as `bash -c` starts.

Syntax errors, analysis limits, and unsupported constructs such as `shopt`, `coproc`, and `$[...]` can prevent analysis. Bash allow rules cannot approve these commands. An active Bash deny blocks them unless `bypass` explicitly ignores denies with `bypass_ignores_deny = true`.

Without an active Bash deny, Hya prompts in `default`, `accept_edits`, and `plan`, declines in `dont_ask`, and runs the command in `bypass`.

</details>

<details>
<summary>File, web, skill, and MCP patterns</summary>

| Target | Examples |
| --- | --- |
| Files | `Read(.env)`, `Edit(src/*)`, `Write(CHANGELOG.md)` |
| External folders | `ExternalDir(/tmp/artifacts)` |
| Web | `WebFetch(domain:docs.rs)`, `WebSearch` |
| Skills | `Skill(deploy)` |
| Subagents | `Task` for all of them, `Task(hya-scout)` for one agent |
| MCP | `mcp__github__*` for a server or `Mcp(github:list_issues)` for one tool |

</details>

See the [Configuration Reference](../reference/configuration.md) and [CLI Reference](../reference/cli.md) for more options.
