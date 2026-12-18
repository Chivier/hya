# Headless CLI & Verified Autopilot

When you want to run Hya from shell scripts, Makefiles, cron jobs, or CI pipelines without opening an interactive terminal UI, choose one of three non-interactive modes based on how completion should be verified:

| Mode | Command | When it stops |
| --- | --- | --- |
| **One-shot run** | `hya exec "<prompt>"` or `hya -p "<prompt>"` | After the agent finishes and no continuation is needed |
| **Goal mode** | `hya goal "<goal>"` | When an independent **judge** confirms the goal is met (or `--max-iterations` runs out) |
| **Loop mode** | `hya loop --target "<target>" --until "<cmd>"` | When your **shell command exits `0`** and the verifier agrees (or `--max-iterations` runs out) |

---

## 1. One-shot scripting & CI (`hya exec` and `hya -p`)

`hya exec` (and its root shortcut `hya -p`) lets the agent inspect files and run allowed tools in response to one prompt. It prints responses to `stdout` and exits with a standard status code.

If the agent would stop before any known tool has run and no earlier continuation notice was sent, Hya sends one notice asking it to start work if needed. This can add one model call and a second answer for a question that needs no tools. The check applies to each invocation, including resumed sessions. The built-in `hya/offline` stub skips this notice.

```sh
# Ask a question and print the answer
hya exec "What ports does docker-compose.yml expose?"

# Equivalent root shortcut
hya -p "Summarize the public API in crates/hya-api/src/lib.rs"

# Read the prompt from stdin by passing `-`
{ printf 'Review this diff for bugs and missing edge cases:\n\n'; git diff HEAD~1; } | hya exec -
```

### Ephemeral vs persisted runs

By default, `hya exec` records the session in `~/.local/state/hya/sessions.db` (or `--db <PATH>`), allowing follow-up turns with `hya exec -c "..."` (most recent session for the directory) or `hya exec -s <SESSION_ID> "..."`.

In CI jobs or parallel shell pipelines where runs should never share state or wait on a SQLite write lock, pass `--ephemeral` to run entirely in memory:

```sh
# Multi-step scripted conversation on a dedicated database
hya --db ./ci-review.db exec "List failing tests in packages/hya-tui"
hya --db ./ci-review.db exec -c "Fix the first failure and re-run the test"

# Isolated in-memory run with zero disk state
hya exec --ephemeral - < prompt.md
```

If a model request fails with a transient error, such as a refused connection,
`hya exec` prints `hya: Model request failed; retrying in 10s (attempt 2 of 8): <error>`
to stderr before each retry. With `--json`, the same retry appears as a
`hya/engine` `round_retry` extension event in the stream. A provider error that
cannot succeed on retry ends the run with a nonzero status and the provider's
message.

You can also bound total wall-clock execution time with `--time-budget <SECS>`, which injects wrap-up notices before the deadline and caps individual `bash` calls so a hung command cannot stall a CI runner:

```sh
hya exec --ephemeral --time-budget 300 "Run the test suite and report any flaky tests"
```

`--time-budget` also turns on the deliverable gate. At the start of the run, hya records every absolute path in the prompt that does not exist yet, such as `/app/model.xml` in "save the tuned model as `/app/model.xml`". While any of those paths is still missing, the run does not end when the model finishes its turn: hya lists the missing paths and asks the model to create the ones the request asks for. If a listed path is not a deliverable (for example, an example path in the prompt), the model can say so in its final message, and the run ends after at most two more turns. Relative paths and one-segment paths such as `/health` (usually URL routes) are not tracked. Without `--time-budget`, the gate is off.

The built-in `bash` tool kills a command's process group when its effective timeout expires
and returns the output captured so far. In a budgeted run, an omitted `timeout` is limited
to one fifth of the total budget, and an explicit `timeout` is limited to two fifths. The
time remaining in the run can shorten either limit further. See
[Tools & Bundles](../reference/tools-and-bundles.md#core-hya-bare-tools--code-mode)
for the tool's default and argument range.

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
an older hya does not support this; `hya exec` then ends with the model's first reply.
Run `hya server restart` to upgrade it.

### Streaming JSONL events (`--json`)

Pass `--json` to `hya exec` to stream committed event envelopes as newline-delimited JSON (JSONL) on `stdout` instead of plain transcript text. In-process runs can add `--include-subagents` to include events from child and grandchild sessions in the same stream:

```sh
# Stream every committed event envelope as JSONL
hya exec --ephemeral --json "Audit Cargo.toml dependencies" | jq -c '{seq, event}'

# Include child subagent events during an in-process run
hya exec --ephemeral --json --include-subagents "Investigate test failures across crates"
```

### Inspect tool failures

Read the [structured diagnostic](../reference/cli.md#tool-failures) from each
`tool_error` event. For example, this filter prints the call ID, tool name,
category, code and message, with a hint when available.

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

Capture `events.jsonl` by redirecting the output of `hya exec --json`.
The filter skips fields missing from older records.
Match results to requests by `call` because parallel tools can finish out
of order. A single failed call can be followed by a successful correction.
If a command starts and exits with a nonzero status, check
`event.output.exit_code` on its `tool_result` event. When a call is interrupted,
check for partial changes before repeating it.

### Headless checkout trust and permissions

Fresh local runs of `hya exec`, `hya -p`, `hya goal` and `hya loop` start in **`bypass`** when no permission mode, `allow` or `ask` rule applies. The agent can run commands and change files without waiting for confirmation. Run untrusted jobs in an isolated environment. The `--ephemeral` flag controls session storage only.

- An explicit `default_mode` from your global policy, active preset or Project applies even when its value is `"default"`. An `allow` or `ask` rule without a mode keeps the usual approval policy. Unattended runs decline actions that need a prompt.
- The automatic fallback always respects `deny` rules. An explicit `--yolo` still selects `bypass` and honors the configured `bypass_ignores_deny` setting.
- The fallback applies inside the new local process only. Resuming a session or routing a turn through a running server keeps the existing policy. A new server session can use an explicit `--yolo`.
- Checkout trust stays `limited` by default. Only use `--trust all` or `hya trust set all .` if you intend to load repository-defined configuration, skills and extensions.

For a CI job that needs a narrow command set, put a policy like this in the runner's `permissions.toml` before starting Hya.

```toml
schema_version = 1
default_mode = "dont_ask"
allow = ["Bash(cargo test *)"]
```

```sh
hya exec --ephemeral "Run cargo test and summarize any failures"
```

See [Projects & Permissions](../guide/projects-and-permissions.md) for rule syntax and trust tiers.

---

## 2. Judge-verified autopilot (`hya goal`)

In a single turn, a model may stop early after fixing the first error it sees while leaving compilation or edge cases unfinished. **`hya goal`** solves premature completion by separating the **worker** from an independent **judge**.

Provided by the official `hya/goal` bundle, `hya goal` runs iterative worker turns. When the worker believes the goal is met, it calls the `goal_complete` tool with a short report. The bundle then starts its own reviewer agent, `hya-goal-verifier`, in a child session. The reviewer reads files and runs the goal's checks itself. It has no direct file editing tools. Its instructions limit shell use to inspection and verification. Its verdict returns to the worker as the tool result and decides whether the run ends. The worker does not grade its own homework: a refused report sends the worker back to work until the reviewer confirms the goal or `--max-iterations` (default `6`) is reached.

A round in which the worker stops without calling `goal_complete` is still judged the earlier way: a tool-free evaluator (or a registered `hya/goal:evaluate` hook) reads the transcript. `--evaluator-model` selects the model of that evaluator.

Inside the TUI, `/goal <condition>` starts the same run in the open session, `/goal` shows its state, and `/goal stop` stops it.

```sh
hya goal "Add unit tests for src/billing.rs and ensure cargo test passes" \
  --max-iterations 6
```

You can assign a dedicated model to act as the judge—either per run with `--evaluator-model` or persistently in `~/.config/hya/config.toml`:

```sh
hya goal "Eliminate all compiler warnings across the workspace" \
  --evaluator-model anthropic/claude-sonnet-4-6 \
  --max-iterations 5
```

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[bundles."hya/goal".goal]
evaluator_model = "anthropic/claude-sonnet-4-6"
```

### Structuring complex goals

Plain sentences work for everyday tasks. For larger unattended changes, pass a structured goal prompt with explicit verification criteria and boundaries so the judge knows exactly what evidence to demand before approving completion:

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

---

## 3. Command-verified autopilot (`hya loop`)

When a deterministic shell command—a test suite, typechecker, linter, or migration check—can tell you whether the job is done via its exit code, **`hya loop`** (from the `hya/loop` bundle) pairs that shell gate with an independent verifier. After each round the bundle’s `hya-loop-verifier` agent inspects the workspace in its own child session. It has no direct file editing tools and is instructed to use the shell only for inspection and verification. Each round's worker starts in a fresh session and receives the target again together with the planner's step. Inside the TUI, `/loop <target> [--until <cmd>]` starts the same run from the open session.

- **`--until "<cmd>"`** keeps iterating while `<cmd>` exits `1`, and stops once `<cmd>` exits `0` and the verifier confirms the `--target` is met.
- **`--while "<cmd>"`** inverts the check—continuing while `<cmd>` exits `0` and stopping when it exits `1`.
- **`--max-iterations <N>`** (alias for `--budget <N>`, clamped to `1..=100`) bounds total iterations.

```sh
hya loop \
  --target "All workspace clippy lints and unit tests pass cleanly" \
  --until "cargo clippy --workspace -- -D warnings && cargo test --workspace" \
  --max-iterations 8
```

> [!IMPORTANT]
> **Exit-code safety guard:** `--until` and `--while` treat only exit codes `0` and `1` as boolean check outcomes. Any other exit code (such as `127` for a missing binary or `2` for a mistyped flag) or a command timeout aborts the loop immediately as a broken condition instead of burning tokens against a faulty check.

Note that `hya goal` and `hya loop` are contributed by the `hya/goal` and `hya/loop` bundles (installed by the `default` profile). If you run with `--bare`, neither subcommand is mounted unless you explicitly select its bundle (for example `hya --bundles loop loop --target "..." --until "..."`).

---

## 4. Lean & isolated execution (`--bare` and `--pure`)

For deterministic benchmarks, hermetic CI checks, or minimal container environments, Hya provides two orthogonal isolation flags that work across `hya exec`, `hya -p`, `hya server`, and interactive `hya`:

| Flag | What it strips | What remains active |
| --- | --- | --- |
| **`--bare`** | All installed user and project bundles (including `hya/goal`, `hya/loop`, `hya/workflow`, `hya/multi-agent`, and TUI extensions) | The minimal `hya-bare` agent, the 8 core tools (`read`, `write`, `edit`, `bash`, `grep`, `todo`, `rewrite`, `skill`), optional Code Mode, `AGENTS.md`, disk skills, MCP servers, and configured plugins |
| **`--pure`** | External workspace and user context: `AGENTS.md` files, disk skills, MCP servers, user/project bundles and plugins, and Code Mode | Built-in/selected core runtime and your explicit prompt and model settings |

Combine both flags when you want a completely clean, zero-extension kernel run with no repository instructions or ambient tools influencing the model:

```sh
# Fast 8-tool core run that still reads the repo's AGENTS.md
hya exec --bare --ephemeral "Fix the failing assertion in tests/math.test.ts"

# Hermetic evaluation run: 8 core tools, zero bundles, zero AGENTS.md/MCP/skills
hya exec --bare --pure --ephemeral "Implement binary search in src/search.rs"
```

> [!NOTE]
> Because `--bare`, `--bundles`, `--pure`, `--trust`, and `--time-budget` configure the runtime environment of the process executing the session, passing them to `hya exec` while a background daemon already owns `--db` will refuse to route into that daemon. Add `--ephemeral` (or a separate `--db /tmp/run.db`) so the isolated run executes in its own process.

See the [CLI Reference](../reference/cli.md) for the full flag capability matrix across subcommands, and [Profiles, Bundles & Code Mode](profiles-and-bundles.md) for selective `--bundles` composition.
