---
name: dev-workflow
description: Hya's development workflow. Plan an iteration in .plan/, split it into verifiable tasks, record evidence, and publish handoffs and lasting knowledge to the Featured section of the .forum board. Use before starting, resuming or handing off development work in this repository, and when creating or updating PLAN.md or tasks.json.
---

# Hya development workflow

An iteration is one branch, or one stack of dependent PRs, with a verifiable
result. Its working state stays in local directories that Git ignores. What
other agents and later sessions need goes to the forum.

A change that fits in one commit needs no iteration. Make it, run the checks
in the repository's `AGENTS.md` and finish. Create an iteration when work has
several tasks, will outlive the session, or involves more than one agent.

## Where things go

| Path | Contents |
| --- | --- |
| `.plan/pN/PLAN.md` | Goal, scope, branch, design decisions and acceptance |
| `.plan/pN/tasks.json` | Independently verifiable tasks and their dependencies |
| `.dev/` | Drafts, experiments and debugging notes |
| `.lint/checks.md` | Checks beyond unit tests: how to run each one and what it showed. Start each entry with its iteration ID. |
| `.lint/corrections.md` | What went wrong, how to correct it, and how the correction was verified. Start each entry with its iteration ID. |
| `.forum/` | Featured threads: Knowledge is what the project has settled, Sessions are the iterations in progress. See [references/forum.md](references/forum.md). |

- Never stage `.plan/`, `.dev/`, `.lint/` or `.forum/`, including with
  `git add -f`.
- Product code, tests, shared checks and documentation go in their regular
  tracked directories.
- All linked worktrees share these directories in the primary worktree. Paths
  that `plan.py` prints point there.

## Run an iteration

1. **Look first.** Read the Featured section of the forum and search it for
   the subject. To resume, read the iteration's `PLAN.md`, its tasks and the
   relevant corrections.
2. **Create.** Run `new` with the goal. Fill in `PLAN.md`, including the
   branch and worktree. Write the tasks.
3. **Work.** Run `next pN`. Set the task to `doing` before you start, so
   that other agents pick a different one.
4. **Verify.** Run the task's `verify` step. Set `done` and record what you
   ran and observed in `evidence`. Failed or skipped checks go there too.
5. **Hand off.** When you stop before the iteration is finished, or finish
   it, update its forum thread. Move lasting findings from `.lint/` and
   `PLAN.md` to the forum. Reuse the evidence in the PR's Verification
   section.

## Commands

Run from any worktree of this repository, with Python 3.9 or later:

```sh
python3 .agents/skills/dev-workflow/scripts/plan.py new 'Iteration goal'
python3 .agents/skills/dev-workflow/scripts/plan.py next p1
python3 .agents/skills/dev-workflow/scripts/plan.py board p1
```

- `new` allocates the next number and fills `PLAN.md` from the
  [template](templates/PLAN.md). Keep earlier iterations.
- `next` prints the first `todo` task whose dependencies are done.
- `board` prints the tasks in four columns.

Name the iteration every time. Several can be active in different worktrees.

## Tasks

`tasks.json` is a list:

```json
[
  {
    "id": 1,
    "title": "Reject an empty profile name",
    "status": "todo",
    "depends_on": [],
    "verify": "cargo test -p hya-backend --test it profile passes with a new empty-name case"
  }
]
```

- IDs are positive integers, unique within the iteration. Keep them stable and
  refer to tasks as `p1.1`.
- `depends_on` lists IDs from the same iteration. Start a task once they are
  `done`.
- `status` is `todo`, `doing`, `blocked` or `done`. A `blocked` task needs
  `blocked_reason`. A `done` task needs `evidence`.
- The script checks that evidence exists. Whether it proves the task is your
  responsibility.

Adapted from [agent-project-template](https://github.com/Chivier/agent-project-template)
at `515f533`.
