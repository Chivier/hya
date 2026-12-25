# 0.68.0

## Breaking changes

- **Two bundles can provide the same tool (#659).** They no longer conflict. The first available provider serves the name: project bundles before global ones, bundles before the built-in tool, and later installed bundles before earlier ones. After the upgrade, a tool that several bundles provide can therefore come from a different one. `hya bus conflicts` lists these tools.
- **Bundles can always call each other (#659).** `$HYA_BUS_POLICY` and `$HYA_BUS_DRIVER_POLICY` no longer have any effect. If you used them to restrict calls between bundles, remove the bundles you do not trust. Permission prompts for tools, project trust and the limits of agents are unchanged.
- **`hya exec` does not wait for processes that a finished background job left behind (#669).** Do not put `&` inside a background command if you need its result.

## Choose which bundle serves a tool

- **Set the order (#660).** Use `hya bus priority <tool> <provider>...`, `/bus` in the TUI or `tool-priority.toml` next to `config.toml`. The change applies without a restart. If the first provider is disabled, removed or cannot start, the next one serves.
- **Set it per project (#665).** `hya bus priority --project` saves the order in `<project>/.hya/tool-priority.toml`. It applies only while you fully trust the project.
- **Inspect the bus (#660).** `hya bus tree`, `hya bus inspect` and `/bus` show the tools, APIs and hooks that bundles provide, and which provider is active.

## Background jobs and undo

- **Finish a job when its shell exits (#669).** Processes it left running are listed in the notice, and `job stop`, a timeout or shutdown still ends them. Before, the job stayed open until they ended.
- **See why a job was killed (#669).** The notice reports the signal and says when the system likely ran out of memory.
- **Keep files that leftover processes may have written (#669).** `/undo` skips such a file and says so, instead of overwriting it.

## Prompts and tool output

- **Reuse more of the provider's prompt cache (#669).** The start of the prompt stays the same between requests.
- **Predictable previews of long output (#669).** Foreground Bash results and text-only MCP results over 8 KiB show up to the first 3 KiB and the last 5 KiB, with an `artifact://` handle for the full text. Hya no longer picks lines from the middle, so search the artifact for them.
- **Find tools in Code Mode scripts (#661).** Scripts look tools up with `tools.search` and can run calls at the same time with `tools.call_async`. A loop that forgets `await` stops before it fills the memory.

## Fixes

- Open ACP sessions when an MCP server asks for a sign-in (HTTP 401 or 403). The server is skipped and named in the daemon log (#664).
- Remove a question from the screen as soon as its tool call is cancelled (#645).
- Show staged files in the diff of a repository without commits (#641).
- Keep a configuration table when you replace its content with an empty one (#643).
- Notice bundles that another process installs while the daemon runs (#659).

## Bundle authors

- [Hya SDK 4.0.0](https://github.com/chrono-foundry/hya/releases/tag/sdk-v4.0.0) adds unified mounts, `invoke_next` and streams between bundles. Bundles built with SDK 1 and 2 keep loading. See the [SDK changelog](https://github.com/chrono-foundry/hya/blob/sdk-v4.0.0/sdk/CHANGELOG.md) for the migration.

## Until the next official bundle release

The official bundles are released separately and do not change with this version. These improvements of #669 need the next bundle release:

- Compaction rewrites earlier history less often.
- The Anthropic adapter replays earlier signed thinking only when the request allows it.
- The Google, OpenAI and Grok adapters keep a pinned `@version` of a model.
