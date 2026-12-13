# Upstream conformance harness

Checks this repo against the projects it ports, with
[tear](https://github.com/anomalyco/tear) (model and property tests) and
[spock](https://spock.leostera.dev) (model checking, proofs and trace checks).
The full map of upstream behaviours, pins and coverage is
[docs/parity/conformance.md](../docs/parity/conformance.md).

It is its own Cargo workspace so tear (Git) and spock (crates.io) never enter
the library crates' dependency graph.

```bash
# Tear model tests (this crate's binary is the tear host)
tear test conformance/Cargo.toml --runs 1000
# Tear property tests and Spock trace checks
cargo test --manifest-path conformance/Cargo.toml
# Spock specs: model checks, bug models and unbounded proofs (needs z3)
spock check spec/
```

Upstream pins live in [docs/parity/upstream.toml](../docs/parity/upstream.toml).
`scripts/upstream-drift.sh` lists upstream commits since each pin that touch
the watched files; CI runs it weekly. Review the drift, re-run the checks
above, then move the pin.

A known divergence is masked by name in the Tear model so runs keep going past
it. `tear test conformance/Cargo.toml --masks run` turns the masks back into
failures.

The XState differential needs the pinned XState source and bun:

```bash
git clone https://github.com/statelyai/xstate /tmp/xstate   # check out the pin
XSTATE_MODULE=/tmp/xstate/packages/core/src/index.ts XSTATE_RUNNER=bun \
  cargo test --manifest-path conformance/Cargo.toml --test xstate_differential
```

The Effect schedule differential needs bun and Effect's source at the pin:

```bash
git clone https://github.com/Effect-TS/effect /tmp/effect   # check out the pin
EFFECT_SRC=/tmp/effect/packages/effect/src \
  cargo test --release --manifest-path conformance/Cargo.toml --test effect_schedule
```

The Effect program differential (error handling and finalizers) needs the
same setup; it has no known differences, so every generated program must agree:

```bash
EFFECT_SRC=/tmp/effect/packages/effect/src \
  cargo test --release --manifest-path conformance/Cargo.toml --test effect_program
```
