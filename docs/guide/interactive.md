# Interactive Mode (TUI & WebUI)

Learn to read the terminal workspace, continue a session in your browser, attach a screenshot, and review a change.

## First launch

Run `hya` in your project folder. If **Project Trust** appears, review [what the trust options allow](projects-and-permissions.md) before continuing.

Check the model at the bottom of the screen. If it says **offline**, you can still explore the controls below. Open `/model` to choose a configured model or follow [Connect a model](../getting-started/connect-a-model.md) to set one up.

## Read the terminal workspace

The examples use Hya 0.68.0 in a sample Git project called **Atlas**. The session is offline, so you can follow the walkthrough without a provider key. Select any screenshot to open it at full size.

[![Terminal showing the question “What port does Atlas use?” echoed by hya/offline, with the message box and status bar below.](../assets/interactive/terminal.png)](../assets/interactive/terminal.png)

**Terminal TUI · Default layout** — Read the screen from top to bottom.

1. **Conversation.** The question appears twice because the offline model echoes it. Hya hasn't inspected the project or identified a port.
2. **Composer.** Type in the outlined box. Start with `/` for commands, `@` for project files, or `!` for a shell command.
3. **Status bar.** In this example, `offline` is the model, `default` is the permission mode, `atlas` is the working directory, and `main` is the Git branch.

### Find a command

Press **?** in an empty composer or enter `/help`. Type `/diff` in the filter to see what the command does. Press **Esc** to close the help panel, then run the command from the composer.

[![Terminal Help filtered to /diff, showing its description and the keys to scroll or close the panel.](../assets/interactive/help.png)](../assets/interactive/help.png)

**Terminal TUI · Help** — The filter narrows the list as you type. The footer shows the keys that work in the open panel.

## Continue in the browser

Open [the local WebUI](http://127.0.0.1:3250) on the machine running Hya. If you started Hya with `--web-port 8000`, use port `8000` instead. With `--web-port 0`, use the address printed at startup.

The terminal and browser share a local server. To follow the same conversation, check which session is open in each view.

1. In the terminal, enter `/sessions`. Highlight your session and press **F2** to give it a recognizable name, such as **Atlas port review**.
2. In the browser, click the terminal area, enter `/sessions`, and type part of the name to filter the list.
3. Highlight the matching session and press **Enter**. Check that you see the same messages before sending a follow-up.

[![WebUI session picker filtered by “port review” with Atlas port review selected and the session shortcuts below.](../assets/interactive/pick.png)](../assets/interactive/pick.png)

**WebUI · Session picker** — Here, `port review` matches one of four entries. If a session is missing, press **Ctrl+A** to toggle archived sessions or **F3** to search across projects.

## Starting, resuming, and switching sessions

```sh
hya                  # Open a fresh session in the current folder
hya -c               # Continue the most recent session in this folder (--continue)
hya -r               # Pick any past session from an interactive list (--resume)
hya -r hysec_01J...  # Reopen a specific session by ID
```

Use these commands to start a separate conversation or leave the current one:

- **`/new`** (or **`/clear`**) starts a clean session in the current Project.
- **`/new --temp`** opens a throwaway scratch chat in a temporary directory without touching any Project.
- **`/sessions`** opens the [session picker](#continue-in-the-browser). **Ctrl+D** inside the picker deletes the selected session.
- **`/exit`** (or pressing **`Ctrl+C` twice**) closes the UI and archives the current session.
- **`Ctrl+D`** on an empty input box (or `/to-background`) detaches your terminal while leaving background work alive. In the browser, just close the tab.
<details>
<summary>How to use the resume command printed on exit</summary>

When you cleanly exit a persisted session (`/exit`, `Ctrl+C` twice, `/to-background`, or `Ctrl+D`), Hya restores your terminal and prints a copy-pasteable, shell-quoted resume command:
```text
Resume this session with:
hya --resume hysec_01J...
```
The hint preserves relevant launch flags (`--config`, `--profile`, `--model`, `--effort`, `--yolo`, `--bare`, `--bundles`, `--pure`, `--db`), omits one-shot options (`-c`, `-r`, `--web-port`, `--allow-host`), resolves subagent views to their root session, and never echoes secret `hya://` relay links or URL credentials. Unused sessions, temporary `/new --temp` chats, TUI reloads, signals, and error exits do not print a hint.

</details>

## Everyday prompting

### Work with files and commands

- **Mention files with `@`:** Type `@` followed by part of a filename (like `@auth`), then use **Up/Down** and **Tab** to insert `@src/auth.ts` so Hya reads the exact file you mean.
- **Run quick shell commands with `!`:** Start a line with `!` (such as `!git status` or `!cargo test -p api`) to run a command directly in your session without spending a model round-trip.
- **Draft comfortably:** Turn on Vim motions with `/vim on`, open `$EDITOR` for a long prompt with `/editor`, or press **`Ctrl+X` then `/`** to run a slash command without losing a half-written message.

### Attach a screenshot in the WebUI

Drag an image onto the browser terminal, or paste it with **Ctrl+V**. You can also run `/paste`. Dropped files can be up to 20 MiB each.

[![WebUI showing changes.png above the composer and an image number one marker inside an unsent message.](../assets/interactive/attach.png)](../assets/interactive/attach.png)

**WebUI · Attachment ready** — Check the filename above the composer and the matching `[image #1 changes.png]` marker in your draft. The image is attached but the message is still unsent. Choose a model that accepts images before asking it to interpret the screenshot.

Pastes longer than 10 lines fold into a compact chip.

### While a response is running

| Goal | Action |
| --- | --- |
| Queue a follow-up | Type a message and press **Enter**. It runs after the current turn. |
| Guide the current turn | Use `/steer <message>`. Look for `steered` in the transcript when Hya applies the instruction. |
| Stop the turn | Press **Esc** with the composer empty. |

<details>
<summary>When steering is unavailable or delivery is uncertain</summary>

If the server does not support native steering, `/steer` reports it as unavailable and restores your draft; Enter still queues normally. Your own running `!` shell command or manual compaction cannot take a steer either, nor a prompt of yours that is still being sent, also while it retries a busy session; in the session where that work runs, `/steer` says so without asking the server, also after you switch away and back. It also answers by itself in two cases it reads from the transcript, after waiting until the session's transcript has been read once since it was opened, but not for later reads, and then loading earlier rows when none of the loaded ones is a user message: a session with no turn yet has no turn to steer, and another client's `!` shell command cannot take a steer while its turn row has not arrived. With no session open, or in a subagent's session, which is read-only, `/steer` only says so and does not restore your draft. In every other case, such as a turn another client started, `/steer` asks the server and reports its answer; it also says when the session no longer exists, and while the session is being deleted or the server is shutting down, the server refuses a new steer and `/steer` says so. If the transcript read it waits for fails, also before you run `/steer`, or a request fails otherwise before the steer is sent, `/steer` says the message was not sent; once it is sent, a server error, a lost connection or an answer `/steer` does not know leaves its delivery unknown, and `/steer` does not retry it. If you leave the session before the answer arrives, by switching to another or because it is closed or deleted, a steer not sent yet is not sent, and the transcript now shown says that the steer for the other session was not applied or that its delivery is unknown; an accepted steer changes nothing there. Unless the steer is accepted, no session is open, or you are in a subagent's session, your draft is restored if the composer is empty, also after you leave.

</details>

### Prompt history

Press **Up** (or **`Ctrl+P`**) on the first row of the composer to bring back an earlier prompt, and **Down** (or **`Ctrl+N`**) on the last row to go forward again. Up leaves the cursor at the end of the recalled prompt and Down at its start. Going past the newest entry brings back what you were typing, with the cursor at its end. Inside a multi-line or wrapped prompt, Up and Down move the cursor row by row and only switch prompts once the cursor reaches the top or bottom row.

- **Remembered per directory and profile, across restarts:** Hya appends prompts sent from the directory you launched it in to `<state>/prompt-history/<hash>.jsonl` for the `default` profile and `<state>/profiles/<name>/prompt-history/<hash>.jsonl` for non-default profiles (where `<state>` is `~/.local/state/hya`, `$XDG_STATE_HOME/hya`, or `$HYA_HOME/state`; file mode `0600`). Prompts from the current run come first; each TUI instance loads history at startup and does not live-sync new prompts from other open windows. Startup reads only the last 4 MiB of the file and keeps up to 200 prompts in memory, while the file continues appending on disk.
- **Shell commands:** If the composer starts with `!`, Up steps only through earlier `!` commands.
- **Folded pastes and files:** `[paste #N]` and `[file #N]` chips are saved with their content and come back as chips. Clipboard images are not saved, so their `[image #N]` tokens are left out of saved prompts.
- **Cleared drafts:** Text you clear with **`Esc`** or **`Ctrl+C`** is added to history, so **Up** brings it back.
- **Editing a recalled prompt** turns it into your new draft. The saved entry does not change.
- To forget a directory's history, delete its file; to forget all of it, delete the `prompt-history` directory.

## Reviewing changes, rewinding, and branching

Run `/diff` in a Git project to see uncommitted changes. The example below uses a prepared change in Atlas. You can inspect it even while offline.

[![WebUI Git diff with README.md and src/config.ts in the file list. The selected file replaces port 8080 with 3000.](../assets/interactive/changes.png)](../assets/interactive/changes.png)

**WebUI · Diff viewer** — Select a file on the left with **n** or **p**. On the right, the line marked `−` removes port `8080`, and the line marked `+` adds `3000`. Scroll with **↑** and **↓**, press **r** to refresh, and press **Esc** to return to chat.

### Decide what to undo

The diff includes changes you made yourself. Hya snapshots edits made through structured tools such as `write` and `edit`. Only those recorded edits can be restored by `/undo`.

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
- **Find a shortcut.** Open [command help](#find-a-command) to search by key, command, or group.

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
