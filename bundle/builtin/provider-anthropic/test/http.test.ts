import { describe, expect, test } from "bun:test";
import { ProviderRpcServer } from "../src/rpc";
import { randomUUID } from "node:crypto";
import {
  discoverMessagesModels,
  MAX_CATALOG_PAGE_BYTES,
  streamMessages,
} from "../src/transport_messages";
import { type Message, ProviderError, type ProviderEvent, type ProviderStreamStartParams } from "../src/types";

const SESSION = "hysec_0123456789abcdefghij";

function makeReq(
  baseUrl: string,
  model: string,
  overrides: Partial<ProviderStreamStartParams> = {},
): ProviderStreamStartParams {
  return {
    stream_id: randomUUID(),
    kind: "anthropic",
    provider_id: "anthropic",
    base_url: baseUrl,
    credential: { token: "test-token", account_id: null },
    session: SESSION,
    message: randomUUID(),
    model,
    system: null,
    messages: [
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "hello" }],
      },
    ],
    tools: [],
    prompt_cache: true,
    images: false,
    ...overrides,
  };
}

function sseResponse(frames: string[], chunkSize = 37): Response {
  const payload = frames.map((f) => `${f}\r\n\r\n`).join("");
  const bytes = new TextEncoder().encode(payload);
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (let i = 0; i < bytes.length; i += chunkSize) {
        controller.enqueue(bytes.slice(i, i + chunkSize));
      }
      controller.close();
    },
  });
  return new Response(stream, {
    status: 200,
    headers: { "content-type": "text/event-stream" },
  });
}

describe("Anthropic Messages HTTP transport (ported from Rust http.rs)", () => {
  test("catalog discovery sends auth & version headers, paginates after_id, and handles 401", async () => {
    const seen: Array<{ url: string; headers: Headers }> = [];
    const server = Bun.serve({
      port: 0,
      fetch(req) {
        seen.push({ url: req.url, headers: req.headers });
        const url = new URL(req.url);
        if (req.headers.get("x-api-key") === "bad") {
          return new Response("", { status: 401 });
        }
        if (!req.headers.get("x-api-key")) {
          return new Response("", { status: 401 });
        }
        if (url.searchParams.get("after_id") === "claude-1") {
          return Response.json({
            data: [{ id: "claude-2", display_name: "Claude 2", max_output_tokens: 8192 }],
            has_more: false,
          });
        }
        return Response.json({
          data: [{ id: "claude-1", display_name: "Claude 1", context_window: 200000 }],
          has_more: true,
          last_id: "claude-1",
        });
      },
    });

    try {
      const baseUrl = `http://127.0.0.1:${server.port}/v1`;
      const ok = await discoverMessagesModels({
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: { token: "AnthropicKey" },
      });
      expect(ok.auth).toBe("credentialed");
      expect(ok.error).toBeNull();
      expect(ok.models).toEqual([
        { id: "claude-1", display_name: "Claude 1", context_limit: 200000 },
        { id: "claude-2", display_name: "Claude 2", output_limit: 8192 },
      ]);
      expect(seen[0].url).toBe(`${baseUrl}/models?limit=1000`);
      expect(seen[0].headers.get("x-api-key")).toBe("AnthropicKey");
      expect(seen[0].headers.get("anthropic-version")).toBe("2023-06-01");
      expect(seen[1].url).toBe(`${baseUrl}/models?after_id=claude-1`);

      const rejected = await discoverMessagesModels({
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: { token: "bad" },
      });
      expect(rejected.auth).toBe("auth_rejected");
      expect(rejected.models).toEqual([]);

      const required = await discoverMessagesModels({
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: null,
      });
      expect(required.auth).toBe("auth_required");
    } finally {
      server.stop(true);
    }
  });

  test("in-stream error frames classify status, retry_after cap, and preserve prior partial deltas", async () => {
    const CONCURRENCY = "Concurrency limit exceeded for account, please retry later";
    const cases = [
      {
        label: "rate_limit",
        frames: [
          `event: error\ndata: {"type":"error","error":{"type":"rate_limit_error","message":"${CONCURRENCY}","retry_after":99}}`,
        ],
        expectedKind: "http_status" as const,
        expectedStatus: 429,
        expectedRetryAfterMs: 30_000,
      },
      {
        label: "untyped_gateway",
        frames: [`data: {"error":{"message":"${CONCURRENCY}"}}`],
        expectedKind: "http" as const,
        expectedStatus: undefined,
      },
      {
        label: "overloaded",
        frames: [`event: error\ndata: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}`],
        expectedKind: "http_status" as const,
        expectedStatus: 529,
      },
      {
        label: "invalid_request",
        frames: [
          `event: error\ndata: {"type":"error","error":{"type":"invalid_request_error","message":"messages: field required"}}`,
        ],
        expectedKind: "http_status" as const,
        expectedStatus: 400,
      },
    ];

    for (const c of cases) {
      let caught: unknown;
      try {
        await streamMessages(
          makeReq("http://mock.local/v1", "claude-sonnet-4"),
          () => {},
          new AbortController().signal,
          async () => sseResponse(c.frames),
        );
      } catch (err) {
        caught = err;
      }
      expect(caught).toBeInstanceOf(ProviderError);
      const pe = caught as ProviderError;
      expect(pe.kind).toBe(c.expectedKind);
      expect(pe.status).toBe(c.expectedStatus);
      if (c.expectedRetryAfterMs !== undefined) {
        expect(pe.retryAfterMs).toBe(c.expectedRetryAfterMs);
      }
      if (c.expectedStatus === 400) {
        expect(pe.message.startsWith("in-stream error")).toBe(true);
      }
    }

    // Post-delta partial text is emitted before throwing 429 error.
    const emitted: ProviderEvent[] = [];
    let partialErr: unknown;
    try {
      await streamMessages(
        makeReq("http://mock.local/v1", "claude-sonnet-4"),
        (evs) => {
          emitted.push(...evs);
        },
        new AbortController().signal,
        async () =>
          sseResponse([
            `data: {"type":"message_start","message":{}}`,
            `data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
            `data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}`,
            `event: error\ndata: {"type":"error","error":{"type":"rate_limit_error","message":"${CONCURRENCY}"}}`,
          ]),
      );
    } catch (err) {
      partialErr = err;
    }
    const text = emitted
      .filter((e): e is Extract<ProviderEvent, { type: "text_delta" }> => e.type === "text_delta")
      .map((e) => e.delta)
      .join("");
    expect(text).toBe("partial");
    expect((partialErr as ProviderError).status).toBe(429);
    expect((partialErr as ProviderError).message).toContain(CONCURRENCY);
  });

  test("HTTP POST sends cache breakpoints, signed thinking, and merges thinking-binding beta header", async () => {
    const captured: Array<{ path: string; headers: Headers; body: Record<string, unknown> }> = [];
    const server = Bun.serve({
      port: 0,
      async fetch(req) {
        const url = new URL(req.url);
        const body = (await req.json()) as Record<string, unknown>;
        captured.push({ path: url.pathname, headers: req.headers, body });
        return sseResponse([
          `data: {"type":"message_start","message":{"id":"msg_1","model":"claude-opus-4-7","usage":{"input_tokens":10,"output_tokens":1}}}`,
          `data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
          `data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"mock anthropic delta"}}`,
          `data: {"type":"content_block_stop","index":0}`,
          `data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}`,
          `data: {"type":"message_stop"}`,
        ]);
      },
    });

    try {
      const baseUrl = `http://127.0.0.1:${server.port}`;
      const evs: ProviderEvent[] = [];
      await streamMessages(
        makeReq(baseUrl, "anthropic/claude-sonnet-4-20250514", {
          system: "be helpful",
          max_output_tokens: 128,
          tools: [
            {
              name: "read",
              description: "read a file",
              input_schema: { type: "object", properties: { path: { type: "string" } }, required: ["path"] },
            },
          ],
        }),
        (batch) => {
          evs.push(...batch);
        },
        new AbortController().signal,
      );
      expect(evs.some((e) => e.type === "text_delta" && e.delta === "mock anthropic delta")).toBe(true);
      expect(captured[0].path).toBe("/messages");
      expect(captured[0].headers.get("x-api-key")).toBe("test-token");
      expect(captured[0].headers.get("anthropic-version")).toBe("2023-06-01");
      expect((captured[0].body.system as Array<Record<string, unknown>>)[0].cache_control).toEqual({
        type: "ephemeral",
      });
      expect((captured[0].body.tools as Array<Record<string, unknown>>)[0].cache_control).toEqual({
        type: "ephemeral",
      });

      // Turn 2 with signed thinking + custom Anthropic-Beta header merges thinking-binding beta once.
      const turn2Messages: Message[] = [
        { role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "start" }] },
        {
          role: "assistant",
          id: randomUUID(),
          agent: "build",
          model: "claude-opus-4-7",
          parts: [
            {
              type: "reasoning",
              id: randomUUID(),
              text: "reason",
              provider_data: { type: "thinking", thinking: "reason", signature: "sig_1" },
            },
            {
              type: "tool",
              id: randomUUID(),
              call_id: randomUUID(),
              name: "bash",
              state: { phase: "completed", input: {}, output: "ok", time_ms: 1 },
              provider_data: { call_id: "toolu_1" },
            },
          ],
        },
      ];
      await streamMessages(
        makeReq(baseUrl, "anthropic/claude-opus-4-7", {
          messages: turn2Messages,
          reasoning_effort: "high",
          headers: { "Anthropic-Beta": "interleaved-thinking-2025-05-14" },
        }),
        () => {},
        new AbortController().signal,
      );
      const beta = captured[1].headers.get("anthropic-beta") ?? "";
      expect(beta).toContain("interleaved-thinking-2025-05-14");
      expect(beta.match(/thinking-binding-controls-2026-08-01/g)?.length).toBe(1);
    } finally {
      server.stop(true);
    }
  });

  test("out-of-band HTTP 429 parses Retry-After header", async () => {
    let err: unknown;
    try {
      await streamMessages(
        makeReq("http://mock.local/v1", "claude-sonnet-4"),
        () => {},
        new AbortController().signal,
        async () =>
          new Response(JSON.stringify({ error: { type: "rate_limit_error", message: "slow down" } }), {
            status: 429,
            headers: { "retry-after": "5" },
          }),
      );
    } catch (e) {
      err = e;
    }
    expect(err).toBeInstanceOf(ProviderError);
    expect((err as ProviderError).status).toBe(429);
    expect((err as ProviderError).retryAfterMs).toBe(5000);
    expect((err as ProviderError).message).toContain("slow down");
  });
});

test.each([
  ["HTTP error body", 503, "x".repeat(8192), "http_status"],
  ["unterminated SSE line", 200, "x".repeat(65536), "decode"],
  ["unterminated SSE event", 200, "data:" + "x".repeat(65530) + "\n", "decode"],
] as const)("%s is cancelled and reported by stream_end", async (_, status, chunk, kind) => {
  const bytes = new TextEncoder().encode(chunk);
  let pulls = 0;
  let cancelled = false;
  const end = Promise.withResolvers<unknown>();
  const server = new ProviderRpcServer({
    loadConfig: () => ({ transport: "messages" }),
    fetchFn: async () => new Response(new ReadableStream({
      pull(controller) {
        if (++pulls > 70) controller.close();
        else controller.enqueue(bytes);
      },
      cancel() { cancelled = true; },
    }), { status }),
    write(frame) {
      const msg = frame as { method?: string; params?: unknown };
      if (msg.method === "provider/stream_end") end.resolve(msg.params);
    },
  });
  await server.handleMessage({ jsonrpc: "2.0", id: 1, method: "provider/stream_start",
    params: makeReq("https://fixture.invalid", "claude"),
  });
  expect(await end.promise).toMatchObject({ error: { kind } });
  expect(cancelled).toBe(true);
  expect(pulls).toBeLessThanOrEqual(status === 503 ? 2 : 66);
});

test("authenticated Messages completion and catalog requests reject 3xx redirects without forwarding credentials", async () => {
  let stolenRequests = 0;
  const server = Bun.serve({
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === "/steal") {
        stolenRequests++;
        return Response.json({ stolen: true });
      }
      if (url.pathname === "/v1/messages") {
        return new Response("moved", {
          status: 307,
          headers: { location: `${url.origin}/steal` },
        });
      }
      if (url.pathname === "/v1/models") {
        return new Response("moved", {
          status: 302,
          headers: { location: `${url.origin}/steal` },
        });
      }
      return new Response("not found", { status: 404 });
    },
  });

  try {
    const baseUrl = `http://127.0.0.1:${server.port}/v1`;
    let caught: unknown;
    try {
      await streamMessages(
        makeReq(baseUrl, "claude-opus-4-6", {
          credential: { token: "secret-api-key", account_id: null },
        }),
        () => {},
        new AbortController().signal,
      );
    } catch (err) {
      caught = err;
    }
    expect(caught).toBeInstanceOf(ProviderError);
    expect((caught as ProviderError).kind).toBe("http_status");
    expect((caught as ProviderError).status).toBe(307);
    expect((caught as ProviderError).message).toContain("redirect");

    const catalog = await discoverMessagesModels({
      kind: "anthropic",
      provider_id: "anthropic",
      base_url: baseUrl,
      credential: { token: "secret-api-key", account_id: null },
    });
    expect(catalog.models).toEqual([]);
    expect(catalog.error).toMatchObject({ kind: "http_status", status: 302 });
    expect(catalog.error?.message).toContain("redirect");
    expect(stolenRequests).toBe(0);
  } finally {
    server.stop(true);
  }
});

test("oversized catalog JSON response cancels reader immediately on byte overflow", async () => {
  const chunk = new TextEncoder().encode(" ".repeat(65536));
  const maxPulls = Math.ceil(MAX_CATALOG_PAGE_BYTES / chunk.byteLength) + 2;
  let pulls = 0;
  let cancelled = false;

  const result = await discoverMessagesModels(
    {
      kind: "anthropic",
      provider_id: "anthropic",
      base_url: "https://fixture.invalid/v1",
      credential: { token: "fixture-key" },
    },
    async () =>
      new Response(
        new ReadableStream<Uint8Array>({
          pull(controller) {
            if (++pulls > maxPulls + 10) controller.close();
            else controller.enqueue(chunk);
          },
          cancel() {
            cancelled = true;
          },
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      ),
  );

  expect(result.models).toEqual([]);
  expect(result.error?.kind).toBe("decode");
  expect(result.error?.message).toContain("bytes");
  expect(cancelled).toBe(true);
  expect(pulls).toBeLessThanOrEqual(maxPulls);
});

test("provider/models enforces explicit discovery deadline on stuck HTTP upstream", async () => {
  const frames: Array<Record<string, unknown>> = [];
  const server = new ProviderRpcServer({
    loadConfig: () => ({ transport: "messages" }),
    discoveryTimeoutMs: 30,
    fetchFn: (_input, init) =>
      new Promise<Response>((_, reject) => {
        init?.signal?.addEventListener(
          "abort",
          () => reject(init.signal?.reason ?? new Error("aborted")),
          { once: true },
        );
      }),
    write(frame) {
      frames.push(frame as Record<string, unknown>);
    },
  });
  await server.handleMessage({
    jsonrpc: "2.0",
    id: 42,
    method: "provider/models",
    params: { kind: "anthropic", base_url: "https://fixture.invalid/v1" },
  });
  expect(frames).toHaveLength(1);
  expect(frames[0]).toMatchObject({
    id: 42,
    result: {
      models: [],
      error: { kind: "timeout" },
    },
  });
});
