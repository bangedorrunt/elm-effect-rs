# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed (breaking)

- Defect election, as Effect 4's `causeElectDefects` (E7, was ED1 in
  `docs/parity/conformance.md`): once a cause holds a defect, its typed
  failures become defects too. This applies when a release or `on_exit`
  finalizer fails after a defect (or dies after a typed failure), when every
  `race_all` racer fails and one died, when a parallel batch's failing body
  has a cleanup that dies, and to `catch`/`result` on such a cause. New
  `Cause::elect_defects`.
  Migration: error types used with `catch`, `catch_if`, `catch_tags`,
  `or_else_succeed`, `first_success_of`, `on_exit` and the `on_error`/
  `on_exit` filters, `on_interrupt`, `acquire_use_release`, `race_all`, the
  `concurrency` fan-outs (`all`, `for_each`, ...), metric `track*` and the
  stream `catch*` pulls now need `Debug` (the defect's message is the
  error's `Debug`). Generic helpers over these add `E: std::fmt::Debug`.
- XState context patches (X9): when two transitions in one microstep write
  the same context key, the last write wins and each transition's actions
  see the context the microstep started with, as XState v6's
  `mergeContextPatch`. `DynamicMachine` always does this. Typed `Machine`s
  keep running transition actions in order on the live context unless they
  opt in with `MachineBuilder::context_patches(merge)`.

- Fan-out sibling failures, as Effect #12054 (E9 in
  `docs/parity/conformance.md`): when `Effect::all`, `concurrency::all`,
  `all_in`, `for_each` or `for_each_in` stops on its first failure, a sibling
  that still fails while it stops (a typed failure from an uninterruptible
  region, a cleanup that dies) joins the cause, minus the interrupt it was
  sent, and defects are elected. New `Cause::absorb_sibling`.
  Migration: these fan-outs now need `E: PartialEq + Debug` (merging is
  `Cause::combine`).
- `Cause::combine` dedups `self`'s own repeated reasons too, as
  `causeCombine` does (E11).

### Fixed

- `catch_cause` inside an uninterruptible region now runs its handler for
  an interrupt cause even with an outside interrupt pending, as Effect does
  (E10).
- `concurrency::all` and `partition` with `Bounded(n)`: a failure while
  bodies were still queued waited out the 30 second fan-out deadline and
  returned a "timed out" defect in place of the failure. The wait now ends
  once no body is running.

## [0.4.4] - 2026-11-24

### Added

- ADR-0008: Hardened Harel statechart engine (`elm-effect-xstate`) with compiled topology, timer tokens, and macro DX.
- `CompiledIndex` with pre-order indexing (`StateIdx`), subtree bounds, depth, and interval containment for O(1) descendant checks and canonical LCA computation (Law L7).
- `Observer` zero-cost microstep tracing trait with `MicrostepRecord`, `MicrostepKind`, `start_observed`, `step_observed`, `step_timer_observed`, and `microsteps()` (Law L8).
- `HostTimers`, `HostScheduler`, `DrivenMachine`, and monotonic `TimerToken` generation fencing with `TimerOp` and remaining-deadline resumption (`restore_remaining`) (Law L9).
- `statechart!` declarative macro with automatic hierarchical `.with_parent` wiring, payload pattern-matching, and shorthand target/action syntax.
- Machine introspection via `can(event)`, `to_machine_json()` (XState v6 MachineJSON schema), and dynamic target inspection.
- Dead letter queue (`dead_letters()`, `take_dead_letters()`) and recursive actor teardown with active timer cancellation in `ActorSystem`.
- First-class `Choice` pseudo-states (transient decision vertices evaluated before entering child targets).

### Changed

- Statechart transition matching isolates unhandled events on typed `after` states without spurious wildcard matches.
- Multi-branch `after` transitions evaluate guards in definition order until a condition matches or fall back to default branch (Law L4).
- Intra-macrostep netting collapses ephemeral `Cancel` and `Start` directives for the same timer within one macrostep (Law L11).
- `FileLog` implements `Drop` to explicitly unlock journal fence before file close.
- Workspace crates bumped 0.4.3 to 0.4.4.

[0.4.4]: https://github.com/bangedorrunt/elm-effect-rs/compare/v0.4.3...v0.4.4

## [0.4.3] - 2026-11-11

### Added

- `FiberRef`: mutable state scoped to one fiber, with `get`, `set`, `update`,
  `modify`, and `locally`. A child inherits the parent's value at fork,
  including a detached child; later changes stay local to the fiber that makes
  them. `locally` restores the previous value on both success and typed
  failure. Use `Reference` for read-only ambient configuration and `Ref` for
  shared state.
- `Deferred::wait_exit` and `Deferred::wait_exit_interruptible`. The full
  recorded `Exit` is available without conflating a typed failure, defect, or
  interrupt with success, and a waiting fiber can be interrupted instead of
  parking until a completion that may never arrive.
- `Stream::from_change_stream` and `Stream::from_pubsub`: pull-stream bridges
  over the existing `ChangeStream` and `PubSub` primitives. The
  `ChangeStream` lease unsubscribes on drop; the `PubSub` bridge unsubscribes
  when the subscription ends or the stream is dropped.
- `Cache` and `ScopedCache` with single-flight lookups, TTL, LRU eviction,
  explicit set/invalidate, and scope-cleared entries. `Cache::cache_errors`
  opts a caller into storing failures.
- `Pool` with bounded reuse and an RAII `Pooled` guard, plus `Latch` with
  release/open wait semantics and fiber-interrupt observation.
- `Request`, `Resolver` (`RequestResolver`), `Entry`, `RequestStore`,
  `MemoryRequestStore`, `request`, and `request_unchecked`: batched requests
  with grouping, bounded batches, delay, cache, persistence, and cancellation.
- `RcMap`, `RcRef`, `RcMapOptions`, and `LookupFailure`: keyed,
  reference-counted resources with idle TTL, capacity, and generation-safe
  invalidation.
- `FiberMap`, `FiberSet`, and `Sink` are public at the crate root. The
  `prelude` re-exports the core carrier, the policy module, and `effect!`.
- `Program::failure_for(cmd, failure)`: the failure hook now receives the
  command the loop was running when it still holds one. A durable append
  rejection is reported with the intent's `Durability::key`, so a fold can
  attribute the refusal to the send it names instead of guessing from the
  error text. The default drops the command and calls `Program::failure`, so
  existing programs are unchanged.
- The accepted [kernel envelope](docs/parity/kernel-envelope.md): 16 laws,
  32 curated verbs, and 21 machines, with 11 Effect-sourced and 5 native laws.
  It replaces the withdrawn 100% upstream-parity claim.

### Changed

- The cache, crypto, fiber-map, fiber-ref, fiber-set, latch, policy, pool,
  pub-sub, rc-map, request, and sink modules are public at the crate root.
- `observability::Counter`, `Gauge`, and `MetricRegistry` are now
  `AtomicCounter`, `AtomicGauge`, and `AtomicMetricRegistry`, so the
  service-backed helper cannot be mistaken for the canonical `metric` API.
- `Crypto::digest` now returns `CryptoError::Unsupported` for algorithms other
  than SHA-256 instead of silently producing a SHA-256 digest.
- Workspace crates bumped 0.4.2 to 0.4.3.
- Guides, skills, and parity docs were revised for this release: current
  versions, the new primitive sections, corrected relative links, and the
  kernel-envelope boundary.

### Fixed

- `Deferred::wait` now ends with the waiting fiber's interrupt instead of
  parking forever when the deferred is never completed. It still panics on a
  non-success outcome; use `wait_exit` to inspect the whole outcome.
- A guide link to the statechart reference and a lease-fencing link to ADR-0005
  no longer point at nonexistent paths.

[0.4.3]: https://github.com/bangedorrunt/elm-effect-rs/compare/v0.4.2...v0.4.3

## [0.4.2] - 2026-11-10

### Added

- `OurEngine::query_lease` and `LeaseStatus` for read-only lease diagnostics
  (`Active`, `Expired`, or `Unheld`) without mutating storage or fences.
- `SagaCoordinator` for recording completed, failed, and skipped saga steps
  and emitting a strict LIFO `SagaPlan`. Duplicate step keys are refused.

[0.4.2]: https://github.com/bangedorrunt/elm-effect-rs/compare/v0.4.1...v0.4.2

## [0.4.1] - 2026-11-03

### Fixed
- **One writer per file log (`elm-effect-rs-journal-one-writer-ab5r`).** `FileLog::open` takes an exclusive advisory fence on the sibling `<journal>.lock` for the handle's lifetime and refuses a second open with a `Storage` error naming the fence. The journal inode itself cannot hold the lock: compaction renames over the file. Two writers each appending at their own offset had spliced records into a line no reader can admit (the failure that wedged chiebukuro's memory pipelines). The `http_stream` restart test now waits for the fence instead of racing the server's lingering connection threads.

## [0.4.0] - 2026-10-25

### Added

- `MetricRegistry::len` and `is_empty`. The series count is the number that
  grows with attribute cardinality; the registry still imposes no ceiling of
  its own, and its docs say so beside `clear`.
- A CI workflow (`.github/workflows/ci.yml`) running the suite, clippy with
  `-D warnings`, and `cargo fmt --check`, plus a workspace self-audit test that
  runs every `elm-effect-lints` rule over `crates/*/src` and
  `crates/*/examples`. The lint crate now has a caller instead of only tests.
- `#![warn(missing_docs)]` in all three library crates, with every public
  item documented.
- HTTP rejection tests: oversized declared body, chunked transfer encoding,
  malformed request line, over-long header line, too many headers, unknown
  path, unknown method, unknown offset token.
- `std::error::Error` for `ProviderError`, `QueueError`, and `RemoteError<E>`.
- A compile-fail doctest pinning `Loop: !Send` (and `Subscriber`), so the
  single-threaded promise cannot drift unnoticed.
- Durable stream closure on the real log: `DurableLog::close`,
  `append_json_and_close`, `status`, and `is_closed`. `AppendError::Closed`
  refuses a later append, bytes before the close stay readable, and `FileLog`
  persists the pair in one line (a sealed append) or as a close marker. The
  closure laws in `laws::closing` run each kernel on a fresh log.
- Catch-up pages: `DurableLog::read_page` and `Page` return bounded records,
  a resume cursor that stays valid on an empty tail, `up_to_date`, and
  `closed` (EOF). `Offset::Now` resolves to the last existing record, so a
  live reader catches the next append instead of skipping it.
- An HTTP/SSE adapter over one log: `elm_effect_journal::http::HttpServer`
  serves catch-up pages, long-poll reads (`?live=long-poll&timeout=<seconds>`),
  append, close, HEAD, and a live SSE tail at `/stream`. It is dependency-free
  and binds wherever the caller asks.
- Exit-aware scope finalizers: `ScopeExit` and `ScopeOutcome`, plus
  `add_finalizer_with_exit` on `Scope`, `Ctx`, and `FiberHandle`, and
  `Scope::close_with`. A release sees success, typed-failure count, defects,
  and interruption; a direct close or `Drop` reports `Unknown`.
  `Scope::add_finalizer_effect_with_exit` gives effect releases the same view.
- `Effect::all` and `Effect::all_discard`: effect-level fan-out with ordered
  results, `Concurrency::Bounded(n)` children, and fail-fast interruption of
  live siblings.

### Removed

- The `tokio` feature. It gated `fiber`, `runtime`, `scope`, `layer`,
  `concurrency` and the rest, but not the code naming them, so
  `--no-default-features` failed with 19 type errors. Tokio is a plain
  dependency; ADR-0002's no-default-features witness is withdrawn and the
  installation guide no longer lists a feature.
- `journal::epoch` (`EpochLog`, `Fence`, `Appended`). It was a second
  producer-fence implementation that disagreed with the real log (it accepted
  a `seq` gap that `MemLog`/`FileLog` reject) and had no consumer outside its
  own test. `Store::admit` is the one fence.
- `journal::stream` (`Stream`, `Gone`, `Read`, `Snapshot`, `StreamError`). A
  third log model, exercised only by one test; `Status` moved into
  `durable_log` and the rest is gone. `Gone`/retention and soft-delete were
  never reachable from the loop or the HTTP adapter.
- `supervision` (`Supervisor`, `ChildSnapshot`, `Escalation`). Its own doc
  said shutdown was not wired to it; no runtime path used it.
- The port ledger: `conformance/` (3.9 MB of TSV/TOML and 19 scripts) and the
  `elm-effect-conformance` crate. The behavior tests themselves stay; only the
  bookkeeping and its four gates are gone.
- The `stm` feature and module, with its six test files: 2,503 source lines
  and 208 public items, with no consumer outside its own tests. `Effect::tx`
  and `Effect::tx_retry` went with it.
- Public foundation types with no consumer: `Predicate`, `Matcher`, `Filter`,
  `Differ`, and `Tagged` (with `tagged`).
- The unused `durable_log::ProducerId` bundle. The log parses the same three
  fields into its admission state; no caller constructed the type.
- The test-only function helpers from `foundation`: `identity`, `constant`,
  `const_true`, `const_false`, `const_null`, `const_unit`, `flip`,
  `flip_curried`, `compose`, `tupled`, `untupled`, `absurd`, `apply`, `sk`,
  `hole`, `memoize`, `memoize_idempotent`, `reverse_ordering`, and
  `match_ordering`. `pipe!` and `flow!` stay.
- `port_*` test names, replaced with the module each one covers.

### Changed

- `JournalStore::attempt` takes the row's `generation` and refuses a mismatch,
  like `settle`. A zombie that lost its lease could previously spend the live
  holder's attempt budget and dead-letter its row.
- `JournalStore::read(offset)` answers the row as it was at that offset. It
  used to look the key up in the current row map, so an old offset returned a
  later state and a `Row::offset` that disagreed with the offset read.
- `Provider` and `ProviderError` are re-exported from the crate root, beside
  `Config` and `ConfigError`.
- `Loop::snapshot` is refused while the loop is halted, and a drain that
  finishes clears the halt. One transient append error used to disable
  compaction for the life of the loop.
- `Loop` and `Subscriber` document that they are `!Send`/`!Sync`.
- `HttpServer::shutdown` documents that it returns before live connection
  threads exit (SSE and long-poll on their next poll, a half-sent request on
  its 30-second read timeout), and that they hold their own `Arc` to the log.
- Workspace crates bumped 0.3.0 to 0.4.0. The public removals below are why
  this is a breaking release under 0.x.
- `Runtime::run` and `Runtime::run_main` execute the effect on a fiber, like
  the managed edge. `with_fiber`, `fork_child`, `race`, `timeout`, and
  `Effect::all` now work at the static edge instead of dying with "outside a
  fiber"; a body that returns success after interrupt lands exits interrupted,
  and its exit-aware finalizers see that interrupt.
- `config::LogLevel` and `observability::LogLevel` are one type, defined in
  `log_level` and re-exported from both paths and the crate root. The variant
  is `Warn`; `parse` accepts both `Warn` and `Warning`.
- `ExecutionPlan` is renamed `AttemptPlan`, exported with `NoAttempts` and
  `Planned` from the crate root. The local type is a bounded attempt budget,
  not Effect 4's multi-step `ExecutionPlan` (fallback layers, `while`,
  schedule, metadata), and the name no longer promises otherwise.
- `ManagedRuntime::run` now executes the effect on a fiber, so `with_fiber`,
  `fork_child`, `race`, and `timeout` work at the managed edge. `run_fork`
  accepts any requirement channel, not only `()`.
- Elm loop command windows run as fibers of the loop's runtime instead of
  scoped OS threads. A command can use the fiber-only combinators and is
  supervised like any other effect.

### Fixed

- `HttpServer` answers a connection that arrives before its request bytes do,
  on platforms where `accept()` inherits the listener's non-blocking flag
  (macOS/BSD). The first read could fail with `EAGAIN` and the connection was
  closed without a response, so a client saw an empty reply whenever the
  accept won the race against its write; under CPU load that was roughly one
  run in three. Linux does not inherit the flag, which is why CI could not see
  it. A read timeout now answers `408` instead of closing silently, and a
  transient accept error (`EINTR`, `ECONNABORTED`) no longer stops the accept
  loop for the life of the server.
- `HttpServer` no longer reserves the declared request body up front. A single
  `Content-Length` header could pin eight megabytes per connection for the
  read timeout; the body now grows with the bytes that actually arrive, and a
  short body is a 400.
- `Duration::times` on an exact `Nanos` value falls back to milliseconds when
  the product overflows `i128` instead of wrapping to a negative duration.
- `number_order`, `string_order`, and `boolean_order` returned `Greater` for
  equal values. That made `is_less_than_or_equal` false for a tie, excluded
  bounds from `is_between`, skipped `clamp`'s own value, and stopped
  `Order::combine` before its tie-breaker.
- The Elm loop reconciles `AppendError::Unavailable` against the log before
  retrying. A landed append with a lost acknowledgement is no longer reported
  as `NotAppended`; an answer that stays unknown reaches the fold as the new
  `Failure::Unknown`; a matching producer triple with a different payload is
  a `PayloadMismatch`, not a second append.
- Doorbell wake drops recorded on this tracker were fixed in flywheel, not in this crate. The cumulative audit counter cannot return to zero. Restart no longer waits behind a full watch queue: flywheel `82a8f9e14df7a873f08ed03a808acb45ca0e2dee` rings death on a side bell. Earlier stops are `6cbb974a2051918e358962d7de2d7ea97f0addd7` (condemned consumer stops) and `9c1bccd2fbf36d016fb8f001ec219c129c1d361d` (quiet watches do not fsync).

[0.4.0]: https://github.com/bangedorrunt/elm-effect-rs/compare/v0.3.0...v0.4.0

## [0.3.0] - 2026-10-24

The conformance ledger is closed. The phase-13 gate (`port_rows_are_matched`)
now runs un-ignored: every port-like module with a pin test is `matched`, every
module the ledger cannot speak for is named in `modules-without-rows.tsv`, and
no behavior row is `unported` (9,970 rows: 1,507 ported, 8,298
not-applicable, 56 skipped-upstream). The 0.2.0 claim of behavior parity was
not enforced by this gate; it is now.

### Added

- `Duration`: `max`, `min`, `clamp`, `equals`, `between`, the four relational
  predicates, and `combiner_max`/`combiner_min`/`reducer_sum`.
- `Equivalence::struct_` and `Order::struct_`: named-field comparisons that
  ignore extra keys. `Order::combine` now runs its tie-breaker only when the
  first criterion ties.
- `Fiber::wait_interrupted`, plus a per-fiber wake signal. `request_interrupt`
  and `mark_done` notify it, so a parked fiber is released by the event itself.

### Changed

- Fibers no longer poll their interrupt flag every 10 ms. The race/timeout
  loops, await-children, callback, layer-memo waiters, queue and semaphore
  interruptible waits, and both clocks subscribe to the fiber's notification.
  A raw thread outside a fiber keeps the bounded wait because it has no source
  to subscribe to. `race_deadline` keeps a 10 ms tick only for the clock
  deadline, which exposes no notification channel.
- Workspace crates bumped 0.2.0 → 0.3.0 (conformance stays 0.0.0).

### Fixed

- `Order::combine` evaluated its second criterion even when the first decided,
  so a side-effecting tie-breaker ran on every comparison.

[0.3.0]: https://github.com/bangedorrunt/elm-effect-rs/compare/v0.2.0...v0.3.0

## [0.2.0] - 2026-10-17

Behavior parity with the Effect v4.0.0 test suite is complete
(`conformance/behavior-tests.tsv`: 0 unported rows, witness and ledger green).

### Added

- MCP server runtime: in-memory transport, version negotiation, initialize
  handshake, capability advertisement, ping (`mcp_server`), plus tool,
  prompt, resource, logging, and sampling handler registries
  (`mcp_handlers`) and server assembly wiring them together
  (`mcp_assembly`), with idempotent `call_tool_with_id` dedupe.
- JSON Schema compiler: `compile`/`compile_multi` over `SchemaKind` with
  `$defs` hoisting, constraints, unions, tuples, and multi-document shared
  definitions; OpenAPI generation (`openapi.rs`) with reference policy,
  version gating, and spec caching.
- First-class `SchemaKind::TemplateLiteral` with conversion, revival,
  compilation to `pattern`, and template-keyed `patternProperties`.
- FileSystem port: temp dirs/files, scoped cleanup guard, access checks,
  write flags (`w`/`r+`/`r`/`a`/`wx`), and non-clobbering copy.
- Effect runtime hardening: `MaskGuard` for panic-safe masking,
  self-masking `Scope::close`, bounded shutdown with straggler ids,
  `merge_with_deadline`, fiber supervision tree with dump, fenced journal
  and cluster claims, order-insensitive `Provide` with
  construction-time double-provision errors.
- Test world: `TestRandom` (seeded + scripted), `random_layer`,
  `TestContext`, `TestLive`; `Decode.collect` now accumulates at depth;
  single fallible `try_encode` (panicking `encode` removed).
- Facade wiring: orphan modules (`channel`, `cache`, `graph`, …) now
  compile as part of the `elm-effect` lib crate.

### Fixed

- MCP `call_tool` re-ran handlers on resent JSON-RPC ids; now single-flight.
- `Scope::close` ran finalizers interruptible except at one call site.
- Journal/cluster claims could be stolen or resurrected; now fenced by
  generation and lease checks.
- SQL rollback failure discarded the original error; now preserved with
  the store marked unknown.

### Changed

- Hand-rolled Base64 tables replaced with the `base64` crate.
- Removed dead code: `GetIdentityRootSecretMaterial` memoizer,
  `decode_base64_url` helper, `file_size_from_input`/`oversized_ok` and
  their keep-alive shims.
- Workspace crates bumped 0.1.0 → 0.2.0 (conformance stays 0.0.0,
  internal tool).

[0.2.0]: https://github.com/bangedorrunt/elm-effect-rs/compare/v0.1.0...v0.2.0
