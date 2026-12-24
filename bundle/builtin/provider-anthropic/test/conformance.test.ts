import { describe, expect, test } from "bun:test";
import { randomUUID } from "node:crypto";
import { AnthropicStreamDecoder, invalidToolArguments } from "../src/decoder";
import { bareModelId, sameModelId } from "../src/media";
import {
  anthropicBudget,
  anthropicEffort,
  encodeAnthropicRequest,
} from "../src/transport_messages";
import {
  type Message,
  type Part,
  ProviderError,
  type ProviderEvent,
  type ProviderStreamStartParams,
  type ReasoningEffort,
} from "../src/types";

const SESSION = "hysec_0123456789abcdefghij";
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function baseReq(
  model: string,
  overrides: Partial<ProviderStreamStartParams> = {},
): ProviderStreamStartParams {
  return {
    stream_id: randomUUID(),
    kind: "anthropic",
    provider_id: "anthropic",
    base_url: "https://api.anthropic.com/v1",
    credential: { token: "test-key", account_id: null },
    session: SESSION,
    message: randomUUID(),
    model,
    system: null,
    messages: [
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "hi" }],
      },
    ],
    tools: [],
    temperature: null,
    max_output_tokens: null,
    output_limit: null,
    reasoning_effort: null,
    images: false,
    prompt_cache: false,
    headers: {},
    ...overrides,
  };
}

function decodeFrames(frames: string[], reasoningEffort?: ReasoningEffort): ProviderEvent[] {
  const decoder = new AnthropicStreamDecoder({
    session: SESSION,
    message: randomUUID(),
    reasoningEffort,
    onWarn: () => {},
  });
  const out: ProviderEvent[] = [];
  for (const frame of frames) {
    out.push(...decoder.push(frame));
  }
  out.push(...decoder.finish());
  return out;
}

function summarize(events: ProviderEvent[]): string[] {
  return events.map((e) => {
    switch (e.type) {
      case "text_start":
        return "text_start";
      case "text_delta":
        return `text_delta:${e.delta}`;
      case "text_end":
        return "text_end";
      case "reasoning_start":
        return "reasoning_start";
      case "reasoning_delta":
        return `reasoning_delta:${e.delta}`;
      case "reasoning_end":
        return "reasoning_end";
      case "tool_input_start":
        return `tool_start:${e.name}`;
      case "tool_input_delta":
        return "tool_input_delta";
      case "tool_call_requested":
        return `tool_call:${e.name}:${JSON.stringify(e.input)}`;
      case "message_finished":
        return `finish:${e.finish}`;
    }
  });
}

function assistantToolReq(input: unknown): ProviderStreamStartParams {
  return baseReq("claude-sonnet-4", {
    messages: [
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "go" }],
      },
      {
        role: "assistant",
        id: randomUUID(),
        agent: "build",
        model: "claude-sonnet-4",
        parts: [
          { type: "text", id: randomUUID(), text: "calling tool" },
          {
            type: "tool",
            id: randomUUID(),
            call_id: randomUUID(),
            name: "read",
            state: {
              phase: "completed",
              input,
              output: "ok",
              time_ms: 1,
            },
          },
        ],
      },
    ],
  });
}

describe("Anthropic conformance (ported from Rust conformance.rs)", () => {
  test("meets canonical decoding contract for text, tools, UUIDs, and usage", () => {
    const textEvents = decodeFrames([
      `{"type":"message_start","message":{}}`,
      `{"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello world"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"end_turn"}}`,
      `{"type":"message_stop"}`,
    ]);
    expect(summarize(textEvents)).toEqual([
      "text_start",
      "text_delta:Hello world",
      "text_end",
      "finish:stop",
    ]);
    expect(textEvents[0].type === "text_start" && UUID_RE.test(textEvents[0].part)).toBe(true);

    const toolEvents = decodeFrames([
      `{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"read"}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"path\\""}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":":\\"/tmp/a\\"}"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"tool_use"}}`,
      `{"type":"message_stop"}`,
    ]);
    expect(summarize(toolEvents)).toEqual([
      "tool_start:read",
      "tool_input_delta",
      "tool_input_delta",
      `tool_call:read:{"path":"/tmp/a"}`,
      "finish:tool_calls",
    ]);
    const toolReq = toolEvents.find((e) => e.type === "tool_call_requested");
    expect(toolReq?.type).toBe("tool_call_requested");
    if (toolReq?.type === "tool_call_requested") {
      expect(UUID_RE.test(toolReq.part)).toBe(true);
      expect(UUID_RE.test(toolReq.call)).toBe(true);
      expect(toolReq.provider_data).toEqual({ call_id: "t1" });
    }

    const usageEvents = decodeFrames([
      `{"type":"message_start","message":{"usage":{"input_tokens":13,"cache_creation_input_tokens":7,"cache_read_input_tokens":5}}}`,
      `{"type":"content_block_start","index":0,"content_block":{"type":"text"}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}`,
      `{"type":"message_stop"}`,
    ]);
    const finished = usageEvents.find((e) => e.type === "message_finished");
    expect(finished?.type).toBe("message_finished");
    if (finished?.type === "message_finished") {
      expect(finished.tokens).toEqual({
        input: 13,
        output: 4,
        reasoning: 0,
        cache_read: 5,
        cache_write: 7,
        reasoning_unknown: true,
      });
    }
  });

  test("thinking signature deltas, redacted thinking, multi-step replay, legacy swap, compaction, and upstream tool ids", () => {
    const warnings: string[] = [];
    const decoder = new AnthropicStreamDecoder({
      session: SESSION,
      message: randomUUID(),
      onWarn: (m) => warnings.push(m),
    });
    const frames = [
      `{"type":"message_start","message":{"id":"msg_1","model":"claude-opus-4-7","usage":{"input_tokens":10,"output_tokens":1},"input_transformations":[{"type":"thinking","action":"removed","reason":"prefix_mismatch"}]}}`,
      `{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_1"}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"_2"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque"}}`,
      `{"type":"content_block_stop","index":1}`,
      `{"type":"content_block_start","index":2,"content_block":{"type":"text"}}`,
      `{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"42"}}`,
      `{"type":"content_block_stop","index":2}`,
      `{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}`,
      `{"type":"message_stop"}`,
    ];
    const decoded: ProviderEvent[] = [];
    for (const f of frames) decoded.push(...decoder.push(f));
    decoded.push(...decoder.finish());

    expect(warnings.length).toBe(1);
    expect(warnings[0]).toContain("prefix_mismatch");
    expect(summarize(decoded)).toEqual([
      "reasoning_start",
      "reasoning_delta:plan",
      "reasoning_end",
      "reasoning_start",
      "reasoning_end",
      "text_start",
      "text_delta:42",
      "text_end",
      "finish:stop",
    ]);
    const rdata = decoded
      .filter((e): e is Extract<ProviderEvent, { type: "reasoning_end" }> => e.type === "reasoning_end")
      .map((e) => e.provider_data);
    expect(rdata).toEqual([
      { type: "thinking", signature: "sig_1_2" },
      { type: "redacted_thinking", data: "opaque" },
    ]);

    // Multi-step signed + redacted replay, omitting unsigned reasoning.
    const steps = assistantToolReq({ step: 1 });
    const firstAsst = steps.messages[1] as Extract<Message, { role: "assistant" }>;
    const secondAsst: Extract<Message, { role: "assistant" }> = structuredClone(firstAsst);
    firstAsst.parts.unshift(
      { type: "reasoning", id: randomUUID(), text: "first", provider_data: { type: "thinking", signature: "s1" } },
      { type: "reasoning", id: randomUUID(), text: "unsigned" },
    );
    secondAsst.parts.unshift(
      { type: "reasoning", id: randomUUID(), text: "second", provider_data: { type: "thinking", signature: "s2" } },
      { type: "reasoning", id: randomUUID(), text: "", provider_data: { type: "redacted_thinking", data: "opaque" } },
    );
    steps.messages.push(secondAsst);
    const encodedMsgs = encodeAnthropicRequest(steps).body.messages as Array<{ role: string; content: Array<Record<string, unknown>> }>;
    expect(encodedMsgs.filter((m) => m.role === "assistant").length).toBe(2);
    expect(encodedMsgs[1].content[0].signature).toBe("s1");
    expect(encodedMsgs[1].content[1].type).toBe("text");
    expect(encodedMsgs[1].content[2].type).toBe("tool_use");
    expect(encodedMsgs[3].content[0].signature).toBe("s2");
    expect(encodedMsgs[3].content[1].type).toBe("redacted_thinking");

    // Legacy swapped tool+text order places text before tool_use and ends with user tool_result.
    const swapped = assistantToolReq({});
    const asst = swapped.messages[1] as Extract<Message, { role: "assistant" }>;
    [asst.parts[0], asst.parts[1]] = [asst.parts[1], asst.parts[0]];
    const sm = encodeAnthropicRequest(swapped).body.messages as Array<{ role: string; content: Array<Record<string, unknown>> }>;
    expect(sm.length).toBe(3);
    expect(sm[1].content[0].type).toBe("text");
    expect(sm[1].content[1].type).toBe("tool_use");
    expect(sm[2].role).toBe("user");

    // Mid-conversation Message::System (compaction) stays in messages, not system prefix.
    const sysReq = baseReq("claude-sonnet-4", {
      system: "cached agent prefix",
      messages: [
        { role: "system", id: randomUUID(), content: "HYA_COMPACTED_CONTEXT\nearlier work: edited lib.rs" },
        { role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "carry on" }] },
      ],
    });
    const sysBody = encodeAnthropicRequest(sysReq).body;
    expect(sysBody.system).toBe("cached agent prefix");
    const serialized = JSON.stringify(sysBody.messages);
    expect(serialized).toContain("HYA_COMPACTED_CONTEXT");
    expect(serialized).toContain("earlier work: edited lib.rs");

    // Upstream tool_use id preserved on same model, stripped across models.
    const toolEvs = decodeFrames([
      `{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_01ABC","name":"read"}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"path\\":\\"a\\"}"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"tool_use"}}`,
      `{"type":"message_stop"}`,
    ]);
    const callEv = toolEvs.find((e): e is Extract<ProviderEvent, { type: "tool_call_requested" }> => e.type === "tool_call_requested")!;
    expect(callEv.provider_data).toEqual({ call_id: "toolu_01ABC" });

    const makeIdReq = (served: string, target: string) =>
      baseReq(target, {
        messages: [
          { role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "read a" }] },
          {
            role: "assistant",
            id: randomUUID(),
            agent: "build",
            model: served,
            parts: [
              {
                type: "tool",
                id: callEv.part,
                call_id: callEv.call,
                name: "read",
                state: { phase: "completed", input: { path: "a" }, output: "hello", time_ms: 1 },
                provider_data: callEv.provider_data,
              },
            ],
            finish: "tool_calls",
          },
        ],
      });

    const sameId = encodeAnthropicRequest(makeIdReq("claude-sonnet-4-5", "anthropic/claude-sonnet-4-5#high")).body
      .messages as Array<{ content: Array<Record<string, unknown>> }>;
    expect(sameId[1].content[0].id).toBe("toolu_01ABC");
    expect(sameId[2].content[0].tool_use_id).toBe("toolu_01ABC");

    const crossId = encodeAnthropicRequest(makeIdReq("claude-sonnet-4-5", "claude-opus-4-6")).body
      .messages as Array<{ content: Array<Record<string, unknown>> }>;
    expect(crossId[1].content[0].id).toBe(callEv.call);
    expect(crossId[2].content[0].tool_use_id).toBe(callEv.call);
  });

  test("adaptive thinking, block_binding, trailing harness notices, and legacy gating", () => {
    const userMsg: Message = {
      role: "user",
      id: randomUUID(),
      parts: [{ type: "text", id: randomUUID(), text: "hi" }],
    };

    for (const modelId of [
      "claude-sonnet-4-6",
      "claude-opus-4-7",
      "claude-sonnet-4-8-20260901",
      "claude-opus-5-5",
    ]) {
      const body = encodeAnthropicRequest(
        baseReq(modelId, { messages: [userMsg], reasoning_effort: "xhigh" }),
      ).body;
      expect(body.thinking).toEqual({ type: "adaptive", display: "summarized" });
      expect(body.output_config).toEqual({ effort: "xhigh" });
      expect(body.max_tokens as number).toBeGreaterThanOrEqual(16_384);
    }

    const turn2Messages: Message[] = [
      userMsg,
      {
        role: "assistant",
        id: randomUUID(),
        agent: "build",
        model: "claude-opus-4-7",
        parts: [
          {
            type: "reasoning",
            id: randomUUID(),
            text: "still in current turn",
            provider_data: { type: "thinking", thinking: "still in current turn", signature: "sig_keep" },
          },
          {
            type: "reasoning",
            id: randomUUID(),
            text: "",
            provider_data: { type: "redacted_thinking", data: "opaque_redacted_blob" },
          },
          {
            type: "tool",
            id: randomUUID(),
            call_id: randomUUID(),
            name: "bash",
            state: { phase: "completed", input: { command: "echo hi" }, output: "ok", time_ms: 1 },
            provider_data: { call_id: "toolu_upstream_1" },
          },
        ],
        finish: "tool_calls",
      },
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "HEADLESS RUN — clock: 360s of 3600s used, 3240s left." }],
      },
      {
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text: "[hya] Reasoning replay notice: dropped" }],
      },
    ];

    const sameEncoded = encodeAnthropicRequest(
      baseReq("claude-opus-4-7", { messages: turn2Messages, reasoning_effort: "high" }),
    );
    expect(sameEncoded.body.thinking).toEqual({
      type: "adaptive",
      display: "summarized",
      block_binding: { prefix_mismatch_behavior: "drop_block" },
    });
    expect(sameEncoded.body.output_config).toEqual({ effort: "high" });
    expect(sameEncoded.headers["anthropic-beta"]).toContain("thinking-binding-controls-2026-08-01");
    const sameMsgs = sameEncoded.body.messages as Array<{ content: Array<Record<string, unknown>> }>;
    expect(sameMsgs.length).toBe(3);
    expect(sameMsgs[1].content[0].signature).toBe("sig_keep");
    expect(sameMsgs[1].content[1].type).toBe("redacted_thinking");
    expect(sameMsgs[1].content[2].id).toBe("toolu_upstream_1");

    // Cross-model switch strips prior thinking & upstream tool id and omits block_binding.
    const switched = encodeAnthropicRequest(
      baseReq("claude-sonnet-4-6", { messages: turn2Messages, reasoning_effort: "high" }),
    );
    const swAsst = (switched.body.messages as Array<{ content: Array<Record<string, unknown>> }>)[1].content;
    expect(swAsst.length).toBe(1);
    expect(swAsst[0].type).toBe("tool_use");
    expect(swAsst[0].id).not.toBe("toolu_upstream_1");
    expect((switched.body.thinking as Record<string, unknown>).block_binding).toBeUndefined();
    expect(switched.headers["anthropic-beta"]).toBeUndefined();

    // Legacy Claude <= 4.5 and non-Claude keep enabled+budget_tokens, no output_config/block_binding.
    for (const legacyModel of ["claude-sonnet-4-5-20250929", "claude-3-7-sonnet-20250219", "glm-5.3-flash"]) {
      const legacyMsgs = structuredClone(turn2Messages);
      (legacyMsgs[1] as Extract<Message, { role: "assistant" }>).model = legacyModel;
      const body = encodeAnthropicRequest(
        baseReq(legacyModel, { messages: legacyMsgs, reasoning_effort: "high" }),
      ).body;
      expect((body.thinking as Record<string, unknown>).type).toBe("enabled");
      expect(typeof (body.thinking as Record<string, unknown>).budget_tokens).toBe("number");
      expect((body.thinking as Record<string, unknown>).block_binding).toBeUndefined();
      expect(body.output_config).toBeUndefined();
    }
  });

  test("reasoning budgets and effort labels match Rust exactly", () => {
    expect(anthropicBudget("high")).toBe(16000);
    expect(anthropicBudget("max")).toBe(31999);
    expect(anthropicBudget("minimal")).toBeUndefined();
    expect(anthropicBudget("off")).toBeUndefined();

    expect(anthropicEffort("off")).toBeUndefined();
    expect(anthropicEffort("none")).toBeUndefined();
    expect(anthropicEffort("minimal")).toBe("minimal");
    expect(anthropicEffort("low")).toBe("low");
    expect(anthropicEffort("medium")).toBe("medium");
    expect(anthropicEffort("high")).toBe("high");
    expect(anthropicEffort("xhigh")).toBe("xhigh");
    expect(anthropicEffort("max")).toBe("max");

    for (const unsupported of ["ultra", "persistent", "presist"] as const) {
      expect(() => anthropicBudget(unsupported as ReasoningEffort)).toThrow(
        /Anthropic does not support/,
      );
      expect(() => anthropicEffort(unsupported as ReasoningEffort)).toThrow(
        /Anthropic does not support/,
      );
      for (const model of ["claude-opus-4-7", "claude-3-7-sonnet-20250219"]) {
        try {
          encodeAnthropicRequest(
            baseReq(model, {
              messages: [{ role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "hi" }] }],
              reasoning_effort: unsupported as ReasoningEffort,
            }),
          );
          throw new Error(`expected ${model} + ${unsupported} to fail`);
        } catch (err) {
          expect(err).toBeInstanceOf(ProviderError);
          expect((err as ProviderError).kind).toBe("incompatible");
        }
      }
    }

    // Explicit `"none"` / `"off"` disables adaptive thinking on Claude 4.6 while keeping temperature.
    for (const offEffort of ["none", "off"] as const) {
      const disabledBody = encodeAnthropicRequest(
        baseReq("claude-opus-4-6", {
          messages: [{ role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "hi" }] }],
          reasoning_effort: offEffort,
          temperature: 0.3,
        }),
      ).body;
      expect(disabledBody.thinking).toEqual({ type: "disabled" });
      expect(disabledBody.output_config).toBeUndefined();
      expect(disabledBody.temperature).toBe(0.3);
    }

    // `"none"` follows Anthropic's per-model table: `disabled` where it is accepted, no field where
    // it is a 400. Claude 4.7 and later take no custom temperature either way.
    const say = [{ role: "user" as const, id: randomUUID(), parts: [{ type: "text" as const, id: randomUUID(), text: "hi" }] }];
    const none = (model: string, extra: Partial<ProviderStreamStartParams> = {}) =>
      encodeAnthropicRequest(
        baseReq(model, { messages: say, reasoning_effort: "none", temperature: 0.3, ...extra }),
      ).body;
    for (const model of ["claude-opus-4-7", "claude-opus-4-8", "claude-opus-5", "claude-sonnet-5", "claude-haiku-5-5"]) {
      expect(none(model).thinking).toEqual({ type: "disabled" });
      expect(none(model).temperature).toBeUndefined();
    }
    for (const model of [
      "claude-opus-5-5",
      "claude-opus-5-6",
      "claude-sonnet-5-5",
      "claude-sonnet-5-6",
      "claude-fable-5",
      "claude-fable-5-2",
      "claude-mythos-5-1",
    ]) {
      expect(none(model).thinking).toBeUndefined();
      expect(none(model).temperature).toBeUndefined();
      // `enabled` with a token budget is a 400 for all of them.
      const high = none(model, { reasoning_effort: "high" });
      expect(high.thinking).toEqual({ type: "adaptive", display: "summarized" });
      expect(high.output_config).toEqual({ effort: "high" });
    }
    expect(none("claude-mythos-preview").thinking).toBeUndefined();

    // Thinking stays on where it cannot be disabled, so its blocks are still replayed.
    const thought = (model: string) =>
      JSON.stringify(
        none(model, {
          messages: [
            ...say,
            {
              role: "assistant",
              id: randomUUID(),
              agent: "build",
              model,
              parts: [
                { type: "reasoning", id: randomUUID(), text: "why", provider_data: { type: "thinking", signature: "sig" } },
                { type: "text", id: randomUUID(), text: "ok" },
              ],
            },
          ] as Message[],
        }).messages,
      ).includes('"sig"');
    expect(thought("claude-opus-5-5")).toBe(true);
    expect(thought("claude-opus-5")).toBe(false);

    // Legacy non-thinking Claude < 3.7 models allow `"none"` / `"off"` and reject active efforts.
    for (const nonThinking of [
      "claude-3-5-sonnet-20241022",
      "claude-3-opus-20240229",
      "claude-2.1",
      "claude-instant-1.2",
    ]) {
      const okOff = encodeAnthropicRequest(
        baseReq(nonThinking, {
          messages: [{ role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "hi" }] }],
          reasoning_effort: "none",
        }),
      );
      expect(okOff.body.thinking).toBeUndefined();

      // `minimal` never sent these models a thinking parameter, so it stays accepted.
      const okMinimal = encodeAnthropicRequest(baseReq(nonThinking, { messages: say, reasoning_effort: "minimal" }));
      expect(okMinimal.body.thinking).toBeUndefined();

      expect(() =>
        encodeAnthropicRequest(
          baseReq(nonThinking, {
            messages: [{ role: "user", id: randomUUID(), parts: [{ type: "text", id: randomUUID(), text: "hi" }] }],
            reasoning_effort: "high",
          }),
        ),
      ).toThrow(/does not support `high` reasoning effort/);
    }
  });

  test("null tool inputs become {}, structured tool errors serialize as JSON, and image blocks encode", () => {
    const nullInputBody = encodeAnthropicRequest(assistantToolReq(null)).body;
    const msgs = nullInputBody.messages as Array<{ content: Array<Record<string, unknown>> }>;
    expect(msgs[1].content[1].input).toEqual({});

    const structured = {
      error: { type: "unknown", message: "Tool execution interrupted" },
      content: [],
      structured: {},
    };
    const errReq = baseReq("test-model", {
      messages: [
        {
          role: "assistant",
          id: randomUUID(),
          agent: "build",
          model: "test-model",
          parts: [
            {
              type: "tool",
              id: randomUUID(),
              call_id: randomUUID(),
              name: "bash",
              state: {
                phase: "error",
                input: { command: "sleep 10" },
                message: "denied",
                value: structured,
              },
            },
          ],
        },
      ],
    });
    const errBody = encodeAnthropicRequest(errReq).body;
    const errMsgs = errBody.messages as Array<{ content: Array<Record<string, unknown>> }>;
    const lastResult = errMsgs[errMsgs.length - 1].content[0];
    expect(lastResult.content).toBe(JSON.stringify(structured));
    expect(lastResult.is_error).toBe(true);

    // Image content encodes as base64 image block.
    const imgReq = baseReq("image-model", {
      messages: [
        {
          role: "user",
          id: randomUUID(),
          parts: [
            { type: "text", id: randomUUID(), text: "inspect" },
            {
              type: "media",
              id: randomUUID(),
              media_type: "image/png",
              data: "data:image/png;base64,aGVsbG8=",
              filename: "pixel.png",
            },
          ],
        },
      ],
    });
    expect((encodeAnthropicRequest(imgReq).body.messages as Array<{ content: unknown }>)[0].content).toEqual([
      { type: "text", text: "inspect" },
      { type: "image", source: { type: "base64", media_type: "image/png", data: "aGVsbG8=" } },
    ]);
  });

  test("invalid tool argument JSON is recorded as invalid_json_arguments marker and replayed as object", () => {
    for (const [args, stop, expectedFinish] of [
      [`{"command":"ec`, "max_tokens", "length"],
      [`{"ops":[]}}`, "tool_use", "tool_calls"],
    ] as const) {
      const events = decodeFrames([
        `{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}`,
        `{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":${JSON.stringify(args)}}}`,
        `{"type":"content_block_stop","index":0}`,
        `{"type":"message_delta","delta":{"stop_reason":"${stop}"}}`,
        `{"type":"message_stop"}`,
      ]);
      const callEv = events.find((e): e is Extract<ProviderEvent, { type: "tool_call_requested" }> => e.type === "tool_call_requested")!;
      const finEv = events.find((e): e is Extract<ProviderEvent, { type: "message_finished" }> => e.type === "message_finished")!;
      expect(invalidToolArguments(callEv.input)).toBeDefined();
      expect(finEv.finish).toBe(expectedFinish);

      const replay = assistantToolReq(callEv.input);
      const encoded = encodeAnthropicRequest(replay).body.messages as Array<{
        content: Array<Record<string, unknown>>;
      }>;
      expect(encoded[1].content[1].input).toEqual(callEv.input);
    }

    // Empty tool arguments fail decode in Messages mode.
    expect(() =>
      decodeFrames([
        `{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash"}}`,
        `{"type":"content_block_stop","index":0}`,
        `{"type":"message_delta","delta":{"stop_reason":"tool_use"}}`,
        `{"type":"message_stop"}`,
      ]),
    ).toThrow(/arguments/);
  });

  test("signed thinking from earlier turns is sent to Claude only with drop_block", () => {
    const thinking = (signature: string): Part => ({
      type: "reasoning",
      id: randomUUID(),
      text: "t",
      provider_data: { type: "thinking", signature },
    });
    const encode = (model: string, effort?: ProviderStreamStartParams["reasoning_effort"]) => {
      const user = (text: string): Message => ({
        role: "user",
        id: randomUUID(),
        parts: [{ type: "text", id: randomUUID(), text }],
      });
      const assistant = (signature: string): Message => ({
        role: "assistant",
        id: randomUUID(),
        agent: "build",
        model,
        parts: [thinking(signature), { type: "text", id: randomUUID(), text: "ok" }],
      });
      const { body, headers } = encodeAnthropicRequest(
        baseReq(model, {
          messages: [user("q1"), assistant("old"), user("q2"), assistant("current"), user("[hya] Goal checkpoint: go")],
          reasoning_effort: effort,
        }),
      );
      const sent = JSON.stringify(body.messages);
      return {
        thinking: body.thinking,
        effort: body.output_config,
        beta: headers["anthropic-beta"] as string | undefined,
        signatures: ["old", "current"].filter((s) => sent.includes(`"signature":"${s}"`)),
      };
    };

    // These models think without being asked, so naming that default changes nothing else.
    for (const [model, effort] of [
      ["claude-opus-5-6", undefined],
      ["claude-opus-5-6", "off"],
      ["claude-haiku-5-5", undefined],
    ] as const) {
      expect(encode(model, effort)).toEqual({
        thinking: { type: "adaptive", block_binding: { prefix_mismatch_behavior: "drop_block" } },
        effort: undefined,
        beta: "thinking-binding-controls-2026-08-01",
        signatures: ["old", "current"],
      });
    }
    // Disabled thinking rejects the control, and older models would start thinking.
    expect(encode("claude-haiku-5-5", "off")).toMatchObject({ thinking: { type: "disabled" }, signatures: [] });
    for (const model of ["claude-opus-4-8", "claude-sonnet-4-5", "claude-latest"]) {
      expect(encode(model)).toEqual({
        thinking: undefined,
        effort: undefined,
        beta: undefined,
        signatures: ["current"],
      });
    }
  });

  test("the wire model keeps its pinned version", () => {
    for (const [model, wire] of [
      ["claude-sonnet-4-5@20250929", "claude-sonnet-4-5@20250929"],
      ["anthropic/claude-sonnet-4-6@default#high", "claude-sonnet-4-6@default"],
      ["openrouter/anthropic/claude-sonnet-4-6@preset/pin#high", "claude-sonnet-4-6@preset/pin"],
      ["workers-ai/@cf/qwen/qwq-32b", "qwq-32b"],
    ]) {
      expect(encodeAnthropicRequest(baseReq(model)).body.model).toBe(wire);
    }
    expect(bareModelId("anthropic/claude-sonnet-4-5@20250929")).toBe("claude-sonnet-4-5");
    expect(bareModelId("workers-ai/@cf/qwen/qwq-32b")).toBe("qwq-32b");
  });

  test("encoder replays signed reasoning across all turns and strips preset suffixes in bareModelId", () => {
    expect(bareModelId("deepseek/deepseek-v4.1-flash-1017@preset/dpsk-pin")).toBe(
      "deepseek-v4.1-flash-1017",
    );
    expect(
      sameModelId(
        "openrouter/anthropic/claude-sonnet-4-6@preset/pin#high",
        "anthropic/claude-sonnet-4-6@preset/pin",
      ),
    ).toBe(true);
    const user = (text: string): Message => ({
      role: "user",
      id: randomUUID(),
      parts: [{ type: "text", id: randomUUID(), text }],
    });
    const assistant = (parts: Part[]): Message => ({
      role: "assistant",
      id: randomUUID(),
      agent: "build",
      model: "test/model",
      parts,
    });
    const reasoning = (text: string, signed: boolean): Part => ({
      type: "reasoning",
      id: randomUUID(),
      text,
      ...(signed ? { provider_data: { type: "thinking", signature: "sig" } } : {}),
    });

    const messages: Message[] = [
      user("q1"),
      assistant([reasoning("o".repeat(40), true)]),
      user("q2"),
      assistant([reasoning("c".repeat(40), true), reasoning("u".repeat(40), false)]),
    ];
    const body = encodeAnthropicRequest(
      baseReq("test/model", { messages, max_output_tokens: 64 }),
    ).body;
    const emitted = (body.messages as Array<{ content: Array<Record<string, unknown>> }>)
      .flatMap((m) => (Array.isArray(m.content) ? m.content : []))
      .filter((b) => b.type === "thinking")
      .map((b) => b.thinking);
    expect(emitted).toEqual(["o".repeat(40), "c".repeat(40)]);
  });
});

describe("decoder stop_reason → finish mapping", () => {
  const finished = (events: ProviderEvent[]) =>
    events.filter((e): e is Extract<ProviderEvent, { type: "message_finished" }> => e.type === "message_finished");

  test("stop_reason refusal with streamed text finishes as refusal and keeps the text", () => {
    const events = decodeFrames([
      `{"type":"message_start","message":{"usage":{"input_tokens":5}}}`,
      `{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I can't help with that."}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":7}}`,
      `{"type":"message_stop"}`,
    ]);
    expect(events.map((e) => e.type)).toEqual(["text_start", "text_delta", "text_end", "message_finished"]);
    expect(events[1]).toMatchObject({ delta: "I can't help with that." });
    const fin = finished(events);
    expect(fin).toHaveLength(1);
    expect(fin[0].finish).toBe("refusal");
  });

  test("stop_reason refusal without text finishes as refusal", () => {
    const events = decodeFrames([
      `{"type":"message_start","message":{"usage":{"input_tokens":5}}}`,
      `{"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}`,
      `{"type":"message_stop"}`,
    ]);
    expect(events.map((e) => e.type)).toEqual(["message_finished"]);
    expect(finished(events)[0].finish).toBe("refusal");
  });

  test("tool_use and max_tokens mappings are unchanged", () => {
    const toolEvents = decodeFrames([
      `{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\\"command\\":\\"ls\\"}"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"tool_use"}}`,
      `{"type":"message_stop"}`,
    ]);
    expect(finished(toolEvents)[0].finish).toBe("tool_calls");

    const lengthEvents = decodeFrames([
      `{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}`,
      `{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"truncated"}}`,
      `{"type":"content_block_stop","index":0}`,
      `{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}`,
      `{"type":"message_stop"}`,
    ]);
    expect(finished(lengthEvents)[0].finish).toBe("length");
  });
});
