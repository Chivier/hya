# Authoring Skills, Commands & Workflows

Write a [skill](#writing-skills-skillmd) for a procedure Hya can load on demand, a [slash command](#custom-slash-commands-hyacommandsnamemd) for a reusable prompt, or a [workflow](#multi-stage-workflows-hyamd) for work that passes between agents.

The examples use a [trusted project](../guide/projects-and-permissions.md#checkout-trust-on-new-folders). For personal use, save files under `~/.config/hya/` instead of the project’s `.hya/` directory. [Inspect a workflow from the CLI](#author-cli) or [compare evaluators](#customizing-goal--loop-evaluators).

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

## Multi-Stage Workflows (`*.hya.md`)

Save `feature-delivery.hya.md` in `.hya/workflows/` or `~/.config/hya/workflows/`. A project workflow takes precedence over user and bundle workflows with the same name.

The planner passes its output to two parallel stages. A reviewer checks the implementation for up to three attempts. The original planner then checks both branches.

```text
flowchart TD
  plan --> impl_core & impl_tests
  impl_core & impl_tests --> signoff
```

<details class="guide-detail">
<summary>Complete feature-delivery.hya.md file</summary>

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

</details>

Check that `feature-delivery` appears in the workflow list before running it. **The implementation and test stages can edit files.** Adjust the request for your repository.

<div class="docs-tabs" data-label="Inspect and run feature-delivery">

<div id="author-cli" data-tab="Terminal">

```sh
hya workflow list
hya workflow info feature-delivery
```

After checking the stage definitions, start the workflow.

```sh
hya workflow run feature-delivery --input request="Add ETag caching to registry fetches"
```

</div>

<div id="author-tui" data-tab="In Hya">

Enter each line separately in chat.

```text
/workflow list
/workflow info feature-delivery
```

Run the workflow and check progress with `/workflow state`.

```text
/workflow run feature-delivery request="Add ETag caching to registry fetches"
```

</div>

</div>

See [Subagents & Workflows](../guide/subagents-and-workflows.md) for session management and progress checks.

### Stage DAG, Inputs & Upstream Handoffs

<div class="docs-tabs" data-label="Workflow execution rules">

<div id="author-graph" data-tab="Graph">

Start the body with `flowchart TD`. Each stage ID must match a key in `nodes`.

| Connection | Meaning |
| --- | --- |
| `a --> b` | Run `b` after `a`. |
| `a --> b & c` | Start two branches after `a`. |
| `a & b --> c` | Wait for both predecessors before `c`. |

<details class="guide-detail">
<summary>Graph syntax and compilation errors</summary>

Use `%%` for comments. The compiler rejects cycles, self-edges, subgraphs and Mermaid node shapes or labels. Keep display text in each node’s `title`.

</details>

</div>

<div id="author-inputs" data-tab="Inputs">

Supply every key declared under `inputs` when starting the run. In a directive, `{{input.request}}` expands to the value of `request`.

**Automatic upstream context:** Whenever `a --> b`, stage `b` automatically receives a `<workflow-upstream>` block containing up to 4,000 UTF-8 bytes of output from each direct predecessor in declared edge order.

</div>

<div id="author-failure" data-tab="Failure">

Choose `on_failure` based on whether independent branches should keep running.

- `fail_fast` *(default)* — Lets currently running stages finish settling, skips unstarted stages, and marks the run failed.
- `collect_all` — Lets independent parallel branches finish and skips only stages downstream of a failure.

</div>

</div>

### Review Loops (`mode: loop`) vs. Persistent Actors (`actor:`)

Use a review loop for independent verification or a persistent actor to reuse an earlier session. A stage cannot combine both.

<div class="docs-tabs" data-label="Stage session behavior">

<div id="author-loop" data-tab="Review loop">

Each attempt gets a fresh verifier session. Only the verifier decides whether the worker met `until`. In the example, the `impl_core` stage uses this block.

```yaml
mode: loop
verify:
  agent: hya-reviewer
  until: Implementation matches the plan and builds cleanly.
  max_iterations: 3
```

</div>

<div id="author-actor" data-tab="Persistent actor">

Stages normally start in fresh sessions. Give sequential stages the same `actor` key to preserve earlier context. They must use the same agent and model route.

In `feature-delivery`, `plan` and `signoff` both use `actor: architect` with `agent: hya-scout`. The scout compares the implementation and tests against its original plan.

</div>

</div>

### Per-Stage Model Routing & Failover

Set `model` on a worker stage or its `verify` block to override the agent’s default. Use a plain `provider/model` ID and put effort in `reasoning`. Workflow model blocks reject `#variant` suffixes.

<details class="guide-detail">
<summary>Worker and verifier routes with ordered fallback models</summary>

This YAML fragment illustrates two routes. Replace the example IDs with [configured models](../getting-started/connect-a-model.md). Before streaming starts, `UnknownModel`, transport errors, HTTP `429` and `5xx` responses can trigger the next candidate in `fallback`.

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

</details>

<details class="guide-detail">
<summary>Ship a workflow in a bundle</summary>

To ship a workflow inside a `.hyabundle`, add `{ id: <name>, path: workflows/<name>.hya.md }` under `assets:` in `bundle.yaml` and declare every agent its stages reference under `agents:` (see [Creating & Publishing Bundles](bundles.md)).

</details>

<details class="guide-detail">
<summary>Generate agent tasks at runtime</summary>

Need dynamic, runtime-generated agent graphs instead of static `flowchart TD` stages? Check out the optional [`hya-extra/orchestrator`](https://github.com/chrono-foundry/hya/tree/main/bundle/extra/orchestrator) bundle, which lets an orchestrator write short async JavaScript coordination scripts across cached read-only scout, editor, and shell workers.

</details>

## Customizing Goal & Loop Evaluators

A workflow verifier checks one stage. For a standalone run, choose the corresponding evaluation mechanism below.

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
