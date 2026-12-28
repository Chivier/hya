# Headless CLI & Verified Autopilot

Run Hya from a shell script or CI job. Choose a mode based on how you want to decide that the work is complete.

| Mode | Use it for | When it stops |
| --- | --- | --- |
| [`hya exec`](#1-one-shot-scripting--ci-hya-exec-and-hya--p) | One prompt, such as a diff review | The agent finishes and no continuation is pending. |
| [`hya goal`](#2-judge-verified-autopilot-hya-goal) | A change that needs independent review | A reviewer confirms the goal, or the run reaches a stop limit. |
| [`hya loop`](#3-command-verified-autopilot-hya-loop) | A target you can check with a shell command | The check meets its stop condition, fails, or the run reaches its limit. |

**Before running unattended**, check [trust and permissions](#headless-checkout-trust-and-permissions). Fresh local runs can edit files and run commands without confirmation. `--ephemeral` changes session storage only.

## 1. One-shot scripting & CI (`hya exec` and `hya -p`)

Use `hya exec` to send one prompt and print the reply to standard output. Hya can inspect files and run tools allowed by the active policy. Start in the directory you want it to work in.

<div class="docs-tabs" data-label="Prompt input">

<div id="prompt-argument" data-tab="Prompt">

Pass a quoted question directly to Hya.

```sh
hya exec "What ports does docker-compose.yml expose?"
```

Use `-p` as a shortcut for `exec`.

```sh
hya -p "Summarize the public API in crates/hya-api/src/lib.rs"
```

</div>

<div id="prompt-stdin" data-tab="Standard input">

Pass `-` to read a prompt from standard input. This example combines a review request with a Git diff.

```sh
{ printf 'Review this diff for bugs and missing edge cases:\n\n'; git diff HEAD~1; } | hya exec -
```

To use a saved prompt instead, redirect a file.

```sh
hya exec - < prompt.md
```

</div>

</div>

<details class="guide-detail">
<summary>Why a single prompt can produce a second reply</summary>

If the agent would stop before any known tool has run and no earlier continuation notice was sent, Hya sends one notice asking it to start work if needed. This can add one model call and a second answer for a question that needs no tools. The check applies to each invocation, including resumed sessions. The built-in `hya/offline` stub skips this notice.

</details>

### Ephemeral vs persisted runs

Choose a saved session for follow-up work or an in-memory session for independent CI jobs.

<div class="docs-tabs" data-label="Session storage">

<div id="saved-session" data-tab="Saved session">

Hya saves sessions in `~/.local/state/hya/sessions.db` by default. Use `--db` to keep a separate history for a script. This example continues the latest session for the working directory in that database.

```sh
hya --db ./ci-review.db exec "List failing tests in packages/hya-tui"
hya --db ./ci-review.db exec -c "Fix the first failure and re-run the test"
```

Use `hya exec -s <SESSION_ID> "<prompt>"` to continue a specific session instead of the latest one.

</div>

<div id="ephemeral-session" data-tab="Ephemeral">

Use `--ephemeral` to keep session history in memory and avoid sharing a SQLite write lock across parallel jobs.

```sh
hya exec --ephemeral - < prompt.md
```

This run cannot resume with `-c` or `-s`. Files the agent creates or changes in the workspace remain on disk.

</div>

</div>

### Set a time budget

Use `--time-budget <SECS>` to limit wall-clock time. Hya sends wrap-up notices as the deadline approaches and limits individual shell commands. This example allows five minutes.

```sh
hya exec --ephemeral --time-budget 300 "Run the test suite and report any flaky tests"
```

<details class="guide-detail">
<summary>How Hya checks requested output files</summary>

With a time budget, Hya tracks absolute paths mentioned in the prompt that do not exist at startup. For example, if you ask it to save a file as `/app/model.xml`, it checks for that path before finishing.

If files are missing, Hya lists them and asks the model to create the requested outputs. The model can explain that a path was only an example. The run then ends after at most two more turns.

Relative paths and single-component paths such as `/health` are excluded. Without `--time-budget`, Hya skips this check.

</details>

<details class="guide-detail">
<summary>How the deadline limits individual shell commands</summary>

The built-in `bash` tool kills a command's process group when its effective timeout expires
and returns the output captured so far. In a budgeted run, an omitted `timeout` is limited
to one fifth of the total budget, and an explicit `timeout` is limited to two fifths. The
time remaining in the run can shorten either limit further. See
[Tools & Bundles](../reference/tools-and-bundles.md#core-hya-bare-tools--repl-mode)
for the tool's default and argument range.

</details>

<details class="guide-detail">
<summary>When background jobs and subagents keep a run open</summary>

A `bash` call with `background: true` starts a
[background job](../reference/tools-and-bundles.md#background-jobs) instead. When the lead
would end the run while one of its finite background jobs is still running, `hya exec`
waits for its notices and continues with another turn. Without a budget it waits for all
finite jobs to finish. With `--time-budget` it waits until the final window begins, then
stops any remaining finite jobs at exit. Use `background: true, service: true` to start a
service that survives headless exit. It runs in its own process session, and `hya exec`
exits without waiting for it.

When a running server owns `--db`, `hya exec` routes the turn to it, and the server keeps
the turn open the same way: until the finite background jobs and subagents the turn
started have finished and the wake-up turns that report them have run. `hya exec` prints
those turns' output too, so the last reply it prints is the final one. A server started by
an older Hya does not support this; `hya exec` then ends with the model's first reply.
Run `hya server restart` to upgrade it.

</details>

### Streaming JSONL events (`--json`)

Add `--json` to stream one committed event per line on standard output. Save the stream as `events.jsonl` to inspect failures later. The filters below use `jq`.

<div class="docs-tabs" data-label="JSONL event output">

<div id="json-stream" data-tab="Live stream">

Print the sequence number and event as each record arrives.

```sh
hya exec --ephemeral --json "Audit Cargo.toml dependencies" | jq -c '{seq, event}'
```

</div>

<div id="json-file" data-tab="Save to file">

Redirect standard output to a file. Use a new filename to keep an earlier capture.

```sh
hya exec --ephemeral --json "Audit Cargo.toml dependencies" > events.jsonl
```

</div>

<div id="json-subagents" data-tab="Subagents">

For an in-process run, add `--include-subagents` to include child and grandchild events in the same stream.

```sh
hya exec --ephemeral --json --include-subagents "Investigate test failures across crates"
```

</div>

</div>

<details class="guide-detail">
<summary>Retry notices and thinking effort changes</summary>

If a model request fails with a transient error, such as a refused connection,
`hya exec` prints `hya: Model request failed; retrying in 10s (attempt 2 of 8): <error>`
to stderr before each retry. With `--json`, the same retry appears as a
`hya/engine` `round_retry` extension event in the stream. A provider error that
cannot succeed on retry ends the run with a nonzero status and the provider's
message.

If the model does not support the requested thinking effort, `hya exec` prints
`hya: Thinking effort "max" is not supported by openai/gpt-5; downgraded to "high"`
to stderr and goes on with the lower level. With `--json`, it appears as a
`hya/engine` `effort_fallback` extension event.

</details>

### Inspect tool failures

Match events by `call` because parallel tools can finish out of order. A later call can correct an earlier failure.

| Event | What to check |
| --- | --- |
| `tool_error` | Read the [structured diagnostic](../reference/cli.md#tool-failures) for the tool name, error code, message, and suggested fix. |
| `tool_result` | Check `event.output.exit_code` when a command starts but exits unsuccessfully. |

If a call was interrupted, inspect the workspace for partial changes before repeating it.

<details class="guide-detail">
<summary>Extract tool errors from events.jsonl with jq</summary>

Use the [saved event stream](#json-file) as input. The filter skips fields missing from older records.

```sh
jq -c '
  select(.event.type == "tool_error")
  | .event
  | .value.error as $e
  | {call, tool: $e.tool, type: $e.type, code: ($e.code // .value.code),
     message: ($e.message // .message_text), hint: $e.hint}
  | with_entries(select(.value != null))
' events.jsonl
```

</details>

### Headless checkout trust and permissions

Fresh local runs of `hya exec`, `hya -p`, `hya goal`, and `hya loop` start in **`bypass`** when no permission mode, `allow` rule, or `ask` rule applies. Explicit denies still apply to this fallback. Run untrusted jobs in an isolated environment.

**Checkout trust defaults to `limited`.** Use `--trust all` or `hya trust set all .` only when you intend to load repository configuration, skills, and extensions.

<details class="guide-detail">
<summary>How explicit policies and resumed sessions affect approval</summary>

- An explicit `default_mode` from your global policy, active preset or Project applies even when its value is `"default"`. An `allow` or `ask` rule without a mode keeps the usual approval policy. Unattended runs decline actions that need a prompt.
- The automatic fallback always respects `deny` rules. An explicit `--yolo` still selects `bypass` and honors the configured `bypass_ignores_deny` setting.
- The fallback applies inside the new local process only. Resuming a session or routing a turn through a running server keeps the existing policy. A new server session can use an explicit `--yolo`.

</details>

<details class="guide-detail">
<summary>Example CI policy for a test job</summary>

Set `default_mode` to `"dont_ask"` in the runner's `permissions.toml` to decline actions that would prompt. This example allows matching Cargo test commands.

```toml
schema_version = 1
default_mode = "dont_ask"
allow = ["Bash(cargo test *)"]
```

Use a command that matches the policy.

```sh
hya exec --ephemeral "Run cargo test --workspace and summarize any failures"
```

</details>

See [Projects & Permissions](../guide/projects-and-permissions.md) for rule syntax and trust tiers.

## 2. Judge-verified autopilot (`hya goal`)

Use `hya goal` when success depends on several criteria that need independent review. Only an affirmative review completes the goal. The default limit is **six iterations**. Reaching the limit does not mean the goal passed.

<div class="docs-tabs" data-label="Start a goal">

<div id="goal-terminal" data-tab="Terminal">

Describe the change and the check you expect to pass. Use `--max-iterations` to bound the number of rounds.

```sh
hya goal "Add unit tests for src/billing.rs and ensure cargo test passes" \
  --max-iterations 6
```

</div>

<div id="goal-tui" data-tab="In Hya">

Start a goal in the open session. Each session supports one goal at a time.

```text
/goal Add unit tests for src/billing.rs and ensure cargo test passes
```

| Command | Action |
| --- | --- |
| `/goal` or `/goal status` | Check progress or the final outcome. |
| `/goal stop` | Stop the active goal. |

</div>

</div>

<details class="guide-detail">
<summary>How the worker and independent reviewer decide completion</summary>

The official `hya/goal` bundle gives the worker a `goal_complete` tool. When the worker believes it has met the goal, it submits a summary of up to 2,048 characters. The private `hya-goal-verifier` agent receives the goal and that report in a new session. It can read the actual files and run checks under the host's permissions. It has no direct file editing tools, and its instructions limit shell use to inspection and verification.

The tool confirms receipt and asks the worker to end its turn. If the worker submits several reports in one turn, the reviewer receives only the last one. Review starts after the turn ends, so it covers any changes the worker made after submitting the report.

A worker that ends a round without reporting gets a reminder. A rejection, failed review, or missing verdict leaves the goal open. The reviewer checks the workspace independently of the worker's transcript. Repeated activity, cancellation, the time limit, or the iteration cap can also end a run.

</details>

### Structuring complex goals

For larger changes, specify the objective, success criteria, verification command, and boundaries. This gives the reviewer concrete evidence to check.

<details class="guide-detail">
<summary>Example goal for a TypeScript migration</summary>

```sh
hya goal "$(cat <<'EOF'
## Objective
Migrate src/config.js to strict TypeScript.

## Success criteria
- src/config.ts compiles with strict types and src/config.js is removed.
- All existing callers import from src/config.ts.

## Verification
Run `npm run typecheck && npm test` and confirm zero errors.

## Boundaries
Do not rename exported functions or alter runtime config keys.
EOF
)" --max-iterations 6
```

</details>

## 3. Command-verified autopilot (`hya loop`)

Use `hya loop` when a shell command can decide whether the target is met. Choose one check and test it in the working directory before starting. A matching stop code ends the loop immediately.

| Check | Exit `0` | Exit `1` |
| --- | --- | --- |
| `--until` | Stop | Continue |
| `--while` | Continue | Stop |

**Any other exit code or a timeout aborts the run.** For example, a missing executable can return `127`. Check how your test runner signals a failed test before using it as a loop condition.

<div class="docs-tabs" data-label="Loop condition">

<div id="loop-until" data-tab="--until">

Stop when `REPORT.md` exists and is nonempty. This check verifies the file's presence and size. Use [goal mode](#2-judge-verified-autopilot-hya-goal) if the contents also need review.

```sh
hya loop \
  --target "Write a summary of the public API to REPORT.md" \
  --until "test -s REPORT.md" \
  --max-iterations 8
```

</div>

<div id="loop-while" data-tab="--while">

Continue while an existing `README.md` contains the literal placeholder `TODO: installation`. The check stops matching once the placeholder is gone.

```sh
hya loop \
  --target "Replace the installation placeholder in README.md with setup steps" \
  --while "grep -Fq 'TODO: installation' README.md" \
  --max-iterations 8
```

</div>

<div id="loop-tui" data-tab="In Hya">

Use `/loop` in the open session. Put `--budget` before `--until` or `--while` because the rest of the line becomes the shell command.

```text
/loop Write a public API summary to REPORT.md --budget 8 --until test -s REPORT.md
```

Use `/loop status` to check progress or `/loop stop` to end the run.

</div>

</div>

Set `--max-iterations` or its alias `--budget` to limit the run. The default is **10 rounds**, with values clamped to 1–100.

<details class="guide-detail">
<summary>What runs in each round</summary>

Each worker starts in a fresh session with the target and the planner's next step. When a round needs further evaluation, `hya-loop-verifier` inspects the workspace in a separate child session. It has no direct file editing tools and is instructed to use the shell only for inspection and verification.

With a shell check, its exit code decides whether the condition is satisfied. Without a shell check, the verifier evaluates the target.

</details>

## 4. Lean & isolated execution (`--bare` and `--pure`)

Choose which extensions and instructions to load for a benchmark or CI job. These flags apply to `hya exec`, `hya -p`, `hya server`, and interactive `hya`. They do not restrict operating system access.

<div class="docs-tabs" data-label="Runtime configuration">

<div id="runtime-bare" data-tab="--bare">

Use the minimal `hya-bare` agent without the usual bundles or TUI extensions. Repository instructions, disk skills, configured plugins, MCP servers, and optional REPL Mode remain available.

```sh
hya exec --bare --ephemeral "Fix the failing assertion in tests/math.test.ts"
```

</div>

<div id="runtime-pure" data-tab="--pure">

Skip `AGENTS.md`, disk skills, MCP servers, user and project bundles, plugins, and REPL Mode. Keep the built-in or selected runtime and your explicit prompt and model settings.

```sh
hya exec --pure --ephemeral "Summarize the public API in src/search.rs"
```

</div>

<div id="runtime-both" data-tab="Both flags">

Combine both flags for the minimal agent without external instructions or extensions. Use `--ephemeral` to keep session history in memory.

```sh
hya exec --bare --pure --ephemeral "Implement binary search in src/search.rs"
```

</div>

</div>

**If another server owns the database**, run `hya exec` with `--ephemeral` or a separate `--db` path. A running daemon cannot accept a routed turn that changes `--bare`, `--bundles`, `--pure`, `--trust`, or `--time-budget`.

<details class="guide-detail">
<summary>Core tools and missing autopilot commands</summary>

The eight core tools are `read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, and `skill`.

The default profile includes `hya/goal` and `hya/loop`. Running with `--bare` removes these commands along with `hya/workflow` and `hya/multi-agent`. To select the loop bundle explicitly, use the following example.

```sh
hya --bundles loop loop --target "Write an API summary to REPORT.md" --until "test -s REPORT.md"
```

</details>

See the [CLI Reference](../reference/cli.md) for the full flag capability matrix across subcommands, and [Profiles, Bundles & REPL Mode](profiles-and-bundles.md) for selective `--bundles` composition.
