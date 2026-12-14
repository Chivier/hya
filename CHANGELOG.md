# 0.65.0

Pair a second device with a running Hya workstation, or share just the session or project you want someone to work on. Both devices need a build that supports paired access.

## Remote access

- **Pair devices without an account (#503).** Enable a relay with `hya remote enable`, then use `hya remote pair --qr --require-confirmation` to add an Owner. In a running TUI, open `/connect-remote --name studio` and paste the private invitation into the hidden field. Reconnect with `/connect-remote @studio` or return to the local backend with `/disconnect-remote`.
- **Share a session or project (#503).** Use `hya remote share --session SESSION_ID` or `--project PROJECT_ID`. Visitors can continue conversations and fork within their grant. The TUI keeps your draft in the input while a fork opens so a quick follow-up stays out of the original session. Interactive Shell and Bash are separate opt-ins. Owners can manage normal settings immediately. Changes to remote access require a separate unlock.
- **Choose your relay (#503).** Run `hya relay proxy` on your server or deploy the Cloudflare Worker. Paired connections use end-to-end encryption with hybrid X25519 and ML-KEM-768 key exchange. Device signatures use Ed25519. Keep invitations private and give the Worker registration key only to trusted workstations. See the [setup and security guide](https://github.com/chrono-foundry/hya/blob/v0.65.0/docs/advanced/daemon-and-relay.md#paired-remote-access).

## Setup and updates

- **Guided sign-in (#501).** Run `hya auth login` to choose an enabled provider, use its supported sign-in method or set up a custom API with masked key entry.
- **Installation (#500).** The website and installer are available at [hyagent.ai](https://hyagent.ai). The installer now checks the active runtime.
- **Server hot reload (#502).** Keep server handoff working when long database or temporary paths would exceed the Unix socket path limit.
