# Background Server & Remote Relay

Hya decouples its execution engine from the terminal window in front of you:

1. **A persistent local daemon (`hya server`)** owns your session database so turns keep running when you close your terminal and new `hya` windows open instantaneously.
2. **A blind, end-to-end encrypted relay (`hya relay`)** lets your laptop's TUI and WebUI drive a remote workstation or cloud VM from anywhere—without opening inbound firewall ports on the workstation or exposing plaintext traffic to the relay host.

---

## 1. Managing the local persistent daemon (`hya server`)

When you run `hya` in a terminal, it automatically starts (or reuses) a detached background daemon tied to the active profile's database: `~/.local/state/hya/sessions.db` for the `default` profile and `~/.local/state/hya/profiles/<name>/sessions.db` for `hya --profile <name>` (see [One server per profile](profiles-and-bundles.md#one-server-and-session-history-per-profile)). Quitting the TUI leaves the daemon running so background subagents finish cleanly and your next launch attaches immediately.

Use `hya server` to inspect, control, or restart that daemon:

```sh
hya server status               # Show URL, PID, version, database path, and relay state
hya server list                 # Show the running daemon of every configuration profile
hya server start                # Start the detached daemon in the background (--json for scripts)
hya server logs -n 200 -f       # Tail the daemon log (<db>.server.log)
hya server reload               # Tier 1: hot-reload config, providers, MCP, and bundles in-process
hya server upgrade              # Tier 2: hand off listeners to an updated hya binary without interrupting turns
hya server restart              # Drain active turns, restart cleanly, and reconnect open TUIs
hya server stop                 # Drain active turns (up to 45s) and stop (--force to SIGKILL after timeout)
```

### Online hot-reload and zero-interruption upgrades

On Unix, the daemon normally places its control socket beside the database. If that path is too long, Hya uses a per-user directory under a short, absolute `XDG_RUNTIME_DIR` or the system temporary directory. If the resulting socket path is still too long, Hya uses `/tmp/hya-ctl-<uid>/`. Keep `XDG_RUNTIME_DIR` and `TMPDIR` consistent between server and upgrade commands so they locate the same socket.

Hya supports two-tier online hot-reload with strict **session generation isolation**:

- **Tier 1 (`hya server reload`, live bundle changes, or `/reload server`)** publishes a new immutable runtime generation (`config.toml`, providers, MCP, hooks, and stateful/stateless `.hyabundle` runtimes including native ABI v3 `cdylib`s) in-process without dropping connections.
- **Tier 2 (`hya server upgrade [--exe <PATH>]`, `hya update`, or `/update apply`)** stages the new release into an immutable directory (`<prefix>/lib/hya/releases/<ver>-<digest>/`), freezes old-generation watchers briefly while committing bundle metadata, negotiates handoff protocol capabilities and SQLite schema migration compatibility (`OnlineAdditive` vs `BreakingRequiresDrain`), hands off listening sockets (`SCM_RIGHTS`) and SQLite write ownership to the new binary, and only then atomically flips `<prefix>/lib/hya/current` and `previous`. If a multi-profile upgrade fails partway, already-switched daemons roll back via a reverse Tier 2 handoff rather than forcing a disruptive restart.
- **Immutable release isolation & lease-gated GC**:
  - Each running daemon and frontend holds a shared OS `flock` lease on its own `releases/<id>/.lease` and shared `runtimes/*/.lease`, keeping old binaries, adapters, and `@hya/tui-sdk` assets completely intact while draining.
  - Once a draining daemon finishes its last pinned session (`DrainComplete`) and exits, the kernel releases its lease automatically and unreferenced releases older than `current` and `previous` are garbage-collected.
- **Strict generation isolation & full-stack frontend reload**:
  - Currently running sessions stay pinned to their old generation (and old server process during Tier 2 upgrades) — **including any subagents they spawn after the update**.
  - New behavior applies only to:
    1. **Newly created sessions** (`/new`, which connect directly to the new generation with zero proxy hop),
    2. **An existing session after it is interrupted (`Esc` / `/cancel`) and restarted** (its next turn rebinds cleanly, and a draining server silently hands the session stream off to the new binary), or
    3. **An explicit `/reload` in the TUI** (rebinds the session via `POST /v2/sessions/{session}/reload`, reloads changed TUI extensions in-process, or triggers an exit-75 update reload that refreshes `hya-tui-web` static assets via `SIGHUP` without disconnecting active browser tabs and `execv`s the launcher into the new `current/bin/hya` on the same PID and TTY; pass `/reload --force` to cancel an active turn first).
  - While an in-app `/update apply` or `/update rollback` runs, or when a newer generation is waiting, the TUI displays a non-intrusive one-line footer banner and reports generation, instance, and update progress in `/status`.

### Custom host/port binding and isolated instances

- **Detached daemon (`hya server start`):** Binds to an ephemeral loopback port (`127.0.0.1:0`) and records its URL and PID in a discovery file next to the database. Pass `--allow-host <HOST>` (repeatable) when fronting the daemon with a local reverse proxy or LAN hostname so Hya's `Host`-header guard accepts requests for that name.
- **Foreground server (`hya server run`):** Ideal for `systemd` units, containers, or custom SDK integrations where you want an explicit address and foreground lifecycle:

```sh
# Bind HTTP/SSE/WebSocket and hya.v2 gRPC on a fixed port
hya server run --bind 127.0.0.1:8080

# Allow an explicit reverse-proxy Host header or run entirely in memory
hya server run --bind 127.0.0.1:8080 --allow-host hya.internal
hya server run --bind 127.0.0.1:9090 --ephemeral
```

- **Separate database instances (`--db`):** Each SQLite database has an OS file lock so two servers can never corrupt the same history. To run a second, completely independent daemon on the same machine, point `--db` at another path:

```sh
hya --db ~/.local/state/hya/staging.db server start
hya --db ~/.local/state/hya/staging.db server status
```

---

## 2. Remote workstation access over the encrypted relay

When your repositories, GPUs, or Docker environments live on a desktop or cloud workstation behind NAT, Hya's relay connects your laptop directly to that workstation's daemon without port forwarding or VPN setup.

```mermaid
flowchart LR
  Laptop["Laptop<br/>(hya attach -)"] <-->|"Noise_NKpsk0<br/>end-to-end encrypted"| Proxy["Relay Proxy<br/>(hya relay proxy)"]
  Proxy <-->|"Outbound tunnel<br/>(no inbound ports)"| Workstation["Workstation<br/>(hya server start --relay)"]
```

### How `Noise_NKpsk0` keeps the relay blind

- **Zero trust in the proxy:** `hya relay proxy` is a stateless rendezvous router. It holds no private keys, stores nothing on disk, and only splices opaque ciphertext frames between a registered room and authorized clients.
- **Authenticated encryption + pre-shared secret:** When your workstation connects to the relay, it generates a server keypair and a random pre-shared key (PSK), encoding both into a `hya://...` link. Clients handshake with the workstation—not the proxy—using `Noise_NKpsk0`, authenticating the workstation's public key while mixing in the PSK so nobody without the link (including the relay operator) can even complete a handshake.

### Step 1: Run `hya relay proxy` on a reachable host

On any publicly reachable VM, VPS, or reverse-proxied host, start the stateless relay proxy:

```sh
# Listen on port 8766 behind Caddy, nginx, or Cloudflare Tunnel
hya relay proxy --bind 0.0.0.0:8766

# Or terminate TLS directly with PEM certificates
hya relay proxy \
  --bind 0.0.0.0:8766 \
  --tls-cert /etc/ssl/relay/fullchain.pem \
  --tls-key /etc/ssl/relay/privkey.pem
```

Verify that HTTP/2 gRPC and WebSocket streaming work cleanly through your reverse proxy or firewall before attaching a workstation:

```sh
hya relay doctor https://relay.example.com
```

### Step 2: Attach your workstation daemon to the relay

On the workstation where your code and tools live, start the daemon with `--relay` (or attach an already-running daemon live with `hya relay connect`):

```sh
# Start the workstation daemon and dial out to the relay
hya server start --relay https://relay.example.com

# Or connect an already-running local daemon without restarting it
hya relay connect https://relay.example.com
```

The command prints a secret **`hya://...` link** once. Store it in your password manager.

> [!CAUTION]
> **Protect `hya://` links like SSH private keys.**
> Anyone with the link can attach to your workstation daemon and run tools under your user account. Prefer `hya attach -` (hidden stdin prompt) or `HYA_RELAY_LINK` over pasting a `hya://` URL directly into command-line arguments where shared-host `ps` listings can see it.

### Step 3: Connect from your laptop (`hya attach`)

On your laptop, run `hya attach -` and paste the link at the hidden prompt:

```sh
# Recommended: prompt for the hya:// link without echoing it or exposing it in ps
hya attach -

# Alternative: pass via environment variable (consumed and cleared on startup)
HYA_RELAY_LINK="hya://..." hya attach
```

*(Passing `hya attach "hya://..."` directly also works on a single-user laptop, though Hya prints a reminder that command-line arguments appear in process listings.)*

`hya attach` opens an encrypted local loopback bridge and launches your local TUI and browser WebUI (`http://127.0.0.1:3250`, customizable with `--web-port <PORT>`) directly against the remote workstation. You can also switch an already-open local TUI session to a remote machine with `/connect-remote`, and return to your local daemon with `/disconnect-remote`.

Need a headless HTTP loopback bridge for scripts or custom `hya.v2` SDK clients without launching the TUI? Run `hya relay bridge - --json`, which prints the local `127.0.0.1` URL and required `x-hya-bridge-token` header.

---

## 3. Rotating relay keys & everyday operations

Run these commands on the **workstation** to inspect, rotate, or sever remote access:

| Command | Purpose |
| --- | --- |
| `hya relay status [--json]` | Show connection state, room ID, redacted link, and open stream count |
| `hya relay link [--json]` | Print the active `hya://` secret link again |
| `hya relay rotate [--json]` | Generate a fresh PSK, **immediately revoking** all previously shared links, and print the new link |
| `hya relay disconnect` | Close the outbound tunnel and stop accepting remote relay connections |
| `hya relay doctor <url>` | Probe TLS, gRPC, and WebSocket relay bindings (`--ca <PEM>` for private CAs) |

If a laptop is lost or a link is accidentally exposed, run `hya relay rotate` on the workstation right away:

```sh
hya relay rotate
```

For temporary sessions where the key should never be reused across daemon restarts, start or connect with `--relay-ephemeral` (on `hya server start --relay ... --relay-ephemeral` or `hya relay connect ... --ephemeral`) so every connection mints a single-session credential.

See the [CLI Reference](../reference/cli.md) for full `hya relay proxy` rate-limiting and room-cap flags, and [Protocol & SDK](../developers/protocol-and-sdk.md) for building custom clients against `hya server`.
