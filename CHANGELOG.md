# 0.66.6

## Sessions and command-line execution

- **Resume the right session (#574, #575).** `hya exec --continue` now searches every page of daemon sessions. Local runs only resume sessions from the current working directory.
- **Report failed runs (#573, #577).** Hya stops before dispatching tools from a failed model round. When a provider reports a final error, `hya exec` writes the finish events and exits with a nonzero status.
- **Keep session history consistent (#570, #578, #579, #580).** Deleting a session waits for its background jobs and their final writes. Resolve a pending revert before starting manual compaction. Forks retain eligible messages after compaction and reject unfinished assistant replies.
- **Keep prompts with their session (#572, #581).** Switching sessions no longer sends a pending prompt or shell command to another conversation. Reopening an active session keeps its queued input. The terminal recognizes a completed reply even when the request to start the turn returns late or the event stream missed the reply.

## Storage and native bundles

- **Reduce memory use during session writes (#576).** Hya appends events to SQLite in bounded batches and reuses projection state when possible. Bundle discovery also tolerates staging directories that disappear during a scan.
- **Check native writes before commit (#582).** Hya checks that a reply fits after applying usage prices and accepts prepared events only from the dispatcher that authorized them.
- **Update Rust integrations (#582).** The SDK now includes `hya-domain`. Hya can build bundles from both SDK layouts. Native ABI v3 stays at `3.0.0`. Rust embedders should move `hya_engine::tool_loader` imports to `hya_native_v3_loader::tool_loader` and use `PendingInteraction` and `InteractionResponse` from `hya_tools::tool::host_runtime` for the two interaction methods.
