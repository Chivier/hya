import { describe, expect, test } from "bun:test";
import { randomUUID } from "node:crypto";
import { encodeAnthropicRequest } from "../src/transport_messages";
import type { Message, Part, ProviderStreamStartParams, ReasoningEffort } from "../src/types";

const SESSION = "hysec_0123456789abcdefghij";
const LIMITED = "glm-5.3-flash";
const UNLIMITED = "glm-5.3";
const READ_TEXT = "Image file (image/png, 8 bytes).";
const NOT_SHOWN = "is not shown to you";

function req(
  model: string,
  opts: {
    max?: number | null;
    outputLimit?: number | null;
    reasoning?: ReasoningEffort | null;
    promptCache?: boolean;
    images?: boolean;
    system?: string | null;
    messages?: Message[];
    tools?: ProviderStreamStartParams["tools"];
  } = {},
): ProviderStreamStartParams {
  return {
    stream_id: randomUUID(),
    kind: "anthropic",
    provider_id: "12th",
    base_url: "https://api.12th.day/v1",
    credential: { token: "key", account_id: null },
    session: SESSION,
    message: randomUUID(),
    model,
    system: opts.system ?? null,
    messages: opts.messages ?? [
      { role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "hi" }] },
    ],
    tools: opts.tools ?? [],
    max_output_tokens: opts.max ?? null,
    output_limit: opts.outputLimit ?? null,
    reasoning_effort: opts.reasoning ?? null,
    prompt_cache: opts.promptCache ?? true,
    images: opts.images ?? false,
  };
}

function readImagePart(url = "data:image/png;base64,iVBORw0KGgo="): Part {
  return {
    type: "tool",
    id: randomUUID(),
    call_id: randomUUID(),
    name: "read",
    state: {
      phase: "completed",
      input: { path: "a.png" },
      output: {
        output: READ_TEXT,
        attachments: [{ mime: "image/png", url }],
      },
      time_ms: 1,
    },
  };
}

function continuing(steps: Part[][]): Message[] {
  const parts: Part[] = [];
  let lastStepStart = 0;
  for (const step of steps) {
    lastStepStart = parts.length;
    parts.push(...step);
  }
  return [
    { role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "inspect" }] },
    {
      role: "assistant",
      id: randomUUID(),
      agent: "build",
      model: LIMITED,
      parts,
      last_step_start: lastStepStart,
    },
  ];
}

describe("Output limits, prompt cache, and tool-result images (ported from Rust)", () => {
  test("prompt cache marks only system, last tool, and final message block", () => {
    const base = req(LIMITED, {
      system: "shared prefix",
      tools: ["read", "write"].map((name) => ({
        name,
        description: name,
        input_schema: { type: "object" },
      })),
      messages: ["first", "last"].map((text) => ({
        role: "user" as const,
        id: randomUUID(),
        parts: [{ type: "text" as const, id: randomUUID(), text }],
      })),
      promptCache: true,
    });
    const enabled = encodeAnthropicRequest(base).body;
    const marker = { type: "ephemeral" };
    expect((enabled.system as Array<Record<string, unknown>>)[0].cache_control).toEqual(marker);
    expect((enabled.tools as Array<Record<string, unknown>>)[0].cache_control).toBeUndefined();
    expect((enabled.tools as Array<Record<string, unknown>>)[1].cache_control).toEqual(marker);
    const msgs = enabled.messages as Array<{ content: Array<Record<string, unknown>> }>;
    expect(msgs[0].content[0].cache_control).toBeUndefined();
    expect(msgs[0].content[1].cache_control).toEqual(marker);
    expect(JSON.stringify(enabled).match(/cache_control/g)?.length).toBe(3);

    const disabled = encodeAnthropicRequest({ ...base, prompt_cache: false }).body;
    expect(JSON.stringify(disabled)).not.toContain("cache_control");
    expect(disabled.system).toBe("shared prefix");
  });

  test("defaults max_tokens to output_limit, clamps explicit values, and keeps 4096 fallback", () => {
    const defaulted = encodeAnthropicRequest(req(`12th/${LIMITED}`, { outputLimit: 131_072 })).body;
    expect(defaulted.max_tokens).toBe(131_072);
    expect(defaulted.model).toBe(LIMITED);

    const over = encodeAnthropicRequest(req(LIMITED, { max: 200_000, outputLimit: 131_072 })).body;
    expect(over.max_tokens).toBe(131_072);

    const under = encodeAnthropicRequest(req(LIMITED, { max: 1_000, outputLimit: 131_072 })).body;
    expect(under.max_tokens).toBe(1_000);

    const unlimited = encodeAnthropicRequest(req(UNLIMITED, { outputLimit: null })).body;
    expect(unlimited.max_tokens).toBe(4096);

    const contextOnly = encodeAnthropicRequest(req(LIMITED, { outputLimit: 0 })).body;
    expect(contextOnly.max_tokens).toBe(4096);
  });

  test("thinking budget respects output_limit, shrinks, or drops below 1024", () => {
    const wide = encodeAnthropicRequest(
      req(LIMITED, { outputLimit: 131_072, reasoning: "max" }),
    ).body;
    expect(wide.max_tokens).toBe(131_072);
    expect((wide.thinking as Record<string, unknown>).budget_tokens).toBe(31_999);

    const smallExplicit = encodeAnthropicRequest(
      req(LIMITED, { max: 1_024, outputLimit: 131_072, reasoning: "high" }),
    ).body;
    expect(smallExplicit.max_tokens).toBe(16_000 + 4096);
    expect((smallExplicit.thinking as Record<string, unknown>).budget_tokens).toBe(16_000);

    const narrow = encodeAnthropicRequest(
      req(LIMITED, { outputLimit: 8_192, reasoning: "high" }),
    ).body;
    expect(narrow.max_tokens).toBe(8_192);
    expect((narrow.thinking as Record<string, unknown>).budget_tokens).toBe(4_096);

    const tiny = encodeAnthropicRequest(
      req(LIMITED, { outputLimit: 1_500, reasoning: "medium" }),
    ).body;
    expect(tiny.max_tokens).toBe(1_500);
    expect(tiny.thinking).toBeUndefined();

    const noLimit = encodeAnthropicRequest(req(UNLIMITED, { reasoning: "high" })).body;
    expect(noLimit.max_tokens).toBe(16_000 + 4096);
    expect((noLimit.thinking as Record<string, unknown>).budget_tokens).toBe(16_000);
  });

  test("tool-result images attach only on first round for vision models and enforce 2 MiB budget", () => {
    const firstImg = readImagePart();
    const first = continuing([[firstImg]]);
    const second = continuing([
      [firstImg],
      [
        { type: "text", id: randomUUID(), text: "A chess board." },
        {
          type: "tool",
          id: randomUUID(),
          call_id: randomUUID(),
          name: "bash",
          state: { phase: "completed", input: {}, output: { output: "ok" }, time_ms: 1 },
        },
      ],
    ]);

    const anthFirst = encodeAnthropicRequest(
      req(LIMITED, { messages: first, images: true, promptCache: false }),
    ).body;
    const firstContent = (anthFirst.messages as Array<{ content: Array<{ content: unknown }> }>)[2]
      .content[0].content as Array<Record<string, unknown>>;
    expect(firstContent.length).toBe(2);
    expect(firstContent[0]).toEqual({ type: "text", text: READ_TEXT });
    expect(firstContent[1]).toEqual({
      type: "image",
      source: { type: "base64", media_type: "image/png", data: "iVBORw0KGgo=" },
    });

    // Second round omits earlier image and carries normal-course note instead.
    const anthSecond = encodeAnthropicRequest(
      req(LIMITED, { messages: second, images: true, promptCache: false }),
    ).body;
    const secondEarlierContent = (
      anthSecond.messages as Array<{ content: Array<{ content: unknown }> }>
    )[2].content[0].content;
    expect(typeof secondEarlierContent).toBe("string");
    expect(secondEarlierContent as string).toContain(
      "An image is sent to you only in the request right after the call",
    );

    // Non-vision model omits image with not-shown notice.
    const anthNoVision = encodeAnthropicRequest(
      req(LIMITED, { messages: first, images: false, promptCache: false }),
    ).body;
    const noVisionContent = (
      anthNoVision.messages as Array<{ content: Array<{ content: unknown }> }>
    )[2].content[0].content as string;
    expect(noVisionContent.startsWith(READ_TEXT)).toBe(true);
    expect(noVisionContent).toContain(NOT_SHOWN);

    // 2 MiB budget preserves first image and drops overflowing second image in the same step.
    const bigB64 = "A".repeat(2_200_000);
    const budgetMsgs = continuing([
      [
        readImagePart(`data:image/png;base64,${bigB64}`),
        readImagePart(`data:image/png;base64,${bigB64}`),
      ],
    ]);
    const budgetBody = encodeAnthropicRequest(
      req(LIMITED, { messages: budgetMsgs, images: true, promptCache: false }),
    ).body;
    const results = (budgetBody.messages as Array<{ content: Array<{ content: unknown }> }>)[2]
      .content;
    expect(Array.isArray(results[0].content)).toBe(true);
    expect(typeof results[1].content).toBe("string");
    expect(results[1].content as string).toContain("exceed what one request can carry");
  });
});
