# Upstream conformance

Status: started 2026-12-12. This page tracks how far each native crate
behaves like the project it ports, with evidence that runs. It complements
[`kernel-envelope.md`](kernel-envelope.md), which bounds the Effect claim, and
answers that page's "evidence limits": Rust runs are now trace-checked
against a model for the durable log (Spock), and generated cases are checked
against the upstream engines where one can run here (Tear).

## Durable Streams (elm-effect-journal `DurableLog`)

Upstream: `durable-streams/durable-streams`, PROTOCOL.md §4.1 (closure),
§5.2.1 (idempotent producers), §5.3 (close), and the reference server's order
of checks in `packages/server/src/store.ts`. Pin: `docs/parity/upstream.toml`.

Evidence:

- `conformance/src/durable_log.rs`, Tear model `durable-log-protocol`: drives
  `MemLog` and `FileLog` (with restarts) through appends, retries, zombie
  epochs, gaps, closes, append-and-close and compaction. Every reply is judged
  against the protocol table; both kernels must agree and survive reopen.
- `spec/durable_producer.spock`: the protocol (`upstream`) and our kernels
  (`ours`) as one spec. Both model-check the same safety invariants:
  exactly-once per triple, no holes within an epoch, epoch monotonicity,
  zombie fencing, closure is final. `no_fencing` is the planted bug.
- `spec/producer_fencing_proof.spock`: the fencing core proved by induction
  for any producers, epochs and seqs (33/33 obligations).
- `conformance/tests/durable_producer_trace.rs`: generated runs of `MemLog`
  and `FileLog` are trace-checked against `ours`; the ignored test shows the
  first place a run leaves `upstream`.

### Fixed

| Id | Case | Was | Now |
|---|---|---|---|
| D1 | Retry of an accepted triple whose record compaction dropped | `SeqGap`; `Closed` when it was the closing append | Duplicate, as the protocol says for any `seq <= lastSeq`. The record is gone, so the reply carries the producer's newest offset in that epoch, which is never before it (the protocol's 204 carries none). Checkpoints keep that offset per producer and epoch |
| D5 | Append-and-close whose triple is already accepted, stream open | Answered the original offset and closed the stream | Answers the original offset and leaves the stream open, as the reference server returns the duplicate before applying the close |

Tests: `crates/elm-effect-journal/tests/file_log.rs`
(`compaction_rewrites_the_file_and_keeps_offsets`,
`a_compacted_closing_append_still_dedupes_after_reopen`,
`a_duplicate_append_and_close_leaves_an_open_stream_open`); the Tear model
no longer masks either, and the Spock `ours` model dropped both branches.

### Divergences

| Id | Case | Protocol / reference server | Ours | Status |
|---|---|---|---|---|
| D2 | New epoch with `seq != 0` | 400 Bad Request | `SeqGap` (409 class) | Error class differs |
| D4 | Stale-epoch append to a closed stream | 409 `Stream-Closed` (closed is checked first) | `StaleEpoch` (403) | Check order differs |
| D6 | Replayed triple with other bytes on a closed stream | 409 `Stream-Closed` | `PayloadMismatch` | Check order differs |
| — | Same triple, other bytes, open stream | 204 (bodies are not compared) | `PayloadMismatch` | Stricter on purpose |
| — | Appends without producer headers | Allowed | `PartialIdentity` | Scope: the log only takes producer envelopes |

The Tear model masks each divergence by name (`known_bug`), so runs keep
exploring past it; `tear test conformance/Cargo.toml --masks run` turns them
back into failures. Fixing one means: change the kernel, delete its mask, and
drop its branch from the `ours` model (or the model itself once it equals
`upstream`).

## XState v6 (elm-effect-xstate `DynamicMachine`)

Upstream: `statelyai/xstate` `packages/core`, version 6.0.0-beta.12 at the
commit pinned in `docs/parity/upstream.toml`. The older fixture differential
(`scripts/xstate-differential`) still runs the hand-written fixtures against
the npm 6.0.0-beta.1 build.

Evidence:

- `conformance/tests/xstate_differential.rs`: tear-pbt generates statecharts
  (compound and parallel nesting, final states, shallow and deep history,
  guarded, reentering and targetless transitions, bounded `always`) with an
  event sequence. Our engine and upstream (`conformance/xstate/oracle.mjs`,
  run on the pinned source) must agree on active leaves, `done`, context and
  the action trace. About 97% of generated runs agree outright; the rest
  differ only by a known difference below.
- The oracle enqueues plain actions with `enq`, so they run in effect order.
  With that, upstream's order is exit, transition actions, entry, the same as
  our law L1. The trace differences `scripts/xstate-differential` reports
  come from its harness recording actions while transitions are selected,
  not from XState. It also drops `reenter`.

### Fixed

| Id | Case | Was | Now |
|---|---|---|---|
| X4 | A transition from outside a parallel state that targets a state inside one region | Only the target's region was entered; sibling regions were missing from the configuration | Every region is entered, in document order (fixtures `entering_a_region_from_outside_enters_every_region`, `entering_a_later_region_from_outside_enters_the_earlier_ones_first`) |

### Divergences

| Id | Case | Upstream (6.0.0-beta.12) | Ours | Status |
|---|---|---|---|---|
| X1 | A transition that leaves its parallel region (sibling region, the parallel state, or above) | Domain is the nearest compound ancestor; exits and re-enters the parallel state; conflicts are resolved by comparing exit sets | Domain is the parallel state; transitions from different regions never conflict | Upstream changed since beta.1: fixture `cross_region_transition_keeps_the_source_region` (cites beta.1) now disagrees. Needs a decision |
| X2 | A parallel state targets one of its own regions without `reenter` | The region stays as it is | The region is exited and re-entered | Needs a decision |
| X3 | The initial top-level state is compound or parallel and completes | The machine keeps running (only a top-level final state or the root ends it) | The machine reports `done`, runs exits, yet keeps its configuration and handles later events | Likely bug (`root_done` treats the initial state as the declared root); needs a decision because builder machines rely on it |
| X5 | A reentering transition whose targets stay inside its source, the source being a region | Only the source subtree is exited and re-entered | Sibling regions are exited and re-entered too | Needs a decision |
| X6 | Transition selection under a parallel state | One transition per active leaf, then conflicts by exit set; an ancestor's transition still fires for a region with none | An ancestor's transition is dropped whenever a descendant takes one | Needs a decision |
| X8 | Transitions declared on a final state | `always` (and some event) transitions on a final state are taken | Never taken | Needs a decision |

X1, X2, X5 and X6 are one design question: whether to port upstream's
`getTransitionDomain` and exit-set conflict rules. X3 and X8 are separate.
Each has a matching branch in `known` in the differential;
`XSTATE_KNOWN=fail` makes them fail again.

## Effect (elm-effect `Schedule`, `retry`, `repeat`)

Upstream: `Effect-TS/effect` `packages/effect` (effect@4.2.1) at the commit
pinned in `docs/parity/upstream.toml`. The wider kernel claim is tracked in
`docs/parity/kernel-envelope.md` and `docs/parity/law_matrix.toml`; this
section covers the schedule differential.

Evidence:

- `conformance/tests/effect_schedule.rs`: tear-pbt generates schedule terms
  (`recurs`, `spaced`, `exponential`, `fixed`, `windowed`, `during`,
  `duration`, `once`, `upTo`, `max`, `min`, `concat`, nested two deep) and
  steps ours and upstream (`conformance/effect/oracle.ts`, run on the pinned
  source with bun) side by side. Each step's delay, and where the schedule
  stops, must agree. 10 × 500 generated schedules agree; a planted one
  millisecond error in `spaced` is caught at once.
- `crates/elm-effect/tests/schedule.rs`: regression tests for the two fixes
  below.

### Fixed

| Id | Case | Was | Now |
|---|---|---|---|
| E1 | The same `Schedule` value used for more than one `retry`, `repeat` or `to_step` | Counters were shared, so the second retry with `recurs(2)` ran once instead of three times | Every run starts from fresh state, as `Schedule.toStep` does upstream (`a_reused_policy_starts_fresh_on_every_run`) |
| E2 | Waiting between `retry` and `repeat` attempts | Slept on the wall clock (`std::thread::sleep`) and ignored interrupts until the wait ended | Waits on the clock in scope, so a provided `TestClock` drives it, and an interrupt ends the wait (`retry_and_repeat_wait_on_the_provided_clock`, `an_interrupt_ends_a_retry_backoff`) |
