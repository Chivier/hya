import { describe, expect, test } from "bun:test";
import { randomUUID } from "node:crypto";
import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const BUNDLE_ROOT = join(import.meta.dir, "..");
const SESSION = "hysec_0123456789abcdefghij";
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

class StdioRpcClient {
  private readonly proc: ReturnType<typeof Bun.spawn>;
  private readonly reader: { read(): Promise<{ value?: Uint8Array; done: boolean }> };
  private readonly utf8 = new TextDecoder();
  private buffer = "";
  private readonly queue: Record<string, unknown>[] = [];
  private readonly waiters: Array<(frame: Record<string, unknown>) => void> = [];

  constructor(entrypoint: string, extraEnv: Record<string, string | undefined> = {}) {
    this.proc = Bun.spawn(["bun", "run", entrypoint], {
      stdin: "pipe",
      stdout: "pipe",
      stderr: "pipe",
      env: {
        ...process.env,
        HYA_BUNDLE_CONFIG_FILE: undefined,
        HYA_BUNDLE_CONFIG_PATH: undefined,
        XDG_CONFIG_HOME: "/nonexistent",
        ...extraEnv,
      },
    });
    this.reader = (this.proc.stdout as ReadableStream<Uint8Array>).getReader();
    void this.pump();
  }

  private async pump(): Promise<void> {
    try {
      while (true) {
        const { value, done } = await this.reader.read();
        if (done) break;
        this.buffer += this.utf8.decode(value, { stream: true });
        let nl = this.buffer.indexOf("\n");
        while (nl !== -1) {
          const line = this.buffer.slice(0, nl).trim();
          this.buffer = this.buffer.slice(nl + 1);
          if (line.length > 0) {
            const parsed = JSON.parse(line) as Record<string, unknown>;
            const waiter = this.waiters.shift();
            if (waiter) waiter(parsed);
            else this.queue.push(parsed);
          }
          nl = this.buffer.indexOf("\n");
        }
      }
    } catch {
      // process closed
    }
  }

  send(frame: unknown): void {
    const stdin = this.proc.stdin as { write: (data: string) => void };
    stdin.write(`${JSON.stringify(frame)}\n`);
  }

  nextFrame(timeoutMs = 5000): Promise<Record<string, unknown>> {
    if (this.queue.length > 0) {
      return Promise.resolve(this.queue.shift()!);
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("Timed out waiting for JSON-RPC frame")), timeoutMs);
      this.waiters.push((frame) => {
        clearTimeout(timer);
        resolve(frame);
      });
    });
  }

  async waitForExit(): Promise<number> {
    return await this.proc.exited;
  }

  kill(): void {
    try {
      this.proc.kill();
    } catch {
      // ignore
    }
  }
}

async function runStdioRoundTrip(entrypoint: string): Promise<void> {
  let releaseHangingStream: (() => void) | undefined;
  const discoveryStarted = Promise.withResolvers<void>();
  const releaseDiscovery = Promise.withResolvers<Response>();
  const mockServer = Bun.serve({
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === "/slow/models") {
        discoveryStarted.resolve();
        return releaseDiscovery.promise;
      }
      if (url.pathname === "/v1/models") {
        return Response.json({
          data: [{ id: "claude-opus-4-6", display_name: "Claude Opus 4.6" }],
          has_more: false,
        });
      }
      if (url.pathname === "/v1/messages") {
        const hang = req.headers.get("x-test-hang") === "1";
        if (hang) {
          const stream = new ReadableStream<Uint8Array>({
            start(controller) {
              controller.enqueue(
                new TextEncoder().encode(
                  `data: {"type":"message_start","message":{}}\r\n\r\n` +
                    `data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}\r\n\r\n` +
                    `data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"wait"}}\r\n\r\n`,
                ),
              );
              releaseHangingStream = () => {
                try {
                  controller.close();
                } catch {
                  // ignore
                }
              };
            },
          });
          return new Response(stream, {
            status: 200,
            headers: { "content-type": "text/event-stream" },
          });
        }
        const sse = [
          `data: {"type":"message_start","message":{"usage":{"input_tokens":11}}}`,
          `data: {"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
          `data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello from stdio"}}`,
          `data: {"type":"content_block_stop","index":0}`,
          `data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}`,
          `data: {"type":"message_stop"}`,
        ]
          .map((f) => `${f}\r\n\r\n`)
          .join("");
        return new Response(sse, {
          status: 200,
          headers: { "content-type": "text/event-stream" },
        });
      }
      return new Response("not found", { status: 404 });
    },
  });

  const client = new StdioRpcClient(entrypoint);
  try {
    // 1. initialize
    client.send({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocol_version: 1, host: { name: "hya-test", version: "0.0.0" } },
    });
    const init = await client.nextFrame();
    expect(init.id).toBe(1);
    expect(init.result).toEqual({
      protocol_version: 1,
      plugin: { id: "provider-anthropic", version: "0.4.5", kind: "bun" },
      hooks: [],
      tools: [],
      providers: [
        {
          kind: "anthropic",
          aliases: ["claude-sdk", "anthropic-sdk"],
          description: "Anthropic Messages & Claude Agent SDK",
          min_output_tokens: 1,
          prompt_cache: true,
          tool_images: true,
          reasoning_replay: "signed_current_turn",
          reasoning_variant_labels: ["low", "medium", "high", "xhigh", "max"],
          supports_subscription_auth: true,
          oauth: {
            oauth_type: "claude-plan",
            default_base_url: "https://api.anthropic.com/v1",
            default_model: "claude-sonnet-4-6",
            supports_loopback: true,
            supports_manual_code: true,
            supports_revoke: false,
            loopback_path: "/callback",
            authorize_origins: ["https://claude.ai"],
          },
        },
      ],
      mounts: [
        {
          point: "hya.provider/anthropic",
          topology: "exclusive",
          mode: "scoped",
          supports_stream: true,
        },
        {
          point: "hya.oauth/claude-plan",
          topology: "exclusive",
          mode: "scoped",
        },
      ],
    });

    // 2. provider/models
    const baseUrl = `http://127.0.0.1:${mockServer.port}/v1`;
    client.send({
      jsonrpc: "2.0",
      id: 2,
      method: "provider/models",
      params: {
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: { token: "fixture-key", account_id: null },
        headers: {},
      },
    });
    const modelsResp = await client.nextFrame();
    expect(modelsResp.id).toBe(2);
    expect(modelsResp.result).toEqual({
      auth: "credentialed",
      models: [{ id: "claude-opus-4-6", display_name: "Claude Opus 4.6" }],
      error: null,
    });

    // 3. provider/stream_start -> immediate { ok: true } + stream_event + stream_end
    const streamId = randomUUID();
    const messageId = randomUUID();
    client.send({
      jsonrpc: "2.0",
      id: 3,
      method: "provider/stream_start",
      params: {
        stream_id: streamId,
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: { token: "fixture-key", account_id: null },
        session: SESSION,
        message: messageId,
        model: "claude-opus-4-6",
        system: "Be concise",
        messages: [
          {
            role: "user",
            id: randomUUID(),
            parts: [{ type: "text", id: randomUUID(), text: "Say hi" }],
          },
        ],
        tools: [],
        images: false,
        prompt_cache: true,
        headers: {},
      },
    });
    const startAck = await client.nextFrame();
    expect(startAck).toEqual({ jsonrpc: "2.0", id: 3, result: { ok: true } });

    const events: Array<Record<string, unknown>> = [];
    let endFrame: Record<string, unknown> | undefined;
    while (!endFrame) {
      const frame = await client.nextFrame();
      if (frame.method === "provider/stream_event") {
        const params = frame.params as { stream_id: string; events: Array<Record<string, unknown>> };
        expect(params.stream_id).toBe(streamId);
        events.push(...params.events);
      } else if (frame.method === "provider/stream_end") {
        endFrame = frame;
      }
    }
    expect(endFrame.params).toEqual({ stream_id: streamId, error: null });
    expect(events.map((e) => e.type)).toEqual([
      "text_start",
      "text_delta",
      "text_end",
      "message_finished",
    ]);
    expect(events[0].session).toBe(SESSION);
    expect(events[0].message).toBe(messageId);
    expect(UUID_RE.test(String(events[0].part))).toBe(true);
    expect(events[1].delta).toBe("Hello from stdio");
    expect(events[3].finish).toBe("stop");
    expect(events[3].role).toBe("assistant");

    // 4. provider/stream_cancel aborts an active stream cleanly.
    const cancelStreamId = randomUUID();
    client.send({
      jsonrpc: "2.0",
      id: 4,
      method: "provider/stream_start",
      params: {
        stream_id: cancelStreamId,
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: { token: "fixture-key", account_id: null },
        session: SESSION,
        message: randomUUID(),
        model: "claude-opus-4-6",
        messages: [
          {
            role: "user",
            id: randomUUID(),
            parts: [{ type: "text", id: randomUUID(), text: "hang" }],
          },
        ],
        tools: [],
        headers: { "x-test-hang": "1" },
      },
    });
    expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 4, result: { ok: true } });
    // Wait for first event from hanging stream, then cancel it.
    const firstHangEv = await client.nextFrame();
    expect(firstHangEv.method).toBe("provider/stream_event");
    client.send({
      jsonrpc: "2.0",
      method: "provider/stream_cancel",
      params: { stream_id: cancelStreamId },
    });
    let cancelEnd: Record<string, unknown> | undefined;
    while (!cancelEnd) {
      const frame = await client.nextFrame();
      if (frame.method === "provider/stream_end") cancelEnd = frame;
    }
    expect((cancelEnd.params as { stream_id: string }).stream_id).toBe(cancelStreamId);
    expect((cancelEnd.params as { error: { kind: string } }).error.kind).toBe("stream_interrupted");

    // 5. While discovery is waiting for headers, other streams and cancellation must not be blocked,
    // and shutdown must abort discovery and exit cleanly.
    client.send({
      jsonrpc: "2.0",
      id: 6,
      method: "provider/models",
      params: { kind: "anthropic", base_url: `http://127.0.0.1:${mockServer.port}/slow` },
    });
    await discoveryStarted.promise;

    const concurrentStreamId = randomUUID();
    client.send({
      jsonrpc: "2.0",
      id: 7,
      method: "provider/stream_start",
      params: {
        stream_id: concurrentStreamId,
        kind: "anthropic",
        provider_id: "anthropic",
        base_url: baseUrl,
        credential: { token: "fixture-key", account_id: null },
        session: SESSION,
        message: randomUUID(),
        model: "claude-opus-4-6",
        messages: [
          {
            role: "user",
            id: randomUUID(),
            parts: [{ type: "text", id: randomUUID(), text: "hang during discovery" }],
          },
        ],
        tools: [],
        headers: { "x-test-hang": "1" },
      },
    });
    expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 7, result: { ok: true } });
    const concurrentEv = await client.nextFrame();
    expect(concurrentEv.method).toBe("provider/stream_event");
    client.send({
      jsonrpc: "2.0",
      method: "provider/stream_cancel",
      params: { stream_id: concurrentStreamId },
    });
    let concurrentEnd: Record<string, unknown> | undefined;
    while (!concurrentEnd) {
      const frame = await client.nextFrame();
      if (frame.method === "provider/stream_end") concurrentEnd = frame;
    }
    expect((concurrentEnd.params as { stream_id: string }).stream_id).toBe(concurrentStreamId);
    expect((concurrentEnd.params as { error: { kind: string } }).error.kind).toBe("stream_interrupted");

    client.send({ jsonrpc: "2.0", id: 5, method: "shutdown", params: {} });
    expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 5, result: {} });
    expect(await client.waitForExit()).toBe(0);
  } finally {
    releaseDiscovery.resolve(Response.json({ data: [] }));
    releaseHangingStream?.();
    client.kill();
    mockServer.stop(true);
  }
}

describe("NDJSON JSON-RPC 2.0 stdio server round-trip", () => {
  test("shutdown aborts stalled OAuth response bodies while other RPCs remain responsive", async () => {
    const exchanges = Promise.withResolvers<void>();
    const refreshes = Promise.withResolvers<void>();
    const cancelled = Promise.withResolvers<void>();
    let cancelledCount = 0;
    const endpoint = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      async fetch(req) {
        const body = await req.json() as { grant_type: string };
        return new Response(new ReadableStream({
          start(controller) {
            controller.enqueue(new TextEncoder().encode('{"access_token":'));
            if (body.grant_type === "authorization_code") exchanges.resolve();
            else refreshes.resolve();
          },
          cancel() {
            if (++cancelledCount === 2) cancelled.resolve();
          },
        }));
      },
    });
    const tmpDir = mkdtempSync(join(import.meta.dir, "oauth-stdio-"));
    const entrypoint = join(tmpDir, "main.ts");
    writeFileSync(entrypoint, `
      import { serve } from "../../src/main";
      await serve({ oauthOpts: { tokenUrl: ${JSON.stringify(endpoint.url.href)} } });
    `);
    const client = new StdioRpcClient(entrypoint);
    try {
      const oauth_type = "claude-plan";
      client.send({ jsonrpc: "2.0", id: 1, method: "provider/oauth_start", params: { oauth_type } });
      const { flow_id, state } = (await client.nextFrame()).result as { flow_id: string; state: string };
      client.send({
        jsonrpc: "2.0", id: 2, method: "provider/oauth_exchange",
        params: { oauth_type, flow_id, state, code: "fixture-code" },
      });
      await exchanges.promise;
      client.send({
        jsonrpc: "2.0", id: 3, method: "provider/oauth_refresh",
        params: { oauth_type, refresh_token: "fixture-refresh" },
      });
      await refreshes.promise;

      client.send({ jsonrpc: "2.0", id: 4, method: "provider/stream_cancel", params: { stream_id: "unused" } });
      expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 4, result: { ok: true } });
      client.send({ jsonrpc: "2.0", id: 5, method: "shutdown" });
      expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 5, result: {} });
      await cancelled.promise;
      expect(await client.waitForExit()).toBe(0);
    } finally {
      client.kill();
      endpoint.stop(true);
      rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  test("src/main.ts handles initialize, models, stream_start, stream_cancel, and shutdown", async () => {
    await runStdioRoundTrip(join(BUNDLE_ROOT, "src/main.ts"));
  });

  test("built dist/main.mjs handles initialize, models, stream_start, stream_cancel, and shutdown", async () => {
    const distPath = join(BUNDLE_ROOT, "dist/main.mjs");
    if (!existsSync(distPath)) {
      return;
    }
    await runStdioRoundTrip(distPath);
  });

  test("real Claude Agent SDK over stdio bridges claude-sdk alias with two concurrent same-name tool calls returning out of order", async () => {
    const distPath = join(BUNDLE_ROOT, "dist/main.mjs");
    const entrypoint = existsSync(distPath) ? distPath : join(BUNDLE_ROOT, "src/main.ts");
    const tmpDir = mkdtempSync(join(import.meta.dir, "sdk-cli-"));
    const fakeCli = join(tmpDir, "fake-claude.mjs");
    const configFile = join(tmpDir, "provider-anthropic.toml");
    // Offline fake Claude CLI implementing the SDK's stream-json control + mcp_message protocol.
    writeFileSync(
      fakeCli,
      `#!/usr/bin/env bun
import { createInterface } from "node:readline";
const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });
const send = (obj) => process.stdout.write(JSON.stringify(obj) + "\\n");
const mcpResults = new Map();
let emittedFinal = false;

function maybeFinish() {
  if (emittedFinal || !mcpResults.has("mcp-call-1") || !mcpResults.has("mcp-call-2")) return;
  emittedFinal = true;
  const r1 = mcpResults.get("mcp-call-1");
  const r2 = mcpResults.get("mcp-call-2");
  const text = \`cli-verified:\${r1}|\${r2}\`;
  send({ type: "stream_event", event: { type: "content_block_start", index: 0, content_block: { type: "text" } } });
  send({ type: "stream_event", event: { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } } });
  send({ type: "stream_event", event: { type: "content_block_stop", index: 0 } });
  send({ type: "stream_event", event: { type: "message_delta", delta: { stop_reason: "end_turn" } } });
  send({ type: "stream_event", event: { type: "message_stop" } });
  send({ type: "result", subtype: "success", is_error: false, result: text });
}

for await (const line of rl) {
  if (!line.trim()) continue;
  const msg = JSON.parse(line);
  if (msg.type === "control_request" && msg.request?.subtype === "initialize") {
    send({
      type: "control_response",
      response: {
        subtype: "success",
        request_id: msg.request_id,
        response: {
          commands: [],
          output_style: "default",
          models: [{ value: "opus", resolvedModel: "claude-opus-4-6", displayName: "Claude Opus 4.6" }],
          account: { email: "fixture@example.com", subscriptionType: "max" },
        },
      },
    });
  } else if (msg.type === "user") {
    send({ type: "stream_event", event: { type: "content_block_start", index: 0, content_block: { type: "tool_use", id: "toolu_cli_a", name: "mcp__hya__read" } } });
    send({ type: "stream_event", event: { type: "content_block_delta", index: 0, delta: { type: "input_json_delta", partial_json: '{"path":"a.txt"}' } } });
    send({ type: "stream_event", event: { type: "content_block_stop", index: 0 } });
    send({ type: "stream_event", event: { type: "content_block_start", index: 1, content_block: { type: "tool_use", id: "toolu_cli_b", name: "mcp__hya__read" } } });
    send({ type: "stream_event", event: { type: "content_block_delta", index: 1, delta: { type: "input_json_delta", partial_json: '{"path":"b.txt"}' } } });
    send({ type: "stream_event", event: { type: "content_block_stop", index: 1 } });
    send({ type: "stream_event", event: { type: "message_delta", delta: { stop_reason: "tool_use" } } });
    send({ type: "stream_event", event: { type: "message_stop" } });
    send({
      type: "control_request",
      request_id: "mcp-call-1",
      request: {
        subtype: "mcp_message",
        server_name: "hya",
        message: {
          jsonrpc: "2.0",
          id: 101,
          method: "tools/call",
          params: { name: "read", arguments: { path: "a.txt" }, _meta: { "claudecode/toolUseId": "toolu_cli_a" } },
        },
      },
    });
    setTimeout(() => {
      send({
        type: "control_request",
        request_id: "mcp-call-2",
        request: {
          subtype: "mcp_message",
          server_name: "hya",
          message: {
            jsonrpc: "2.0",
            id: 102,
            method: "tools/call",
            params: { name: "read", arguments: { path: "b.txt" }, _meta: { "claudecode/toolUseId": "toolu_cli_b" } },
          },
        },
      });
    }, 10);
  } else if (msg.type === "control_response" && msg.response?.subtype === "success") {
    const reqId = msg.response.request_id;
    const text = msg.response.response?.mcp_response?.result?.content?.[0]?.text;
    if (typeof text === "string") {
      mcpResults.set(reqId, text);
      maybeFinish();
    }
  }
}
`,
    );
    chmodSync(fakeCli, 0o755);
    writeFileSync(configFile, `claude_executable = ${JSON.stringify(fakeCli)}\n`);

    const client = new StdioRpcClient(entrypoint, { HYA_BUNDLE_CONFIG_FILE: configFile });
    try {
      client.send({
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: { protocol_version: 1, host: { name: "hya-test", version: "0.0.0" } },
      });
      expect((await client.nextFrame()).id).toBe(1);

      // Discovery via claude-sdk alias (even with credential!) uses SDK + fake CLI.
      client.send({
        jsonrpc: "2.0",
        id: 2,
        method: "provider/models",
        params: {
          kind: "claude-sdk",
          provider_id: "claude_sdk",
          base_url: "https://api.anthropic.com/v1",
          credential: { token: "fixture-key", account_id: null },
        },
      });
      const modelsResp = await client.nextFrame();
      expect(modelsResp).toMatchObject({
        id: 2,
        result: {
          auth: "credentialed",
          models: [{ id: "claude-opus-4-6", display_name: "Claude Opus 4.6" }],
          error: null,
        },
      });

      // Round 1: stream via claude-sdk alias; expect two same-name `read` tool calls.
      const userMsgId = randomUUID();
      const assistantMsgId = randomUUID();
      const stream1 = randomUUID();
      const baseTools = [
        {
          name: "read",
          description: "Read a file",
          input_schema: { type: "object", properties: { path: { type: "string" } }, required: ["path"] },
        },
      ];
      client.send({
        jsonrpc: "2.0",
        id: 3,
        method: "provider/stream_start",
        params: {
          stream_id: stream1,
          kind: "claude-sdk",
          provider_id: "claude_sdk",
          base_url: "https://api.anthropic.com/v1",
          credential: { token: "fixture-key", account_id: null },
          session: SESSION,
          message: assistantMsgId,
          model: "claude-opus-4-6",
          messages: [
            { role: "user", id: userMsgId, parts: [{ type: "text", id: randomUUID(), text: "Read a and b" }] },
          ],
          tools: baseTools,
        },
      });
      expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 3, result: { ok: true } });

      const r1Events: Array<Record<string, unknown>> = [];
      while (true) {
        const frame = await client.nextFrame();
        if (frame.method === "provider/stream_event") {
          r1Events.push(...((frame.params as { events: Array<Record<string, unknown>> }).events));
        } else if (frame.method === "provider/stream_end") {
          expect((frame.params as { error: unknown }).error).toBeNull();
          break;
        }
      }
      const calls = r1Events.filter((e) => e.type === "tool_call_requested");
      expect(calls).toHaveLength(2);

      // Round 2: deliver results in REVERSE order (b.txt first, then a.txt) and verify real SDK keeps them matched!
      const stream2 = randomUUID();
      client.send({
        jsonrpc: "2.0",
        id: 4,
        method: "provider/stream_start",
        params: {
          stream_id: stream2,
          kind: "claude-sdk",
          provider_id: "claude_sdk",
          base_url: "https://api.anthropic.com/v1",
          credential: { token: "fixture-key", account_id: null },
          session: SESSION,
          message: randomUUID(),
          model: "claude-opus-4-6",
          messages: [
            { role: "user", id: userMsgId, parts: [{ type: "text", id: randomUUID(), text: "Read a and b" }] },
            {
              role: "assistant",
              id: assistantMsgId,
              agent: "build",
              model: "claude-opus-4-6",
              last_step_start: 0,
              parts: [
                {
                  type: "tool",
                  id: calls[1].part,
                  call_id: calls[1].call,
                  name: "read",
                  provider_data: calls[1].provider_data,
                  state: { phase: "completed", input: { path: "b.txt" }, output: "alpha-B", time_ms: 1 },
                },
                {
                  type: "tool",
                  id: calls[0].part,
                  call_id: calls[0].call,
                  name: "read",
                  provider_data: calls[0].provider_data,
                  state: { phase: "completed", input: { path: "a.txt" }, output: "alpha-A", time_ms: 2 },
                },
              ],
            },
          ],
          tools: baseTools,
        },
      });
      expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 4, result: { ok: true } });

      let finalText = "";
      while (true) {
        const frame = await client.nextFrame();
        if (frame.method === "provider/stream_event") {
          for (const ev of (frame.params as { events: Array<Record<string, unknown>> }).events) {
            if (ev.type === "text_delta") finalText += String(ev.delta);
          }
        } else if (frame.method === "provider/stream_end") {
          expect((frame.params as { error: unknown }).error).toBeNull();
          break;
        }
      }
      expect(finalText).toBe("cli-verified:alpha-A|alpha-B");

      client.send({ jsonrpc: "2.0", id: 5, method: "shutdown", params: {} });
      expect(await client.nextFrame()).toEqual({ jsonrpc: "2.0", id: 5, result: {} });
      expect(await client.waitForExit()).toBe(0);
    } finally {
      client.kill();
      rmSync(tmpDir, { recursive: true, force: true });
    }
  });
});
