# Connect a model

Connect Hya to a provider or a local server and send your first message. You don't need a Hya account.

## Before you begin

[Install Hya](installation.md) if you haven't already. When the active model is `hya/offline`, Hya echoes your messages so you can explore the interface.

Already configured a provider? [Choose a model](#choose-a-model) or [verify your connection](#verify-your-connection).

## Choose a connection method

<div class="docs-tabs" data-label="Connection method">

<div id="api-key" data-tab="API key">

The screenshots show Hya 0.68.0 with a sample provider called `demo`. The address and models are examples, and the masked key is a dummy value. Select any image to enlarge it.

**1. Open Providers with `/key`**

Run `hya`, type `/key` in the composer, and press **Enter**. If you see only `hya` with the `offline` protocol, press **`a`** to add a provider. If your provider is already listed, select it and press **`k`** to enter or replace its key.

[![Providers view with zero configured services, the offline entry, and shortcuts for adding a provider or setting a key.](../assets/connect/providers.png)](../assets/connect/providers.png)

**2. Add your provider**

Fill in the first three fields in order. Press **Enter** after each field to advance.

[![Add provider, step 1 of 4. The Name field contains demo, followed by Protocol, Base URL, and API key.](../assets/connect/name.png)](../assets/connect/name.png)

- **Name** — Choose a unique name you will recognize in the model picker. Use letters, digits, hyphens, or underscores.
- **Protocol** — Use the arrow keys to choose the API your service supports. For OpenAI Chat Completions, select `openai`. For Responses, select `openai-response` if available. [Compare protocols](../guide/models-and-auth.md#other-ways-to-add-a-provider).
- **Base URL** — Confirm the address from your provider, including any version path. Replace the example address below with your service's actual URL.

**3. Enter your API key**

Check the provider and destination before pasting. Only enter the key in the **API key** field. Keep it out of chat. Hya masks the characters as you type or paste.

[![Add provider, step 4 of 4. The example endpoint is api.example.com and the API key is shown only as dots.](../assets/connect/key.png)](../assets/connect/key.png)

Press **Enter** to add the provider and fetch its models. Press **Esc** to cancel before submitting.

<details>
<summary>Using an existing provider? Set or replace its key with k</summary>

In `/key`, select the provider and press **`k`**. Check the name in the dialog title. Press **Enter** to save the new key or **Esc** to keep the existing one. Press **`r`** on the provider to refresh its models.

[![API key dialog for demo showing a masked entry, Enter to save and Esc to cancel.](../assets/connect/replace.png)](../assets/connect/replace.png)

</details>

**4. Pick a model for this session**

If the session is offline and Hya finds models, a picker can open immediately. Select a model with **↑** or **↓** and press **Enter**. Return to chat with **Esc**, then [verify the connection](#verify-your-connection).

[![Provider-specific model picker after discovery, with demo-chat and demo-code available for the current session.](../assets/connect/auto.png)](../assets/connect/auto.png)

If the picker stays closed, return to chat and use [`/model`](#choose-a-model). If discovery returns no models, [refresh the catalog](#troubleshooting).

</div>

<div id="sign-in" data-tab="Sign in">

**Use a supported account.** In a terminal outside Hya, list the sign-in methods available through your enabled bundles.

```sh
hya auth login
```

Enter the provider name or number. Follow the browser or CLI prompts, then run `hya` in your project directory. For subscription-specific commands, see [Models, Providers & Auth](../guide/models-and-auth.md).

</div>

<div id="custom-api" data-tab="Custom API">

**Use a gateway or custom endpoint.** Have your base URL, protocol and API key ready. In a terminal outside Hya, run the login command.

```sh
hya auth login
```

1. Choose **Custom API** and select the service's protocol. For OpenAI Chat Completions, choose `openai`.
2. Enter the base URL supplied by the service, such as `https://api.example.com/v1`. Check the host before entering your key at the masked prompt.
3. Once login finishes, run `hya` in your project directory.

</div>

<div id="local-model" data-tab="Local model">

**Use a running local server.** Start the server with a model available. For Ollama at its default address, add this section to your [Hya model configuration](../guide/models-and-auth.md#local-servers--custom-models-modelstoml) if it's missing.

```toml
[providers.ollama]
```

For vLLM or SGLang serving OpenAI Chat Completions, use the following section instead. Replace the example address with your server's base URL.

```toml
[providers.local]
kind = "openai"
base_url = "http://127.0.0.1:8000/v1"
```

Run `hya` in your project directory. If your server requires a key, open `/key`, select the provider and press **`k`** to enter it.

</div>

</div>

## Choose a model

To switch models or finish setup later, type `/model` in chat and press **Enter**. Type part of the model name to filter the list. Check the provider in brackets, then use **↑** or **↓** and **Enter** to apply your choice to the current session.

[![The /model picker with demo-code highlighted under the demo provider and demo-chat above it.](../assets/connect/model.png)](../assets/connect/model.png)

In this example, selecting `demo-code` replaces `offline` in the status bar. If you already chose a model during setup, you can go straight to the test below.

## Verify your connection

Confirm the active model in the status bar. A saved key or a list of models alone doesn't confirm that the model can answer. Send this message when you're ready. Your provider may charge for the request.

```text
What is 17 multiplied by 23? Reply with the number only.
```

Expect **391**. If Hya repeats the question, check the active model again.

## Troubleshooting

<details>
<summary><strong>Hya</strong> repeats my messages</summary>

Open `/model` and select a model under your provider. Saving a key alone doesn't switch the current session away from `hya/offline`.

</details>

<details>
<summary>My key was rejected</summary>

Check that the protocol and base URL match the service that issued the key. Open `/key`, select your provider and press **`k`** to replace the key.

</details>

<details>
<summary>No models appear</summary>

Open `/key` and press **`r`** on your provider. You can also refresh the catalog from a terminal.

```sh
hya model list --refresh
```

If your endpoint doesn't support discovery, see [Models, Providers & Auth](../guide/models-and-auth.md) for custom model configuration.

</details>

<details>
<summary><strong>Hya</strong> can't reach my local server</summary>

Check that the host and port are reachable from the environment where Hya runs. For an OpenAI-compatible endpoint, check whether its base URL includes `/v1`.

</details>

## Next steps

Continue to the [5-Minute Quickstart](quickstart.md) to read a file, review an edit and undo it.
