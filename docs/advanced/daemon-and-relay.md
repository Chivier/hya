# Background Server & Remote Relay

Hya keeps your sessions running in a local background server. Connect another device through a relay to work on the same machine without opening inbound ports on the workstation.

| What you want to do | Where to start |
| --- | --- |
| Check a local server or read its logs | [Manage the daemon](#1-managing-the-local-persistent-daemon-hya-server) |
| Apply configuration or update the binary | [Reload or upgrade](#online-hot-reload-and-zero-interruption-upgrades) |
| Use your workstation from another device | [Set up paired access](#paired-remote-access) |
| Give someone access to one conversation | [Share a session or project](#share-a-session-or-project) |
| Remove a lost device | [Revoke paired access](#reconnect-and-revoke) or [rotate a legacy link](#3-rotating-relay-keys--everyday-operations) |

## 1. Managing the local persistent daemon (`hya server`)

Running `hya` starts or reuses the daemon for your active profile. Closing the TUI leaves it running so background work can finish. Your next launch reconnects to the same daemon.

<div class="docs-tabs" data-label="Local daemon operations">

<div id="daemon-status" data-tab="Status">

Check the current daemon's URL, process ID, version, database path, and relay state.

```sh
hya server status
```

To see running daemons across all profiles, use the following command.

```sh
hya server list
```

</div>

<div id="daemon-logs" data-tab="Logs">

Show the most recent 200 lines of `<db>.server.log` and follow new entries. Press **Ctrl+C** to stop following the log.

```sh
hya server logs -n 200 -f
```

</div>

<div id="daemon-lifecycle" data-tab="Start and stop">

Start the detached daemon without opening the TUI. Add `--json` for scripts.

```sh
hya server start
```

To stop it, let active turns drain for up to 45 seconds. Use `--force` only if you intend to terminate the process after the timeout.

```sh
hya server stop
```

</div>

</div>

<details class="guide-detail">
<summary>Where profiles store sessions and control sockets</summary>

Each [profile](profiles-and-bundles.md#one-server-and-session-history-per-profile) has a separate database.

| Profile | Session database |
| --- | --- |
| `default` | `~/.local/state/hya/sessions.db` |
| `--profile <name>` | `~/.local/state/hya/profiles/<name>/sessions.db` |

On Unix, the daemon normally places its control socket beside the database. If that path is too long, Hya uses a per-user directory under a short, absolute `XDG_RUNTIME_DIR` or the system temporary directory. If the resulting socket path is still too long, Hya uses `/tmp/hya-ctl-<uid>/`. Keep `XDG_RUNTIME_DIR` and `TMPDIR` consistent between server and upgrade commands so they locate the same socket.

</details>

### Online hot-reload and zero-interruption upgrades

Choose the operation that matches what changed. Check `/status` in the TUI for the current generation, server instance, and update progress.

<div class="docs-tabs" data-label="Apply server changes">

<div id="server-reload" data-tab="Reload">

Use a reload after changing configuration, providers, MCP, hooks, or bundles. Hya publishes a new runtime generation in the same process and keeps existing connections open.

```sh
hya server reload
```

In the TUI, `/reload server` reloads the server. Use `/reload` to move the current session to the new generation. Adding `--force` cancels an active turn first.

</div>

<div id="server-upgrade" data-tab="Upgrade">

Hand the listening sockets and database writer to an updated binary while the old process finishes active turns.

```sh
hya server upgrade
```

Use `--exe <PATH>` to specify the executable. `hya update` and `/update apply` also use this handoff. New sessions use the updated runtime immediately.

</div>

<div id="server-restart" data-tab="Restart">

Restart the daemon when you need a fresh process. Hya drains active turns and reconnects open TUIs.

```sh
hya server restart
```

If you see `turn admission hook … is unavailable in this scope` after a bundle change, try `/reload` in the affected session or restart the daemon, then retry.

</div>

</div>

<details class="guide-detail">
<summary>When existing sessions and subagents switch versions</summary>

An active turn and any subagents it starts keep using the loaded runtime, even if installed bundles change. After a binary upgrade, the next prompt for an idle session moves its entire tree to the new server. A busy tree returns HTTP `409` with `session_busy`.

The old server forwards turn status, waits, cancellation, and live events after the move. It exits when no pinned sessions remain. Starting a new session with `/new` or interrupting and restarting a session also picks up the new generation.

An explicit `/reload` in the TUI rebinds the session via `POST /v2/sessions/{session}/reload`, reloads changed TUI extensions in-process, or triggers an exit-75 update reload that refreshes `hya-tui-web` static assets via `SIGHUP` without disconnecting active browser tabs and `execv`s the launcher into the new `current/bin/hya` on the same PID and TTY.

While an in-app `/update apply` or `/update rollback` runs, or when a newer generation is waiting, the TUI displays a non-intrusive one-line footer banner and reports generation, instance, and update progress in `/status`.

</details>

<details class="guide-detail">
<summary>How ACP editors reconnect during upgrades</summary>

- ACP clients can keep using the same server address. If an editor reconnects with `session/load`, the server routes turn status, live session events, and pending permission and question requests to the process running that session. Wait for the current prompt to finish before submitting another. A competing turn returns HTTP 409 with `session_busy`.
- One ACP prompt can span consecutive upgrades. ACP retries interrupted reads from the same turn and event position. It never resubmits a prompt or approval on a lost connection. If the intermediate daemon predates support for reconnecting polls, Hya waits up to 30 seconds for an inherited turn to finish before switching again. If the upgrade times out, the existing daemon keeps serving the turn. Retry the upgrade once the reply arrives.
- An older daemon that has already closed its database writer may be unable to record a temporary permission grant. In that case, Hya applies approval to just the current tool call. You may see another prompt for a later call until you reload the session.

</details>

<details class="guide-detail">
<summary>Runtime generations, rollback, and release cleanup</summary>

- **Tier 1 (`hya server reload`, live bundle changes, or `/reload server`)** publishes a new immutable runtime generation (`config.toml`, providers, MCP, hooks, and stateful/stateless `.hyabundle` runtimes including native ABI v3 `cdylib`s) in-process without dropping connections.
- **Tier 2 (`hya server upgrade [--exe <PATH>]`, `hya update`, or `/update apply`)** stages the new release into an immutable directory (`<prefix>/lib/hya/releases/<ver>-<digest>/`), freezes old-generation watchers briefly while committing bundle metadata, negotiates handoff protocol capabilities and SQLite schema migration compatibility (`OnlineAdditive` vs `BreakingRequiresDrain`), hands off listening sockets (`SCM_RIGHTS`) and SQLite write ownership to the new binary, and only then atomically flips `<prefix>/lib/hya/current` and `previous`. If a multi-profile upgrade fails partway, already-switched daemons roll back via a reverse Tier 2 handoff rather than forcing a disruptive restart.
- **Immutable release isolation & lease-gated GC**:
  - Each running daemon and frontend holds a shared OS `flock` lease on its own `releases/<id>/.lease` and shared `runtimes/*/.lease`, keeping old binaries, adapters, and `@hya/tui-sdk` assets completely intact while draining.
  - Once a draining daemon finishes its last pinned session (`DrainComplete`) and exits, the kernel releases its lease automatically and unreferenced releases older than `current` and `previous` are garbage-collected.

</details>

### Custom host/port binding and isolated instances

A database lock prevents two servers from owning the same session history. Choose a different database if you need an independent server.

<div class="docs-tabs" data-label="Server binding">

<div id="server-detached" data-tab="Detached">

`hya server start` chooses an available loopback port (`127.0.0.1:0`). Hya records the URL and PID in a discovery file beside the database. Use `hya server status` to find the address.

For a local reverse proxy or LAN hostname, repeat `--allow-host <HOST>` for each additional Host header the daemon should accept.

</div>

<div id="server-foreground" data-tab="Foreground">

For a service manager, container, or SDK client, run HTTP, SSE, WebSocket, and `hya.v2` gRPC on a fixed loopback port.

```sh
hya server run --bind 127.0.0.1:8080
```

<details class="guide-detail">
<summary>Reverse-proxy hostname and in-memory alternatives</summary>

Allow a specific proxy Host header.

```sh
hya server run --bind 127.0.0.1:8080 --allow-host hya.internal
```

To run with an in-memory database instead, use this alternative.

```sh
hya server run --bind 127.0.0.1:9090 --ephemeral
```

</details>

</div>

<div id="server-database" data-tab="Separate DB">

Use the same `--db` path for each command that targets the second daemon.

```sh
hya --db ~/.local/state/hya/staging.db server start
hya --db ~/.local/state/hya/staging.db server status
```

</div>

</div>

## 2. Remote workstation access over the encrypted relay

### Paired remote access

The relay routes traffic while your workstation handles sessions, settings, tools, and permissions. Both devices need a build supporting `hya-pair://v2/`. Keep the workstation online because the relay does not queue messages.

**1. Choose a relay.** Replace `https://relay.example.org` with your public HTTPS address. Plain HTTP works only for loopback tests.

<div class="docs-tabs" data-label="Paired relay provider">

<div id="paired-server" data-tab="Relay server">

On the **relay server**, run the proxy behind a TLS reverse proxy on the same host. Forward gRPC or WebSocket upgrades. For direct TLS, see [proxy configuration](#step-1-run-hya-relay-proxy-on-a-reachable-host).

```sh
hya relay proxy --bind 127.0.0.1:8766
```

On the **workstation**, enable remote access. Hya starts the local daemon if needed.

```sh
hya remote enable --provider server --url https://relay.example.org
```

</div>

<div id="paired-worker" data-tab="Cloudflare Worker">

Deploy the Worker using the README in `relay/cloudflare`. Configure a dedicated registration secret. The Worker uses WebSockets.

On the **workstation**, read the registration key from a private file. The receiving device does not need this key.

```sh
hya remote enable --provider cloudflare --url https://relay.example.org \
  --key-stdin < /private/path/registration.key
```

</div>

</div>

**2. Check the connection on the workstation.** Run an encrypted round trip through a temporary room before issuing an invitation.

```sh
hya remote diagnose
```

#### Share a session or project

**3. Choose the access level on the workstation.** An owner can execute code as the workstation user. For collaboration, limit visitors to the session or project they need. Shared transcripts, tool results, attachments, and workspace paths may contain sensitive information.

<div class="docs-tabs" data-label="Invitation scope">

<div id="invite-owner" data-tab="Owner">

Pair a device you control for access to normal sessions, tools, and configuration. This command displays a private QR code and requires confirmation.

```sh
hya remote pair --qr --require-confirmation
```

<details class="guide-detail">
<summary>Unlock protected owner operations</summary>

Remote controls start locked. Desktop unlock lasts up to five minutes for one device session. In the CLI, `hya remote --on studio --unlock pair` confirms a protected operation to invite another owner. Injecting a Worker registration secret still requires the workstation.

</details>

</div>

<div id="invite-session" data-tab="Session">

Replace `SESSION_ID` with the conversation to share. This visitor can read and continue that conversation, answer questions, and fork it. The grant also covers forks created through it and expires in four hours.

```sh
hya remote share --session SESSION_ID --expires 4h --require-confirmation
```

</div>

<div id="invite-project" data-tab="Project">

Replace `PROJECT_ID` with the project to share. The visitor can access its current and future sessions and may read eligible project files. This example grants access for one day.

```sh
hya remote share --project PROJECT_ID --expires 1d --require-confirmation
```

</div>

</div>

**Keep the invitation private.** The URL fragment contains a one-use credential. Keep it out of command arguments, chat logs, and screenshots. Invitations expire after two minutes by default. A grant without an explicit expiry survives daemon restarts until revoked.

<details class="guide-detail">
<summary>Visitor permissions, shell access, and sandbox limits</summary>

Visitors cannot change configuration, call arbitrary bundles, or approve host tool permissions. The host filters listings, session data, events, and interactions before sending them.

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

</details>

**4. Join from the receiving device.** Use the invitation before it expires. The examples below save the workstation as `studio`.

<div class="docs-tabs" data-label="Receiving device">

<div id="join-cli" data-tab="Terminal">

Run the following command, then paste the private invitation at the hidden prompt. Leave this terminal open while you approve the request on the workstation.

```sh
hya remote join - --name studio --label "Travel laptop"
```

</div>

<div id="join-tui" data-tab="In Hya">

In the local TUI, enter this command and paste the invitation into the hidden **Relay link** field.

```text
/connect-remote --name studio
```

A session invitation opens the shared conversation after approval. Use `/disconnect-remote` to cancel a pending connection or return to the local daemon. If you omit `--name`, Hya generates a unique name.

</div>

<div id="join-desktop" data-tab="Desktop">

Paste the private invitation into the **Remote access** panel, or scan the QR code with a compatible Hya client. Leave the six-digit confirmation code visible while you check the request on the workstation.

</div>

</div>

**5. Confirm on the workstation.** In a second terminal, replace `INVITATION_ID` with the ID from the invitation. Inspect the pending request.

```sh
hya remote pairing INVITATION_ID
```

Compare the six-digit codes on both devices and check the device label. **Approve only if they match.** Use the current request ID returned by the inspection command.

```sh
hya remote approve INVITATION_ID REQUEST_ID
```

If the details differ, cancel with `hya remote cancel INVITATION_ID`. If the client disconnects, its pending code is discarded. You can retry before the original expiry. Check the new request ID and codes again. Without `--require-confirmation`, the first device that proves possession can enroll.

#### Reconnect and revoke

On the receiving device, check the grant and open the saved workstation. Replace `studio` with the name shown by `hya remote list`. In the TUI, reconnect with `/connect-remote @studio`.

```sh
hya remote --on studio me
hya remote attach studio
```

| Where | Command | Effect |
| --- | --- | --- |
| Client | `hya remote forget NAME` | Remove the local entry only. The workstation grant remains valid. |
| Workstation | `hya remote devices` | Inspect devices, grants, IDs, and revisions. |
| Workstation | `hya remote revoke-grant GRANT_ID` | Withdraw one grant. |
| Workstation | `hya remote revoke DEVICE_ID` | Withdraw every grant for a device. |
| Workstation | `hya remote disable` | Stop registrations while retaining grants. |
| Workstation | `hya remote revoke-all --confirm` | Cancel all paired grants and pending invitations. |

Revocation cannot retract data already delivered. A connection lost during revocation can look like an offline workstation.

<details class="guide-detail">
<summary>Update a visitor grant or change relays</summary>

Use `hya remote devices` to find the current grant revision. This example disables Bash for a grant at revision 1 and interrupts its current connections.

```sh
hya remote update GRANT_ID --revision 1 --allow-bash false
```

You can update a visitor grant while remote access is disabled. The update
increments its revision and leaves remote access off. The next
`hya remote enable` uses the updated grant.

To change relays, revoke active grants first, enable the new URL, then pair again. Expired grants do not count as devices or block a relay change.

</details>

#### Security profile

Host credentials and CLI device keys live outside the session database in
authenticated encrypted files with separate owner-only key files. Protect
both files and their backups. Someone with access to the OS account and both
files can recover the credentials. Losing the local device key requires
revocation and re-pairing.

<details class="guide-detail">
<summary>Paired connection protocol and relay visibility</summary>

Paired mode requires `HYA_PQ_1`. Inside Hya's authenticated Noise stream,
the client pins the end-to-end TLS certificate from the invitation, requires
TLS 1.3 with X25519MLKEM768 and AES-256-GCM, and signs a fresh challenge
bound to that TLS session. This protects recorded traffic with hybrid key
exchange. Authentication still uses classical signatures. The relay can see
addresses, routing IDs, timing, size and connection lifetimes, and it can
drop traffic. It has no endpoint keys. See the
[SDK guide](../developers/protocol-and-sdk.md#paired-devices) for integration.

</details>

#### Existing bearer links

The following steps apply only to existing `hya://` bearer links. **Anyone with a link can run tools as the workstation user.** These links have no paired device identity or hybrid TLS requirement. Paired clients never fall back to this protocol. Use [paired access](#paired-remote-access) for a scoped share.

```mermaid
flowchart LR
  Laptop["Laptop<br/>(hya attach -)"] <-->|"Noise_NKpsk0<br/>end-to-end encrypted"| Proxy["Relay Proxy<br/>(hya relay proxy)"]
  Proxy <-->|"Outbound tunnel<br/>(no inbound ports)"| Workstation["Workstation<br/>(hya server start --relay)"]
```

### How `Noise_NKpsk0` keeps the relay blind

The relay forwards encrypted traffic between the client and workstation. The workstation initiates the outbound tunnel, so it needs no inbound port.

<details class="guide-detail">
<summary>How a legacy link authenticates the workstation</summary>

The proxy routes opaque frames between a registered room and its clients. The workstation creates a keypair and a random pre-shared key (PSK). The private link carries the workstation's public key and the PSK.

The client performs the `Noise_NKpsk0` handshake with the workstation through the proxy. The proxy does not receive the endpoint keys.

</details>

### Step 1: Run `hya relay proxy` on a reachable host

Choose where TLS terminates. Replace the example hostnames and certificate paths with your own.

<div class="docs-tabs" data-label="Relay TLS configuration">

<div id="proxy-loopback" data-tab="Reverse proxy">

When the TLS reverse proxy runs on the same host, bind the relay to loopback. Forward HTTP/2 gRPC and WebSocket upgrades.

```sh
hya relay proxy --bind 127.0.0.1:8766
```

</div>

<div id="proxy-tls" data-tab="Direct TLS">

Provide a PEM certificate chain and private key to the relay process.

```sh
hya relay proxy \
  --bind 0.0.0.0:8766 \
  --tls-cert /etc/ssl/relay/fullchain.pem \
  --tls-key /etc/ssl/relay/privkey.pem
```

</div>

</div>

Check the public endpoint before connecting the workstation.

```sh
hya relay doctor https://relay.example.org
```

### Step 2: Attach your workstation daemon to the relay

On the workstation where your files and tools live, choose the command that matches the daemon's current state.

<div class="docs-tabs" data-label="Legacy daemon connection">

<div id="relay-existing" data-tab="Already running">

Connect without restarting the daemon.

```sh
hya relay connect https://relay.example.org
```

</div>

<div id="relay-start" data-tab="Start a daemon">

Start the local daemon and connect to the relay.

```sh
hya server start --relay https://relay.example.org
```

</div>

</div>

The command prints a secret `hya://` link. Store it in a password manager. Avoid putting it in command arguments or shell history.

### Step 3: Connect from your laptop (`hya attach`)

Paste the link at the hidden prompt.

```sh
hya attach -
```

`hya attach` opens an encrypted local loopback bridge and launches your local TUI and browser WebUI (`http://127.0.0.1:3250`, customizable with `--web-port <PORT>`) directly against the remote workstation. You can also switch an already-open local TUI session to a remote machine with `/connect-remote`, and return to your local daemon with `/disconnect-remote`.

<details class="guide-detail">
<summary>Environment variables and headless bridges</summary>

For automation, supply `HYA_RELAY_LINK` through your environment. Hya consumes and clears the variable at startup. A link passed directly as an argument can appear in process listings.

To expose a local HTTP bridge for a script or `hya.v2` client without launching the TUI, run the following command.

```sh
hya relay bridge - --json
```

The output includes the loopback URL and the required `x-hya-bridge-token` header. Keep this output private. The `--transport` and `--relay-ca` options for `/connect-remote` apply only to legacy links.

</details>

## 3. Rotating relay keys & everyday operations

If a legacy link is exposed or a laptop holding it is lost, rotate the key on the **workstation**. This immediately invalidates previous links and prints a new secret. For paired devices, [revoke the device grant](#reconnect-and-revoke) instead.

```sh
hya relay rotate
```

| Command | Purpose |
| --- | --- |
| `hya relay status [--json]` | Show connection state, room ID, redacted link, and open stream count |
| `hya relay link [--json]` | Print the active `hya://` secret link again |
| `hya relay rotate [--json]` | Generate a fresh PSK, **immediately revoking** all previously shared links, and print the new link |
| `hya relay disconnect` | Close the outbound tunnel and stop accepting remote relay connections |
| `hya relay doctor <url>` | Probe TLS, gRPC, and WebSocket relay bindings (`--ca <PEM>` for private CAs) |

<details class="guide-detail">
<summary>Use a temporary legacy credential</summary>

Add `--relay-ephemeral` when starting a daemon with `hya server start --relay`, or `--ephemeral` when connecting with `hya relay connect`. This prevents key reuse across daemon restarts.

</details>

See the [CLI Reference](../reference/cli.md) for full `hya relay proxy` rate-limiting and room-cap flags, and [Protocol & SDK](../developers/protocol-and-sdk.md) for building custom clients against `hya server`.
