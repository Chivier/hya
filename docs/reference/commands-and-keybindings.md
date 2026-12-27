# Slash Commands & Keybindings

Press `?` in an empty composer or enter `/help` to search the shortcuts and slash commands available in your Hya session.

| Task | Shortcuts and commands |
| --- | --- |
| Compose a message or run a command | [Composer](#keys-composer) · [Command bar](#keys-commands) |
| Review permission requests | [Approval keys](#grouped-approval-keys) · [Pending requests](#cmd-requests) |
| Resume work or correct a running turn | [Sessions](#cmd-sessions) · [Turn controls](#cmd-turns) |
| Change a provider, model, or agent | [Models and agents](#cmd-models) |
| Delegate work or invoke a skill | [Subagents](#cmd-subagents) · [Workflows](#cmd-workflows) · [Skills](#cmd-skills) |
| Inspect changes or reconnect | [Git and jobs](#cmd-work) · [Server](#cmd-server) |
| Customize your setup | [Keybindings](#customizing-shortcuts-keybind--tuitoml) · [Command templates](#custom-markdown-command-placeholders) |

Enter slash commands inside Hya. For shell commands, see the [CLI Reference](cli.md).

## Essential keyboard shortcuts

<div class="docs-tabs" data-label="Shortcut context">

<div id="keys-composer" data-tab="Composer">

| Key | Action |
| --- | --- |
| `Enter` | Send prompt (or queue it while a turn is running) |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | Insert a newline without sending |
| `Shift+Tab` | Cycle permission modes (`default` → `accept_edits` → `plan` → `dont_ask` → `bypass` → bundle modes) |
| `@<text>` then `Tab` / `Enter` | Fuzzy-search project files and insert a `@path` reference |
| `!<command>` then `Enter` | Run a shell command directly in the session without calling the model (`hya/direct-shell`) |
| `Ctrl+V` | Paste text or an image from the local clipboard. In the WebUI, use browser paste. |
| `Up` / `Down` or `Ctrl+P` / `Ctrl+N` | Recall earlier or later prompts at the first or last wrapped row. |

<details class="guide-detail">
<summary>Prompt history and clipboard behavior</summary>

Hya saves [prompt history](../guide/interactive.md#prompt-history) by directory across restarts. `Up` places the cursor at the end of a recalled prompt. `Down` places it at the start. Moving past the newest entry restores the draft with the cursor at its end.

A draft beginning with `!` recalls only shell commands. The terminal clipboard shortcut does not read the local system clipboard over SSH.

</details>

</div>

<div id="keys-commands" data-tab="Commands">

| Key | Action |
| --- | --- |
| `/` | Open the command bar from an empty composer. |
| `Ctrl+X` then `/` | Open the command bar while keeping your current draft intact |
| `?` | Open searchable help when the composer is empty. |
| `Up` / `Down` / `Shift+Tab` | Select a suggestion. |
| `Enter` | Run the typed command. If the selected command needs an argument, complete its name first. |

A highlighted suggestion is used when its name starts with the text you entered or you selected it with the keyboard.

</div>

<div id="keys-panes" data-tab="Navigation">

| Key | Action |
| --- | --- |
| `PgUp` / `PgDn` | Scroll one page up or down |
| `Home` / `End` | With an empty composer, jump to the first line or follow the latest output. |
| `Alt` + arrow key | Move focus between tiled panes in the `workspace` preset. |
| Mouse drag | Select text and copy automatically on release (OSC 52) |
| Mouse click | Expand or collapse a tool card, `Thinking` block, or folded paste chip |

See [Interactive Mode](../guide/interactive.md) for the TUI and WebUI layouts.

</div>

<div id="keys-exit" data-tab="Exit">

| Key | Action |
| --- | --- |
| `Esc` | Close the active menu or dialog, return from a helper view, or interrupt the current turn. |
| `Ctrl+C` twice (within 2s) | Quit Hya and archive the active session (first press clears composer) |
| `Ctrl+D` | With an empty composer, detach the terminal and leave the session running. In the WebUI, close the tab. |

<details class="guide-detail">
<summary>Which action does Esc take?</summary>

A menu or dialog can close, Vim can leave insert mode, and an open permission prompt with an empty composer can be denied. In a helper session, `Esc` returns to the parent. In the main conversation it can cancel a turn or active subagent work, then clear an idle draft.

Use [`/to-background`](#cmd-sessions) to leave a terminal session running without archiving it.

</details>

</div>

</div>

## Grouped approval keys

**Check whether the prompt covers one call or a group.** With an empty composer, use the keys below once the prompt has been visible for 0.4 seconds.

| Key | Single call | Grouped calls |
| --- | --- | --- |
| `1` | Allow once | Allow this step |
| `2` | Always allow | Allow this turn |
| `3` | Deny | Allow this session |
| `4` | — | Save a rule when eligible |
| `5` | — | Deny the group |
| `6` | — | Review each call separately |
| `Esc` | Deny | Deny the group |

<details class="guide-detail">
<summary>Navigate a group or answer a question</summary>

| Key | Action |
| --- | --- |
| `j` / `k` or `Down` / `Up` | Move action highlight |
| `Enter` | Confirm highlighted action |
| `Space` | Expand or collapse subjects |
| `x` | Expand subjects or advance page |
| `PgUp` / `PgDn` | Scroll long patterns and subject lists |

On `ask_user` cards, digits select answer options. During the first 0.4 seconds after a prompt appears or a multi-question card advances, digits go to the composer and `Enter` preserves the draft.

See [Projects, Permissions & Trust](../guide/projects-and-permissions.md) for approval scopes and saved rules.

</details>

## Slash commands

Use `/` to browse commands. Replace `<name>` with a value and omit the brackets around optional arguments. Some commands depend on the [bundles](../advanced/profiles-and-bundles.md) enabled in the session.

<details class="guide-detail">
<summary>Where command results and errors appear</summary>

A command's result or error (for example `Error: Unknown command /x`) appears as a line at the end of the chat transcript, and so does the outcome of a choice in a command's picker. A command that opens its own view keeps that view unless it fails. A result that arrives after you have switched to another session is not added to that session's transcript.

</details>

### Sessions & Projects

<div class="docs-tabs" data-label="Sessions and projects">

<div id="cmd-sessions" data-tab="Sessions">

| Command | Description |
| --- | --- |
| `/new [agent] [model]` (`/clear`) | Start a new session in the active Project. |
| `/new --temp [agent] [model]` | Start an isolated temporary scratch session outside any Project. |
| `/sessions` | Open the session tree picker (`Enter` open, `F2` rename, `Ctrl+D` delete, `Ctrl+A` archived, `F3` all Projects). |
| `/open <number \| id>` | Switch to a session by sidebar number (`1`, `2.1`) or `hysec_...` ID. |
| `/resume [<id>]` | Unarchive and reopen a session, or pick from active and archived sessions. |
| `/rename <title>` | Rename the current session. |
| `/exit` (`/quit`) | Quit Hya and archive the current session. |
| `/to-background` | Terminal TUI only: detach and leave the current session running unarchived on the daemon. |

</div>

<div id="cmd-turns" data-tab="Turn controls">

| Command | Description |
| --- | --- |
| `/undo` / `/redo` | Revert the last prompt and its structured file edits / restore an undone turn before sending a new prompt. |
| `/fork` | Branch the conversation into a new session at the latest reply or before any chosen prompt. |
| `/compact` (`/summarize`) | Compact earlier conversation turns immediately to free context window space. After `/undo`, run `/redo` or start a new prompt or shell turn before compacting. The status area shows `Compacting context…` while it runs; the transcript refreshes afterward. |
| `/steer <message>` | Send a correction to an active turn. Hya marks it `steered` when applied at the next safe point. |

Use `Enter` to queue a follow-up, `/steer` to correct work already underway, or `Esc` to stop the turn.

<details class="guide-detail">
<summary>Which turn receives a correction?</summary>

Hya targets your own running turn first, then the last turn shown in the transcript. If no user message is visible, Hya waits for the first transcript read after opening the session and checks earlier rows until it finds a message or reaches the beginning. A newly created session has no earlier transcript to read.

You cannot steer a manual compaction, a direct `!` shell command, or a prompt still waiting for its turn ID, including a busy-session retry. A session without a turn has no turn to steer. A read-only subagent session accepts no correction. Use [`/subagents steer`](#cmd-subagents) to direct a helper.

</details>

<details class="guide-detail">
<summary>Delivery status and draft recovery</summary>

An accepted correction is pending until the transcript marks it `steered`. The server can reject a correction if the turn is no longer active, the session is being deleted, or the server is shutting down. If steering is unavailable, use `Enter` to queue a follow-up.

A failure before sending is reported as unsent. A lost connection, server error, or unrecognized response after sending leaves delivery unknown. Hya does not retry automatically.

If you switch or close sessions before the response arrives, Hya discards unsent corrections and reports failed or uncertain delivery in the current transcript. An accepted correction stays with its original session. On other outcomes Hya restores the draft to an empty composer, except when no session was open or the session was read-only.

</details>

</div>

<div id="cmd-projects" data-tab="Projects">

| Command | Description |
| --- | --- |
| `/project` (`/projects`) | Open the Projects manager (`Enter` switch, `n` new, `e` edit roots, `r` rename, `d` delete, `t` temp session). |
| `/trust [all\|limited\|none]` | Inspect or save checkout trust for the active directory (`/trust none` blocks and exits). |

See [workspace roots and checkout trust](../guide/projects-and-permissions.md) before enabling project extensions.

</div>

</div>

### Models, Agents & Permissions

Use `/key` to manage credentials and `/model` to select the active model. For a first connection, follow [Connect a model](../getting-started/connect-a-model.md).

<div class="docs-tabs" data-label="Models and permissions">

<div id="cmd-models" data-tab="Models and agents">

| Command | Description |
| --- | --- |
| `/key` | Open **Providers** (`a` add provider, `k` set API key, `x` remove key, `r` refresh catalog, `t` test model, `m`/`e`/`d` model overrides). |
| `/model [<provider/model>]` (`/models`) | Open the model picker or switch model directly. |
| `/effort [<level>]` (`/think`) | Pick or set reasoning effort (`default`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`). An [unsupported level](../guide/models-and-auth.md#unsupported-effort-levels) is lowered with a warning. |
| `/agent [<id>]` | Open **Agents** (`Enter` switch, `m` pin default model, `t` pin default effort) or switch agent directly. |

</div>

<div id="cmd-permissions" data-tab="Permissions">

| Command | Description |
| --- | --- |
| `/permissions [<mode>]` | Open the permission mode picker or switch directly (`default`, `accept_edits`, `plan`, `dont_ask`, `bypass`). |
| `/rules` | Inspect saved rules and active session grants (`/` filter, `r` refresh, `d` revoke grant or delete rule). |

</div>

<div id="cmd-requests" data-tab="Requests">

| Command | Description |
| --- | --- |
| `/interactions` | List waiting permission or question prompts across all sessions. |
| `/pending` | Jump straight to the oldest waiting prompt in another session. |
| `/approve <id>` / `/deny <id>` / `/answer <id> <text>` | Answer a pending permission or question interaction by ID from the command bar. A question interaction with several questions shows them one at a time; each `/answer` answers the next one, and the answers are sent together after the last. If the server reports an invalid batch, answer again from question 1. |

</div>

</div>

### Subagents, Workflows, Skills & Extensions

<div class="docs-tabs" data-label="Delegation and extensions">

<div id="cmd-subagents" data-tab="Subagents">

Open `/subagents` to view helpers from `hya/multi-agent`. In the list, use `↑` or `↓` to select a helper, `Enter` to inspect it, `a` to show archived helpers, and `Esc` to release focus.

| Command | Description |
| --- | --- |
| `/subagents list` | List helpers and their status. |
| `/subagents view <session>` | Focus a helper's transcript. |
| `/subagents steer <session> <message>` | Send a follow-up to an active or sleeping helper. |
| `/subagents archived [show\|hide\|toggle]` | Change whether archived helpers appear. |
| `/subagents close` | Close the helper panes. |

<details class="guide-detail">
<summary>Select, pin, follow, or archive a helper</summary>

Use `/subagents select <session>` to select a helper, `/subagents pin [session]` to pin a view, and `/subagents follow` to follow output. Archive a helper with `/subagents archive <session>`. See [Subagents & Workflows](../guide/subagents-and-workflows.md#subagent-commands).

</details>

</div>

<div id="cmd-workflows" data-tab="Workflows">

| Command | Description |
| --- | --- |
| `/workflow ...` (`/workflows`) | `list`, `info <name>`, `select <name>` (`use`), `run [<name>] [k=v ...]`, `state`. Quote a value that contains spaces (`bug="button stays disabled"`). Provided by `hya/workflow`. |
| `/goal <condition>` | Work on `<condition>` in the open session until the goal's independent reviewer confirms it. `/goal` or `/goal status` shows the run or its outcome; `/goal stop` stops it. One goal per session. Provided by `hya/goal`. |
| `/loop <target> [--budget <n>] [--until <cmd> \| --while <cmd>]` | Run `hya loop` from the open session, with its agent, model, and working directory. `--until` and `--while` take the rest of the line as the shell command. `/loop status` and `/loop stop` read and stop the run. Provided by `hya/loop`. |
| `/plan <request>` | Plan `<request>` with the read-only `hya-plan` agent in a child session. When you approve the plan, the open session's own agent implements it. `/plan status` and `/plan stop` read and stop the run. Provided by `hya/plan`. |

</div>

<div id="cmd-skills" data-tab="Skills">

| Command | Description |
| --- | --- |
| `/skills [<filter>]` | Browse discovered `SKILL.md` skills (`u` inserts `/skill:<name> ` into the composer). |
| `/skill:<name> [<request>]` | Load and invoke `<name>` for this turn. |
| `/init` / `/review` | Built-in slash templates from `hya/core-commands`: generate `AGENTS.md` or review uncommitted Git changes. |

For template examples, see [Skills, Commands & MCP](../guide/skills-commands-and-mcp.md).

</div>

<div id="cmd-extensions" data-tab="Extensions">

| Command | Description |
| --- | --- |
| `/mcp` | Open **MCP Servers** (`Enter` inspect tools, `c` connect, `x` disconnect, `a` OAuth login, `r` refresh). |
| `/bundles` | Open **Bundles** (`i` install, `x` uninstall, `e` enable/disable, `t` trust TUI extension, `r` refresh). |
| `/extensions ...` | Manage TUI extensions (`enable`, `disable`, `reload`, `trust`, `untrust`, `sandbox`). |
| `/bus [<filter>]` | Inspect tool mounts, providers, pipeline order, and conflicts. |

<details class="guide-detail">
<summary>Manage providers in Bus Mounts</summary>

Press `Enter` to inspect a mount, `u` or `d` to reorder a provider, and `a` to restore default order. Use `p` to save changes for yourself or a fully trusted Project. Press `c` to filter to conflicts and tools with multiple providers, or `r` to refresh.

</details>

</div>

</div>

### UI, Layout, Git & Diagnostics

<div class="docs-tabs" data-label="Workspace and diagnostics">

<div id="cmd-work" data-tab="Git and jobs">

| Command | Description |
| --- | --- |
| `/diff` | Open side-by-side Git working tree diff (`n`/`p` next/prev file, `r` reload). |
| `/todos` | Open the active session's todo checklist in the main view. |
| `/jobs` | Open the active session's background jobs (status including OOM kills, runtime, command, output file, and any residual processes) in the main view. See [Background jobs](tools-and-bundles.md#background-jobs). |
| `/status` | Show daemon URL/PID/DB/uptime, runtime generation and server instance (including draining/update status), WebUI URL, Project, agent, model, effort, permission mode, and known session cost in USD (including subagents). |

</div>

<div id="cmd-editor" data-tab="Editor">

| Command | Description |
| --- | --- |
| `/copy` / `/paste` | Copy the last assistant reply to the clipboard / paste text or image from the clipboard. |
| `/editor` | Edit the current composer draft in `$VISUAL` or `$EDITOR`. |
| `/vim [on\|off]` | Toggle Vim modal editing in the composer. |
| `/theme` | Live-preview and save a color theme (`auto`, `hya`, `light`, `contrast`, `ember`). |
| `/notifications [on\|off]` | Toggle desktop notifications when background turns finish or request approval. |
| `/thinking [on\|off]` | Expand or collapse all `Thinking` blocks in the transcript. |
| `/tools [on\|off]` | Expand or collapse all tool call cards in the transcript. |

</div>

<div id="cmd-layout" data-tab="Layout">

| Command | Description |
| --- | --- |
| `/config [reload\|edit\|init]` | Inspect active `tui.toml` settings, reload from disk, edit in `$EDITOR`, or generate a starter `tui.toml`. |
| `/set preset <name>` / `/set <part> on\|off` | Switch layout preset or toggle `startup`, `statusline`, `todos`, `subagents`, or `sidebar` for this session. |
| `/sidebar [on\|off]` / `/projects-sidebar [on\|off]` | Show or hide the right session sidebar or left Projects sidebar. |
| `/layout ...` | Control tiled panes in `workspace` preset (`split`, `focus`, `close`, `reset`, `show`). |

</div>

<div id="cmd-server" data-tab="Server">

| Command | Description |
| --- | --- |
| `/refresh` | Re-sync sessions, transcript, models, skills, and commands from the daemon. |
| `/reconnect` | Reconnect to (or restart) the local daemon after `hya server stop`. |
| `/api [METHOD /v2/path [JSON]]` | Browse `/v2` endpoints or send a raw JSON request to the connected daemon. |
| `/connect-remote` | Open the hidden invitation field. Use `/connect-remote --name studio` to name the workstation or `/connect-remote @studio` to reconnect. |
| `/disconnect-remote` | Return to the local daemon or cancel a pending connection. |
| `/reload [--force] [target]` | Reload resources and rebind the session. `--force` cancels an active turn first. |
| `/update [check\|apply\|rollback]` | Check for a release, apply it, or restore the previous release. |

<details class="guide-detail">
<summary>Reload targets and update flags</summary>

| Command | Description |
| --- | --- |
| `/reload [--force] [target]` (`/reload-<target>`) | Hot-reload all resources and rebind the open session to the latest bundle/config/server generation (`--force` cancels an active turn first; re-execs the TUI and upgrades the launcher supervisor in-place when TUI or WebUI assets changed on disk). Or target `-config`, `-keybindings`, `-theme`, `-bundles`, `-extensions`, `-mcp`, `-commands`, `-skills`, `-context`, `-layout`, `-server` (`--binary` triggers a zero-interruption binary handoff), or `-tui`. |
| `/update [check\|apply\|rollback] [--version <v>] [--bundles=profile\|compat\|all\|none] [--force]` | Check for a newer verified Hya release (`/update` or `/update check`), showing zero-downtime hot-reload eligibility and coordinated bundle updates; install it with live progress (`/update apply`, supporting `--version`, `--bundles`, `--no-bundles`, and `--force`); or restore the `previous` release (`/update rollback`). |

</details>

<details class="guide-detail">
<summary>Remote connection options</summary>

Use [paired access](../advanced/daemon-and-relay.md#paired-remote-access) for a saved device. Keep invitations out of command history. For legacy `hya://` links, `/connect-remote` also accepts `--transport auto|grpc|ws` and `--relay-ca <pem>`.

</details>

</div>

</div>

## Customizing shortcuts (`/keybind` & `tui.toml`)

Open `/keybind` to browse active shortcuts. Use the command bar for quick changes or set defaults in [`tui.toml`](configuration.md#tui-configuration-tuitoml). Saved interactive overrides take precedence.

<div class="docs-tabs" data-label="Shortcut customization">

<div id="keys-bind" data-tab="In Hya">

Enter each line separately. The first shortcut expands tool cards in conversation focus. The second moves focus left across workspace panes.

```text
/keybind set Alt+G --scope conversation /tools on
/keybind set F6 --scope workspace /layout focus left
```

Check the saved binding.

```text
/keybind show Alt+G
```

</div>

<div id="keys-file" data-tab="tui.toml">

Add these entries under `[keys]` in `~/.config/hya/tui.toml`. Merge them into the existing section if present.

```toml
[keys]
"Alt+G" = { command = "/tools on", scope = "conversation" }
F6 = { command = "/layout focus left", scope = "workspace" }
```

Save the file and enter `/config reload`. If a saved `/keybind` override still applies, reset the shortcut to use the file setting.

</div>

<div id="keys-reset" data-tab="Reset">

| Command | Description |
| --- | --- |
| `/keybind unset Alt+G` | Disable the shortcut. |
| `/keybind reset Alt+G` | Remove the saved override for this key. |
| `/keybind reset all` | Clear all interactive overrides. |

<details class="guide-detail">
<summary>Where shortcut changes are saved</summary>

Hya stores interactive overrides in `tui-state.json` under the [active profile's state directory](../advanced/profiles-and-bundles.md#one-server-and-session-history-per-profile). For the default profile this is normally `~/.local/state/hya/tui-state.json`. Resetting an override leaves `tui.toml` intact.

</details>

</div>

</div>

## Custom Markdown command placeholders

Save Markdown templates under `.hya/commands/` for a trusted project or `~/.config/hya/commands/` for your own use. Hya expands placeholders before sending the prompt.

| Placeholder | Expands to |
| --- | --- |
| `$ARGUMENTS` or `$@` | Full raw argument text after `/<name>` |
| `$1`, `$2`, … | Whitespace-split positional arguments (supports `"quoted strings"`) |
| `${1:-default}` | Argument `$1`, or `default` when omitted |
| `${@:-default}` | All arguments, or `default` when none were passed |
| `${@:2}` / `${@:2:3}` | Arguments starting at `$2` / up to `3` arguments starting at `$2` |

<details class="guide-detail">
<summary>Example with a quoted argument and a default value</summary>

Save this template as `write-tests.md` in either command directory.

```markdown
Write tests for @$1. Focus on ${2:-boundary values}.
```

Enter each line separately in Hya.

```text
/reload-commands
/write-tests src/parser.rs "empty inputs"
```

The prompt uses `src/parser.rs` for `$1` and `empty inputs` for `$2`. Omit the second argument to use `boundary values`. See [custom commands](../guide/skills-commands-and-mcp.md#write-tests) for the full example.

</details>
