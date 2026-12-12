//! Spock trace validation: every run of the real `MemLog` and `FileLog` is a
//! behavior of the `ours` model in `spec/durable_producer.spock`.
//!
//! tear-pbt generates the runs (and shrinks a failing one); each step is
//! logged with the reply the kernel actually gave, never a reply the spec
//! predicts, and `spock_trace::check` matches the log against the spec.
//! The `upstream` model documents the protocol itself; the ignored test at
//! the bottom shows where our kernels leave it (`cargo test -- --ignored`).

use std::path::{Path, PathBuf};

use elm_effect_journal::durable_log::{AppendError, DurableLog, FileLog, MemLog, Offset};
use serde_json::{Value, json};
use tear_pbt::prelude::*;

#[derive(Clone, Debug)]
enum Op {
    Append {
        p: &'static str,
        e: u64,
        s: u64,
        b: u64,
    },
    AppendClose {
        p: &'static str,
        e: u64,
        s: u64,
        b: u64,
    },
    Close,
    /// Drop the `n` oldest readable records (at least one stays).
    Compact(usize),
}

// The `ours`/`upstream` models bound producers to {a, b}, epochs to 0..2,
// seqs to 0..3 and bodies to 0..2; the generator stays inside them.
fn op() -> Gen<Op> {
    let triple = || {
        gens::tuple((
            gens::constant_from(["a", "b"]),
            gens::u64_range(0..=1),
            gens::u64_range(0..=2),
            gens::u64_range(0..=1),
        ))
    };
    gens::frequency([
        (8, triple().map(|(p, e, s, b)| Op::Append { p, e, s, b })),
        (
            2,
            triple().map(|(p, e, s, b)| Op::AppendClose { p, e, s, b }),
        ),
        (1, gens::constant(Op::Close)),
        (2, gens::usize_range(1..=2).map(Op::Compact)),
    ])
}

fn envelope(p: &str, e: u64, s: u64, b: u64) -> String {
    json!({ "v": 1, "producer": { "producer_id": p, "epoch": e, "seq": s }, "payload": b })
        .to_string()
}

fn spec() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../spec/durable_producer.spock")
}

/// Run `ops` on `log` and record what the code saw, step by step.
fn run(log: &dyn DurableLog, ops: &[Op]) -> spock_trace::Trace {
    let trace = spock_trace::Trace::new();
    trace.init(json!({ "closed": false, "reply": "NoReply" }));
    let mut tail: Option<String> = None;
    let reply = |r: Result<Offset, AppendError>, tail: &mut Option<String>| -> Value {
        match r {
            Ok(Offset::At(o)) => {
                if tail.as_ref().is_none_or(|t| *t < o) {
                    *tail = Some(o);
                    json!("Fresh")
                } else {
                    json!("Duplicate")
                }
            }
            Ok(other) => panic!("a sentinel offset was minted: {other:?}"),
            Err(AppendError::SeqGap { .. }) => json!("Gap"),
            Err(AppendError::StaleEpoch { .. }) => json!("Stale"),
            Err(AppendError::PayloadMismatch { .. }) => json!("Mismatch"),
            Err(AppendError::Closed) => json!("Closed"),
            Err(other) => panic!("unexpected error: {other}"),
        }
    };
    for op in ops {
        match *op {
            Op::Append { p, e, s, b } => {
                let r = reply(log.append_json(&envelope(p, e, s, b)), &mut tail);
                trace.step(
                    "append",
                    json!([p, e, s, b]),
                    json!({ "reply": r, "closed": log.is_closed() }),
                );
            }
            Op::AppendClose { p, e, s, b } => {
                let r = reply(log.append_json_and_close(&envelope(p, e, s, b)), &mut tail);
                trace.step(
                    "append_close",
                    json!([p, e, s, b]),
                    json!({ "reply": r, "closed": log.is_closed() }),
                );
            }
            Op::Close => {
                log.close().expect("close");
                trace.step(
                    "close",
                    json!([]),
                    json!({ "reply": "NoReply", "closed": true }),
                );
            }
            Op::Compact(n) => {
                let records = log.read_from(&Offset::Start).expect("read");
                // compact_before(x) keeps x, so at least one record stays.
                let n = n.min(records.len().saturating_sub(1));
                if n > 0 {
                    log.compact_before(&records[n].0).expect("compact");
                    for _ in 0..n {
                        trace.step(
                            "compact",
                            json!([]),
                            json!({ "reply": "NoReply", "closed": log.is_closed() }),
                        );
                    }
                }
            }
        }
    }
    trace
}

fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("elm-effect-conformance");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{tag}-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(path.with_extension("jsonl.lock"));
    path
}

#[tear_pbt::test]
fn memlog_runs_are_behaviors_of_the_ours_model() {
    property(gens::vec(op(), 0..=12), |cx, ops| {
        cx.collect(format!("{} ops", ops.len().min(10) / 5 * 5));
        let trace = run(&MemLog::new(), &ops);
        if let Err(e) = spock_trace::check(spec(), Some("ours"), &trace) {
            panic!("MemLog left the `ours` model:\n{e}");
        }
    })
    .check();
}

#[tear_pbt::test(runs = 40)]
fn filelog_runs_are_behaviors_of_the_ours_model() {
    property(gens::vec(op(), 0..=12), |_cx, ops| {
        let path = tmp("trace");
        let trace = {
            let log = FileLog::open(&path).expect("open");
            run(&log, &ops)
        };
        let _ = std::fs::remove_file(&path);
        if let Err(e) = spock_trace::check(spec(), Some("ours"), &trace) {
            panic!("FileLog left the `ours` model:\n{e}");
        }
    })
    .check();
}

/// Where the kernels leave the protocol itself. Expected to fail until the
/// divergences in docs/parity/conformance.md are fixed; the shrunk run it
/// prints names the first one it reaches.
#[test]
#[ignore = "documents the known divergences from upstream Durable Streams"]
fn memlog_runs_are_behaviors_of_the_upstream_protocol() {
    property(gens::vec(op(), 0..=12), |_cx, ops| {
        let trace = run(&MemLog::new(), &ops);
        if let Err(e) = spock_trace::check(spec(), Some("upstream"), &trace) {
            panic!("MemLog left the upstream protocol:\n{e}");
        }
    })
    .check();
}
