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

### Divergences

| Id | Case | Protocol / reference server | Ours | Status |
|---|---|---|---|---|
| D1 | Retry of an accepted triple whose record compaction dropped | 204 duplicate (any `seq <= lastSeq`) | `SeqGap`; `Closed` when it was the closing append | Deliberate (comment in `compact_to`); needs a decision |
| D2 | New epoch with `seq != 0` | 400 Bad Request | `SeqGap` (409 class) | Error class differs |
| D4 | Stale-epoch append to a closed stream | 409 `Stream-Closed` (closed is checked first) | `StaleEpoch` (403) | Check order differs |
| D5 | Append-and-close whose triple is already accepted, stream open | 204, stream stays open | 200 with the original offset, stream closes | Behaviour differs; needs a decision |
| D6 | Replayed triple with other bytes on a closed stream | 409 `Stream-Closed` | `PayloadMismatch` | Check order differs |
| — | Same triple, other bytes, open stream | 204 (bodies are not compared) | `PayloadMismatch` | Stricter on purpose |
| — | Appends without producer headers | Allowed | `PartialIdentity` | Scope: the log only takes producer envelopes |

The Tear model masks each divergence by name (`known_bug`), so runs keep
exploring past it; `tear test conformance/Cargo.toml --masks run` turns them
back into failures. Fixing one means: change the kernel, delete its mask, and
drop its branch from the `ours` model (or the model itself once it equals
`upstream`).
