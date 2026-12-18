import { ProcessBus, flushFrame } from "../hya-bus";
import { dispatch } from "./provider";

/** Stdout is exclusively NDJSON JSON-RPC; diagnostics belong on stderr. */
export async function serve(): Promise<void> {
  await new ProcessBus().serve({
    async request(message) {
      const result = dispatch(message);
      if (result.frame !== undefined) await flushFrame(result.frame);
      return result.shutdown;
    },
  });
}

if (import.meta.main) {
  serve().catch((error: unknown) => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  });
}
