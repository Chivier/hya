// hya-bus process adapter (ProcessBus v2).
// Edit bundle/shared/hya-bus-process/process.ts, then run
// bun bundle/shared/hya-bus-process/sync.ts to refresh bundle assets.
import { createInterface } from "node:readline";

/** Process protocol v1 retains JSON-RPC framing. Validate business data at the endpoint. */
export type BusRequest = Record<string, unknown> & {
  method: string;
  id?: number | string;
  params?: unknown;
};

/** Multi-mount topology for a bus mount point. */
export type MountTopology = "exclusive" | "pipeline" | "fan_out";

/** Execution isolation mode for a bus mount point. */
export type ExecutionMode = "pure" | "scoped";

/** Typed contract identifier for custom `<namespace>/<operation>` bus mounts. */
export interface BusSpecWire {
  namespace: string;
  operation: string;
  major: number;
  revision: number;
  schema_sha256?: string;
}

/** Contract declaration for `MountOfferWire.contract` (`CapabilitySpecDecl`). */
export interface CapabilitySpecDecl {
  namespace: string;
  operation: string;
  major: number;
  revision?: number;
  min_revision?: number;
  schema_sha256?: string;
}

/** Wire representation of one mount exported by a ProcessBus plugin (`MountOfferWire`). */
export interface MountOfferWire {
  point: string;
  topology?: MountTopology;
  mode?: ExecutionMode;
  replaces?: string[];
  before?: string[];
  after?: string[];
  contract?: CapabilitySpecDecl;
  supports_stream?: boolean;
}

/** Matched provider returned by `bus/discover`, `bus/invoke`, and `bus/stream_open`. */
export interface BusMatchWire {
  provider: string;
  mount_point?: string;
  spec?: BusSpecWire;
}

/** Parameters for `bus/discover` (`BusDiscoverParams`). */
export interface BusDiscoverParams {
  mount_point?: string;
  accept?: BusSpecWire[];
  preferred_provider?: string;
  session?: string;
  host_capability?: string;
}

/** Result returned by `bus/discover` (`BusDiscoverResult`). */
export interface BusDiscoverResult {
  matches: BusMatchWire[];
  selected_index?: number;
}

/** Parameters for `bus/invoke` (`BusInvokeParams`). */
export interface BusInvokeParams {
  mount_point?: string;
  exact?: BusSpecWire;
  preferred_provider?: string;
  payload?: unknown;
  payload_base64?: string;
  session?: string;
  stack_cursor?: number;
  call_chain_id?: string;
  host_capability?: string;
}

/** Parameters for `bus/invoke_next` (`BusInvokeNextParams`). */
export interface BusInvokeNextParams {
  mount_point?: string;
  payload?: unknown;
  payload_base64?: string;
  session?: string;
  host_capability?: string;
}

/** Result returned by `bus/invoke` and `bus/invoke_next` (`BusInvokeResult`). */
export interface BusInvokeResult {
  served_by: BusMatchWire;
  payload?: unknown;
  payload_base64?: string;
}

/** Parameters for opening a credit-windowed `bus/stream_open` conduit (`BusStreamOpenParams`). */
export interface BusStreamOpenParams {
  stream_id?: string;
  mount_point?: string;
  exact?: BusSpecWire;
  preferred_provider?: string;
  initial_credit?: number;
  metadata?: unknown;
  session?: string;
  host_capability?: string;
}

/** One data frame carried over `bus/stream_frame` (`BusStreamFrameParams`). */
export interface BusStreamFrame {
  stream_id: string;
  seq: number;
  flags?: number;
  payload?: unknown;
  payload_base64?: string;
}

/** Error payload for a JSON-RPC or stream termination failure. */
export interface BusRpcErrorData {
  code: number;
  message: string;
  data?: unknown;
}

/** Error thrown when a host `bus/*` RPC fails. */
export class BusRpcError extends Error {
  constructor(
    public readonly code: number,
    message: string,
    public readonly data?: unknown,
  ) {
    super(message);
    this.name = "BusRpcError";
  }
}

export type BusHandler = (frame: BusRequest) => void | boolean | Promise<void | boolean>;

export interface BusHandlers {
  /** Return true to stop. Detach tasks awaiting reverse calls so the reader stays live. */
  request: BusHandler;
  /** Route replies by shape before consulting IDs. Each direction owns its ID space. */
  response?: (frame: Record<string, unknown>) => void;
  /**
   * Handle an incoming `bus/stream_open` request with a credit-windowed stream.
   * Throw or reject before accepting to refuse it. A `BusRpcError` sets the reply.
   * `stream.accept()`, the first read, send, credit grant, end or close, and a
   * normal return all accept. The host sends no frames until then.
   */
  streamOpen?: (stream: BusStream, params: BusStreamOpenParams) => void | Promise<void>;
  /** Strict endpoints report protocol errors by default. Hooks may ignore invalid input. */
  malformed?: (kind: "json" | "frame") => void;
}

/** Transport overrides for embedding or testing ProcessBus without stdio. */
export interface ProcessBusOptions {
  write?: (frame: unknown, flushed?: () => void) => void;
  flush?: (frame: unknown) => Promise<void>;
  defaultStreamCredit?: number;
}

/** Default credit window (frames) for ProcessBus v2 streams (`DEFAULT_BUS_STREAM_CREDIT_WINDOW`). */
export const DEFAULT_STREAM_CREDIT = 64;

/** Build one normalized `MountOfferWire` entry for `initialize.mounts`. */
export function mountOffer(
  point: string,
  options: {
    topology?: MountTopology;
    mode?: ExecutionMode;
    replaces?: string[];
    before?: string[];
    after?: string[];
    contract?: CapabilitySpecDecl;
    supports_stream?: boolean;
  } = {},
): MountOfferWire {
  const offer: MountOfferWire = {
    point,
    topology: options.topology ?? "exclusive",
    mode: options.mode ?? "scoped",
  };
  if (options.replaces && options.replaces.length > 0) offer.replaces = [...options.replaces];
  if (options.before && options.before.length > 0) offer.before = [...options.before];
  if (options.after && options.after.length > 0) offer.after = [...options.after];
  if (options.contract) offer.contract = { ...options.contract };
  if (options.supports_stream) offer.supports_stream = true;
  return offer;
}

/** Validate and return a list of mount offers for `initialize.mounts`. */
export function declareMounts(offers: readonly MountOfferWire[]): MountOfferWire[] {
  return offers.map((offer) => mountOffer(offer.point, offer));
}

/** Send a frame without blocking dispatch of a reverse call. */
export function sendFrame(frame: unknown, flushed?: () => void): void {
  process.stdout.write(JSON.stringify(frame) + "\n", flushed);
}

/** Wait for the write before advancing a serial stream or closing the transport. */
export function flushFrame(frame: unknown): Promise<void> {
  return new Promise((resolve, reject) => {
    process.stdout.write(JSON.stringify(frame) + "\n", (err) => err ? reject(err) : resolve());
  });
}

/**
 * Encode one `bus/stream_frame` JSON-RPC notification frame (`BusStreamFrameParams`).
 * With `end`, the frame carries no payload and means that its sender sends no more.
 */
export function streamFrame(
  streamId: string,
  seq: number,
  payload: unknown,
  options?: { flags?: number; payload_base64?: string; end?: boolean },
): Record<string, unknown> {
  const params: Record<string, unknown> = { stream_id: streamId, seq };
  if (options?.flags !== undefined) params.flags = options.flags;
  if (payload !== undefined) params.payload = payload;
  if (options?.payload_base64 !== undefined) params.payload_base64 = options.payload_base64;
  if (options?.end) params.end = true;
  return {
    jsonrpc: "2.0",
    method: "bus/stream_frame",
    params,
  };
}

/** Encode one `bus/stream_credit` JSON-RPC notification frame (`BusStreamCreditParams`). */
export function streamCredit(streamId: string, credit: number): Record<string, unknown> {
  return {
    jsonrpc: "2.0",
    method: "bus/stream_credit",
    params: { stream_id: streamId, credit },
  };
}

/** Encode one `bus/stream_close` JSON-RPC notification frame (`BusStreamCloseParams`). */
export function streamClose(streamId: string, code = 0, reason?: string): Record<string, unknown> {
  return {
    jsonrpc: "2.0",
    method: "bus/stream_close",
    params: { stream_id: streamId, code, ...(reason !== undefined ? { reason } : {}) },
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Credit-windowed bidirectional stream over ProcessBus JSON-RPC frames. */
export class BusStream implements AsyncIterable<BusStreamFrame> {
  private outboundSeq = 0;
  private availablePeerCredit: number;
  private readonly creditWaiters: Array<{ resolve: () => void; reject: (err: Error) => void }> = [];
  private readonly inboundQueue: BusStreamFrame[] = [];
  private readonly inboundWaiters: Array<{
    resolve: (result: IteratorResult<BusStreamFrame>) => void;
    reject: (err: Error) => void;
  }> = [];
  private consumedSinceReplenish = 0;
  private isClosed = false;
  private sendEnded = false;
  private endWritten = false;
  private receiveEnded = false;
  /** Sends that wait for credit. `end()` lets them go first. */
  private blockedSends = 0;
  private readonly endWaiters: Array<() => void> = [];
  private closeError: Error | null = null;

  constructor(
    public readonly streamId: string,
    public readonly initialCredit: number,
    initialPeerCredit: number,
    private readonly sendRaw: (frame: unknown) => void,
    private readonly flushRaw: (frame: unknown) => Promise<void>,
    private readonly onClosed: (streamId: string) => void,
    private readonly onAccept?: () => void,
  ) {
    this.availablePeerCredit = Math.max(0, initialPeerCredit);
  }

  /** Remaining outbound frames permitted before awaiting `bus/stream_credit`. */
  get peerCredit(): number {
    return this.availablePeerCredit;
  }

  /** Whether the stream was closed by either side, or both directions have ended. */
  get closed(): boolean {
    return this.isClosed;
  }

  /** Accept a stream the host opened. Later calls, and calls on a closed stream, do nothing. */
  accept(): void {
    if (!this.isClosed) this.onAccept?.();
  }

  /** Send one frame, respecting the remote peer's credit window. */
  async sendFrame(
    payload: unknown,
    options?: { flags?: number; payload_base64?: string },
  ): Promise<void> {
    if (this.isClosed) {
      throw this.closeError ?? new BusRpcError(-32000, `Stream ${this.streamId} is closed`);
    }
    if (this.sendEnded) {
      throw new BusRpcError(-32000, `Stream ${this.streamId} has ended its sending direction`);
    }
    this.accept();
    this.blockedSends += 1;
    try {
      while (this.availablePeerCredit <= 0) {
        await new Promise<void>((resolve, reject) => {
          if (this.isClosed) {
            reject(this.closeError ?? new BusRpcError(-32000, `Stream ${this.streamId} is closed`));
            return;
          }
          this.creditWaiters.push({ resolve, reject });
        });
      }
    } finally {
      this.blockedSends -= 1;
      if (this.blockedSends === 0) {
        for (const resolve of this.endWaiters.splice(0)) resolve();
      }
    }
    if (this.isClosed) {
      throw this.closeError ?? new BusRpcError(-32000, `Stream ${this.streamId} is closed`);
    }
    this.availablePeerCredit -= 1;
    this.outboundSeq += 1;
    await this.flushRaw(streamFrame(this.streamId, this.outboundSeq, payload, options));
  }

  /** Replenish inbound flow-control credits for the remote peer. */
  grantCredit(credit: number): void {
    if (this.isClosed || !Number.isSafeInteger(credit) || credit <= 0) return;
    this.accept();
    this.sendRaw(streamCredit(this.streamId, credit));
  }

  /**
   * End only this side's sending, after every earlier send. The peer reads to a
   * normal end and can keep sending. Needs no credit. Later calls do nothing.
   */
  async end(): Promise<void> {
    if (this.isClosed || this.sendEnded) return;
    this.accept();
    this.sendEnded = true;
    if (this.blockedSends > 0) await new Promise<void>((resolve) => this.endWaiters.push(resolve));
    if (this.isClosed) return;
    this.outboundSeq += 1;
    const flushed = this.flushRaw(streamFrame(this.streamId, this.outboundSeq, undefined, { end: true }));
    this.endWritten = true;
    this.closeWhenEnded();
    await flushed;
  }

  /** Close both directions and notify the remote peer with `bus/stream_close`. */
  async close(code = 0, reason?: string): Promise<void> {
    if (this.isClosed) return;
    this.accept();
    this.terminateLocal(code !== 0 ? new BusRpcError(code, reason ?? `Stream closed (${code})`) : null);
    await this.flushRaw(streamClose(this.streamId, code, reason));
  }

  /** @internal Deliver an inbound `bus/stream_frame` payload from the transport loop. */
  pushInbound(frame: BusStreamFrame): void {
    if (this.isClosed) return;
    if (this.receiveEnded) {
      void this.close(-32603, "Frame after the end of its direction");
      return;
    }
    const waiter = this.inboundWaiters.shift();
    if (waiter) {
      waiter.resolve({ value: frame, done: false });
      this.recordConsumed();
    } else {
      this.inboundQueue.push(frame);
    }
  }

  /** @internal Handle an inbound `end` frame. Queued frames stay readable. */
  endInbound(): void {
    if (this.isClosed || this.receiveEnded) return;
    this.receiveEnded = true;
    for (const waiter of this.inboundWaiters.splice(0)) waiter.resolve({ value: undefined, done: true });
    this.closeWhenEnded();
  }

  /** Both directions have ended, so nothing is left to close on the wire. */
  private closeWhenEnded(): void {
    if (this.endWritten && this.receiveEnded) this.terminateLocal(null);
  }

  /** @internal Apply an inbound `bus/stream_credit` grant from the remote peer. */
  applyPeerCredit(credit: number): void {
    if (this.isClosed || !Number.isSafeInteger(credit) || credit <= 0) return;
    this.availablePeerCredit += credit;
    while (this.availablePeerCredit > 0 && this.creditWaiters.length > 0) {
      this.creditWaiters.shift()?.resolve();
    }
  }

  /** @internal Handle remote `bus/stream_close` or transport EOF. */
  terminateLocal(error: Error | null): void {
    if (this.isClosed) return;
    this.isClosed = true;
    this.closeError = error;
    this.onClosed(this.streamId);
    const closedErr = error ?? new BusRpcError(-32000, `Stream ${this.streamId} closed`);
    while (this.creditWaiters.length > 0) {
      this.creditWaiters.shift()?.reject(closedErr);
    }
    while (this.inboundWaiters.length > 0) {
      const waiter = this.inboundWaiters.shift()!;
      if (error) waiter.reject(error);
      else waiter.resolve({ value: undefined, done: true });
    }
  }

  private recordConsumed(): void {
    if (this.receiveEnded) return;
    this.consumedSinceReplenish += 1;
    const threshold = Math.max(1, Math.floor(this.initialCredit / 2));
    if (this.consumedSinceReplenish >= threshold) {
      const grant = this.consumedSinceReplenish;
      this.consumedSinceReplenish = 0;
      this.grantCredit(grant);
    }
  }

  [Symbol.asyncIterator](): AsyncIterator<BusStreamFrame> {
    return {
      next: (): Promise<IteratorResult<BusStreamFrame>> => {
        this.accept();
        if (this.inboundQueue.length > 0) {
          const frame = this.inboundQueue.shift()!;
          this.recordConsumed();
          return Promise.resolve({ value: frame, done: false });
        }
        if (this.receiveEnded) return Promise.resolve({ value: undefined, done: true });
        if (this.isClosed) {
          if (this.closeError) return Promise.reject(this.closeError);
          return Promise.resolve({ value: undefined, done: true });
        }
        return new Promise((resolve, reject) => {
          this.inboundWaiters.push({ resolve, reject });
        });
      },
    };
  }
}

interface PendingBusCall {
  resolve: (result: unknown) => void;
  reject: (error: Error) => void;
}

/** One transport per process. No credentials, grants or routes are shared between bundles. */
export class ProcessBus {
  private readonly reader = createInterface({ input: process.stdin, crlfDelay: Infinity, terminal: false });
  private readonly writeRaw: (frame: unknown, flushed?: () => void) => void;
  private readonly flushRaw: (frame: unknown) => Promise<void>;
  private readonly defaultStreamCredit: number;
  private busSeq = 0;
  private streamSeq = 0;
  private readonly pendingBus = new Map<string, PendingBusCall>();
  private readonly streams = new Map<string, BusStream>();
  private hadStream = false;

  constructor(options: ProcessBusOptions = {}) {
    this.writeRaw = options.write ?? sendFrame;
    this.flushRaw = options.flush ?? flushFrame;
    this.defaultStreamCredit = options.defaultStreamCredit ?? DEFAULT_STREAM_CREDIT;
  }

  close(): void {
    this.reader.close();
    const eof = new BusRpcError(-32000, "ProcessBus transport closed");
    for (const [id, pending] of this.pendingBus) {
      this.pendingBus.delete(id);
      pending.reject(eof);
    }
    for (const stream of [...this.streams.values()]) {
      stream.terminateLocal(null);
    }
  }

  // The host does not implement the next four calls yet. They reject with -32601.

  /** Discover available bus providers matching a mount point or typed contract. */
  async discover(params: BusDiscoverParams): Promise<BusDiscoverResult> {
    return (await this.callHost("bus/discover", params)) as BusDiscoverResult;
  }

  /** Invoke a bus mount point or typed capability contract on the host. */
  async invoke(params: BusInvokeParams): Promise<BusInvokeResult> {
    return (await this.callHost("bus/invoke", params)) as BusInvokeResult;
  }

  /** Delegate to the next lower layer in an ExclusiveStack mount. */
  async invokeNext(params: BusInvokeNextParams): Promise<BusInvokeResult> {
    return (await this.callHost("bus/invoke_next", params)) as BusInvokeResult;
  }

  /** Open a credit-windowed bidirectional stream to a bus mount point or contract. */
  async openStream(params: BusStreamOpenParams): Promise<BusStream> {
    const streamId = params.stream_id ?? `bus-stream:${++this.streamSeq}`;
    const initialCredit = params.initial_credit ?? this.defaultStreamCredit;
    const reply = await this.callHost("bus/stream_open", {
      ...params,
      stream_id: streamId,
      initial_credit: initialCredit,
    });
    const peerCredit =
      isRecord(reply) && typeof reply.initial_credit === "number" && Number.isSafeInteger(reply.initial_credit)
        ? reply.initial_credit
        : initialCredit;
    const resolvedId =
      isRecord(reply) && typeof reply.stream_id === "string" && reply.stream_id.length > 0
        ? reply.stream_id
        : streamId;
    const stream = new BusStream(
      resolvedId,
      initialCredit,
      peerCredit,
      (frame) => this.writeRaw(frame),
      (frame) => this.flushRaw(frame),
      (id) => this.streams.delete(id),
    );
    this.hadStream = true;
    this.streams.set(resolvedId, stream);
    return stream;
  }

  /** Route a single parsed host reply or `bus/stream_*` control frame. Returns true if consumed. */
  dispatchBusFrame(message: Record<string, unknown>, handlers?: Pick<BusHandlers, "streamOpen">): boolean {
    if (!("method" in message)) {
      const key = typeof message.id === "string" ? message.id : null;
      if (key === null) return false;
      const pending = this.pendingBus.get(key);
      if (!pending) return false;
      this.pendingBus.delete(key);
      if ("error" in message && isRecord(message.error)) {
        const code = typeof message.error.code === "number" ? message.error.code : -32603;
        const msg = typeof message.error.message === "string" ? message.error.message : "Bus RPC failed";
        pending.reject(new BusRpcError(code, msg, message.error.data));
      } else {
        pending.resolve(message.result);
      }
      return true;
    }

    const method = message.method;
    const params = isRecord(message.params) ? message.params : null;
    if (method === "bus/stream_frame" && params && typeof params.stream_id === "string") {
      const stream = this.streams.get(params.stream_id);
      if (!stream) return false;
      if (params.end === true) {
        stream.endInbound();
        return true;
      }
      stream.pushInbound({
        stream_id: params.stream_id,
        seq: typeof params.seq === "number" ? params.seq : 0,
        ...(typeof params.flags === "number" ? { flags: params.flags } : {}),
        ...(params.payload !== undefined ? { payload: params.payload } : {}),
        ...(typeof params.payload_base64 === "string" ? { payload_base64: params.payload_base64 } : {}),
      });
      return true;
    }
    if (method === "bus/stream_credit" && params && typeof params.stream_id === "string") {
      const stream = this.streams.get(params.stream_id);
      if (!stream) return false;
      if (typeof params.credit === "number") stream.applyPeerCredit(params.credit);
      return true;
    }
    if (method === "bus/stream_close" && params && typeof params.stream_id === "string") {
      const stream = this.streams.get(params.stream_id);
      if (!stream) return false;
      const code = typeof params.code === "number" ? params.code : 0;
      const reason = typeof params.reason === "string" ? params.reason : undefined;
      stream.terminateLocal(code !== 0 ? new BusRpcError(code, reason ?? `Stream closed (${code})`) : null);
      return true;
    }
    if (method === "bus/stream_open" && handlers?.streamOpen && params && typeof params.stream_id === "string") {
      this.acceptStream(message.id, params.stream_id, params, (stream) =>
        handlers.streamOpen?.(stream, params as unknown as BusStreamOpenParams));
      return true;
    }
    return false;
  }

  /** Run a `streamOpen` handler and reply once it accepts or refuses. */
  private acceptStream(
    id: unknown,
    streamId: string,
    params: Record<string, unknown>,
    handler: (stream: BusStream) => void | Promise<void>,
  ): void {
    let decided = false;
    const reply = (outcome: { result: unknown } | { error: BusRpcErrorData }) => {
      if (decided) return;
      decided = true;
      if (id !== undefined) this.writeRaw({ jsonrpc: "2.0", id, ...outcome });
    };
    if (this.streams.has(streamId)) {
      reply({ error: { code: -32602, message: `Stream ${streamId} is already open` } });
      return;
    }
    const peerCredit =
      typeof params.initial_credit === "number" && Number.isSafeInteger(params.initial_credit)
        ? params.initial_credit
        : this.defaultStreamCredit;
    const stream = new BusStream(
      streamId,
      this.defaultStreamCredit,
      peerCredit,
      (frame) => this.writeRaw(frame),
      (frame) => this.flushRaw(frame),
      (closed) => {
        this.streams.delete(closed);
        // The host can close an open request that it no longer waits for.
        reply({ error: { code: -32000, message: `Stream ${streamId} closed before it was accepted` } });
      },
      () => reply({ result: { stream_id: streamId, initial_credit: this.defaultStreamCredit } }),
    );
    // Registered while undecided so that such a close reaches the handler.
    this.hadStream = true;
    this.streams.set(streamId, stream);
    const failed = (err: unknown) => {
      const message = err instanceof Error ? err.message : String(err);
      if (decided) {
        void stream.close(-32603, message);
        return;
      }
      const error = err instanceof BusRpcError ? err : new BusRpcError(-32603, message);
      reply({
        error: { code: error.code, message, ...(error.data !== undefined ? { data: error.data } : {}) },
      });
      stream.terminateLocal(error);
    };
    // The handler may run as long as its stream, so never await it before replying.
    try {
      Promise.resolve(handler(stream)).then(() => stream.accept(), failed);
    } catch (err) {
      failed(err);
    }
  }

  private callHost(method: string, params: unknown): Promise<unknown> {
    this.busSeq += 1;
    const id = `bus:${this.busSeq}`;
    return new Promise((resolve, reject) => {
      this.pendingBus.set(id, { resolve, reject });
      this.writeRaw({ jsonrpc: "2.0", id, method, params });
    });
  }

  async serve(handlers: BusHandlers): Promise<void> {
    try {
      for await (const line of this.reader) {
        if (!line.trim()) continue;
        let frame: unknown;
        try {
          frame = JSON.parse(line);
        } catch {
          if (handlers.malformed) handlers.malformed("json");
          else await this.flushRaw({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
          continue;
        }
        const message = isRecord(frame) ? frame : null;
        if (message && !("method" in message)) {
          // Do not leave a reverse call pending or hand a malformed error
          // (e.g. error: null) to an endpoint expecting an RPC error object.
          if (typeof message.id !== "string" && !Number.isSafeInteger(message.id)) {
            handlers.malformed?.("frame");
            continue;
          }
          const error = message.error;
          const success = "result" in message && !("error" in message);
          const failure = !("result" in message) && error !== null && typeof error === "object"
            && "code" in error && Number.isSafeInteger(error.code)
            && "message" in error && typeof error.message === "string";
          const normalized = message.jsonrpc === "2.0" && (success || failure) ? message : {
            jsonrpc: "2.0", id: message.id,
            error: { code: -32603, message: "Malformed host response" },
          };
          if (this.dispatchBusFrame(normalized)) continue;
          if (handlers.response) {
            handlers.response(normalized);
            continue;
          }
        }
        if (!message || typeof message.method !== "string") {
          if (handlers.malformed) handlers.malformed("frame");
          else await this.flushRaw({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid Request" } });
          continue;
        }
        const id = message.id;
        if (id !== undefined && typeof id !== "string" && !Number.isSafeInteger(id)) {
          if (handlers.malformed) handlers.malformed("frame");
          else await this.flushRaw({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Invalid request id" } });
          continue;
        }
        if (this.dispatchBusFrame(message, handlers)) continue;
        // The host may close, or grant credit to, a stream that has already finished here.
        if (this.hadStream && id === undefined && /^bus\/stream_(frame|credit|close)$/.test(message.method)) continue;
        if (await handlers.request(message as BusRequest)) break;
      }
    } finally {
      this.close();
    }
  }
}
