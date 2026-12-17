# 0.67.0

## Sessions and editor integrations

- **Wait for the final reply (#586).** ACP prompts and server-backed `hya exec` runs now stay open while finite background jobs and subagents finish and report back. Cancelling an ACP prompt stops that work. Long-running services do not delay the reply. Run `hya server restart` to pick up this behavior on an older daemon.
- **Keep editors in sync (#595, #596, #597).** Editors sharing a session receive each other's messages and tool updates. Deleting a session cancels its running prompt first. If another turn is waiting for a permission or an answer, ACP returns `-32010` (session busy) so you can answer in the original client and retry.
- **Show only usable commands (#593, #594).** ACP hides built-in TUI-only commands and rejects them before contacting the model. Project and user commands with the same names still work. When a daemon rejects an MCP server, ACP returns the daemon's error message.
- **Keep sessions usable across upgrades (#587).** A draining server finishes active turns with the bundles it loaded. The next prompt moves an idle session tree to the new server. Clients still connected to the old address can follow or cancel the new turn.
- **Keep pagination and run hooks consistent (#584, #585).** Renaming a session preserves its place in creation order. Reading a directory across pages no longer skips entries. Headless start and end hooks run once per invocation.

## Rust embedding and native bundles

- **Choose the components you need (#598).** Embed `hya-engine` with your own session store, run `hya-app` without a transport, or attach `hya-server` to an existing application without starting a daemon or opening SQLite. See the [embedding examples](https://github.com/chrono-foundry/hya/blob/da52c7ba91595e6efe76bbbe7ce9dae477c65fa8/docs/developers/contributing.md#replacing-host-components).
- **Update direct Rust imports (#598).** The unpublished `hya-tools` and `hya-native-v3-loader` crates have been removed. Use `hya-tool-runtime` for tool contracts, `hya-builtins` for built-in tools, `hya-native-v3-host` for the loader, and `hya-native-v3-transport` for the shared transport.
- **Upgrade Hya before using SDK layout 3 (#598).** The standalone Rust SDK now includes `hya-protojson` and `hya-proto-build`. This host also accepts layouts 1 and 2. Native ABI v3 remains at `3.0.0`.
