// Loaded through the adapter's normal extension path. Each initialization
// takes ownership of one handler, so no process-global promise is needed.
let next: (() => Promise<void>) | undefined

export function holdNextCall(execute: () => Promise<void>) {
  next = execute
}

export default {
  id: "pending",
  server() {
    const execute = next
    next = undefined
    if (!execute) throw new Error("missing pending tool")
    return { tool: {
      held: { description: "held", execute },
      quick: { description: "quick", execute: () => "quick" },
    } }
  },
}
