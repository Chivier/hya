# Slash Commands & Keybindings

Press **`?`** on an empty composer (or run **`/help`**) inside Hya to open a live, searchable overlay of every active keyboard shortcut and slash command. See [Interactive Mode](../guide/interactive.md) for layout and workflow tips.

---

## Essential keyboard shortcuts

| Key | Context | Action |
| --- | --- | --- |
| `Enter` | Composer | Send prompt (or queue it while a turn is running) |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | Composer | Insert a newline without sending |
| `Shift+Tab` | Composer | Cycle permission modes (`default` → `accept_edits` → `plan` → `dont_ask` → `bypass` → bundle modes) |
| `Up` / `Down`, `Ctrl+P` / `Ctrl+N` | Composer (first/last wrapped row) | Recall earlier/later prompts from this directory's history, which persists across restarts. `Up` puts the cursor at the end, `Down` at the start. From a `!` draft only `!` commands are recalled. `Down` past the newest entry restores your draft with the cursor at its end. See [Prompt history](../guide/interactive.md#prompt-history) |
| `@<text>` then `Tab` / `Enter` | Composer | Fuzzy-search project files and insert a `@path` reference |
| `!<command>` then `Enter` | Composer | Run a shell command directly in the session without calling the model (`hya/direct-shell`) |
| `/` | Empty composer | Open and focus the slash command bar |
| `Ctrl+X` then `/` | Composer with draft | Open the command bar while keeping your current draft intact |
| `Enter` | Command bar | Run the typed command. A highlighted suggestion is taken instead only when its name starts with what you typed or you picked it with `Up` / `Down` / `Shift+Tab`; a suggestion that needs an argument is completed, not run |
| `Ctrl+V` | Composer | Paste text or an image from the system clipboard |
| `?` | Empty composer | Open the searchable shortcut and command help overlay |
| `1` / `2` / `3` | Single permission prompt | **1** Allow once · **2** Always allow · **3** Deny (digits also select options on `ask_user` cards). For the first 0.4 s after a prompt is revealed or a multi-question card advances, digits go to the composer and `Enter` leaves any composer draft intact |
| `Esc` | Anywhere | Close open modal/menu → exit Vim insert mode → deny open prompt → leave subagent viewer → **cancel running turn / stop active subagents** → clear composer |
| `PgUp` / `PgDn` | Transcript / Pane | Scroll one page up or down |
| `Home` / `End` | Empty composer | Jump to top of transcript / jump to bottom and follow live output |
| `Alt+Left/Right/Up/Down` | `workspace` preset | Move keyboard focus between tiled panes |
| Mouse drag | Transcript | Select text and copy automatically on release (OSC 52) |
| Mouse click | Transcript | Expand or collapse a tool card, `Thinking` block, or folded paste chip |
| `Ctrl+C` twice (within 2s) | Composer | Quit Hya and archive the active session (first press clears composer) |
| `Ctrl+D` | Empty composer | Terminal TUI only: quit Hya and leave the session running on the daemon |

---

## Grouped approval keys

Active when a grouped permission prompt is visible and the composer is empty; digits and `Enter` wait until the prompt has been on screen for 0.4 s (see [Projects, Permissions & Safety](../guide/projects-and-permissions.md)):

| Key | Action |
| --- | --- |
| `1` / `2` / `3` | Allow group for this **step** / **turn** / **session** |
| `4` | Always allow (saves a rule when eligible) |
| `5` / `Esc` | Deny the group |
| `6` | Review group members individually |
| `j` / `k` or `Down` / `Up` | Move action highlight |
| `Enter` | Confirm highlighted action |
| `Space` | Expand or collapse subjects |
| `x` | Expand subjects or advance page |
| `PgUp` / `PgDn` | Scroll long patterns and subject lists |

---

## Slash commands

A command's result or error (for example `Error: Unknown command /x`) appears as a line at the end of the chat transcript, and so does the outcome of a choice in a command's picker. A command that opens its own view keeps that view unless it fails. A result that arrives after you have switched to another session is not added to that session's transcript.

### Sessions & Projects

| Command | Description |
| --- | --- |
| `/new [agent] [model]` (`/clear`) | Start a new session in the active Project. |
| `/new --temp [agent] [model]` | Start an isolated temporary scratch session outside any Project. |
| `/sessions` | Open the session tree picker (`Enter` open, `F2` rename, `Ctrl+D` delete, `Ctrl+A` archived, `F3` all Projects). |
| `/open <number \| id>` | Switch to a session by sidebar number (`1`, `2.1`) or `hysec_...` ID. |
| `/resume [<id>]` | Unarchive and reopen a session, or pick from active and archived sessions. |
| `/rename <title>` | Rename the current session. |
| `/undo` / `/redo` | Revert the last prompt and its structured file edits / restore an undone turn before sending a new prompt. |
| `/fork` | Branch the conversation into a new session at the latest reply or before any chosen prompt. |
| `/compact` (`/summarize`) | Compact earlier conversation turns immediately to free context window space. After `/undo`, run `/redo` or start a new prompt or shell turn before compacting. The status area shows `Compacting context…` while it runs; the transcript refreshes afterward. |
| `/steer <message>` | Send a mid-turn correction into the running turn without cancelling it. The receipt reports the steer as accepted; it is marked `steered` in the transcript once applied at the next safe boundary. Enter still queues follow-ups, and `Esc` still stops the turn. Servers without native steering report it as unavailable and restore the draft; use Enter to queue instead. `/steer` targets your own turn, or else the last turn the transcript shows; when no user message is among the loaded rows, it first waits until the session's transcript has been read once since it was opened (a session the TUI just created has none to read), but not for later reads, and if that read fails, also before you ran `/steer`, it reports the message as not sent; then it loads earlier rows until one shows or the session's start is reached. It reports the server's answer: accepted, no active turn, a turn that is no longer active, a turn that cannot take a steer, a session that no longer exists, a session that is being deleted or a server that is shutting down, or a rejected steer. Any other request that fails before the steer is sent reports the message as not sent; once the steer is sent, a server error, a lost connection or an answer `/steer` does not know reports its delivery as unknown, and it is not retried. With no session open, or in a subagent's session, which is read-only, `/steer` says so, sends nothing and does not restore the draft. Otherwise, apart from loading earlier rows, it answers without contacting the server only in these cases. For work this TUI started in the session you steer, until that work's request returns: your running `!` shell command or manual compaction cannot take a steer, and a prompt you sent cannot be steered until the server has returned its turn, also while it retries a busy session. From the transcript: a session with no turn yet has no turn to steer, and another client's `!` shell command whose turn row has not arrived cannot take a steer. If you leave the session before the answer arrives, by switching sessions or because it is closed or deleted, a steer not sent yet is not sent, and the transcript now shown says that the steer for the other session was not applied or has an unknown delivery; an accepted steer changes nothing there. Every answer but accepted, except with no session open or in a subagent's session, restores the draft into an empty composer, also after you leave. |
| `/project` (`/projects`) | Open the Projects manager (`Enter` switch, `n` new, `e` edit roots, `r` rename, `d` delete, `t` temp session). |
| `/trust [all\|limited\|none]` | Inspect or save checkout trust for the active directory (`/trust none` blocks and exits). |
| `/exit` (`/quit`) | Quit Hya and archive the current session. |
| `/to-background` | Terminal TUI only: detach and leave the current session running unarchived on the daemon. |

### Models, Agents & Permissions

| Command | Description |
| --- | --- |
| `/key` | Open **Providers** (`a` add provider, `k` set API key, `x` remove key, `r` refresh catalog, `t` test model, `m`/`e`/`d` model overrides). |
| `/model [<provider/model>]` (`/models`) | Open the model picker or switch model directly. |
| `/effort [<level>]` (`/think`) | Pick or set reasoning effort (`default`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `ultra`, `persistent`). An [unsupported level](../guide/models-and-auth.md#unsupported-effort-levels) is lowered with a warning. |
| `/agent [<id>]` | Open **Agents** (`Enter` switch, `m` pin default model, `t` pin default effort) or switch agent directly. |
| `/permissions [<mode>]` | Open the permission mode picker or switch directly (`default`, `accept_edits`, `plan`, `dont_ask`, `bypass`). |
| `/rules` | Inspect saved rules and active session grants (`/` filter, `r` refresh, `d` revoke grant or delete rule). |
| `/interactions` | List waiting permission or question prompts across all sessions. |
| `/pending` | Jump straight to the oldest waiting prompt in another session. |
| `/approve <id>` / `/deny <id>` / `/answer <id> <text>` | Answer a pending permission or question interaction by ID from the command bar. A question interaction with several questions shows them one at a time; each `/answer` answers the next one, and the answers are sent together after the last. If the server reports an invalid batch, answer again from question 1. |

### Subagents, Workflows, Skills & Extensions

| Command | Description |
| --- | --- |
| `/subagents` | Open subagent picker and live viewer (`Ctrl+A` archived, `s` steer, `Esc` interrupt; subcommands: `select`, `view`, `pin`, `follow`, `steer <id> <msg>`, `interrupt <id>`, `archive <id>`). Provided by `hya/multi-agent`. |
| `/workflow ...` (`/workflows`) | `list`, `info <name>`, `select <name>` (`use`), `run [<name>] [k=v ...]`, `state`. Quote a value that contains spaces (`bug="button stays disabled"`). Provided by `hya/workflow`. |
| `/goal <condition>` | Work on `<condition>` in the open session until the goal's independent reviewer confirms it. `/goal` or `/goal status` shows the run or its outcome; `/goal stop` stops it. One goal per session. Provided by `hya/goal`. |
| `/loop <target> [--budget <n>] [--until <cmd> \| --while <cmd>]` | Run `hya loop` from the open session, with its agent, model, and working directory. `--until` and `--while` take the rest of the line as the shell command. `/loop status` and `/loop stop` read and stop the run. Provided by `hya/loop`. |
| `/plan <request>` | Plan `<request>` with the read-only `hya-plan` agent in a child session. When you approve the plan, the open session's own agent implements it. `/plan status` and `/plan stop` read and stop the run. Provided by `hya/plan`. |
| `/skills [<filter>]` | Browse discovered `SKILL.md` skills (`u` inserts `/skill:<name> ` into the composer). |
| `/skill:<name> [<request>]` | Load and invoke `<name>` for this turn. |
| `/mcp` | Open **MCP Servers** (`Enter` inspect tools, `c` connect, `x` disconnect, `a` OAuth login, `r` refresh). |
| `/bundles` | Open **Bundles** (`i` install, `x` uninstall, `e` enable/disable, `t` trust TUI extension, `r` refresh). |
| `/bus [<filter>]` | Open **Bus Mounts** (mounts by domain, active owner, provider and pipeline order, unavailable providers, conflict banner, `Enter` inspect, `u`/`d` move the selected provider of a tool, `a` default order, `p` save changes for you or for the fully trusted Project, `c` only conflicts and tools with several providers, `r` refresh). |
| `/extensions ...` | Manage TUI extensions (`enable`, `disable`, `reload`, `trust`, `untrust`, `sandbox`). |
| `/init` / `/review` | Built-in slash templates from `hya/core-commands`: generate `AGENTS.md` or review uncommitted Git changes. |

### UI, Layout, Git & Diagnostics

| Command | Description |
| --- | --- |
| `/diff` | Open side-by-side Git working tree diff (`n`/`p` next/prev file, `r` reload). |
| `/todos` | Open the active session's todo checklist in the main view. |
| `/jobs` | Open the active session's background jobs (status including OOM kills, runtime, command, output file, and any residual processes) in the main view. See [Background jobs](tools-and-bundles.md#background-jobs). |
| `/status` | Show daemon URL/PID/DB/uptime, runtime generation and server instance (including draining/update status), WebUI URL, Project, agent, model, effort, permission mode, and known session cost in USD (including subagents). |
| `/copy` / `/paste` | Copy the last assistant reply to the clipboard / paste text or image from the clipboard. |
| `/editor` | Edit the current composer draft in `$VISUAL` or `$EDITOR`. |
| `/vim [on\|off]` | Toggle Vim modal editing in the composer. |
| `/theme` | Live-preview and save a color theme (`auto`, `hya`, `light`, `contrast`, `ember`). |
| `/notifications [on\|off]` | Toggle desktop notifications when background turns finish or request approval. |
| `/thinking [on\|off]` | Expand or collapse all `Thinking` blocks in the transcript. |
| `/tools [on\|off]` | Expand or collapse all tool call cards in the transcript. |
| `/config [reload\|edit\|init]` | Inspect active `tui.toml` settings, reload from disk, edit in `$EDITOR`, or generate a starter `tui.toml`. |
| `/set preset <name>` / `/set <part> on\|off` | Switch layout preset or toggle `startup`, `statusline`, `todos`, `subagents`, or `sidebar` for this session. |
| `/sidebar [on\|off]` / `/projects-sidebar [on\|off]` | Show or hide the right session sidebar or left Projects sidebar. |
| `/layout ...` | Control tiled panes in `workspace` preset (`split`, `focus`, `close`, `reset`, `show`). |
| `/reload [--force] [target]` (`/reload-<target>`) | Hot-reload all resources and rebind the open session to the latest bundle/config/server generation (`--force` cancels an active turn first; re-execs the TUI and upgrades the launcher supervisor in-place when TUI or WebUI assets changed on disk). Or target `-config`, `-keybindings`, `-theme`, `-bundles`, `-extensions`, `-mcp`, `-commands`, `-skills`, `-context`, `-layout`, `-server` (`--binary` triggers a zero-interruption binary handoff), or `-tui`. |
| `/update [check\|apply\|rollback] [--version <v>] [--bundles=profile\|compat\|all\|none] [--force]` | Check for a newer verified Hya release (`/update` or `/update check`), showing zero-downtime hot-reload eligibility and coordinated bundle updates; install it with live progress (`/update apply`, supporting `--version`, `--bundles`, `--no-bundles`, and `--force`); or restore the `previous` release (`/update rollback`). |
| `/refresh` | Re-sync sessions, transcript, models, skills, and commands from the daemon. |
| `/reconnect` | Reconnect to (or restart) the local daemon after `hya server stop`. |
| `/connect-remote [<link>]` / `/disconnect-remote` | Switch this UI to a remote `hya://` relay link, or return to the local daemon. |
| `/api [METHOD /v2/path [JSON]]` | Browse `/v2` endpoints or send a raw JSON request to the connected daemon. |

---

## Customizing shortcuts (`/keybind` & `tui.toml`)

Bind any key chord (`Alt+G`, `F6`, `Ctrl+R`, etc.) to any slash command interactively with `/keybind` (saved to `~/.local/state/hya/tui-state.json`), or declare team/dotfile defaults under `[keys]` in `~/.config/hya/tui.toml` (see [Configuration Reference](configuration.md#tui-configuration-tuitoml)):

```text
/keybind                           # Open the filterable shortcut browser
/keybind set Alt+G /tools on       # Bind Alt+G in conversation focus
/keybind set F6 /layout focus left # Bind F6 across the workspace
/keybind show Alt+G                # Inspect what a key or command is bound to
/keybind unset Ctrl+C              # Disable a shortcut completely
/keybind reset Alt+G               # Reset one key to its default
/keybind reset all                 # Reset all custom keybindings
```

---

## Custom Markdown command placeholders

Templates in `.hya/commands/<name>.md` and `~/.config/hya/commands/<name>.md` expand positional arguments before sending the prompt (see [Skills, Custom Commands & MCP](../guide/skills-commands-and-mcp.md)):

| Placeholder | Expands to |
| --- | --- |
| `$ARGUMENTS` or `$@` | Full raw argument text after `/<name>` |
| `$1`, `$2`, … | Whitespace-split positional arguments (supports `"quoted strings"`) |
| `${1:-default}` | Argument `$1`, or `default` when omitted |
| `${@:-default}` | All arguments, or `default` when none were passed |
| `${@:2}` / `${@:2:3}` | Arguments starting at `$2` / up to `3` arguments starting at `$2` |
