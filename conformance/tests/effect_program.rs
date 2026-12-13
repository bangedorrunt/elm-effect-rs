//! Effect program differential: elm-effect's core combinators against
//! Effect 4's own runtime (upstream source) on generated programs.
//!
//! tear-pbt generates a small program over the core primitives (`succeed`,
//! `fail`, `die`, `interrupt`, `map`, `flatMap`, `catch`, `catchCause`,
//! `catchDefect`, `orElseSucceed`, `mapError`, `ensuring`, `onExit`,
//! `onError`, `onInterrupt`, `acquireUseRelease`, `uninterruptible`,
//! `result`, `firstSuccessOf`). Both sides run it to an exit; the exit (the
//! success value, or the cause's reasons in order) and the trace of
//! finalizers and handlers that ran must agree.
//!
//! The oracle is `conformance/effect/program.ts`, run with bun on an Effect
//! checkout: set `EFFECT_SRC` to its `packages/effect/src` (the commit pinned
//! in docs/parity/upstream.toml). Without it the test is skipped.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use elm_effect::{Defect, Effect, Exit, Reason, Runtime};
use serde_json::{Value, json};
use tear_pbt::prelude::*;

#[derive(Clone, Debug)]
enum P {
    Succeed(i64),
    Fail(String),
    Die(String),
    Interrupt,
    Map(Box<P>, i64),
    Then(Box<P>, Box<P>),
    Catch(Box<P>, Box<P>, String),
    CatchCause(Box<P>, Box<P>, String),
    CatchDefect(Box<P>, Box<P>, String),
    OrElseSucceed(Box<P>, i64),
    MapError(Box<P>, String),
    Ensuring(Box<P>, String),
    OnExit(Box<P>, String),
    OnError(Box<P>, String),
    OnInterrupt(Box<P>, String),
    AcquireUseRelease {
        acquire: Box<P>,
        body: Box<P>,
        label: String,
        release_fails: bool,
    },
    Uninterruptible(Box<P>),
    Result(Box<P>),
    FirstSuccessOf(Vec<P>),
}

fn word() -> Gen<String> {
    gens::one_of(["a", "b", "c"].map(|w| gens::constant(w.to_owned())))
}

fn label() -> Gen<String> {
    gens::one_of(["f1", "f2", "f3"].map(|w| gens::constant(w.to_owned())))
}

fn leaf() -> Gen<P> {
    gens::frequency([
        (3, gens::i64_range(0..=9).map(P::Succeed)),
        (3, word().map(P::Fail)),
        (2, word().map(P::Die)),
        (1, gens::constant(P::Interrupt)),
    ])
}

fn program(depth: u32) -> Gen<P> {
    if depth == 0 {
        return leaf();
    }
    let sub = move || program(depth - 1).map(Box::new);
    gens::frequency([
        (4, leaf()),
        (
            1,
            gens::tuple((sub(), gens::i64_range(1..=5))).map(|(p, n)| P::Map(p, n)),
        ),
        (2, gens::tuple((sub(), sub())).map(|(a, b)| P::Then(a, b))),
        (
            2,
            gens::tuple((sub(), sub(), label())).map(|(p, h, l)| P::Catch(p, h, l)),
        ),
        (
            1,
            gens::tuple((sub(), sub(), label())).map(|(p, h, l)| P::CatchCause(p, h, l)),
        ),
        (
            1,
            gens::tuple((sub(), sub(), label())).map(|(p, h, l)| P::CatchDefect(p, h, l)),
        ),
        (
            1,
            gens::tuple((sub(), gens::i64_range(0..=9))).map(|(p, n)| P::OrElseSucceed(p, n)),
        ),
        (
            1,
            gens::tuple((sub(), word())).map(|(p, s)| P::MapError(p, s)),
        ),
        (
            2,
            gens::tuple((sub(), label())).map(|(p, l)| P::Ensuring(p, l)),
        ),
        (
            2,
            gens::tuple((sub(), label())).map(|(p, l)| P::OnExit(p, l)),
        ),
        (
            2,
            gens::tuple((sub(), label())).map(|(p, l)| P::OnError(p, l)),
        ),
        (
            1,
            gens::tuple((sub(), label())).map(|(p, l)| P::OnInterrupt(p, l)),
        ),
        (
            2,
            gens::tuple((sub(), sub(), label(), gens::bool())).map(
                |(acquire, body, label, release_fails)| P::AcquireUseRelease {
                    acquire,
                    body,
                    label,
                    release_fails,
                },
            ),
        ),
        (1, sub().map(P::Uninterruptible)),
        (1, sub().map(P::Result)),
        (
            1,
            gens::vec(program(depth - 1), 1..=3).map(P::FirstSuccessOf),
        ),
    ])
}

fn to_json(p: &P) -> Value {
    match p {
        P::Succeed(n) => json!({ "k": "succeed", "n": n }),
        P::Fail(e) => json!({ "k": "fail", "e": e }),
        P::Die(m) => json!({ "k": "die", "m": m }),
        P::Interrupt => json!({ "k": "interrupt" }),
        P::Map(p, n) => json!({ "k": "map", "p": to_json(p), "n": n }),
        P::Then(a, b) => json!({ "k": "then", "a": to_json(a), "b": to_json(b) }),
        P::Catch(p, h, l) => json!({ "k": "catch", "p": to_json(p), "h": to_json(h), "l": l }),
        P::CatchCause(p, h, l) => {
            json!({ "k": "catchCause", "p": to_json(p), "h": to_json(h), "l": l })
        }
        P::CatchDefect(p, h, l) => {
            json!({ "k": "catchDefect", "p": to_json(p), "h": to_json(h), "l": l })
        }
        P::OrElseSucceed(p, n) => json!({ "k": "orElseSucceed", "p": to_json(p), "n": n }),
        P::MapError(p, s) => json!({ "k": "mapError", "p": to_json(p), "s": s }),
        P::Ensuring(p, l) => json!({ "k": "ensuring", "p": to_json(p), "l": l }),
        P::OnExit(p, l) => json!({ "k": "onExit", "p": to_json(p), "l": l }),
        P::OnError(p, l) => json!({ "k": "onError", "p": to_json(p), "l": l }),
        P::OnInterrupt(p, l) => json!({ "k": "onInterrupt", "p": to_json(p), "l": l }),
        P::AcquireUseRelease {
            acquire,
            body,
            label,
            release_fails,
        } => json!({
            "k": "acquireUseRelease",
            "acquire": to_json(acquire),
            "use": to_json(body),
            "l": label,
            "releaseFails": release_fails,
        }),
        P::Uninterruptible(p) => json!({ "k": "uninterruptible", "p": to_json(p) }),
        P::Result(p) => json!({ "k": "result", "p": to_json(p) }),
        P::FirstSuccessOf(ps) => {
            json!({ "k": "firstSuccessOf", "ps": ps.iter().map(to_json).collect::<Vec<_>>() })
        }
    }
}

type Trace = Arc<Mutex<Vec<String>>>;

fn push(trace: &Trace, line: String) {
    trace.lock().unwrap_or_else(|e| e.into_inner()).push(line);
}

fn kind<A, E>(exit: &Exit<A, E>) -> &'static str {
    match exit {
        Exit::Success(_) => "success",
        Exit::Failure(cause) if cause.has_interrupts() => "interrupt",
        Exit::Failure(cause) if cause.has_dies() => "die",
        Exit::Failure(_) => "fail",
    }
}

/// `log(line)` as an effect, so it runs in program order like Effect.sync.
fn log(trace: &Trace, line: String) -> Effect<(), String> {
    let trace = Arc::clone(trace);
    Effect::sync(move || push(&trace, line))
}

fn build(p: &P, trace: &Trace) -> Effect<i64, String> {
    match p {
        P::Succeed(n) => Effect::succeed(*n),
        P::Fail(e) => Effect::fail(e.clone()),
        P::Die(m) => Effect::die(Defect::new(m.clone())),
        P::Interrupt => Effect::interrupt(),
        P::Map(p, n) => {
            let n = *n;
            build(p, trace).map(move |v| v + n)
        }
        P::Then(a, b) => {
            let b = build(b, trace);
            build(a, trace).flat_map(move |_| b)
        }
        P::Catch(p, h, l) => {
            let (h, l, trace) = (build(h, trace), l.clone(), Arc::clone(trace));
            build(p, &trace).catch(move |e| log(&trace, format!("{l}:{e}")).flat_map(move |()| h))
        }
        P::CatchCause(p, h, l) => {
            let (h, l, trace) = (build(h, trace), l.clone(), Arc::clone(trace));
            build(p, &trace).catch_cause(move |c| {
                log(&trace, format!("{l}:{}", c.reasons.len())).flat_map(move |()| h)
            })
        }
        P::CatchDefect(p, h, l) => {
            let (h, l, trace) = (build(h, trace), l.clone(), Arc::clone(trace));
            build(p, &trace).catch_defect(move |ds| {
                let first = ds.first().map(|d| d.message.clone()).unwrap_or_default();
                log(&trace, format!("{l}:{first}")).flat_map(move |()| h)
            })
        }
        P::OrElseSucceed(p, n) => {
            let n = *n;
            build(p, trace).or_else_succeed(move || n)
        }
        P::MapError(p, s) => {
            let s = s.clone();
            build(p, trace).map_err(move |e| format!("{e}{s}"))
        }
        P::Ensuring(p, l) => {
            let (l, t) = (l.clone(), Arc::clone(trace));
            build(p, trace).ensuring(move || push(&t, l.clone()))
        }
        P::OnExit(p, l) => {
            let (l, t) = (l.clone(), Arc::clone(trace));
            build(p, trace).on_exit(move |exit| push(&t, format!("{l}:{}", kind(exit))))
        }
        P::OnError(p, l) => {
            let (l, t) = (l.clone(), Arc::clone(trace));
            build(p, trace).on_error(move || push(&t, l))
        }
        P::OnInterrupt(p, l) => {
            let (l, t) = (l.clone(), Arc::clone(trace));
            build(p, trace).on_interrupt(move || push(&t, l))
        }
        P::AcquireUseRelease {
            acquire,
            body,
            label,
            release_fails,
        } => {
            let body = build(body, trace);
            let (label, release_fails, t) = (label.clone(), *release_fails, Arc::clone(trace));
            build(acquire, trace).acquire_use_release(
                move |_| body,
                move |_, exit| {
                    let line = format!("{label}:{}", kind(exit));
                    log(&t, line).flat_map(move |()| {
                        if release_fails {
                            Effect::fail(format!("{label}!"))
                        } else {
                            Effect::succeed(())
                        }
                    })
                },
            )
        }
        P::Uninterruptible(p) => build(p, trace).uninterruptible(),
        P::Result(p) => {
            elm_effect::effect::widen_infallible(build(p, trace).result().map(|r| match r {
                Ok(v) => v,
                Err(e) => -(e.len() as i64),
            }))
        }
        P::FirstSuccessOf(ps) => {
            Effect::first_success_of(ps.iter().map(|q| build(q, trace)).collect())
        }
    }
}

fn reason(r: &Reason<String>) -> String {
    match r {
        Reason::Fail(e) => format!("fail:{e}"),
        // `result` elects a typed error to a defect by rendering it; the
        // rendering is ours (`result: "a"`), the value is upstream's (`a`).
        Reason::Die(d) => format!(
            "die:{}",
            d.message.trim_start_matches("result: ").trim_matches('"')
        ),
        Reason::Interrupt { .. } => "interrupt".into(),
    }
}

fn exit_json(exit: &Exit<i64, String>) -> Value {
    match exit {
        Exit::Success(v) => json!({ "ok": v }),
        Exit::Failure(cause) => {
            json!({ "reasons": cause.reasons.iter().map(reason).collect::<Vec<_>>() })
        }
    }
}

fn ours(p: &P) -> Value {
    let trace: Trace = Arc::default();
    let exit = Runtime::run(build(p, &trace));
    let trace = trace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    json!({ "exit": exit_json(&exit), "trace": trace })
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
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("effect/program.ts");
            let mut child = Command::new("bun")
                .arg("run")
                .arg(script)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("start the Effect program oracle (bun)");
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

fn upstream(oracle: &Mutex<Oracle>, p: &P) -> Value {
    let mut o = oracle.lock().unwrap_or_else(|e| e.into_inner());
    writeln!(o.stdin, "{}", to_json(p)).expect("write to the oracle");
    o.stdin.flush().expect("flush the oracle");
    let mut answer = String::new();
    o.stdout.read_line(&mut answer).expect("read the oracle");
    serde_json::from_str(&answer).expect("oracle answers JSON")
}

/// Known, documented differences from Effect 4 (docs/parity/conformance.md).
/// `EFFECT_KNOWN=fail` turns them off.
fn known(ours: &Value, theirs: &Value) -> Option<&'static str> {
    if std::env::var("EFFECT_KNOWN").is_ok_and(|v| v == "fail") {
        return None;
    }
    // ED1: a cause holding a `Die` and a `Fail` (a failing release after a
    // defect). Effect 4 turns every `Fail` of such a cause into a `Die`
    // (`causeElectDefects`) wherever a finalizer combines into it or a
    // `catch` declines it, so later `mapError`s and merges see defects; ours
    // keeps the `Fail` typed, as `E` has no rendering to make a defect from.
    let reasons = |v: &Value, prefix: &str| {
        v["exit"]["reasons"].as_array().is_some_and(|rs| {
            rs.iter()
                .any(|r| r.as_str().is_some_and(|r| r.starts_with(prefix)))
        })
    };
    if reasons(ours, "die:")
        && reasons(ours, "fail:")
        && reasons(theirs, "die:")
        && !reasons(theirs, "fail:")
        && ours["trace"] == theirs["trace"]
    {
        return Some("ed1-defect-election");
    }
    // The same divergence seen later: once upstream elected the release's
    // `Fail` to a `Die`, an outer `mapError` no longer touches it while ours
    // still maps it (so our message carries the extra suffix), and a later
    // `result` then turns ours into a defect too. Same shape, same order, and
    // every one of our messages extends upstream's.
    let elect = |r: &str| r.replacen("fail:", "die:", 1);
    if let (Some(o), Some(t)) = (
        ours["exit"]["reasons"].as_array(),
        theirs["exit"]["reasons"].as_array(),
    ) && o.len() == t.len()
        && ours["trace"] == theirs["trace"]
        && t.iter()
            .any(|r| r.as_str().is_some_and(|r| r.starts_with("die:")))
        && o.iter()
            .zip(t)
            .all(|(o, t)| match (o.as_str(), t.as_str()) {
                (Some(o), Some(t)) => elect(o).starts_with(&elect(t)),
                _ => false,
            })
    {
        return Some("ed1-defect-election");
    }
    None
}

#[tear_pbt::test(runs = 500)]
fn generated_programs_agree_with_effect() {
    let Some(oracle) = oracle() else { return };
    property(program(3), |cx, p| {
        let theirs = upstream(oracle, &p);
        let ours = ours(&p);
        if ours != theirs
            && let Some(known) = known(&ours, &theirs)
        {
            cx.collect(format!("known: {known}"));
            return;
        }
        assert_eq!(ours, theirs, "programs disagree on\n{}", to_json(&p));
    })
    .check();
}
