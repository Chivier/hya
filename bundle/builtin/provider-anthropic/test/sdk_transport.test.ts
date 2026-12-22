import { describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { ProviderRpcServer } from "../src/rpc";
import { randomUUID } from "node:crypto";
import type {
  McpSdkServerConfigWithInstance,
  Options as SdkOptions,
  Query,
  SDKMessage,
  SDKUserMessage,
} from "@anthropic-ai/claude-agent-sdk";
import {
  defaultBundleConfigPath,
  loadBundleConfig,
  parseBundleConfigToml,
  resolveClaudeExecutable,
  selectTransport,
} from "../src/config";
import {
  buildColdStartUserMessage,
  buildSdkChildEnv,
  formatAnthropicCustomHeaders,
  normalizeAnthropicBaseUrl,
  SdkSessionManager,
  type SdkQueryFn,
  ToolResultMailbox,
} from "../src/transport_sdk";
import type { Message, ProviderEvent, ProviderStreamStartParams, ReasoningEffort } from "../src/types";

const SESSION = "hysec_0123456789abcdefghij";

interface MockMcpTransport {
  sent: unknown[];
  closed: boolean;
  onmessage?: (msg: unknown) => void;
  onclose?: () => void;
  onerror?: (err: Error) => void;
  start: () => Promise<void>;
  send: (msg: unknown) => Promise<void>;
  close: () => Promise<void>;
  request: (method: string, params?: unknown) => Promise<Record<string, unknown>>;
}

function createMockMcpTransport(): MockMcpTransport {
  let nextId = 1;
  const pending = new Map<number, (msg: Record<string, unknown>) => void>();
  const transport: MockMcpTransport = {
    sent: [],
    closed: false,
    async start() {},
    async send(msg: unknown) {
      this.sent.push(msg);
      const rec = msg as Record<string, unknown>;
      if (typeof rec.id === "number" && pending.has(rec.id)) {
        const resolve = pending.get(rec.id)!;
        pending.delete(rec.id);
        resolve(rec);
      }
    },
    async close() {
      this.closed = true;
      this.onclose?.();
    },
    request(method: string, params?: unknown) {
      const id = nextId++;
      return new Promise((resolve) => {
        pending.set(id, resolve);
        this.onmessage?.({ jsonrpc: "2.0", id, method, params });
      });
    },
  };
  return transport;
}

function createMockQueryHandle(
  generator: AsyncGenerator<SDKMessage, void>,
  extras: {
    models?: Awaited<ReturnType<Query["supportedModels"]>>;
    account?: Awaited<ReturnType<Query["accountInfo"]>>;
    onClose?: () => void;
  } = {},
): Query {
  const handle = {
    [Symbol.asyncIterator]: () => generator,
    next: (...args: [] | [unknown]) => generator.next(...args),
    return: (val: void) => generator.return(val),
    throw: (err: unknown) => generator.throw(err),
    close: () => {
      extras.onClose?.();
      void generator.return(undefined);
    },
    supportedModels: async () => extras.models ?? [],
    accountInfo: async () => extras.account ?? {},
  };
  return handle as unknown as Query;
}

function sdkParams(overrides: Partial<ProviderStreamStartParams> = {}): ProviderStreamStartParams {
  return {
    stream_id: randomUUID(),
    kind: "anthropic",
    provider_id: "anthropic",
    base_url: "https://api.anthropic.com/v1",
    credential: null,
    session: SESSION,
    message: randomUUID(),
    model: "claude-opus-4-6",
    system: "You are Hya.",
    messages: [
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "Read proof.txt" }],
      },
    ],
    tools: [
      {
        name: "read",
        description: "Read a local file",
        input_schema: {
          type: "object",
          properties: {
            path: { type: "string", description: "Path to read" },
          },
          required: ["path"],
          additionalProperties: false,
        },
      },
    ],
    reasoning_effort: "high",
    images: true,
    prompt_cache: true,
    ...overrides,
  };
}

describe("Config, transport selection, and Claude executable resolution", () => {
  test("parses TOML bundle config and selects transport accurately", () => {
    const cfg = parseBundleConfigToml(`
      # comment
      transport = "sdk" # inline comment
      claude_executable = "/opt/bin/claude"
    `);
    expect(cfg).toEqual({ transport: "sdk", claude_executable: "/opt/bin/claude" });

    // Default URL + no credential -> sdk
    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: false,
      }),
    ).toBe("sdk");
    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com",
        hasCredential: false,
      }),
    ).toBe("sdk");

    // API key or custom base_url -> messages
    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: true,
      }),
    ).toBe("messages");
    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "http://127.0.0.1:8080/anthropic/v1",
        hasCredential: false,
      }),
    ).toBe("messages");

    // Explicit alias or config override -> sdk
    expect(
      selectTransport({
        kind: "claude-sdk",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: true,
      }),
    ).toBe("sdk");
    expect(
      selectTransport({
        kind: "anthropic-sdk",
        baseUrl: "http://127.0.0.1:8080/v1",
        hasCredential: true,
      }),
    ).toBe("sdk");
    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: true,
        config: { transport: "sdk" },
      }),
    ).toBe("sdk");
    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: false,
        config: { transport: "messages" },
      }),
    ).toBe("messages");
  });

  test("resolves claude executable with precedence: config > env > PATH", () => {
    const exists = (p: string) => p.startsWith("/valid/");
    expect(
      resolveClaudeExecutable(
        { transport: "auto", claude_executable: "/valid/from-config" },
        {
          env: { CLAUDE_CODE_EXECUTABLE: "/valid/from-env" },
          which: () => "/valid/from-path",
          exists,
        },
      ),
    ).toBe("/valid/from-config");

    expect(
      resolveClaudeExecutable(
        { transport: "auto", claude_executable: "/missing/claude" },
        {
          env: { CLAUDE_CODE_EXECUTABLE: "/valid/from-env" },
          which: () => "/valid/from-path",
          exists,
        },
      ),
    ).toBe("/valid/from-env");

    expect(
      resolveClaudeExecutable(
        { transport: "auto" },
        { env: {}, which: () => "/valid/from-path", exists },
      ),
    ).toBe("/valid/from-path");
  });
});

describe("Claude Agent SDK transport (mock SDK)", () => {
  test("passes hardened SDK options, serves raw JSON Schema MCP tools/list, and bridges multi-round deferred tools/call", async () => {
    let capturedOptions: SdkOptions | undefined;
    let queryStartCount = 0;
    let queryClosed = false;
    let mcpToolsListResult: Record<string, unknown> | undefined;
    let mcpCallResultFromRound2: Record<string, unknown> | undefined;
    const receivedPrompts: SDKUserMessage[] = [];

    const mockQuery: SdkQueryFn = ({ prompt, options }) => {
      queryStartCount++;
      capturedOptions = options;
      const mcpConfig = options?.mcpServers?.hya as McpSdkServerConfigWithInstance;
      const transport = createMockMcpTransport();

      async function* run(): AsyncGenerator<SDKMessage, void> {
        // Connect in-process MCP server and exercise initialize + tools/list.
        await mcpConfig.instance.connect(transport as unknown as Parameters<typeof mcpConfig.instance.connect>[0]);
        const initResp = await transport.request("initialize", { protocolVersion: "2025-11-25" });
        expect((initResp.result as Record<string, unknown>).serverInfo).toEqual({
          name: "hya",
          version: "0.4.4",
        });
        mcpToolsListResult = await transport.request("tools/list");

        const iter = (prompt as AsyncIterable<SDKUserMessage>)[Symbol.asyncIterator]();
        const firstUser = await iter.next();
        if (!firstUser.done) receivedPrompts.push(firstUser.value);

        // Round 1: stream thinking + mcp__hya__read tool_use.
        yield {
          type: "stream_event",
          event: { type: "message_start", message: { usage: { input_tokens: 20 } } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_start", index: 0, content_block: { type: "thinking" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "need file" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_delta", index: 0, delta: { type: "signature_delta", signature: "sig_sdk" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_stop", index: 0 },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: {
            type: "content_block_start",
            index: 1,
            content_block: { type: "tool_use", id: "toolu_sdk_1", name: "mcp__hya__read" },
          },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: {
            type: "content_block_delta",
            index: 1,
            delta: { type: "input_json_delta", partial_json: '{"path":"proof.txt"}' },
          },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_stop", index: 1 },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "message_delta", delta: { stop_reason: "tool_use" }, usage: { output_tokens: 9 } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "message_stop" },
        } as unknown as SDKMessage;

        // Claude Code now calls our in-process MCP server and awaits Hya's host tool execution!
        mcpCallResultFromRound2 = await transport.request("tools/call", {
          name: "read",
          arguments: { path: "proof.txt" },
          _meta: { "claudecode/toolUseId": "toolu_sdk_1" },
        });

        // Round 2: after Hya resolves the deferred MCP promise, Claude streams the final answer.
        yield {
          type: "stream_event",
          event: { type: "message_start", message: { usage: { input_tokens: 55 } } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_start", index: 0, content_block: { type: "text" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "File says: hello" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_stop", index: 0 },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 7 } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "message_stop" },
        } as unknown as SDKMessage;
        yield {
          type: "result",
          subtype: "success",
          is_error: false,
          result: "File says: hello",
        } as unknown as SDKMessage;

        // Turn 2: await next user prompt pushed into the SAME Query's input channel!
        const secondUser = await iter.next();
        if (!secondUser.done) {
          receivedPrompts.push(secondUser.value);
          yield {
            type: "stream_event",
            event: { type: "content_block_start", index: 0, content_block: { type: "text" } },
          } as unknown as SDKMessage;
          yield {
            type: "stream_event",
            event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Turn 2 reply" } },
          } as unknown as SDKMessage;
          yield {
            type: "stream_event",
            event: { type: "content_block_stop", index: 0 },
          } as unknown as SDKMessage;
          yield {
            type: "stream_event",
            event: { type: "message_delta", delta: { stop_reason: "end_turn" } },
          } as unknown as SDKMessage;
          yield {
            type: "stream_event",
            event: { type: "message_stop" },
          } as unknown as SDKMessage;
          yield {
            type: "result",
            subtype: "success",
            is_error: false,
            result: "Turn 2 reply",
          } as unknown as SDKMessage;
        }
      }

      return createMockQueryHandle(run(), {
        onClose: () => {
          queryClosed = true;
        },
      });
    };

    const manager = new SdkSessionManager({
      queryFn: mockQuery,
      executableDeps: { which: () => "/usr/local/bin/claude", exists: () => true },
    });

    const round1Params = sdkParams();
    const round1Events: ProviderEvent[] = [];
    await manager.stream(
      round1Params,
      { transport: "sdk" },
      (evs) => {
        round1Events.push(...evs);
      },
      new AbortController().signal,
    );

    // Assert hardened options passed to query().
    expect(capturedOptions?.tools).toEqual([]);
    expect(capturedOptions?.allowedTools).toEqual(["mcp__hya__*"]);
    expect(capturedOptions?.settingSources).toEqual([]);
    expect(capturedOptions?.strictMcpConfig).toBe(true);
    expect(capturedOptions?.persistSession).toBe(false);
    expect(capturedOptions?.verbatimPrompts).toBe(true);
    expect(capturedOptions?.includePartialMessages).toBe(true);
    expect(capturedOptions?.pathToClaudeCodeExecutable).toBe("/usr/local/bin/claude");
    expect(capturedOptions?.systemPrompt).toEqual({
      type: "custom",
      prompt: "You are Hya.",
      snapshot: false,
    });
    expect(capturedOptions?.thinking).toEqual({ type: "adaptive", display: "summarized" });
    expect(capturedOptions?.effort).toBe("high");

    // Assert raw JSON Schema passed verbatim with alwaysLoad meta.
    const listedTools = (mcpToolsListResult?.result as { tools: Array<Record<string, unknown>> }).tools;
    expect(listedTools).toEqual([
      {
        name: "read",
        description: "Read a local file",
        inputSchema: round1Params.tools[0].input_schema,
        _meta: { "anthropic/alwaysLoad": true },
      },
    ]);

    // Assert round 1 stripped `mcp__hya__` prefix and ended with tool_calls while keeping Query alive.
    const callEv = round1Events.find(
      (e): e is Extract<ProviderEvent, { type: "tool_call_requested" }> => e.type === "tool_call_requested",
    )!;
    expect(callEv.name).toBe("read");
    expect(callEv.input).toEqual({ path: "proof.txt" });
    expect(callEv.provider_data).toEqual({ call_id: "toolu_sdk_1" });
    expect(queryClosed).toBe(false);
    expect(queryStartCount).toBe(1);

    // Round 2: Hya delivers completed tool result with an attached PNG image.
    const round2Messages: Message[] = [
      ...round1Params.messages,
      {
        role: "assistant",
        id: round1Params.message,
        agent: "build",
        model: round1Params.model,
        last_step_start: 0,
        parts: [
          {
            type: "tool",
            id: callEv.part,
            call_id: callEv.call,
            name: "read",
            provider_data: callEv.provider_data,
            state: {
              phase: "completed",
              input: { path: "proof.txt" },
              output: {
                output: "hello from host tool",
                attachments: [{ mime: "image/png", url: "data:image/png;base64,iVBORw0KGgo=" }],
              },
              time_ms: 4,
            },
          },
        ],
      },
    ];
    const round2Events: ProviderEvent[] = [];
    const round2MsgId = randomUUID();
    await manager.stream(
      sdkParams({ message: round2MsgId, messages: round2Messages }),
      { transport: "sdk" },
      (evs) => {
        round2Events.push(...evs);
      },
      new AbortController().signal,
    );

    // Same Query reused! Deferred MCP call received exact text + base64 image.
    expect(queryStartCount).toBe(1);
    expect(mcpCallResultFromRound2?.result).toEqual({
      content: [
        { type: "text", text: "hello from host tool" },
        { type: "image", mimeType: "image/png", data: "iVBORw0KGgo=" },
      ],
      isError: false,
    });
    expect(round2Events.some((e) => e.type === "text_delta" && e.delta === "File says: hello")).toBe(true);

    // Turn 2: follow-up user turn reuses SAME Query via AsyncInputQueue!
    const turn2Messages: Message[] = [
      ...round2Messages,
      {
        role: "assistant",
        id: round2MsgId,
        agent: "build",
        model: round1Params.model,
        parts: [{ type: "text", id: randomUUID(), text: "File says: hello" }],
      },
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "Follow up question" }],
      },
    ];
    const turn2Events: ProviderEvent[] = [];
    await manager.stream(
      sdkParams({ message: randomUUID(), messages: turn2Messages }),
      { transport: "sdk" },
      (evs) => {
        turn2Events.push(...evs);
      },
      new AbortController().signal,
    );
    expect(queryStartCount).toBe(1);
    expect(receivedPrompts.length).toBe(2);
    expect(receivedPrompts[1].message.content).toBe("Follow up question");
    expect(turn2Events.some((e) => e.type === "text_delta" && e.delta === "Turn 2 reply")).toBe(true);

    manager.closeAll();
    expect(queryClosed).toBe(true);
    expect(manager.activeSessionCount).toBe(0);
  });

  test("cold-resume, compaction, and model switch close stale Query and replay structured conversation_history", async () => {
    const prompts: SDKUserMessage[] = [];
    let closedCount = 0;

    const mockQuery: SdkQueryFn = ({ prompt }) => {
      async function* run(): AsyncGenerator<SDKMessage, void> {
        const iter = (prompt as AsyncIterable<SDKUserMessage>)[Symbol.asyncIterator]();
        const first = await iter.next();
        if (!first.done) prompts.push(first.value);
        yield {
          type: "stream_event",
          event: { type: "content_block_start", index: 0, content_block: { type: "text" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "ok" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "content_block_stop", index: 0 },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "message_delta", delta: { stop_reason: "end_turn" } },
        } as unknown as SDKMessage;
        yield {
          type: "stream_event",
          event: { type: "message_stop" },
        } as unknown as SDKMessage;
        yield {
          type: "result",
          subtype: "success",
          is_error: false,
          result: "ok",
        } as unknown as SDKMessage;
      }
      return createMockQueryHandle(run(), { onClose: () => closedCount++ });
    };

    const manager = new SdkSessionManager({
      queryFn: mockQuery,
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });

    await manager.stream(sdkParams({ model: "claude-opus-4-6" }), { transport: "sdk" }, () => {}, new AbortController().signal);
    expect(closedCount).toBe(0);

    // Compacted history + image on latest user message + model switch forces fresh Query.
    const compactedMessages: Message[] = [
      { role: "system", id: randomUUID(), content: "HYA_COMPACTED_CONTEXT\nsummary of earlier work" },
      {
        role: "user",
        id: randomUUID(),
        parts: [
          { type: "text", id: randomUUID(), text: "continue with this image" },
          { type: "media", id: randomUUID(), media_type: "image/png", data: "data:image/png;base64,aGVsbG8=" },
        ],
      },
    ];
    await manager.stream(
      sdkParams({ model: "claude-sonnet-4-6", messages: compactedMessages }),
      { transport: "sdk" },
      () => {},
      new AbortController().signal,
    );
    expect(closedCount).toBe(1);
    expect(prompts.length).toBe(2);
    const content = prompts[1].message.content as unknown as Array<Record<string, unknown>>;
    expect(Array.isArray(content)).toBe(true);
    expect(String(content[0].text)).toContain("<conversation_history>");
    expect(String(content[0].text)).toContain("HYA_COMPACTED_CONTEXT");
    expect(content[1]).toEqual({ type: "text", text: "continue with this image" });
    expect(content[2]).toEqual({
      type: "image",
      source: { type: "base64", media_type: "image/png", data: "aGVsbG8=" },
    });

    // Direct helper check for tool call/result history formatting.
    const cold = buildColdStartUserMessage(compactedMessages, SESSION, true);
    expect(Array.isArray(cold.message.content)).toBe(true);
    manager.closeAll();
  });

  test("cancellation closes Query cleanly without leaking sessions", async () => {
    let closed = false;
    const mockQuery: SdkQueryFn = () => {
      async function* neverEnding(): AsyncGenerator<SDKMessage, void> {
        await new Promise(() => {});
      }
      return createMockQueryHandle(neverEnding(), {
        onClose: () => {
          closed = true;
        },
      });
    };

    const manager = new SdkSessionManager({
      queryFn: mockQuery,
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });

    const controller = new AbortController();
    const p = manager.stream(sdkParams(), { transport: "sdk" }, () => {}, controller.signal);
    setTimeout(() => controller.abort(), 15);
    await expect(p).rejects.toThrow(/cancelled/);
    expect(closed).toBe(true);
    expect(manager.activeSessionCount).toBe(0);
  });

  test("discoverModels maps supportedModels + accountInfo, reports unauthenticated on missing CLI / spawn errors, and reserves auth_required/auth_rejected for auth failures", async () => {
    const signedInManager = new SdkSessionManager({
      queryFn: () =>
        createMockQueryHandle((async function* () {})(), {
          models: [
            {
              value: "opus",
              resolvedModel: "claude-opus-4-6",
              displayName: "Claude Opus 4.6",
              description: "Flagship",
              supportsEffort: true,
              supportedEffortLevels: ["low", "medium", "high", "xhigh", "max"],
              supportsAdaptiveThinking: true,
            },
          ],
          account: { email: "dev@example.com", subscriptionType: "max" },
        }),
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });

    const ok = await signedInManager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );
    expect(ok).toEqual({
      auth: "credentialed",
      models: [
        {
          id: "claude-opus-4-6",
          display_name: "Claude Opus 4.6",
          reasoning_default: "medium",
          reasoning_variants: ["low", "medium", "high", "xhigh", "max"],
          tools: true,
          image_input: true,
        },
      ],
      error: null,
    });

    const unsignedManager = new SdkSessionManager({
      queryFn: () =>
        createMockQueryHandle((async function* () {})(), {
          models: [],
          account: {},
        }),
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });
    const unsigned = await unsignedManager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );
    expect(unsigned.auth).toBe("auth_required");
    expect(unsigned.error).toBeNull();

    // Missing Claude CLI executable: transport error, NOT auth_required.
    const missingCliManager = new SdkSessionManager({
      queryFn: () => createMockQueryHandle((async function* () {})()),
      executableDeps: { env: {}, which: () => null, exists: () => false },
    });
    const missing = await missingCliManager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );
    expect(missing.auth).toBe("unauthenticated");
    expect(missing.error?.kind).toBe("transport");
    expect(missing.error?.message).toContain("claude auth login");

    // Spawn/transport failure during CLI start: transport error, NOT auth_required.
    const spawnFailManager = new SdkSessionManager({
      queryFn: () => {
        throw new Error("spawn /usr/bin/claude ENOENT");
      },
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });
    const spawnFail = await spawnFailManager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );
    expect(spawnFail.auth).toBe("unauthenticated");
    expect(spawnFail.error?.kind).toBe("transport");
    expect(spawnFail.error?.message).toContain("ENOENT");

    // Async transport failure from supportedModels(): transport error, NOT auth_required.
    const asyncFailManager = new SdkSessionManager({
      queryFn: () =>
        ({
          [Symbol.asyncIterator]: () => (async function* () {})(),
          close: () => {},
          supportedModels: async () => {
            throw new Error("ECONNRESET: socket hang up");
          },
          accountInfo: async () => ({}),
        }) as unknown as Query,
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });
    const asyncFail = await asyncFailManager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );
    expect(asyncFail.auth).toBe("unauthenticated");
    expect(asyncFail.error?.kind).toBe("transport");

    // Actual auth error with a supplied credential reports auth_rejected (no transport error).
    const authRejectedManager = new SdkSessionManager({
      queryFn: () =>
        ({
          [Symbol.asyncIterator]: () => (async function* () {})(),
          close: () => {},
          supportedModels: async () => {
            throw new Error("401 Unauthorized: invalid api key");
          },
          accountInfo: async () => ({}),
        }) as unknown as Query,
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });
    const rejected = await authRejectedManager.discoverModels(
      {
        kind: "claude-sdk",
        provider_id: "claude_sdk",
        base_url: "https://api.anthropic.com/v1",
        credential: { token: "sk-bad", account_id: "acct-1" },
      },
      { transport: "sdk" },
    );
    expect(rejected.auth).toBe("auth_rejected");
    expect(rejected.error).toBeNull();
  });
});

test("host config file takes precedence, default-path ENOENT falls back to auto, and custom missing config throws", async () => {
  const dir = mkdtempSync(join(import.meta.dir, "config-"));
  const file = join(dir, "inline.toml");
  const legacy = join(dir, "project.toml");
  const env = { HYA_BUNDLE_CONFIG_FILE: file, HYA_BUNDLE_CONFIG_PATH: legacy, XDG_CONFIG_HOME: dir };
  try {
    writeFileSync(legacy, 'transport = "messages"');
    writeFileSync(file, 'transport = "sdk"');
    expect(loadBundleConfig(env).transport).toBe("sdk");
    expect(loadBundleConfig({ HYA_BUNDLE_CONFIG_PATH: legacy }).transport).toBe("messages");
    for (const content of ['transport = "unknown"', 'transport = "sdk', 'claude_executable = 3']) {
      writeFileSync(file, content);
      expect(() => loadBundleConfig(env)).toThrow("configuration");
    }
    // Malformed HYA_BUNDLE_CONFIG_FILE surfaces as RPC error -32603 on both RPCs.
    writeFileSync(file, 'transport = "invalid_mode"');
    const frames: unknown[] = [];
    const server = new ProviderRpcServer({
      loadConfig: () => loadBundleConfig(env),
      write: (frame) => {
        frames.push(frame);
      },
    });
    for (const method of ["provider/models", "provider/stream_start"]) {
      await server.handleMessage({ jsonrpc: "2.0", id: method, method, params: sdkParams() });
      expect(frames.at(-1)).toMatchObject({ id: method, error: { code: -32603 } });
    }
    // Non-ENOENT read error (directory path) on HYA_BUNDLE_CONFIG_FILE also throws.
    expect(() => loadBundleConfig({ HYA_BUNDLE_CONFIG_FILE: dir })).toThrow("configuration");

    // Default-path ENOENT (both unset and when Hya unconditionally exports HYA_BUNDLE_CONFIG_FILE
    // equal to defaultBundleConfigPath(env)) falls back to { transport: "auto" }.
    const defaultEnv = { XDG_CONFIG_HOME: dir };
    const defaultPath = defaultBundleConfigPath(defaultEnv);
    expect(loadBundleConfig(defaultEnv)).toEqual({ transport: "auto" });
    expect(loadBundleConfig({ ...defaultEnv, HYA_BUNDLE_CONFIG_FILE: defaultPath })).toEqual({
      transport: "auto",
    });

    // Missing CUSTOM HYA_BUNDLE_CONFIG_FILE (non-default path) MUST throw, never fall back to auto!
    rmSync(file);
    expect(() => loadBundleConfig({ ...defaultEnv, HYA_BUNDLE_CONFIG_FILE: file })).toThrow(
      "configuration",
    );
    expect(() => loadBundleConfig(env)).toThrow("configuration");

    // Missing default HYA_BUNDLE_CONFIG_FILE when HYA_BUNDLE_CONFIG_PATH is also set throws.
    expect(() =>
      loadBundleConfig({
        ...defaultEnv,
        HYA_BUNDLE_CONFIG_FILE: defaultPath,
        HYA_BUNDLE_CONFIG_PATH: legacy,
      }),
    ).toThrow("configuration");

    // Explicit legacy HYA_BUNDLE_CONFIG_PATH pointing to a missing file still throws.
    expect(() => loadBundleConfig({ HYA_BUNDLE_CONFIG_PATH: file })).toThrow("configuration");
  } finally {
    rmSync(dir, { recursive: true });
  }
});

test("credentialed SDK alias selects SDK for discovery and streaming, rekeys on rotation and endpoint change", async () => {
  const seenAuth: Array<{ key?: string; baseUrl?: string }> = [];
  let closed = 0;
  let ended = Promise.withResolvers<unknown>();
  const server = new ProviderRpcServer({
    loadConfig: () => ({ transport: "auto" }),
    sdkDeps: {
      executableDeps: { which: () => "/fixture/claude" },
      queryFn: ({ options }) => {
        seenAuth.push({
          key: options?.env?.ANTHROPIC_API_KEY,
          baseUrl: options?.env?.ANTHROPIC_BASE_URL,
        });
        async function* run() {
          yield { type: "result", subtype: "success", result: "ok" } as SDKMessage;
        }
        return createMockQueryHandle(run(), { onClose: () => closed++ });
      },
    },
    write(frame) {
      const msg = frame as { method?: string; params?: { error: unknown } };
      if (msg.method === "provider/stream_end") ended.resolve(msg.params?.error);
    },
  });
  const params = sdkParams({ kind: "claude-sdk", credential: { token: "first", account_id: "a" } });
  try {
    await server.handleMessage({ jsonrpc: "2.0", id: 1, method: "provider/models", params });
    expect(seenAuth.map((s) => s.key)).toEqual(["first"]);
    for (const [token, account, baseUrl, providerId] of [
      ["first", "a", "https://api.anthropic.com/v1", "anthropic"],
      ["second", "a", "https://api.anthropic.com/v1", "anthropic"],
      ["second", "b", "https://api.anthropic.com/v1", "anthropic"],
      ["second", "b", "https://proxy.example.com/v1", "anthropic"],
      ["second", "b", "https://proxy.example.com/v1", "anthropic-alt"],
    ]) {
      params.credential = { token, account_id: account };
      params.base_url = baseUrl;
      params.provider_id = providerId;
      ended = Promise.withResolvers<unknown>();
      await server.handleMessage({ jsonrpc: "2.0", id: 2, method: "provider/stream_start", params });
      expect(await ended.promise).toBeNull();
      params.messages.push(
        { role: "assistant", id: params.message, model: params.model, agent: "build", parts: [] },
        ...sdkParams().messages,
      );
      params.message = randomUUID();
    }
    // Discovery + 5 distinct authority/credential/endpoint turns -> 6 queries total, 5 previous closed (1 discovery + 4 evicted).
    expect(seenAuth.map((s) => s.key)).toEqual(["first", "first", "second", "second", "second", "second"]);
    expect(seenAuth.map((s) => s.baseUrl)).toEqual([
      undefined,
      undefined,
      undefined,
      undefined,
      "https://proxy.example.com",
      "https://proxy.example.com",
    ]);
    expect(closed).toBe(5);
  } finally {
    server.shutdownAll();
  }
});

test("ToolResultMailbox matches tool_use_ids strictly and never swaps concurrent same-name tool results", async () => {
  const mailbox = new ToolResultMailbox();

  // Call A arrives and waits; result B arrives BEFORE call B -> must be buffered, NOT delivered to A!
  const callA = mailbox.waitForResult({ name: "read", args: { path: "a.txt" }, toolUseId: "toolu_a" });
  let aResolved = false;
  void callA.then(() => {
    aResolved = true;
  });

  mailbox.deliverResult("read", "toolu_b", { content: [{ type: "text", text: "B-content" }] });
  await Promise.resolve();
  expect(aResolved).toBe(false);

  // Result A arrives -> satisfies A; then call B arrives -> receives buffered B!
  mailbox.deliverResult("read", "toolu_a", { content: [{ type: "text", text: "A-content" }] });
  const callB = mailbox.waitForResult({ name: "read", args: { path: "b.txt" }, toolUseId: "toolu_b" });

  expect(await callA).toEqual({ content: [{ type: "text", text: "A-content" }] });
  expect(await callB).toEqual({ content: [{ type: "text", text: "B-content" }] });

  // Name-only matching works ONLY when neither side carries an ID and there is a single candidate.
  const idlessWait = mailbox.waitForResult({ name: "stat", args: {} });
  mailbox.deliverResult("stat", "toolu_other", { content: [{ type: "text", text: "wrong-id" }] });
  let idlessResolved = false;
  void idlessWait.then(() => {
    idlessResolved = true;
  });
  await Promise.resolve();
  expect(idlessResolved).toBe(false);
  mailbox.deliverResult("stat", undefined, { content: [{ type: "text", text: "right-idless" }] });
  expect(await idlessWait).toEqual({ content: [{ type: "text", text: "right-idless" }] });

  // Two ambiguous id-less waiters for the same name must NOT be matched by an id-less delivery.
  const ambig1 = mailbox.waitForResult({ name: "dup", args: {} });
  const ambig2 = mailbox.waitForResult({ name: "dup", args: {} });
  let ambigHit = false;
  void ambig1.then(() => { ambigHit = true; }, () => {});
  void ambig2.then(() => { ambigHit = true; }, () => {});
  mailbox.deliverResult("dup", undefined, { content: [{ type: "text", text: "ambiguous" }] });
  await Promise.resolve();
  expect(ambigHit).toBe(false);
  mailbox.close("done");
});

test("SDK session bridges two concurrent same-name tool calls returning out of order without swapping", async () => {
  let resultForCallA: Record<string, unknown> | undefined;
  let resultForCallB: Record<string, unknown> | undefined;
  let queryStarts = 0;

  const mockQuery: SdkQueryFn = ({ prompt, options }) => {
    queryStarts++;
    const mcpConfig = options?.mcpServers?.hya as McpSdkServerConfigWithInstance;
    const transport = createMockMcpTransport();

    async function* run(): AsyncGenerator<SDKMessage, void> {
      await mcpConfig.instance.connect(
        transport as unknown as Parameters<typeof mcpConfig.instance.connect>[0],
      );
      const iter = (prompt as AsyncIterable<SDKUserMessage>)[Symbol.asyncIterator]();
      await iter.next();

      // Round 1: emit two concurrent mcp__hya__read tool calls with distinct upstream tool_use_ids.
      yield {
        type: "stream_event",
        event: {
          type: "content_block_start",
          index: 0,
          content_block: { type: "tool_use", id: "toolu_read_1", name: "mcp__hya__read" },
        },
      } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: {
          type: "content_block_delta",
          index: 0,
          delta: { type: "input_json_delta", partial_json: '{"path":"a.txt"}' },
        },
      } as unknown as SDKMessage;
      yield { type: "stream_event", event: { type: "content_block_stop", index: 0 } } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: {
          type: "content_block_start",
          index: 1,
          content_block: { type: "tool_use", id: "toolu_read_2", name: "mcp__hya__read" },
        },
      } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: {
          type: "content_block_delta",
          index: 1,
          delta: { type: "input_json_delta", partial_json: '{"path":"b.txt"}' },
        },
      } as unknown as SDKMessage;
      yield { type: "stream_event", event: { type: "content_block_stop", index: 1 } } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: { type: "message_delta", delta: { stop_reason: "tool_use" } },
      } as unknown as SDKMessage;
      yield { type: "stream_event", event: { type: "message_stop" } } as unknown as SDKMessage;

      // Call 1 starts waiting first; Call 2 arrives only after a tick, while Hya delivers results in reverse order.
      const callAPromise = transport.request("tools/call", {
        name: "read",
        arguments: { path: "a.txt" },
        _meta: { "claudecode/toolUseId": "toolu_read_1" },
      });
      await new Promise((r) => setTimeout(r, 10));
      const callBPromise = transport.request("tools/call", {
        name: "read",
        arguments: { path: "b.txt" },
        _meta: { "claudecode/toolUseId": "toolu_read_2" },
      });

      [resultForCallA, resultForCallB] = await Promise.all([callAPromise, callBPromise]);

      yield {
        type: "stream_event",
        event: { type: "content_block_start", index: 0, content_block: { type: "text" } },
      } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "both read" } },
      } as unknown as SDKMessage;
      yield { type: "stream_event", event: { type: "content_block_stop", index: 0 } } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: { type: "message_delta", delta: { stop_reason: "end_turn" } },
      } as unknown as SDKMessage;
      yield { type: "stream_event", event: { type: "message_stop" } } as unknown as SDKMessage;
      yield { type: "result", subtype: "success", is_error: false, result: "both read" } as unknown as SDKMessage;
    }

    return createMockQueryHandle(run());
  };

  const manager = new SdkSessionManager({
    queryFn: mockQuery,
    executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
  });

  try {
    const r1Params = sdkParams();
    const r1Events: ProviderEvent[] = [];
    await manager.stream(r1Params, { transport: "sdk" }, (evs) => { r1Events.push(...evs); }, new AbortController().signal);

    const calls = r1Events.filter(
      (e): e is Extract<ProviderEvent, { type: "tool_call_requested" }> => e.type === "tool_call_requested",
    );
    expect(calls).toHaveLength(2);

    // Deliver results in REVERSE order (toolu_read_2 first, then toolu_read_1)!
    const r2Messages: Message[] = [
      ...r1Params.messages,
      {
        role: "assistant",
        id: r1Params.message,
        agent: "build",
        model: r1Params.model,
        last_step_start: 0,
        parts: [
          {
            type: "tool",
            id: calls[1].part,
            call_id: calls[1].call,
            name: "read",
            provider_data: calls[1].provider_data,
            state: { phase: "completed", input: { path: "b.txt" }, output: "content-of-b", time_ms: 1 },
          },
          {
            type: "tool",
            id: calls[0].part,
            call_id: calls[0].call,
            name: "read",
            provider_data: calls[0].provider_data,
            state: { phase: "completed", input: { path: "a.txt" }, output: "content-of-a", time_ms: 2 },
          },
        ],
      },
    ];

    await manager.stream(
      sdkParams({ message: randomUUID(), messages: r2Messages }),
      { transport: "sdk" },
      () => {},
      new AbortController().signal,
    );

    expect(queryStarts).toBe(1);
    expect(resultForCallA?.result).toEqual({
      content: [{ type: "text", text: "content-of-a" }],
      isError: false,
    });
    expect(resultForCallB?.result).toEqual({
      content: [{ type: "text", text: "content-of-b" }],
      isError: false,
    });
  } finally {
    manager.closeAll();
  }
});

test("concurrent streams on the same SDK session serialize cleanly and close only by entry identity", async () => {
  const closedIds: number[] = [];
  const startedIds: number[] = [];
  const gate1 = Promise.withResolvers<void>();
  const gate2 = Promise.withResolvers<void>();
  let nextId = 0;

  const mockQuery: SdkQueryFn = () => {
    const id = ++nextId;
    startedIds.push(id);
    async function* run(): AsyncGenerator<SDKMessage, void> {
      if (id === 1) {
        await gate1.promise;
        throw new Error("stream 1 failed");
      }
      await gate2.promise;
      yield { type: "result", subtype: "success", is_error: false, result: `reply-${id}` } as unknown as SDKMessage;
    }
    return createMockQueryHandle(run(), {
      onClose: () => {
        closedIds.push(id);
      },
    });
  };

  const manager = new SdkSessionManager({
    queryFn: mockQuery,
    executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
  });

  try {
    // Launch Stream 1 and Stream 2 concurrently on the SAME session ID.
    const p1 = manager.stream(sdkParams(), { transport: "sdk" }, () => {}, new AbortController().signal);
    const p2Events: ProviderEvent[] = [];
    const p2 = manager.stream(
      sdkParams(),
      { transport: "sdk" },
      (evs) => {
        p2Events.push(...evs);
      },
      new AbortController().signal,
    );

    // Wait a tick: only Query #1 should have started; Stream 2 must wait instead of killing Query #1!
    await new Promise((r) => setTimeout(r, 15));
    expect(startedIds).toEqual([1]);
    expect(closedIds).toEqual([]);

    // Now fail Stream 1: its cleanup closes Query #1 ONLY and releases the lock for Stream 2.
    gate1.resolve();
    await expect(p1).rejects.toThrow("stream 1 failed");

    // Wait a tick for Stream 2 to acquire lock and start Query #2.
    await new Promise((r) => setTimeout(r, 15));
    expect(startedIds).toEqual([1, 2]);
    expect(closedIds).toEqual([1]);

    // Launch Stream 3 concurrently and cancel it while waiting -> must NOT close Query #2!
    const ctrl3 = new AbortController();
    const p3 = manager.stream(sdkParams(), { transport: "sdk" }, () => {}, ctrl3.signal);
    await new Promise((r) => setTimeout(r, 10));
    ctrl3.abort();
    await expect(p3).rejects.toThrow(/cancelled/);
    expect(closedIds).toEqual([1]);

    // Now finish Stream 2 cleanly.
    gate2.resolve();
    await p2;
    expect(closedIds).toEqual([1]);
    expect(p2Events.some((e) => e.type === "text_delta" && e.delta === "reply-2")).toBe(true);
    expect(manager.activeSessionCount).toBe(1);
  } finally {
    manager.closeAll();
  }
});

test("ProviderRpcServer stream_cancel on a queued SDK stream does not close the active stream", async () => {
  const closedIds: number[] = [];
  const gate = Promise.withResolvers<void>();
  let nextId = 0;
  const ends = new Map<string, PromiseWithResolvers<unknown>>();
  const server = new ProviderRpcServer({
    loadConfig: () => ({ transport: "sdk" }),
    sdkDeps: {
      executableDeps: { which: () => "/fixture/claude", exists: () => true },
      queryFn: () => {
        const id = ++nextId;
        async function* run(): AsyncGenerator<SDKMessage, void> {
          await gate.promise;
          yield { type: "result", subtype: "success", is_error: false, result: `ok-${id}` } as unknown as SDKMessage;
        }
        return createMockQueryHandle(run(), {
          onClose: () => {
            closedIds.push(id);
          },
        });
      },
    },
    write(frame) {
      const msg = frame as { method?: string; params?: { stream_id: string; error: unknown } };
      if (msg.method === "provider/stream_end" && msg.params) {
        ends.get(msg.params.stream_id)?.resolve(msg.params.error);
      }
    },
  });

  try {
    const s1 = sdkParams();
    const s2 = sdkParams();
    ends.set(s1.stream_id, Promise.withResolvers<unknown>());
    ends.set(s2.stream_id, Promise.withResolvers<unknown>());

    await server.handleMessage({ jsonrpc: "2.0", id: 1, method: "provider/stream_start", params: s1 });
    await server.handleMessage({ jsonrpc: "2.0", id: 2, method: "provider/stream_start", params: s2 });
    await new Promise((r) => setTimeout(r, 15));

    // Cancel queued Stream 2 via RPC notification.
    await server.handleMessage({
      jsonrpc: "2.0",
      method: "provider/stream_cancel",
      params: { stream_id: s2.stream_id },
    });
    expect(await ends.get(s2.stream_id)!.promise).toMatchObject({ kind: "stream_interrupted" });
    expect(closedIds).toEqual([]);

    // Active Stream 1 completes unaffected.
    gate.resolve();
    expect(await ends.get(s1.stream_id)!.promise).toBeNull();
    expect(closedIds).toEqual([]);
  } finally {
    server.shutdownAll();
  }
});

test("cold SDK continuation preserves permitted tool-result images as native SDK image blocks", async () => {
  const toolPartId = randomUUID();
  const messages: Message[] = [
    {
      role: "user",
      id: randomUUID(),
      parts: [{ type: "text", id: randomUUID(), text: "Inspect screenshot.png" }],
    },
    {
      role: "assistant",
      id: randomUUID(),
      agent: "build",
      model: "claude-opus-4-6",
      last_step_start: 0,
      parts: [
        {
          type: "tool",
          id: toolPartId,
          call_id: randomUUID(),
          name: "read",
          state: {
            phase: "completed",
            input: { path: "screenshot.png" },
            output: {
              output: "",
              attachments: [{ mime: "image/png", url: "data:image/png;base64,iVBORw0KGgo=" }],
            },
            time_ms: 3,
          },
        },
      ],
    },
  ];

  // With images enabled: native image block must be attached to the cold-start prompt.
  const withImages = buildColdStartUserMessage(messages, SESSION, true);
  const blocks = withImages.message.content as unknown as Array<Record<string, unknown>>;
  expect(Array.isArray(blocks)).toBe(true);
  expect(blocks.some((b) => b.type === "image")).toBe(true);
  expect(blocks).toContainEqual({
    type: "image",
    source: { type: "base64", media_type: "image/png", data: "iVBORw0KGgo=" },
  });

  // With images disabled: no native image block and text carries Hya's standard notice.
  const withoutImages = buildColdStartUserMessage(messages, SESSION, false);
  const noImgBlocks = withoutImages.message.content as unknown as Array<Record<string, unknown>>;
  expect(Array.isArray(noImgBlocks)).toBe(true);
  expect(noImgBlocks.some((b) => b.type === "image")).toBe(false);
  expect(String(noImgBlocks[0].text)).toContain("is not shown to you");

  // End-to-end through SdkSessionManager cold continuation (fresh Query receives the image block).
  const received: SDKUserMessage[] = [];
  const manager = new SdkSessionManager({
    executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    queryFn: ({ prompt }) => {
      async function* run(): AsyncGenerator<SDKMessage, void> {
        const iter = (prompt as AsyncIterable<SDKUserMessage>)[Symbol.asyncIterator]();
        const first = await iter.next();
        if (!first.done) received.push(first.value);
        yield { type: "result", subtype: "success", is_error: false, result: "saw image" } as unknown as SDKMessage;
      }
      return createMockQueryHandle(run());
    },
  });
  try {
    await manager.stream(
      sdkParams({ messages, images: true }),
      { transport: "sdk" },
      () => {},
      new AbortController().signal,
    );
    const sentBlocks = received[0].message.content as unknown as Array<Record<string, unknown>>;
    expect(sentBlocks).toContainEqual({
      type: "image",
      source: { type: "base64", media_type: "image/png", data: "iVBORw0KGgo=" },
    });
  } finally {
    manager.closeAll();
  }
});

test("SDK provider/models enforces explicit discovery deadline even if supportedModels hangs", async () => {
  let closed = false;
  const frames: Array<Record<string, unknown>> = [];
  const server = new ProviderRpcServer({
    loadConfig: () => ({ transport: "sdk" }),
    discoveryTimeoutMs: 30,
    sdkDeps: {
      executableDeps: { which: () => "/fixture/claude", exists: () => true },
      queryFn: () =>
        ({
          [Symbol.asyncIterator]: () => (async function* () {})(),
          close: () => {
            closed = true;
          },
          supportedModels: () => new Promise(() => {}),
          accountInfo: () => new Promise(() => {}),
        }) as unknown as Query,
    },
    write(frame) {
      frames.push(frame as Record<string, unknown>);
    },
  });
  await server.handleMessage({
    jsonrpc: "2.0",
    id: 99,
    method: "provider/models",
    params: { kind: "claude-sdk", base_url: "https://api.anthropic.com/v1" },
  });
  expect(closed).toBe(true);
  expect(frames[0]).toMatchObject({
    id: 99,
    result: {
      models: [],
      error: { kind: "timeout" },
    },
  });
});

describe("SDK child env binding for base_url and headers", () => {
  test.each([
    ["anthropic", "sdk"],
    ["claude-sdk", "auto"],
  ] as const)("rejects ambient OAuth on a custom endpoint for %s in %s mode", async (kind, transport) => {
    const previousToken = process.env.CLAUDE_CODE_OAUTH_TOKEN;
    process.env.CLAUDE_CODE_OAUTH_TOKEN = "fixture-ambient-oauth";
    const frames: unknown[] = [];
    let queries = 0;
    const server = new ProviderRpcServer({
      loadConfig: () => ({ transport }),
      write: (frame) => { frames.push(frame); },
      sdkDeps: {
        executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
        queryFn: () => {
          queries += 1;
          throw new Error("Unexpected SDK query");
        },
      },
    });
    const params = sdkParams({ kind, base_url: "https://gateway.example.com/v1", credential: null });
    try {
      await server.handleMessage({ jsonrpc: "2.0", id: 1, method: "provider/models", params });
      await server.handleMessage({ jsonrpc: "2.0", id: 2, method: "provider/stream_start", params });
      expect(frames).toHaveLength(2);
      for (const frame of frames) {
        expect(frame).toMatchObject({
          error: { message: "Claude OAuth credentials require the default Anthropic base_url" },
        });
      }
      expect(queries).toBe(0);
      expect(server.activeStreamCount).toBe(0);
    } finally {
      server.shutdownAll();
      if (previousToken === undefined) delete process.env.CLAUDE_CODE_OAUTH_TOKEN;
      else process.env.CLAUDE_CODE_OAUTH_TOKEN = previousToken;
    }
  });

  test.each([
    ["CLAUDE_CODE_OAUTH_TOKEN", "fixture-ambient-oauth"],
    ["ANTHROPIC_API_KEY", "sk-ant-oat-fixture-key"],
    ["ANTHROPIC_AUTH_TOKEN", "sk-ant-oat-fixture-bearer"],
  ])("blocks custom SDK endpoints when %s supplies an OAuth token", (key, token) => {
    const ambient = { [key]: token };
    const params = { base_url: "https://gateway.example.com/v1", credential: null };
    expect(() => buildSdkChildEnv(params, {}, ambient)).toThrow("default Anthropic base_url");

    const boundEnv = buildSdkChildEnv({ ...params, credential: { token: "fixture-api-key" } }, {}, ambient);
    expect(boundEnv).toEqual({
      ANTHROPIC_BASE_URL: "https://gateway.example.com",
      ANTHROPIC_API_KEY: "fixture-api-key",
    });

    const defaultEnv = buildSdkChildEnv({
      ...params, base_url: "https://api.anthropic.com/v1",
    }, {}, { ...ambient, ANTHROPIC_BASE_URL: params.base_url });
    expect(defaultEnv).toEqual(ambient);
  });

  test("normalizeAnthropicBaseUrl and formatAnthropicCustomHeaders validate and format cleanly", () => {
    expect(normalizeAnthropicBaseUrl("https://proxy.example.com/v1")).toBe("https://proxy.example.com");
    expect(normalizeAnthropicBaseUrl("https://proxy.example.com/v1/")).toBe("https://proxy.example.com");
    expect(normalizeAnthropicBaseUrl("http://127.0.0.1:8080/anthropic/v1")).toBe(
      "http://127.0.0.1:8080/anthropic",
    );
    expect(normalizeAnthropicBaseUrl("http://127.0.0.1:8080/anthropic/v1/")).toBe(
      "http://127.0.0.1:8080/anthropic",
    );
    expect(normalizeAnthropicBaseUrl("http://127.0.0.1:8080/v10")).toBe(
      "http://127.0.0.1:8080/v10",
    );
    expect(() => normalizeAnthropicBaseUrl("not a url")).toThrow(/invalid provider URL/i);
    expect(() => normalizeAnthropicBaseUrl("ftp://proxy.example.com/v1")).toThrow(
      /invalid provider URL/i,
    );

    expect(formatAnthropicCustomHeaders(undefined)).toBeUndefined();
    expect(formatAnthropicCustomHeaders({})).toBeUndefined();
    expect(
      formatAnthropicCustomHeaders({ "X-Tenant": "acme", "X-Route": "pool-2" }),
    ).toBe("X-Tenant: acme\nX-Route: pool-2");
    expect(() => formatAnthropicCustomHeaders({ "X-Bad\nInjected": "1" })).toThrow(/newline/i);
    expect(() => formatAnthropicCustomHeaders({ "X-Good": "val\r\nEvil: 1" })).toThrow(/newline/i);
    expect(() => formatAnthropicCustomHeaders({ "X-Bad:Name": "1" })).toThrow(/header name/i);

    const envFromAmbient = buildSdkChildEnv(
      {
        base_url: "https://api.anthropic.com/v1",
        credential: { token: "sk-bound" },
        headers: undefined,
      },
      {},
      {
        ANTHROPIC_BASE_URL: "https://ambient-leak.example.com",
        ANTHROPIC_CUSTOM_HEADERS: "X-Ambient: leak",
        ANTHROPIC_AUTH_TOKEN: "ambient-bearer",
      },
    );
    expect(envFromAmbient.ANTHROPIC_API_KEY).toBe("sk-bound");
    expect("ANTHROPIC_BASE_URL" in envFromAmbient).toBe(false);
    expect("ANTHROPIC_CUSTOM_HEADERS" in envFromAmbient).toBe(false);
    expect("ANTHROPIC_AUTH_TOKEN" in envFromAmbient).toBe(false);
  });

  test("stream() and discoverModels() forward bound base_url + headers and scrub ambient overrides on default endpoint", async () => {
    const capturedEnvs: Array<Record<string, string | undefined> | undefined> = [];
    const manager = new SdkSessionManager({
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
      queryFn: ({ options }) => {
        capturedEnvs.push(options?.env);
        async function* run(): AsyncGenerator<SDKMessage, void> {
          yield { type: "result", subtype: "success", is_error: false, result: "ok" } as SDKMessage;
        }
        return createMockQueryHandle(run(), {
          models: [
            {
              value: "opus",
              resolvedModel: "claude-opus-4-6",
              displayName: "Claude Opus 4.6",
              description: "Flagship",
            },
          ],
          account: { email: "dev@example.com" },
        });
      },
    });

    const prevBaseUrl = process.env.ANTHROPIC_BASE_URL;
    const prevHeaders = process.env.ANTHROPIC_CUSTOM_HEADERS;
    process.env.ANTHROPIC_BASE_URL = "https://ambient-override.invalid";
    process.env.ANTHROPIC_CUSTOM_HEADERS = "X-Ambient: should-be-scrubbed";

    try {
      // 1. discoverModels() with custom base_url + headers forwards normalized URL and formatted headers.
      const customDiscovery = await manager.discoverModels(
        {
          kind: "claude-sdk",
          provider_id: "anthropic-gateway",
          base_url: "https://gateway.example.com/anthropic/v1",
          credential: { token: "sk-gw-1", account_id: "acct-gw" },
          headers: { "X-Tenant-Id": "acme", "X-Region": "us-east" },
        },
        { transport: "sdk" },
      );
      expect(customDiscovery.error).toBeNull();
      expect(customDiscovery.auth).toBe("credentialed");
      expect(capturedEnvs[0]?.ANTHROPIC_API_KEY).toBe("sk-gw-1");
      expect(capturedEnvs[0]?.ANTHROPIC_BASE_URL).toBe("https://gateway.example.com/anthropic");
      expect(capturedEnvs[0]?.ANTHROPIC_CUSTOM_HEADERS).toBe(
        "X-Tenant-Id: acme\nX-Region: us-east",
      );

      // 2. stream() with custom base_url + headers forwards normalized URL and formatted headers.
      await manager.stream(
        sdkParams({
          kind: "claude-sdk",
          provider_id: "anthropic-gateway",
          base_url: "https://gateway.example.com/v1/",
          credential: { token: "sk-gw-2", account_id: "acct-gw" },
          headers: { "X-Tenant-Id": "beta" },
        }),
        { transport: "sdk" },
        () => {},
        new AbortController().signal,
      );
      expect(capturedEnvs[1]?.ANTHROPIC_API_KEY).toBe("sk-gw-2");
      expect(capturedEnvs[1]?.ANTHROPIC_BASE_URL).toBe("https://gateway.example.com");
      expect(capturedEnvs[1]?.ANTHROPIC_CUSTOM_HEADERS).toBe("X-Tenant-Id: beta");

      // 3. discoverModels() on default Anthropic URL with no headers SCRUBS ambient ANTHROPIC_BASE_URL and ANTHROPIC_CUSTOM_HEADERS!
      const defaultDiscovery = await manager.discoverModels(
        {
          kind: "claude-sdk",
          provider_id: "anthropic",
          base_url: "https://api.anthropic.com/v1",
          credential: { token: "sk-direct-1", account_id: "acct-direct" },
        },
        { transport: "sdk" },
      );
      expect(defaultDiscovery.error).toBeNull();
      expect(capturedEnvs[2]?.ANTHROPIC_API_KEY).toBe("sk-direct-1");
      expect(capturedEnvs[2]?.ANTHROPIC_BASE_URL).toBeUndefined();
      expect("ANTHROPIC_BASE_URL" in (capturedEnvs[2] ?? {})).toBe(false);
      expect(capturedEnvs[2]?.ANTHROPIC_CUSTOM_HEADERS).toBeUndefined();
      expect("ANTHROPIC_CUSTOM_HEADERS" in (capturedEnvs[2] ?? {})).toBe(false);

      // 4. stream() on default Anthropic URL with no headers SCRUBS ambient ANTHROPIC_BASE_URL and ANTHROPIC_CUSTOM_HEADERS!
      await manager.stream(
        sdkParams({
          kind: "claude-sdk",
          provider_id: "anthropic",
          base_url: "https://api.anthropic.com/v1",
          credential: { token: "sk-direct-2", account_id: "acct-direct" },
          headers: undefined,
        }),
        { transport: "sdk" },
        () => {},
        new AbortController().signal,
      );
      expect(capturedEnvs[3]?.ANTHROPIC_API_KEY).toBe("sk-direct-2");
      expect(capturedEnvs[3]?.ANTHROPIC_BASE_URL).toBeUndefined();
      expect("ANTHROPIC_BASE_URL" in (capturedEnvs[3] ?? {})).toBe(false);
      expect(capturedEnvs[3]?.ANTHROPIC_CUSTOM_HEADERS).toBeUndefined();
      expect("ANTHROPIC_CUSTOM_HEADERS" in (capturedEnvs[3] ?? {})).toBe(false);

      // 5. Malformed headers containing CR/LF are rejected cleanly in both stream() and discoverModels().
      await expect(
        manager.stream(
          sdkParams({
            kind: "claude-sdk",
            headers: { "X-Bad": "ok\nX-Injected: bad" },
          }),
          { transport: "sdk" },
          () => {},
          new AbortController().signal,
        ),
      ).rejects.toThrow(/newline/i);

      const badHeaderDiscovery = await manager.discoverModels(
        {
          kind: "claude-sdk",
          provider_id: "anthropic",
          base_url: "https://api.anthropic.com/v1",
          headers: { "X-Bad": "ok\r\nX-Injected: bad" },
        },
        { transport: "sdk" },
      );
      expect(badHeaderDiscovery.auth).toBe("unauthenticated");
      expect(badHeaderDiscovery.error?.kind).toBe("transport");
      expect(badHeaderDiscovery.error?.message).toMatch(/newline/i);
    } finally {
      manager.closeAll();
      if (prevBaseUrl === undefined) delete process.env.ANTHROPIC_BASE_URL;
      else process.env.ANTHROPIC_BASE_URL = prevBaseUrl;
      if (prevHeaders === undefined) delete process.env.ANTHROPIC_CUSTOM_HEADERS;
      else process.env.ANTHROPIC_CUSTOM_HEADERS = prevHeaders;
    }
  });
});

describe("SDK transport empty-turn handling (#25)", () => {
  const messageStart = {
    type: "stream_event",
    event: {
      type: "message_start",
      message: {
        usage: { input_tokens: 3, cache_read_input_tokens: 31713, cache_creation_input_tokens: 226133 },
      },
    },
  };

  async function runTurn(frames: unknown[]): Promise<{ events: ProviderEvent[]; error?: unknown; closed: boolean }> {
    let closed = false;
    const mockQuery: SdkQueryFn = () => {
      async function* run(): AsyncGenerator<SDKMessage, void> {
        for (const frame of frames) yield frame as SDKMessage;
      }
      return createMockQueryHandle(run(), {
        onClose: () => {
          closed = true;
        },
      });
    };
    const manager = new SdkSessionManager({
      queryFn: mockQuery,
      executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
    });
    const events: ProviderEvent[] = [];
    let error: unknown;
    try {
      await manager.stream(
        sdkParams(),
        { transport: "sdk" },
        (evs) => {
          events.push(...evs);
        },
        new AbortController().signal,
      );
    } catch (err) {
      error = err;
    } finally {
      manager.closeAll();
    }
    return { events, error, closed };
  }

  test("iterator end without result and without message_stop is a stream_interrupted ProviderError", async () => {
    const { events, error, closed } = await runTurn([messageStart]);
    expect(error).toMatchObject({ name: "ProviderError", kind: "stream_interrupted" });
    expect(events.some((e) => e.type === "message_finished")).toBe(false);
    expect(closed).toBe(true);
  });

  test("successful result with no content and no stop_reason is a stream_interrupted ProviderError", async () => {
    const { events, error, closed } = await runTurn([
      messageStart,
      { type: "result", subtype: "success", is_error: false, result: "" },
    ]);
    expect(error).toMatchObject({ name: "ProviderError", kind: "stream_interrupted" });
    expect(events.some((e) => e.type === "message_finished")).toBe(false);
    expect(closed).toBe(true);
  });

  test("genuine empty end_turn with a stop_reason still finishes as stop", async () => {
    const { events, error } = await runTurn([
      messageStart,
      {
        type: "stream_event",
        event: { type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 1 } },
      },
      { type: "stream_event", event: { type: "message_stop" } },
      { type: "result", subtype: "success", is_error: false, result: "" },
    ]);
    expect(error).toBeUndefined();
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "stop" });
  });

  test("an empty started block and a result without stop_reason is a stream_interrupted ProviderError", async () => {
    const { events, error, closed } = await runTurn([
      messageStart,
      {
        type: "stream_event",
        event: { type: "content_block_start", index: 0, content_block: { type: "thinking", thinking: "" } },
      },
      { type: "result", subtype: "success", is_error: false, result: "", stop_reason: null },
    ]);
    expect(error).toMatchObject({ name: "ProviderError", kind: "stream_interrupted" });
    expect(events.some((e) => e.type === "message_finished")).toBe(false);
    expect(closed).toBe(true);
  });

  test("a result-only empty end_turn takes its stop_reason from the result and finishes as stop", async () => {
    const { events, error } = await runTurn([
      { type: "result", subtype: "success", is_error: false, result: "", stop_reason: "end_turn" },
    ]);
    expect(error).toBeUndefined();
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "stop" });
  });

  test("streamed text without message_stop is not repeated from the result text", async () => {
    const { events, error } = await runTurn([
      messageStart,
      {
        type: "stream_event",
        event: { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
      },
      {
        type: "stream_event",
        event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "Hello." } },
      },
      { type: "stream_event", event: { type: "content_block_stop", index: 0 } },
      { type: "result", subtype: "success", is_error: false, result: "Hello.", stop_reason: "end_turn" },
    ]);
    expect(error).toBeUndefined();
    const text = events.filter((e) => e.type === "text_delta").map((e) => (e as { delta: string }).delta);
    expect(text).toEqual(["Hello."]);
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "stop" });
  });

  test("a result-only refusal with text keeps the text and finishes as refusal (#26)", async () => {
    const { events, error } = await runTurn([
      { type: "result", subtype: "success", is_error: false, result: "I cannot help with that.", stop_reason: "refusal" },
    ]);
    expect(error).toBeUndefined();
    const text = events.filter((e) => e.type === "text_delta").map((e) => (e as { delta: string }).delta);
    expect(text).toEqual(["I cannot help with that."]);
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "refusal" });
  });

  test("a result-only empty refusal finishes as refusal, not an error (#26)", async () => {
    const { events, error } = await runTurn([
      { type: "result", subtype: "success", is_error: false, result: "", stop_reason: "refusal" },
    ]);
    expect(error).toBeUndefined();
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "refusal" });
  });

  test("a streamed refusal without message_stop is not repeated and stays a refusal (#26)", async () => {
    const { events, error } = await runTurn([
      messageStart,
      {
        type: "stream_event",
        event: { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } },
      },
      {
        type: "stream_event",
        event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "I cannot help." } },
      },
      { type: "stream_event", event: { type: "content_block_stop", index: 0 } },
      { type: "stream_event", event: { type: "message_delta", delta: { stop_reason: "refusal" } } },
      { type: "result", subtype: "success", is_error: false, result: "I cannot help.", stop_reason: "refusal" },
    ]);
    expect(error).toBeUndefined();
    const text = events.filter((e) => e.type === "text_delta").map((e) => (e as { delta: string }).delta);
    expect(text).toEqual(["I cannot help."]);
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "refusal" });
  });

  test("successful result with a stop_reason but no message_stop still finishes as stop", async () => {
    const { events, error } = await runTurn([
      messageStart,
      { type: "stream_event", event: { type: "message_delta", delta: { stop_reason: "end_turn" } } },
      { type: "result", subtype: "success", is_error: false, result: "" },
    ]);
    expect(error).toBeUndefined();
    const finished = events.filter((e) => e.type === "message_finished");
    expect(finished).toHaveLength(1);
    expect(finished[0]).toMatchObject({ finish: "stop" });
  });
});

test("SDK transport maps an empty stop_reason refusal turn to finish refusal, not an error (#26)", async () => {
  const mockQuery: SdkQueryFn = () => {
    async function* run(): AsyncGenerator<SDKMessage, void> {
      yield { type: "stream_event", event: { type: "message_start", message: { usage: { input_tokens: 4 } } } } as unknown as SDKMessage;
      yield {
        type: "stream_event",
        event: { type: "message_delta", delta: { stop_reason: "refusal" }, usage: { output_tokens: 1 } },
      } as unknown as SDKMessage;
      yield { type: "stream_event", event: { type: "message_stop" } } as unknown as SDKMessage;
      yield { type: "result", subtype: "success", is_error: false, result: "" } as unknown as SDKMessage;
    }
    return createMockQueryHandle(run());
  };
  const manager = new SdkSessionManager({
    queryFn: mockQuery,
    executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
  });
  const events: ProviderEvent[] = [];
  try {
    await manager.stream(
      sdkParams(),
      { transport: "sdk" },
      (evs) => {
        events.push(...evs);
      },
      new AbortController().signal,
    );
  } finally {
    manager.closeAll();
  }
  const finished = events.filter((e) => e.type === "message_finished");
  expect(finished).toHaveLength(1);
  expect(finished[0]).toMatchObject({ finish: "refusal" });
});

test("SDK transport enforces discovered supportedEffortLevels and rejects non-thinking Claude < 3.7", async () => {
  const manager = new SdkSessionManager({
    queryFn: () => {
      async function* run(): AsyncGenerator<SDKMessage, void> {
        yield {
          type: "result",
          subtype: "success",
          is_error: false,
          result: "ok",
          stop_reason: "end_turn",
        } as unknown as SDKMessage;
      }
      return createMockQueryHandle(run(), {
        models: [
          {
            value: "sonnet",
            resolvedModel: "claude-sonnet-4-6",
            displayName: "Claude Sonnet 4.6",
            description: "Balanced",
            supportsEffort: true,
            supportedEffortLevels: ["low", "medium", "high"],
            supportsAdaptiveThinking: true,
          },
        ],
        account: { email: "dev@example.com" },
      });
    },
    executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
  });

  try {
    await manager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );

    // Supported effort ("high") and explicit disable ("none") succeed.
    await manager.stream(
      sdkParams({ model: "claude-sonnet-4-6", reasoning_effort: "high" }),
      { transport: "sdk" },
      () => {},
      new AbortController().signal,
    );
    await manager.stream(
      sdkParams({
        session: "hysec_9876543210abcdefghij",
        model: "claude-sonnet-4-6",
        reasoning_effort: "none",
      }),
      { transport: "sdk" },
      () => {},
      new AbortController().signal,
    );

    // Unsupported effort ("max") on claude-sonnet-4-6 is rejected with ProviderError("incompatible").
    await expect(
      manager.stream(
        sdkParams({ model: "claude-sonnet-4-6", reasoning_effort: "max" }),
        { transport: "sdk" },
        () => {},
        new AbortController().signal,
      ),
    ).rejects.toThrow(/claude-sonnet-4-6.*does not support `max` reasoning effort \(supported: low, medium, high\)/);

    // Non-thinking Claude 3.5 rejects active efforts before spawning a session.
    await expect(
      manager.stream(
        sdkParams({ model: "claude-3-5-sonnet-20241022", reasoning_effort: "medium" }),
        { transport: "sdk" },
        () => {},
        new AbortController().signal,
      ),
    ).rejects.toThrow(/claude-3-5-sonnet-20241022.*does not support `medium` reasoning effort/);
  } finally {
    manager.closeAll();
  }
});

test("SDK transport handles none and minimal per model, before and after discovery", async () => {
  const seen: Array<Record<string, unknown>> = [];
  const model = (id: string, levels?: string[], alias = id) => ({
    value: alias,
    resolvedModel: id,
    displayName: id,
    description: "",
    supportsEffort: levels !== undefined,
    supportsAdaptiveThinking: levels !== undefined,
    ...(levels ? { supportedEffortLevels: levels } : {}),
  });
  const manager = new SdkSessionManager({
    queryFn: (input) => {
      const { thinking, effort } = input.options ?? {};
      seen.push({ thinking, effort });
      async function* run(): AsyncGenerator<SDKMessage, void> {
        yield { type: "result", subtype: "success", is_error: false, result: "ok", stop_reason: "end_turn" } as unknown as SDKMessage;
      }
      return createMockQueryHandle(run(), {
        models: [
          model("claude-sonnet-4-6", ["low", "medium", "high"]),
          model("claude-haiku-4-5"),
          model("claude-haiku-5-5", ["low", "medium", "high", "xhigh", "max"], "haiku"),
          model("claude-opus-5-6", ["low", "medium", "high", "xhigh", "max"], "opus"),
        ] as never,
        account: { email: "dev@example.com" },
      });
    },
    executableDeps: { which: () => "/usr/bin/claude", exists: () => true },
  });
  let turn = 0;
  const options = async (name: string, reasoning_effort: ReasoningEffort) => {
    seen.length = 0;
    turn += 1;
    await manager.stream(
      sdkParams({ session: `hysec_${String(turn).padStart(20, "0")}`, model: name, reasoning_effort }),
      { transport: "sdk" },
      () => {},
      new AbortController().signal,
    );
    return seen[0];
  };
  const disabled = { thinking: { type: "disabled" }, effort: undefined };
  const omitted = { thinking: undefined, effort: undefined };
  try {
    // The SDK has no `minimal` level. A refusal lets the host step down to `low` with a warning.
    const refused = /`claude-sonnet-4-6` does not support `minimal` reasoning effort/;
    await expect(options("claude-sonnet-4-6", "minimal")).rejects.toThrow(refused);
    // Nothing says that these refuse `disabled`, and the SDK would think without it.
    for (const name of ["haiku", "opus", "glm-5"]) {
      expect(await options(name, "none")).toEqual(disabled);
    }
    await manager.discoverModels(
      { kind: "anthropic", provider_id: "anthropic", base_url: "https://api.anthropic.com/v1" },
      { transport: "sdk" },
    );
    await expect(options("claude-sonnet-4-6", "minimal")).rejects.toThrow(refused);
    // Discovery says which model an alias is.
    expect(await options("haiku", "none")).toEqual(disabled);
    expect(await options("opus", "none")).toEqual(omitted);
    expect(await options("opus", "high")).toEqual({
      thinking: { type: "adaptive", display: "summarized" },
      effort: "high",
    });
    // Budget models list no effort levels, and take a token budget instead.
    expect(await options("claude-haiku-4-5", "high")).toEqual({
      thinking: { type: "enabled", budgetTokens: 16000, display: "summarized" },
      effort: undefined,
    });
    expect(await options("claude-haiku-4-5", "minimal")).toEqual(disabled);
    expect(await options("claude-3-5-sonnet-20241022", "minimal")).toEqual(disabled);
    expect(await options("claude-opus-5", "none")).toEqual(disabled);
    for (const name of ["claude-opus-5-5", "claude-opus-5-6", "claude-sonnet-5-5", "claude-sonnet-5-6", "claude-fable-5-2"]) {
      expect(await options(name, "none")).toEqual(omitted);
    }
  } finally {
    manager.closeAll();
  }
});
