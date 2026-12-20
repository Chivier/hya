# 3.0.0 (major)

Adds background job OOM-kill reporting, raw terminating signal preservation, and
separate residual process listings to `hya-domain` and the `hya.v2` protocol.
The release is major only because public Rust structs and an event variant gain
fields. Native ABI v3, `hya-bus`, `hya-bundle-sdk`, the TUI SDK, and existing
`hya.v2` wire clients remain wire-compatible with 2.0.0, and nothing is
deprecated or removed.

Impact: Rust code that constructs or exhaustively destructures
`hya_domain::domain::JobProjection`, `hya_domain::domain::Event::JobFinished`,
or `hya_api::pb::BackgroundJob` without `..` or `..Default::default()` no longer
compiles. Existing ABI v3 bundles, TUI extensions, stored event journals, and
`hya.v2` wire clients built against 2.0.0 keep working unchanged.

Migration: change the Cargo requirement of `hya-bus` or `hya-bundle-sdk` from
`2` to `3`. In Rust struct literals or matches on `JobProjection`,
`Event::JobFinished`, or `hya_api::pb::BackgroundJob`, supply `signal`,
`oom_killed`, and `residual_processes` (or end struct literals with
`..Default::default()` and patterns with `..`).

New in this release:

- `hya_domain::domain::ResidualProcess` (`{ pid: u32, command: String }`) and
  `hya.v2.ResidualProcess` represent live residual processes remaining after a
  background job's main shell exits.
- `hya_domain::domain::Event::JobFinished`, `hya_domain::domain::JobProjection`,
  and `hya.v2.BackgroundJob` add `oom_killed`, `signal`, and
  `residual_processes` (all additive and skipped/defaulted when empty on the
  wire and in event journals).

# 2.0.0 (major)

Adds turn steering to the `hya.v2` protocol and the Rust client. The release is
major only because two generated Rust message structs gain a field. Native ABI
v3, `hya-bus`, `hya-bundle-sdk`, the TUI SDK and every existing `hya.v2` call
are unchanged from 1.0.0, and nothing is deprecated or removed.

Impact: Rust code that builds `hya_api::pb::CreateTurnRequest` or
`hya_api::pb::GetHealthResponse` with a complete struct literal no longer
compiles. Bundles and TUI extensions built with 1.0.0 keep loading.

Migration: change the Cargo requirement of `hya-bus` or `hya-bundle-sdk` from
`1` to `2`; no source change is needed there. In a struct literal of the two
messages, set `client_message_id: None` or `capabilities: Vec::new()`, or end
the literal with `..Default::default()`.

New in this release:

- `Turn.SteerTurn` (`POST /v2/sessions/{session}/turns/{turn}/steer`) delivers
  user input into the running prompt turn without cancelling it. The Rust client
  adds `Sdk::steer_turn` and `Client::steer_turn_request`.
- `GetHealthResponse.capabilities` lists optional server capabilities. Call
  `Sdk::supports_steering`, or look for `hya_api::CAPABILITY_STEERING`, before
  steering; a daemon from before this release omits the field.
- `CreateTurnRequest.client_message_id` makes the prompt of a turn idempotent.
  `Sdk::create_turn` leaves it unset.

# 1.0.0 (major)

First independent Hya SDK release. Use `hya-bus` or the existing
`hya-bundle-sdk` import with Cargo requirement `1`. Both use ABI v3.
The layout 4 source kit includes the bus directory, JSON and binary drivers.
Check optional interfaces before use; a missing directory is not a grant.

TUI extensions still declare their TUI API and minimum TUI capabilities.
The Rust client uses `hya.v2`. Neither protocol is renumbered by this release.
Old `0.1.0` archives remain identified by their original release and digest.
