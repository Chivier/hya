import { type Message, type Part, ProviderError, type ToolPartState } from "./types";

export const IMAGE_MIMES = ["image/png", "image/jpeg", "image/gif", "image/webp"] as const;
const MAX_ROUND_IMAGE_BYTES = 2 * 1024 * 1024;
const REASONING_DEADLINE_NOTICE_PREFIX = "[hya] Reasoning interrupted at budget checkpoint:";

export type ImageData =
  | { kind: "url"; url: string }
  | { kind: "base64"; mime: (typeof IMAGE_MIMES)[number]; payload: string };

/**
 * The id a provider receives for a model reference (`provider/model@version#variant`): no provider
 * path and no variant, but still the pinned `@version` or `@preset/...`.
 */
export function wireModelId(model: string): string {
  const hashIdx = model.lastIndexOf("#");
  const head = hashIdx !== -1 && hashIdx < model.length - 1 ? model.slice(0, hashIdx) : model;
  // An `@` that starts a path segment belongs to the id, as in `@cf/qwen/qwq-32b`.
  const at = head.search(/[^/]@/) + 1;
  return head.slice(head.lastIndexOf("/", at > 0 ? at : head.length) + 1);
}

/** Normalize a model reference to its bare model id, for comparison and capability lookup. */
export function bareModelId(model: string): string {
  const id = wireModelId(model);
  const at = id.indexOf("@");
  return at > 0 ? id.slice(0, at) : id;
}

export function sameModelId(a: string, b: string): boolean {
  return bareModelId(a) === bareModelId(b);
}

/** Whether `text` is an ephemeral harness notice rendered as a trailing `Message::User`. */
export function isHarnessTransientNoticeText(text: string): boolean {
  const prefixes = [
    "[hya] Reasoning replay notice:",
    REASONING_DEADLINE_NOTICE_PREFIX,
    "[hya] Goal checkpoint:",
    "[hya] Completion check, sent once before this run ends.",
    "[hya] Your last turn ended with thinking only:",
  ];
  if (prefixes.some((p) => text.startsWith(p))) {
    return true;
  }
  if (text.startsWith("HEADLESS RUN — ")) {
    const rest = text.slice("HEADLESS RUN — ".length);
    return rest.startsWith("TIME: ") || rest.startsWith("FINAL ") || rest.startsWith("clock: ");
  }
  return false;
}

/** Index of the latest non-transient user message carrying text. */
export function currentTurnStart(messages: readonly Message[]): number | undefined {
  for (let i = messages.length - 1; i >= 0; i--) {
    const m = messages[i];
    if (m.role !== "user") continue;
    let combined = "";
    for (const p of m.parts) {
      if (p.type === "text" && p.text.length > 0) {
        combined += p.text;
      }
    }
    if (combined.length > 0 && !isHarnessTransientNoticeText(combined)) {
      return i;
    }
  }
  return undefined;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function nonEmptyString(obj: Record<string, unknown>, key: string): boolean {
  const v = obj[key];
  return typeof v === "string" && v.length > 0;
}

/** Whether `part` is signed reasoning that a request can send back. */
export function isSignedReasoning(part: Part): boolean {
  if (part.type !== "reasoning" || !isRecord(part.provider_data)) {
    return false;
  }
  const ty = part.provider_data.type;
  if (ty === "thinking") {
    return nonEmptyString(part.provider_data, "signature");
  }
  if (ty === "redacted_thinking") {
    return nonEmptyString(part.provider_data, "data");
  }
  return false;
}

/** Exact port of `hya_provider_openai_core::codec::wire::wire_tool_call_id`. */
export function wireToolCallId(
  callId: string,
  providerData: unknown,
  sameModel: boolean,
): string {
  if (sameModel && isRecord(providerData)) {
    const upstream = providerData.call_id;
    if (typeof upstream === "string" && upstream.length > 0) {
      return upstream;
    }
  }
  return callId;
}

/** Exact port of `hya_provider_openai_core::codec::media::base64_decoded_size`. */
export function base64DecodedSize(data: string): number | null {
  if (data.length === 0) return 0;
  if (data.length % 4 !== 0) return null;
  if (!/^[A-Za-z0-9+/]*={0,2}$/.test(data)) return null;
  const padding = data.endsWith("==") ? 2 : data.endsWith("=") ? 1 : 0;
  return (data.length / 4) * 3 - padding;
}

/** Exact port of `hya_provider_openai_core::codec::media::image_data`. */
export function imageData(mediaType: string, data: string): ImageData {
  const lowered = mediaType.toLowerCase();
  const mime = IMAGE_MIMES.find((known) => known === lowered);
  if (!mime) {
    throw new ProviderError("incompatible", `provider does not support media type ${mediaType}`);
  }
  if (data.startsWith("data:")) {
    const rest = data.slice("data:".length);
    const comma = rest.indexOf(",");
    if (comma === -1) {
      throw new ProviderError("incompatible", "image data URL must contain a payload");
    }
    const header = rest.slice(0, comma);
    const payload = rest.slice(comma + 1);
    const segments = header.split(";");
    const declared = segments[0] ?? "";
    const hasBase64 = segments.slice(1).some((param) => param.toLowerCase() === "base64");
    if (declared.toLowerCase() !== mime || !hasBase64) {
      throw new ProviderError(
        "incompatible",
        `image data URL type does not match media type ${mediaType}`,
      );
    }
    if (base64DecodedSize(payload) === null) {
      throw new ProviderError("incompatible", "image media must contain valid base64");
    }
    return { kind: "base64", mime, payload };
  }
  if (data.startsWith("https://") || data.startsWith("http://")) {
    return { kind: "url", url: data };
  }
  if (data.includes("://")) {
    throw new ProviderError(
      "incompatible",
      "image media must be a data URL, HTTP URL, or base64 payload",
    );
  }
  if (base64DecodedSize(data) === null) {
    throw new ProviderError("incompatible", "image media must contain valid base64");
  }
  return { kind: "base64", mime, payload: data };
}

export function isValidImage(mediaType: string, data: string): boolean {
  try {
    imageData(mediaType, data);
    return true;
  } catch {
    return false;
  }
}

export function anthropicImageSource(
  mediaType: string,
  data: string,
): Record<string, unknown> {
  const parsed = imageData(mediaType, data);
  if (parsed.kind === "base64") {
    return { type: "base64", media_type: parsed.mime, data: parsed.payload };
  }
  return { type: "url", url: parsed.url };
}

export function toolInput(state: ToolPartState): unknown {
  return state.input;
}

export function toolResultText(output: unknown): string {
  if (typeof output === "string") {
    return output;
  }
  if (isRecord(output) && typeof output.output === "string") {
    return output.output;
  }
  return JSON.stringify(output);
}

export function toolAttachmentLimitNotice(output: unknown): string | undefined {
  if (
    isRecord(output) &&
    isRecord(output.metadata) &&
    output.metadata.attachmentsTruncated === true
  ) {
    return "\n\n[An attachment of this result was dropped by the size limit and is not shown to you. Inspect the file with a program instead.]";
  }
  return undefined;
}

function attachedImages(output: unknown): Array<{ index: number; mime: string; data: string }> {
  if (!isRecord(output) || !Array.isArray(output.attachments)) {
    return [];
  }
  const out: Array<{ index: number; mime: string; data: string }> = [];
  for (let i = 0; i < output.attachments.length; i++) {
    const a = output.attachments[i];
    if (!isRecord(a)) continue;
    const mime = a.mime;
    const url = a.url;
    if (typeof mime === "string" && typeof url === "string" && mime.startsWith("image/")) {
      out.push({ index: i, mime, data: url });
    }
  }
  return out;
}

/**
 * Exact port of `hya_native_v3_wire::domain::context::ToolImageReplay`.
 * Sends tool-result images only on the request immediately following the tool step
 * that produced them, subject to a 2 MiB budget (always preserving the first image).
 */
export class ToolImageReplay {
  private readonly send: boolean;
  private readonly round = new Set<string>();
  private readonly attached = new Set<string>();

  constructor(messages: readonly Message[], send: boolean) {
    this.send = send;
    let lastAssistant: Extract<Message, { role: "assistant" }> | undefined;
    for (let i = messages.length - 1; i >= 0; i--) {
      const m = messages[i];
      if (m.role === "assistant") {
        lastAssistant = m;
        break;
      }
    }
    if (send && lastAssistant && lastAssistant.last_step_start != null) {
      let used = 0;
      for (const part of lastAssistant.parts.slice(lastAssistant.last_step_start)) {
        if (part.type === "tool" && part.state.phase === "completed") {
          this.round.add(part.id);
          for (const { index, data } of attachedImages(part.state.output)) {
            used += Buffer.byteLength(data, "utf8");
            if (this.attached.size === 0 || used <= MAX_ROUND_IMAGE_BYTES) {
              this.attached.add(`${part.id}:${index}`);
            }
          }
        }
      }
    }
  }

  hasAttached(): boolean {
    return this.attached.size > 0;
  }

  attachments(
    partId: string,
    output: unknown,
    accepts: (mime: string, data: string) => boolean,
  ): Array<{ mime: string; data: string; notice?: string }> {
    return attachedImages(output).map(({ index, mime, data }) => {
      const notShown = () =>
        `\n\n[The image attached to this result (${mime}) is not shown to you. Inspect it with a program instead (an image library, OCR, a conversion to text).]`;
      let notice: string | undefined;
      if (this.send && this.attached.has(`${partId}:${index}`)) {
        if (!accepts(mime, data)) {
          notice = notShown();
        }
      } else if (this.send && this.round.has(partId)) {
        notice = `\n\n[The image attached to this result (${mime}) was not shown: this step's images exceed what one request can carry. Read it again in a later step, fewer images at a time.]`;
      } else if (this.send) {
        notice = `\n\n[An image is sent to you only in the request right after the call that produced it; later requests, like this one, carry this note instead. This is the normal course, not a failure. To look at the image of this result (${mime}), make the call again (for a file: read it again).]`;
      } else {
        notice = notShown();
      }
      return { mime, data, notice };
    });
  }
}

export interface RenderedToolResult {
  text: string;
  isError: boolean;
  images: Array<{ mime: string; data: string }>;
}

function errorValueToText(message: string, value: unknown): string {
  if (value === undefined || value === null) {
    return message;
  }
  if (typeof value === "string") {
    return value;
  }
  try {
    return JSON.stringify(value);
  } catch {
    return message;
  }
}

/** Exact port of `hya_provider_openai_core::codec::wire::tool_result`. */
export function renderToolResult(
  partId: string,
  state: ToolPartState,
  images: ToolImageReplay,
): RenderedToolResult {
  if (state.phase === "completed") {
    let text = toolResultText(state.output);
    const sent: Array<{ mime: string; data: string }> = [];
    for (const att of images.attachments(partId, state.output, isValidImage)) {
      if (att.notice !== undefined) {
        text += att.notice;
      } else {
        sent.push({ mime: att.mime, data: att.data });
      }
    }
    const limitNotice = toolAttachmentLimitNotice(state.output);
    if (limitNotice !== undefined) {
      text += limitNotice;
    }
    return { text, isError: false, images: sent };
  }
  if (state.phase === "error") {
    return {
      text: errorValueToText(state.message, state.value),
      isError: true,
      images: [],
    };
  }
  return {
    text: "(no result)",
    isError: true,
    images: [],
  };
}

/**
 * Split an assistant message's parts after a run of tools whenever the next
 * text or reasoning part begins.
 */
export function assistantClusters(parts: readonly Part[]): Part[][] {
  const clusters: Part[][] = [];
  let start = 0;
  let sawTools = false;
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    const boundary = p.type === "text" || p.type === "reasoning";
    if (sawTools && boundary) {
      clusters.push(parts.slice(start, i));
      start = i;
      sawTools = false;
    }
    if (p.type === "tool") {
      sawTools = true;
    }
  }
  clusters.push(parts.slice(start));
  return clusters;
}
