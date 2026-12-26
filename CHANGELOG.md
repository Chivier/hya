# 0.68.1

## Fixes

- **Improve OpenAI OAuth prompt-cache affinity.** ChatGPT plan requests now send a stable `session-id` header and place the stable system prompt in the cacheable `developer` input prefix. The bundled OpenAI OAuth provider is updated to `0.2.10`.
