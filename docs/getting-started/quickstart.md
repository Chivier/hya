# 5-Minute Quickstart

Go from a fresh install to reading, editing, and undoing real code changes in five minutes. If you haven't installed `hya` yet, start with [Installation](installation.md).

## 1. Open Hya in a project

Navigate into any project directory (or create an empty test folder) and run `hya`:

```sh
cd ~/my-project
hya
```

Running `hya` does three things automatically:

1. Starts your local background daemon (`hya server`) if it isn't already running.
2. Opens the **Terminal TUI** in your terminal.
3. Serves the **Browser WebUI** at `http://127.0.0.1:3250`—open that URL if you prefer working in a browser tab.

If this is your first time opening the folder and it contains `.hya/` project files, Hya asks whether to trust repository extensions (`all` or `limited`). Before you connect a real AI provider, Hya starts on its built-in **`hya/offline`** echo model so you can test the prompt right away.

## 2. Connect a model

Add an API key directly inside the TUI:

1. Type `/key` and press **Enter** to open the Provider screen.
2. Press **`a`** to add a provider, choose a protocol (`anthropic`, `openai-response` for OpenAI, `google` for Gemini, `grok`, or `openai` for OpenRouter, Ollama, and vLLM), and paste your API key.
3. Pick your default model from the fetched list, then press **Esc** to return to your chat.

To sign in from your shell, quit Hya (press **Ctrl+C** twice) and run `hya auth login`. Enter a provider number or name and follow the browser or CLI instructions. If you use Antigravity through the AGY bundle, choose **agy** directly. If you have a base URL and an API key, choose **Custom API**, pick the protocol, enter the base URL, then paste the key. Each character appears as `*`.

Run `hya model list --refresh` to see available models.

See [Models & Authentication](../guide/models-and-auth.md) for local servers, environment variables, and custom `models.toml` setups.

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

Ready to go deeper? Continue to **[Interactive Mode](../guide/interactive.md)** or browse **[Slash Commands & Keybindings](../reference/commands-and-keybindings.md)**.
