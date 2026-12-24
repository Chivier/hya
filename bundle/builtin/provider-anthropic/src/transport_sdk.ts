import { createHash } from "node:crypto";
import {
  type AccountInfo,
  type McpSdkServerConfigWithInstance,
  type ModelInfo,
  type Options as SdkOptions,
  type Query,
  query as realSdkQuery,
  type SDKMessage,
  type SDKUserMessage,
} from "@anthropic-ai/claude-agent-sdk";
import {
  type BundleConfig,
  CLAUDE_OAUTH_ENDPOINT_ERROR,
  type ExecutableResolverDeps,
  hasAmbientClaudeOAuth,
  isDefaultAnthropicUrl,
  isOAuthCredential,
  resolveClaudeExecutable,
} from "./config";
import { AnthropicStreamDecoder } from "./decoder";
import {
  anthropicImageSource,
  bareModelId,
  renderToolResult,
  ToolImageReplay,
  toolInput,
  wireModelId,
} from "./media";
import {
  acceptsAnthropicDisabledThinking,
  anthropicBudget,
  anthropicEffort,
  assertAnthropicModelEffort,
  assertSupportedAnthropicEffort,
  canonicalReasoningReason,
  usesAnthropicAdaptiveThinking,
} from "./transport_messages";
import {
  type DiscoveredModelWire,
  type Message,
  type Part,
  ProviderError,
  type ProviderEvent,
  type ProviderModelsParams,
  type ProviderModelsResult,
  type ProviderStreamStartParams,
  type ReasoningEffort,
  type ToolSchema,
} from "./types";

const MCP_SERVER_NAME = "hya";
const MCP_TOOL_TIMEOUT_MS = 3_600_000;
const DEFAULT_IDLE_TTL_MS = 10 * 60 * 1000;

export type SdkQueryFn = (params: {
  prompt: string | AsyncIterable<SDKUserMessage>;
  options?: SdkOptions;
}) => Query;

export interface SdkTransportDeps {
  queryFn?: SdkQueryFn;
  executableDeps?: ExecutableResolverDeps;
  idleTtlMs?: number;
}

interface SdkMcpTransport {
  start(): Promise<void>;
  send(message: unknown): Promise<void>;
  close(): Promise<void>;
  onmessage?: (message: unknown) => void;
  onclose?: () => void;
  onerror?: (error: Error) => void;
}

export interface McpToolCallResult {
  content: Array<
    | { type: "text"; text: string }
    | { type: "image"; data: string; mimeType: string }
  >;
  isError?: boolean;
}

export interface IncomingMcpToolCall {
  name: string;
  args: Record<string, unknown>;
  toolUseId?: string;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Build a raw-JSON-Schema in-process MCP server (`McpSdkServerConfigWithInstance`)
 * without Zod conversion, so every Hya/MCP tool JSON Schema passes through verbatim
 * with `_meta: { "anthropic/alwaysLoad": true }`.
 */
export function createHyaMcpServer(
  tools: readonly ToolSchema[],
  onToolCall: (call: IncomingMcpToolCall) => Promise<McpToolCallResult>,
  onClose?: () => void,
): McpSdkServerConfigWithInstance {
  const mcpTools = tools.map((t) => ({
    name: t.name,
    description: t.description,
    inputSchema: t.input_schema,
    _meta: { "anthropic/alwaysLoad": true },
  }));

  const instance = {
    async connect(transport: SdkMcpTransport): Promise<void> {
      transport.onclose = () => {
        onClose?.();
      };
      transport.onmessage = (raw: unknown) => {
        if (!isRecord(raw) || typeof raw.method !== "string") return;
        const id = raw.id;
        // Notifications have no id; ignore them without replying.
        if (id === undefined) return;

        const respond = (result: unknown) => {
          void transport.send({ jsonrpc: "2.0", id, result }).catch(() => {});
        };
        const respondError = (code: number, message: string) => {
          void transport.send({ jsonrpc: "2.0", id, error: { code, message } }).catch(() => {});
        };

        switch (raw.method) {
          case "initialize": {
            const params = isRecord(raw.params) ? raw.params : {};
            const protocolVersion =
              typeof params.protocolVersion === "string" ? params.protocolVersion : "2025-11-25";
            respond({
              protocolVersion,
              capabilities: { tools: {} },
              serverInfo: { name: MCP_SERVER_NAME, version: "0.4.5" },
            });
            return;
          }
          case "ping": {
            respond({});
            return;
          }
          case "tools/list": {
            respond({ tools: mcpTools });
            return;
          }
          case "tools/call": {
            const params = isRecord(raw.params) ? raw.params : {};
            const name = typeof params.name === "string" ? params.name : "";
            const args = isRecord(params.arguments) ? params.arguments : {};
            const meta = isRecord(params._meta)
              ? params._meta
              : isRecord(raw._meta)
                ? raw._meta
                : undefined;
            const toolUseId =
              (typeof meta?.["claudecode/toolUseId"] === "string"
                ? meta["claudecode/toolUseId"]
                : undefined) ??
              (typeof meta?.toolUseId === "string" ? meta.toolUseId : undefined);
            onToolCall({ name, args, toolUseId })
              .then((result) => respond(result))
              .catch((err) => {
                respond({
                  content: [
                    {
                      type: "text",
                      text: err instanceof Error ? err.message : String(err),
                    },
                  ],
                  isError: true,
                });
              });
            return;
          }
          default: {
            respondError(-32601, `Method not found: ${raw.method}`);
            return;
          }
        }
      };
      await transport.start();
    },
  };

  return {
    type: "sdk",
    name: MCP_SERVER_NAME,
    timeout: MCP_TOOL_TIMEOUT_MS,
    instance: instance as unknown as McpSdkServerConfigWithInstance["instance"],
  };
}

/**
 * Async push queue feeding `SDKUserMessage` turns into an active `Query`.
 */
class AsyncInputQueue implements AsyncIterable<SDKUserMessage> {
  private readonly items: SDKUserMessage[] = [];
  private readonly waiters: Array<(res: IteratorResult<SDKUserMessage>) => void> = [];
  private closed = false;

  push(item: SDKUserMessage): void {
    if (this.closed) return;
    const waiter = this.waiters.shift();
    if (waiter) {
      waiter({ value: item, done: false });
    } else {
      this.items.push(item);
    }
  }

  close(): void {
    if (this.closed) return;
    this.closed = true;
    while (this.waiters.length > 0) {
      const waiter = this.waiters.shift();
      waiter?.({ value: undefined, done: true });
    }
  }

  [Symbol.asyncIterator](): AsyncIterator<SDKUserMessage> {
    return {
      next: () => {
        if (this.items.length > 0) {
          return Promise.resolve({ value: this.items.shift()!, done: false });
        }
        if (this.closed) {
          return Promise.resolve({ value: undefined, done: true });
        }
        return new Promise((resolve) => {
          this.waiters.push(resolve);
        });
      },
    };
  }
}

interface PendingMcpCall {
  name: string;
  toolUseId?: string;
  resolve: (result: McpToolCallResult) => void;
  reject: (err: Error) => void;
}

interface BufferedToolResult {
  name: string;
  toolUseId?: string;
  result: McpToolCallResult;
}

function normalizeToolUseId(toolUseId?: string): string | undefined {
  return typeof toolUseId === "string" && toolUseId.length > 0 ? toolUseId : undefined;
}

/**
 * Race-free rendezvous between Claude Code's in-process MCP `tools/call`
 * invocations and Hya's host-executed tool results delivered on round N+1.
 *
 * Matching rules:
 * - Known `tool_use_id`s match strictly by exact ID (never falling back to name).
 * - Unmatched results are buffered until the corresponding call arrives.
 * - Name-only matching is permitted ONLY when neither side carries an ID and
 *   there is a single unambiguous candidate.
 */
export class ToolResultMailbox {
  private readonly waiting: PendingMcpCall[] = [];
  private readonly buffered: BufferedToolResult[] = [];
  private closed = false;

  waitForResult(call: IncomingMcpToolCall): Promise<McpToolCallResult> {
    if (this.closed) {
      return Promise.reject(new Error("SDK session closed"));
    }
    const id = normalizeToolUseId(call.toolUseId);
    const idx = this.findBufferedIndex(call.name, id);
    if (idx !== -1) {
      const [item] = this.buffered.splice(idx, 1);
      return Promise.resolve(item.result);
    }
    return new Promise<McpToolCallResult>((resolve, reject) => {
      this.waiting.push({
        name: call.name,
        toolUseId: id,
        resolve,
        reject,
      });
    });
  }

  deliverResult(name: string, toolUseId: string | undefined, result: McpToolCallResult): void {
    if (this.closed) return;
    const id = normalizeToolUseId(toolUseId);
    const idx = this.findWaitingIndex(name, id);
    if (idx !== -1) {
      const [waiter] = this.waiting.splice(idx, 1);
      waiter.resolve(result);
    } else {
      this.buffered.push({ name, toolUseId: id, result });
    }
  }

  close(reason = "SDK session closed"): void {
    if (this.closed) return;
    this.closed = true;
    this.buffered.length = 0;
    const err = new Error(reason);
    while (this.waiting.length > 0) {
      this.waiting.shift()?.reject(err);
    }
  }

  private findBufferedIndex(name: string, toolUseId?: string): number {
    if (toolUseId !== undefined) {
      return this.buffered.findIndex((b) => b.toolUseId === toolUseId);
    }
    let matchIdx = -1;
    for (let i = 0; i < this.buffered.length; i++) {
      const item = this.buffered[i];
      if (item.toolUseId === undefined && item.name === name) {
        if (matchIdx !== -1) return -1;
        matchIdx = i;
      }
    }
    return matchIdx;
  }

  private findWaitingIndex(name: string, toolUseId?: string): number {
    if (toolUseId !== undefined) {
      return this.waiting.findIndex((w) => w.toolUseId === toolUseId);
    }
    let matchIdx = -1;
    for (let i = 0; i < this.waiting.length; i++) {
      const waiter = this.waiting[i];
      if (waiter.toolUseId === undefined && waiter.name === name) {
        if (matchIdx !== -1) return -1;
        matchIdx = i;
      }
    }
    return matchIdx;
  }
}

interface ExpectedToolCall {
  callId: string;
  upstreamCallId?: string;
  name: string;
}

interface ActiveSdkSession {
  configHash: string;
  query: Query;
  iterator: AsyncIterator<SDKMessage, void>;
  inputQueue: AsyncInputQueue;
  mailbox: ToolResultMailbox;
  state: "running" | "awaiting_tool_results" | "idle_after_turn";
  /** Message IDs present in the history sent before the last completed round. */
  prefixMessageIds: string[];
  /** Assistant message id emitted by the last round. */
  lastAssistantMessageId: string;
  /** Tool calls requested in the last round (when state === "awaiting_tool_results"). */
  expectedToolCalls: ExpectedToolCall[];
  idleTimer?: ReturnType<typeof setTimeout>;
  close: () => void;
}

function canonicalHeaders(headers?: Record<string, string>): Array<[string, string]> {
  if (!headers) return [];
  return Object.entries(headers)
    .map(([k, v]): [string, string] => [k.toLowerCase(), v])
    .sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
}

/**
 * Normalize a non-default provider `base_url` into the base URL format expected by
 * `@anthropic-ai/sdk` / Claude Code (`ANTHROPIC_BASE_URL`), stripping any trailing
 * `/v1` segment since the SDK appends `/v1/messages` itself.
 */
export function normalizeAnthropicBaseUrl(baseUrl: string): string {
  const trimmed = baseUrl.trim();
  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    throw new ProviderError("incompatible", `invalid provider URL: ${baseUrl}`);
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new ProviderError("incompatible", `invalid provider URL scheme: ${baseUrl}`);
  }
  let pathname = url.pathname.replace(/\/+$/, "");
  if (pathname === "/v1") {
    pathname = "";
  } else if (pathname.endsWith("/v1")) {
    pathname = pathname.slice(0, -3);
  }
  url.pathname = pathname || "/";
  const serialized = url.toString();
  return pathname === "" && url.search === "" && url.hash === ""
    ? serialized.replace(/\/+$/, "")
    : serialized;
}

/**
 * Serialize bound provider headers into `ANTHROPIC_CUSTOM_HEADERS` (`Name: Value` lines).
 * Rejects CR/LF/NUL characters and invalid header names to prevent header/env injection.
 */
export function formatAnthropicCustomHeaders(
  headers?: Record<string, string>,
): string | undefined {
  if (!headers) return undefined;
  const lines: string[] = [];
  for (const [rawName, rawValue] of Object.entries(headers)) {
    if (typeof rawName !== "string" || typeof rawValue !== "string") {
      throw new ProviderError("incompatible", "provider headers must be string key/value pairs");
    }
    if (/[\r\n\0]/.test(rawName) || /[\r\n\0]/.test(rawValue)) {
      throw new ProviderError(
        "incompatible",
        `invalid provider header containing newline or NUL character: ${rawName.replace(/[\r\n\0]/g, "?")}`,
      );
    }
    const name = rawName.trim();
    if (!name || name.includes(":") || /\s/.test(name)) {
      throw new ProviderError("incompatible", `invalid provider header name: ${rawName}`);
    }
    lines.push(`${name}: ${rawValue.trim()}`);
  }
  return lines.length > 0 ? lines.join("\n") : undefined;
}

/**
 * Construct the child-process environment for a Claude Agent SDK `Query` bound to the
 * request's credential, endpoint `base_url`, and custom `headers`.
 *
 * - Non-default `base_url` sets `ANTHROPIC_BASE_URL` (normalized without trailing `/v1`)
 *   only when the child environment has no Claude OAuth credentials.
 * - Default/empty `base_url` deletes any inherited `ANTHROPIC_BASE_URL` so a bound key
 *   can never leak to an ambient override.
 * - Bound `headers` set `ANTHROPIC_CUSTOM_HEADERS`; absence deletes any inherited value.
 */
export function buildSdkChildEnv(
  params: Pick<ProviderModelsParams, "base_url" | "credential" | "headers">,
  extra: Record<string, string | undefined> = {},
  baseEnv: Record<string, string | undefined> = process.env,
): Record<string, string | undefined> {
  const env: Record<string, string | undefined> = {
    ...baseEnv,
    ...extra,
  };
  if (params.credential?.token) {
    if (isOAuthCredential(params.credential)) {
      env.CLAUDE_CODE_OAUTH_TOKEN = params.credential.token;
      delete env.ANTHROPIC_API_KEY;
      delete env.ANTHROPIC_AUTH_TOKEN;
    } else {
      env.ANTHROPIC_API_KEY = params.credential.token;
      delete env.ANTHROPIC_AUTH_TOKEN;
      delete env.CLAUDE_CODE_OAUTH_TOKEN;
    }
  }

  const baseUrl = typeof params.base_url === "string" ? params.base_url.trim() : "";
  if (!baseUrl || isDefaultAnthropicUrl(baseUrl)) {
    delete env.ANTHROPIC_BASE_URL;
  } else {
    if (hasAmbientClaudeOAuth(env)) {
      throw new ProviderError("incompatible", CLAUDE_OAUTH_ENDPOINT_ERROR);
    }
    env.ANTHROPIC_BASE_URL = normalizeAnthropicBaseUrl(baseUrl);
  }

  const customHeaders = formatAnthropicCustomHeaders(params.headers);
  if (customHeaders !== undefined) {
    env.ANTHROPIC_CUSTOM_HEADERS = customHeaders;
  } else {
    delete env.ANTHROPIC_CUSTOM_HEADERS;
  }

  return env;
}

function hashSessionConfig(
  params: ProviderStreamStartParams,
  executable: string | undefined,
): string {
  const hash = createHash("sha256");
  hash.update(
    JSON.stringify({
      kind: params.kind,
      provider: params.provider_id,
      baseUrl: params.base_url,
      credential: params.credential?.token ?? null,
      account: params.credential?.account_id ?? null,
      oauthType: params.credential?.oauth_type ?? null,
      headers: canonicalHeaders(params.headers),
      executable: executable ?? null,
      apiKey: process.env.ANTHROPIC_API_KEY ?? null,
      authToken: process.env.ANTHROPIC_AUTH_TOKEN ?? null,
      envBaseUrl: process.env.ANTHROPIC_BASE_URL ?? null,
      oauthToken: process.env.CLAUDE_CODE_OAUTH_TOKEN ?? null,
      bedrock: process.env.CLAUDE_CODE_USE_BEDROCK ?? null,
      vertex: process.env.CLAUDE_CODE_USE_VERTEX ?? null,
      foundry: process.env.CLAUDE_CODE_USE_FOUNDRY ?? null,
      model: wireModelId(params.model),
      system: params.system ?? "",
      tools: params.tools,
      reasoning: canonicalReasoningReason(params.reasoning_effort) ?? null,
    }),
  );
  return hash.digest("hex");
}

function buildSdkThinkingOptions(
  model: string,
  effort: ReasoningEffort | null | undefined,
): { thinking?: SdkOptions["thinking"]; effort?: SdkOptions["effort"] } {
  const normalized = assertSupportedAnthropicEffort(effort);
  if (!normalized) return {};
  // The SDK thinks by default, so an unknown model is still told not to.
  const off: { thinking?: SdkOptions["thinking"] } =
    acceptsAnthropicDisabledThinking(model) === false ? {} : { thinking: { type: "disabled" } };
  if (usesAnthropicAdaptiveThinking(model)) {
    const level = anthropicEffort(normalized);
    if (!level) return off;
    return {
      thinking: { type: "adaptive", display: "summarized" },
      effort: level as SdkOptions["effort"],
    };
  }
  const budgetTokens = anthropicBudget(normalized);
  if (budgetTokens === undefined) return off;
  return {
    thinking: { type: "enabled", budgetTokens, display: "summarized" },
  };
}

function userPartsToContentBlocks(parts: readonly Part[]): Array<Record<string, unknown>> {
  const blocks: Array<Record<string, unknown>> = [];
  for (const part of parts) {
    if (part.type === "text" && part.text.length > 0) {
      blocks.push({ type: "text", text: part.text });
    } else if (part.type === "media") {
      blocks.push({
        type: "image",
        source: anthropicImageSource(part.media_type, part.data),
      });
    }
  }
  return blocks;
}

interface RenderedHistoryMessage {
  text: string;
  images: Array<Record<string, unknown>>;
}

function renderMessageForHistory(msg: Message, images: ToolImageReplay): RenderedHistoryMessage {
  if (msg.role === "system") {
    return {
      text: msg.content.trim().length > 0 ? `[system]\n${msg.content}` : "",
      images: [],
    };
  }
  if (msg.role === "user") {
    const lines: string[] = [];
    for (const part of msg.parts) {
      if (part.type === "text" && part.text.length > 0) {
        lines.push(part.text);
      } else if (part.type === "media") {
        lines.push(`[attached ${part.media_type}${part.filename ? ` (${part.filename})` : ""}]`);
      }
    }
    return {
      text: lines.length > 0 ? `[user]\n${lines.join("\n")}` : "",
      images: [],
    };
  }
  const lines: string[] = [];
  const toolImages: Array<Record<string, unknown>> = [];
  for (const part of msg.parts) {
    if (part.type === "text" && part.text.length > 0) {
      lines.push(part.text);
    } else if (part.type === "tool") {
      const inp = JSON.stringify(toolInput(part.state) ?? {});
      const rendered = renderToolResult(part.id, part.state, images);
      for (const img of rendered.images) {
        try {
          toolImages.push({
            type: "image",
            source: anthropicImageSource(img.mime, img.data),
          });
        } catch {
          // ignore invalid image
        }
      }
      lines.push(
        `[tool_call name="${part.name}"] ${inp}\n[tool_result name="${part.name}" is_error=${rendered.isError}]\n${rendered.text}`,
      );
    }
  }
  return {
    text: lines.length > 0 ? `[assistant]\n${lines.join("\n")}` : "",
    images: toolImages,
  };
}

/**
 * Construct an `SDKUserMessage` for cold-start / resumed / compacted conversations.
 * Preserves native image blocks on the latest user message and permitted tool-result
 * images, and serializes prior history (including `HYA_COMPACTED_CONTEXT`, assistant
 * text, and tool call/result pairs) inside `<conversation_history>...</conversation_history>`.
 */
export function buildColdStartUserMessage(
  messages: readonly Message[],
  sessionId: string,
  includeImages: boolean,
): SDKUserMessage {
  const images = new ToolImageReplay(messages, includeImages);

  if (messages.length === 1 && messages[0].role === "user") {
    const blocks = userPartsToContentBlocks(messages[0].parts);
    const content =
      blocks.length === 1 && blocks[0].type === "text"
        ? (blocks[0].text as string)
        : blocks.length > 0
          ? blocks
          : "";
    return {
      type: "user",
      message: { role: "user", content: content as SDKUserMessage["message"]["content"] },
      parent_tool_use_id: null,
      session_id: sessionId,
    };
  }

  const last = messages[messages.length - 1];
  const hasTrailingUser = last?.role === "user";
  const historySlice = hasTrailingUser ? messages.slice(0, -1) : messages;
  const historySegments: string[] = [];
  const historyImages: Array<Record<string, unknown>> = [];
  for (const m of historySlice) {
    const rendered = renderMessageForHistory(m, images);
    if (rendered.text.length > 0) {
      historySegments.push(rendered.text);
    }
    historyImages.push(...rendered.images);
  }

  const blocks: Array<Record<string, unknown>> = [];
  if (historySegments.length > 0) {
    blocks.push({
      type: "text",
      text: `<conversation_history>\n${historySegments.join("\n\n")}\n</conversation_history>`,
    });
  }
  blocks.push(...historyImages);

  if (hasTrailingUser) {
    blocks.push(...userPartsToContentBlocks(last.parts));
  } else {
    blocks.push({
      type: "text",
      text: "Continue from the conversation history and latest tool results above.",
    });
  }

  const content =
    blocks.length === 1 && blocks[0].type === "text"
      ? (blocks[0].text as string)
      : blocks;

  return {
    type: "user",
    message: { role: "user", content: content as SDKUserMessage["message"]["content"] },
    parent_tool_use_id: null,
    session_id: sessionId,
  };
}

function toMcpToolResult(
  part: Extract<Part, { type: "tool" }>,
  images: ToolImageReplay,
): McpToolCallResult {
  const rendered = renderToolResult(part.id, part.state, images);
  const content: McpToolCallResult["content"] = [];
  if (rendered.text.length > 0 || rendered.images.length === 0) {
    content.push({ type: "text", text: rendered.text });
  }
  for (const img of rendered.images) {
    try {
      const source = anthropicImageSource(img.mime, img.data);
      if (source.type === "base64") {
        content.push({
          type: "image",
          mimeType: source.media_type as string,
          data: source.data as string,
        });
      } else if (source.type === "url") {
        content.push({ type: "text", text: `[image url: ${String(source.url)}]` });
      }
    } catch {
      // ignore invalid image
    }
  }
  return { content, isError: rendered.isError };
}

function checkPrefixMatch(prefixIds: readonly string[], messages: readonly Message[]): boolean {
  if (messages.length < prefixIds.length) return false;
  for (let i = 0; i < prefixIds.length; i++) {
    if (messages[i].id !== prefixIds[i]) return false;
  }
  return true;
}

function nextWithAbort<T>(
  iterator: AsyncIterator<T, void>,
  signal: AbortSignal,
): Promise<IteratorResult<T, void>> {
  if (signal.aborted) {
    return Promise.reject(new ProviderError("stream_interrupted", "stream cancelled"));
  }
  return new Promise<IteratorResult<T, void>>((resolve, reject) => {
    const onAbort = () => {
      reject(new ProviderError("stream_interrupted", "stream cancelled"));
    };
    signal.addEventListener("abort", onAbort, { once: true });
    iterator.next().then(
      (res) => {
        signal.removeEventListener("abort", onAbort);
        resolve(res);
      },
      (err) => {
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
  });
}

function classifySdkErrorMessage(message: string): ProviderError {
  const lower = message.toLowerCase();
  if (
    lower.includes("not logged in") ||
    lower.includes("authentication") ||
    lower.includes("unauthorized") ||
    lower.includes("login") ||
    lower.includes("invalid api key")
  ) {
    return new ProviderError("http_status", message, { status: 401 });
  }
  if (lower.includes("rate limit") || lower.includes("too many requests") || lower.includes("429")) {
    return new ProviderError("http_status", message, { status: 429 });
  }
  if (lower.includes("overloaded") || lower.includes("529")) {
    return new ProviderError("http_status", message, { status: 529 });
  }
  return new ProviderError("http", message);
}

function resolveUpstreamCallId(
  expected: ExpectedToolCall,
  part: Extract<Part, { type: "tool" }>,
): string | undefined {
  if (expected.upstreamCallId && expected.upstreamCallId.length > 0) {
    return expected.upstreamCallId;
  }
  if (
    isRecord(part.provider_data) &&
    typeof part.provider_data.call_id === "string" &&
    part.provider_data.call_id.length > 0
  ) {
    return part.provider_data.call_id;
  }
  return undefined;
}

/**
 * Manages active `@anthropic-ai/claude-agent-sdk` `Query` sessions with
 * two-tier continuity (deferred MCP tool-call bridge + cold-resume fallback),
 * cancellation cleanup, idle TTL eviction, and subscription catalog discovery.
 */
export class SdkSessionManager {
  private readonly sessions = new Map<string, ActiveSdkSession>();
  private readonly sessionLocks = new Map<string, Promise<void>>();
  private readonly discoveredModelEfforts = new Map<string, readonly string[]>();
  /** Model behind each discovered alias, such as `haiku`. */
  private readonly resolvedModels = new Map<string, string>();
  private readonly queryFn: SdkQueryFn;
  private readonly executableDeps?: ExecutableResolverDeps;
  private readonly idleTtlMs: number;

  constructor(deps?: SdkTransportDeps) {
    this.queryFn = deps?.queryFn ?? realSdkQuery;
    this.executableDeps = deps?.executableDeps;
    this.idleTtlMs = deps?.idleTtlMs ?? DEFAULT_IDLE_TTL_MS;
  }

  get activeSessionCount(): number {
    return this.sessions.size;
  }

  closeSession(sessionId: string): void {
    const existing = this.sessions.get(sessionId);
    if (!existing) return;
    this.closeEntry(sessionId, existing);
  }

  /**
   * Close a specific session entry by identity so stale stream cleanup or
   * error handlers can never evict or close a newer `Query` occupying the slot.
   */
  private closeEntry(sessionId: string, entry: ActiveSdkSession): void {
    if (this.sessions.get(sessionId) === entry) {
      this.sessions.delete(sessionId);
    }
    entry.close();
  }

  closeAll(): void {
    for (const [id, session] of [...this.sessions.entries()]) {
      this.closeEntry(id, session);
    }
  }

  /**
   * Serialize concurrent streams targeting the same session ID.
   * Waiting callers abort cleanly via `signal` without affecting the active stream.
   */
  private async acquireSessionLock(
    sessionId: string,
    signal: AbortSignal,
  ): Promise<() => void> {
    if (signal.aborted) {
      throw new ProviderError("stream_interrupted", "stream cancelled");
    }
    while (true) {
      const current = this.sessionLocks.get(sessionId);
      if (!current) {
        let release!: () => void;
        const mine = new Promise<void>((resolve) => {
          release = resolve;
        });
        this.sessionLocks.set(sessionId, mine);
        let released = false;
        return () => {
          if (released) return;
          released = true;
          if (this.sessionLocks.get(sessionId) === mine) {
            this.sessionLocks.delete(sessionId);
          }
          release();
        };
      }
      await new Promise<void>((resolve, reject) => {
        if (signal.aborted) {
          reject(new ProviderError("stream_interrupted", "stream cancelled"));
          return;
        }
        const onAbort = () => {
          reject(new ProviderError("stream_interrupted", "stream cancelled"));
        };
        signal.addEventListener("abort", onAbort, { once: true });
        current.then(() => {
          signal.removeEventListener("abort", onAbort);
          resolve();
        });
      });
    }
  }

  private scheduleIdleEviction(sessionId: string, entry: ActiveSdkSession): void {
    if (entry.idleTimer !== undefined) {
      clearTimeout(entry.idleTimer);
    }
    entry.idleTimer = setTimeout(() => {
      if (this.sessions.get(sessionId) === entry) {
        this.closeEntry(sessionId, entry);
      }
    }, this.idleTtlMs);
    entry.idleTimer.unref?.();
  }

  private clearIdleEviction(entry: ActiveSdkSession): void {
    if (entry.idleTimer !== undefined) {
      clearTimeout(entry.idleTimer);
      entry.idleTimer = undefined;
    }
  }

  private tryResumeActive(
    params: ProviderStreamStartParams,
    configHash: string,
  ): ActiveSdkSession | undefined {
    const entry = this.sessions.get(params.session);
    if (!entry || entry.configHash !== configHash) return undefined;

    if (entry.state === "awaiting_tool_results") {
      if (!checkPrefixMatch(entry.prefixMessageIds, params.messages)) {
        return undefined;
      }
      // The updated messages must end with the assistant message carrying the tool results.
      const lastMsg = params.messages[params.messages.length - 1];
      if (!lastMsg || lastMsg.role !== "assistant" || lastMsg.id !== entry.lastAssistantMessageId) {
        return undefined;
      }
      const toolPartsByCallId = new Map<string, Extract<Part, { type: "tool" }>>();
      for (const part of lastMsg.parts) {
        if (part.type === "tool") {
          toolPartsByCallId.set(part.call_id, part);
        }
      }
      const matched: Array<{
        expected: ExpectedToolCall;
        part: Extract<Part, { type: "tool" }>;
        upstreamId?: string;
      }> = [];
      const idlessNameCounts = new Map<string, number>();
      for (const expected of entry.expectedToolCalls) {
        const part = toolPartsByCallId.get(expected.callId);
        if (!part || (part.state.phase !== "completed" && part.state.phase !== "error")) {
          return undefined;
        }
        const upstreamId = resolveUpstreamCallId(expected, part);
        if (upstreamId === undefined) {
          const count = (idlessNameCounts.get(expected.name) ?? 0) + 1;
          if (count > 1) {
            return undefined;
          }
          idlessNameCounts.set(expected.name, count);
        }
        matched.push({ expected, part, upstreamId });
      }
      const images = new ToolImageReplay(params.messages, Boolean(params.images));
      for (const { expected, part, upstreamId } of matched) {
        entry.mailbox.deliverResult(expected.name, upstreamId, toMcpToolResult(part, images));
      }
      entry.expectedToolCalls = [];
      entry.state = "running";
      this.clearIdleEviction(entry);
      return entry;
    }

    if (entry.state === "idle_after_turn") {
      if (!checkPrefixMatch(entry.prefixMessageIds, params.messages)) {
        return undefined;
      }
      const newMessages = params.messages.slice(entry.prefixMessageIds.length);
      if (newMessages.length !== 1 || newMessages[0].role !== "user") {
        return undefined;
      }
      const blocks = userPartsToContentBlocks(newMessages[0].parts);
      const content =
        blocks.length === 1 && blocks[0].type === "text"
          ? (blocks[0].text as string)
          : blocks.length > 0
            ? blocks
            : "";
      entry.inputQueue.push({
        type: "user",
        message: { role: "user", content: content as SDKUserMessage["message"]["content"] },
        parent_tool_use_id: null,
        session_id: params.session,
      });
      entry.state = "running";
      this.clearIdleEviction(entry);
      return entry;
    }

    return undefined;
  }

  /** The model an alias stood for at discovery, whose ID tells how it thinks. */
  private resolvedModel(params: ProviderStreamStartParams): string {
    const key = `${params.provider_id}::${bareModelId(params.model).toLowerCase()}`;
    return this.resolvedModels.get(key) ?? params.model;
  }

  private openFreshSession(
    params: ProviderStreamStartParams,
    configHash: string,
    executable: string | undefined,
  ): ActiveSdkSession {
    const prev = this.sessions.get(params.session);
    if (prev) {
      this.closeEntry(params.session, prev);
    }

    if (!executable) {
      throw new ProviderError(
        "transport",
        "Claude Code CLI not found. Install Claude Code and run `claude auth login`, or set `claude_executable` in ~/.config/hya/bundles/hya/provider-anthropic.toml or CLAUDE_CODE_EXECUTABLE.",
      );
    }

    const inputQueue = new AsyncInputQueue();
    const mailbox = new ToolResultMailbox();
    const mcpServer = createHyaMcpServer(
      params.tools,
      (call) => mailbox.waitForResult(call),
      () => mailbox.close("MCP transport closed"),
    );

    const env = buildSdkChildEnv(params, {
      MCP_TOOL_TIMEOUT: String(MCP_TOOL_TIMEOUT_MS),
    });

    const thinkingOpts = buildSdkThinkingOptions(
      this.resolvedModel(params),
      params.reasoning_effort,
    );
    const options: SdkOptions = {
      pathToClaudeCodeExecutable: executable,
      model: wireModelId(params.model),
      tools: [],
      allowedTools: params.tools.length > 0 ? [`mcp__${MCP_SERVER_NAME}__*`] : [],
      settingSources: [],
      strictMcpConfig: true,
      persistSession: false,
      verbatimPrompts: true,
      includePartialMessages: true,
      ...(params.system != null
        ? {
            systemPrompt: {
              type: "custom" as const,
              prompt: params.system,
              snapshot: false as const,
            },
          }
        : {}),
      ...(params.tools.length > 0
        ? { mcpServers: { [MCP_SERVER_NAME]: mcpServer } }
        : {}),
      ...thinkingOpts,
      env,
    };

    const initialMsg = buildColdStartUserMessage(
      params.messages,
      params.session,
      Boolean(params.images),
    );
    inputQueue.push(initialMsg);

    const queryHandle = this.queryFn({ prompt: inputQueue, options });
    const iterator = queryHandle[Symbol.asyncIterator]();

    let closed = false;
    const entry: ActiveSdkSession = {
      configHash,
      query: queryHandle,
      iterator,
      inputQueue,
      mailbox,
      state: "running",
      prefixMessageIds: params.messages.map((m) => m.id),
      lastAssistantMessageId: params.message,
      expectedToolCalls: [],
      close: () => {
        if (closed) return;
        closed = true;
        if (entry.idleTimer !== undefined) {
          clearTimeout(entry.idleTimer);
          entry.idleTimer = undefined;
        }
        mailbox.close("SDK session closed");
        inputQueue.close();
        try {
          queryHandle.close();
        } catch {
          // ignore close errors
        }
      },
    };

    this.sessions.set(params.session, entry);
    return entry;
  }

  async stream(
    params: ProviderStreamStartParams,
    config: BundleConfig,
    emit: (events: ProviderEvent[]) => Promise<void> | void,
    signal: AbortSignal,
  ): Promise<void> {
    const normalizedEffort = assertSupportedAnthropicEffort(params.reasoning_effort);
    const bareModel = bareModelId(params.model);
    const resolvedModel = this.resolvedModel(params);
    if (normalizedEffort) assertAnthropicModelEffort(resolvedModel, normalizedEffort);
    // Published levels limit the `effort` that is sent. Older models get a token budget instead.
    const level =
      normalizedEffort && usesAnthropicAdaptiveThinking(resolvedModel)
        ? anthropicEffort(normalizedEffort)
        : undefined;
    if (level !== undefined) {
      // The SDK has no `minimal`. The host then steps down to `low` and says so.
      const discovered =
        this.discoveredModelEfforts.get(`${params.provider_id}::${bareModel.toLowerCase()}`) ??
        (level === "minimal" ? [] : undefined);
      if (discovered !== undefined && !discovered.includes(level)) {
        const suffix = discovered.length > 0 ? ` (supported: ${discovered.join(", ")})` : "";
        throw new ProviderError(
          "incompatible",
          `Anthropic model \`${bareModel}\` does not support \`${normalizedEffort}\` reasoning effort${suffix}`,
        );
      }
    }
    const releaseLock = await this.acquireSessionLock(params.session, signal);
    try {
      if (signal.aborted) {
        throw new ProviderError("stream_interrupted", "stream cancelled");
      }
      const executable = resolveClaudeExecutable(config, this.executableDeps);
      const configHash = hashSessionConfig(params, executable);
      let entry = this.tryResumeActive(params, configHash);
      if (!entry) {
        entry = this.openFreshSession(params, configHash, executable);
      }

      const ownedEntry = entry;
      const decoder = new AnthropicStreamDecoder({
        session: params.session,
        message: params.message,
        reasoningEffort: canonicalReasoningReason(params.reasoning_effort),
        stripMcpPrefix: true,
      });

      const roundToolCalls: ExpectedToolCall[] = [];
      const onAbort = () => {
        this.closeEntry(params.session, ownedEntry);
      };
      signal.addEventListener("abort", onAbort, { once: true });

      try {
        if (signal.aborted) {
          this.closeEntry(params.session, ownedEntry);
          throw new ProviderError("stream_interrupted", "stream cancelled");
        }
        while (true) {
          const step = await nextWithAbort(ownedEntry.iterator, signal);
          if (step.done) {
            this.closeEntry(params.session, ownedEntry);
            if (!decoder.isFinished) {
              // The CLI exited without `message_stop` and without a `result`
              // (e.g. its stream idle / first-byte timeout fired): fail the turn
              // instead of recording a silent `stop`.
              throw new ProviderError(
                "stream_interrupted",
                "Claude Agent SDK stream ended before the model finished the turn (no message_stop or result)",
              );
            }
            return;
          }

          const msg = step.value;
          if (msg.type === "stream_event") {
            const events = decoder.pushObject(msg.event);
            for (const ev of events) {
              if (ev.type === "tool_call_requested") {
                const upstreamCallId =
                  isRecord(ev.provider_data) && typeof ev.provider_data.call_id === "string"
                    ? ev.provider_data.call_id
                    : undefined;
                roundToolCalls.push({
                  callId: ev.call,
                  upstreamCallId,
                  name: ev.name,
                });
              }
            }
            if (events.length > 0) {
              await emit(events);
            }
            if (decoder.isFinished) {
              if (decoder.lastStopReason === "tool_use" || roundToolCalls.length > 0) {
                ownedEntry.state = "awaiting_tool_results";
                ownedEntry.expectedToolCalls = roundToolCalls;
                ownedEntry.lastAssistantMessageId = params.message;
                ownedEntry.prefixMessageIds = params.messages.map((m) => m.id);
                this.scheduleIdleEviction(params.session, ownedEntry);
                return;
              }
              // Normal end_turn / max_tokens: drain trailing SDK `assistant` + `result`
              // messages for this turn so the next turn starts cleanly.
              await this.drainTurnResult(ownedEntry, signal);
              ownedEntry.state = "idle_after_turn";
              ownedEntry.lastAssistantMessageId = params.message;
              ownedEntry.prefixMessageIds = [...params.messages.map((m) => m.id), params.message];
              this.scheduleIdleEviction(params.session, ownedEntry);
              return;
            }
          } else if (msg.type === "auth_status" && msg.error) {
            this.closeEntry(params.session, ownedEntry);
            throw new ProviderError(
              "http_status",
              `Claude subscription authentication required: ${msg.error}`,
              { status: 401 },
            );
          } else if (msg.type === "result") {
            if (msg.is_error || msg.subtype !== "success") {
              const errors =
                "errors" in msg && Array.isArray(msg.errors) && msg.errors.length > 0
                  ? msg.errors.join("; ")
                  : `Claude Agent SDK error: ${msg.subtype}`;
              this.closeEntry(params.session, ownedEntry);
              throw classifySdkErrorMessage(errors);
            }
            if (!decoder.isFinished) {
              // The turn's stop reason arrives on the result message; a streamed
              // `message_delta` stop reason takes precedence.
              const stopReason =
                decoder.lastStopReason ??
                (typeof msg.stop_reason === "string" ? msg.stop_reason : undefined);
              // Fallback when SDK emits a final result without partial stream events.
              if (!decoder.hasContent && typeof msg.result === "string" && msg.result.length > 0) {
                const fallbackEvents = [
                  ...decoder.pushObject({
                    type: "content_block_start",
                    index: 0,
                    content_block: { type: "text" },
                  }),
                  ...decoder.pushObject({
                    type: "content_block_delta",
                    index: 0,
                    delta: { type: "text_delta", text: msg.result },
                  }),
                  ...decoder.pushObject({ type: "content_block_stop", index: 0 }),
                  ...decoder.pushObject({
                    type: "message_delta",
                    delta: { stop_reason: stopReason ?? "end_turn" },
                  }),
                  ...decoder.pushObject({ type: "message_stop" }),
                ];
                if (fallbackEvents.length > 0) await emit(fallbackEvents);
              } else if (stopReason === undefined) {
                // Neither the stream nor the result carries a stop reason: the
                // model never finished the turn (e.g. a CLI stream timeout).
                this.closeEntry(params.session, ownedEntry);
                throw new ProviderError(
                  "stream_interrupted",
                  "Claude Agent SDK returned a successful result without a stop_reason",
                );
              } else {
                if (decoder.lastStopReason === undefined) {
                  decoder.pushObject({ type: "message_delta", delta: { stop_reason: stopReason } });
                }
                const tail = decoder.finish();
                if (tail.length > 0) await emit(tail);
              }
            }
            ownedEntry.state = "idle_after_turn";
            ownedEntry.lastAssistantMessageId = params.message;
            ownedEntry.prefixMessageIds = [...params.messages.map((m) => m.id), params.message];
            this.scheduleIdleEviction(params.session, ownedEntry);
            return;
          }
        }
      } catch (err) {
        this.closeEntry(params.session, ownedEntry);
        throw err;
      } finally {
        signal.removeEventListener("abort", onAbort);
      }
    } finally {
      releaseLock();
    }
  }

  private async drainTurnResult(entry: ActiveSdkSession, signal: AbortSignal): Promise<void> {
    while (true) {
      const step = await nextWithAbort(entry.iterator, signal);
      if (step.done) return;
      const msg = step.value;
      if (msg.type === "result") {
        if (msg.is_error || msg.subtype !== "success") {
          const errors =
            "errors" in msg && Array.isArray(msg.errors) && msg.errors.length > 0
              ? msg.errors.join("; ")
              : `Claude Agent SDK error: ${msg.subtype}`;
          throw classifySdkErrorMessage(errors);
        }
        return;
      }
      if (msg.type === "auth_status" && msg.error) {
        throw new ProviderError(
          "http_status",
          `Claude subscription authentication required: ${msg.error}`,
          { status: 401 },
        );
      }
    }
  }

  /**
   * Discover models and subscription auth state via `Query.supportedModels()` + `Query.accountInfo()`.
   */
  async discoverModels(
    params: ProviderModelsParams,
    config: BundleConfig,
    signal?: AbortSignal,
  ): Promise<ProviderModelsResult> {
    const hasCredential = Boolean(params.credential?.token);
    const nonAuthErrorAuth: ProviderModelsResult["auth"] = hasCredential
      ? "credentialed"
      : "unauthenticated";

    if (signal?.aborted) {
      return {
        auth: nonAuthErrorAuth,
        models: [],
        error: { kind: "timeout", message: "Model discovery aborted" },
      };
    }

    const executable = resolveClaudeExecutable(config, this.executableDeps);
    if (!executable) {
      return {
        auth: nonAuthErrorAuth,
        models: [],
        error: {
          kind: "transport",
          message:
            "Claude Code CLI not found. Install Claude Code and run `claude auth login`, or configure `claude_executable` / `CLAUDE_CODE_EXECUTABLE`.",
        },
      };
    }

    let env: Record<string, string | undefined>;
    try {
      env = buildSdkChildEnv(params);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      const isUrlErr = msg.toLowerCase().includes("invalid provider url");
      return {
        auth: nonAuthErrorAuth,
        models: [],
        error: { kind: isUrlErr ? "invalid_url" : "transport", message: msg },
      };
    }

    const inputQueue = new AsyncInputQueue();
    let queryHandle: Query | undefined;
    let onAbort: (() => void) | undefined;
    try {
      queryHandle = this.queryFn({
        prompt: inputQueue,
        options: {
          pathToClaudeCodeExecutable: executable,
          tools: [],
          settingSources: [],
          strictMcpConfig: true,
          persistSession: false,
          env,
        },
      });
      const handle = queryHandle;
      const work = Promise.all([
        handle.supportedModels(),
        handle.accountInfo().catch(() => undefined as AccountInfo | undefined),
      ]);
      const [rawModels, account] = signal
        ? await Promise.race([
            work,
            new Promise<never>((_, reject) => {
              onAbort = () => {
                try {
                  handle.close();
                } catch {
                  // ignore
                }
                reject(
                  signal.reason instanceof Error
                    ? signal.reason
                    : new Error("Model discovery aborted"),
                );
              };
              if (signal.aborted) {
                onAbort();
                return;
              }
              signal.addEventListener("abort", onAbort, { once: true });
            }),
          ])
        : await work;

      const signedIn = isAccountSignedIn(account) || hasCredential;
      const models = mapSdkModels(rawModels);
      this.recordDiscoveredModels(params.provider_id, rawModels);
      return {
        auth: signedIn ? "credentialed" : "auth_required",
        models,
        error: null,
      };
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (signal?.aborted) {
        return {
          auth: nonAuthErrorAuth,
          models: [],
          error: { kind: "timeout", message: msg },
        };
      }
      const lower = msg.toLowerCase();
      if (
        lower.includes("not logged in") ||
        lower.includes("authentication") ||
        lower.includes("unauthorized") ||
        lower.includes("login") ||
        lower.includes("invalid api key")
      ) {
        return {
          auth: hasCredential ? "auth_rejected" : "auth_required",
          models: [],
          error: null,
        };
      }
      return {
        auth: nonAuthErrorAuth,
        models: [],
        error: { kind: "transport", message: msg },
      };
    } finally {
      if (onAbort) {
        signal?.removeEventListener("abort", onAbort);
      }
      inputQueue.close();
      try {
        queryHandle?.close();
      } catch {
        // ignore
      }
    }
  }

  private recordDiscoveredModels(providerId: string, items: readonly ModelInfo[]): void {
    for (const item of items) {
      const alias = item.value?.trim().toLowerCase();
      const resolved = item.resolvedModel?.trim();
      if (alias && resolved) this.resolvedModels.set(`${providerId}::${alias}`, resolved);
      let allowed: readonly string[] | undefined;
      if (item.supportedEffortLevels && item.supportedEffortLevels.length > 0) {
        allowed = [...item.supportedEffortLevels];
      } else if (item.supportsEffort === false && item.supportsAdaptiveThinking === false) {
        allowed = [];
      }
      if (allowed === undefined) continue;
      for (const candidate of [item.resolvedModel, item.value]) {
        const trimmed = candidate?.trim().toLowerCase();
        if (trimmed) {
          this.discoveredModelEfforts.set(`${providerId}::${trimmed}`, allowed);
        }
      }
    }
  }
}

function isAccountSignedIn(account: AccountInfo | undefined): boolean {
  if (!account) return false;
  return Boolean(
    account.email ||
      account.subscriptionType ||
      account.organization ||
      account.tokenSource ||
      account.apiKeySource,
  );
}

function mapSdkModels(items: readonly ModelInfo[]): DiscoveredModelWire[] {
  const out: DiscoveredModelWire[] = [];
  const seen = new Set<string>();
  for (const item of items) {
    const id = (item.resolvedModel || item.value || "").trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const model: DiscoveredModelWire = {
      id,
      tools: true,
      image_input: true,
    };
    if (item.displayName && item.displayName.trim().length > 0) {
      model.display_name = item.displayName.trim();
    }
    if (item.supportedEffortLevels && item.supportedEffortLevels.length > 0) {
      model.reasoning_variants = [...item.supportedEffortLevels];
      if (item.supportedEffortLevels.includes("medium")) {
        model.reasoning_default = "medium";
      }
    }
    out.push(model);
  }
  return out;
}
