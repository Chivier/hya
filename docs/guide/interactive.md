# Interactive Mode (TUI & WebUI)

Running `hya` in a terminal gives you two live interfaces attached to the same local background server:

- **Terminal TUI** right where you ran `hya`.
- **Browser WebUI** at `http://127.0.0.1:3250` (pick another port with `hya --web-port 8000`, or let the OS choose one with `hya --web-port 0`).

Both draw the exact same workspace over Hya's `hya.v2` API and stay synchronized in real time. You can start a task in your terminal, drag a screenshot into the browser tab, and close either window without interrupting a running turn.

## Starting, resuming, and switching sessions

```sh
hya                  # Open a fresh session in the current folder
hya -c               # Continue the most recent session in this folder (--continue)
hya -r               # Pick any past session from an interactive list (--resume)
hya -r hysec_01J...  # Reopen a specific session by ID
```

Once inside Hya, you can switch or clean up chats anytime:

- **`/new`** (or **`/clear`**) starts a clean session in the current Project.
- **`/new --temp`** opens a throwaway scratch chat in a temporary directory without touching any Project.
- **`/sessions`** opens the searchable session picker: press **`F2`** to rename, **`Ctrl+D`** to delete, **`Ctrl+A`** to show or hide archived chats, or **`F3`** to search across all Projects.
- **`/exit`** (or pressing **`Ctrl+C` twice**) closes the UI and archives the current session.
- **`Ctrl+D`** on an empty input box (or `/to-background`) detaches your terminal while leaving background work alive. In the browser, just close the tab.
- **Resume hint on exit:** When you cleanly exit a persisted session (`/exit`, `Ctrl+C` twice, `/to-background`, or `Ctrl+D`), Hya restores your terminal and prints a copy-pasteable, shell-quoted resume command:
  ```text
  Resume this session with:
  hya --yolo --resume hysec_01J...
  ```
  The hint preserves relevant launch flags (`--config`, `--profile`, `--model`, `--effort`, `--yolo`, `--bare`, `--bundles`, `--pure`, `--db`), omits one-shot options (`-c`, `-r`, `--web-port`, `--allow-host`), resolves subagent views to their root session, and never echoes secret `hya://` relay links or URL credentials. Unused sessions, temporary `/new --temp` chats, TUI reloads, signals, and error exits do not print a hint.

## Everyday prompting

The composer at the bottom handles files, shell commands, images, and queued follow-ups out of the box:

- **Mention files with `@`:** Type `@` followed by part of a filename (like `@auth`), then use **Up/Down** and **Tab** to insert `@src/auth.ts` so Hya reads the exact file you mean.
- **Run quick shell commands with `!`:** Start a line with `!` (such as `!git status` or `!cargo test -p api`) to run a command directly in your session without spending a model round-trip.
- **Paste screenshots and long snippets:** Press **`Ctrl+V`** (or run `/paste`) to attach a clipboard image as `[image #1]`, or drag files and screenshots straight onto the WebUI tab (up to 20 MiB per file). Pastes longer than 10 lines automatically fold into a compact chip so your composer stays readable.
- **Queue, steer, or stop while Hya works:** You don't need to wait for a reply to finish. Type your next instruction and press **Enter** to queue it for the next turn. To correct the running turn without cancelling it, run **`/steer <message>`**: the reply reports the steer as accepted, and the transcript marks the message `steered` once it is applied at the next safe boundary in the same turn. The original turn keeps its reply, running state, and usage. Press **`Esc`** on an empty composer to stop the current turn instead. If the server does not support native steering, `/steer` reports it as unavailable and restores your draft; Enter still queues normally. Your own running `!` shell command or manual compaction cannot take a steer either, nor a prompt of yours that is still being sent, also while it retries a busy session; in the session where that work runs, `/steer` says so without asking the server, also after you switch away and back. It also answers by itself in two cases it reads from the transcript, after waiting until the session's transcript has been read once since it was opened, but not for later reads, and then loading earlier rows when none of the loaded ones is a user message: a session with no turn yet has no turn to steer, and another client's `!` shell command cannot take a steer while its turn row has not arrived. With no session open, or in a subagent's session, which is read-only, `/steer` only says so and does not restore your draft. In every other case, such as a turn another client started, `/steer` asks the server and reports its answer; it also says when the session no longer exists, and while the session is being deleted or the server is shutting down, the server refuses a new steer and `/steer` says so. If the transcript read it waits for fails, also before you run `/steer`, or a request fails otherwise before the steer is sent, `/steer` says the message was not sent; once it is sent, a server error, a lost connection or an answer `/steer` does not know leaves its delivery unknown, and `/steer` does not retry it. If you leave the session before the answer arrives, by switching to another or because it is closed or deleted, a steer not sent yet is not sent, and the transcript now shown says that the steer for the other session was not applied or that its delivery is unknown; an accepted steer changes nothing there. Unless the steer is accepted, no session is open, or you are in a subagent's session, your draft is restored if the composer is empty, also after you leave.
- **Draft comfortably:** Turn on Vim motions with `/vim on`, open `$EDITOR` for a long prompt with `/editor`, or press **`Ctrl+X` then `/`** to run a slash command without losing a half-written message.

### Prompt history

Press **Up** (or **`Ctrl+P`**) on the first row of the composer to bring back an earlier prompt, and **Down** (or **`Ctrl+N`**) on the last row to go forward again. Up leaves the cursor at the end of the recalled prompt and Down at its start. Going past the newest entry brings back what you were typing, with the cursor at its end. Inside a multi-line or wrapped prompt, Up and Down move the cursor row by row and only switch prompts once the cursor reaches the top or bottom row.

- **Remembered per directory and profile, across restarts:** Hya appends prompts sent from the directory you launched it in to `<state>/prompt-history/<hash>.jsonl` for the `default` profile and `<state>/profiles/<name>/prompt-history/<hash>.jsonl` for non-default profiles (where `<state>` is `~/.local/state/hya`, `$XDG_STATE_HOME/hya`, or `$HYA_HOME/state`; file mode `0600`). Prompts from the current run come first; each TUI instance loads history at startup and does not live-sync new prompts from other open windows. Startup reads only the last 4 MiB of the file and keeps up to 200 prompts in memory, while the file continues appending on disk.
- **Shell commands:** If the composer starts with `!`, Up steps only through earlier `!` commands.
- **Folded pastes and files:** `[paste #N]` and `[file #N]` chips are saved with their content and come back as chips. Clipboard images are not saved, so their `[image #N]` tokens are left out of saved prompts.
- **Cleared drafts:** Text you clear with **`Esc`** or **`Ctrl+C`** is added to history, so **Up** brings it back.
- **Editing a recalled prompt** turns it into your new draft. The saved entry does not change.
- To forget a directory's history, delete its file; to forget all of it, delete the `prompt-history` directory.

## Reviewing changes, rewinding, and branching

Hya snapshots file changes made through structured tools such as `write`, `edit`, and `apply_patch`.

- **`/diff`** opens an interactive Git diff viewer for uncommitted changes and new files (`n` / `p` steps through files, `r` refreshes).
- **`/undo`** rewinds one turn: it removes the last prompt and reply, **restores files changed by structured tools** during that turn, and places your prompt back in the composer so you can reword it. Files changed only by shell commands stay as they are. Run `/undo` again to step back further. Hya leaves a file unchanged and reports it when the file changes during the undo or its current content cannot be saved for `/redo` (for example, a file larger than 2 MiB). If a symlink points to different files before and after a tool writes through it, `/undo` reports the path as skipped because the saved contents may belong to a different file. If a recorded file destination later redirects to a different file, local undo and redo leave that file alone and report the change. If a snapshot operation fails, `/undo` changes no files.
- **`/redo`** reapplies a turn you just undid (available until you send a new message). A file can still be restored after a later undo fails to write it. If a file has changed since the undo that left it in place, `/redo` reports the conflict and leaves the file unchanged.
- **`/fork`** branches the conversation into a brand-new session—either from the latest message or from an earlier turn—so you can test a second approach side by side. While the fork opens, pressing Enter keeps your draft in the input. Check which session is open, then press Enter again to send. If the fork fails, your draft stays in the input.

## Layouts, themes, and management views

By default, Hya uses the single-column `statusline` layout: conversation on top, boxed composer underneath, and a compact status bar showing your model, permission mode, Git branch, and context usage.

The status bar shows the session's recorded model cost in USD next to context usage. You can also run `/status` to see the cost in any layout. The total includes all descendant subagents. A `(partial)` label means some calls were unpriced and only the known costs are included; if no cost is known, Hya hides it.

On a wide monitor (150+ columns), try the multi-pane workspace:

```text
/set preset workspace
```

| Preset | Best for | What it shows |
| --- | --- | --- |
| `statusline` *(default)* | Everyday terminal & browser work | Conversation, boxed input, and a one-line status bar |
| `minimal` | Small windows, zero chrome | Conversation and input only (model & mode sit on the input border) |
| `dock` | Borderless terminal feel | Borderless `╰─` prompt with active todos and helpers stacked above |
| `workspace` | Wide monitors | Resizable sidebars for Projects, Sessions, Todos, and Context (`Alt+Arrows` switches panes) |

To save your layout, theme, and shortcut preferences permanently, run `/config init` (or `/config edit`) to edit `~/.config/hya/tui.toml`:

```toml
version = 2
preset = "workspace"
theme = "auto"
vim = false
notifications = true
```

- **Themes & clipboard:** Preview color themes (`auto`, `hya`, `light`, `contrast`, `ember`) with **`/theme`**. Drag your mouse across any chat text to copy it automatically, or run **`/copy`** to grab Hya's last reply. Toggle desktop alerts for background turns with **`/notifications on|off`**.
- **Search every shortcut with `?`:** Press **`?`** on an empty composer (or run `/help`) to search all active keybindings and slash commands live.

### Built-in management views

Press **`Esc`** to close any overlay and jump right back to your chat:

| Command | What you manage there |
| --- | --- |
| `/key` | Add model providers, paste or rotate API keys, refresh models, and send a quick test ping |
| `/permissions` | Switch permission modes (`Shift+Tab` cycles inline); pair with `/rules` to inspect or revoke grants |
| `/subagents` | Watch live helper transcripts, inspect finished helpers (`Ctrl+A`), or steer a helper (`s`) |
| `/project` | Switch Projects, group multiple folders into one Project, or start a scratch session |
| `/mcp` · `/skills` · `/bundles` | Connect MCP servers, browse `SKILL.md` playbooks, and manage `.hyabundle` packages |

For the complete list of slash commands and custom keybindings (`/keybind`), see [Slash Commands & Keybindings](../reference/commands-and-keybindings.md). To learn how approval prompts and folder rules work, head next to [Projects, Permissions & Trust](projects-and-permissions.md).
