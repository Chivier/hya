# Subagents & Workflows

Delegate independent tasks to subagents during a conversation, or use a workflow to repeat the same stages across projects.

| What you want to do | Where to start |
| --- | --- |
| Investigate two parts of a codebase at once | [Ask for parallel scouts](#delegating-to-subagents). |
| Check progress or send a follow-up | Open [`/subagents`](#inspecting-and-steering-helpers-subagents). |
| Plan, implement, and review a change | [Run the built-in workflow](#running-workflows-in-hya-or-from-the-terminal). |
| Define your own stages and inputs | [Create a workflow file](#custom-workflow). |

## Built-in agent roles

Open `/agent` to inspect the available roles. Use `hya-main` for everyday work or enter `/agent hya-plan` to explore a change before editing.

| Agent ID | Where it runs | What it can do |
| --- | --- | --- |
| `hya-main` | Main chat | Read and edit files, run commands, and delegate tasks. This is the default. |
| `hya-plan` | Main chat | Read code and draft a plan without editing files or running shell commands. |
| `hya-scout` | Subagent | Search and read files, then report findings. |
| `hya-task` | Subagent | Implement changes, run tests, and delegate one more level of work. |
| `hya-reviewer` | Subagent | Inspect diffs and run checks. File edits are blocked. |

<details class="guide-detail">
<summary>Choose a model and thinking effort for each role</summary>

In `/agent`, highlight a role and press `m` to pin its default model or `t` to set its thinking effort. For example, you can assign a faster model to `hya-scout` and keep a stronger reasoning model for `hya-reviewer`.

</details>

## Delegating to subagents

Describe the work in chat. Give each helper a clear question or set of files, then specify what you want back.

<div class="docs-tabs" data-label="Delegation examples">

<div id="parallel-scouts" data-tab="Investigate">

Use two scouts when the questions can be answered independently. Try this prompt in a project with a password reset flow.

```text title="Example" wrap
Ask two scouts to investigate the password reset form in parallel.
One should trace when the submit button becomes disabled.
The other should find how the form handles a failed request.
Summarize both findings with file paths. Leave the code unchanged.
```

</div>

<div id="implement-and-review" data-tab="Implement and review">

When one task depends on another, ask the next helper to wait for the result. This prompt authorizes edits.

```text title="Example" wrap
Have a task agent fix the disabled reset button after a failed request.
Add a regression test and run it.
Once the patch is ready, ask a reviewer to check the diff for edge cases.
Report the test result and any remaining concerns.
```

</div>

</div>

<details class="guide-detail">
<summary>How helpers share results and resume work</summary>

Each helper gets a separate context window and returns a summary to the agent that started it. Search output and build logs stay in the helper's session. Delegation supports two levels below the main chat, from child to grandchild.

After reporting back, a helper sleeps without consuming model tokens. A follow-up can wake the same helper and reuse its saved handoff. See [Concurrency, Limits & Diagnostics](../advanced/tuning.md) for pool and team limits.

</details>

### Inspecting and steering helpers (`/subagents`)

Open `/subagents` to check active helpers. You can also open a `task` card in the conversation to inspect a helper's read-only session. Press `Esc` there to return to the parent session.

<div class="docs-tabs" data-label="Manage subagents">

<div id="subagent-pane" data-tab="Live pane">

With the subagent list focused, use these keys to inspect progress.

| Key | Action |
| --- | --- |
| `↑` / `↓` or `k` / `j` | Move between helpers. |
| `Enter` | Open the selected helper's transcript. |
| `a` | Show or hide archived helpers. |
| `r` | Refresh the list. |
| `Esc` | Release pane focus. |

</div>

<div id="subagent-commands" data-tab="Slash commands">

Enter these commands in Hya. Replace `<session>` with the helper's session ID.

| Command | Action |
| --- | --- |
| `/subagents list` | List helpers and their status. |
| `/subagents view <session>` | Open the helper's transcript. |
| `/subagents archived show` | Include archived helpers. |
| `/subagents close` | Close the subagent panes. |

To follow up with an active or sleeping helper, send a specific instruction.

```text
/subagents steer <session> Check the timeout path too.
```

</div>

</div>

## Repeatable multi-stage Workflows (`*.hya.md`)

Use a workflow when you want Hya to follow the same sequence each time. A workflow defines the inputs, the agent for each stage, and how results pass between stages.

<div class="docs-tabs" data-label="Workflow source">

<div id="builtin-workflow" data-tab="Built-in">

Start with `plan-impl-review`. It accepts a `request` and takes the change through planning, implementation, and review. You can run it without creating a file.

</div>

<div id="custom-workflow" data-tab="Custom">

Save a `*.hya.md` file in one of these locations. Project workflows take precedence over personal and bundled workflows with the same name.

| Scope | Location |
| --- | --- |
| Project | `.hya/workflows/` with [checkout trust](projects-and-permissions.md#checkout-trust-on-new-folders) set to `all` |
| Personal | `~/.config/hya/workflows/` |

<details class="guide-detail">
<summary>Complete example for ship-fix.hya.md</summary>

Save this file as `ship-fix.hya.md`. It accepts a `bug` description and passes the scout's findings to the implementer, then sends the result to a reviewer.

```markdown
---
kind: Workflow
name: ship-fix
description: Investigate a bug, implement a tested fix, and review the diff.
inputs:
  bug: Short description of the bug to fix.
nodes:
  plan:
    title: Investigate & plan
    agent: hya-scout
    directive: Investigate {{input.bug}} and write a concrete fix plan.
  implement:
    title: Implement & test
    agent: hya-task
    directive: Apply the upstream fix plan and run the relevant test suite.
  review:
    title: Review patch
    agent: hya-reviewer
    directive: Review the diff against {{input.bug}} and flag any edge cases.
---
flowchart TD
  plan --> implement
  implement --> review
```

</details>

After saving, check that `/workflow list` includes `ship-fix`. This workflow takes `bug` as its input.

```text
/workflow run ship-fix bug="Reset button stays disabled after an error"
```

</div>

</div>

<details class="guide-detail">
<summary>Run stages in sequence or in parallel</summary>

| Connection | Behavior |
| --- | --- |
| `plan --> implement` | The implementation stage receives the plan. |
| `plan --> backend & frontend` | Both workers start after planning finishes. |
| `backend & frontend --> review` | Review waits for both workers and receives both results. |

Define each stage under `nodes` before referring to it in the flowchart. For verification loops, conditional execution, and per-stage model settings, see [Authoring Skills, Commands & Workflows](../developers/authoring-skills-and-workflows.md).

</details>

### Running Workflows in Hya or from the terminal

These examples run the built-in `plan-impl-review` workflow. **The implementation stage can edit files.** Check the working directory and adjust the request before starting.

<div class="docs-tabs" data-label="Run a workflow">

<div id="workflow-tui" data-tab="In Hya">

Enter `/workflow` or its alias `/workflows` to browse workflows. To select and run one, enter each line separately in chat.

```text
/workflow list
/workflow select plan-impl-review
/workflow run request="Fix the reset button after a failed request"
/workflow state
```

Use `/workflow state` to check progress in the current session.

</div>

<div id="workflow-cli" data-tab="Terminal">

List available workflows and check the expected inputs before running one.

```sh
hya workflow list
hya workflow info plan-impl-review
```

Pass the request with `--input`. Quote values that contain spaces.

```sh
hya workflow run plan-impl-review --input request="Fix the reset button after a failed request"
```

For machine-readable output in CI, append `--json` to the run command.

</div>

</div>

<details class="guide-detail">
<summary>Optional example bundle for parallel review and verification</summary>

To explore a larger workflow, install the `hya/argus-example` bundle from your terminal.

```sh
hya bundle install hya/argus-example -y
```

</details>
