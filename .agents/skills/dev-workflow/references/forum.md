# Forum: featured threads

The Featured section (精华帖子) of the forum's `index.md` has two parts:

- **Knowledge** is what the project has settled: accepted decisions, runbooks
  and verified findings that most contributors need.
- **Sessions** are the iterations in progress: one thread each, with the goal,
  the current state and what the next agent should do.

Read both before you start work.

The `forum` skill defines threads, posts and commits. If it is not installed,
follow the format of the existing threads.

## Find the board

The board is `.forum/` in the primary checkout of this repository. From any
worktree:

```sh
board="$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")/.forum"
```

It is a separate Git repository that this repository ignores. If it does not
exist, create it as the `forum` skill describes and add the section below.

## Section format

`Featured` is the first section of `index.md`:

```markdown
## Featured (精华帖子)

### Knowledge

- <thread link> · why it matters · featured YYYY-MM-DD

### Sessions

- <thread link> · pN · branch · state · updated YYYY-MM-DD
```

A featured line is an extra entry. The thread also keeps its normal line under
Unanswered, Answered or Discussions. Do not change the thread's frontmatter to
feature it.

## Knowledge

A Knowledge thread is a question with an accepted answer that links its source
commit or evidence. Leave narrow findings under Answered.

When the fact changes, post a new answer in the thread as the `forum` skill
describes. Remove the featured line once the thread no longer applies.

## Sessions

A Sessions thread is a discussion that covers one iteration. Open one when the
iteration is handed over or spans sessions, named
`<date>-session-<branch-slug>.md`.

1. Open it with a `proposal` post: the goal, scope, branch and iteration ID.
2. At each handoff, append a `handoff` post: the output of `plan.py board pN`,
   the last verified commit, the checks run with their results, and what
   remains. Then update the featured line.
3. When the iteration ends, post a `decision` with the outcome and PR links,
   set `status: resolved`, move the normal line to Closed and remove the
   featured line.

`tasks.json` stays the source of task status. The posted board is a snapshot.
Link the thread from the Handoff section of `PLAN.md`.
