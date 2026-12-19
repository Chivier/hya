import { describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { isOAuthCredential, selectTransport } from "../src/config";
import {
  CLAUDE_AUTHORIZE_URL,
  CLAUDE_MANUAL_REDIRECT_URI,
  CLAUDE_OAUTH_CLIENT_ID,
  CLAUDE_OAUTH_INFO,
  CLAUDE_OAUTH_TYPE,
  CLAUDE_TOKEN_URL,
  ClaudeOAuthManager,
} from "../src/oauth";
import { INITIALIZE_RESULT, ProviderRpcServer } from "../src/rpc";
import type { FetchLike } from "../src/transport_messages";
import { buildSdkChildEnv } from "../src/transport_sdk";

const TOKEN_RESPONSE = { access_token: "fixture-access", refresh_token: "fixture-refresh", expires_in: 3600 };
const REFRESH_PARAMS = { oauth_type: CLAUDE_OAUTH_TYPE, refresh_token: "fixture-old-refresh" };

function mockJsonFetch(
  handler: (url: string, init?: RequestInit) => Response | Promise<Response>,
): FetchLike {
  return (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    return handler(url, init);
  }) as FetchLike;
}

describe("Claude OAuth (claude-plan)", () => {
  test("initialize advertises claude-plan oauth metadata", () => {
    expect(INITIALIZE_RESULT.providers[0]?.oauth).toEqual(CLAUDE_OAUTH_INFO);
    expect(CLAUDE_OAUTH_INFO.oauth_type).toBe("claude-plan");
    expect(CLAUDE_OAUTH_INFO.supports_loopback).toBe(true);
    expect(CLAUDE_OAUTH_INFO.supports_manual_code).toBe(true);
    expect(CLAUDE_OAUTH_INFO.authorize_origins).toEqual(["https://claude.ai"]);
  });

  test("loopback PKCE start and code exchange sends verified code_verifier and parses credential", async () => {
    let capturedUrl = "";
    const capturedBodies: Record<string, unknown>[] = [];
    const now = Date.UTC(2026, 11, 7, 12, 0, 0);

    const manager = new ClaudeOAuthManager({
      nowFn: () => now,
      fetchFn: mockJsonFetch((url, init) => {
        capturedUrl = url;
        capturedBodies.push(JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>);
        return new Response(
          JSON.stringify({
            access_token: "sk-ant-oat01-access-123",
            refresh_token: "sk-ant-ort01-refresh-456",
            expires_in: 3600,
            account: { uuid: "acct-uuid-1", email_address: "dev@example.com" },
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }),
    });

    const start = manager.start({
      oauth_type: CLAUDE_OAUTH_TYPE,
      loopback: true,
      redirect_uri: "http://localhost:43210/callback",
    });

    expect(start.loopback).toBe(true);
    expect(start.flow_id.length).toBeGreaterThan(0);
    expect(start.state.length).toBeGreaterThan(20);
    expect(start.manual_code_prompt).toBeUndefined();

    const authUrl = new URL(start.authorize_url);
    expect(`${authUrl.origin}${authUrl.pathname}`).toBe(CLAUDE_AUTHORIZE_URL);
    expect(authUrl.searchParams.get("code")).toBe("true");
    expect(authUrl.searchParams.get("client_id")).toBe(CLAUDE_OAUTH_CLIENT_ID);
    expect(authUrl.searchParams.get("response_type")).toBe("code");
    expect(authUrl.searchParams.get("redirect_uri")).toBe("http://localhost:43210/callback");
    expect(authUrl.searchParams.get("code_challenge_method")).toBe("S256");
    expect(authUrl.searchParams.get("state")).toBe(start.state);
    const challenge = authUrl.searchParams.get("code_challenge") ?? "";
    expect(challenge.length).toBeGreaterThan(0);

    const exchanged = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: start.flow_id,
      code: "auth-code-xyz",
      state: start.state,
    });

    expect(capturedUrl).toBe(CLAUDE_TOKEN_URL);
    const capturedBody = capturedBodies[0];
    expect(capturedBody).toBeDefined();
    expect(capturedBody?.grant_type).toBe("authorization_code");
    expect(capturedBody?.code).toBe("auth-code-xyz");
    expect(capturedBody?.state).toBe(start.state);
    expect(capturedBody?.client_id).toBe(CLAUDE_OAUTH_CLIENT_ID);
    expect(capturedBody?.redirect_uri).toBe("http://localhost:43210/callback");
    const verifier = String(capturedBody?.code_verifier ?? "");
    const expectedChallenge = createHash("sha256").update(verifier).digest("base64url");
    expect(expectedChallenge).toBe(challenge);

    expect(exchanged.error).toBeUndefined();
    expect(exchanged.credential).toEqual({
      oauth_type: CLAUDE_OAUTH_TYPE,
      client_id: CLAUDE_OAUTH_CLIENT_ID,
      access_token: "sk-ant-oat01-access-123",
      refresh_token: "sk-ant-ort01-refresh-456",
      expires_at: new Date(now + 3600 * 1000).toISOString(),
      account_id: "acct-uuid-1",
    });

    // Flow is single-use.
    const replay = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: start.flow_id,
      code: "auth-code-xyz",
      state: start.state,
    });
    expect(replay.error?.kind).toBe("protocol");
  });

  test("manual copy-paste mode accepts code#state and rejects state mismatch", async () => {
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch(() =>
        new Response(
          JSON.stringify({
            access_token: "sk-ant-oat01-manual",
            refresh_token: "sk-ant-ort01-manual",
            expires_in: 7200,
          }),
          { status: 200 },
        ),
      ),
    });

    const start = manager.start({
      oauth_type: CLAUDE_OAUTH_TYPE,
      loopback: false,
    });
    expect(start.loopback).toBe(false);
    expect(start.manual_code_prompt).toContain("code#state");
    const authUrl = new URL(start.authorize_url);
    expect(authUrl.searchParams.get("redirect_uri")).toBe(CLAUDE_MANUAL_REDIRECT_URI);

    const ok = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: start.flow_id,
      code: `my-code#${start.state}`,
    });
    expect(ok.credential?.access_token).toBe("sk-ant-oat01-manual");

    const start2 = manager.start({ oauth_type: CLAUDE_OAUTH_TYPE, loopback: false });
    const bad = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: start2.flow_id,
      code: "my-code#wrong-state",
    });
    expect(bad.error?.kind).toBe("protocol");
    expect(bad.error?.message).toContain("state mismatch");
  });

  test.each([
    ["abc", undefined, "Missing OAuth state"],
    ["abc#", undefined, "OAuth state must not be empty"],
    ["abc", " ", "OAuth state must not be empty"],
    ["abc#s1", "s2", "Conflicting OAuth state"],
    ["abc#wrong", "wrong", "OAuth state mismatch"],
    ["https://localhost/callback?code=abc&state=", undefined, "OAuth state must not be empty"],
    ["https://localhost/callback?code=abc&state=s1", "s2", "Conflicting OAuth state"],
  ])("rejects invalid returned state in %s (explicit state %s)", async (code, state, message) => {
    let requests = 0;
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch(() => {
        requests += 1;
        return Response.json(TOKEN_RESPONSE);
      }),
    });
    const flow = manager.start({ oauth_type: CLAUDE_OAUTH_TYPE });
    const result = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: flow.flow_id,
      code,
      state,
    });
    expect(result).toEqual({ error: { kind: "protocol", message } });
    expect(requests).toBe(0);
  });

  test.each([
    ["code=abc&code=bogus&state=VALID", "code"],
    ["code=bogus&code=abc&state=VALID", "code"],
    ["code=abc&state=VALID&state=bogus", "state"],
    ["code=abc&state=bogus&state=VALID", "state"],
    ["state=VALID", "code"],
    ["code=abc", "state"],
  ])("rejects ambiguous or missing callback parameters in %s", async (query, parameter) => {
    let requests = 0;
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch(() => {
        requests += 1;
        return Response.json(TOKEN_RESPONSE);
      }),
    });
    const flow = manager.start({ oauth_type: CLAUDE_OAUTH_TYPE });
    const result = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: flow.flow_id,
      code: `http://localhost/callback?${query.replace("VALID", flow.state)}`,
      state: flow.state,
    });
    expect(result.error).toEqual({
      kind: "protocol",
      message: `Callback URL must contain exactly one ${parameter} parameter`,
    });
    expect(requests).toBe(0);
  });

  test("accepts matching explicit and embedded state and retains the oldest of 32 flows", async () => {
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch(() => Response.json(TOKEN_RESPONSE)),
    });
    const first = manager.start({ oauth_type: CLAUDE_OAUTH_TYPE });
    for (let i = 1; i < 32; i++) manager.start({ oauth_type: CLAUDE_OAUTH_TYPE });
    const result = await manager.exchange({
      oauth_type: CLAUDE_OAUTH_TYPE,
      flow_id: first.flow_id,
      code: `abc#${first.state}`,
      state: first.state,
    });
    expect(result.credential?.access_token).toBe(TOKEN_RESPONSE.access_token);
  });

  test.each([307, 308])("rejects HTTP %i without forwarding the token POST", async (status) => {
    let posts = 0;
    let redirected = 0;
    const destination = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      fetch() {
        redirected += 1;
        return Response.json(TOKEN_RESPONSE);
      },
    });
    const endpoint = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      async fetch(req) {
        const body = await req.json() as { refresh_token?: string };
        if (req.method === "POST" && body.refresh_token === REFRESH_PARAMS.refresh_token) {
          posts += 1;
        }
        return Response.redirect(new URL("/redirect-target-secret", destination.url).href, status);
      },
    });
    try {
      const manager = new ClaudeOAuthManager({ tokenUrl: endpoint.url.href });
      expect(await manager.refresh(REFRESH_PARAMS)).toEqual({
        error: { kind: "network", message: "OAuth token request failed" },
      });
      expect(posts).toBe(1);
      expect(redirected).toBe(0);
    } finally {
      endpoint.stop(true);
      destination.stop(true);
    }
  });

  test("keeps the token timeout active until the response body finishes", async () => {
    const manager = new ClaudeOAuthManager({
      tokenTimeoutMs: 20,
      fetchFn: mockJsonFetch((_url, init) => new Response(new ReadableStream({
        start(controller) {
          controller.enqueue(new TextEncoder().encode('{"access_token":'));
          init?.signal?.addEventListener("abort", () => controller.error(init.signal?.reason));
        },
      }))),
    });
    expect(await manager.refresh(REFRESH_PARAMS)).toEqual({
      error: { kind: "timeout", message: "OAuth token request timed out after 20ms" },
    });
  });

  test("turns an unexpected OAuth failure into a sanitized JSON-RPC error", async () => {
    const frames: unknown[] = [];
    const server = new ProviderRpcServer({
      write: (frame) => { frames.push(frame); },
      oauthOpts: {
        fetchFn: mockJsonFetch(() => Response.json(TOKEN_RESPONSE)),
        nowFn: () => { throw new Error("INTERNAL_SECRET"); },
      },
    });
    await server.handleMessage({
      jsonrpc: "2.0", id: 1, method: "provider/oauth_refresh", params: REFRESH_PARAMS,
    });
    expect(frames).toEqual([{
      jsonrpc: "2.0", id: 1, error: { code: -32603, message: "OAuth token refresh failed" },
    }]);
  });

  test.each([
    ['{"error":"invalid_grant","error_description":"DESCRIPTION_SECRET"}', "invalid_grant", "DESCRIPTION_SECRET"],
    ['{"error":"UNKNOWN_CODE_SECRET","error_description":"DESCRIPTION_SECRET"}', null, "UNKNOWN_CODE_SECRET"],
    ["RAW_BODY_SECRET", null, "RAW_BODY_SECRET"],
  ])("only returns allowlisted token endpoint details for body %s", async (body, code, secret) => {
    const frames: unknown[] = [];
    const server = new ProviderRpcServer({
      write: (frame) => { frames.push(frame); },
      fetchFn: mockJsonFetch(() => new Response(body, { status: 400 })),
    });
    await server.handleMessage({
      jsonrpc: "2.0", id: 1, method: "provider/oauth_refresh", params: REFRESH_PARAMS,
    });
    expect(frames).toEqual([{
      jsonrpc: "2.0",
      id: 1,
      result: {
        error: {
          kind: code ? "needs_login" : "protocol",
          message: code ? `OAuth token endpoint returned HTTP 400: ${code}` : "OAuth token endpoint returned HTTP 400",
        },
      },
    }]);
    expect(JSON.stringify(frames)).not.toContain(secret);
    expect(JSON.stringify(frames)).not.toContain("DESCRIPTION_SECRET");
  });

  test.each([undefined, null, "", "  ", 123])(
    "validates refresh_token %p separately for exchange and refresh",
    async (refreshToken) => {
      const manager = new ClaudeOAuthManager({
        fetchFn: mockJsonFetch(() => Response.json({ ...TOKEN_RESPONSE, refresh_token: refreshToken })),
      });
      const flow = manager.start({ oauth_type: CLAUDE_OAUTH_TYPE });
      const exchanged = await manager.exchange({
        oauth_type: CLAUDE_OAUTH_TYPE, flow_id: flow.flow_id, code: "abc", state: flow.state,
      });
      expect(exchanged.error).toEqual({
        kind: "protocol", message: "OAuth token response requires a non-empty refresh_token",
      });
      const refreshed = await manager.refresh(REFRESH_PARAMS);
      if (refreshToken == null) {
        expect(refreshed.credential).toMatchObject({ access_token: TOKEN_RESPONSE.access_token, refresh_token: "" });
      } else {
        expect(refreshed.error).toEqual(exchanged.error);
      }
    },
  );

  test.each([undefined, null, 0, -1, 1e20, "3600", Infinity])("rejects expires_in %p", async (expiresIn) => {
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch(() => expiresIn === Infinity
        ? new Response('{"access_token":"fixture-access","expires_in":1e400}')
        : Response.json({ ...TOKEN_RESPONSE, expires_in: expiresIn })),
    });
    expect(await manager.refresh(REFRESH_PARAMS)).toEqual({
      error: { kind: "protocol", message: "OAuth token response has invalid expires_in" },
    });
  });

  test.each([
    [400, "invalid_client", "protocol"],
    [401, "invalid_client", "protocol"],
    [400, "unsupported_grant_type", "protocol"],
    [400, "invalid_request", "protocol"],
    [400, "unauthorized_client", "protocol"],
    [401, undefined, "needs_login"],
  ] as const)("classifies refresh HTTP %i with OAuth error %s as %s", async (status, error, kind) => {
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch(() => Response.json({ error }, { status })),
    });
    expect((await manager.refresh(REFRESH_PARAMS)).error?.kind).toBe(kind);
  });

  test("refresh rotates refresh_token and maps invalid_grant to needs_login", async () => {
    let call = 0;
    const manager = new ClaudeOAuthManager({
      fetchFn: mockJsonFetch((_url, init) => {
        call += 1;
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        expect(body.grant_type).toBe("refresh_token");
        if (call === 1) {
          return new Response(
            JSON.stringify({
              access_token: "sk-ant-oat01-new",
              refresh_token: "sk-ant-ort01-rotated",
              expires_in: 28800,
            }),
            { status: 200 },
          );
        }
        return new Response(
          JSON.stringify({
            error: "invalid_grant",
            error_description: "Refresh token revoked",
          }),
          { status: 400 },
        );
      }),
    });

    const refreshed = await manager.refresh({
      oauth_type: CLAUDE_OAUTH_TYPE,
      refresh_token: "sk-ant-ort01-old",
    });
    expect(refreshed.credential?.access_token).toBe("sk-ant-oat01-new");
    expect(refreshed.credential?.refresh_token).toBe("sk-ant-ort01-rotated");

    const revoked = await manager.refresh({
      oauth_type: CLAUDE_OAUTH_TYPE,
      refresh_token: "sk-ant-ort01-revoked",
    });
    expect(revoked.error?.kind).toBe("needs_login");
    expect(revoked.error?.message).toContain("invalid_grant");
  });

  test("rejects non-loopback redirect_uri when loopback is true", () => {
    const manager = new ClaudeOAuthManager();
    expect(() =>
      manager.start({
        oauth_type: CLAUDE_OAUTH_TYPE,
        loopback: true,
        redirect_uri: "https://evil.example/callback",
      }),
    ).toThrow(/loopback redirect_uri/i);
  });

  test("RPC server handles provider/oauth_start, exchange, and refresh", async () => {
    const frames: Record<string, unknown>[] = [];
    const server = new ProviderRpcServer({
      write: (frame) => {
        frames.push(frame as Record<string, unknown>);
      },
      fetchFn: mockJsonFetch(() =>
        new Response(
          JSON.stringify({
            access_token: "sk-ant-oat01-rpc",
            refresh_token: "sk-ant-ort01-rpc",
            expires_in: 3600,
          }),
          { status: 200 },
        ),
      ),
    });

    await server.handleMessage({
      jsonrpc: "2.0",
      id: 1,
      method: "provider/oauth_start",
      params: { oauth_type: CLAUDE_OAUTH_TYPE, loopback: false },
    });
    const startResult = (frames[0]?.result ?? {}) as { flow_id: string; state: string };
    expect(startResult.flow_id).toBeTruthy();

    await server.handleMessage({
      jsonrpc: "2.0",
      id: 2,
      method: "provider/oauth_exchange",
      params: {
        oauth_type: CLAUDE_OAUTH_TYPE,
        flow_id: startResult.flow_id,
        code: `rpc-code#${startResult.state}`,
      },
    });
    const exchResult = (frames[1]?.result ?? {}) as { credential?: { access_token: string } };
    expect(exchResult.credential?.access_token).toBe("sk-ant-oat01-rpc");

    await server.handleMessage({
      jsonrpc: "2.0",
      id: 3,
      method: "provider/oauth_refresh",
      params: {
        oauth_type: CLAUDE_OAUTH_TYPE,
        refresh_token: "sk-ant-ort01-rpc",
      },
    });
    const refResult = (frames[2]?.result ?? {}) as { credential?: { access_token: string } };
    expect(refResult.credential?.access_token).toBe("sk-ant-oat01-rpc");
  });

  test("transport selection and SDK child env route OAuth credentials to CLAUDE_CODE_OAUTH_TOKEN", () => {
    const oauthCred = { token: "sk-ant-oat01-live", oauth_type: CLAUDE_OAUTH_TYPE };
    const apiCred = { token: "sk-ant-api03-live" };

    expect(isOAuthCredential(oauthCred)).toBe(true);
    expect(isOAuthCredential({ token: "sk-ant-oat01-setup-token" })).toBe(true);
    expect(isOAuthCredential(apiCred)).toBe(false);

    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: true,
        isOAuth: true,
      }),
    ).toBe("sdk");

    expect(
      selectTransport({
        kind: "anthropic",
        baseUrl: "https://api.anthropic.com/v1",
        hasCredential: true,
        isOAuth: false,
      }),
    ).toBe("messages");

    const oauthEnv = buildSdkChildEnv(
      { base_url: "https://api.anthropic.com/v1", credential: oauthCred },
      {},
      { ANTHROPIC_API_KEY: "ambient-key", ANTHROPIC_AUTH_TOKEN: "ambient-auth" },
    );
    expect(oauthEnv.CLAUDE_CODE_OAUTH_TOKEN).toBe("sk-ant-oat01-live");
    expect(oauthEnv.ANTHROPIC_API_KEY).toBeUndefined();
    expect(oauthEnv.ANTHROPIC_AUTH_TOKEN).toBeUndefined();

    const apiEnv = buildSdkChildEnv(
      { base_url: "https://api.anthropic.com/v1", credential: apiCred },
      {},
      { CLAUDE_CODE_OAUTH_TOKEN: "ambient-oauth" },
    );
    expect(apiEnv.ANTHROPIC_API_KEY).toBe("sk-ant-api03-live");
    expect(apiEnv.CLAUDE_CODE_OAUTH_TOKEN).toBeUndefined();
  });

  test.each([
    ["auto", "https://api.anthropic.com/v1", "unknown", "fixture-token", "Unsupported Anthropic credential oauth_type"],
    ["messages", "https://api.anthropic.com/v1", CLAUDE_OAUTH_TYPE, "fixture-token", 'transport = "messages"'],
    ["auto", "https://gateway.example/v1", CLAUDE_OAUTH_TYPE, "fixture-token", "default Anthropic base_url"],
    ["sdk", "https://gateway.example/v1", null, "sk-ant-oat-fixture", "default Anthropic base_url"],
    ["messages", "https://api.anthropic.com/v1", null, "sk-ant-oat-fixture", 'transport = "messages"'],
  ] as const)("rejects %s at %s with credential tag %s and token %s", async (transport, base_url, oauth_type, token, error) => {
    const frames: Array<{ error?: { message: string } }> = [];
    let requests = 0;
    const server = new ProviderRpcServer({
      loadConfig: () => ({ transport }),
      write: (frame) => { frames.push(frame as typeof frames[number]); },
      fetchFn: mockJsonFetch(() => {
        requests += 1;
        return Response.json({ data: [] });
      }),
    });
    const params = { kind: "anthropic", base_url, credential: { token, oauth_type } };
    await server.handleMessage({ jsonrpc: "2.0", id: 1, method: "provider/models", params });
    await server.handleMessage({
      jsonrpc: "2.0", id: 2, method: "provider/stream_start",
      params: { ...params, stream_id: "stream", session: "session", message: "message", model: "model", messages: [] },
    });
    expect(frames).toHaveLength(2);
    for (const frame of frames) expect(frame.error?.message).toContain(error);
    expect(requests).toBe(0);
    expect(server.activeStreamCount).toBe(0);
  });
});
