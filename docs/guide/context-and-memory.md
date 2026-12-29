# Context, Memory & AGENTS.md

Give Hya project instructions, track unfinished work, and keep a long conversation going as the model's context window fills up.

| What you want to do | Where to start |
| --- | --- |
| Reuse project conventions across sessions | [Create an `AGENTS.md` file](#writing-an-effective-agentsmd). |
| Check what Hya loaded | Run `/resources` to inspect [session context](#what-goes-into-the-system-prompt). |
| Pick up a multi-step task | Open [the session checklist](#tracking-multi-step-work-with-todo) with `/todos`. |
| Make room for a follow-up | Use [`/compact`](#manual-compact) or wait for [automatic compaction](#automatic-compaction-at-80). |

## Teaching Hya your repo conventions (`AGENTS.md`)

Put build commands, folder boundaries, and conventions that apply to every session in `AGENTS.md`. Keep longer procedures and reusable prompts separate so they only take up context when needed.

| File | When it loads | What to include |
| --- | --- | --- |
| `AGENTS.md` | Every session in scope | Build checks, repository layout, and safety rules |
| [`SKILL.md`](skills-commands-and-mcp.md) | On demand | Migration steps, release procedures, and API checklists |
| [`.hya/commands/*.md`](skills-commands-and-mcp.md) | When you invoke the command | Reusable prompts such as `/check-pr` |

### Writing an effective `AGENTS.md`

<div class="docs-tabs" data-label="Create project instructions">

<div id="draft-in-hya" data-tab="In Hya">

Open the repository in Hya and enter this command in the chat.

```text
/init
```

Hya inspects the repository layout, scripts, and toolchains to draft a starter file. Review the proposed commands and paths before saving.

</div>

<div id="write-agents-md" data-tab="Write manually">

Create `AGENTS.md` in the repository root. Use specific commands and paths that a new contributor would otherwise need to discover. Adapt this example to your project.

```markdown
# Build and checks
- Typecheck and lint
  `bun run check`
- Test the billing package
  `cargo test -p billing`

# Conventions
- Keep API schemas in
  `crates/api-types/`.
- Leave committed SQL migrations
  unchanged. Add a new numbered
  migration for each change.
```

</div>

</div>

**After editing**, run `/reload-context` in the current session to apply the changes on the next turn. Hya takes a snapshot on the first turn so the provider can reuse cached prompts. Check the `[Context]` banner or run `/resources` to verify which files loaded.

<details class="guide-detail">
<summary>Where Hya looks for AGENTS.md files</summary>

Hya merges instructions from general to specific when a session starts.

1. `~/.config/hya/AGENTS.md` supplies personal preferences across projects.
2. Parent directories above the repository supply shared instructions.
3. Each root in the active [Project](projects-and-permissions.md) contributes its own `AGENTS.md`.

[Session-only roots](projects-and-permissions.md#per-session-workspace-roots) extend file access without loading additional `AGENTS.md` files.

</details>

## Tracking multi-step work with `todo`

Open `/todos` to check the current plan. Hya saves the checklist in session state, so you can see what remains after a long conversation or a context summary.

| Layout | Where to see progress |
| --- | --- |
| `dock` | Above the prompt |
| `workspace` | In the **Todos** sidebar pane |

Each item has one of three states — `pending`, `in_progress`, or `completed`.

## Managing a long conversation

The `ctx` indicator in the status bar shows how much of the model's context budget is in use. Compaction makes room for more turns in the same session. The TUI displays **Compacting context…** while it runs.

<div class="docs-tabs" data-label="Context compaction">

<div id="automatic-compaction-at-80" data-tab="Automatic">

Hya starts compaction when usage exceeds **80% of the effective context budget**. By default, the budget is capped at 400,000 tokens. You can keep working in the same conversation.

1. Hya moves older tool output to local storage and keeps references in context.
2. If usage still exceeds 80%, Hya uses native folding when the provider supports it.
3. Otherwise, Hya summarizes completed work and changed paths, keeping recent prompts and the active checklist.

</div>

<div id="manual-compact" data-tab="Manual">

When you finish a milestone and want to continue related work, enter the following command in Hya.

```text
/compact
```

The alias `/summarize` does the same thing. The TUI refreshes the transcript when compaction finishes. After `/undo`, run `/redo` or start another prompt or shell turn before compacting.

For an unrelated task, start a separate session with `/new`.

</div>

</div>

**Your session log retains the original messages and tool calls.** Compaction changes what Hya sends to the model. You can still read the full output in the transcript.

<details class="guide-detail">
<summary>How Hya handles large tool results and long prompts</summary>

Hya moves the oldest large outputs, such as test logs and file reads, into `artifact://` storage first. It stops shelving results at about 40% of the budget or when it runs out of eligible results. Hya can read a reference later to recover exact lines.

Providers such as OpenAI Responses and Grok Build support native folding. When Hya builds its own structured summary, it preserves the active checklist and the newest prompts that fit in a 48,000-character section. Headings, separators, and the omission notice count toward that limit. For prompts over 8,000 characters, Hya preserves the beginning and end.

When Hya asks the model for a summary, the provider's connection and stream timeouts apply. With `hya exec --time-budget`, each summary request can use up to a quarter of the remaining time. If that share is under five seconds, Hya skips the request and continues with the context it can preserve locally.

</details>

### Optional context tuning

Use the defaults unless you need to change how Hya counts tokens or how much recent tool output stays in the prompt.

<div class="docs-tabs" data-label="Context settings">

<div id="context-budget" data-tab="Token budget">

Edit `~/.config/hya/config.toml` to adjust the context ceiling and token accounting.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[context]
token_accounting = "auto"
compact_max_context = 400000
```

Set `compact_max_context = 0` to remove the ceiling. The 80% threshold then applies to the model's full context window.

<details class="guide-detail">
<summary>How encrypted reasoning counts toward the budget</summary>

On routes that replay encrypted reasoning, `auto` counts the provider's known reasoning token total once per assistant message. Hya counts visible metadata and tool results separately and sends the original reasoning items.

If the provider supplies no usable total, or you choose `token_accounting = "estimate"`, the local estimate includes the encrypted payload. A large payload can make compaction start earlier.

</details>

</div>

<div id="recent-tool-output" data-tab="Tool output">

Edit `~/.config/hya/bundles/hya/compaction.toml` to control how many recent steps keep their full tool results inline. This example keeps the last six steps.

```toml
[compaction]
keep_recent = 6
```

</div>

</div>

For more settings, see [Concurrency, Limits & Diagnostics](../advanced/tuning.md) and the [Configuration Reference](../reference/configuration.md).

## What goes into the system prompt

Run `/resources` to see loaded context files, skills, commands, and other resources grouped by source.

<details class="guide-detail">
<summary>System instructions in the order Hya sends them</summary>

Hya sends the following as separate system-level blocks.

1. Built-in rules for kernel tools.
2. The agent's configured system prompt, if set.
3. Client-supplied session instructions, if set. See [Editor Integration](editor-integration.md#adding-instructions-to-a-session).
4. The recorded initial context, including the session environment and loaded `AGENTS.md` files.

</details>

## Refused replies leave model context

When a model refuses a request, Hya ends the turn with a refusal notice. The exchange stays in your transcript and session log. The next request uses the conversation as it stood before the refused turn.

<details class="guide-detail">
<summary>What happens to the refused prompt and tool calls?</summary>

Hya excludes the prompt, refusal text, and tool calls from subsequent model context, summaries, and retained prompts. A tool call requested in the refused round does not run. Hya closes it with `not run: the model refused` and code `REFUSED`.

</details>
