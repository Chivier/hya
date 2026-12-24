import { isOAuthCredential } from "./config";
import { AnthropicStreamDecoder } from "./decoder";
import {
  anthropicImageSource,
  assistantClusters,
  bareModelId,
  currentTurnStart,
  isSignedReasoning,
  renderToolResult,
  sameModelId,
  ToolImageReplay,
  toolInput,
  wireModelId,
  wireToolCallId,
} from "./media";
import {
  type DiscoveredModelWire,
  type Part,
  ProviderError,
  type ProviderEvent,
  type ProviderModelsParams,
  type ProviderModelsResult,
  type ProviderStreamStartParams,
  type ReasoningEffort,
} from "./types";

export const ANTHROPIC_VERSION = "2023-06-01";
export const THINKING_BINDING_BETA = "thinking-binding-controls-2026-08-01";
const MIN_THINKING_BUDGET = 1024;
const DEFAULT_MAX_TOKENS = 4096;
const ADAPTIVE_DEFAULT_MAX_TOKENS = 16_384;
const MAX_PROMPT_CACHE_BREAKPOINTS = 4;
const MAX_CATALOG_PAGES = 20;
const MAX_RETRY_AFTER_MS = 30_000;
const MAX_ERROR_BODY_BYTES = 8 * 1024;
const MAX_SSE_EVENT_BYTES = 4 * 1024 * 1024;
export const MAX_CATALOG_PAGE_BYTES = 4 * 1024 * 1024;

export function assertSupportedAnthropicEffort(
  effort: string | null | undefined,
): Exclude<ReasoningEffort, "none" | "ultra" | "persistent"> | undefined {
  if (effort == null || effort === "") return undefined;
  const normalized = effort.trim().toLowerCase();
  if (
    normalized === "ultra" ||
    normalized === "persistent" ||
    normalized === "persist" ||
    normalized === "presist"
  ) {
    const canonical = normalized === "ultra" ? "ultra" : "persistent";
    throw new ProviderError(
      "incompatible",
      `Anthropic does not support \`${canonical}\` reasoning effort`,
    );
  }
  switch (normalized) {
    case "off":
    case "none":
      return "off";
    case "minimal":
    case "low":
    case "medium":
    case "high":
    case "xhigh":
    case "max":
      return normalized;
    case "med":
      return "medium";
    default:
      throw new ProviderError(
        "incompatible",
        `Anthropic does not support \`${effort}\` reasoning effort`,
      );
  }
}

export function canonicalReasoningReason(
  effort: string | null | undefined,
): Exclude<ReasoningEffort, "off" | "ultra" | "persistent"> | undefined {
  const normalized = assertSupportedAnthropicEffort(effort);
  if (normalized === undefined) return undefined;
  return normalized === "off" ? "none" : normalized;
}

export function anthropicBudget(effort: ReasoningEffort): number | undefined {
  switch (assertSupportedAnthropicEffort(effort)) {
    case undefined:
    case "off":
    case "minimal":
      return undefined;
    case "low":
      return 1024;
    case "medium":
      return 4096;
    case "high":
      return 16000;
    case "xhigh":
      return 24000;
    case "max":
      return 31999;
  }
}

export function anthropicEffort(
  effort: ReasoningEffort,
): "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | undefined {
  switch (assertSupportedAnthropicEffort(effort)) {
    case undefined:
    case "off":
      return undefined;
    case "minimal":
      return "minimal";
    case "low":
      return "low";
    case "medium":
      return "medium";
    case "high":
      return "high";
    case "xhigh":
      return "xhigh";
    case "max":
      return "max";
  }
}

const CLAUDE_FAMILIES = ["opus", "sonnet", "haiku", "fable", "mythos"];

export function parseClaudeVersion(modelId: string): [number, number] | undefined {
  const bare = bareModelId(modelId).toLowerCase();
  const tokens = bare.split(/[-._@:]/).filter((s) => s.length > 0);
  const idx = tokens.indexOf("claude");
  if (idx === -1) return undefined;
  let cursor = idx + 1;
  while (CLAUDE_FAMILIES.includes(tokens[cursor])) {
    cursor++;
  }
  const majorStr = tokens[cursor];
  if (!majorStr || !/^\d+$/.test(majorStr)) return undefined;
  const major = Number.parseInt(majorStr, 10);
  if (major < 1 || major > 99) return undefined;
  const minorStr = tokens[cursor + 1];
  let minor = 0;
  if (minorStr && /^\d+$/.test(minorStr)) {
    const parsedMinor = Number.parseInt(minorStr, 10);
    if (parsedMinor >= 0 && parsedMinor <= 99) {
      minor = parsedMinor;
    }
  }
  return [major, minor];
}

function supportsAnthropicThinking(modelId: string): boolean {
  if (bareModelId(modelId).toLowerCase().startsWith("claude-instant")) return false;
  const version = parseClaudeVersion(modelId);
  if (!version) return true;
  return version[0] > 3 || (version[0] === 3 && version[1] >= 7);
}

/** Refuse an effort that needs a thinking parameter on a model without thinking. */
export function assertAnthropicModelEffort(modelId: string, effort: ReasoningEffort): void {
  // `off` and `minimal` have no budget: they send these models no thinking parameter.
  if (supportsAnthropicThinking(modelId) || anthropicBudget(effort) === undefined) return;
  throw new ProviderError(
    "incompatible",
    `Anthropic model \`${bareModelId(modelId)}\` does not support \`${effort}\` reasoning effort`,
  );
}

/**
 * Whether `thinking: {type: "disabled"}` is valid for the model, or `undefined` when its ID does
 * not say. Models that do not accept it return a 400, so the field is left out and the model keeps
 * its default thinking.
 * https://platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration
 */
export function acceptsAnthropicDisabledThinking(modelId: string): boolean | undefined {
  if (/fable|mythos/.test(bareModelId(modelId).toLowerCase())) return false;
  const version = parseClaudeVersion(modelId);
  if (!version) return undefined;
  const [major, minor] = version;
  if (major < 5) return true;
  if (major > 5) return false;
  const family = /opus|sonnet|haiku/.exec(bareModelId(modelId).toLowerCase())?.[0];
  return minor === 0 ? family === "opus" || family === "sonnet" : minor === 5 && family === "haiku";
}

/** Claude 4.7 and later return a 400 for any `temperature` other than the default, 1. */
function acceptsAnthropicTemperature(modelId: string): boolean {
  const version = parseClaudeVersion(modelId);
  return !version || version[0] < 4 || (version[0] === 4 && version[1] < 7);
}

export function usesAnthropicAdaptiveThinking(modelId: string): boolean {
  const version = parseClaudeVersion(modelId);
  if (!version) return false;
  return version[0] > 4 || (version[0] === 4 && version[1] >= 6);
}

/** Claude 5 and later think adaptively when a request has no `thinking` field. */
function thinksByDefault(modelId: string): boolean {
  return (parseClaudeVersion(modelId)?.[0] ?? 0) >= 5;
}

/**
 * Exact port of `resolve_max_tokens` from Rust `provider-anthropic/native/src/protocol.rs`.
 */
export function resolveMaxTokens(
  requested: number | null | undefined,
  outputLimit: number | null | undefined,
  budget: number | undefined,
): [number, number | undefined] {
  const limit = outputLimit != null && outputLimit > 0 ? outputLimit : undefined;
  let maxTokens = requested ?? limit ?? DEFAULT_MAX_TOKENS;
  if (budget === undefined) {
    return [limit !== undefined ? Math.min(maxTokens, limit) : maxTokens, undefined];
  }
  let resolvedBudget = budget;
  if (maxTokens <= resolvedBudget) {
    maxTokens = resolvedBudget + DEFAULT_MAX_TOKENS;
  }
  if (limit !== undefined) {
    maxTokens = Math.min(maxTokens, limit);
    if (resolvedBudget >= maxTokens) {
      resolvedBudget = Math.max(Math.max(0, maxTokens - DEFAULT_MAX_TOKENS), Math.floor(maxTokens / 2));
    }
  }
  const finalBudget = resolvedBudget >= MIN_THINKING_BUDGET ? resolvedBudget : undefined;
  return [maxTokens, finalBudget];
}

function contentBlocks(content: unknown): Record<string, unknown>[] {
  if (Array.isArray(content)) {
    return content as Record<string, unknown>[];
  }
  if (typeof content === "string") {
    return content.length === 0 ? [] : [{ type: "text", text: content }];
  }
  if (content === null || content === undefined) {
    return [];
  }
  return [content as Record<string, unknown>];
}

function pushCoalesced(
  out: Array<{ role: string; content: unknown }>,
  role: string,
  content: unknown,
): void {
  const last = out[out.length - 1];
  if (last && last.role === role) {
    const blocks = [...contentBlocks(last.content), ...contentBlocks(content)];
    last.content = blocks;
    return;
  }
  out.push({ role, content });
}

function userContent(parts: readonly Part[]): unknown {
  let text = "";
  const blocks: Record<string, unknown>[] = [];
  let hasMedia = false;
  for (const part of parts) {
    if (part.type === "text") {
      text += part.text;
      if (part.text.length > 0) {
        blocks.push({ type: "text", text: part.text });
      }
    } else if (part.type === "media") {
      hasMedia = true;
      blocks.push({
        type: "image",
        source: anthropicImageSource(part.media_type, part.data),
      });
    }
  }
  return hasMedia ? blocks : text;
}

function toolResultContent(result: {
  text: string;
  images: Array<{ mime: string; data: string }>;
}): unknown {
  if (result.images.length === 0) {
    return result.text;
  }
  const blocks: Record<string, unknown>[] = [];
  if (result.text.length > 0) {
    blocks.push({ type: "text", text: result.text });
  }
  for (const img of result.images) {
    blocks.push({
      type: "image",
      source: anthropicImageSource(img.mime, img.data),
    });
  }
  return blocks;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function emitAssistant(
  out: Array<{ role: string; content: unknown }>,
  parts: readonly Part[],
  isFinalMessage: boolean,
  sameModel: boolean,
  replayThinking: boolean,
  images: ToolImageReplay,
): boolean {
  type ToolPart = Extract<Part, { type: "tool" }>;
  const clusters: Array<{
    reasoning: Record<string, unknown>[];
    text: string;
    tools: ToolPart[];
  }> = [];

  for (const clusterParts of assistantClusters(parts)) {
    const reasoning: Record<string, unknown>[] = [];
    let text = "";
    const tools: ToolPart[] = [];
    for (const part of clusterParts) {
      if (part.type === "reasoning") {
        if (
          replayThinking &&
          isSignedReasoning(part) &&
          isRecord(part.provider_data)
        ) {
          const ty = part.provider_data.type;
          const sig = part.provider_data.signature;
          const data = part.provider_data.data;
          if (ty === "thinking" && typeof sig === "string") {
            reasoning.push({
              type: "thinking",
              thinking: part.text,
              signature: sig,
            });
          } else if (ty === "redacted_thinking" && typeof data === "string") {
            reasoning.push({
              type: "redacted_thinking",
              data,
            });
          }
        }
      } else if (part.type === "text") {
        text += part.text;
      } else if (part.type === "tool") {
        tools.push(part);
      } else if (part.type === "media") {
        throw new ProviderError(
          "incompatible",
          `Anthropic messages does not support assistant media type ${part.media_type}`,
        );
      }
    }
    clusters.push({ reasoning, text, tools });
  }

  // Legacy final text after tools would be an Anthropic assistant prefill;
  // retain it before that step's tool_use blocks instead.
  if (isFinalMessage && clusters.length > 1) {
    const lastIdx = clusters.length - 1;
    const last = clusters[lastIdx];
    const prev = clusters[lastIdx - 1];
    if (last.tools.length === 0 && last.text.length > 0 && prev.tools.length > 0) {
      clusters.pop();
      prev.text += last.text;
    }
  }

  let replayedThinking = false;
  for (const cluster of clusters) {
    if (cluster.reasoning.length > 0) {
      replayedThinking = true;
    }
    if (cluster.tools.length === 0) {
      const content: Record<string, unknown>[] = [...cluster.reasoning];
      if (cluster.text.length > 0) {
        content.push({ type: "text", text: cluster.text });
      }
      if (content.length > 0) {
        pushCoalesced(out, "assistant", content);
      }
    } else {
      const content: Record<string, unknown>[] = [...cluster.reasoning];
      if (cluster.text.length > 0) {
        content.push({ type: "text", text: cluster.text });
      }
      for (const p of cluster.tools) {
        const input = toolInput(p.state);
        const wireId = wireToolCallId(p.call_id, p.provider_data, sameModel);
        content.push({
          type: "tool_use",
          id: wireId,
          name: p.name,
          input: input === null || input === undefined ? {} : input,
        });
      }
      pushCoalesced(out, "assistant", content);

      const results: Record<string, unknown>[] = [];
      for (const p of cluster.tools) {
        const wireId = wireToolCallId(p.call_id, p.provider_data, sameModel);
        const rendered = renderToolResult(p.id, p.state, images);
        results.push({
          type: "tool_result",
          tool_use_id: wireId,
          content: toolResultContent(rendered),
          is_error: rendered.isError,
        });
      }
      pushCoalesced(out, "user", results);
    }
  }
  return replayedThinking;
}

export function addPromptCacheBreakpoints(body: Record<string, unknown>): void {
  let remaining = MAX_PROMPT_CACHE_BREAKPOINTS;

  if (body.system !== undefined) {
    const blocks =
      typeof body.system === "string"
        ? [{ type: "text", text: body.system } as Record<string, unknown>]
        : Array.isArray(body.system)
          ? (body.system as Record<string, unknown>[])
          : [body.system as Record<string, unknown>];
    if (blocks.length > 0) {
      blocks[blocks.length - 1].cache_control = { type: "ephemeral" };
      remaining -= 1;
    }
    body.system = blocks;
  }

  if (remaining > 0 && Array.isArray(body.tools) && body.tools.length > 0) {
    const tools = body.tools as Record<string, unknown>[];
    tools[tools.length - 1].cache_control = { type: "ephemeral" };
    remaining -= 1;
  }

  if (remaining > 0 && Array.isArray(body.messages) && body.messages.length > 0) {
    const messages = body.messages as Array<{ role: string; content: unknown }>;
    const lastMsg = messages[messages.length - 1];
    const blocks = contentBlocks(lastMsg.content);
    if (blocks.length > 0) {
      blocks[blocks.length - 1].cache_control = { type: "ephemeral" };
    }
    lastMsg.content = blocks;
  }
}

export function mergeAnthropicBeta(headers: Record<string, string>, token: string): void {
  const existingKey = Object.keys(headers).find((k) => k.toLowerCase() === "anthropic-beta");
  if (existingKey !== undefined) {
    const current = headers[existingKey] ?? "";
    const items = current.split(",").map((s) => s.trim());
    if (items.includes(token)) return;
    const trimmed = current.trim().replace(/,+$/, "").trim();
    headers[existingKey] = trimmed.length === 0 ? token : `${trimmed}, ${token}`;
  } else {
    headers["anthropic-beta"] = token;
  }
}

export interface EncodedAnthropicRequest {
  url: string;
  headers: Record<string, string>;
  body: Record<string, unknown>;
}

/**
 * Encode a Hya `provider/stream_start` request into an Anthropic Messages HTTP request.
 */
export function encodeAnthropicRequest(params: ProviderStreamStartParams): EncodedAnthropicRequest {
  if (isOAuthCredential(params.credential)) {
    throw new ProviderError("incompatible", "Claude OAuth credentials require the SDK transport");
  }
  const normalizedEffort = assertSupportedAnthropicEffort(params.reasoning_effort);
  if (normalizedEffort) assertAnthropicModelEffort(params.model, normalizedEffort);
  const thinkingOff =
    normalizedEffort === "off" && acceptsAnthropicDisabledThinking(params.model) === true;
  const adaptive = usesAnthropicAdaptiveThinking(params.model);
  const effort = adaptive && normalizedEffort ? anthropicEffort(normalizedEffort) : undefined;
  // Newer Claude models return a 400 when content before a signed block changed, and Hya changes
  // it, for example when a tool image becomes a note. `drop_block` prevents that, but only a
  // request that thinks can carry it. Any other request to Claude replays just the current turn.
  // https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks
  const canDropBlocks =
    adaptive && !thinkingOff && (effort !== undefined || thinksByDefault(params.model));
  const replayAfter =
    canDropBlocks || !/claude|opus|sonnet|haiku|fable|mythos/i.test(bareModelId(params.model))
      ? -1
      : (currentTurnStart(params.messages) ?? params.messages.length);
  const images = new ToolImageReplay(params.messages, Boolean(params.images));

  const encodedMessages: Array<{ role: string; content: unknown }> = [];
  let replayedThinking = false;
  for (let i = 0; i < params.messages.length; i++) {
    const msg = params.messages[i];
    const isLast = i === params.messages.length - 1;
    if (msg.role === "user") {
      pushCoalesced(encodedMessages, "user", userContent(msg.parts));
    } else if (msg.role === "assistant") {
      const sameModel = sameModelId(msg.model, params.model) && !thinkingOff;
      const replayed = emitAssistant(
        encodedMessages,
        msg.parts,
        isLast,
        sameModel,
        sameModel && i > replayAfter,
        images,
      );
      if (replayed) replayedThinking = true;
    } else if (msg.role === "system") {
      if (msg.content.length > 0) {
        pushCoalesced(encodedMessages, "user", msg.content);
      }
    }
  }

  const body: Record<string, unknown> = {
    model: wireModelId(params.model),
    messages: encodedMessages,
    stream: true,
  };

  let maxTokens: number;
  const blockBinding = { prefix_mismatch_behavior: "drop_block" };
  if (adaptive) {
    if (effort !== undefined) {
      const thinking: Record<string, unknown> = {
        type: "adaptive",
        display: "summarized",
      };
      if (replayedThinking) {
        thinking.block_binding = blockBinding;
      }
      body.thinking = thinking;
      body.output_config = { effort };
      const fallbackOrRequested =
        params.max_output_tokens ??
        (params.output_limit != null && params.output_limit > 0
          ? params.output_limit
          : ADAPTIVE_DEFAULT_MAX_TOKENS);
      maxTokens = resolveMaxTokens(fallbackOrRequested, params.output_limit, undefined)[0];
    } else {
      if (thinkingOff) {
        body.thinking = { type: "disabled" };
      } else if (canDropBlocks && replayedThinking) {
        // The same as leaving `thinking` out on these models, plus the binding control.
        body.thinking = { type: "adaptive", block_binding: blockBinding };
      }
      maxTokens = resolveMaxTokens(params.max_output_tokens, params.output_limit, undefined)[0];
    }
  } else {
    const budget = normalizedEffort ? anthropicBudget(normalizedEffort) : undefined;
    const [resolvedMax, resolvedBudget] = resolveMaxTokens(
      params.max_output_tokens,
      params.output_limit,
      budget,
    );
    if (resolvedBudget !== undefined) {
      body.thinking = { type: "enabled", budget_tokens: resolvedBudget };
    }
    maxTokens = resolvedMax;
  }

  body.max_tokens = maxTokens;

  const activeThinking = isRecord(body.thinking) && body.thinking.type !== "disabled";
  if (
    params.temperature != null &&
    !activeThinking &&
    acceptsAnthropicTemperature(params.model)
  ) {
    body.temperature = params.temperature;
  }
  if (params.system != null) {
    body.system = params.system;
  }
  if (params.tools.length > 0) {
    body.tools = params.tools.map((t) => ({
      name: t.name,
      description: t.description,
      input_schema: t.input_schema,
    }));
  }

  const headers: Record<string, string> = {};
  if (params.headers) {
    for (const [k, v] of Object.entries(params.headers)) {
      headers[k] = v;
    }
  }
  if (params.credential?.token) {
    setHeaderCaseInsensitive(headers, "x-api-key", params.credential.token);
  }
  setHeaderCaseInsensitive(headers, "anthropic-version", ANTHROPIC_VERSION);
  setHeaderCaseInsensitive(headers, "content-type", "application/json");
  setHeaderCaseInsensitive(headers, "accept", "text/event-stream");

  const promptCache = params.prompt_cache ?? true;
  if (promptCache) {
    addPromptCacheBreakpoints(body);
  }
  if (isRecord(body.thinking) && body.thinking.block_binding !== undefined) {
    mergeAnthropicBeta(headers, THINKING_BINDING_BETA);
  }

  const base = (params.base_url || "https://api.anthropic.com/v1").replace(/\/+$/, "");
  return {
    url: `${base}/messages`,
    headers,
    body,
  };
}

function setHeaderCaseInsensitive(headers: Record<string, string>, name: string, value: string): void {
  const existing = Object.keys(headers).find((k) => k.toLowerCase() === name.toLowerCase());
  if (existing !== undefined) {
    delete headers[existing];
  }
  headers[name] = value;
}

function parseRetryAfterHeader(header: string | null): number | undefined {
  if (!header) return undefined;
  const trimmed = header.trim();
  if (!trimmed) return undefined;
  const seconds = Number(trimmed);
  if (Number.isFinite(seconds) && seconds >= 0) {
    return Math.min(Math.round(seconds * 1000), MAX_RETRY_AFTER_MS);
  }
  const dateMs = Date.parse(trimmed);
  if (!Number.isNaN(dateMs)) {
    const delta = Math.max(0, dateMs - Date.now());
    return Math.min(delta, MAX_RETRY_AFTER_MS);
  }
  return undefined;
}

function extractHttpErrorMessage(status: number, bodyText: string): string {
  const trimmed = bodyText.trim();
  if (trimmed) {
    try {
      const parsed = JSON.parse(trimmed);
      if (isRecord(parsed)) {
        if (isRecord(parsed.error) && typeof parsed.error.message === "string") {
          const ty = typeof parsed.error.type === "string" ? `${parsed.error.type}: ` : "";
          return `${ty}${parsed.error.message}`.slice(0, 500);
        }
        if (typeof parsed.message === "string") {
          return parsed.message.slice(0, 500);
        }
      }
    } catch {
      // fall back to raw body snippet
    }
    return trimmed.slice(0, 500);
  }
  return `HTTP ${status}`;
}

export type FetchLike = (input: string | URL | Request, init?: RequestInit) => Promise<Response>;

async function cancelResponseBody(response: Response): Promise<void> {
  try {
    await response.body?.cancel();
  } catch {
    // ignore
  }
}

function isRedirectResponse(response: Response): boolean {
  return response.type === "opaqueredirect" || (response.status >= 300 && response.status < 400);
}

async function readBoundedUtf8(
  response: Response,
  maxBytes: number,
  label: string,
  signal?: AbortSignal,
): Promise<string> {
  if (!response.body) return "";
  const reader = response.body.getReader();
  const utf8 = new TextDecoder("utf-8");
  const onAbort = () => {
    void reader.cancel().catch(() => {});
  };
  if (signal?.aborted) {
    onAbort();
    try {
      reader.releaseLock();
    } catch {
      // ignore
    }
    throw new ProviderError("stream_interrupted", "request cancelled");
  }
  signal?.addEventListener("abort", onAbort, { once: true });
  let totalBytes = 0;
  let out = "";
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > maxBytes) {
        await reader.cancel();
        throw new ProviderError("decode", `${label} exceeds ${maxBytes} bytes`);
      }
      out += utf8.decode(value, { stream: true });
    }
    out += utf8.decode();
    return out;
  } finally {
    signal?.removeEventListener("abort", onAbort);
    try {
      reader.releaseLock();
    } catch {
      // ignore
    }
  }
}

/**
 * Execute an Anthropic Messages streaming request over HTTP/SSE.
 */
export async function streamMessages(
  params: ProviderStreamStartParams,
  emit: (events: ProviderEvent[]) => Promise<void> | void,
  signal: AbortSignal,
  fetchFn: FetchLike = fetch,
): Promise<void> {
  const encoded = encodeAnthropicRequest(params);
  let response: Response;
  try {
    response = await fetchFn(encoded.url, {
      method: "POST",
      headers: encoded.headers,
      body: JSON.stringify(encoded.body),
      redirect: "manual",
      signal,
    });
  } catch (err) {
    if (signal.aborted) {
      throw new ProviderError("stream_interrupted", "stream cancelled");
    }
    throw new ProviderError(
      "transport",
      `Anthropic request failed: ${err instanceof Error ? err.message : String(err)}`,
    );
  }

  if (isRedirectResponse(response)) {
    await cancelResponseBody(response);
    if (response.status >= 300 && response.status < 400) {
      throw new ProviderError(
        "http_status",
        `Anthropic request rejected redirect (HTTP ${response.status})`,
        { status: response.status },
      );
    }
    throw new ProviderError("transport", "Anthropic request rejected redirect");
  }

  if (!response.ok) {
    let bodyText = "";
    const reader = response.body?.getReader();
    if (reader) {
      const decoder = new TextDecoder();
      let remaining = MAX_ERROR_BODY_BYTES;
      const onAbort = () => {
        void reader.cancel().catch(() => {});
      };
      signal.addEventListener("abort", onAbort, { once: true });
      try {
        while (remaining > 0 && !signal.aborted) {
          const { value, done } = await reader.read();
          if (done) break;
          const prefix = value.subarray(0, remaining);
          bodyText += decoder.decode(prefix, { stream: true });
          remaining -= prefix.length;
        }
        bodyText += decoder.decode();
        if (remaining === 0) await reader.cancel();
      } catch {
        // Preserve the upstream HTTP status even if the body is interrupted.
      } finally {
        signal.removeEventListener("abort", onAbort);
        try {
          reader.releaseLock();
        } catch {
          // ignore
        }
      }
    }
    const retryAfterMs = parseRetryAfterHeader(response.headers.get("retry-after"));
    throw new ProviderError("http_status", extractHttpErrorMessage(response.status, bodyText), {
      status: response.status,
      retryAfterMs,
    });
  }

  if (!response.body) {
    throw new ProviderError("transport", "Anthropic response contained no body");
  }

  const decoder = new AnthropicStreamDecoder({
    session: params.session,
    message: params.message,
    reasoningEffort: canonicalReasoningReason(params.reasoning_effort),
    stripMcpPrefix: false,
  });

  const reader = response.body.getReader();
  const utf8 = new TextDecoder("utf-8");
  const maxEventBytes = MAX_SSE_EVENT_BYTES;
  let eventBytes = 0;
  let buffer = "";
  let dataLines: string[] = [];
  const onAbort = () => {
    void reader.cancel().catch(() => {});
  };
  if (signal.aborted) {
    onAbort();
    try {
      reader.releaseLock();
    } catch {
      // ignore
    }
    throw new ProviderError("stream_interrupted", "stream cancelled");
  }
  signal.addEventListener("abort", onAbort, { once: true });

  const flushData = async (): Promise<void> => {
    if (dataLines.length === 0) return;
    const payload = dataLines.join("\n");
    dataLines = [];
    const events = decoder.push(payload);
    if (events.length > 0) {
      await emit(events);
    }
  };

  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      for (let start = 0; start < value.length;) {
        const newline = value.indexOf(10, start);
        const end = newline === -1 ? value.length : newline + 1;
        eventBytes += end - start;
        if (eventBytes > maxEventBytes) {
          await reader.cancel();
          throw new ProviderError("decode", "Anthropic SSE event exceeds 4 MiB");
        }
        buffer += utf8.decode(value.subarray(start, newline === -1 ? end : newline), {
          stream: newline === -1,
        });
        start = end;
        if (newline === -1) break;
        const line = buffer.endsWith("\r") ? buffer.slice(0, -1) : buffer;
        buffer = "";
        if (!line) {
          eventBytes = 0;
          await flushData();
        } else if (line.startsWith("data:")) {
          const rest = line.slice(5);
          dataLines.push(rest.startsWith(" ") ? rest.slice(1) : rest);
        }
      }
    }

    if (signal.aborted) {
      throw new ProviderError("stream_interrupted", "stream cancelled");
    }

    buffer += utf8.decode();
    if (buffer.length > 0) {
      const trailing = buffer.endsWith("\r") ? buffer.slice(0, -1) : buffer;
      if (trailing.startsWith("data:")) {
        const rest = trailing.slice(5);
        dataLines.push(rest.startsWith(" ") ? rest.slice(1) : rest);
      }
    }
    await flushData();

    const finalEvents = decoder.finish();
    if (finalEvents.length > 0) {
      await emit(finalEvents);
    }
  } catch (err) {
    if (err instanceof ProviderError) throw err;
    if (signal.aborted) {
      throw new ProviderError("stream_interrupted", "stream cancelled");
    }
    throw new ProviderError(
      "stream_interrupted",
      err instanceof Error ? err.message : String(err),
    );
  } finally {
    signal.removeEventListener("abort", onAbort);
    try {
      reader.releaseLock();
    } catch {
      // ignore
    }
  }
}

export function modelsPageUrl(baseUrl: string, cursor?: string): string {
  const endpoint = `${baseUrl.replace(/\/+$/, "")}/models`;
  let url: URL;
  try {
    url = new URL(endpoint);
  } catch {
    throw new ProviderError("incompatible", `invalid provider URL: ${baseUrl}`);
  }
  if (cursor !== undefined) {
    url.searchParams.set("after_id", cursor);
  } else {
    url.searchParams.set("limit", "1000");
  }
  return url.toString();
}

function firstPositiveInt(obj: Record<string, unknown>, paths: readonly string[]): number | undefined {
  for (const path of paths) {
    const dot = path.indexOf(".");
    let val: unknown;
    if (dot !== -1) {
      const parent = obj[path.slice(0, dot)];
      val = isRecord(parent) ? parent[path.slice(dot + 1)] : undefined;
    } else {
      val = obj[path];
    }
    if (typeof val === "number" && Number.isInteger(val) && val > 0) {
      return val;
    }
  }
  return undefined;
}

function cleanDisplayName(obj: Record<string, unknown>): string | undefined {
  for (const key of ["display_name", "name"]) {
    const val = obj[key];
    if (typeof val === "string") {
      const trimmed = val.trim();
      if (trimmed.length > 0 && !/[\x00-\x1f\x7f]/.test(trimmed)) {
        return trimmed;
      }
    }
  }
  return undefined;
}

export function parseCatalogPage(payload: unknown): {
  models: DiscoveredModelWire[];
  nextCursor?: string;
} {
  if (!isRecord(payload) || !Array.isArray(payload.data)) {
    throw new ProviderError("decode", "provider catalog response schema was incompatible");
  }
  const models: DiscoveredModelWire[] = [];
  for (const item of payload.data) {
    if (!isRecord(item) || typeof item.id !== "string" || item.id.trim().length === 0) {
      continue;
    }
    const row: DiscoveredModelWire = { id: item.id.trim() };
    const displayName = cleanDisplayName(item);
    if (displayName !== undefined) row.display_name = displayName;
    const contextLimit = firstPositiveInt(item, [
      "context_length",
      "context_window",
      "max_context_length",
      "inputTokenLimit",
      "input_token_limit",
    ]);
    if (contextLimit !== undefined) row.context_limit = contextLimit;
    const outputLimit = firstPositiveInt(item, [
      "max_output_tokens",
      "max_completion_tokens",
      "top_provider.max_completion_tokens",
      "outputTokenLimit",
      "output_token_limit",
    ]);
    if (outputLimit !== undefined) row.output_limit = outputLimit;
    models.push(row);
  }

  let nextCursor: string | undefined;
  if (payload.has_more === true) {
    const candidate =
      typeof payload.last_id === "string" && payload.last_id.length > 0
        ? payload.last_id
        : typeof payload.after_id === "string" && payload.after_id.length > 0
          ? payload.after_id
          : undefined;
    if (!candidate) {
      throw new ProviderError("decode", "provider catalog pagination missing cursor");
    }
    nextCursor = candidate;
  }
  return { models, nextCursor };
}

/**
 * Paginated `GET <base_url>/models` discovery for direct Anthropic Messages API / gateways.
 */
export async function discoverMessagesModels(
  params: ProviderModelsParams,
  fetchFn: FetchLike = fetch,
  signal?: AbortSignal,
): Promise<ProviderModelsResult> {
  if (isOAuthCredential(params.credential)) {
    throw new ProviderError("incompatible", "Claude OAuth credentials require the SDK transport");
  }
  const base = (params.base_url || "https://api.anthropic.com/v1").trim();
  const hasCredential = Boolean(params.credential?.token);

  const headers: Record<string, string> = {};
  if (params.headers) {
    for (const [k, v] of Object.entries(params.headers)) {
      headers[k] = v;
    }
  }
  if (params.credential?.token) {
    setHeaderCaseInsensitive(headers, "x-api-key", params.credential.token);
  }
  setHeaderCaseInsensitive(headers, "anthropic-version", ANTHROPIC_VERSION);

  const allModels: DiscoveredModelWire[] = [];
  const seen = new Set<string>();
  let cursor: string | undefined;

  for (let page = 0; page < MAX_CATALOG_PAGES; page++) {
    let url: string;
    try {
      url = modelsPageUrl(base, cursor);
    } catch (err) {
      return {
        auth: hasCredential ? "credentialed" : "unauthenticated",
        models: [],
        error: {
          kind: "invalid_url",
          message: err instanceof Error ? err.message : String(err),
        },
      };
    }

    let response: Response;
    try {
      response = await fetchFn(url, { method: "GET", headers, redirect: "manual", signal });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      const isTimeout =
        Boolean(signal?.aborted) ||
        msg.toLowerCase().includes("timeout") ||
        msg.toLowerCase().includes("abort");
      return {
        auth: hasCredential ? "credentialed" : "unauthenticated",
        models: [],
        error: { kind: isTimeout ? "timeout" : "transport", message: msg },
      };
    }

    if (isRedirectResponse(response)) {
      await cancelResponseBody(response);
      return {
        auth: hasCredential ? "credentialed" : "unauthenticated",
        models: [],
        error:
          response.status >= 300 && response.status < 400
            ? {
                kind: "http_status",
                status: response.status,
                message: `provider catalog rejected redirect (HTTP ${response.status})`,
              }
            : {
                kind: "transport",
                message: "provider catalog rejected redirect",
              },
      };
    }

    if (response.status === 401 || response.status === 403) {
      await cancelResponseBody(response);
      return {
        auth: hasCredential ? "auth_rejected" : "auth_required",
        models: [],
        error: null,
      };
    }

    if (!response.ok) {
      await cancelResponseBody(response);
      return {
        auth: hasCredential ? "credentialed" : "unauthenticated",
        models: [],
        error: {
          kind: "http_status",
          status: response.status,
          message: `provider catalog returned HTTP ${response.status}`,
        },
      };
    }

    let payload: unknown;
    try {
      const rawText = await readBoundedUtf8(
        response,
        MAX_CATALOG_PAGE_BYTES,
        "Anthropic catalog response",
        signal,
      );
      payload = JSON.parse(rawText);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      const isTimeout = Boolean(signal?.aborted);
      return {
        auth: hasCredential ? "credentialed" : "unauthenticated",
        models: [],
        error: {
          kind: isTimeout ? "timeout" : "decode",
          message: msg,
        },
      };
    }

    let parsed: { models: DiscoveredModelWire[]; nextCursor?: string };
    try {
      parsed = parseCatalogPage(payload);
    } catch (err) {
      return {
        auth: hasCredential ? "credentialed" : "unauthenticated",
        models: [],
        error: {
          kind: "schema",
          message: err instanceof Error ? err.message : String(err),
        },
      };
    }

    for (const model of parsed.models) {
      if (!seen.has(model.id)) {
        seen.add(model.id);
        allModels.push(model);
      }
    }

    if (!parsed.nextCursor) {
      break;
    }
    cursor = parsed.nextCursor;
  }

  return {
    auth: hasCredential ? "credentialed" : "unauthenticated",
    models: allModels,
    error: null,
  };
}
