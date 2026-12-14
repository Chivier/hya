# Hya relay on Cloudflare Workers

This deployment routes the paired Hya protocol over WebSockets. One Durable
Object owns one opaque room. The host registers an Ed25519 public key and
proves possession over a random challenge and an open-token hash. Each data
stream has two sockets. Hibernation attachments carry routing state and
credit counters. Application frames are forwarded as ciphertext. There is
no application database or offline queue.

## Deploy

Use an account with Workers and SQLite Durable Objects, a domain you control
on that account, Bun and the Cloudflare CLI. Run from `relay/cloudflare`.
Authenticate the CLI with an account permitted to deploy Workers and
configure the chosen custom domain. Use a fresh hostname.

```sh
bun install --frozen-lockfile
export HYA_RELAY_WORKER=hya-relay
export HYA_RELAY_DOMAIN=relay.example.org
umask 077
secrets="$(mktemp -d)"
openssl rand -hex 32 > "$secrets/registration.key"
printf 'REGISTRATION_KEY=%s\n' "$(cat "$secrets/registration.key")" > "$secrets/worker.env"
bun run deploy --dry-run
bun run deploy --prebuilt --secrets-file "$secrets/worker.env"
curl --fail "https://$HYA_RELAY_DOMAIN/healthz"
```

The health response declares `hya.relay.v1.cf1`. It only tests the edge.
Keep the key in your secret manager, transfer it privately to trusted hosts
and remove the temporary copies after provisioning. Use a dedicated key
per deployment. To rotate, deploy a fresh secret and update every host.
Existing control sockets can remain active until closed.

```sh
hya remote enable --provider cloudflare --url "https://$HYA_RELAY_DOMAIN" \
  --key-stdin < "$secrets/registration.key"
hya remote diagnose
hya remote pair --qr --require-confirmation
```

Only host upgrades require the registration key. A client uses the pairing
URL and then its own device credential. Never give clients the Worker key.
Omitting `HYA_RELAY_DOMAIN` selects the workers.dev hostname. Cloudflare
terminates outer HTTPS. Hya requires its own hybrid TLS 1.3 session inside
Noise end to end and refuses incompatible peers. The Worker can observe
addresses, timing, opaque room IDs, stream IDs, framing and traffic volume.
Avoid request-body logging. Limit upgrade rates and set usage alerts in
the account, especially for unauthenticated Open and Accept attempts.
Use host-side grants to revoke access. Deleting a Worker only stops routing.

## Test

Run `bun run test` with Node 24 or newer. These tests use the production
Durable Object with test sockets and real cryptography. To exercise the
deployed edge, build Hya and run from the repository root with an isolated
test key. The suite creates temporary host and client profiles and disables
the test host at the end.

```sh
python3 scripts/test-remote.py target/debug/hya \
  --worker "https://$HYA_RELAY_DOMAIN" --key-file "$secrets/registration.key"
```

Add `--sandbox` on a host with a supported command sandbox to exercise
all Shell and Bash combinations. Running against a live Worker incurs
normal Cloudflare usage.
