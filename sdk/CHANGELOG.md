# 5.1.0 (minor)

Adds descendant-scoped session streaming and paginated interaction listing to
the `hya-api` Rust client SDK (`Sdk`). Existing methods, `hya.v2` wire schemas,
Native ABI v3, `hya-bus`, `hya-bundle-sdk`, and the TUI SDK are unchanged.

- `Sdk::stream_session_with_descendants` subscribes to
  `/v2/sessions/{id}/events/stream` with optional `includeDescendants=true`,
  while `Sdk::stream_session` retains its existing signature and behavior.
- `Sdk::list_interactions_page` fetches a single cursor-paginated page from
  `/v2/interactions`.
- `Sdk::list_all_interactions` follows `PageInfo.next_cursor` until `has_more`
  is `false` and returns the complete pending interaction list (or propagates an
  error if any page request fails).

Impact: additive only; existing `hya-api` callers compile and behave unchanged.

Migration: none.

# 5.0.0 (major)

- CatalogReader revision 3 adds `permissions_file`, `models_file` and `additional_config_files` to `RuntimeContext`. The host resolves both paths using the active configuration layers. Require revision 3 to rely on these fields. Rust consumers constructing the message can use `..Default::default()` for unused fields.

- Reorganize the protocol, hya-bus, Native ABI and TUI extension guides. No API changes or migration required for this documentation update.
- Document that a bundle needs no mount for a hook point that it declares for others to implement (`<bundle-id>:<point>`). Hosts 0.68.1 to 0.68.3 wrongly skip such a bundle.
- `BundleSummary.state` can be `failed`: the server could not load the bundle, and `error` gives the reason. Hosts up to 0.68.4 report `active`. No field changes.
- Remove the retired `hya/workflow` bundle and `*.hya.md` workflows from the examples. No API changes.

Adds explicit session model clearing to the `hya.v2` update contract and the
canonical event stream. The public `Event` enum gains `ModelCleared`, and the
Rust SDK's `SessionMirror` now consumes seeded replay prefixes correctly. This
release is major for Rust SDK consumers with exhaustive event matches.

Impact: bundles and clients that match `hya_bundle_sdk::Event` or `hya_bus::Event`
must handle `ModelCleared`. Clients using `SessionMirror::from_messages` followed
by `apply_event` no longer duplicate replayed text or reasoning, and failed ACP
session setup restores an originally unset model.

Migration: add a `ModelCleared` arm to exhaustive `Event` matches. No changes
are required for wildcard matches or clients that do not consume session model
events. Existing `SessionMirror` clients require no API changes.

# 4.0.2 (patch)

Updates host `hya-bus` runtime behavior and documentation. No Rust declaration,
protocol message, hook payload, manifest field, or stored event format changes.

Impact: host-side `hya-bus` behavior and documentation updates only; no Rust
SDK, Native ABI v3, or TUI SDK declarations change.

Migration: none. Bundles built with SDK 4.0.0 or 4.0.1 need no rebuild.

- Native-to-native `hya-bus` streams now keep discarding replies written by a
  native provider after reading input EOF (`STATUS_CLOSED`) during half-close
  and the 2-second drain window, until the provider closes its send conduit or
  the stream lifetime ends.
- Protected tools (`todo`, `rewrite`, `read`, and `protected: true` tools) can
  no longer be aliased; bundles with explicit `mounts` must list every declared
  capability without implicit fallback; invalid runtime sources are isolated as
  a whole with `source_isolated` diagnostics instead of failing startup or
  reload.
- `OrderedPipeline` dispatch now executes intercept hooks (`hya.hook/<point>`),
  named context rewriters (`hya.rewriter/<id>`), and named post-write
  normalizers (`hya.post_write/<id>`) in resolved `ScopeTier` and topological
  `before`/`after` order, skips cyclic pipeline members while running acyclic
  peers, and orders distinct named points lexicographically without synthetic
  default IDs.
- JS `mode: process` bundles now support full bidirectional `ProcessBus` v2 over
  stdio JSON-RPC (per-call scoped `host_capability` tokens with
  `AsyncLocalStorage`, inbound `bus/invoke` and `bus/stream_open`, symmetric
  `bus/invoke_next`, provider error fidelity `1..16`, and dual byte + frame
  stream flow control).

# 4.0.1 (patch)

Corrects how the host treats bundles that answer approvals. No Rust declaration,
protocol message, hook payload, manifest field or stored event format changes.

- A selected bundle mode (`permission_modes:`) now also replaces a `dont_ask`
  default, as it already replaced `bypass`. Before, the host rejected every
  action that needed approval without calling `permission.approve`. Actions the
  approver defers go to the user, and an unattended run declines them.
- The session journal records an approval by `permission.approve` or
  `permission.ask` with the source `mode`, or `rule` when a permission rule
  matched. Before, it named the `user`, who had not answered. Approvals by a
  person keep the source `user`.

Impact: sessions in a bundle mode under `default_mode = "dont_ask"` can now run
actions that the approver allows. Code that reads `source` in the journal sees
the existing value `mode` or `rule` for approvals by a bundle. Events written
earlier do not change.

Migration: none. Bundles built with SDK 4.0.0 need no rebuild. To keep rejecting
everything that needs approval, select the `dont_ask` mode for the session.

# 4.0.0 (major)

Adds the order of tool providers of a Project to the `hya.v2` protocol and the
Rust client, and reports how a background job ended in `hya-domain` and
`hya.v2`. The release is major only because public Rust structs and an event
variant gain fields and an enum gains a value. `hya-bus` and `hya-bundle-sdk`
re-export the changed `hya-domain` types and functions, so they change too.
Native ABI v3 and the TUI SDK are unchanged from 3.1.0. Built bundles, TUI
extensions, stored event journals and `hya.v2` wire clients keep working.

Impact: Rust code no longer compiles if it

- builds `SetToolPriorityRequest` (`project`, `directory`) or
  `ListMountsResponse` (`project`) with a complete struct literal,
- matches `BusOrderSetBy` (`Project`) without a wildcard arm, or
- builds or matches `hya_domain::domain::JobProjection`,
  `hya_domain::domain::Event::JobFinished` or `hya_api::pb::BackgroundJob`
  (`signal`, `oom_killed`, `residual_processes`) without `..`. In a bundle these
  are `hya_bus::Event`, `hya_bundle_sdk::Event` and `JobProjection`.

`bare_model_id` in `hya_bus::context` and `hya_bundle_sdk::context` now also
removes a pinned `@version` or `@preset/...`: `google/gemini-2.5-pro@001` gives
`gemini-2.5-pro` instead of `gemini-2.5-pro@001`. `same_model_id` therefore
treats two pins of one model as the same model. This compiles unchanged, but a
provider bundle that sends the result would drop the pin.

Migration: set the new fields, end struct literals with
`..Default::default()` where the type has a default, end patterns with `..`, and
add an arm for `BusOrderSetBy::Project`. Change the Cargo requirement of
`hya-bus` or `hya-bundle-sdk` from `3` to `4`. Where a bundle sends a model id to
a provider, use `wire_model_id` instead of `bare_model_id`.

New in this release:

- `Bus.SetToolPriority` with `project` and `directory` changes the order in
  `<project>/.hya/tool-priority.toml`. The daemon refuses it unless the Project
  is fully trusted.
- `BUS_ORDER_SET_BY_PROJECT` marks a mount entry whose order comes from the
  Project of the session or directory.
- `project` in the answer of `Bus.ListMounts` is the Project root that can have
  its own order. It is empty without full trust.
- `JobFinished`, `JobProjection` and `hya.v2.BackgroundJob` add `signal`, the raw
  signal that ended the shell, `oom_killed`, set when the system likely killed
  the job for lack of memory, and `residual_processes`, the processes still
  running when the shell exited. Journals omit them when empty.
- `ResidualProcess` (`pid`, `command`) in `hya-domain` and `hya.v2` describes one
  such process.
- `context::wire_model_id` gives the id to send to a provider: without the
  provider path and `#variant`, but with a pinned `@version` or `@preset/...`.

# 3.1.0 (minor)

Adds bus inspection, the order of tool providers and logical API calls to the
`hya.v2` protocol and the Rust client. Native ABI v3, `hya-bus`,
`hya-bundle-sdk` and the TUI SDK are unchanged from 3.0.0, and no migration is
needed. The new calls need a daemon that serves `hya.v2.Bus`; an older one
answers them with 404 or `UNIMPLEMENTED`.

New in this release:

- `Bus.ListMounts`, `InspectMount` and `ListConflicts` (`/v2/bus/mounts`,
  `/v2/bus/conflicts`) read the resolved mount table. A tool lists the full
  order of its providers, the active one and those that cannot be called.
  Tools with several providers are listed apart from unresolved conflicts. The
  Rust client adds `Sdk::list_bus_mounts`, `inspect_bus_mount` and
  `list_bus_conflicts`, with matching `Client` methods.
- `Bus.SetToolPriority` (`PUT /v2/bus/priority`, `set_tool_priority`) sets the
  order of a tool's providers or returns the tool to the default order. Mount
  entries show the order in `provider_order` and who set it in `set_by`.
- `Bus.InvokeGlobalLogicalApi` and `InvokeSessionLogicalApi`
  (`/v2/bus/apis/{service}/{path}`, `/v2/sessions/{session}/bus/apis/...`) call
  the active owner of `hya.api/<service>` without naming its bundle.

# 3.0.0 (major)

Adds unified `hya-bus` dynamic mount declarations, `ExclusiveStack` delegation
(`invoke_next`), bidirectional Slab Conduit bus streams (`open_stream`), and
scoped prepared event minting across Native ABI v3 revision 2. Existing bundles
built with `2.0.0` continue loading without recompilation.

The release is major only because public Rust structs gain fields. No existing
interface, method or field is removed, and nothing is deprecated. The TUI SDK
compatibility level stays the same, so TUI extensions keep loading.

Impact: Rust code that builds one of these structs with a complete struct
literal no longer compiles:

- `bus::Reply` (`prepared_events`)
- `DescribeResponse` (`mount_offers`)
- `DiscoverCapabilitiesRequest` and `InvokeCapabilityRequest` (`mount_point`)
- `InvokeCapabilityResponse` (`prepared_events`)
- `ExecuteCapabilityRequest` (`mount_point`, `stack_cursor`)
- `ExecuteCapabilityResponse` (`prepared_event_offers`)
- `hya_domain::domain::bundle::Bundle` (`mounts`)

Migration: change the Cargo requirement of `hya-bus` or `hya-bundle-sdk` from
`2` to `3`. In a literal of a generated message, set the new fields or end it
with `..Default::default()`. In a `bus::Reply` literal, such as a test double,
add `prepared_events: Vec::new()`. In a `Bundle` literal, add `mounts: None`.

New in this release:

- `DescribeResponse.mount_offers` (field 14) and `bus::mount` / `MountBuilder`
  let bundles advertise `hya.<kind>/<target>` and `<namespace>/<operation>`
  mounts with explicit `ExclusiveStack`, `OrderedPipeline`, or `FanOut`
  topologies, `Pure` or `Scoped` execution modes, `replaces`, `before`/`after`
  ordering, and streaming support.
- `CapabilityDirectory` `16@2` adds `mount_point` on `Discover` and `Invoke`,
  `prepared_events` on `InvokeCapabilityResponse`, `InvokeNext` (method 3), and
  `OpenStream` (method 4). The SDK adds `bus::requirement_v2`,
  `bus::available_v2`, `bus::discover_point`, `bus::invoke_point`,
  `bus::invoke_point_on`, `bus::invoke_next`, `bus::open_stream`, `BusStream`,
  `StreamTarget`, and `PreparedEventGrant`.
- `CapabilityProvider` `112@2` adds `mount_point`, `stack_cursor`, and
  `prepared_event_offers` on `Execute`, plus `OpenStream` (method 2).
- Every bundle in a session's catalog can discover and call every other one.
  `HYA_BUS_POLICY` and `HYA_BUS_DRIVER_POLICY` are gone from the host, and a
  manifest declares no access.
- Layout 4 `abi-manifest.json` `sdk_features` now advertises
  `"unified_mounts"`, `"invoke_next"`, `"bus_streams"`, and `"scoped_bus"`.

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
