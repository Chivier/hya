# Auto permission mode

Use **Auto** to let Hya decide tool requests that would otherwise prompt you.
A reviewer model assesses the action against your instructions. The bundle
checks the assessment and makes the decision. If it rejects a call, the
agent receives the reason and can try another approach.

**Auto can approve unwanted actions or reject legitimate ones.** For example,
a reviewer can mistake a request for a price quote for permission to place
an order. Allowed tools run with your operating system permissions. Keep
sensitive operations behind explicit [deny rules](projects-and-permissions.md)
and use an isolated environment for untrusted work.

## Enable Auto

The `default` bundle profile includes `hya/auto-review`. It adds an option to
the permission picker and leaves the current mode unchanged. `hya update` does
not add it to an existing installation. To add it there, or to a smaller
profile, run:

```sh
hya bundle install hya/auto-review -y
```

If you built the bundle locally, install the path to its `.hyabundle` archive
instead of the registry ID.

- **Terminal or browser:** Open `/permissions` and choose **Auto**, or run
  `/permissions Auto`. To switch back, run `/permissions default`.
- **Headless:** Pass `--permission-mode Auto` to `hya exec`. Do not combine
  this flag with `--yolo`.
- **Every new session:** Set `default_mode = "Auto"` in `permissions.toml`.

```sh
hya exec --permission-mode Auto --json "Fix the failing parser tests"
```

Auto requires Hya 0.68.4 or later, which provides the CatalogReader revision 3
that identifies the active configuration, permissions and model files. Upgrade
the host if the bundle reports an unsupported interface.

Both commands accept `Auto`, `auto` and the full mode ID
`hya/auto-review/auto`. Hya records the full ID in the session.
[Checkout trust and explicit rules](projects-and-permissions.md) still apply.
An existing grant or an `allow` rule can permit a call before it reaches Auto.
Starting a subagent never prompts, so Auto reviews what a subagent does and not
the start. Add `ask = ["Task"]` to [permissions.toml](../reference/configuration.md#user-local-permissions-and-project-trust)
to have Auto review the instructions of each subagent too.

## Choose a reviewer

By default, Auto follows the session model. To use a separate reviewer,
choose a configured `provider/model` without an effort suffix from
`hya model list` and add the bundle table below to
`~/.config/hya/config.toml`. The permission picker only
switches modes.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3

[bundles."hya/auto-review"]
model = "deepseek/deepseek-flash"
```

**Check the provider before enabling Auto.** Review requests can include your
messages, recent assistant text, excerpts of tool inputs and outputs, the
working directory, trusted destinations and the proposed tool arguments.
Choosing a different provider sends this context to that provider as well.
Reviews can incur additional model charges.

| Setting | Default | Effect |
| --- | --- | --- |
| `model` | Current session model | Pins a reviewer independently of the main model. Omit the key to follow the session again. |
| `timeout_secs` | `90` | Positive integer deadline in seconds shared by all attempts for one review. |
| `trusted_destinations` | `[]` | List of destinations you control, such as `["github.com/acme"]`. The reviewer must identify the destination as trusted and the action text must contain a configured entry. Matching uses case-insensitive substrings. Avoid broad entries. |

## How Auto decides

1. **Local checks.** Auto can allow ordinary project edits without a model.
   Edits to protected paths such as Git hooks, CI files and `AGENTS.md` need
   review. Direct edits to Hya's active configuration, permissions and model
   files require a person, even inside the project. This includes paths
   selected by `--config`, profiles or environment variables. Auto also protects
   the active profile and its parents, the user's `tool-priority.toml` and
   the Auto bundle's own `bundles/hya/auto-review.toml`. Before each decision
   the host checks for changes to profile inheritance and file locations,
   keeping the startup files protected too. Headless runs decline these edits.
   Auto rejects incomplete arguments and commands that
   target Hya's own permissions, configuration, bundles or credentials.
2. **Quick assessment.** When the user messages fit the review budget and
   there are no mandatory risk categories, Auto asks for a short assessment.
   Only a narrowly scoped, low-risk action with sufficient authorization
   and a valid user message reference can pass at this stage.
3. **Detailed assessment.** Other actions go through a full review, including
   any required checks for outgoing data, credential access, destructive
   actions and lasting security changes. The bundle validates the response
   and applies its denial rules. It rejects critical risks. High-risk actions
   require narrow scope and at least medium authorization.

Auto selects reasoning effort internally. For OpenAI Chat Completions
endpoints that require an explicit switch to disable thinking, see
[`disable_thinking_on_off` in the provider settings](../reference/configuration.md#provider-and-model-declarations-modelstoml).

The reviewer sees a bounded transcript and cannot inspect files independently.
It can mistake messages supplied under the user role for instructions you
typed yourself. A valid citation alone cannot establish your intent.

## Inspect a rejected call

Use `hya exec --json` to inspect `review_recorded` extension events from
`hya/auto-review`. Look for the route and, for model reviews, the verdict,
decision rule, rationale, latency and token usage.

A review can make up to three attempts in total, including the quick assessment
and any retries. If the deadline expires or no valid assessment arrives, Auto
rejects the call. Within a turn, three consecutive review denials, ten denials
in the last fifty reviews, or three consecutive review failures interrupt the
turn. A new turn resets the counters. For automation, check the event's `trip`
field because an interrupted run can still exit with status zero.
