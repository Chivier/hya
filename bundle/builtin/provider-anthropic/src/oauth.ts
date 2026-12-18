import { createHash, randomBytes, randomUUID } from "node:crypto";
import type { FetchLike } from "./transport_messages";
import type {
  ProviderOAuthCredentialWire,
  ProviderOAuthExchangeParams,
  ProviderOAuthInfo,
  ProviderOAuthRefreshParams,
  ProviderOAuthResult,
  ProviderOAuthStartParams,
  ProviderOAuthStartResult,
} from "./types";

export const CLAUDE_OAUTH_TYPE = "claude-plan";
export const CLAUDE_OAUTH_CLIENT_ID = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
export const CLAUDE_AUTHORIZE_ORIGIN = "https://claude.ai";
export const CLAUDE_AUTHORIZE_URL = "https://claude.ai/oauth/authorize";
export const CLAUDE_TOKEN_URL = "https://platform.claude.com/v1/oauth/token";
export const CLAUDE_MANUAL_REDIRECT_URI = "https://platform.claude.com/oauth/code/callback";
export const CLAUDE_OAUTH_SCOPES =
  "user:profile user:inference user:sessions:claude_code user:mcp_servers";
export const CLAUDE_DEFAULT_BASE_URL = "https://api.anthropic.com/v1";
export const CLAUDE_DEFAULT_MODEL = "claude-sonnet-4-6";
export const CLAUDE_LOOPBACK_PATH = "/callback";

export const CLAUDE_OAUTH_INFO: ProviderOAuthInfo = {
  oauth_type: CLAUDE_OAUTH_TYPE,
  default_base_url: CLAUDE_DEFAULT_BASE_URL,
  default_model: CLAUDE_DEFAULT_MODEL,
  supports_loopback: true,
  supports_manual_code: true,
  supports_revoke: false,
  loopback_path: CLAUDE_LOOPBACK_PATH,
  authorize_origins: [CLAUDE_AUTHORIZE_ORIGIN],
};

const PENDING_FLOW_TTL_MS = 15 * 60 * 1000;
const MAX_PENDING_FLOWS = 32;
const DEFAULT_TOKEN_TIMEOUT_MS = 60_000;
const MAX_EXPIRES_IN_SECS = 10 * 365 * 24 * 3600;
const OAUTH_ERROR_CODES = new Set([
  "invalid_grant",
  "invalid_token",
  "invalid_client",
  "invalid_request",
  "unauthorized_client",
  "unsupported_grant_type",
  "invalid_scope",
  "access_denied",
  "server_error",
  "temporarily_unavailable",
]);

interface PendingFlow {
  codeVerifier: string;
  state: string;
  redirectUri: string;
  clientId: string;
  createdAt: number;
}

export interface ClaudeOAuthOptions {
  fetchFn?: FetchLike;
  nowFn?: () => number;
  authorizeUrl?: string;
  tokenUrl?: string;
  clientId?: string;
  tokenTimeoutMs?: number;
}

export function generatePkcePair(): { verifier: string; challenge: string } {
  const verifier = randomBytes(32).toString("base64url");
  const challenge = createHash("sha256").update(verifier).digest("base64url");
  return { verifier, challenge };
}

export function generateState(): string {
  return randomBytes(32).toString("base64url");
}

function validateLoopbackRedirectUri(raw: string): string {
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    throw new Error("Invalid loopback redirect_uri");
  }
  const host = url.hostname.toLowerCase();
  if (
    url.protocol !== "http:" ||
    (host !== "localhost" && host !== "127.0.0.1") ||
    !url.port ||
    url.pathname !== CLAUDE_LOOPBACK_PATH ||
    url.username ||
    url.password ||
    url.search ||
    url.hash
  ) {
    throw new Error(
      `Claude OAuth loopback redirect_uri must be http://localhost:<port>${CLAUDE_LOOPBACK_PATH}`,
    );
  }
  return url.toString();
}

function parseAuthorizationInput(
  rawCode: string,
  explicitState: string | null | undefined,
  expectedState: string,
): { code: string; state: string } {
  const trimmed = rawCode.trim();
  if (!trimmed) {
    throw new Error("Authorization code must not be empty");
  }
  let code = trimmed;
  let embeddedState: string | null = null;

  if (trimmed.startsWith("http://") || trimmed.startsWith("https://")) {
    let url: URL;
    try {
      url = new URL(trimmed);
    } catch {
      throw new Error("Invalid callback URL");
    }
    if (url.searchParams.has("error")) {
      throw new Error("OAuth authorization failed");
    }
    const codes = url.searchParams.getAll("code");
    if (codes.length !== 1) {
      throw new Error("Callback URL must contain exactly one code parameter");
    }
    const states = url.searchParams.getAll("state");
    if (states.length !== 1) {
      throw new Error("Callback URL must contain exactly one state parameter");
    }
    const urlCode = codes[0]?.trim();
    if (!urlCode) {
      throw new Error("Callback URL code parameter must not be empty");
    }
    code = urlCode;
    embeddedState = states[0]!;
  } else if (trimmed.includes("#")) {
    const idx = trimmed.indexOf("#");
    code = trimmed.slice(0, idx).trim();
    embeddedState = trimmed.slice(idx + 1);
  }

  if (!code) {
    throw new Error("Authorization code must not be empty");
  }
  if ((embeddedState !== null && !embeddedState.trim()) ||
      (explicitState != null && !explicitState.trim())) {
    throw new Error("OAuth state must not be empty");
  }
  if (embeddedState !== null && explicitState != null && embeddedState !== explicitState) {
    throw new Error("Conflicting OAuth state");
  }
  const state = embeddedState ?? explicitState;
  if (state == null) {
    throw new Error("Missing OAuth state");
  }
  if (state !== expectedState) {
    throw new Error("OAuth state mismatch");
  }
  return { code, state };
}

interface TokenResponseBody {
  access_token?: unknown;
  refresh_token?: unknown;
  expires_in?: unknown;
  id_token?: unknown;
  account?: { uuid?: unknown; email_address?: unknown } | null;
  organization?: { uuid?: unknown } | null;
  error?: unknown;
}

export class ClaudeOAuthManager {
  private readonly fetchFn: FetchLike;
  private readonly nowFn: () => number;
  private readonly authorizeUrl: string;
  private readonly tokenUrl: string;
  private readonly defaultClientId: string;
  private readonly tokenTimeoutMs: number;
  private readonly pending = new Map<string, PendingFlow>();

  constructor(opts: ClaudeOAuthOptions = {}) {
    this.fetchFn = opts.fetchFn ?? fetch;
    this.nowFn = opts.nowFn ?? (() => Date.now());
    this.authorizeUrl = opts.authorizeUrl ?? CLAUDE_AUTHORIZE_URL;
    this.tokenUrl = opts.tokenUrl ?? CLAUDE_TOKEN_URL;
    this.defaultClientId = opts.clientId ?? CLAUDE_OAUTH_CLIENT_ID;
    this.tokenTimeoutMs = opts.tokenTimeoutMs ?? DEFAULT_TOKEN_TIMEOUT_MS;
  }

  private pruneExpired(): void {
    const now = this.nowFn();
    for (const [id, entry] of this.pending) {
      if (now - entry.createdAt > PENDING_FLOW_TTL_MS) {
        this.pending.delete(id);
      }
    }
  }

  private evictForCapacity(): void {
    if (this.pending.size >= MAX_PENDING_FLOWS) {
      const oldest = this.pending.keys().next().value;
      this.pending.delete(oldest!);
    }
  }

  start(params: ProviderOAuthStartParams): ProviderOAuthStartResult {
    if (params.oauth_type !== CLAUDE_OAUTH_TYPE) {
      throw new Error(`Unsupported OAuth type: ${params.oauth_type}`);
    }
    const useLoopback = Boolean(params.loopback);
    const redirectUri = useLoopback
      ? validateLoopbackRedirectUri(params.redirect_uri ?? "")
      : CLAUDE_MANUAL_REDIRECT_URI;
    const clientId = params.client_id?.trim() || this.defaultClientId;
    const { verifier, challenge } = generatePkcePair();
    const state = generateState();
    const flowId = randomUUID();

    const url = new URL(this.authorizeUrl);
    url.searchParams.set("code", "true");
    url.searchParams.set("client_id", clientId);
    url.searchParams.set("response_type", "code");
    url.searchParams.set("redirect_uri", redirectUri);
    url.searchParams.set("scope", CLAUDE_OAUTH_SCOPES);
    url.searchParams.set("code_challenge", challenge);
    url.searchParams.set("code_challenge_method", "S256");
    url.searchParams.set("state", state);

    this.pruneExpired();
    this.evictForCapacity();
    this.pending.set(flowId, {
      codeVerifier: verifier,
      state,
      redirectUri,
      clientId,
      createdAt: this.nowFn(),
    });

    const result: ProviderOAuthStartResult = {
      flow_id: flowId,
      authorize_url: url.toString(),
      state,
      loopback: useLoopback,
    };
    if (!useLoopback) {
      result.manual_code_prompt = "Paste the authorization code (code#state): ";
    }
    return result;
  }

  async exchange(
    params: ProviderOAuthExchangeParams,
    shutdownSignal?: AbortSignal,
  ): Promise<ProviderOAuthResult> {
    if (params.oauth_type !== CLAUDE_OAUTH_TYPE) {
      return {
        error: { kind: "protocol", message: `Unsupported OAuth type: ${params.oauth_type}` },
      };
    }
    this.pruneExpired();
    const flow = this.pending.get(params.flow_id);
    if (!flow) {
      return {
        error: {
          kind: "protocol",
          message: "OAuth login flow expired or unknown; start login again",
        },
      };
    }
    this.pending.delete(params.flow_id);

    let parsed: { code: string; state: string };
    try {
      parsed = parseAuthorizationInput(params.code, params.state, flow.state);
    } catch (err) {
      return {
        error: {
          kind: "protocol",
          message: err instanceof Error ? err.message : String(err),
        },
      };
    }

    return this.postToken(
      {
        grant_type: "authorization_code",
        code: parsed.code,
        state: parsed.state,
        client_id: flow.clientId,
        redirect_uri: flow.redirectUri,
        code_verifier: flow.codeVerifier,
      },
      flow.clientId,
      false,
      shutdownSignal,
    );
  }

  async refresh(
    params: ProviderOAuthRefreshParams,
    shutdownSignal?: AbortSignal,
  ): Promise<ProviderOAuthResult> {
    if (params.oauth_type !== CLAUDE_OAUTH_TYPE) {
      return {
        error: { kind: "protocol", message: `Unsupported OAuth type: ${params.oauth_type}` },
      };
    }
    const refreshToken = params.refresh_token?.trim();
    if (!refreshToken) {
      return {
        error: { kind: "needs_login", message: "Missing refresh token" },
      };
    }
    const clientId = params.client_id?.trim() || this.defaultClientId;
    return this.postToken(
      {
        grant_type: "refresh_token",
        refresh_token: refreshToken,
        client_id: clientId,
      },
      clientId,
      true,
      shutdownSignal,
    );
  }

  private async postToken(
    payload: Record<string, string>,
    clientId: string,
    isRefresh: boolean,
    shutdownSignal?: AbortSignal,
  ): Promise<ProviderOAuthResult> {
    const controller = new AbortController();
    const signal = shutdownSignal
      ? AbortSignal.any([shutdownSignal, controller.signal])
      : controller.signal;
    const timer = setTimeout(() => controller.abort(), this.tokenTimeoutMs);
    timer.unref?.();

    let response: Response;
    let rawText: string;
    try {
      response = await this.fetchFn(this.tokenUrl, {
        method: "POST",
        redirect: "error",
        headers: {
          "content-type": "application/json",
          accept: "application/json",
        },
        body: JSON.stringify(payload),
        signal,
      });
      rawText = await response.text();
    } catch {
      if (signal.aborted && !controller.signal.aborted) {
        return { error: { kind: "network", message: "OAuth token request cancelled" } };
      }
      return {
        error: controller.signal.aborted
          ? { kind: "timeout", message: `OAuth token request timed out after ${this.tokenTimeoutMs}ms` }
          : { kind: "network", message: "OAuth token request failed" },
      };
    } finally {
      clearTimeout(timer);
    }

    let body: TokenResponseBody = {};
    if (rawText.trim()) {
      try {
        const parsed = JSON.parse(rawText);
        if (typeof parsed === "object" && parsed !== null) {
          body = parsed as TokenResponseBody;
        }
      } catch {
        if (response.ok) {
          return {
            error: { kind: "protocol", message: "OAuth token endpoint returned non-JSON body" },
          };
        }
      }
    }

    if (!response.ok) {
      const errCode =
        typeof body.error === "string" && OAUTH_ERROR_CODES.has(body.error) ? body.error : null;
      const message = `OAuth token endpoint returned HTTP ${response.status}${errCode ? `: ${errCode}` : ""}`;
      if (errCode === "invalid_grant" || errCode === "invalid_token" ||
          (isRefresh && response.status === 401 && errCode === null)) {
        return { error: { kind: "needs_login", message } };
      }
      if (response.status === 403 && errCode === "access_denied") {
        return { error: { kind: "entitlement", message } };
      }
      return {
        error: {
          kind: errCode === "server_error" || errCode === "temporarily_unavailable" ||
            (errCode === null && (response.status >= 500 || response.status === 429))
            ? "network" : "protocol",
          message,
        },
      };
    }

    const accessToken = typeof body.access_token === "string" ? body.access_token.trim() : "";
    if (!accessToken) {
      return {
        error: { kind: "protocol", message: "OAuth token response missing access_token" },
      };
    }
    const refreshToken = typeof body.refresh_token === "string" ? body.refresh_token.trim() : "";
    if (!refreshToken && (!isRefresh || body.refresh_token != null)) {
      return {
        error: { kind: "protocol", message: "OAuth token response requires a non-empty refresh_token" },
      };
    }
    const expiresInSecs = body.expires_in;
    if (typeof expiresInSecs !== "number" || !Number.isFinite(expiresInSecs) ||
        expiresInSecs <= 0 || expiresInSecs > MAX_EXPIRES_IN_SECS) {
      return {
        error: { kind: "protocol", message: "OAuth token response has invalid expires_in" },
      };
    }
    const expiresAt = new Date(this.nowFn() + Math.floor(expiresInSecs * 1000)).toISOString();
    const accountId =
      (typeof body.account?.uuid === "string" && body.account.uuid.trim()) ||
      (typeof body.organization?.uuid === "string" && body.organization.uuid.trim()) ||
      null;
    const idToken = typeof body.id_token === "string" && body.id_token.trim() ? body.id_token.trim() : null;

    const credential: ProviderOAuthCredentialWire = {
      oauth_type: CLAUDE_OAUTH_TYPE,
      client_id: clientId,
      access_token: accessToken,
      refresh_token: refreshToken, // The host keeps its current token for an empty replacement.
      expires_at: expiresAt,
      ...(accountId ? { account_id: accountId } : {}),
      ...(idToken ? { id_token: idToken } : {}),
    };
    return { credential };
  }
}
