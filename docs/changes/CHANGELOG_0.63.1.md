# 0.63.1

Brings `hya acp` to ACP schema 1.24: editors can rename, archive, and inspect sessions, sign in from a terminal, add per-session instructions and workspace roots, follow live compaction, and receive model refusals as `stopReason: "refusal"`. Sessions now record their cost, with LiteLLM as a last-resort price source.

## Breaking changes

- **`SummarizeSession` removed (#414, #422).** The `hya.v2` RPC `SummarizeSession` (`POST /v2/sessions/{session}/summarize`) is gone; use `CompactSession`.

## Features

- **ACP schema 1.24 (#411, #418).** `hya acp` pins ACP 5.8.0. Editors can rename, archive, and inspect sessions, check provider authentication without receiving credentials, preview and set initial session options, and read the billed token usage of a completed prompt.
- **Model refusals (#415, #419).** A refused reply finishes the turn instead of failing it. Native ABI v3 adds `FINISH_REASON_REFUSAL = 6`; the built-in chat-completions provider keeps `delta.refusal` text and maps `content_filter` to a refusal, pending tool calls of the refused round do not run, and refused turns stay out of model context. ACP answers with `stopReason: "refusal"`, and the TUI shows a ready status with a refusal notice.
- **Per-session instructions (#417, #420).** Editors can append instructions to the system prompt of one session. They are stored as a session event, apply from the next turn, survive load, resume, and fork, and are not inherited by subagents. `/status` shows their size and first line.
- **Per-session workspace roots (#416, #423).** ACP `additionalDirectories` become durable session roots (`Event::SessionRootsSet`). Tools and permissions see them after the workdir and Project roots; child sessions inherit them from their root session. An "always" grant under a session-only root stays in that session. Session roots never load project bundles, `AGENTS.md`, or project config.
- **Live compaction progress (#414, #422).** Automatic, manual, and bundle-driven compactions publish one live start and end frame. `hya acp` reports them as `compaction_update` to clients that advertise `session.compaction`, and the TUI shows "Compacting context…".
- **ACP terminal sign-in and editor gaps (#412, #421).** Editors that advertise `auth.terminal` get a sign-in method per configured provider without credentials, backed by the new `hya acp --login <PROVIDER>`. Clients that advertise `plan` receive `plan_update` and `plan_removed` with a stable plan id. Built-in tools map to more specific ACP tool kinds, requests that address subagent child sessions are rejected, and a pending permission request or question is withdrawn when it is resolved elsewhere or the turn ends.
- **Session cost (#413, #424).** Each provider call, side calls included, is priced when its usage is recorded and the USD cost is stored in the event, so replay never re-prices history. Sessions report their own cost and a total that includes descendants; an unknown price stays unknown and marks the total partial. LiteLLM's price file is the last price source (`catalog.litellm`, default `true`). The cost appears in `hya.v2` (`TokensRecorded.cost`, `SessionInfo.own_cost` / `total_cost`), ACP `usage_update.cost`, the TUI status bar, and `/status`.

## Internal

- **Faster release publishing (#409).** Same-repo `release`-labelled PRs and unreleased `main` commits pre-stage verified platform archives, ABI v3 SDKs, and conformance kits, so a tag push restores, signs, and publishes them, with a full build as fallback. Release staging runs in parallel and skips `bun install` for runtimes without dependencies.
