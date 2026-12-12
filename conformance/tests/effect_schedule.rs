//! Schedule differential: elm-effect's `Schedule` against Effect's own
//! `Schedule` (upstream source) on generated schedules and clocks.
//!
//! tear-pbt generates a schedule term (`recurs`, `spaced`, `exponential`,
//! `fibonacci`, `fixed`, `windowed`, `during`, `duration`, `once`, `forever`, and
//! `upTo`, `max`, `min`, `concat` over them) and the timestamps of successive steps. Both
//! sides step it; each step's delay in milliseconds, or the step at which the
//! schedule completes, must agree.
//!
//! The oracle is `conformance/effect/oracle.ts`, run with bun on an Effect
//! checkout: set `EFFECT_SRC` to its `packages/effect/src` (the commit pinned
//! in docs/parity/upstream.toml). Without it the test is skipped.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

use elm_effect::{Decision, Duration, Schedule};
use serde_json::{Value, json};
use tear_pbt::prelude::*;

#[derive(Clone, Debug)]
enum Term {
    Recurs(u64),
    Spaced(u64),
    Exponential(u64),
    Fibonacci(u64),
    Forever,
    Fixed(u64),
    Windowed(u64),
    During(u64),
    Duration(u64),
    Once,
    UpTo(u64, Box<Term>),
    Max(Box<Term>, Box<Term>),
    Min(Box<Term>, Box<Term>),
    Concat(Box<Term>, Box<Term>),
}

fn leaf() -> Gen<Term> {
    let ms = || gens::frequency([(1, gens::constant(0u64)), (6, gens::u64_range(1..=200))]);
    gens::one_of([
        gens::u64_range(0..=4).map(Term::Recurs),
        ms().map(Term::Spaced),
        gens::u64_range(1..=50).map(Term::Exponential),
        gens::u64_range(1..=50).map(Term::Fibonacci),
        ms().map(Term::Fixed),
        ms().map(Term::Windowed),
        ms().map(Term::During),
        ms().map(Term::Duration),
        gens::constant(Term::Once),
        gens::constant(Term::Forever),
    ])
}

fn term(depth: u32) -> Gen<Term> {
    if depth == 0 {
        return leaf();
    }
    let sub = move || term(depth - 1);
    gens::frequency([
        (3, leaf()),
        (
            1,
            gens::tuple((gens::u64_range(0..=4), sub())).map(|(n, t)| Term::UpTo(n, Box::new(t))),
        ),
        (
            1,
            gens::tuple((sub(), sub())).map(|(a, b)| Term::Max(Box::new(a), Box::new(b))),
        ),
        (
            1,
            gens::tuple((sub(), sub())).map(|(a, b)| Term::Min(Box::new(a), Box::new(b))),
        ),
        (
            1,
            gens::tuple((sub(), sub())).map(|(a, b)| Term::Concat(Box::new(a), Box::new(b))),
        ),
    ])
}

fn to_json(t: &Term) -> Value {
    match t {
        Term::Recurs(n) => json!({ "k": "recurs", "n": n }),
        Term::Spaced(ms) => json!({ "k": "spaced", "ms": ms }),
        Term::Exponential(ms) => json!({ "k": "exponential", "ms": ms }),
        Term::Fibonacci(ms) => json!({ "k": "fibonacci", "ms": ms }),
        Term::Forever => json!({ "k": "forever" }),
        Term::Fixed(ms) => json!({ "k": "fixed", "ms": ms }),
        Term::Windowed(ms) => json!({ "k": "windowed", "ms": ms }),
        Term::During(ms) => json!({ "k": "during", "ms": ms }),
        Term::Duration(ms) => json!({ "k": "duration", "ms": ms }),
        Term::Once => json!({ "k": "once" }),
        Term::UpTo(n, t) => json!({ "k": "upTo", "times": n, "of": to_json(t) }),
        Term::Max(a, b) => json!({ "k": "max", "a": to_json(a), "b": to_json(b) }),
        Term::Min(a, b) => json!({ "k": "min", "a": to_json(a), "b": to_json(b) }),
        Term::Concat(a, b) => json!({ "k": "concat", "a": to_json(a), "b": to_json(b) }),
    }
}

fn build(t: &Term) -> Schedule<(), ()> {
    let ms = |ms: u64| Duration::from_millis(ms);
    match t {
        Term::Recurs(n) => Schedule::recurs(*n).ignore_output(),
        Term::Spaced(d) => Schedule::spaced(ms(*d)).ignore_output(),
        Term::Exponential(d) => Schedule::exponential(ms(*d)).ignore_output(),
        Term::Fibonacci(d) => Schedule::fibonacci(ms(*d)).ignore_output(),
        Term::Forever => Schedule::forever().ignore_output(),
        Term::Fixed(d) => Schedule::fixed(ms(*d)).ignore_output(),
        Term::Windowed(d) => Schedule::windowed(ms(*d)).ignore_output(),
        Term::During(d) => Schedule::during(ms(*d)).ignore_output(),
        Term::Duration(d) => Schedule::duration(ms(*d)).ignore_output(),
        Term::Once => Schedule::once(),
        Term::UpTo(n, t) => build(t).up_to_times(*n),
        Term::Max(a, b) => build(a).max(build(b)).ignore_output(),
        Term::Min(a, b) => build(a).min(build(b)).ignore_output(),
        Term::Concat(a, b) => build(a).concat(build(b)),
    }
}

/// Each step's delay in ms, `null` at the step that completes.
fn ours(t: &Term, nows: &[u64]) -> Value {
    let schedule = build(t);
    let mut step = schedule.to_step();
    let mut out = Vec::new();
    for &now in nows {
        match step.step(now as f64, &()) {
            Decision::Continue { duration, .. } => out.push(json!(duration.to_millis())),
            Decision::Done { .. } => {
                out.push(Value::Null);
                break;
            }
        }
    }
    json!(out)
}

/// A run as numbers, so `5` and `5.0` compare equal; an oracle error stays
/// as text and never matches.
fn steps(run: &Value) -> Result<Vec<Option<f64>>, String> {
    run.as_array()
        .map(|steps| steps.iter().map(Value::as_f64).collect())
        .ok_or_else(|| run.to_string())
}

struct Oracle {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

fn oracle() -> Option<&'static Mutex<Oracle>> {
    static ORACLE: OnceLock<Option<Mutex<Oracle>>> = OnceLock::new();
    ORACLE
        .get_or_init(|| {
            if std::env::var_os("EFFECT_SRC").is_none() {
                eprintln!("skipping: set EFFECT_SRC (see the test's doc comment)");
                return None;
            }
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("effect/oracle.ts");
            let mut child = Command::new("bun")
                .arg("run")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("start the Effect oracle (bun)");
            let stdin = child.stdin.take().expect("oracle stdin");
            let stdout = BufReader::new(child.stdout.take().expect("oracle stdout"));
            Some(Mutex::new(Oracle {
                _child: child,
                stdin,
                stdout,
            }))
        })
        .as_ref()
}

fn upstream(oracle: &Mutex<Oracle>, t: &Term, nows: &[u64]) -> Value {
    let mut o = oracle.lock().unwrap_or_else(|e| e.into_inner());
    let line = json!({ "schedule": to_json(t), "nows": nows }).to_string();
    writeln!(o.stdin, "{line}").expect("write to the oracle");
    o.stdin.flush().expect("flush the oracle");
    let mut answer = String::new();
    o.stdout.read_line(&mut answer).expect("read the oracle");
    serde_json::from_str(&answer).expect("oracle answers JSON")
}

/// Step timestamps: start anywhere, then move forward by generated gaps.
fn nows() -> Gen<Vec<u64>> {
    gens::tuple((
        gens::u64_range(0..=1000),
        gens::vec(
            gens::frequency([(1, gens::constant(0u64)), (4, gens::u64_range(1..=300))]),
            1..=8,
        ),
    ))
    .map(|(start, gaps)| {
        let mut now = start;
        let mut out = vec![now];
        for gap in gaps {
            now += gap;
            out.push(now);
        }
        out
    })
}

#[tear_pbt::test(runs = 500)]
fn generated_schedules_agree_with_effect() {
    let Some(oracle) = oracle() else { return };
    property(gens::tuple((term(2), nows())), |_cx, (t, nows)| {
        let theirs = steps(&upstream(oracle, &t, &nows));
        let ours = steps(&ours(&t, &nows));
        assert_eq!(
            ours,
            theirs,
            "schedules disagree (delays in ms, None = done) on\n{}",
            json!({ "schedule": to_json(&t), "nows": nows })
        );
    })
    .check();
}
