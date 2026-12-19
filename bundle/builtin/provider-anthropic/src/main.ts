import { ProcessBus, flushFrame } from "../../../shared/hya-bus-process/process";
import { ProviderRpcServer, type RpcServerOptions } from "./rpc";

const CONCURRENT_METHODS = new Set([
  "provider/models",
  "provider/oauth_exchange",
  "provider/oauth_refresh",
]);

/** Stdout is exclusively NDJSON JSON-RPC 2.0; all diagnostics go to stderr. */
export async function serve(opts?: Pick<RpcServerOptions, "oauthOpts">): Promise<void> {
  const server = new ProviderRpcServer({ ...opts, write: flushFrame });
  const bus = new ProcessBus();

  const requests = new Set<Promise<void>>();
  let stopping = false;
  const onSignal = () => {
    stopping = true;
    server.shutdownAll();
    bus.close();
  };
  process.on("SIGTERM", onSignal);
  process.on("SIGINT", onSignal);

  try {
    await bus.serve({
      async request(parsed) {
        if (stopping) return true;
        if (CONCURRENT_METHODS.has(parsed.method)) {
          const task = server.handleMessage(parsed)
            .then(() => {})
            .catch((err: unknown) => {
              console.error("Concurrent RPC failed", err);
              process.exitCode = 1;
              onSignal();
            })
            .finally(() => requests.delete(task));
          requests.add(task);
          return;
        }
        if (await server.handleMessage(parsed)) stopping = true;
        return stopping;
      },
    });
    // A piped client can close stdin while still waiting for its responses.
    if (!stopping) await Promise.all(requests);
  } finally {
    process.off("SIGTERM", onSignal);
    process.off("SIGINT", onSignal);
    server.shutdownAll();
    await Promise.all(requests);
    await server.flush();
  }
}

if (import.meta.main) {
  serve().catch((err: unknown) => {
    console.error(err instanceof Error ? err.stack || err.message : String(err));
    process.exitCode = 1;
  });
}
