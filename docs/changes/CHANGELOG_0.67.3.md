# 0.67.3

## Steering

- **Correct a running turn without stopping it (#632).** `/steer <message>` in the TUI delivers a correction into the turn that is running. ACP editors use `_session/steering`, and other clients use `Turn.SteerTurn` over HTTP or gRPC, or `Sdk::steer_turn` in the Rust client. Steering interrupts thinking and streaming. A tool that has already started keeps running in the background, and the agent is told in the same turn when it finishes; the `job` tool lists, waits for and stops such executions. Enter still queues a follow-up for the next turn, and `Esc` still stops the turn. A daemon that supports steering lists `steering` in `capabilities` of `GET /v2/health`.
- **Send a prompt or a steer at most once (#632).** An optional `clientMessageId` on `CreateTurn` and `SteerTurn` names one input. Repeating the same key returns the original receipt instead of delivering the input again.
- **Tool calls that cannot start no longer wait for other calls (#632).** A call to an unknown tool, with rejected input, blocked by a hook or refused permission returns its error at once. Calls that declare conflicting targets are now ordered across sessions and workspace roots.

## Agents and tools

- **Subagents stay within the limits of the session that spawned them (#631).** A spawned session is refused every tool its spawner was refused, through every generation, unless the spawning agent names the child's agent in `can_spawn`. Before, a read-only agent such as `hya-plan` could spawn `hya-task`, and the child could write files.
- **Allow lists name tools as the agent sees them (#631).** `allow: harness:tool/<name>` selects the tool that answers to `<name>`, also when a plugin has taken over a builtin's name. `harness:skill/*` selects every skill only for an agent that keeps the `skill` tool; otherwise it selects the skills of the agent's own bundle. A view that gives one name to two tools is now a manifest error.
- **Every turn runs as the session's own agent (#631, #635).** `RunTurn` rejects a request that names another agent with `INVALID_ARGUMENT`, and a `!` shell turn ignores `ShellTurn.agent`. Hooks, admission and the tool view of a shell turn are those of the session's agent.

## Bundles and SDK

- **Let native bundles call each other through the host (#604, #630).** With hya-bus, a bundle discovers and invokes an operation by its contract, without knowing which bundle provides it. The host picks a provider from the session's catalog and checks the policy on every call. Routes are closed until a policy file grants them. See `docs/developers/hya-bus.md`.
- **The SDK has its own version and releases (#629, #632).** The Hya SDK is released from `sdk-v*` tags, independent of host versions, with signed Native, tools, TUI and Rust client archives. This tree carries SDK 2.0.0: 1.0.0 is the first independent SDK, and 2.0.0 adds the steering calls to the Rust client. See `sdk/CHANGELOG.md` for the migration.
- **`hya/hashline` is switched off for now (#629).** The Hashline override of the file tools is disabled, also where it is already installed, and the built-in `read`, `edit` and `write` are used instead. Its record and history stay in place.
- **Install bundles from one catalog file (#633).** `hya bundle install --registry <url>/registry.json --profile default` reads a registry's index, manifests and profiles from a single signed file. `hya bundle mirror --bundle <id>@<version>` exports pinned versions as an offline mirror. The official bundles are now also built in this repository under `bundle/`. The default registry is unchanged.

The `/goal`, `/loop` and `/plan` commands and the goal reviewer described in the documentation need the next official bundle release.
