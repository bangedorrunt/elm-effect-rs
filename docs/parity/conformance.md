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
  `tear test --plant-bug` turns on a planted bug (a close that answers
  success without closing); CI requires the model to catch it.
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
commit pinned in `docs/parity/upstream.toml`. The fixture differential
(`scripts/xstate-differential`) runs the hand-written fixtures against the
npm 6.0.0-beta.12 build and compares leaves, `done`, context and the trace.

Evidence:

- `conformance/tests/xstate_differential.rs`: tear-pbt generates statecharts
  (compound and parallel nesting, final states, shallow and deep history,
  guarded, reentering and targetless transitions, bounded `always`) with an
  event sequence. Our engine and upstream (`conformance/xstate/oracle.mjs`,
  run on the pinned source) must agree on active leaves, `done`, context and
  the action trace. About 99% of generated runs agree outright; the rest
  differ only by a known difference below.
- The same file checks our engine alone on 1,000 generated machines per run:
  after the start and after every event the configuration must be legal
  (every leaf atomic or final, one active top-level state, one active child
  per active compound state, every region of an active parallel state), and
  `done` must hold exactly when a top-level final state is the only leaf.
  It needs no oracle, so plain `cargo test` runs it, and it requires that at
  least 10% of machines have a parallel state, 5% history and 5% finish
  (`cover`), so a generator change that stops reaching them fails the run.
  The code from before X10's fix fails it on the first machines it tries.
- The differential has no label left for our side: X9 is matched, and the
  only known difference, X11, is upstream's (its final leaves, or its trace,
  enter a region whose parallel parent is not active while ours stay well
  nested). A run whose leaves are not a legal configuration always fails,
  so no label can hide a broken state set again (the old X9 label hid X10).
  About 13% of generated machines have two assigning transitions that can
  fire in one microstep (`cover("context patches", 5)`); with the patch rule
  turned off they fail on the first such machine.
- The oracle and the fixture runner enqueue plain actions with `enq`, so
  they run in effect order. With that, upstream's order is exit, transition
  actions, entry, the same as our law L1.

### Fixed

Transition scope now follows upstream's `getTransitionDomain`,
`computeExitSet` and `removeConflictingTransitions` (stateUtils.ts at the
pinned commit). Behaviour that changed for existing machines:

- A transition that leaves its parallel region exits and re-enters the
  parallel state (and every region in it), instead of keeping the source
  region.
- Two regions' transitions now conflict when their exit sets meet; the one
  selected first (document order of the active leaves) wins, unless the
  other's source is a descendant of it.
- An ancestor's transition still fires for a region that has none of its
  own, alongside the region transitions.
- A reentering transition inside a region resets only that region.
- A machine whose initial top-level state is compound no longer ends when
  that state reaches a final child, and a machine that is done ignores
  later events.
- Two transitions in one microstep that write the same context key: the
  last one wins, and each transition's actions see the context the
  microstep started with (X9). `DynamicMachine` does this always; a typed
  `Machine` opts in with `MachineBuilder::context_patches(merge)`, where
  `merge(context, base, patched)` copies what the transition changed.
- A final state nested in a compound state now takes its `always`
  transitions. A done machine takes no further micro-steps in the step that
  completed it either, as upstream's macrostep loop stops once the snapshot
  is no longer active.

| Id | Case | Was | Now |
|---|---|---|---|
| X1 | A transition that leaves its parallel region (sibling region, the parallel state, or above) | Domain was the parallel state; transitions from different regions never conflicted | Domain is the nearest compound ancestor; exit-set conflicts as upstream (fixtures `cross_region_transition_keeps_the_source_region`, `a_region_leaf_targeting_its_parallel_state_resets_every_region`) |
| X2 | A parallel state targets one of its own regions without `reenter` | The region was exited and re-entered from the parallel state | Only the targeted region's active leaves are exited (fixture `parallel_source_targeting_its_own_region_leaves_the_siblings`) |
| X3 | The initial top-level state is compound or parallel and completes | The machine reported `done` but kept handling events | Only a top-level final state (or every region of a parallel root) ends the machine; a done machine ignores events (fixtures `a_top_level_compound_reaching_its_final_child_is_not_done`, `a_completed_top_level_compound_does_not_end_the_machine`) |
| X4 | A transition from outside a parallel state that targets a state inside one region | Only the target's region was entered; sibling regions were missing from the configuration | Every region is entered, in document order (fixtures `entering_a_region_from_outside_enters_every_region`, `entering_a_later_region_from_outside_enters_the_earlier_ones_first`) |
| X5 | A reentering transition whose targets stay inside its source, the source being a region | Sibling regions were exited and re-entered too | Only the source subtree is exited and re-entered (fixture `reentering_inside_a_region_keeps_the_sibling_regions`) |
| X6 | Transition selection under a parallel state | An ancestor's transition was dropped whenever a descendant took one | One transition per active leaf, then conflicts by exit set (fixture `an_ancestor_transition_still_fires_for_a_region_without_one`) |
| X8 | Transitions declared on a final state | A final state never took any transition | A nested final state takes its `always` transitions; event and delayed transitions on a final state are still skipped and the event goes on to its ancestors; a top-level final state ends the machine before its `always` can fire (fixtures `a_nested_final_state_takes_its_always_transition`, `a_top_level_final_state_does_not_take_its_always_transition`, `a_nested_final_state_ignores_its_own_events_but_its_parent_answers`) |
| X9 | Two transitions in one microstep both update context (possible only under a parallel state) | Actions ran in order on one context, so both updates landed (`count` went up by two) | Each transition's actions run on a copy of the context from the start of the microstep, and its changes are merged in transition order, so the last write to a key wins, as upstream's `mergeContextPatch` (fixture `two_regions_assigning_the_same_key_in_one_microstep_keep_the_last_patch`, typed opt-in `tests/context_patches.rs`) |
| X10 | On one event or eventless round, a region's transition leaves its parallel state while the parallel state's own transition targets one of its regions | The parallel state was re-entered with only one region (an illegal configuration), or the region was left active outside its parent | Both transitions' actions run, as upstream; the parallel state comes back with every region, in document order (fixture `a_region_leaving_its_parallel_state_beside_the_parallel_states_own_transition_keeps_every_region`), and when the region's transition leaves the parallel state for good, the other transition enters nothing |

### Divergences

| Id | Case | Upstream (6.0.0-beta.12) | Ours | Status |
|---|---|---|---|---|
| X11 | The X10 case where the region's transition leaves the parallel state for a state outside it | Re-enters the targeted region without its parallel parent, an illegal configuration (leaves such as `[s4, s5]` with `s5` a region of an inactive `s0`), then may take another eventless round from there; in some machines only the trace shows it (a region's `in:` with no `in:` for its parallel parent) and a later round repairs the leaves | Enters only the outside target, a legal configuration | Upstream bug; ours kept |

Each has a matching branch in `known` in the differential;
`XSTATE_KNOWN=fail` makes them fail again.

## plusthree (third statechart engine)

plusthree is the Rust port of XState 6 that ADR-0008 draws on (compiled
topology, timer tokens, netting, dead letters, the `statechart!` macro). It
follows XState 6.0.0-beta.3, so it is a second opinion, not the reference:
where it and upstream beta.12 disagree, beta.12 wins. Pin:
`docs/parity/upstream.toml` (`[plusthree]`, crates.io 0.1.9). Its git host
(tangled.org) refused connections from the sandbox this was built in, so the
differential uses the published crates, and `upstream-drift.sh` reports a
failed clone instead of stopping.

Evidence: `generated_statecharts_agree_with_plusthree` in
`conformance/tests/xstate_differential.rs` runs the same generated machines
on plusthree (translated to MachineJSON, `plusthree-json`) and on our engine.
It needs no JavaScript, so it runs in every `cargo test`. With the XState
oracle configured, every difference is also run on upstream and the tally
says which engine upstream agrees with. About 98% of runs agree outright.
`PLUSTHREE_KNOWN=fail` turns the list below off.

| Id | Case | plusthree 0.1.9 | Ours and upstream beta.12 |
|---|---|---|---|
| P1 | A non-reentering transition whose target stays active (a region, or the source's ancestor under a parallel state) | Runs the target's entry actions again without exiting it | Exit and entry stay paired |
| P2 | A parallel state targeting itself without `reenter` | Nothing happens | Its regions are exited and re-entered |
| P3 | An ancestor's transition under a parallel state, when a descendant takes one for the same event | The ancestor's transition is dropped (beta.3 selection) | Kept unless the exit sets meet |
| P4 | A transition that leaves its parallel region | The parallel state and the source region stay (beta.1 behaviour) | The parallel state is exited and re-entered (X1) |
Labels name the first pattern found in the machine. X9 (context patches)
is no longer on this list: ours, plusthree and upstream all merge patches.

## Effect (elm-effect `Schedule`, `retry`, `repeat`, error handling and finalizers)

Upstream: `Effect-TS/effect` `packages/effect` (effect@4.2.1) at the commit
pinned in `docs/parity/upstream.toml`.

Scope (decided 2026-12-12): port every feature and behaviour of Effect's core
primitives (Effect, Exit, Cause, Fiber, Scope, Layer, Context, Schedule,
Clock, the refs, Deferred, Queue, PubSub, Semaphore, Latch, Pool, the
caches, Request, Stream, Sink, Channel, Pull, Config, Logger, Tracer,
Metric, Runtime and the rest listed in the inventory), not the whole
ecosystem. `docs/parity/effect-core-gaps.md` is the inventory, generated by
`scripts/effect-core-gaps.py` from the pinned source; CI fails when it is
stale, so a new upstream export or a new port shows up as a diff. The kernel
claim and its laws stay in `docs/parity/kernel-envelope.md` and
`docs/parity/law_matrix.toml`.

Ported in this round: every `Exit` combinator (`map`, `mapError`, `mapBoth`,
`match`, `as`, `asVoid`, `asVoidAll`, `zipRight`, `getSuccess`, `getCause`,
`findError`, `findErrorOption`, `findDefect`, `has*`, `interrupt`,
`failCause`; the four `filter*` as `into_result`), `Schedule.fibonacci`,
`Schedule.forever` and `Ref.setAndGet` (`crates/elm-effect/tests/exit_combinators.rs`,
`schedule.rs`, `ref_core.rs`).

Evidence:

- `conformance/tests/effect_schedule.rs`: tear-pbt generates schedule terms
  (`recurs`, `spaced`, `exponential`, `fibonacci`, `fixed`, `windowed`,
  `during`, `duration`, `once`, `forever`, `upTo`, `max`, `min`, `concat`,
  nested two deep) and
  steps ours and upstream (`conformance/effect/oracle.ts`, run on the pinned
  source with bun) side by side. Each step's delay, and where the schedule
  stops, must agree. 10 × 500 generated schedules agree; a planted one
  millisecond error in `spaced` is caught at once.
- `crates/elm-effect/tests/schedule.rs`: regression tests for the two fixes
  below.
- `conformance/tests/effect_program.rs`: tear-pbt generates small effect
  programs, up to three deep, over `succeed`, `fail`, `die`, `interrupt`,
  `map`, `flatMap`, `catch`, `catchCause`, `catchDefect`, `orElseSucceed`,
  `mapError`, `ensuring`, `onExit`, `onError`, `onInterrupt`,
  `acquireUseRelease` (with a release that may fail), `uninterruptible`,
  `result` and `firstSuccessOf`, and runs each on ours and on Effect 4
  (`conformance/effect/program.ts`, bun on the pinned source). The exit (every
  `Fail`, `Die` and `Interrupt` reason, in order) and the trace of handlers
  and finalizers that ran must agree. 500 programs per run in CI, several
  2,000-program nightly runs clean with no known differences; with the pre-fix
  `effect.rs` it fails within a few dozen programs. Defects use their own
  words (`x`, `y`, `z`), apart from the typed errors (`a`, `b`, `c`): Effect's
  elected `Die` keeps the raw error and so equals a `die` of the same string,
  while ours renders the error with `Debug`.
- The same file's `fan_outs_agree_with_effect` (Effect #12054, on Effect main
  at 9446615 after 4.2.1): `Effect.all` over two or three children, each a
  generated program behind a spaced sleep, unbounded or bounded to one or two,
  some children uninterruptible as a whole. The sleeps make Effect fork every
  child and fix the order they finish in. Exit and trace must agree, so
  fail-fast, skipped queued children, joined cleanups and the failures a
  stopped child still raises are all checked. 120 per run; clean against
  both 4.2.1 and 9446615. With the old fan-out (siblings' failures dropped)
  it fails at once.

### Fixed

| Id | Case | Was | Now |
|---|---|---|---|
| E1 | The same `Schedule` value used for more than one `retry`, `repeat` or `to_step` | Counters were shared, so the second retry with `recurs(2)` ran once instead of three times | Every run starts from fresh state, as `Schedule.toStep` does upstream (`a_reused_policy_starts_fresh_on_every_run`) |
| E2 | Waiting between `retry` and `repeat` attempts | Slept on the wall clock (`std::thread::sleep`) and ignored interrupts until the wait ended | Waits on the clock in scope, so a provided `TestClock` drives it, and an interrupt ends the wait (`retry_and_repeat_wait_on_the_provided_clock`, `an_interrupt_ends_a_retry_backoff`) |
| E3 | `on_error` on a defect or an interrupt | Ran only on a typed failure | Runs on every failure exit, as `Effect.onError` does (`on_error_runs_on_a_defect_and_an_interrupt`) |
| E4 | `catch` on a cause with more than one reason (two failing releases, a `Fail` beside an interrupt) | Passed the whole cause through uncaught | Catches the first `Fail` unless the cause holds a `Die`, as `findRecoverableError` does; `or_else_succeed`, `or_else`, `first_success_of` and the stream pulls built on it follow |
| E5 | `catch_defect` on a cause holding a `Die` beside a `Fail` or an interrupt | Passed through uncaught | Fires on the first `Die` wherever it is, as `findDefect` does |
| E6 | `result` on a cause with more than one reason | Treated as a defect | Gives `Err` of the first `Fail` unless the cause holds a `Die`, matching `Effect.result` |
| E7 (was ED1) | A cause holding both a `Die` and a `Fail`: a release or `on_exit` finalizer that fails after a defect, a typed failure whose finalizer dies, every `race_all` racer failing with a defect among them, a parallel batch whose failing body's cleanup dies, and `catch`/`result` on such a cause | The `Fail` stayed typed, so a later `map_err` still mapped it | Every `Fail` becomes a `Die` (`Cause::elect_defects`, message is the error's `Debug`), as `causeElectDefects` does, so later error handlers skip it (`tests/defect_election.rs`). Error types used with `catch`, the `on_exit`/`on_error` family, `acquire_use_release`, `or_else_succeed`, `first_success_of`, `race_all`, the `concurrency` fan-outs, metric `track*` and the stream pulls built on them now need `Debug` |

| E8 | `concurrency::all` and `partition` with `Bounded(n)`, a body failing while others are still queued | Waited out the 30 second fan-out deadline and failed with a "timed out" defect | Returns the failure as soon as the running bodies have stopped (`bounded_all_failure_with_queued_bodies_returns_the_failure_at_once`) |
| E9 | A sibling that still fails while a fan-out stops it (a typed failure from an uninterruptible region, a cleanup that dies), in `Effect::all`, `concurrency::all`, `all_in`, `for_each` and `for_each_in` (Effect #12054) | Its typed failure was dropped; only cleanup defects were appended, without election | Its reasons other than the interrupt it was sent join the cause with `Cause.combine`, then defects are elected (`Cause::absorb_sibling`); queued bodies never start and stopped siblings are joined first (`tests/effect_fan_out.rs`, `l6_concurrency.rs`). These fan-outs now need `E: PartialEq + Debug` |
| E10 | `catch_cause` on `Effect::interrupt()` inside an uninterruptible region while an outside interrupt is pending | Skipped the handler | Runs it: Effect skips recovery handlers only while the fiber is interruptible (`catch_cause_still_runs_in_a_masked_region_with_an_interrupt_pending`; found by the fan-out differential) |
| E11 | `Cause::combine` when `self` already holds equal reasons | Kept `self`'s duplicates | Dedups across both lists, as `causeCombine` does (found by the fan-out differential) |

### Divergences

None left in the generated programs. (ED1 is fixed as E7.)

Not covered by the differential: Effect settles an `all`/`forEach` item that
completes synchronously before forking the next, so an item that fails at
once keeps later items from starting. Ours starts up to the bound at once,
so such siblings start and are then stopped; the fan-out differential puts a
sleep in front of every child for this reason.
