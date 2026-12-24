# Projects, Permissions & Trust

Hya gives you three clear layers of safety: **checkout trust** decides whether repository `.hya/` files are allowed to load, **Projects** define which folders file tools may touch, and **permission modes & rules** control which commands ask for your approval.

## Per-session workspace roots

A session can add directories to its workspace without adding them to the Project. Tools see the workdir first, then Project roots (if any), then the session roots. This works in both Project sessions and temporary chats. A session-only root does not load project bundles, `AGENTS.md`, or project configuration, and a grant approved for a path there is session-scoped, not shared with other sessions in the Project. An "always" approval for a path there is recorded as a session grant: it is never saved as a Project or global rule, it survives a server restart, and `GET /v2/permissions/grants` lists it so that you can revoke it. Subagents see the root session's current roots at the start of each turn.

A saved root is used only while it still resolves to the saved path. A root that was deleted, moved, or replaced by a symlink is left out of the workspace from the next turn and is never followed. Forking a session copies only the roots that still validate; the others are dropped.

Over hya.v2, send `additionalRoots: ["/absolute/dir"]` on create or `additionalRoots: {"roots": ["/absolute/dir"]}` on update. Omit the wrapper in an update to preserve the saved list or send `{"roots": []}` to clear it. Roots are canonicalized, and duplicates and paths already covered by the workdir, a Project root, or another session root are dropped. Invalid roots fail with `invalid_argument`; untrusted roots fail with `project_untrusted`. `/status` shows the session roots but does not edit them.

## Checkout trust on new folders

Repositories can ship shared settings and extensions inside `.hya/`—including `.hya/config.toml`, `.hya/bundles/`, `.hya/plugins/`, `.hya/workflows/`, `.hya/commands/`, `.hya/skills/`, and `.hya/tool-priority.toml` (plus optional local overrides in `.hya/config.local.toml`).

So cloning an unfamiliar repo can never run surprise plugins or hooks behind your back, Hya pauses the first time you open a folder and asks how much you trust it:

| Trust level | What Hya loads |
| --- | --- |
| `all` (**Trust All**) | Your personal config and skills **plus** the repository's `.hya/` config, bundles, plugins, workflows, commands, and skills, and its [order of tool providers](../reference/configuration.md#the-order-of-a-project). |
| `limited` (**Limited**) | Your personal config and personal skills (`~/.config/hya/skills`, `~/.claude/skills`, `~/.codex/skills`, `~/.agents/skills`) **only**—skipping everything inside the repository's `.hya/` folder. |
| `none` | Blocks opening the folder completely. |

Headless commands (`hya exec`, `hya goal`, `hya loop`) automatically default to `limited` on undecided folders unless you pass `--trust all` for that run. You can inspect or change saved trust anytime with `/trust` in Hya or from the terminal:

```sh
hya trust show .
hya trust set limited /home/alex/oss/untrusted-repo
hya trust list
```

## Multi-root Projects & folder boundaries (`/project`)

A **Project** groups your chat history and defines the workspace boundary. Need Hya to work across a frontend repo and a shared backend repo at the same time? Combine them into one multi-root Project with **`/project`**:

- **`Enter`** switches to the selected Project and reopens its latest session.
- **`n`** creates a new Project with one or more folder roots (`Tab` completes paths).
- **`e`** adds, removes, or reorders roots on an existing Project (the first path is the primary working directory).
- **`t`** opens an isolated temporary session outside any Project.

File tools (`read`, `edit`, `write`, `grep`) resolve symlinks and check every path against your active Project roots. Touching any path outside those roots requires approval (or an explicit `additional_directories` / `ExternalDir` rule). In a multi-root Project, a `none` trust rule on any root blocks the Project, and only roots marked `all` contribute repository `.hya/` files.

## Permission modes (`Shift+Tab` & `/permissions`)

Press **`Shift+Tab`** anytime to cycle modes inline, or run **`/permissions`** (for example `/permissions accept_edits`) to pick directly:

| Mode | What runs without asking (after explicit rules) |
| --- | --- |
| `default` | Read-only tools (`read`, `grep`) inside your Project; asks before edits, shell commands, or web fetches. |
| `accept_edits` | Read-only tools **plus** file edits and writes inside your Project roots; still asks for shell commands. |
| `plan` | Read-only exploration and planning; asks before any mutation. |
| `dont_ask` | Read-only tools and actions matching an `allow` rule; automatically denies anything that would prompt. |
| `bypass` | Skips approval prompts (asks once to confirm switching in; explicit `deny` rules still block by default). |

Fresh local headless runs can execute commands and edit files without prompting. When no mode, `allow` or `ask` rule applies, they start in `bypass` while enforcing explicit denies. Set `default_mode = "dont_ask"` to decline actions that require approval. This leaves checkout trust unchanged. See [Headless checkout trust and permissions](../advanced/automation.md#headless-checkout-trust-and-permissions).

Session modes and `permissions.toml` also accept these aliases: `manual` for `default`; `acceptEdits` and `auto_edits` for `accept_edits`; `dontAsk` for `dont_ask`; and `yolo`, `danger`, and `bypassPermissions` for `bypass`. Hya reports the canonical name and rejects any other mode. Bundles can add modes with IDs of the form `<bundle-id>/<mode-id>`.

## Answering grouped approvals & writing `permissions.toml` rules

When Hya queues several calls that share the same pattern—such as reading three files outside the repo or running `git diff` across subpackages—it combines them into one **grouped approval** above your empty composer:

- Press **`Space`** to expand or collapse the full call list, **`x`** to page through entries, and **`PgUp`/`PgDn`** to scroll long details.
- Press **`1`** to allow for this step, **`2`** for the rest of this turn, **`3`** for the current session, **`4`** to save a permanent rule in `permissions.toml` (when offered), **`5`** (or **`Esc`**) to deny the group, or **`6`** to review each call one by one.

Want to inspect or undo a grant you approved earlier? Open **`/rules`** to see active session grants alongside saved rules—press **`d`** to revoke an active grant immediately, or **`d` then `Enter`** to delete a saved rule.

### Custom rules in `permissions.toml`

Personal trust decisions, reusable presets, and `Tool(pattern)` rules live in `~/.config/hya/permissions.toml`. Across global, preset, and per-project scopes, Hya always evaluates **`deny` first, then `ask`, then `allow`**—so a global `deny` on `.env` cannot be accidentally overridden by a project `allow`:

```toml
#:schema https://hya.ed-aisys.com/schema/v3/permissions.json
schema_version = 1
default_mode = "accept_edits"
bypass_ignores_deny = false

deny = ["Read(.env)", "Read(.env.*)", "Bash(rm -rf *)"]
ask = ["Bash(git push *)", "Bash(git reset *)"]
allow = ["Bash(git status)", "Bash(git diff *)", "Bash(cargo test *)"]
additional_directories = ["/home/alex/shared-specs"]

[presets.review]
default_mode = "plan"
allow = ["Bash(git log *)"]

[projects."/home/alex/work/api"]
trust = "all"
allow = ["WebFetch(domain:docs.rs)", "mcp__github__*"]
```

Common `Tool(pattern)` matchers:

- **Shell commands:** `Bash(git status)` (exact), `Bash(cargo check *)` (prefix glob), or `Bash(re:^git (status|diff)$)` (regex). Prefix allow rules auto-approve only plain literal simple commands and chains of them (`&&`, `||`, `;`, `|`, newline) without expansions, substitutions, redirections, assignments, comments, or control flow, and each part of a chain must match an allow rule. Any other command needs an exact or regex allow rule for the whole command, or interactive approval. Text that the `job` tool types into a terminal job is read by an interactive shell, so prefix allow rules never approve it.
- **Shell deny and ask rules:** These rules check every command Hya extracts from the Bash syntax tree, including pipelines, compound commands, function bodies, command and process substitutions, and here-documents with an unquoted delimiter. Extraction covers a practical subset of Bash, parsed with extglob off as `bash -c` starts. When Hya cannot analyze a command due to a syntax error, an analysis limit, or an unsupported construct (such as `shopt`, `coproc`, or the legacy `$[...]`), any active Bash deny rule blocks it. In `bypass` mode (`--yolo`), `bypass_ignores_deny = true` skips those rules. Without an active Bash deny rule, the unanalyzable command runs without prompting in `bypass`, requires approval in `default`, `accept_edits`, and `plan`, and is denied in `dont_ask`. Bash allow rules cannot approve unanalyzable commands. In bypass mode without a sandbox, Bash deny rules guard against accidental commands; they are not an isolation boundary against obfuscated syntax, differences between Bash versions, or commands built at run time (`$cmd`, `eval`, scripts).
- **Shell rule limits:** Static `Bash(...)` rules are an approval guardrail in the application, not a sandbox against an adversarial agent. They cannot see commands built at runtime, such as `$cmd`, `eval`, or the contents of a script the command runs.
- **Files & external folders:** `Read(.env)`, `Edit(src/*)`, `Write(CHANGELOG.md)`, `ExternalDir(/tmp/artifacts)`.
- **Web, Skills & MCP:** `WebFetch(domain:docs.rs)`, `WebSearch`, `Skill(deploy)`, `mcp__github__*` (all tools on a server) or `Mcp(github:list_issues)` (one tool).

You can also add or revoke rules from the CLI with `hya permissions add allow 'Bash(git status)' --project .`, `hya permissions list`, and `hya permissions revoke`. See the [Configuration Reference](../reference/configuration.md) and [CLI Reference](../reference/cli.md) for full details.
