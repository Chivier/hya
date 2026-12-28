# Authoring Skills, Commands & Workflows

Write a [skill](#writing-skills-skillmd) for a procedure Hya can load on demand, a [slash command](#custom-slash-commands-hyacommandsnamemd) for a reusable prompt, or a [script](#multi-stage-agent-scripts) for work that passes between agents.

The examples use a [trusted project](../guide/projects-and-permissions.md#checkout-trust-on-new-folders). For personal use, save files under `~/.config/hya/` instead of the project’s `.hya/` directory. You can also [change how goal and loop runs are evaluated](#customizing-goal--loop-evaluators).

## Writing Skills (`SKILL.md`)

Save this playbook as `.hya/skills/db-migrations/SKILL.md`. The description helps the model decide when to load the instructions.

<div class="docs-tabs" data-label="Create and try a skill">

<div id="author-skill" data-tab="SKILL.md">

```markdown
---
name: db-migrations
description: Safe PostgreSQL schema migration rules and rollback checklist. Use whenever adding or altering database tables.
disable-model-invocation: false
---

# Database Migration Checklist

1. Never rename or drop an existing column in the same deploy that stops reading it.
2. If this skill includes `checklist.sql`, read it before drafting the migration.
3. For SQLx projects, run `cargo sqlx prepare --check` after editing queries.
```

</div>

<div id="author-resources" data-tab="Files">

```text
.hya/skills/
└── db-migrations/
    ├── SKILL.md
    └── checklist.sql     # optional reference file relative to the skill directory
```

When `/skill:db-migrations add an index on users.email` runs, Hya wraps the playbook in a `<skill name="db-migrations" location="...">` block and tells the model that relative file references (like `checklist.sql`) resolve against that skill folder.

</div>

<div id="author-invoke" data-tab="Try it">

Run `/reload-skills` after saving. Open `/skills` and confirm that `db-migrations` points to the expected directory. Then enter this request in chat.

```text
/skill:db-migrations Review the risks of adding an index on users.email. Do not edit files.
```

At session startup, Hya puts only each skill's `name` and `description` into the model's catalog so your context window stays lean. Hya loads the full `SKILL.md` body only when the model calls the `skill` tool or when you invoke `/skill:db-migrations` directly.

</div>

</div>

### Frontmatter Fields

Start the file with YAML between two `---` lines. Only `name` and `description` are required.

<div class="docs-tabs" data-label="Skill frontmatter">

<div id="author-required" data-tab="Required">

| Field | Rules |
| --- | --- |
| `name` | Use up to 64 lowercase letters, digits and single hyphens. For example, `db-migrations`. |
| `description` | Explain what the skill covers and when to use it in up to 1,024 characters. |

</div>

<div id="author-optional" data-tab="Optional">

| Field | Behavior |
| --- | --- |
| `disable` | Defaults to `false`. Set it to `true` to skip the skill entirely. |
| `disable-model-invocation` | Defaults to `false`. Set it to `true` to require an explicit `/skill:<name>` invocation. |
| `allowed-tools`, `model`, `license` | Hya stores these compatibility fields as metadata. They do not change runtime permissions or model selection. Unknown keys are ignored. |

</div>

</div>

### Discovery Precedence & Bundled Files

Hya checks the immediate subdirectories of each skill root. Across roots, the first matching name wins.

<details class="guide-detail">
<summary>Search order and directory symlinks</summary>

For project skills, Hya follows directory symlinks only within the repository.

1. `<workdir>/.hya/skills` (followed by additional roots in your multi-root Project)
2. `~/.config/hya/skills`
3. `~/.claude/skills`
4. `<workdir>/.agents/skills` (followed by additional Project roots)
5. `~/.codex/skills`
6. `~/.agents/skills`
7. Built-in fallback skills (`agent-bundle-authoring` and `secure-self-update`)

</details>

<details class="guide-detail">
<summary>A skill is missing or points to the wrong file</summary>

If a `SKILL.md` has broken frontmatter or collides with another skill in the **same** root, Hya surfaces a clear warning at startup and at the top of `/skills`. Run `/reload-skills` after editing a skill on disk.

</details>

## Custom Slash Commands (`.hya/commands/<name>.md`)

Save the prompt below as `.hya/commands/write-tests.md`. The filename creates the `/write-tests` shortcut.

<div class="docs-tabs" data-label="Create and test a slash command">

<div id="author-template" data-tab="Template">

```markdown
---
description: Write unit tests for a file
argument-hint: "<file> [edge-cases]"
---
Write thorough unit tests for @$1.

Focus areas: ${2:-happy path, boundary values, and error cases}.
Run the test suite after writing them and fix any failures.
```

</div>

<div id="author-run-command" data-tab="Run in Hya">

Run these lines separately in chat. Replace the sample path with a file in your project. This prompt asks Hya to write and run tests.

```text
/reload-commands
/write-tests src/parser.rs "malformed UTF-8 and empty inputs"
```

The quoted phrase becomes one argument. Omit it to use the default focus areas in the template.

</div>

</div>

### Command Discovery & Frontmatter

Hya walks command directories **recursively** (first match wins):

1. **Project commands:** `<workdir>/.hya/commands/**/*.md` (and `.hya/command/**/*.md`), then each additional Project root.
2. **User commands:** `~/.config/hya/commands/**/*.md` (and `~/.config/hya/command/**/*.md`).

<details class="guide-detail">
<summary>Nested folders and reserved names</summary>

Nested folders become slash-separated command names: `.hya/commands/git/release-notes.md` registers `/git/release-notes`. Names starting with `skill:` are reserved for skills.

</details>

<details class="guide-detail">
<summary>Optional command metadata</summary>

Frontmatter is optional and supports `description` (shown in autocomplete), `argument-hint` (or `hints`), `name` (explicit command override), and `subtask` (`true` to delegate execution).

</details>

### Argument Substitution

For `/write-tests src/parser.rs "malformed UTF-8 and empty inputs"`, `$1` expands to `src/parser.rs` and `$2` contains the entire quoted phrase.

<div class="docs-tabs" data-label="Command argument syntax">

<div id="author-args" data-tab="Arguments">

| Placeholder | Expansion |
| --- | --- |
| `$1`, `$2`, … | Positional argument (quoted strings like `"foo bar"` count as a single argument; empty if omitted). |
| `$ARGUMENTS` or `$@` | Raw argument string exactly as typed after the command name. |

</div>

<div id="author-defaults" data-tab="Defaults">

| Placeholder | Expansion |
| --- | --- |
| `${1:-fallback}` | Value of `$1` when provided and non-empty, otherwise `fallback`. |
| `${@:-fallback}` | All arguments if any were passed, otherwise `fallback`. |

</div>

<div id="author-slice" data-tab="Slices">

| Placeholder | Expansion |
| --- | --- |
| `${@:2}` / `${@:2:3}` | Slice of positional arguments starting at `$2` (optionally capped at length `3`). |

Use `${@:2}` to pass all arguments after the file path to a later part of the prompt.

</div>

</div>

## Multi-Stage Agent Scripts

A [REPL Mode script](../reference/tools-and-bundles.md#repl-mode-scripts) can pass work between agents. Put one in a slash command to run the same stages again. REPL Mode is off by default, so set `mode = "with_tools"` under [`[tools.code]`](../reference/configuration.md#toolscode-and-toolscodejudge) first.

Save this command as `.hya/commands/ship-fix.md`. **The `hya-task` stage edits files.**

````markdown
---
description: Plan a fix, implement it, and repeat until a reviewer accepts
argument-hint: "<bug>"
---
Run the script below with `repl-mode__run`. Do not change it. Pass the bug as
`args.request`, then report the outcome.

Bug: $ARGUMENTS

```js
const plan = await agents.run({
  agent: "hya-scout",
  prompt: `Investigate and write a concrete fix plan. Change nothing.\n\nBug: ${args.request}`,
});
if (plan.status !== "done") return plan;

let feedback = "";
for (let round = 1; round <= 3; round++) {
  const fix = await agents.run({
    agent: "hya-task",
    prompt: `Fix this bug and run the relevant tests.\n\nBug: ${args.request}\n\nPlan:\n${plan.report}\n\n${feedback}`,
  });
  if (fix.status !== "done") return fix;
  const review = await agents.run({
    agent: "hya-reviewer",
    prompt: `Review the uncommitted diff and run the tests.\n\nBug: ${args.request}`,
    result: { accepted: "true or false", findings: "what must change, or an empty string" },
  });
  if (String(review.result?.accepted) === "true") return { rounds: round, summary: fix.report };
  feedback = `A reviewer rejected the previous attempt:\n${review.result?.findings ?? review.report}`;
}
return { accepted: false, feedback };
```
````

Reload the commands and start it in chat.

```text
/reload-commands
/ship-fix The reset button stays disabled after a failed request
```

| `agents.run` field | Meaning |
| --- | --- |
| `agent`, `prompt` | Required. The agent sees only this prompt, so include the request and earlier reports. |
| `result` | Fields to return, as `{name: "what to put there"}`. They arrive parsed in `result`, which is `null` if the agent did not supply them. |
| `model`, `effort` | Override the agent's model route for this run. |
| `timeout_secs` | Defaults to `600`, at most `1800`. |

Each call resolves to `{handle, session, status, report, result}`. `status` is `done`, `failed`, `cancelled` or `timeout`. Use `Promise.all` for stages that do not depend on each other. The whole script stops after 30 minutes unless its first line [raises the limit](../reference/tools-and-bundles.md#repl-mode-scripts), to at most 50 minutes.

The calling agent needs the `task` tool from `hya/multi-agent` and can start only the agents it may delegate to.

Hya can also store a script by name. Ask it to pass `save_as` with the script, and later to run that name with new `args`.

To share the command, list it under `resources.commands` in a [bundle](bundles.md). The optional [`hya-extra/orchestrator`](https://github.com/chrono-foundry/hya/tree/main/bundle/extra/orchestrator) bundle adds a lead agent that works only through such scripts and stores them by name.

## Customizing Goal & Loop Evaluators

Choose the corresponding evaluation mechanism below.

<div class="docs-tabs" data-label="Goal and loop evaluation">

<div id="author-goal" data-tab="Goal">

In `hya goal`, the worker reports completion through `goal_complete`. The private reviewer gets the goal and a short report, then inspects the workspace in a child session. Remove old Goal evaluator registrations and CLI overrides when migrating. See [Goal mode](../advanced/automation.md#2-judge-verified-autopilot-hya-goal).

</div>

<div id="author-model" data-tab="Loop model">

Pass `--evaluator-model provider/model` to [`hya loop`](../advanced/automation.md#3-command-verified-autopilot-hya-loop) for one run. For a persistent setting, edit `~/.config/hya/bundles/hya/loop.toml`.

```toml
[loop]
evaluator_model = "anthropic/claude-sonnet-4-6"
```

</div>

<div id="author-hooks" data-tab="Loop hooks">

Register a [sidecar plugin or bundle](plugins-and-hooks.md) for a hook declared by `hya/loop`. Returning `null` defers to the next hook or built-in evaluator.

<details class="guide-detail">
<summary>Hook inputs and expected replies</summary>

| Hook point | Input payload | Expected reply |
| --- | --- | --- |
| `hya/loop:verifier` | `{ target, transcript }` | `{ score, satisfied, evidence_quality, critical_gaps, iteration_summary, reason }` |
| `hya/loop:planner` | `{ target, history, last, planner_notes }` | `{ directive, continuity_brief, planner_notes, strategy_change, change_note }` |
| `hya/loop:should_stop` | `{ target, transcript }` | `{ stop: boolean, reason: string }` (`stop: true` ends the loop immediately) |

</details>

</div>

</div>
