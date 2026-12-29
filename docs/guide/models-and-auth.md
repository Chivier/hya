# Models, Providers & Auth

Manage credentials, switch between accounts, and choose how Hya routes requests when a model is unavailable.

Setting up Hya for the first time? [Connect a model](../getting-started/connect-a-model.md) walks through the provider form, model picker, and first response. To bring settings from Claude Code, Codex, or Pi, [preview a migration](migrating-to-hya.md) with `hya migrate --dry-run`.

## Manage providers

A **provider** defines where requests go. An **account** supplies credentials for that provider. A **model** is the target you select for a session.

<div class="docs-tabs" data-label="Provider management">

<div id="quick-setup" data-tab="In Hya">

**Inspect an existing connection.** Enter `/key` and highlight a provider. Changes apply immediately.

| Task | Action |
| --- | --- |
| Refresh the provider's model list | Press **`r`**. |
| Replace a key | Check the provider name, then press **`k`**. |
| Test a model | Press **Enter** on the provider, highlight a model, then press **`t`**. |
| Switch the current session | Return to chat and run `/model`. |

A test sends a short request and may incur charges. A successful response confirms basic inference. Tool support depends on the model and endpoint.

</div>

<div id="sign-in-from-your-terminal" data-tab="Terminal">

**Inspect the catalog before changing credentials.** Run these commands in your shell.

```sh
hya provider list
hya auth list
hya model list --refresh
```

Run `hya auth login` to see the sign-in methods enabled by your bundles. For a new endpoint, follow [Custom API setup](../getting-started/connect-a-model.md#custom-api). Use `hya provider add` to choose the provider name yourself and test discovery.

Hya gives a custom provider a name based on its host. For example, `https://api.example.com/v1` becomes `example`, then `example-2` if the name is taken. Hya saves the endpoint in `models.toml` and the key in `auth.json`.

</div>

<div id="api-key-stdin" data-tab="Scripts">

**Read a key from standard input.** For automation, supply the secret through your environment and pass it to the login command.

```sh
printf '%s\n' "$ANTHROPIC_API_KEY" | hya auth login anthropic --api-key-stdin
```

This saves the key for the named provider. To keep two keys, add the second as a separate account with `--new` and a distinct label. For an environment reference that stays in the configuration, see [Declarative accounts](#declarative-accounts).

</div>

</div>

<a id="sign-in-with-a-subscription-claude-chatgpt-or-grok"></a>

## Account sign-in

Choose the service that manages your subscription. The available flows depend on the bundles enabled in Hya.

<div class="docs-tabs" data-label="Sign-in service">

<div id="claude-plan" data-tab="Claude">

**Claude Pro, Max, Team, or Enterprise.** Use `claude-plan` to let Hya store and refresh the OAuth tokens in `auth.json` for the Claude Agent SDK.

```sh
hya auth login anthropic --oauth claude-plan
```

To reuse a Claude Code CLI login, sign in through that CLI and refresh Hya's catalog.

```sh
claude auth login
hya model list --refresh
```

</div>

<div id="chatgpt-plan" data-tab="ChatGPT">

**ChatGPT Plus, Pro, or Team.** Install the official OAuth bundle if it is missing, then start browser sign-in.

```sh
hya bundle install hya/openai-oauth
hya auth login chatgpt --oauth chatgpt-plan
```

If another protocol uses the provider name `chatgpt`, Hya suggests a numbered name such as `chatgpt-2`.

</div>

<div id="grok-build" data-tab="Grok">

**SuperGrok or Grok Build.** Start the browser flow for the Grok provider.

```sh
hya auth login grok --oauth grok-build
```

</div>

<div id="provider-cli" data-tab="Provider CLI">

**Services with their own login.** Select the service by name in `hya auth login`. For example, with the `anyin233/agy` bundle enabled, choose **agy**. Hya checks for models through the Antigravity CLI.

If prompted, run these commands in another terminal.

```sh
agy login
agy login --status
agy models
```

Return to Hya and press **Enter** to retry or **q** to cancel. Hya reuses the CLI session. For bundles that manage their own address and accept an optional key, press **Enter** at the key prompt to skip it.

</div>

</div>

Run `hya auth list` to check the result. An asterisk marks the active account.

<details>
<summary>Browser callbacks and manual sign-in</summary>

Add `--browser` to open the login URL automatically. For headless sign-in, use `--no-browser` with a provider that supports manual login, such as `claude-plan`. Paste the complete `code#state` value or the full callback URL with both `code` and `state` from the current login. Hya requires the returned state to match the login it started.

Graphical clients run the same sign-in flows inside `hya server` through its sign-in API (see [Provider Setup & Sign-in](../developers/protocol-and-sdk.md#provider-setup--sign-in-catalog-auth)): the server waits for the browser callback or asks the client for the pasted code, and the client opens the page.

</details>

<details>
<summary>How OAuth chooses the provider and endpoint</summary>

An OAuth login creates a missing `[providers.<id>]` entry in `models.toml`. Hya leaves an existing entry intact and prints a warning if its `kind` differs from the login's protocol. An explicit `--base-url` takes precedence over the account's saved endpoint override. If neither applies and the provider uses a different endpoint from the OAuth flow, Hya saves the flow's endpoint on the account. Otherwise, the account inherits the provider's endpoint.

</details>

## Multiple accounts per provider

You can store multiple API-key or OAuth accounts under a single provider—each with an optional human-readable label (`[a-z0-9][a-z0-9_-]*`, not all digits) and optional relay `base_url`.

<div class="docs-tabs" data-label="Account management">

<div id="switch-accounts" data-tab="Switch accounts">

**Choose the active account.** List the accounts, then use the label or numeric ID shown for your provider.

```sh
hya auth list
hya auth use anthropic relay-us
```

For example, `hya auth use chatgpt 2` selects account 2. To sign out of it, run `hya auth logout chatgpt 2`. Add `--forget` only if you want to remove the saved account slot.

</div>

<div id="add-accounts" data-tab="Add a key">

**Keep work and relay credentials separate.** The second command adds a new account with its own endpoint. Replace the example URL with a trusted endpoint before running it.

```sh
# Add a labeled primary key
printf '%s\n' "$ANTHROPIC_WORK_KEY" | hya auth login anthropic --label work --api-key-stdin

# Add a second API-key account on a custom relay without overwriting the first
printf '%s\n' "$ANTHROPIC_RELAY_KEY" | hya auth login anthropic --new --label relay-us --base-url https://relay-us.example.com/v1 --api-key-stdin
```

</div>

<div id="declarative-accounts" data-tab="Configuration">

**Declare accounts in `models.toml`.** For CI, reference environment variables supplied to the Hya server.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

[providers.anthropic.accounts.ci-backup]
api_key = "{env:ANTHROPIC_BACKUP_KEY}"

[providers.anthropic.accounts.relay-eu]
base_url = "https://eu-relay.example.com/v1"
api_key = "{env:ANTHROPIC_EU_KEY}"
headers = { X-Region = "eu-west" }
```

</div>

</div>

<details>
<summary>Account failover and native bundle trust</summary>

Saved accounts in `auth.json` and declarative `models.toml` accounts share one per-provider candidate list, with secrets and arbitrary endpoints kept out of the ABI v3 RPC payloads (`host.ProviderAccounts`, `provider.select_account`, `provider.attempt`, and `model.fallback`). Native ABI v3 bundles can subscribe to `provider.select_account` and `provider.attempt` to implement same-model Tier-1 account failover before Hya falls through to `[roles]` cross-model failover. Note that installed native ABI v3 bundles run in-process inside the Hya daemon's OS security boundary, so only install native bundles you trust—the zero-secret and no-arbitrary-URL guarantees scope the ABI v3 RPC interface payloads.

</details>

## Provider configuration

<div class="docs-tabs" data-label="Provider configuration">

<div id="other-ways-to-add-a-provider" data-tab="Protocols">

**Match the protocol to the endpoint.** The built-in `openai` preset uses Chat Completions. Choose `openai-response` for the Responses API, even if the two APIs share a base URL.

| Protocol (`kind`) | When to pick it | Typical `base_url` |
| --- | --- | --- |
| `anthropic` | Anthropic Claude API, Claude subscription (via Claude Code CLI), and compatible gateways | `https://api.anthropic.com/v1` |
| `openai-response` | OpenAI Responses API (`gpt-5`, reasoning & native compaction) | `https://api.openai.com/v1` |
| `openai` | OpenAI Chat Completions (OpenRouter, Ollama, vLLM, LM Studio, DeepSeek) | `https://openrouter.ai/api/v1` or `http://127.0.0.1:11434/v1` |
| `google` | Google Gemini API | `https://generativelanguage.googleapis.com/v1beta` |

Built-in preset IDs—`anthropic`, `openai`, `google`, `openrouter`, `grok`, `ollama`, and `lmstudio`—already know their default protocol, base URL, and standard environment variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `XAI_API_KEY`).

</div>

<div id="local-servers--custom-models-modelstoml" data-tab="Local models">

**Configure a local server or override model metadata.** In `~/.config/hya/models.toml`, include only the provider sections you need. Keep a single top-level `schema_version` entry.

```toml
#:schema https://hya.ed-aisys.com/schema/v3/models.json
schema_version = 1

# Preset IDs need no URL—Hya auto-discovers local models on 127.0.0.1:11434
[providers.ollama]

# Custom OpenAI-compatible server (vLLM, LiteLLM, or internal gateway)
[providers.vllm]
kind = "openai"
base_url = "http://127.0.0.1:8000/v1"
api_key = "{env:VLLM_API_KEY}"
compat = { reasoning_field = "reasoning_content", require_reasoning_replay = true }

[providers.vllm.models."Qwen/Qwen3-Coder-30B"]
name = "Qwen3 Coder 30B (Local)"
limit = { context = 131072, output = 16384 }
reasoning = { default = "medium", variants = ["low", "medium", "high"] }
```

Use the exact model ID served by your endpoint. Adjust the limits and reasoning settings to match that model. Omit the key reference for a server that accepts unauthenticated requests.

After editing `models.toml`, open **`/model`** in Hya (or run `hya model list --refresh` in your terminal) to reload your catalog without restarting the background server. Saved credentials in `auth.json` always take priority over `api_key` in `models.toml`.

</div>

<div id="per-provider-http-proxy" data-tab="HTTP proxy">

**Route one provider through a proxy.** By default, requests follow the daemon's `HTTPS_PROXY` and `HTTP_PROXY` settings. To override them for one service, set `proxy` in its `models.toml` entry.

```toml
[providers.anthropic]
proxy = "http://127.0.0.1:7890"
```

The override takes precedence over environment settings, including `NO_PROXY`. It covers chat, discovery, sign-in, token refresh, and account probes. Bundles that send their own requests receive the proxy on each call.

Use an HTTP or HTTPS proxy. SOCKS is unsupported. Invalid values cause a configuration error naming the provider. Hya masks embedded credentials in the API and logs.

You can also use `hya provider add --proxy http://127.0.0.1:7890` or the **HTTP proxy** field in a client that exposes it. Both `UpsertProvider` and `StartProviderLogin` accept `proxy`. An empty value on `UpsertProvider` removes the override.

</div>

</div>

## Model selection and failover

<div class="docs-tabs" data-label="Model policy">

<div id="switching-model-effort-and-failover-routes" data-tab="Session">

**Choose a session model.** Run `/model` to search available models and inspect context limits. To refresh a missing provider's catalog, use `/key` and press **`r`**.

**Set agent preferences.** Open `/agent` and press **`m`** for a model or **`t`** for thinking effort. For example, assign a fast model to `hya-scout` and a stronger one to `hya-main`.

</div>

<div id="model-effort" data-tab="Reasoning">

**Adjust reasoning effort.** Use `/effort` or `/think` to pick a level for a reasoning model. Use `default` to restore the default.

- Common choices include `minimal`, `low`, `medium`, `high`, `xhigh`, and `max`.
- Some ChatGPT subscription models also offer `ultra` and `persistent` (aliases `persist` and `presist`).
- `none` disables thinking only on models that allow it. Current Claude Opus, Sonnet, and Fable releases keep their default thinking behavior.

Append a level to a model ID to specify it inline, for example `openai/gpt-5#high`. See [Unsupported effort levels](#unsupported-effort-levels) for fallback rules.

</div>

<div id="automatic-failover-roles-in-configtoml" data-tab="Failover">

You can group ordered fallback models behind a `@role` name in `~/.config/hya/config.toml`. If your primary provider hits a rate limit or transient outage, Hya automatically falls back to the next candidate:

```toml
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = "@coding"

[roles]
coding = ["anthropic/claude-sonnet-4-6", "openai/gpt-5"]
fast = ["anthropic/claude-haiku-4-5", "google/gemini-2.5-flash"]

[agents.hya-scout]
model = "@fast"
reasoning = "low"
```

</div>

</div>

For every `models.toml` compatibility flag, pricing field, and retry setting, see the [Configuration Reference](../reference/configuration.md). To manage provider bundles in minimal or `--bare` installs, see [Profiles, Bundles & REPL Mode](../advanced/profiles-and-bundles.md).

## Unsupported effort levels

When a model does not list the requested level, or its provider rejects it, Hya
tries the next one along `max` → `xhigh` → `high` → `medium` → `low`.
`ultra` and `persistent` step to `max`, and `minimal` steps to `low`. This works
the same for every provider, for failover models and for host model calls.

- If the model lists none of these levels, Hya sends no effort and the
  provider's default applies.
- If Hya cannot encode any of them for the model, as for Claude before 3.7, it
  also sends no effort.
- If the provider rejects every level down to `low`, the turn ends with its
  error. So does a provider that refuses the effort parameter itself.
- `reasoning = true` in `models.toml` outranks a catalog that lists no level for
  the model: Hya then offers the default levels.
- `none` is never raised to an active level. If the model refuses it, Hya sends
  no effort.
- `#default` on a model reference is the same as no suffix.
- An unknown label is refused.

<details>
<summary>Provider-specific levels and token budgets</summary>

Levels are sent under their own names, with these exceptions. ChatGPT models
receive `persistent` as `disabled`, and `ultra` as the level the model publishes
for it. Models that take a thinking token budget receive one for the level:
Claude before 4.6 from `low` up, and Gemini 2.5 from `high` up. Below that, they
receive no budget.

</details>

<details>
<summary>Which preferences change after a downgrade?</summary>

- An effort in the session's own model, such as `openai/gpt-5#max`, is rewritten
  to the level that worked. If no level fits, it stays as you picked it, so a
  default effort never replaces it.
- `/effort` saves the preference as the level the model lists. If no level fits,
  the preference is cleared and your other defaults apply.
- An effort already saved as a preference, or set by an agent, `config.toml` or a
  failover model, stays as you set it. The session remembers a level the provider
  rejected and does not send or announce it again. To retry it, pick the model
  with that `#effort`.
- A level the model only did not list is used as soon as the model lists it, for
  example after a catalog refresh.
- A model or effort you pick during the turn always wins, and the failover
  models configured for the original reference still apply.
- When the `task` tool asks for an effort the subagent's model does not list, the
  subagent starts at the lower level and the tool result says so.

Clients can read each downgrade from the
[`effort_fallback` event](../reference/configuration.md#effort_fallback-event).

</details>
