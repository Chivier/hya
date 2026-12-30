# Built-in Tools, Agents & Bundles

Look up tool permissions, check what each agent can use, and find the bundle that provides a tool.

Jump to [REPL Mode](#repl-mode-scripts), [background jobs](#background-jobs), [bundle tools](#full-mode-tools-from-official-bundles), [agent roles](#built-in-agent-roles) or [registry profiles](#official-bundle-profiles).

## Core `hya-bare` tools & REPL Mode

These tools live in the core runtime and are available even under `hya --bare` (`profile = "bare"`).

<div class="docs-tabs" data-label="Core tools by task">

<div id="tools-core-files" data-tab="Files">

| Tool | Default permission | What it does |
| --- | --- | --- |
| `read` | Allow *(inside Project)* | Paged UTF-8 file and directory reader (`path`, optional `offset` >= `1`, `limit`, 50 KiB page cap), image reader (`png`, `jpeg`, `gif`, `webp`), and URI scheme reader (`artifact://`, `skill://`, `local://`, `channel://`). |
| `write` | Ask | Create or overwrite a file on disk, `local://<name>`, or a writable custom URI scheme. |
| `edit` | Ask | Replace one or more exact matches in an existing UTF-8 file or `local://` handle. |
| `grep` | Allow | Bounded regex or literal search across permitted files (`pattern`, optional `path`, `glob`, `literal`, `ignoreCase`, `context` `0..=5`, `limit` `1..=200`). |

</div>

<div id="tools-core-execution" data-tab="Execution">

| Tool | Default permission | What it does |
| --- | --- | --- |
| `bash` | Ask *(alias `shell`)* | Run a shell command (`command`, optional `cwd`, `timeout`, `background`, `service`, `tty`, `notify`), enforcing output caps and `--time-budget` supervision. With `background: true` it starts a background job and returns at once. Use `service: true` to keep it running after headless exit. |
| `job` | Allow; Ask for `input` | List, wait for, stop, or type into the session's background jobs, and list, wait for, or stop its [detached tool executions](#detached-tool-executions) (`op`: `list`, `wait`, `stop`, `input`; optional `ids`, `timeout`, `text`). `list` identifies services. |
| `repl-mode__run` | Ask | Run a traced async TypeScript program that finds and calls other tools (see [REPL Mode scripts](#repl-mode-scripts)). On by default, except in the bare kernel. Change it with `[tools.code]` in [Configuration Reference](configuration.md#toolscode-and-toolscodejudge). |

</div>

<div id="tools-core-session" data-tab="Session">

| Tool | Default permission | What it does |
| --- | --- | --- |
| `todo` | Allow | Update the session's ordered checklist (`pending`, `in_progress`, `completed`, `blocked`). Kernel-exclusive; cannot be overridden. |
| `rewrite` | Allow | Fold earlier steps of the current turn behind a clean summary marker while keeping user messages and todos. Kernel-exclusive; cannot be overridden. |
| `skill` | Allow | Load the full Markdown instructions of a discovered or bundled `SKILL.md` by name. |

</div>

</div>

### Editing a file with the built-in `edit` tool

Use one of these two forms per call. Both examples target a single file.

```json
{"path":"config.txt","old":"color=red","new":"color=blue"}
```

```json
{"path":"config.txt","edits":[{"old":"color=red","new":"color=blue"},{"old":"draft=true\n","new":""}]}
```

Supply either the top-level `old` and `new` strings or a non-empty `edits` array.
Each item requires exactly those two strings. Use `""` for `new` to delete text.
Each `old` must be non-empty, differ from `new` and occur exactly once in the
original text, including exact line endings. Matches may touch but cannot overlap.
Order does not matter. To match text created by another replacement, use a later call.

Hya validates the entire request before opening the file for writing. Invalid calls
and batches that would reproduce the original bytes leave the file untouched.
A valid call writes once and reports the replacement count and a line diff.
The existing in-place write can still be interrupted by an I/O error or crash.
The separate `hya/hashline` bundle uses its own line-based edit format.

### REPL Mode scripts

A `repl-mode__run` script is the body of an async TypeScript function. The tool
description names the MCP namespaces behind REPL Mode and, with
`tools.code.mode = "only"`, the tools that only scripts can call. Scripts look up
everything else at run time:

<div class="docs-tabs" data-label="REPL Mode script API">

<div id="tools-api-discovery" data-tab="Discovery">

| Script API | What it does |
| --- | --- |
| `tools.search(query, {limit?, namespace?})` | Return matching tools as `[{name, description}]`, 8 unless `limit` is set. Same as the global `searchTools`. |
| `describeTool(name)`, `describeNamespace(name)`, `ALL_TOOLS` | A tool's TypeScript declaration, a namespace's details and tools, and every callable tool. |

</div>

<div id="tools-api-tool-calls" data-tab="Tool calls">

| Script API | What it does |
| --- | --- |
| `await tools.call(name, args)` | Call a tool and resolve to its result. |
| `tools.call_async(name, args)` | Start a call and return a handle at once. |
| `await tools.get_result(handle)` | Wait for that call's result. A handle can be read more than once. |
| `await tools.<name>(args)` | Short form of `tools.call`. Characters that are not valid in a JavaScript identifier become `_`. |

</div>

<div id="tools-api-agents-i-o" data-tab="Agents & I/O">

| Script API | What it does |
| --- | --- |
| `await agent({agent, prompt, ...})` or `agents.run(...)` | Run a child agent. Available when the agent has the `task` tool. |
| `await models.classify({state, questions})` | Ask the [configured classifier](configuration.md#toolscode-and-toolscodejudge). |
| `await artifact(text, mediaType?)` | Store text in the host-owned artifact store and return `{uri, media_type, bytes}` without granting filesystem access. The body is limited to 2 MiB. |
| `args`, `text(value)`, `console.log(...)`, `return value` | The call's `args` and the script's output. |

</div>

</div>

<details class="guide-detail">
<summary>Name conflicts, argument checks and unfinished calls</summary>

A tool that is itself named `search`, `call`, `call_async` or `get_result` keeps its
name and hides that helper. `searchTools` and `tools.<name>` still work.

File and shell tools resolve to `{title, output, metadata}`, where `output` is the text
of a direct call, which is cut when it is long. A foreground `bash` result also has `text`:
the complete output, up to 16 MiB, without the status line. Before a script runs, Hya checks tool names and literal arguments for
unknown or missing keys. Each tool validates its other input itself, after
`tool.execute.before` hooks. When a script ends, fails or times out, its running calls are
dropped and calls still waiting for a slot never start. The trace marks the first kind
`abandoned` and the second `not started`.

</details>

#### Variables between scripts

The scripts of a session share a REPL. Top-level variables, functions and classes of one
script are available to the next, also after a script fails, times out or is interrupted:

```ts
// First script
const log = await tools.bash({ command: "cargo test 2>&1" });
const failed = () => log.text.split("\n").filter((l) => l.endsWith("FAILED"));
return failed().length;

// A later script reads the same output without another run
return failed().slice(0, 5);
```

- A name can be declared again, also when it was a `const`. Variables inside a block or a
  function end with it. `var` belongs to the whole script.
- Names of the script API and of JavaScript built-ins, such as `text`, `args` or `Map`, last
  for one script. The result lists them.
- A call that is still running when its script ends is stopped. A promise or a handle kept
  from it cannot be awaited later: that script fails at once.
- `{reset: true}` as the input of `repl-mode__run` clears the REPL.

The variables live in the memory of the Hya process and hold no file, network or process
access. They are not part of the session history: a restart or a fork starts empty, and
`/undo` does not change them. Hya also drops them after 30 minutes without a script, when
32 other sessions used a REPL more recently, or when they take more than 90% of the 128 MiB
limit. The first result afterwards says `REPL: started empty`.

While a script of the session is still running, for example after a steering message moved it
to the background, a new script runs in an empty REPL of its own and its result says so.

Set `tools.code.repl = false` to start every script empty. The tool is then called
`code-mode__run`, as it was before it kept variables. Hya offers one of the two, never both, so
a bundle resource view must name the one you use. Permission rules for `code-mode__run` also
apply to `repl-mode__run`, but not the other way round.

Saved scripts and traces of both modes are in `scripting/` next to `config.toml`. Hya moves a
directory with the former name, `code-mode/`, there once.

A first line such as `// @options: {"timeout_ms": 60000}` changes the limits of one run:

| Option | Default | Maximum | Limit |
| --- | --- | --- | --- |
| `timeout_ms` | `1800000` | `3000000` | Run time of the script. |
| `max_output_chars` | `8000` | `8000` | Output returned to the model. Longer output keeps its start and end, and up to 2 MiB of it is stored under the `artifact://` URI in the result. |
| `max_concurrency` | `32` | `256` | Calls running at once. Further calls wait for a free slot. |

A script can have up to 10,000 unfinished calls. One more throws an error, because it
usually means that a loop is missing an `await`.

### Files, ordering and undo

Run dependent steps separately. For example, finish editing a file before starting a build. Use `/undo` for structured edits. Shell writes normally stay on disk.

<div class="docs-tabs" data-label="File and shell behavior">

<div id="tools-files-read" data-tab="Read">

The `read` tool pages UTF-8 regular files under `local://` and `artifact://` using
`offset` and `limit`. URI query projections such as `?head=10` require a source file
of at most 16 MiB (16,777,216 bytes). The same source-file limit applies to both
schemes in the native bundle `ReadUri` RPC. When URI resolution reads artifact
metadata, its file must also be regular and at most 16 MiB. A symlinked `.hya` or
`.hya/tool-output` directory disables `artifact://` handles. Large tool results
still show a shortened excerpt, with no full-output handle.

</div>

<div id="tools-files-ordering" data-tab="Ordering">

Hya orders conflicting declared paths. Shell commands can overlap because Hya cannot infer file paths from command text.

<details class="guide-detail">
<summary>Parallel calls, snapshots and conflicts across workspaces</summary>

Within one assistant message, shell commands can overlap each other, reads,
file creation and built-in `edit` calls without post-write normalizers.
When a normalizer is registered, Hya finishes the edit and its file snapshot
before starting a later shell command. A normalizer can restore the original
contents, so undo needs to distinguish the edit from any subsequent shell write.
Hya also runs `write` on existing files and tools that declare direct local
writes separately from shell commands.
Hya orders conflicting declared targets, including reads after writes to the same file.
It does not infer paths from shell command text. Submit dependent commands in separate
steps, for example finishing an edit before building the edited file. Exclusive calls,
unresolved effects and session-control calls run alone in their batch, and only their
own session waits for them. Conflicting declared targets are ordered across sessions and
workspace roots too: a call waits for another session's call to end when their targets
overlap and either one writes. A call that cannot start, because its tool is unknown,
its input is rejected before the tool starts, a hook blocks it or permission is refused,
returns its error without waiting for other calls; it waits only for a free slot when its
batch already runs as many calls at once as the configured
[concurrency limits](../advanced/tuning.md#default-admission-pools-by-session-depth) allow.
Nested calls from one REPL Mode program or native tool call follow the same dependency rules.

</details>

</div>

<div id="tools-files-undo" data-tab="Undo">

Wait for background writers to finish before editing the same file. If Hya cannot identify the last writer, `/undo` skips the file.

<details class="guide-detail">
<summary>Background writers and skipped edits</summary>

A background job can continue after its shell call returns. If a post-write
normalizer rewrites an existing file while a job is running in that session, or
while processes that a finished job left behind are still alive,
Hya cannot tell which writer produced the final contents. In this case
`/undo` reports the file as skipped and leaves it unchanged, even if the
same undo also covers an earlier edit to that file. To avoid that ambiguity,
wait for the job and its processes to end before editing, or end them with the
`stop` operation of the `job` tool.

</details>

<details class="guide-detail">
<summary>Workspace monitoring and shell changes</summary>

`/undo` records structured file edits. Files changed only by foreground or background
shell commands stay as they are when you undo a turn. Ordinary model rounds record files read or
edited by structured tools without scanning the working directory.

The first `workspace.state` query takes an inventory and starts monitoring
(Linux inotify or macOS kqueue). Subsequent queries reconcile changes, including
shell edits, and return a session-scoped token for comparison. Even after monitoring
starts, ordinary rounds do not reconcile external edits. Changes made and undone
before the first query have no history.
If the workspace cannot be watched, Hya checks known file timestamps and sizes
and returns no state token. On macOS, files beyond the descriptor budget are
checked by metadata during reconciliation.

</details>

<details class="guide-detail">
<summary>Native workspace drivers, checkpoints and redo</summary>

An enabled native bundle exporting the [workspace driver](../developers/native-abi.md#workspace-revisions-and-restore)
extends `/undo` and `/redo` to its workspace, including any shell changes the
driver captured. No command changes are needed. Local edits still use the built-in
file snapshots. The response's file list covers local paths only. When the
driver has already restored a file to its saved state, Hya reports success even
if the local redo snapshot exceeded the size limit. In that case redo relies
on the driver. Keep the same
bundle and backing store available for the turns you want to restore. If the
driver refuses a restore, the transcript remains in place. Earlier turns without
driver checkpoints keep their original local restore behavior.

</details>

</div>

<div id="tools-files-bash" data-tab="Bash">

The default timeout is 120 seconds. Set `timeout` to an integer from 1 to 86,400 seconds. For a ten-minute test run, pass this input to `bash`.

```json
{"command":"cargo test","timeout":600}
```

The headless [run time budget](../advanced/automation.md#1-one-shot-scripting--ci-hya-exec-and-hya--p)
can shorten the effective timeout.

<details class="guide-detail">
<summary>Timeout results, output files and cleanup</summary>

When the timeout expires, Bash kills the
command's process group, closes the capture pipe, and returns the stdout and stderr
captured so far with a timeout message. In tool results, `exit_code` is `null`,
`timed_out` contains the explanation, and `metadata.timedOut` is `true`. Bash keeps
up to 30,000 bytes in memory. Larger results include an excerpt and a path to the full output in
`.hya/tool-output/`. Bash removes these output files after 7 days. If `.hya` or
`.hya/tool-output` is a symlink, Bash writes nothing through it: the full output
stays in an owner-only (`0700` directory, `0600` file) temporary file in the OS
temporary directory, and `metadata.outputPath` points there. Bash does not remove
that file; the 7-day cleanup covers only `.hya/tool-output/`.

</details>

<details class="guide-detail">
<summary>Capture limits and processes left after shell exit</summary>

Foreground Bash captures stdout and stderr through a pipe and saves at most 64 MiB
(67,108,864 bytes). If output exceeds the cap, Bash stops the running command's
process group and closes the pipe. On Linux and macOS, when output exceeds the cap, on timeout,
or on cancellation, Bash also signals pipe holders identified as descendants of
this call. Closing the pipe cuts off output even from processes whose descriptors
Bash cannot inspect. The cap notice appears in `status` and at the start of `output`.
If the shell already exited, the result keeps its exit code. Otherwise a
capture stop returns `exit_code: null`.

When the shell exits, Bash returns the result after collecting buffered output.
It discards subsequent descendant output until the pipe closes or the combined
output exceeds the cap. At that point Bash closes the pipe and, on Linux and macOS,
signals scoped holders individually. On Linux and macOS, if the call leaves tool processes
running, Bash appends a warning that they stop when hya exits. Start persistent
processes with `background: true, service: true`.

</details>

</div>

</div>

### Long tool results and artifact search

For foreground `bash` and text-only MCP results larger than 8 KiB and up to 16 MiB, a model with the standard `read` tool usually sees the first 3 KiB and last 5 KiB. Use the `artifact://` handle in the preview to retrieve missing lines. Replace each ID below with the ID from the result.

| Example `read` path | Result |
|---|---|
| `artifact://ID?search=payment timeout` | Ranked lines or JSON rows matching either word, case insensitive |
| `artifact://A,B?search=timeout` | Separate results for up to four specified IDs |
| `artifact://recent?search=timeout` | Up to four recent ranked results in the current model transcript, newest first |
| `artifact://ID?lines=450-465` | Exact source lines around a match |

<details class="guide-detail">
<summary>Preview thresholds, search ranking and JSON paths</summary>

When the model has the standard `read` tool, Hya shortens direct foreground
`bash` results and text-only MCP results larger than 8 KiB (8,192 bytes), up to
16 MiB. The model receives up to the first 3 KiB and the last 5 KiB, cut at line
breaks where possible. A marker between them gives the number of bytes and lines
left out and an `artifact://` handle for the full text. If shortening would leave
out less than 512 bytes, the model receives the whole text instead. Bash keeps
the exit status or timeout notice. If the capture limit stops a command, only
the captured bytes are available.

The preview does not look at the content, so an important line in the middle is
not shown. Search the artifact, use `read` with `offset` and `limit` for exact
text, or add `?q=.271.status` for a zero-based JSON path. Search ranks matching
lines. For a JSON array of objects up to 2 MiB and 10,000 records, it ranks rows
instead. Line and row numbers start at 1. A row number refers to an array
position, independent of how the original JSON was formatted.

</details>

<details class="guide-detail">
<summary>Search limits, access checks and result metadata</summary>

Replace each ID with the value after `artifact://` in a tool result. Use spaces
between search terms. Search accepts up to 1,024 bytes and uses the first 16
distinct terms of up to 96 bytes each. The `read` tool checks access to each
source in the current worktree. It never scans the output directory for
other sessions. Multi-source and recent searches are features of the built-in
`read` tool. If history was compacted, use the explicit ID when available.

Search shares 2,000 estimated tokens across the requested sources. It runs on
demand and needs no separate index. Bash reuses its expiring capture file. MCP
saves the raw text in the worktree's artifact store. The metadata of a shortened
result includes `artifact`, `originalBytes`, `returnedBytes` and
`compressionStrategy` (`head_tail`). Sessions recorded by older versions may
contain `ranked` instead.

</details>

<details class="guide-detail">
<summary>When the usual output limits apply</summary>

Small results, explicit file reads, direct user shell commands, REPL Mode's
internal calls and the Actions view keep their existing behavior. If storage
is unavailable, the output exceeds 16 MiB or the model has no `read` tool, the
usual output limits apply. A text-only MCP result below the preview limit always
reaches the model whole.

</details>

### Background jobs

Set `background: true` on a `bash` call to get a `job_id` immediately. Use `job` to check progress or stop the process. A session can have up to 16 jobs with live processes.

<div class="docs-tabs" data-label="Background job types">

<div id="tools-jobs-finite" data-tab="Finite">

Use a finite job for a build or test run. It finishes when the main shell exits.

```json
{"command":"npm test","background":true}
```

<details class="guide-detail">
<summary>Timeouts, headless runs and subagent jobs</summary>

A finite job finishes as soon as its main shell exits, without waiting
for background descendants to exit. It also stops when the model stops it, its explicit
`timeout` passes, or the run's time budget expires; if the shell already exited as a
stop or timeout raced, the real exit status is preserved. A finite job started by a subagent
stops when that subagent's turn ends. After the lead's last turn, `hya exec` waits for its
finite jobs and delivers completion notices as new turns. With `--time-budget` it stops
waiting when the final window begins and stops any remaining finite jobs at exit.
On normal main-shell exit, lingering descendants are not killed immediately; instead they
are captured as residual processes (matching the job's process group or per-job capture
scope marker on Linux and macOS, excluding zombies) and reported separately.

</details>

<details class="guide-detail">
<summary>Processes left behind after completion</summary>

After the shell exits, Hya keeps control of what it left
running, for services too, until the last of those processes exits. `job` op `stop`, the
job's `timeout`, the time budget, a subagent's turn end, session archive or deletion, and
shutdown end them as they would end the job itself, and `notify` keeps matching their
output. The job is already finished, so stopping them sends no second completion notice.
The exception is a service's child that starts its own session, for example with
`setsid`: stop it yourself. `hya exec` does not wait for processes a finished job left
behind, so do not put `&` inside a background command whose result you need.
For example, after `npm run dev & echo started` reports `exited 0`, stopping that job id
stops the server.

</details>

</div>

<div id="tools-jobs-service" data-tab="Service">

Use a service for a server or watcher that needs to outlive `hya exec`. Check readiness in a separate foreground call.

```json
{"command":"npm run dev","background":true,"service":true}
```

A service starts in its own process session without ownership or capture scope markers, can survive a
  subagent's turn, and is exempt from the run's time budget and headless exit cleanup.
  `service: true` requires `background: true` and rejects `tty: true` and `timeout`. Bash
  reports the flag as `metadata.service`.

</div>

<div id="tools-jobs-terminal" data-tab="Terminal">

Use a pseudo-terminal for a process that needs interactive input.

```json
{"command":"python3 -i","background":true,"tty":true}
```

The job runs in a pseudo-terminal (40 rows, 160 columns, `TERM=dumb`). The terminal provides stdin, stdout and stderr. Its log includes echoed input. Without `tty`, stdin is empty.

</div>

</div>

Session archive and
graceful `hya server` shutdown stop all tracked jobs, including services.
When you delete a session, the server stops tracked jobs in that session and
its children and waits for their final event writes before removing the sessions.
While hya supervises a service, `job` can list, wait for, and stop it.

<details class="guide-detail">
<summary>Job IDs, process groups and output logs</summary>

The call returns the job ID in `job_id` and in `metadata.jobId`, the process group in `metadata.pgid`, and the
output file in `metadata.logPath`. The command's stdout and stderr go to
`.hya/jobs/<id>.log` in the session's working directory, so `read` and `grep` can open it.
If `.hya` or `.hya/jobs` is a symlink, Bash writes nothing through it: the log goes to an
owner-only (`0700` directory, `0600` file) temporary file in the OS temporary directory,
which Bash does not remove, and `metadata.logPath` points there.
The environment variable `HYA_JOB_ID` holds the job id.

</details>

<details class="guide-detail">
<summary>List, wait, stop and send input with the job tool</summary>

`{"op":"list"}` shows every job of the session with its status
(including OOM indication), runtime, service tag, output file, and any processes left
running when its shell exited. `{"op":"wait","ids":["j1a2b3c"],"timeout":600}` blocks until
one of the jobs finishes or the timeout elapses. Without `ids` it watches running finite
jobs, running services with a `notify` pattern, finished jobs with a `notify` pattern that
left processes behind, and jobs with pending notices. Explicit
ids can include any of the session's jobs. The default wait is 300 seconds (at most
3,600), and the run's time budget can shorten it.
`{"op":"stop","ids":["j1a2b3c"]}` kills the jobs' process groups, including processes
left behind by a finished job. `wait` also returns when a watched job prints a line that
matches its `notify` regex.
`{"op":"input","ids":["j1a2b3c"],"text":"print(1 + 1)\n"}` writes `text` to the terminal
of one running `tty` job; include `\n` to press Enter and `\u0003` to send Ctrl-C. It
returns the output that follows, once the output has been quiet for 0.5 seconds or after
`timeout` seconds (default 2), at most the last 16,000 bytes. Typed text can run commands,
so `input` goes through the same permission check as a `bash` command, with `text` as the
command. `job` reaches only the jobs of the calling session.

</details>

<details class="guide-detail">
<summary>Watch output and receive completion notices</summary>

`{"command":"npm run dev","background":true,"notify":"ready|error"}`
watches the job's output while any of its processes runs. Each output line that matches
the regex ([Rust `regex` syntax](https://docs.rs/regex/latest/regex/#syntax)) is delivered to the model
as a notice, the same way as a completion notice: appended to the next tool result during a
turn, or as the prompt of a new turn when the main session is idle. Matches that arrive
close together are delivered in one notice. A notice holds at most 50 lines, each cut to
500 characters, and counts the rest. `notify` and `tty` need `background: true`.

When a job ends on its own, the model gets one notice with the
job id, the exit code, the runtime, the output file, and the last 20 lines of output.
When the OS out-of-memory (OOM) killer likely terminated the job or a child process
belonging to it, the notice includes `Cause: likely the OS out-of-memory (OOM) killer`
and marks the status `(likely out of memory)` while keeping the shell's exit code (for
example `137`). On Linux, Hya snapshots the job's deepest readable cgroup v2
(`memory.events` `oom_kill`) or cgroup v1 (`memory.oom_control` `oom_kill`) counter at
spawn (walking upward only when no deeper counter file is readable, avoiding
sibling-cgroup false positives) and re-checks it only when the shell exits with
`SIGKILL` (9) or code `137`, with a non-blocking `/dev/kmsg` fallback when readable.
Jobs share Hya's cgroup, so the counter also rises when the kernel kills another process
there: a job that was killed for a different reason in the same period is marked too. On
macOS, Hya checks `kqueue` `NOTE_EXIT_MEMORY` exit detail and preserves raw terminating
signals without misclassifying plain `kill -9` or `exit 137` as OOM. When live
processes belonging to the job remain after the main shell exits, the notice lists
them separately after `Last lines:` under `Residual processes still running:` with each
PID and command; `job` op `stop` ends them. If the session is in a turn, the notice is
appended to the next tool result. If the session is idle, Hya starts a turn with the
notice as its prompt, for the main session only. A job that was stopped on request sends
no notice.

</details>

<details class="guide-detail">
<summary>Session records, TUI and ACP behavior</summary>

Each job is recorded in the session log as `job_started`,
`job_finished`, and `job_notified` events. `SessionInfo.jobs` in the `hya.v2` API lists
them, and the session stream sends a `jobUpdated` event for each change. A job's exit
`status` is `exited`, `stopped`, `timed_out`, `budget`, `shutdown`, or `lost`.
`BackgroundJob.tty`, `BackgroundJob.notify`, and `BackgroundJob.service` record how the
job was started. On completion, `BackgroundJob.oom_killed`, `BackgroundJob.signal`, and
`BackgroundJob.residual_processes` (each with `pid` and `command`) record OOM detection,
raw terminating signal, and lingering processes captured when the main shell exited.
The same additive fields are recorded on `job_finished` events so replay reproduces the
projection exactly. For a service that survives headless exit the final event can be
`job_started`. If another hya process resumes the session, it marks previously running
jobs `lost`, meaning the process that supervised them is gone.

- **TUI.** The default status bar shows how many background jobs are running (the `jobs`
  segment), and `/jobs` lists the session's jobs, tagging services, terminal jobs, and
  `notify` patterns, marking OOM-killed jobs, and listing residual processes with PID and
  command.
- **ACP.** Under `hya acp`, `session/prompt` stays open while a finite job runs and ends
  after the turn that reports it; cancelling the prompt stops the job. See
  [Background work in editors](../guide/editor-integration.md#background-work-and-the-end-of-a-prompt).

</details>

### Detached tool executions

A steer (TUI `/steer`, ACP `_session/steering`, or `Turn.SteerTurn`) never stops a
tool call that has started. If it arrives while a foreground call runs, Hya
detaches the call: the model gets the tool result
`{"status":"running","executionId":"exec-…","notification":"automatic"}` and
answers the steer while the call keeps running. Calls of the same batch that had
not started return `{"status":"skipped","reason":"steered"}`.

Possible states are `running`, `succeeded`, `failed`, `cancelled`, or `lost` (it ended
without reporting a result, for example in a crash; a stopped turn cancels
its executions instead).

<details class="guide-detail">
<summary>Inspect detached calls with the job tool</summary>

`list` adds one `<id>  <status>  <tool>` line per execution and
`metadata.executions` (`id`, `status`, `tool`, `running`).
`{"op":"wait","ids":["exec-…"]}` returns when one of them ends or the timeout
elapses, with the title `execution wait` and `metadata.executions`; without
`ids`, `wait` watches bash jobs only. `{"op":"stop","ids":["exec-…"]}` only
requests cancellation and returns the title `execution stop requested` with
`metadata.requested` and `metadata.executions`; the result still arrives as a
notice. `input` accepts bash jobs only, and one call cannot mix `exec-` IDs
with bash job IDs.

</details>

<details class="guide-detail">
<summary>Completion notices and server records</summary>

When a detached execution ends, Hya stores its whole
result as an artifact and adds one `[Execution updates]` system message to the
same turn, with a line
`execution <id> <tool>: <status> in <ms>ms; <media type>, <bytes> bytes; artifact://…`
(`artifact_unavailable: <reason>` when the result could not be stored, and
`; error: <summary>` for a failure). A `lost` execution's line is
`<id> lost: execution owner stopped; do not retry automatically`. The model
reads the result with `read`. The turn stays open until every detached
execution has reported. If the turn is stopped or ends with a refusal or an
error instead, its detached executions are stopped with it and no notice is
delivered.

The server process keeps executions in memory: `list` shows this
session's detached executions that are running or among the 256 most recently
finished ones, a limit all sessions share, and not those from before a restart. The
session log records `hya.steer` extension events `detached`
(`executionId`, `callId`), `finished` (`turnId`, `executionId`, `status`,
`tool`, `durationMs`, `artifact`, `notice`), `delivered` (`turnId`,
`assistantId`, `noticeId`, `executionId`; `noticeId` is the `[Execution
updates]` message that carried the notice), and `lost` (`executionId`,
`callId`). Recovery
writes `lost` for a detached execution with no `finished` or `delivered` record
when its turn was interrupted, for example by a crash.

</details>

### When the hya process dies

On Linux and macOS, foreground commands and finite background jobs are cleaned up when the hya
process that runs them exits (`hya server`, or `hya exec` and `hya -p` when no server owns
the database), even after `kill -9`, the OOM killer, or a crash. This includes processes
that left the process group with `setsid` or a double fork.

To keep a process running after exit on either platform, use `background: true`
with `service: true`. This starts the job in its own session without ownership
markers. A server started with `hya server start` also outlives the invoking tool.

<details class="guide-detail">
<summary>Process ownership, watchdog and startup cleanup</summary>

These tool processes carry `HYA_TOOL_OWNER=<pid namespace>:<pid>:<start time>`,
which identifies the owning hya process. Linux uses the PID namespace inode
and start time in clock ticks since boot. macOS uses namespace `0` and start
time in microseconds since the Unix epoch. Children inherit the marker. On
macOS a descriptor also identifies tools when the OS hides their environment.
Two mechanisms use this identity.

- **Watchdog.** Before its first owned `bash` command, a hya process starts a small helper,
  `hya __reap-tools <owner>`, in its own session. The helper waits for the owner to exit and
  then kills every process of the same user whose `HYA_TOOL_OWNER` names that owner. While
  the owner runs, the helper only waits.
- **Startup sweep.** When a hya command opens a session database (for example `hya server`,
  `hya exec`, or `hya -p`), it kills, in the background, processes of the same user whose
  `HYA_TOOL_OWNER` names a hya process that is no longer running. This catches tool processes
  whose watchdog was killed too.

A process is signalled only if it belongs to the same user and PID namespace and carries a
`HYA_TOOL_OWNER` whose owner is no longer running. The owner's PID and start time are both
compared, so a reused PID does not keep orphans alive or protect a dead owner's processes.
Several hya processes on one machine (profiles, servers, `hya exec` next to a server) never
stop each other's tool processes while their owner runs. If the OS denies access
to process identity, Hya skips that process. On macOS clearing the environment
alone may leave the inherited descriptor in place. A detached process that
closes this descriptor may be absent from the immediate warning. If macOS
also hides its environment, Hya cannot identify it for cleanup.

</details>

<details class="guide-detail">
<summary>Why cleanup uses a watchdog</summary>

Hya does not use `PR_SET_PDEATHSIG`: Linux sends that signal when the *thread* that started
the child exits, not the process, so it would kill healthy commands when a runtime worker
thread retires, and it does not reach grandchildren. Outside Linux and macOS, Hya
stops tools only on timeout, cancellation,
`job` `stop`, or shutdown.

</details>

---

## Full-mode tools from official bundles

With the `default` profile installed and `bundles.builtin.profile = "full"`, Native ABI v3 bundles extend and override the core toolset. Disable any bundle in `config.toml` under `bundles.builtin.disable` to remove its tools cleanly.

### `hya/hashline` (temporarily deprecated and disabled)

Large stale-anchor batches can exceed the turn deadline. This host does not load the override, even if an older copy is installed. Use the built-in file tools.

<details class="guide-detail">
<summary>Disable the override on older hosts</summary>

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[bundles.builtin]
profile = "full"
disable = ["hya/hashline"]
```

</details>

### `hya/coding-extras` (Search, Patching, Questions, LSP & Formatters)

Provides 6 workspace tools plus the `lsp-formatter` background service (runs configured formatters and collects LSP error diagnostics automatically after every `write` or `edit`).

<div class="docs-tabs" data-label="Coding extras by task">

<div id="tools-extras-navigation" data-tab="Navigation">

| Tool | Default permission | What it does |
| --- | --- | --- |
| `ls` | Allow | Compact directory tree listing (respects ignore files). |
| `glob` | Allow | Fast breadth-first filename glob search (up to 100 matches). |
| `find` | Allow | Structured file and directory search. |

</div>

<div id="tools-extras-project-lsp" data-tab="Project & LSP">

| Tool | Default permission | What it does |
| --- | --- | --- |
| `ask_user` | Interactive *(alias `question`)* | Structured multiple-choice or free-text prompt (auto-hidden in headless runs). |
| `lsp` | Allow | Query language servers (`goToDefinition`, `findReferences`, `hover`, `documentSymbol`, `workspaceSymbol`, `goToImplementation`, `prepareCallHierarchy`, `incomingCalls`, `outgoingCalls`). |
| `project_activity` | Allow | Summarize recent work across sessions in the active Project. |

</div>

</div>

### `hya/multi-agent` & `hya/agent-channels` (Subagents & Team Mail)

See [Subagents & Workflows](../guide/subagents-and-workflows.md) for usage patterns.

<div class="docs-tabs" data-label="Subagent tools">

<div id="tools-team-discover" data-tab="Discover">

| Tool | Bundle | Default permission | What it does |
| --- | --- | --- | --- |
| `list_agents` | `hya/multi-agent` | Allow | List spawnable agent roles in the active catalog. |
| `search_agent` | `hya/multi-agent` | Allow | Search available agents by keyword. |

</div>

<div id="tools-team-delegate" data-tab="Delegate">

| Tool | Bundle | Default permission | What it does |
| --- | --- | --- | --- |
| `task` | `hya/multi-agent` | Allow | Spawn one or more resident child subagents in parallel (`tasks[]`, `wait?: boolean`). Restrict it with `Task(<agent>)` rules. |
| `wait` | `hya/multi-agent` | Allow | Wait for direct child subagents (`any` or `all`) or incoming channel mail. |
| `archive` | `hya/multi-agent` | Allow | Stop and archive a child subagent (revives automatically on follow-up mail). |
| `report` | `hya/multi-agent` | Allow *(subagents only)* | Submit a subagent's final report (`done` or `failed`) and end its turn. |

</div>

<div id="tools-team-channels" data-tab="Channels">

| Tool | Bundle | Default permission | What it does |
| --- | --- | --- | --- |
| `send` | `hya/agent-channels` | Allow | Send mail to a child DM, `^parent`, or a `#announce` channel (read history via `read channel://<id>?last=N`). |
| `list_channel` | `hya/agent-channels` | Allow | List visible channels, unread message counts, and direct-child heartbeats. |

</div>

</div>

### `hya/plan`, `hya/goal` & `hya/network`

<div class="docs-tabs" data-label="Planning and network tools">

<div id="tools-plan-planning-goals" data-tab="Planning & goals">

| Tool | Bundle | Default permission | What it does |
| --- | --- | --- | --- |
| `plan_exit` | `hya/plan` | Interactive *(alias `plan`)* | Show the user the full text of the required `plan` argument and ask for approval (auto-hidden in headless runs). In a `/plan` run, approval starts the implementation by the session's own agent. In a session that runs `hya-plan` itself, the tool cannot switch agents: switch with `/agent` after approving. In any other session, approval tells the agent to implement the plan. |
| `goal_complete` | `hya/goal` | Allow | Submit a completion report for the active goal. The tool acknowledges receipt. After the worker ends its turn, the reviewer checks the workspace against the goal and the latest report. Fails if the session has no active goal. |

</div>

<div id="tools-plan-network" data-tab="Network">

| Tool | Bundle | Default permission | What it does |
| --- | --- | --- | --- |
| `webfetch` | `hya/network` | Ask *(alias `fetch`)* | Fetch an HTTP(S) URL as `markdown`, `text`, or `html` (5 MiB cap; blocks loopback and private IPs by default). |
| `websearch` | `hya/network` | Ask *(alias `search`)* | Search the web via Exa (default) or Parallel. |

</div>

</div>

---

## Built-in agent roles

`hya/core-agents` sets `default_agent: hya-main`. Under `--bare` (when no bundle defines a default agent), the compiled-in `hya-bare` agent is used.

<div class="docs-tabs" data-label="Built-in agent roles">

<div id="tools-roles-main-agents" data-tab="Main agents">

| Agent ID | Source | Kind | Tool access | Purpose |
| --- | --- | --- | --- | --- |
| `hya-main` | `hya/core-agents` | Main *(default)* | Full toolset (`can_spawn: ["*"]`) | Everyday coding, debugging, refactoring, and delegating subtasks. |
| `hya-bare` | Core runtime | Main *(`--bare` default)* | Core `hya-bare` tools only | Minimal single-agent kernel mode with zero bundles. |
| `hya-plan` | `hya/plan` | Main | Read, search, web and `ask_user` tools + `plan_exit`; spawns only `hya-scout` | Explore code and draft an implementation plan for approval. |

</div>

<div id="tools-roles-subagents" data-tab="Subagents">

| Agent ID | Source | Kind | Tool access | Purpose |
| --- | --- | --- | --- | --- |
| `hya-task` | `hya/multi-agent` | Subagent *(default)* | Full toolset | Focused implementation, testing, or multi-step subtasks via `task`. |
| `hya-scout` | `hya/multi-agent` | Subagent | Read, search and web tools only | Fast parallel codebase search and inspection. |
| `hya-reviewer` | `hya/multi-agent` | Subagent | Read, search and web tools + `bash` and `job`; spawns only `hya-scout` | Code review and running test/lint commands without editing files. |

</div>

</div>

<details class="guide-detail">
<summary>Tool restrictions and inherited permissions</summary>

The restricted roles list the tools they may use, so a bundle installed later adds nothing to them. A subagent is also refused what its spawning session was refused, and, unless the spawning agent names it in `can_spawn`, every tool that agent was not given: `hya-plan` names only `hya-scout`, so a `hya-task` started from `hya-plan` cannot write, and neither can anything it starts. See [Agent tool views](../developers/bundles.md#agent-tool-views).

</details>

<details class="guide-detail">
<summary>Private agents used by built-in features</summary>

Internal private agents — `hya-title` in `hya/core-agents`, `hya-goal-guide` and `hya-goal-verifier` in `hya/goal`, and `hya-loop-verifier` in `hya/loop` — run automatically behind session titling, `hya goal`, and `hya loop`.

</details>

---

## Official bundle profiles

Choose an installation profile from the table below. For example, to install the minimal set, run

```sh
hya bundle install --profile minimal -y
```

Replace `minimal` with the desired profile name. Each built-in bundle can be enabled or disabled independently. See [Profiles & Bundles](../advanced/profiles-and-bundles.md).

### Profile comparison (`default` · `minimal` · `providers` · `tui`)

| Profile | Count | Included bundles |
| --- | ---: | --- |
| **`default`** | **21** | All 21 first-party bundles listed in [the catalog below](#all-21-bundles-in-default). |
| **`minimal`** | **11** | `hya/core-agents`, `hya/core-skills`, `hya/core-commands`, `hya/basic-tui-components`, `hya/provider-anthropic`, `hya/provider-google`, `hya/provider-openai`, `hya/provider-grok`, `hya/openai-oauth`, `hya/coding-extras`, `hya/workspace-files`. |
| **`providers`** | **5** | `hya/provider-anthropic`, `hya/provider-google`, `hya/provider-openai`, `hya/provider-grok`, `hya/openai-oauth`. |
| **`tui`** | **4** | `hya/core-agents`, `hya/core-skills`, `hya/core-commands`, `hya/basic-tui-components`. |

### All 21 bundles in `default`

<div class="docs-tabs" data-label="Default bundle catalog">

<div id="tools-catalog-workspace" data-tab="Workspace">

| Bundle ID | Runtime | What it provides |
| --- | --- | --- |
| `hya/coding-extras` | Native ABI v3 | `ls`, `glob`, `find`, `ask_user`, `lsp`, `project_activity`, plus post-edit formatter/LSP hooks. The `apply_patch` tool is switched off for now. |
| `hya/network` | Native ABI v3 | `webfetch` and `websearch` tools with SSRF protection and Exa/Parallel search. |
| `hya/compaction` | Native ABI v3 | Automatic 80% context window `Rewriter` (`shake` + `remote` summarization) before kernel `Rewrite`. |
| `hya/workspace-files` | Native ABI v3 | Workspace file search, Git diff/worktree APIs, and `references` directory mounts. |
| `hya/session-title` | Native ABI v3 | Automatic root session titling from the first prompt via `hya-title`. |
| `hya/direct-shell` | Native ABI v3 | Interactive `!<command>` user shell execution hook. |
| `hya/auto-review` | Native ABI v3 | [Auto permission mode](../guide/auto-review.md) uses a reviewer model to assess tool calls that would prompt you. Installing it does not select the mode. Switch with `/permissions Auto`. |

</div>

<div id="tools-catalog-agents" data-tab="Agents">

| Bundle ID | Runtime | What it provides |
| --- | --- | --- |
| `hya/multi-agent` | Native ABI v3 + TUI v2 | Subagent supervisor, `task`/`wait`/`report`/`archive`/`list_agents`/`search_agent`, `hya-task`/`hya-scout`/`hya-reviewer`, and `/subagents` UI panes. |
| `hya/agent-channels` | Native ABI v3 + static + TUI v2 | Team mailbox (`send`, `list_channel`), `channel://` URI handler, unread-mail steering hook, and mail status badge. |
| `hya/plan` | Native ABI v3 + TUI v2 | Read-only `hya-plan` agent, `plan_exit` approval tool, `/plan` command, and plan card renderer. |
| `hya/goal` | Native ABI v3 + TUI v2 | Autonomous `hya goal` driver, `goal_complete` tool, `hya-goal-verifier` reviewer agent, `/goal` command, and goal skills. |
| `hya/loop` | Native ABI v3 + TUI v2 | Autonomous `hya loop` (`--until` / `--while`) driver, `hya-loop-verifier` agent, planner, and `/loop` command. |

</div>

<div id="tools-catalog-core-ui" data-tab="Core & UI">

| Bundle ID | Runtime | What it provides |
| --- | --- | --- |
| `hya/core-agents` | Static | Default `hya-main` agent and private `hya-title` agent. |
| `hya/core-skills` | Static | Built-in `agent-bundle-authoring` and `secure-self-update` skills. |
| `hya/core-commands` | Static | Built-in `/init` and `/review` slash command templates. |
| `hya/basic-tui-components` | Static + TUI v2 | Projects, Sessions, Todos, Context, and Jobs TUI panels. |

</div>

<div id="tools-catalog-providers" data-tab="Providers">

| Bundle ID | Runtime | What it provides |
| --- | --- | --- |
| `hya/provider-anthropic` | JS (process) | Portable TypeScript Anthropic provider (`anthropic`, `claude-sdk`, `anthropic-sdk`): Claude Agent SDK subscription transport plus direct Anthropic Messages API & compatible gateways. |
| `hya/provider-openai` | Native ABI v3 | OpenAI Chat Completions & Responses provider codec (`openai`). |
| `hya/provider-google` | Native ABI v3 | Google Gemini API provider codec (`google`). |
| `hya/provider-grok` | Native ABI v3 | xAI Grok provider codec (`grok`). |
| `hya/openai-oauth` | Native ABI v3 | ChatGPT subscription OAuth provider and loopback sign-in flow (`chatgpt-plan`). |

</div>

</div>

Historical `hya/hashline` and `hya/workflow` releases remain in the registry, but Hya does not load them. `hya/hashline` is temporarily disabled. `hya/workflow` was replaced by [scripts](../guide/subagents-and-workflows.md#multi-stage-work-with-scripts).

---

## Optional and example bundles

Search the remote registry for optional packages.

```sh
hya bundle search --remote ""
```

Install a selected package with `hya bundle install <id> -y`. See [Authoring & Publishing Bundles](../developers/bundles.md).

<div class="docs-tabs" data-label="Optional and example bundles">

<div id="tools-optional-tools-agents" data-tab="Tools & agents">

| Bundle ID | Runtime | What it adds |
| --- | --- | --- |
| `hya-extra/zvec-grep` | Static | `zvec-grep` semantic code search MCP configuration and usage skill. |
| `hya-extra/scout` | Static | Read-only `scout` subagent combining `zvec-grep` with `read`, `grep`, and `glob`. |
| `hya-extra/orchestrator` | JS | `orchestrator` lead agent coordinating `orchestrator-scout`, `orchestrator-editor`, and `orchestrator-runner` via traced JS programs. |
| `hya-extra/disk-inspector` | JS + TUI v2 | Disk usage inspection backend API (`/info`) and custom `@hya/tui-sdk` v2 panel. |

</div>

<div id="tools-optional-models" data-tab="Models">

| Bundle ID | Runtime | What it adds |
| --- | --- | --- |
| `hya-extra/jev-model-router` | JS | `chat.params` hook classifying prompt difficulty via TypeSafe Jev to route models dynamically. |
| `hya-extra/model-fallback` | JS | `model.fallback` hook defining custom per-model failover chains before streaming begins. |
| `hya-extra/token-summary` | JS | `token-summary__token_summary` tool and `/usage` session API aggregating token spend across a team tree. |

</div>

<div id="tools-optional-examples" data-tab="Examples">

| Bundle ID | Runtime | What it adds |
| --- | --- | --- |
| `hya/cli-driver-example` | Native ABI v3 | Reference SDK example bundle demonstrating a CLI driver. |

</div>

</div>
