# 5-Minute Quickstart

Read, edit and undo real code changes in five minutes. Before you start, [install Hya](installation.md) and [connect a model](connect-a-model.md).

## 1. Open Hya in a project

If Hya is already open in your project, skip to the next step. Otherwise, open a project directory and run `hya`:

```sh
cd ~/my-project
hya
```

If prompted, [review project trust](../guide/projects-and-permissions.md) before continuing. For a tour of the terminal and browser, see [Interactive Mode](../guide/interactive.md).

<a id="2-connect-a-model"></a>

## 2. Check your active model

Check the model in the status bar. If it says `offline`, use `/model` to select a configured model or follow [Connect a model](connect-a-model.md) to set one up.

## 3. Read and edit files with `@file`

Ask Hya to explore the codebase in plain English:

```text
Summarize how this project is organized and where entry points live.
```

To point Hya at specific files, type **`@`** followed by part of a filename. Use the arrow keys and **Tab** or **Enter** to pick from the fuzzy file menu:

```text
Add a short Quick Test section to @README.md based on @package.json
```

## 4. Approve permission prompts

Whenever Hya wants to edit a file or run a shell command that isn't pre-approved, a permission bar appears above the input box:

- Press **`1`** — **Allow once** for this action only.
- Press **`2`** — **Always allow** matching actions in this project.
- Press **`3`** (or **Esc**) — **Deny** and tell Hya what to do instead.

You can adjust modes (`Shift+Tab`) or edit saved rules anytime—see [Projects & Permissions](../guide/projects-and-permissions.md).

## 5. Review `/diff` and `/undo`

- **Inspect changes:** Type `/diff` and press **Enter** to open a side-by-side Git diff of your working tree (`Esc` closes the view).
- **Rewind a turn.** Run `/undo` to roll back the conversation and restore files changed with structured tools such as `write` and `edit`. Files changed only by shell commands stay as they are. Run `/redo` to restore the undone turn.

## Everyday cheat sheet

Press **`?`** on an empty input box anytime to search every command and shortcut.

| Input | Action |
| --- | --- |
| `Enter` / `Shift+Enter` (`Ctrl+J`) | Send message / insert a newline |
| `@filename` | Mention a project file with fuzzy search |
| `!git status` | Run a shell command directly in the chat |
| `/model` · `/effort` | Switch AI models or adjust reasoning effort (`low` … `max`) |
| `/diff` · `/undo` · `/redo` | Inspect Git changes or rewind/restore turns and file edits |
| `/new` · `/sessions` | Start a fresh chat or switch between saved sessions |
| `Esc` | Interrupt a running turn or close an open panel |
| `Ctrl+D` (empty input) | Detach TUI while leaving the session active in the background |
| `Ctrl+C` twice (or `/exit`) | Exit Hya and archive the current session |

Explore [Basic Usage](../guide/overview.md) for more ways to work with Hya, or go directly to [Interactive Mode](../guide/interactive.md) or [Slash Commands & Keybindings](../reference/commands-and-keybindings.md).
