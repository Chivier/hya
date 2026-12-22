/**
 * Canonical Hya domain types and JSON-RPC 2.0 wire types matching
 * `crates/hya-native-v3-wire/src/domain/{event,message,model,ids}.rs`
 * and `crates/hya-backend/src/plugin/messages.rs`.
 */

export type Role = "user" | "assistant" | "system";

export type FinishReason = "stop" | "tool_calls" | "length" | "cancelled" | "error" | "refusal";

export type FinishCause =
  | "user_cancel"
  | "shutdown"
  | "leader_failed"
  | "interrupted"
  | "provider_error"
  | "archived"
  | "other";

export type ReasoningEffort =
  | "none"
  | "off"
  | "minimal"
  | "low"
  | "medium"
  | "high"
  | "xhigh"
  | "max"
  | "ultra"
  | "persistent";

export type ReasoningReplayWire =
  | "none"
  | "provider_data"
  | "signed_current_turn"
  | "reasoning_content"
  | "google_thought";

export interface TokenUsage {
  input: number;
  output: number;
  reasoning: number;
  cache_read: number;
  cache_write: number;
  reasoning_unknown?: boolean;
}

export type ToolPartState =
  | { phase: "pending"; input: unknown }
  | { phase: "running"; input: unknown }
  | { phase: "completed"; input: unknown; output: unknown; time_ms: number }
  | { phase: "error"; input: unknown; message: string; value?: unknown };

export type Part =
  | { type: "text"; id: string; text: string }
  | { type: "reasoning"; id: string; text: string; provider_data?: unknown }
  | { type: "media"; id: string; media_type: string; data: string; filename?: string }
  | {
      type: "tool";
      id: string;
      call_id: string;
      name: string;
      state: ToolPartState;
      provider_data?: unknown;
    };

export type Message =
  | { role: "user"; id: string; parts: Part[] }
  | {
      role: "assistant";
      id: string;
      agent: string;
      model: string;
      parts: Part[];
      last_step_start?: number | null;
      last_round?: TokenUsage | null;
      finish?: FinishReason | null;
      tokens?: TokenUsage | null;
    }
  | { role: "system"; id: string; content: string };

export interface ToolSchema {
  name: string;
  description: string;
  input_schema: Record<string, unknown>;
  output_schema?: Record<string, unknown> | null;
}

/** Canonical streaming `Event` variants emitted by a model provider. */
export type ProviderEvent =
  | { type: "text_start"; session: string; message: string; part: string }
  | { type: "text_delta"; session: string; message: string; part: string; delta: string }
  | { type: "text_end"; session: string; message: string; part: string }
  | { type: "reasoning_start"; session: string; message: string; part: string; reason?: string }
  | { type: "reasoning_delta"; session: string; message: string; part: string; delta: string }
  | {
      type: "reasoning_end";
      session: string;
      message: string;
      part: string;
      provider_data?: unknown;
    }
  | {
      type: "tool_input_start";
      session: string;
      message: string;
      part: string;
      call: string;
      name: string;
    }
  | {
      type: "tool_input_delta";
      session: string;
      message: string;
      part: string;
      call: string;
      name: string;
      delta: string;
    }
  | {
      type: "tool_call_requested";
      session: string;
      message: string;
      part: string;
      call: string;
      name: string;
      input: unknown;
      provider_data?: unknown;
    }
  | {
      type: "message_finished";
      session: string;
      message: string;
      role: "assistant";
      finish: FinishReason;
      tokens?: TokenUsage;
      cause?: FinishCause;
    };

export interface ProviderOAuthInfo {
  oauth_type: string;
  default_base_url: string;
  default_model: string;
  supports_loopback: boolean;
  supports_manual_code: boolean;
  supports_revoke: boolean;
  loopback_path?: string;
  authorize_origins: string[];
}

export interface ProviderKindInfo {
  kind: string;
  aliases: string[];
  description: string;
  min_output_tokens: number;
  prompt_cache: boolean;
  tool_images: boolean;
  reasoning_replay: ReasoningReplayWire;
  reasoning_variant_labels: string[];
  supports_subscription_auth: boolean;
  oauth?: ProviderOAuthInfo;
}

export interface RouteCredentialWire {
  token: string;
  account_id?: string | null;
  oauth_type?: string | null;
}

export interface ProviderOAuthStartParams {
  oauth_type: string;
  loopback?: boolean;
  redirect_uri?: string | null;
  client_id?: string | null;
  login_hint?: string | null;
}

export interface ProviderOAuthStartResult {
  flow_id: string;
  authorize_url: string;
  state: string;
  loopback: boolean;
  manual_code_prompt?: string;
}

export interface ProviderOAuthExchangeParams {
  oauth_type: string;
  flow_id: string;
  code: string;
  state?: string | null;
}

export interface ProviderOAuthRefreshParams {
  oauth_type: string;
  refresh_token: string;
  client_id?: string | null;
}

export type ProviderOAuthErrorKindWire =
  | "needs_login"
  | "entitlement"
  | "network"
  | "protocol"
  | "timeout";

export interface ProviderOAuthErrorWire {
  kind: ProviderOAuthErrorKindWire;
  message: string;
}

export interface ProviderOAuthCredentialWire {
  oauth_type: string;
  client_id?: string | null;
  access_token: string;
  refresh_token: string;
  expires_at: string;
  account_id?: string | null;
  id_token?: string | null;
}

export interface ProviderOAuthResult {
  credential?: ProviderOAuthCredentialWire | null;
  error?: ProviderOAuthErrorWire | null;
}

export interface ProviderModelsParams {
  kind: string;
  provider_id: string;
  base_url: string;
  credential?: RouteCredentialWire | null;
  headers?: Record<string, string>;
}

export type AuthPresenceWire =
  | "credentialed"
  | "unauthenticated"
  | "auth_required"
  | "auth_rejected";

export interface DiscoveredModelCostWire {
  input: number;
  output: number;
  cache_read?: number;
  cache_write?: number;
}

export interface DiscoveredModelWire {
  id: string;
  display_name?: string;
  reasoning_default?: ReasoningEffort;
  reasoning_variants?: string[];
  context_limit?: number;
  output_limit?: number;
  tools?: boolean;
  image_input?: boolean;
  cost?: DiscoveredModelCostWire;
}

export type CatalogErrorKind =
  | "transport"
  | "timeout"
  | "http_status"
  | "decode"
  | "schema"
  | "invalid_url";

export interface CatalogWireError {
  kind: CatalogErrorKind;
  status?: number;
  message: string;
}

export interface ProviderModelsResult {
  auth: AuthPresenceWire;
  models: DiscoveredModelWire[];
  error: CatalogWireError | null;
}

export interface ProviderStreamStartParams {
  stream_id: string;
  kind: string;
  provider_id: string;
  base_url: string;
  credential?: RouteCredentialWire | null;
  session: string;
  message: string;
  model: string;
  system?: string | null;
  messages: Message[];
  tools: ToolSchema[];
  temperature?: number | null;
  max_output_tokens?: number | null;
  output_limit?: number | null;
  reasoning_effort?: ReasoningEffort | null;
  images?: boolean;
  prompt_cache?: boolean;
  headers?: Record<string, string>;
  compat?: Record<string, unknown>;
}

export interface ProviderStreamEventParams {
  stream_id: string;
  events: ProviderEvent[];
}

export type ProviderWireErrorKind =
  | "http_status"
  | "auth_expired"
  | "transport"
  | "stream_interrupted"
  | "decode"
  | "incompatible"
  | "http";

export interface ProviderWireError {
  kind: ProviderWireErrorKind;
  status?: number;
  message: string;
  retry_after_ms?: number;
}

export interface ProviderStreamEndParams {
  stream_id: string;
  error: ProviderWireError | null;
}

export interface ProviderStreamCancelParams {
  stream_id: string;
}

export class ProviderError extends Error {
  readonly kind: ProviderWireErrorKind;
  readonly status?: number;
  readonly retryAfterMs?: number;

  constructor(
    kind: ProviderWireErrorKind,
    message: string,
    opts?: { status?: number; retryAfterMs?: number },
  ) {
    super(message);
    this.name = "ProviderError";
    this.kind = kind;
    this.status = opts?.status;
    this.retryAfterMs = opts?.retryAfterMs;
  }

  toWire(): ProviderWireError {
    const out: ProviderWireError = {
      kind: this.kind,
      message: this.message,
    };
    if (this.status !== undefined) out.status = this.status;
    if (this.retryAfterMs !== undefined) out.retry_after_ms = this.retryAfterMs;
    return out;
  }
}

export function toProviderWireError(err: unknown): ProviderWireError {
  if (err instanceof ProviderError) {
    return err.toWire();
  }
  if (err instanceof Error) {
    return { kind: "transport", message: err.message };
  }
  return { kind: "transport", message: String(err) };
}
