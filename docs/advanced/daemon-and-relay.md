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
  - During a Tier 2 upgrade the old server only finishes the turns it had already started, including subagents those turns spawn. The upgrade can also update installed bundles that both servers share. The old server keeps using the bundles it loaded for those turns. The next prompt for a pinned session that has gone idle moves the whole session tree to the new server and runs there, as an explicit `/reload` would. This happens even when the prompt is sent to the old server's drain address, as the TUI does while a turn is running; a session tree that is still busy returns HTTP 409 with `session_busy`. The old server exits once it has no pinned sessions left.
  - After a session moves, the old server forwards turn status (`GET …/turns/{turn}` and `POST …/turns/{turn}/wait`), cancellation, and the live session event stream for it to the new server, so a client still polling the old address sees the new server's turn.
  - ACP clients can keep using the same server address. If an editor reconnects with `session/load`, the server routes turn status, live session events, and pending permission and question requests to the process running that session. Wait for the current prompt to finish before submitting another. A competing turn returns HTTP 409 with `session_busy`.
  - If a turn still fails with `turn admission hook … is unavailable in this scope`, the server running the session loaded its bundles before they changed. Run `/reload` on the session or `hya server restart`, then retry.
  - One ACP prompt can span consecutive upgrades. ACP retries interrupted reads from the same turn and event position. It never resubmits a prompt or approval on a lost connection. If the intermediate daemon predates support for reconnecting polls, Hya waits up to 30 seconds for an inherited turn to finish before switching again. If the upgrade times out, the existing daemon keeps serving the turn. Retry the upgrade once the reply arrives.
  - An older daemon that has already closed its database writer may be unable to record a temporary permission grant. In that case, Hya applies approval to just the current tool call. You may see another prompt for a later call until you reload the session.
  - New behavior applies only to:
    1. **Newly created sessions** (`/new`, which connect directly to the new generation with zero proxy hop),
    2. **An existing session after it is interrupted (`Esc` / `/cancel`) and restarted, or, after a Tier 2 upgrade, its next prompt once the in-flight turn ends** (its next turn rebinds cleanly, and a draining server silently hands the session stream off to the new binary), or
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

### Paired remote access

Run the relay on an Internet-reachable server. The workstation needs only
outbound connectivity. It remains responsible for sessions, settings,
execution and authorization. A relay never stores messages for an offline
workstation. Both ends must run a build supporting `hya-pair://v2/`.

**On your relay server**, put the proxy behind a TLS reverse proxy that
forwards gRPC and/or WebSocket upgrades, or give it a certificate and key.
The loopback address here is for a reverse proxy on the same server.

```sh
hya relay proxy --bind 127.0.0.1:8766
```

**On the workstation**, use the public HTTPS address. Plain HTTP is
accepted only for a loopback test. The enable command starts the local
daemon if needed.

```sh
hya remote enable --provider server --url https://relay.example.org
hya remote diagnose
hya remote pair --qr --require-confirmation
```

**For a Cloudflare Worker**, deploy the Worker in `relay/cloudflare` using
its README, with a dedicated registration secret. In place of the server
enable command, run the following on the host. The Worker is a WebSocket
transport. Only the workstation needs the secret.

```sh
hya remote enable --provider cloudflare --url https://relay.example.org \
  --key-stdin < /private/path/registration.key
```

**On the receiving device**, scan the QR code with a compatible Hya
client, paste the private URL into Desktop's **Remote access** panel, or
use the hidden CLI prompt. Keep the URL out of chat logs, command arguments
and screenshots. The fragment contains the one-use credential. There is
no account or third-party identity service.

```sh
hya remote join - --name studio --label "Travel laptop"
hya remote --on studio me
hya remote attach studio
```

You can also pair without leaving the local TUI. Type
`/connect-remote --name studio`, press Enter, and paste the invitation into
the hidden **Relay link** field. The TUI shows the confirmation code while
it waits for approval. Cancel a pending connection with `/disconnect-remote`.
A session invitation opens that conversation directly.
Use `/disconnect-remote` to switch back to the local daemon, then
`/connect-remote @studio` to reconnect using the saved device. Omitting
`--name` generates a unique name, visible in `hya remote list`. The
`--transport` and `--relay-ca` flags apply only to legacy links.

With `--require-confirmation` the client displays a six-digit code and waits.
In a second terminal on the host, run `hya remote pairing INVITATION_ID`.
If the client disconnects before approval, the pending code is discarded.
The invitation can be retried until its original expiry. Recheck the new
request ID, both codes and the device label. Only if they match, run
`hya remote approve INVITATION_ID REQUEST_ID`. Otherwise cancel with
`hya remote cancel INVITATION_ID`. Without confirmation the first device
that proves possession can enroll. An invitation expires in two minutes by
default. Access survives daemon restarts until revoked or expired.

#### Share a session or project

```sh
hya remote share --session SESSION_ID --expires 4h --require-confirmation
hya remote share --project PROJECT_ID --allow-bash --expires 1d
hya remote devices
hya remote update GRANT_ID --revision 1 --allow-bash false
hya remote revoke-grant GRANT_ID
```

You can update a visitor grant while remote access is disabled. The update
increments its revision and leaves remote access off. The next
`hya remote enable` uses the updated grant.

An **owner** can use the daemon's normal sessions, tools and configuration.
Remote controls start locked. An explicit unlock protects against accidental
changes for one device session. In Desktop it lasts up to five minutes.
In the CLI, confirm a protected command with
`hya remote --on studio --unlock pair` to invite another owner. An owner
can execute code as the workstation user. Only give this role to someone
who should have that authority. Loopback-only operations such as injecting
a Worker registration secret still require the workstation.

A **visitor** can read and continue shared conversations, answer questions
and fork. Session access covers that session and forks created with that
grant. Project access includes present and future sessions in the project.
The host filters session listings, hydration, event streams and interactions
before returning results. Configuration, arbitrary bundle calls and approval
of host tool permissions are unavailable. Treat existing transcript text,
tool outputs, attachments and workspace paths as shared information.

- `--allow-shell` opens an isolated interactive terminal. `--allow-bash`
  separately permits shell turns and model-initiated Bash. Both default off.
- Command access can expose files in the working directory. Use a dedicated
  project without secrets. A restricted copy excludes symlinks, hard links,
  hidden paths, selected credentials and build folders. Limits are 128 MiB
  and 16,384 entries. It is disposable, has no network, and writes do not
  propagate to the workstation. The filtered copy cannot identify every
  possible secret. Project visitors may read eligible project files.
- Execution requires macOS `sandbox-exec` or Linux Bubblewrap with usable
  namespaces. A missing or unusable sandbox fails closed. This first
  version restricts tools to the visitor allowlist, including for prompts
  that ask a model to run a command. It does not run arbitrary host tools.

#### Reconnect and revoke

`hya remote list` shows saved targets. `forget NAME` removes the local
entry only. `revoke DEVICE_ID` withdraws all grants for that device.
`revoke-all --confirm` cancels all invitations and grants. `disable` stops
registrations without forgetting grants. Expired grants do not count as
devices or prevent a relay change. To move relays, revoke any active
grants first, then enable the new URL and pair again. A connection lost during
revocation may look like an offline workstation. Access cannot retract
data already delivered to a client.

Host credentials and CLI device keys live outside the session database in
authenticated encrypted files with separate owner-only key files. Protect
both files and their backups. Someone with access to the OS account and both
files can recover the credentials. Losing the local device key requires
revocation and re-pairing.

#### Security profile

Paired mode requires `HYA_PQ_1`. Inside Hya's authenticated Noise stream,
the client pins the end-to-end TLS certificate from the invitation, requires
TLS 1.3 with X25519MLKEM768 and AES-256-GCM, and signs a fresh challenge
bound to that TLS session. This protects recorded traffic with hybrid key
exchange. Authentication still uses classical signatures. The relay can see
addresses, routing IDs, timing, size and connection lifetimes, and it can
drop traffic. It has no endpoint keys. See the
[SDK guide](../developers/protocol-and-sdk.md#paired-devices) for integration.

#### Existing bearer links

The remaining `hya relay` and `hya attach` examples describe the original
bearer-link protocol. A `hya://` link conveys broad access and has no paired
device identity or hybrid TLS requirement. Paired clients never fall back to
it. Do not distribute legacy links for a scoped share.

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
