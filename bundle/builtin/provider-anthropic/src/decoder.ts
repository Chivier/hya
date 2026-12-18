import { randomUUID } from "node:crypto";
import {
  type FinishReason,
  type ProviderError as ProviderErrorType,
  ProviderError,
  type ProviderEvent,
  type ReasoningEffort,
  type TokenUsage,
} from "./types";

const MAX_IN_STREAM_RETRY_AFTER_MS = 30_000;
const INVALID_ARGUMENTS_KEY = "invalid_json_arguments";
export const MCP_HYA_PREFIX = "mcp__hya__";

type BlockKind = "text" | "reasoning" | "redacted_reasoning" | "tool";

interface BlockState {
  kind: BlockKind;
  part: string;
  call: string;
  name: string;
  args: string;
  initialInput?: unknown;
  providerData?: Record<string, unknown>;
  signature?: string;
  redactedData?: string;
}

export interface DecoderOptions {
  session: string;
  message: string;
  reasoningEffort?: ReasoningEffort | null;
  stripMcpPrefix?: boolean;
  onWarn?: (msg: string) => void;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asNonNegativeInt(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value >= 0
    ? Math.trunc(value)
    : 0;
}

function emptyUsage(): TokenUsage {
  return {
    input: 0,
    output: 0,
    reasoning: 0,
    cache_read: 0,
    cache_write: 0,
    reasoning_unknown: false,
  };
}

function isZeroUsage(u: TokenUsage): boolean {
  return (u.input | u.output | u.reasoning | u.cache_read | u.cache_write) === 0;
}

function anthropicUsage(usage: Record<string, unknown>): TokenUsage {
  return {
    input: asNonNegativeInt(usage.input_tokens),
    output: asNonNegativeInt(usage.output_tokens),
    reasoning: 0,
    cache_read: asNonNegativeInt(usage.cache_read_input_tokens),
    cache_write: asNonNegativeInt(usage.cache_creation_input_tokens),
    reasoning_unknown: true,
  };
}

function mergeUsage(target: TokenUsage, incoming: TokenUsage): void {
  target.input = Math.max(target.input, incoming.input);
  target.output = Math.max(target.output, incoming.output);
  target.reasoning = Math.max(target.reasoning, incoming.reasoning);
  target.cache_read = Math.max(target.cache_read, incoming.cache_read);
  target.cache_write = Math.max(target.cache_write, incoming.cache_write);
  target.reasoning_unknown = Boolean(target.reasoning_unknown || incoming.reasoning_unknown);
}

export function stripMcpHyaPrefix(name: string): string {
  return name.startsWith(MCP_HYA_PREFIX) ? name.slice(MCP_HYA_PREFIX.length) : name;
}

/** Extract parser error if `input` is an `invalid_json_arguments` marker. */
export function invalidToolArguments(input: unknown): string | undefined {
  if (!isRecord(input)) return undefined;
  const marker = input[INVALID_ARGUMENTS_KEY];
  if (!isRecord(marker)) return undefined;
  return typeof marker.error === "string" ? marker.error : undefined;
}

/**
 * Shared stateful decoder for Anthropic Messages SSE events and
 * `@anthropic-ai/claude-agent-sdk` `SDKPartialAssistantMessage.event` frames.
 */
export class AnthropicStreamDecoder {
  private readonly session: string;
  private readonly message: string;
  private readonly reasoningEffort?: ReasoningEffort | null;
  private readonly stripMcpPrefix: boolean;
  private readonly onWarn: (msg: string) => void;
  private readonly blocks = new Map<number, BlockState>();
  private stopReason?: string;
  private usage: TokenUsage = emptyUsage();
  private finished = false;
  private sawContentBlock = false;

  constructor(opts: DecoderOptions) {
    this.session = opts.session;
    this.message = opts.message;
    this.reasoningEffort = opts.reasoningEffort;
    this.stripMcpPrefix = opts.stripMcpPrefix ?? false;
    this.onWarn = opts.onWarn ?? ((msg) => console.error(msg));
  }

  get isFinished(): boolean {
    return this.finished;
  }

  get lastStopReason(): string | undefined {
    return this.stopReason;
  }

  /** True once any content block (text, thinking, or tool_use) has started. */
  get hasContent(): boolean {
    return this.sawContentBlock;
  }

  /** Push a raw JSON SSE frame string. */
  push(raw: string): ProviderEvent[] {
    const trimmed = raw.trim();
    if (!trimmed) return [];
    let frame: unknown;
    try {
      frame = JSON.parse(trimmed);
    } catch (err) {
      throw new ProviderError(
        "decode",
        `invalid JSON frame: ${err instanceof Error ? err.message : String(err)}`,
      );
    }
    return this.pushObject(frame);
  }

  /** Push an already-parsed Anthropic streaming event object (`BetaRawMessageStreamEvent`). */
  pushObject(frame: unknown): ProviderEvent[] {
    if (!isRecord(frame)) {
      throw new ProviderError("decode", "stream frame must be a JSON object");
    }
    const kind = typeof frame.type === "string" ? frame.type : undefined;
    const out: ProviderEvent[] = [];

    switch (kind) {
      case "message_start": {
        this.warnInputTransformations(frame);
        if (isRecord(frame.message) && isRecord(frame.message.usage)) {
          mergeUsage(this.usage, anthropicUsage(frame.message.usage));
        }
        break;
      }

      case "content_block_start": {
        const index = asNonNegativeInt(frame.index);
        const cb = isRecord(frame.content_block) ? frame.content_block : undefined;
        const cbType = typeof cb?.type === "string" ? cb.type : undefined;
        if (
          cbType === "text" ||
          cbType === "thinking" ||
          cbType === "redacted_thinking" ||
          cbType === "tool_use"
        ) {
          this.sawContentBlock = true;
        }

        if (cbType === "text") {
          const part = randomUUID();
          this.blocks.set(index, {
            kind: "text",
            part,
            call: "",
            name: "",
            args: "",
          });
          out.push({
            type: "text_start",
            session: this.session,
            message: this.message,
            part,
          });
        } else if (cbType === "thinking") {
          const part = randomUUID();
          this.blocks.set(index, {
            kind: "reasoning",
            part,
            call: "",
            name: "",
            args: "",
          });
          const ev: ProviderEvent = {
            type: "reasoning_start",
            session: this.session,
            message: this.message,
            part,
          };
          if (this.reasoningEffort) {
            ev.reason = this.reasoningEffort;
          }
          out.push(ev);
        } else if (cbType === "redacted_thinking") {
          const part = randomUUID();
          const data = typeof cb?.data === "string" ? cb.data : undefined;
          this.blocks.set(index, {
            kind: "redacted_reasoning",
            part,
            call: "",
            name: "",
            args: "",
            redactedData: data,
          });
          const ev: ProviderEvent = {
            type: "reasoning_start",
            session: this.session,
            message: this.message,
            part,
          };
          if (this.reasoningEffort) {
            ev.reason = this.reasoningEffort;
          }
          out.push(ev);
        } else if (cbType === "tool_use") {
          const part = randomUUID();
          const call = randomUUID();
          const rawName = typeof cb?.name === "string" ? cb.name : "";
          const name = this.stripMcpPrefix ? stripMcpHyaPrefix(rawName) : rawName;
          const upstreamId =
            typeof cb?.id === "string" && cb.id.length > 0 ? cb.id : undefined;
          const providerData = upstreamId ? { call_id: upstreamId } : undefined;
          this.blocks.set(index, {
            kind: "tool",
            part,
            call,
            name,
            args: "",
            initialInput: cb?.input,
            providerData,
          });
          out.push({
            type: "tool_input_start",
            session: this.session,
            message: this.message,
            part,
            call,
            name,
          });
        }
        break;
      }

      case "content_block_delta": {
        const index = asNonNegativeInt(frame.index);
        const block = this.blocks.get(index);
        const delta = isRecord(frame.delta) ? frame.delta : undefined;
        if (!block || !delta) break;
        const deltaType = typeof delta.type === "string" ? delta.type : undefined;

        if (deltaType === "text_delta" && typeof delta.text === "string") {
          out.push({
            type: "text_delta",
            session: this.session,
            message: this.message,
            part: block.part,
            delta: delta.text,
          });
        } else if (deltaType === "thinking_delta" && typeof delta.thinking === "string") {
          out.push({
            type: "reasoning_delta",
            session: this.session,
            message: this.message,
            part: block.part,
            delta: delta.thinking,
          });
        } else if (deltaType === "signature_delta" && typeof delta.signature === "string") {
          block.signature = (block.signature ?? "") + delta.signature;
        } else if (
          deltaType === "input_json_delta" &&
          typeof delta.partial_json === "string"
        ) {
          block.args += delta.partial_json;
          out.push({
            type: "tool_input_delta",
            session: this.session,
            message: this.message,
            part: block.part,
            call: block.call,
            name: block.name,
            delta: delta.partial_json,
          });
        }
        break;
      }

      case "content_block_stop": {
        const index = asNonNegativeInt(frame.index);
        const block = this.blocks.get(index);
        if (!block) break;
        if (block.kind === "text") {
          out.push({
            type: "text_end",
            session: this.session,
            message: this.message,
            part: block.part,
          });
        } else if (block.kind === "reasoning") {
          const ev: ProviderEvent = {
            type: "reasoning_end",
            session: this.session,
            message: this.message,
            part: block.part,
          };
          if (block.signature !== undefined) {
            ev.provider_data = { type: "thinking", signature: block.signature };
          }
          out.push(ev);
        } else if (block.kind === "redacted_reasoning") {
          const ev: ProviderEvent = {
            type: "reasoning_end",
            session: this.session,
            message: this.message,
            part: block.part,
          };
          if (block.redactedData !== undefined) {
            ev.provider_data = { type: "redacted_thinking", data: block.redactedData };
          }
          out.push(ev);
        }
        break;
      }

      case "message_delta": {
        this.warnInputTransformations(frame);
        if (isRecord(frame.delta) && typeof frame.delta.stop_reason === "string") {
          this.stopReason = frame.delta.stop_reason;
        }
        if (isRecord(frame.usage)) {
          mergeUsage(this.usage, anthropicUsage(frame.usage));
        }
        break;
      }

      case "message_stop": {
        out.push(...this.close());
        break;
      }

      default: {
        if ((kind === "error" || kind === undefined) && frame.error !== undefined) {
          throw classifyErrorFrame(frame.error, frame, "provider returned an error");
        }
        break;
      }
    }

    return out;
  }

  finish(): ProviderEvent[] {
    return this.close();
  }

  private close(): ProviderEvent[] {
    if (this.finished) return [];
    this.finished = true;
    const out: ProviderEvent[] = [];

    const ordered = [...this.blocks.entries()].sort((a, b) => a[0] - b[0]);
    this.blocks.clear();

    for (const [, block] of ordered) {
      if (block.kind === "tool") {
        const input = this.parseToolInput(block);
        const ev: ProviderEvent = {
          type: "tool_call_requested",
          session: this.session,
          message: this.message,
          part: block.part,
          call: block.call,
          name: block.name,
          input,
        };
        if (block.providerData !== undefined) {
          ev.provider_data = block.providerData;
        }
        out.push(ev);
      }
    }

    let finish: FinishReason = "stop";
    if (this.stopReason === "tool_use") finish = "tool_calls";
    else if (this.stopReason === "max_tokens") finish = "length";
    else if (this.stopReason === "refusal") finish = "refusal";

    const finishedEv: ProviderEvent = {
      type: "message_finished",
      session: this.session,
      message: this.message,
      role: "assistant",
      finish,
    };
    if (!isZeroUsage(this.usage)) {
      const tokens: TokenUsage = {
        input: this.usage.input,
        output: this.usage.output,
        reasoning: this.usage.reasoning,
        cache_read: this.usage.cache_read,
        cache_write: this.usage.cache_write,
      };
      if (this.usage.reasoning_unknown) {
        tokens.reasoning_unknown = true;
      }
      finishedEv.tokens = tokens;
    }
    out.push(finishedEv);
    return out;
  }

  private parseToolInput(block: BlockState): unknown {
    if (block.args.length === 0) {
      if (this.stripMcpPrefix && isRecord(block.initialInput)) {
        return block.initialInput;
      }
      throw new ProviderError("decode", `tool ${block.name} arguments: unexpected end of JSON input`);
    }
    try {
      return JSON.parse(block.args);
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err);
      return {
        [INVALID_ARGUMENTS_KEY]: {
          text: block.args,
          error: errMsg,
        },
      };
    }
  }

  private warnInputTransformations(frame: Record<string, unknown>): void {
    const entries =
      (isRecord(frame.message) && Array.isArray(frame.message.input_transformations)
        ? frame.message.input_transformations
        : undefined) ??
      (Array.isArray(frame.input_transformations) ? frame.input_transformations : undefined);
    if (!entries) return;

    const reasons: string[] = [];
    for (const entry of entries) {
      if (!isRecord(entry)) continue;
      const action = typeof entry.action === "string" ? entry.action : undefined;
      const dropped = action === "removed" || action === "dropped" || action === "drop_block";
      const kind = typeof entry.type === "string" ? entry.type : undefined;
      const thinking =
        kind === undefined || kind === "thinking" || kind === "redacted_thinking";
      if (dropped && thinking) {
        reasons.push(typeof entry.reason === "string" ? entry.reason : "unspecified");
      }
    }
    if (reasons.length > 0) {
      this.onWarn(
        `[hya/provider-anthropic] session=${this.session} dropped=${reasons.length} reasons=${reasons.join(", ")} anthropic upstream dropped thinking blocks from input`,
      );
    }
  }
}

/**
 * Exact port of `hya_provider_openai_core::codec::stream_error::classify_error_frame`.
 */
export function classifyErrorFrame(
  error: unknown,
  frame: Record<string, unknown>,
  fallback: string,
): ProviderErrorType {
  const errObj = isRecord(error) ? error : undefined;
  const rawMessage =
    (typeof errObj?.message === "string" ? errObj.message : undefined) ??
    (typeof error === "string" ? error : undefined) ??
    (typeof frame.message === "string" ? frame.message : undefined) ??
    fallback;

  let label: string | undefined;
  let status: number | undefined;
  if (errObj) {
    for (const key of ["type", "code", "status"] as const) {
      const candidate = errObj[key];
      if (typeof candidate === "string") {
        const mapped = statusForLabel(candidate);
        if (mapped !== undefined) {
          label = candidate;
          status = mapped;
          break;
        }
      }
    }
    if (status === undefined) {
      status = numericStatus(errObj);
    }
  }

  if (status === undefined) {
    return new ProviderError("http", rawMessage);
  }

  const formatted = label
    ? `in-stream error (${label}): ${rawMessage}`
    : `in-stream error: ${rawMessage}`;
  const truncated = [...formatted].slice(0, 500).join("");
  const retryAfterMs = parseRetryAfterMs(errObj) ?? parseRetryAfterMs(frame);

  return new ProviderError("http_status", truncated, {
    status,
    retryAfterMs,
  });
}

function statusForLabel(label: string): number | undefined {
  switch (label.toLowerCase()) {
    case "rate_limit_error":
    case "rate_limit_exceeded":
    case "rate_limited":
    case "too_many_requests":
    case "resource_exhausted":
      return 429;
    case "overloaded_error":
    case "overloaded":
      return 529;
    case "api_error":
    case "server_error":
    case "internal_error":
    case "internal_server_error":
    case "internal":
      return 500;
    case "service_unavailable":
    case "unavailable":
      return 503;
    case "timeout_error":
    case "timeout":
    case "deadline_exceeded":
    case "gateway_timeout":
      return 504;
    case "invalid_request_error":
    case "invalid_request":
    case "invalid_argument":
    case "bad_request":
    case "failed_precondition":
      return 400;
    case "authentication_error":
    case "unauthenticated":
    case "invalid_api_key":
      return 401;
    case "permission_error":
    case "permission_denied":
      return 403;
    case "not_found_error":
    case "not_found":
    case "model_not_found":
      return 404;
    case "request_too_large":
      return 413;
    default:
      return undefined;
  }
}

function numericStatus(obj: Record<string, unknown>): number | undefined {
  for (const key of ["code", "status"] as const) {
    const val = obj[key];
    if (typeof val === "number" && Number.isInteger(val) && val >= 400 && val <= 599) {
      return val;
    }
  }
  return undefined;
}

function parseRetryAfterMs(obj: Record<string, unknown> | undefined): number | undefined {
  if (!obj || obj.retry_after === undefined) return undefined;
  const hint = obj.retry_after;
  let seconds: number | undefined;
  if (typeof hint === "number") {
    seconds = hint;
  } else if (typeof hint === "string") {
    const parsed = Number.parseFloat(hint.trim());
    if (!Number.isNaN(parsed)) seconds = parsed;
  }
  if (seconds === undefined || !Number.isFinite(seconds) || seconds < 0) {
    return undefined;
  }
  return Math.min(Math.round(seconds * 1000), MAX_IN_STREAM_RETRY_AFTER_MS);
}
