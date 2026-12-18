# Authoring Skills, Commands & Workflows

Skills, slash commands, and multi-stage workflows let you teach Hya domain procedures, save parameterized prompt shortcuts, and orchestrate multi-agent pipelines using plain Markdown files. Drop them into `.hya/`, reload, and use them immediately—no build step required.

## Writing Skills (`SKILL.md`)

A **Skill** is a directory containing a `SKILL.md` playbook plus any reference files you want Hya to read on demand:

```text
.hya/skills/
└── db-migrations/
    ├── SKILL.md
    └── checklist.sql     # optional reference file relative to the skill directory
```

```markdown
---
name: db-migrations
description: Safe PostgreSQL schema migration rules and rollback checklist. Use whenever adding or altering database tables.
disable-model-invocation: false
---

# Database Migration Checklist

1. Never rename or drop an existing column in the same deploy that stops reading it.
2. Read `checklist.sql` in this skill folder before writing `ALTER TABLE` statements.
3. Run `cargo sqlx prepare --check` after editing queries.
```

At session startup, Hya puts only each skill's `name` and `description` into the model's catalog so your context window stays lean. Hya loads the full `SKILL.md` body only when the model calls the `skill` tool or when you invoke `/skill:db-migrations` directly.

### Frontmatter Fields

Every `SKILL.md` must begin with a `---` YAML frontmatter block declaring `name` and `description`:

| Field | Required | Default | Purpose |
| --- | --- | --- | --- |
| `name` | **Yes** | — | Lowercase letters, digits, and single hyphens (`a-z0-9-`, max 64 chars). |
| `description` | **Yes** | — | Up to 1,024 chars explaining *what* the skill covers and *when* the model should load it. |
| `disable` | No | `false` | Set `true` to skip the skill completely. |
| `disable-model-invocation` | No | `false` | Set `true` to hide the skill from automatic model selection so it runs only when invoked via `/skill:<name>`. |
| `allowed-tools`, `model`, `license` | No | — | Accepted for compatibility with Agent Skills / Claude skill files (stored as catalog metadata, not enforced as runtime overrides). Unknown frontmatter keys are ignored cleanly. |

### Discovery Precedence & Bundled Files

Hya scans **immediate subdirectories** of each skill root (including directory symlinks bounded to the repository for project roots). When two roots define the same `name`, the first match wins:

1. `<workdir>/.hya/skills` (followed by additional roots in your multi-root Project)
2. `~/.config/hya/skills`
3. `~/.claude/skills`
4. `<workdir>/.agents/skills` (followed by additional Project roots)
5. `~/.codex/skills`
6. `~/.agents/skills`
7. Built-in fallback skills (`agent-bundle-authoring` and `secure-self-update`)

When `/skill:db-migrations add an index on users.email` runs, Hya wraps the playbook in a `<skill name="db-migrations" location="...">` block and tells the model that relative file references (like `checklist.sql`) resolve against that skill folder.

If a `SKILL.md` has broken frontmatter or collides with another skill in the **same** root, Hya surfaces a clear warning at startup and at the top of `/skills`. Run `/reload-skills` after editing a skill on disk.

---

## Custom Slash Commands (`.hya/commands/<name>.md`)

Custom commands turn Markdown prompt templates into `/name` shortcuts in the TUI composer.

Create `.hya/commands/write-tests.md`:

```markdown
---
description: Write unit tests for a file
argument-hint: "<file> [edge-cases]"
---
Write thorough unit tests for @$1.

Focus areas: ${2:-happy path, boundary values, and error cases}.
Run the test suite after writing them and fix any failures.
```

Reload and run it in Hya:

```text
/reload-commands
/write-tests src/parser.rs "malformed UTF-8 and empty inputs"
```

### Command Discovery & Frontmatter

Hya walks command directories **recursively** (first match wins):

1. **Project commands:** `<workdir>/.hya/commands/**/*.md` (and `.hya/command/**/*.md`), then each additional Project root.
2. **User commands:** `~/.config/hya/commands/**/*.md` (and `~/.config/hya/command/**/*.md`).

Nested folders become slash-separated command names: `.hya/commands/git/release-notes.md` registers `/git/release-notes`. Names starting with `skill:` are reserved for skills.

Frontmatter is optional and supports `description` (shown in autocomplete), `argument-hint` (or `hints`), `name` (explicit command override), and `subtask` (`true` to delegate execution).

### Argument Substitution

| Placeholder | Expansion |
| --- | --- |
| `$1`, `$2`, … | Positional argument (quoted strings like `"foo bar"` count as a single argument; empty if omitted). |
| `$ARGUMENTS` or `$@` | Raw argument string exactly as typed after the command name. |
| `${1:-fallback}` | Value of `$1` when provided and non-empty, otherwise `fallback`. |
| `${@:-fallback}` | All arguments if any were passed, otherwise `fallback`. |
| `${@:2}` / `${@:2:3}` | Slice of positional arguments starting at `$2` (optionally capped at length `3`). |

---

## Multi-Stage Workflows (`*.hya.md`)

When a task needs multiple specialized agents, parallel branches, or an independent verification loop, write a compiled Workflow in `<project>/.hya/workflows/<name>.hya.md` or `~/.config/hya/workflows/<name>.hya.md` (project files override user and bundle workflows of the same `name`).

Here is a complete workflow that plans a feature, implements code and tests in parallel, loops with an independent reviewer until code builds cleanly, and hands back to the original architect session for sign-off:

```markdown
---
kind: Workflow
name: feature-delivery
description: Plan, implement in parallel, and verify with a loop reviewer.
inputs:
  request: Feature description to implement.
on_failure: collect_all
nodes:
  plan:
    title: Produce implementation plan
    agent: hya-scout
    actor: architect
    directive: Analyze the codebase and write a clear plan for {{input.request}}.

  impl_core:
    title: Implement feature
    agent: hya-task
    directive: Implement the core changes from the upstream plan for {{input.request}}.
    mode: loop
    verify:
      agent: hya-reviewer
      until: Implementation matches the plan and builds cleanly.
      max_iterations: 3

  impl_tests:
    title: Write regression tests
    agent: hya-task
    directive: Add focused tests covering {{input.request}}.

  signoff:
    title: Final architectural sign-off
    agent: hya-scout
    actor: architect
    directive: Check both upstream branches against your original plan.
---
flowchart TD
  plan --> impl_core & impl_tests
  impl_core & impl_tests --> signoff
```

Inspect and run your workflow from the CLI or `/workflow` in the TUI (see [Subagents & Workflows](../guide/subagents-and-workflows.md)):

```sh
hya workflow list
hya workflow info feature-delivery
hya workflow run feature-delivery --input request="Add ETag caching to registry fetches"
```

### Stage DAG, Inputs & Upstream Handoffs

- **Mermaid `flowchart TD` body:** Start the Markdown body with `flowchart TD` and connect `nodes:` keys using `a --> b`, fan-out `a --> b & c`, fan-in `a & b --> c`, and `%%` comments. Cycles, self-edges, subgraphs, and Mermaid node shapes/labels are rejected at compile time so every workflow is a deterministic DAG.
- **Required `inputs:`:** Every key under `inputs:` must be supplied at run time and expands inside `directive:` via `{{input.<name>}}`.
- **Automatic upstream context:** Whenever `a --> b`, stage `b` automatically receives a `<workflow-upstream>` block containing up to 4,000 UTF-8 bytes of output from each direct predecessor in declared edge order.
- **Failure policy (`on_failure`):**
  - `fail_fast` *(default)* — Lets currently running stages finish settling, skips unstarted stages, and marks the run failed.
  - `collect_all` — Lets independent parallel branches finish and skips only stages downstream of a failure.

### Review Loops (`mode: loop`) vs. Persistent Actors (`actor:`)

- **Verified loop stages (`mode: loop`):** Adding `mode: loop` with a `verify:` block (`agent`, `until`, `max_iterations`) pairs the worker stage with a fresh, independent verifier session after every attempt. The worker cannot mark itself finished—only the verifier decides whether `until` is met.
- **Persistent stage actors (`actor: <key>`):** By default, each stage runs in a fresh subagent session. Setting the same `actor:` key on sequential stages (like `actor: architect` on `plan` and `signoff` above) routes both stages to **the same resident subagent session**, preserving everything it read earlier. `actor:` cannot be combined with `mode: loop`, and stages sharing an actor must use the same `agent` and `model` route.

### Per-Stage Model Routing & Failover

Any stage—and any `verify:` block—can override its agent's default model and reasoning effort with an ordered `fallback:` list:

```yaml
nodes:
  implement:
    title: Implement core
    agent: hya-task
    directive: Implement {{input.request}}.
    model:
      id: openai/gpt-5
      reasoning: high
      fallback:
        - id: anthropic/claude-sonnet-4-6
          reasoning: medium
    mode: loop
    verify:
      agent: hya-reviewer
      until: All acceptance criteria pass.
      max_iterations: 3
      model:
        id: anthropic/claude-sonnet-4-6
        reasoning: low
        fallback:
          - id: openai/gpt-5-mini
```

Always pass a clean `provider/model` string in `id:` and set thinking effort in `reasoning:` (`#variant` suffixes are rejected inside workflow `model:` blocks). Pre-stream errors (`UnknownModel`, transport failures, HTTP `429`, HTTP `5xx`) automatically fail over to the next candidate in `fallback:`.

To ship a workflow inside a `.hyabundle`, add `{ id: <name>, path: workflows/<name>.hya.md }` under `assets:` in `bundle.yaml` and declare every agent its stages reference under `agents:` (see [Creating & Publishing Bundles](bundles.md)).

---

## Customizing Goal & Loop Evaluators

With the updated `hya/goal` bundle, the worker reports completion through `goal_complete`. The private reviewer gets the goal and a short report, then inspects the workspace in a child session. Remove old Goal evaluator registrations and CLI overrides when migrating. See [Goal mode](../advanced/automation.md#2-judge-verified-autopilot-hya-goal).

For `hya loop`, you can customize the evaluation in two ways.

1. Pass `--evaluator-model provider/model` on the command line, or set it in `~/.config/hya/bundles/hya/loop.toml`.

   ```toml
   [loop]
   evaluator_model = "anthropic/claude-sonnet-4-6"
   ```

2. Register a [sidecar plugin or bundle](plugins-and-hooks.md) for a hook declared by `hya/loop`. Returning `null` defers to the next hook or built-in evaluator.

   | Hook point | Input payload | Expected reply |
   | --- | --- | --- |
   | `hya/loop:verifier` | `{ target, transcript }` | `{ score, satisfied, evidence_quality, critical_gaps, iteration_summary, reason }` |
   | `hya/loop:planner` | `{ target, history, last, planner_notes }` | `{ directive, continuity_brief, planner_notes, strategy_change, change_note }` |
   | `hya/loop:should_stop` | `{ target, transcript }` | `{ stop: boolean, reason: string }` (`stop: true` ends the loop immediately) |

Need dynamic, runtime-generated agent graphs instead of static `flowchart TD` stages? Check out the optional [`hya-extra/orchestrator`](https://github.com/chrono-foundry/hya-bundles/tree/main/bundles/extra/orchestrator) bundle, which lets an orchestrator write short async JavaScript coordination scripts across cached read-only scout, editor, and shell workers.
