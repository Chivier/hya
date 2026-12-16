export interface Timers { setTimeout(fn: () => void, ms: number): unknown; clearTimeout(id: unknown): void; now(): number }
const realTimers: Timers = { setTimeout: (fn, ms) => setTimeout(fn, ms), clearTimeout: (id) => clearTimeout(id as ReturnType<typeof setTimeout>), now: () => Date.now() }
export function createDebounce(fn: () => void, opts: { wait: number; maxWait?: number; timers?: Timers }) {
  const t = opts.timers ?? realTimers; let timer: unknown, firstAt: number | undefined
  const run = () => { timer = undefined; firstAt = undefined; fn() }
  return { schedule() { const now = t.now(); firstAt ??= now; if (timer !== undefined) t.clearTimeout(timer); timer = t.setTimeout(run, Math.max(0, Math.min(opts.wait, firstAt + (opts.maxWait ?? Infinity) - now))) }, cancel() { if (timer !== undefined) t.clearTimeout(timer); timer = undefined; firstAt = undefined } }
}
