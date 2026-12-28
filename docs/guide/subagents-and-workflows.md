# Subagents & Workflows

Delegate independent tasks to subagents during a conversation, or use a script to run several stages in order.

| What you want to do | Where to start |
| --- | --- |
| Investigate two parts of a codebase at once | [Ask for parallel scouts](#delegating-to-subagents). |
| Check progress or send a follow-up | Open [`/subagents`](#inspecting-and-steering-helpers-subagents). |
| Plan, implement, and review a change | [Use a script](#multi-stage-work-with-scripts). |
| Repeat the same stages later | [Save the script in a slash command](../developers/authoring-skills-and-workflows.md#multi-stage-agent-scripts). |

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

## Multi-stage work with scripts

For work with several stages, let Hya write a script that starts the subagents. A script can run agents in parallel, branch on their results, and repeat a stage until a reviewer accepts it. It runs in [REPL Mode](../reference/tools-and-bundles.md#repl-mode-scripts), which is on by default.

Describe the stages in chat. The agents can edit files, so check the working directory first.

```text title="Example" wrap
Use a script for this. Have a scout plan the fix for the disabled reset button,
a task agent implement it, and a reviewer check the diff.
Repeat the fix with the reviewer's findings until it accepts, at most three times.
```

To repeat the same stages later, save the script in a [slash command](../developers/authoring-skills-and-workflows.md#multi-stage-agent-scripts).

<details class="guide-detail">
<summary>Moving from *.hya.md workflows</summary>

Hya no longer includes the `hya/workflow` bundle. The `workflow` tool, `hya workflow`, `/workflow`, and the `plan-impl-review` workflow are gone, and Hya ignores `*.hya.md` files in `.hya/workflows/` and `~/.config/hya/workflows/`. An installed copy no longer loads after you update Hya, and `hya update` names it. To delete it, run `hya bundle remove hya/workflow`.

| In the workflow file | In a script |
| --- | --- |
| A node with `agent` and `directive` | `await agents.run({agent, prompt})` |
| `inputs` | The `args` of the call |
| `a --> b` | Put `a`'s `report` in the prompt of `b` |
| `a & b --> c` | `await Promise.all([...])` before `c` |
| `mode: loop` with `verify` | A loop that runs a reviewer and checks its `result` |
| `model` on a node | `model` and `effort` in `agents.run` |

A script does not resume after Hya restarts. Neither persistent actors (`actor`) nor ordered fallback models (`fallback`) have a script option.

</details>
