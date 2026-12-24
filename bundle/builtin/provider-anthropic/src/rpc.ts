import { declareMounts, mountOffer } from "../../../shared/hya-bus-process/process";
import {
  type BundleConfig,
  type ResolvedTransport,
  isOAuthCredential,
  loadBundleConfig,
  selectTransport,
} from "./config";
import { CLAUDE_OAUTH_INFO, ClaudeOAuthManager, type ClaudeOAuthOptions } from "./oauth";
import { discoverMessagesModels, type FetchLike, streamMessages } from "./transport_messages";
import { SdkSessionManager, type SdkTransportDeps } from "./transport_sdk";
import {
  type ProviderEvent,
  type ProviderKindInfo,
  type ProviderModelsParams,
  type ProviderOAuthExchangeParams,
  type ProviderOAuthRefreshParams,
  type ProviderOAuthStartParams,
  type ProviderStreamStartParams,
  toProviderWireError,
} from "./types";

export const PLUGIN_ID = "provider-anthropic";
export const PLUGIN_VERSION = "0.4.4";

export const ANTHROPIC_PROVIDER_INFO: ProviderKindInfo = {
  kind: "anthropic",
  aliases: ["claude-sdk", "anthropic-sdk"],
  description: "Anthropic Messages & Claude Agent SDK",
  min_output_tokens: 1,
  prompt_cache: true,
  tool_images: true,
  reasoning_replay: "signed_current_turn",
  reasoning_variant_labels: ["low", "medium", "high", "xhigh", "max"],
  supports_subscription_auth: true,
  oauth: CLAUDE_OAUTH_INFO,
};

export const INITIALIZE_RESULT = {
  protocol_version: 1,
  plugin: {
    id: PLUGIN_ID,
    version: PLUGIN_VERSION,
    kind: "bun" as const,
  },
  hooks: [] as unknown[],
  tools: [] as unknown[],
  providers: [ANTHROPIC_PROVIDER_INFO],
  mounts: declareMounts([
    mountOffer("hya.provider/anthropic", {
      topology: "exclusive",
      mode: "scoped",
      supports_stream: true,
    }),
    mountOffer(`hya.oauth/${CLAUDE_OAUTH_INFO.oauth_type}`, {
      topology: "exclusive",
      mode: "scoped",
    }),
  ]),
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export interface RpcServerOptions {
  write: (frame: unknown) => Promise<void> | void;
  loadConfig?: () => BundleConfig;
  fetchFn?: FetchLike;
  sdkManager?: SdkSessionManager;
  sdkDeps?: SdkTransportDeps;
  oauthManager?: ClaudeOAuthManager;
  oauthOpts?: ClaudeOAuthOptions;
  discoveryTimeoutMs?: number;
}

const DEFAULT_DISCOVERY_TIMEOUT_MS = 30_000;

interface ActiveStream {
  controller: AbortController;
  session: string;
  transport: "sdk" | "messages";
}

export class ProviderRpcServer {
  private readonly writeFrame: (frame: unknown) => Promise<void>;
  private readonly loadConfigFn: () => BundleConfig;
  private readonly fetchFn: FetchLike;
  private readonly discoveryTimeoutMs: number;
  readonly sdkManager: SdkSessionManager;
  readonly oauthManager: ClaudeOAuthManager;
  private readonly activeStreams = new Map<string, ActiveStream>();
  private writeChain: Promise<void> = Promise.resolve();
  private readonly shutdown = new AbortController();
  private closed = false;

  constructor(opts: RpcServerOptions) {
    this.writeFrame = (frame: unknown) => {
      const next = this.writeChain.then(() => opts.write(frame));
      this.writeChain = next.catch(() => {});
      return next;
    };
    this.loadConfigFn = opts.loadConfig ?? (() => loadBundleConfig());
    this.fetchFn = opts.fetchFn ?? fetch;
    this.discoveryTimeoutMs = opts.discoveryTimeoutMs ?? DEFAULT_DISCOVERY_TIMEOUT_MS;
    this.sdkManager = opts.sdkManager ?? new SdkSessionManager(opts.sdkDeps);
    this.oauthManager =
      opts.oauthManager ??
      new ClaudeOAuthManager({
        fetchFn: this.fetchFn,
        ...opts.oauthOpts,
      });
  }

  get activeStreamCount(): number {
    return this.activeStreams.size;
  }

  /** Wait for all currently queued outgoing frames to be flushed. */
  async flush(): Promise<void> {
    await this.writeChain;
  }

  /** Handle one parsed JSON-RPC 2.0 frame. Returns `true` when the server should shut down. */
  async handleMessage(message: unknown): Promise<boolean> {
    if (!isRecord(message) || message.jsonrpc !== "2.0" || typeof message.method !== "string") {
      await this.writeFrame({
        jsonrpc: "2.0",
        id: null,
        error: { code: -32600, message: "Invalid Request" },
      });
      return false;
    }

    const id = message.id;
    const isNotification = id === undefined;
    if (!isNotification) {
      const validId =
        typeof id === "string" || (typeof id === "number" && Number.isSafeInteger(id));
      if (!validId) {
        await this.writeFrame({
          jsonrpc: "2.0",
          id: null,
          error: { code: -32600, message: "Invalid request id" },
        });
        return false;
      }
    }

    const replyResult = async (result: unknown) => {
      if (!isNotification) {
        await this.writeFrame({ jsonrpc: "2.0", id, result });
      }
    };
    const replyError = async (code: number, msg: string, data?: unknown) => {
      if (!isNotification) {
        const error: Record<string, unknown> = { code, message: msg };
        if (data !== undefined) error.data = data;
        await this.writeFrame({ jsonrpc: "2.0", id, error });
      }
    };

    switch (message.method) {
      case "initialize": {
        if (!isRecord(message.params) || message.params.protocol_version !== 1) {
          await replyError(-32602, "Expected protocol_version 1");
          return false;
        }
        await replyResult(INITIALIZE_RESULT);
        return false;
      }

      case "shutdown": {
        this.shutdownAll();
        await replyResult({});
        return true;
      }

      case "provider/models": {
        if (!isRecord(message.params)) {
          await replyError(-32602, "Expected provider/models params object");
          return false;
        }
        const params = message.params as unknown as ProviderModelsParams;
        if ((params.kind != null && typeof params.kind !== "string") ||
            (params.base_url != null && typeof params.base_url !== "string")) {
          await replyError(-32602, "Expected string kind and base_url");
          return false;
        }
        let config: BundleConfig;
        let transport: ResolvedTransport;
        try {
          config = this.loadConfigFn();
          transport = selectTransport({
            kind: params.kind ?? "anthropic",
            baseUrl: params.base_url ?? "",
            hasCredential: Boolean(params.credential?.token),
            isOAuth: isOAuthCredential(params.credential),
            config,
          });
        } catch (err) {
          await replyError(-32603, err instanceof Error ? err.message : String(err));
          return false;
        }
        if (this.closed) return false;
        const timeoutController = new AbortController();
        const timer = setTimeout(() => {
          timeoutController.abort(
            new Error(`Model discovery timed out after ${this.discoveryTimeoutMs}ms`),
          );
        }, this.discoveryTimeoutMs);
        timer.unref?.();
        try {
          const signal = AbortSignal.any([this.shutdown.signal, timeoutController.signal]);
          const result =
            transport === "sdk"
              ? await this.sdkManager.discoverModels(params, config, signal)
              : await discoverMessagesModels(params, this.fetchFn, signal);
          if (!this.closed) await replyResult(result);
        } catch (err) {
          if (this.closed) return false;
          const msg = err instanceof Error ? err.message : String(err);
          const isTimeout =
            timeoutController.signal.aborted ||
            msg.toLowerCase().includes("timeout") ||
            msg.toLowerCase().includes("abort");
          await replyResult({
            auth: params.credential?.token ? "credentialed" : "unauthenticated",
            models: [],
            error: {
              kind: isTimeout ? "timeout" : "transport",
              message: msg,
            },
          });
        } finally {
          clearTimeout(timer);
        }
        return false;
      }

      case "provider/oauth_start": {
        if (!isRecord(message.params) || typeof message.params.oauth_type !== "string") {
          await replyError(-32602, "Expected provider/oauth_start params with oauth_type");
          return false;
        }
        try {
          const result = this.oauthManager.start(
            message.params as unknown as ProviderOAuthStartParams,
          );
          await replyResult(result);
        } catch (err) {
          await replyError(-32602, err instanceof Error ? err.message : String(err));
        }
        return false;
      }

      case "provider/oauth_exchange": {
        if (
          !isRecord(message.params) ||
          typeof message.params.oauth_type !== "string" ||
          typeof message.params.flow_id !== "string" ||
          typeof message.params.code !== "string" ||
          (message.params.state != null && typeof message.params.state !== "string")
        ) {
          await replyError(
            -32602,
            "Expected provider/oauth_exchange params with oauth_type, flow_id, and code",
          );
          return false;
        }
        const result = await this.oauthManager.exchange(
          message.params as unknown as ProviderOAuthExchangeParams,
          this.shutdown.signal,
        ).catch(() => null);
        if (!this.closed) {
          if (result === null) await replyError(-32603, "OAuth token exchange failed");
          else await replyResult(result);
        }
        return false;
      }

      case "provider/oauth_refresh": {
        if (
          !isRecord(message.params) ||
          typeof message.params.oauth_type !== "string" ||
          typeof message.params.refresh_token !== "string" ||
          (message.params.client_id != null && typeof message.params.client_id !== "string")
        ) {
          await replyError(
            -32602,
            "Expected provider/oauth_refresh params with oauth_type and refresh_token",
          );
          return false;
        }
        const result = await this.oauthManager.refresh(
          message.params as unknown as ProviderOAuthRefreshParams,
          this.shutdown.signal,
        ).catch(() => null);
        if (!this.closed) {
          if (result === null) await replyError(-32603, "OAuth token refresh failed");
          else await replyResult(result);
        }
        return false;
      }

      case "provider/stream_start": {
        const validated = validateStreamStartParams(message.params);
        if (!validated.ok) {
          await replyError(-32602, validated.error);
          return false;
        }
        const params = validated.params;
        if (this.activeStreams.has(params.stream_id)) {
          await replyError(-32602, `Duplicate stream_id: ${params.stream_id}`);
          return false;
        }

        let config: BundleConfig;
        let transport: ResolvedTransport;
        try {
          config = this.loadConfigFn();
          transport = selectTransport({
            kind: params.kind,
            baseUrl: params.base_url,
            hasCredential: Boolean(params.credential?.token),
            isOAuth: isOAuthCredential(params.credential),
            config,
          });
        } catch (err) {
          await replyError(-32603, err instanceof Error ? err.message : String(err));
          return false;
        }
        const controller = new AbortController();
        this.activeStreams.set(params.stream_id, {
          controller,
          session: params.session,
          transport,
        });

        // Acknowledge immediately so concurrent streams and request admission never block.
        await replyResult({ ok: true });

        // Launch stream asynchronously.
        void this.runStream(params, transport, config, controller);
        return false;
      }

      case "provider/stream_cancel": {
        if (isRecord(message.params) && typeof message.params.stream_id === "string") {
          this.cancelStream(message.params.stream_id);
        }
        if (!isNotification) {
          await replyResult({ ok: true });
        }
        return false;
      }

      default: {
        await replyError(-32601, `Method not found: ${message.method}`);
        return false;
      }
    }
  }

  cancelStream(streamId: string): void {
    const active = this.activeStreams.get(streamId);
    if (!active) return;
    // Aborting the stream's AbortController closes only the specific SDK session
    // entry owned by this stream (or cancels its lock wait) without disturbing
    // any newer Query that may occupy the same session slot.
    active.controller.abort();
  }

  shutdownAll(): void {
    this.closed = true;
    this.shutdown.abort();
    for (const active of this.activeStreams.values()) {
      active.controller.abort();
    }
    this.activeStreams.clear();
    this.sdkManager.closeAll();
  }

  private async runStream(
    params: ProviderStreamStartParams,
    transport: "sdk" | "messages",
    config: BundleConfig,
    controller: AbortController,
  ): Promise<void> {
    const emit = async (events: ProviderEvent[]): Promise<void> => {
      if (this.closed || events.length === 0) return;
      await this.writeFrame({
        jsonrpc: "2.0",
        method: "provider/stream_event",
        params: {
          stream_id: params.stream_id,
          events,
        },
      });
    };

    let wireError = null;
    try {
      if (transport === "sdk") {
        await this.sdkManager.stream(params, config, emit, controller.signal);
      } else {
        await streamMessages(params, emit, controller.signal, this.fetchFn);
      }
    } catch (err) {
      wireError = toProviderWireError(err);
    } finally {
      this.activeStreams.delete(params.stream_id);
      if (!this.closed) {
        await this.writeFrame({
          jsonrpc: "2.0",
          method: "provider/stream_end",
          params: {
            stream_id: params.stream_id,
            error: wireError,
          },
        }).catch(() => {});
      }
    }
  }
}

function validateStreamStartParams(
  raw: unknown,
): { ok: true; params: ProviderStreamStartParams } | { ok: false; error: string } {
  if (!isRecord(raw)) {
    return { ok: false, error: "Expected provider/stream_start params object" };
  }
  for (const field of ["stream_id", "kind", "session", "message", "model"] as const) {
    if (typeof raw[field] !== "string" || raw[field].length === 0) {
      return { ok: false, error: `Missing or invalid field: ${field}` };
    }
  }
  if (!Array.isArray(raw.messages)) {
    return { ok: false, error: "Missing or invalid field: messages" };
  }
  const params: ProviderStreamStartParams = {
    stream_id: raw.stream_id as string,
    kind: raw.kind as string,
    provider_id: typeof raw.provider_id === "string" ? raw.provider_id : (raw.kind as string),
    base_url: typeof raw.base_url === "string" ? raw.base_url : "https://api.anthropic.com/v1",
    credential: (raw.credential as ProviderStreamStartParams["credential"]) ?? null,
    session: raw.session as string,
    message: raw.message as string,
    model: raw.model as string,
    system: typeof raw.system === "string" ? raw.system : null,
    messages: raw.messages as ProviderStreamStartParams["messages"],
    tools: Array.isArray(raw.tools) ? (raw.tools as ProviderStreamStartParams["tools"]) : [],
    temperature: typeof raw.temperature === "number" ? raw.temperature : null,
    max_output_tokens: typeof raw.max_output_tokens === "number" ? raw.max_output_tokens : null,
    output_limit: typeof raw.output_limit === "number" ? raw.output_limit : null,
    reasoning_effort:
      (raw.reasoning_effort as ProviderStreamStartParams["reasoning_effort"]) ?? null,
    images: typeof raw.images === "boolean" ? raw.images : false,
    prompt_cache: typeof raw.prompt_cache === "boolean" ? raw.prompt_cache : true,
    headers: isRecord(raw.headers) ? (raw.headers as Record<string, string>) : undefined,
    compat: isRecord(raw.compat) ? raw.compat : undefined,
  };
  return { ok: true, params };
}
