# Loop evaluator integration

The built-in `hya/loop` requests the optional directory 16@2. Each worker
iteration consults the three operations separately under `loop/evaluation`,
major 1, revision 1. Each direction allows 24 KiB of encoded bytes. The
[shared Rust codec](../../../shared/loop-contract/src/lib.rs)
checks field lengths, UTF-8, score and evidence ranges, booleans and trailing bytes.

| Operation | Input | Result |
|---|---|---|
| [verifier](../../../shared/loop-contract/verifier.json) | Target, full transcript | Score, satisfaction, quality, gaps, summary and reason |
| [planner](../../../shared/loop-contract/planner.json) | Target, history, last verdict and notes | Directive, continuity brief, notes and strategy change |
| [should_stop](../../../shared/loop-contract/should_stop.json) | Target, full transcript | Stop flag and reason |

The Loop manifest declares all three contracts in `mounts.consumes`. Without an
administrator policy, any single installed provider with the matching digest is
used and receives that input, so install only providers allowed to read it. A
`deny` route in `[[bus.routes]]` blocks an operation. An administrator policy
must grant each exact digest or route. Without a grant or when discovery returns NotFound
or Unavailable (a retired caller generation), the existing Hook and model
path remains available. A selected operation never replays through a
fallback, including when its provider disappears. The verifier and planner
propagate errors. A stop consult still fails open and the
iteration continues to verification. The driver owns the decision to stop.

For a prepared transcript, a host can call `hya/loop:loop` via
`NativeDriver::run_binary` with the verifier digest and
`Input::encode_parts(target, transcript)`. Decode a successful reply with
`Verdict::decode`. This direct operation performs one exact verification and
never starts the worker or planner. It requires the SDK's `binary_driver`
feature and a live grant.

## Local verification

This provider accepts only scripted test data and remains outside the inventory.
It needs the host and the layout 4 SDK built from this checkout; follow the
setup in the [bundle guide](../../../README.md). From the `bundle/` directory
of this checkout, on macOS or Linux, run:

```sh
export HOST="$(cd .. && pwd)"
export PACKAGES="$PWD/target/loop-bus-test"
bash tests/hya-bus/loop-evaluator/build.sh "$HOST/target/debug/xtask" "$PACKAGES"
cd "$HOST"
cargo build --locked -p hya-app --example test_v3_host_peer
HYA_BUS_CONSUMER="$PACKAGES/loop.hyabundle" \
HYA_BUS_PROVIDER="$PACKAGES/loop-evaluator.hyabundle" \
HYA_BUS_SCENARIO="$PACKAGES/loop-scenario.json" \
cargo test --locked -p hya-app --lib hya_bus_external_driver -- --ignored --nocapture
```

The first worker yields a draft. The planner checks the verifier's exact
verdict and the history. A stop decision on iteration two requires both parts
of the planned directive in the new worker's transcript. With the rule
withdrawn, the fallback model supplies a distinct result. Restoring it must
restore the two-step result in the same session. SDKs that advertise the
direct binary driver also run independent byte vectors on each policy transition.
