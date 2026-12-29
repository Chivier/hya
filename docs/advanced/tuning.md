# Concurrency, Limits & Diagnostics

Check the health of your Hya server, identify which limit is affecting a workload, and adjust the settings for your machine.

| What you notice | Where to start |
| --- | --- |
| Hya fails to start or a bundle is inactive | [Check the environment](#cli-environment-check-hya-doctor) with `hya doctor`. |
| A script cannot reach the daemon | [Probe the running server](#daemon-liveness-probe-v2health). |
| Local requests queue or return `429 overloaded` | Check [concurrency limits](#default-admission-pools-by-session-depth) and memory pressure. |
| Idle projects use too much memory | [Tune the caches](#tune-memory) for your workload. |
| A turn reports `store is degraded` | Check [SQLite write progress](#storage-stalls-and-durability). |

## 1. What Hya bounds out of the box

Hya reserves separate capacity for main sessions, subagents, and interactive controls. A burst of subagent work can queue without occupying the slots reserved for your main chat.

| Resource | Default | What happens at the limit |
| --- | --- | --- |
| Interactive requests | 32 reserved slots | Cancellation, permission replies, and mode switches use dedicated HTTP and gRPC capacity and a separate SQLite lane. |
| Session projection cache | 1.5 GiB | Hya evicts the least recently used idle sessions first. Committed snapshots can move to disk. |
| Catalog cache | 1,024 directories and 32 projects | Idle entries become eligible for eviction after 30 minutes. Evicting a project also stops its idle helper processes. |
| SQLite write-ahead log (WAL) | 256 MiB ceiling | Hya runs passive checkpoints every 32 MiB to limit growth. |

**If new turns return `429 overloaded`**, check how many sessions are still active. When pinned sessions exceed 90% of the projection cache budget, Hya can reject new turns until memory pressure drops. The corresponding gRPC status is `RESOURCE_EXHAUSTED`.

### Default admission pools by session depth

Each array in `[admission]` follows the same order. Depth 0 covers main sessions, depth 1 covers direct [subagents](../guide/subagents-and-workflows.md), and depth 2 covers their children. Hya sizes the child pools using the logical CPUs available to the daemon.

| Resource | Depth 0 (Root) | Depth 1 (Subagents) | Depth 2 (Grandchildren) |
| --- | ---: | ---: | ---: |
| **Provider streams** | `64` | `clamp(16 × CPUs, 200, 256)` | `clamp(8 × CPUs, 64, 128)` |
| **Turn steps** | `128` | `clamp(24 × CPUs, 400, 512)` | `clamp(12 × CPUs, 128, 256)` |
| **Concurrent leaf tools** | `128` | `clamp(24 × CPUs, 400, 512)` | `clamp(16 × CPUs, 128, 256)` |

A session can run up to **32** leaf tools concurrently. Read-only calls and independent edits can run in parallel. Writes to overlapping paths run in sequence.

<details class="guide-detail">
<summary>Read the CPU formulas with an eight-CPU example</summary>

`clamp(x, min, max)` keeps the calculated value between the lower and upper limits. With eight logical CPUs, depth 1 starts at `16 × 8 = 128` provider streams. The lower bound raises that to 200.

| Resource | Depth 0 | Depth 1 | Depth 2 |
| --- | --- | --- | --- |
| Provider streams | 64 | 200 | 64 |
| Turn steps | 128 | 400 | 128 |
| Leaf tools | 128 | 400 | 128 |

</details>

<details class="guide-detail">
<summary>Queue capacity and wait deadlines</summary>

The default queue capacity is 4,096 waiting requests per pool at each depth. A full queue rejects new work. Set `queue_capacity = 0` to reject immediately when no slot is available.

At the default `wait_timeout_ms = 30000`, a root request can wait for 30 seconds. Queued subagents at depths 1 and 2 can wait until admitted or cancelled. A value other than 30,000 applies the deadline at every depth.

</details>

### Storage stalls and durability

If the SQLite writer makes no commit progress for **two seconds**, Hya marks the store as degraded. Check whether a backup or an open SQLite transaction holds the write lock. The writer retries in the background and recovers when writes resume and the queue drains.

**A permanent fault halts the writer.** If the database was moved, replaced, or deleted, or a commit's outcome is unknown, every write fails immediately. Check the reported reason before continuing.

<details class="guide-detail">
<summary>Which writes wait, continue, or fail during a stall?</summary>

| Write type | During a temporary stall |
| --- | --- |
| Streamed messages, ordinary tool results, and usage records | Hya acknowledges them in memory and flushes them to disk in order after recovery. |
| Tool calls in a turn without a bundle session fence | Hya waits for the commit before running tools. Cancellation or a 10-second deadline ends the wait. |
| Fenced commits, permission decisions, authorized results, bundle claims and state changes, and administrative transactions | The write fails immediately with `store is degraded: <reason>`. |

An in-flight commit can still succeed while blocked on a lock. Hya waits for that attempt to finish before reporting cancellation or failure. This can take up to two additional seconds.

</details>

<details class="guide-detail">
<summary>How to read storage messages at exit</summary>

When a command owns the store, Hya waits up to 30 seconds at exit for queued writes to reach disk. Check standard error for the outcome.

| Message fragment | Meaning |
| --- | --- |
| `recovered after storage fault` | All events reached disk. |
| `unpersisted at exit` | Some events remained in memory. The message gives the store path, event count, byte count including blobs, and reason. |

</details>

## 2. When and how to tune `config.toml`

Start with the defaults. If you see a recurring bottleneck, change one setting at a time in `~/.config/hya/config.toml`. The values below are **examples**. Merge the relevant entries into existing sections.

<div class="docs-tabs" data-label="Tuning scenario">

<div id="tune-memory" data-tab="Low memory">

On a small VM, reduce the session cache to 512 MiB and retain fewer idle projects. This example makes idle entries eligible for eviction after 10 minutes.

```toml
# Place this key before the first TOML section.
projection_cache_budget_bytes = 536870912

[catalog_scopes]
directory_max = 512
project_max = 16
idle_ttl_secs = 600
```

A smaller cache leaves less room for active sessions. If you already see cache-related rejections, check active memory use before lowering the budget.

</div>

<div id="tune-ci" data-tab="Shared CI">

For many independent root sessions, this example doubles the default root stream and step limits. Each array sets all three depths, replacing automatic sizing for that resource. Keep `steps` at least as large as `streams` at each depth.

```toml
[admission]
streams = [128, 256, 128]
steps = [256, 512, 256]
tools = [128, 512, 256]
session_tools = 32
queue_capacity = 4096
wait_timeout_ms = 30000
```

Check that your host and model provider can handle the additional requests before raising these limits.

</div>

<div id="tune-queue" data-tab="No queue">

Use this setting when the caller can handle an immediate rejection. Existing work keeps its slots. A new request that would need to queue receives an overload error.

```toml
[admission]
queue_capacity = 0
```

If callers should wait for a shorter period instead, keep a positive queue capacity and adjust `wait_timeout_ms`. A non-default timeout also applies to subagents.

</div>

</div>

Keep `[admission]` in the base configuration because it applies to the daemon process. You can override `projection_cache_budget_bytes` and `[catalog_scopes]` in a [configuration profile](profiles-and-bundles.md#configuration-profiles-profilestoml).

### Validate and apply changes

Check the configuration and inspect the effective values before restarting the affected daemon.

```sh
hya config validate
hya config show --effective
```

If validation succeeds, restart the server and check its status. For a named profile, put `--profile <name>` before each subcommand.

```sh
hya server restart
hya server status
```

### Tuning reference

<div class="docs-tabs" data-label="Limit reference">

<div id="limits-cache" data-tab="Caches">

| Key | Default | What it controls |
| --- | --- | --- |
| `projection_cache_budget_bytes` | `1610612736` (1.5 GiB) | Positive integer byte budget for in-memory session projections. |
| `catalog_scopes.directory_max` | `1024` | Max cached Directory overlays (`0` reclaims idle entries on every sweep). |
| `catalog_scopes.project_max` | `32` | Maximum cached Project overlays. Evicting an idle Project stops its sidecar plugins. |
| `catalog_scopes.idle_ttl_secs` | `1800` | Seconds after the last active session before an overlay becomes eligible for eviction. |
| `catalog_scopes.max` | Unset | Fallback capacity for a tier without an explicit limit. |

</div>

<div id="limits-admission" data-tab="Concurrency">

The first three defaults come from the [depth table](#default-admission-pools-by-session-depth).

| Key | Default | What it controls |
| --- | --- | --- |
| `admission.streams` | CPU-scaled | 3-element array `[d0, d1, d2]` of concurrent upstream model streams. |
| `admission.steps` | CPU-scaled | 3-element array `[d0, d1, d2]` of concurrent turn steps (set ≥ `streams` at each depth). |
| `admission.tools` | CPU-scaled | 3-element array `[d0, d1, d2]` of concurrent leaf tool executions. |
| `admission.session_tools` | `32` | Max concurrent leaf tools within a single session. |
| `admission.queue_capacity` | `4096` | Waiting slots per depth per resource pool (`0` fails fast with `overloaded`). |
| `admission.wait_timeout_ms` | `30000` | Queue wait in milliseconds. The default limits root requests only. Other values apply at every depth. |

</div>

<div id="limits-timeouts" data-tab="Tool timeouts">

These timeouts apply to individual requests after a tool starts. For the time spent waiting for a slot, see [concurrency settings](#limits-admission).

| Key | Default | What it controls |
| --- | --- | --- |
| `mcp.<server>.timeout_ms` | `30000` | Per-request timeout in ms for an MCP server (up to 64 concurrent calls per connection). |
| `plugins.<id>.timeout_ms` | `30000` | Per-request timeout in ms for a JSON-RPC sidecar plugin. |

</div>

</div>

## 3. Health checks & diagnostics

Use `hya doctor` to check the local installation and `/v2/health` to check whether a running daemon is responding.

### CLI environment check (`hya doctor`)

Hya checks configuration, credential storage and OAuth expiry, bundle commands, the session database and daemon, and Bun frontend assets.

<div class="docs-tabs" data-label="Doctor output">

<div id="doctor-terminal" data-tab="Terminal">

Run the diagnostic report and read the hint for each failing check.

```sh
hya doctor
```

</div>

<div id="doctor-json" data-tab="JSON">

Use machine-readable output in monitoring scripts and check the process exit status.

```sh
hya doctor --json
```

</div>

</div>

| Exit code | Meaning |
| --- | --- |
| `0` | All required checks passed. Inactive bundles may still appear with a reason. |
| `1` | A check failed. Read the associated hint before retrying. |

### Daemon liveness probe (`/v2/health`)

Choose the endpoint your monitoring client uses. A healthy HTTP endpoint returns `200` and a body such as `{"ok":true,"version":"..."}`. Once graceful shutdown starts, the server reports `unavailable`.

<div class="docs-tabs" data-label="Daemon health check">

<div id="health-local" data-tab="Local daemon">

Find the detached daemon's address with `hya server status --json`. This example uses `jq` to extract the URL.

```sh
curl -fsS "$(hya server status --json | jq -r .url)/v2/health"
```

</div>

<div id="health-port" data-tab="Fixed port">

For a [foreground server](daemon-and-relay.md#server-foreground), replace the example port with the one configured by `--bind`.

```sh
curl -fsS http://127.0.0.1:8080/v2/health
```

</div>

<div id="health-grpc" data-tab="gRPC">

Call `hya.v2.Process/GetHealth` on the server's gRPC endpoint. Use the same host and port as the Hya server. See [Protocol & SDK](../developers/protocol-and-sdk.md) for client integration.

</div>

</div>

<details class="guide-detail">
<summary>Investigate a failed probe or repeated overload errors</summary>

Check the daemon status and configuration first.

```sh
hya server status
hya config validate
```

Follow the server log while reproducing the problem. Press **Ctrl+C** to stop following the log.

```sh
hya server logs -f
```

For `429 overloaded`, compare [pool limits](#default-admission-pools-by-session-depth) and active cache usage before increasing concurrency. For startup failures, see [Troubleshooting](../reference/troubleshooting.md).

</details>

See the [Configuration Reference](../reference/configuration.md#admission) for supported values and validation rules.
