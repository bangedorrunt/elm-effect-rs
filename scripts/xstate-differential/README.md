# XState differential check

Runs the crate's conformance fixtures through upstream XState v6 and compares
the resulting machine state. This is an independent oracle for the pure
machine core; it is not a vendored copy of the ~400-case upstream corpus.

## Run

```bash
npm ci
npm run check
```

`check` compares final active leaves, `done`, final context and the action
trace for 130 cases (129 agree, 1 skipped) against the npm
`xstate@6.0.0-beta.12` build. The harness queues plain actions with `enq`, so
they run in effect order (exit, transition actions, entry), the same as this
crate's law L1; it also passes `reenter` through. `check:traces` is the same
check and stays for old scripts.

Excluded:

- `after.json`: clock-driven; the Rust suite proves it through `TestClock`.
- `actors.json`: uses the actor runner schema, not the machine fixture schema.
- `emitted_payloads_reach_inspection`: emitted events are not exposed on the
  snapshot the harness reads.

Upstream-derived vectors cite `xstate@6.0.0-beta.1 commit d56483f`
in their `source` field; a case whose answer changed since then, and the
transition-scope cases added for beta.12, cite beta.12
instead. The random-statechart differential in `conformance/` runs the source
pinned in `docs/parity/upstream.toml`.

The workflow in `.github/workflows/xstate-differential.yml` runs this check
only when the fixtures or harness change. It is separate from the bare-cargo
`ci` workflow.
