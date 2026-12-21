//! Law L13 (fan-out part): `all` defaults to sequential; bounds are explicit.
//!
//! Bodies are fiber closures (sync `Effect`s cannot suspend, so they are the
//! wrong seam for a suspension test). The sequential test observes from
//! another thread: while the first body is parked, the second must not have
//! started.

#[allow(clippy::type_complexity)]
#[path = "../src/concurrency.rs"]
mod concurrency;

use concurrency::{Concurrency, all, for_each};
use elm_effect::{Cause, Ctx, Defect, Duration, Exit, FiberHandle, ForkOpts, Reason, Runtime};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[test]
fn all_without_concurrency_is_sequential() {
    let rt = Runtime::new();
    let release = Arc::new(AtomicBool::new(false));
    let worker_release = release.clone();
    let started_second = Arc::new(AtomicBool::new(false));
    let probe_second = started_second.clone();

    // Run the fan-out on a worker thread so this thread can observe order.
    let worker = std::thread::spawn(move || {
        all(
            &rt,
            vec![
                Box::new(move |ctx: &elm_effect::Ctx| -> Exit<i32, String> {
                    while !worker_release.load(Ordering::SeqCst) {
                        if ctx.is_interrupted() {
                            return Exit::Failure(Cause::interrupt(None));
                        }
                        std::thread::park_timeout(std::time::Duration::from_millis(1));
                    }
                    Exit::succeed(1)
                }) as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>,
                Box::new(move |_: &elm_effect::Ctx| -> Exit<i32, String> {
                    probe_second.store(true, Ordering::SeqCst);
                    Exit::succeed(2)
                }) as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>,
            ],
            Concurrency::Sequential,
        )
    });
    // The first body is parked; the second must not have started.
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        !started_second.load(Ordering::SeqCst),
        "second effect started while the first was suspended"
    );
    release.store(true, Ordering::SeqCst);
    let exit = worker.join().expect("worker thread");
    assert_eq!(exit, Exit::Success(vec![1, 2]));
    assert!(started_second.load(Ordering::SeqCst));
}

#[test]
fn all_with_bound_respects_bound() {
    let rt = Runtime::new();
    // Bound 1 behaves like sequential: completion order matches input order.
    let exit = all(
        &rt,
        vec![
            Box::new(|_: &elm_effect::Ctx| Exit::<i32, String>::succeed(1))
                as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>,
            Box::new(|_: &elm_effect::Ctx| Exit::<i32, String>::succeed(2))
                as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>,
        ],
        Concurrency::Bounded(1),
    );
    assert_eq!(exit, Exit::Success(vec![1, 2]));
}

#[test]
fn fanout_peak_in_flight() {
    let rt = Runtime::new();
    let current = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut bodies = Vec::new();
    for _ in 0..5 {
        let cur = current.clone();
        let pk = peak.clone();
        bodies.push(Box::new(move |ctx: &elm_effect::Ctx| -> Exit<i32, String> {
            let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
            pk.fetch_max(now, Ordering::SeqCst);
            let mut waited = 0;
            while waited < 20 && !ctx.is_interrupted() {
                std::thread::park_timeout(std::time::Duration::from_millis(1));
                waited += 1;
            }
            cur.fetch_sub(1, Ordering::SeqCst);
            Exit::succeed(1)
        })
            as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>);
    }
    let exit = all(&rt, bodies, Concurrency::Bounded(2));
    assert_eq!(exit, Exit::Success(vec![1, 1, 1, 1, 1]));
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "peak in flight exceeds bound"
    );
}

#[test]
fn all_fails_fast_and_releases_rest() {
    let rt = Runtime::new();
    let released = Arc::new(AtomicBool::new(false));
    let worker_released = released.clone();
    let sibling_up = Arc::new(AtomicBool::new(false));
    let fail_after_up = sibling_up.clone();
    let body_up = sibling_up.clone();
    let exit = all(
        &rt,
        vec![
            Box::new(move |ctx: &elm_effect::Ctx| -> Exit<i32, String> {
                // Wait until the sibling registered its finalizer: the
                // interrupt below must release something real, deterministically.
                while !fail_after_up.load(Ordering::SeqCst) {
                    if ctx.is_interrupted() {
                        return Exit::Failure(Cause::interrupt(None));
                    }
                    std::thread::park_timeout(std::time::Duration::from_millis(1));
                }
                Exit::Failure(Cause::fail("boom".to_string()))
            }) as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>,
            Box::new(move |ctx: &elm_effect::Ctx| -> Exit<i32, String> {
                ctx.add_finalizer(move || worker_released.store(true, Ordering::SeqCst));
                body_up.store(true, Ordering::SeqCst);
                while !ctx.is_interrupted() {
                    std::thread::park_timeout(std::time::Duration::from_millis(1));
                }
                Exit::Failure(Cause::interrupt(None))
            }) as Box<dyn FnOnce(&elm_effect::Ctx) -> Exit<i32, String> + Send>,
        ],
        Concurrency::Unbounded,
    );
    // First failure wins; the sibling was interrupted and released.
    assert_eq!(exit, Exit::Failure(Cause::fail("boom".to_string())));
    assert!(released.load(Ordering::SeqCst));
}

#[test]
fn for_each_mirrors_bounds() {
    let rt = Runtime::new();
    let exit = for_each(&rt, vec![1, 2, 3], Concurrency::Sequential, |a: i32, _| {
        Exit::<i32, Infallible>::succeed(a * 10)
    });
    assert_eq!(exit, Exit::Success(vec![10, 20, 30]));
}

#[test]
fn for_each_sequential_preserves_input_order() {
    // Effect.forEach([1, 2, 3], succeed) === [1, 2, 3]
    let rt = Runtime::new();
    let exit = for_each(&rt, vec![1, 2, 3], Concurrency::Sequential, |a: i32, _| {
        Exit::<i32, Infallible>::succeed(a)
    });
    assert_eq!(exit, Exit::Success(vec![1, 2, 3]));
}

#[test]
fn for_each_unbounded_runs_every_item() {
    // concurrency "unbounded" starts every item; the result keeps input order.
    let rt = Runtime::new();
    let exit = for_each(&rt, vec![1, 2, 3], Concurrency::Unbounded, |a: i32, _| {
        Exit::<i32, Infallible>::succeed(a)
    });
    assert_eq!(exit, Exit::Success(vec![1, 2, 3]));
}

#[test]
fn for_each_bounded_respects_the_bound() {
    // concurrency 2 caps the workers without changing the collected order.
    use std::sync::atomic::AtomicUsize;
    let current = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let rt = Runtime::new();
    let exit = for_each(&rt, vec![1, 2, 3, 4, 5], Concurrency::Bounded(2), {
        let (current, peak) = (Arc::clone(&current), Arc::clone(&peak));
        move |a: i32, _ctx: &Ctx| {
            let (current, peak) = (Arc::clone(&current), Arc::clone(&peak));
            Exit::<i32, Infallible>::Success({
                let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                current.fetch_sub(1, Ordering::SeqCst);
                a
            })
        }
    });
    assert_eq!(exit, Exit::Success(vec![1, 2, 3, 4, 5]));
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "a bound of 2 must never run more than two at once"
    );
}

/// A failure with bodies still queued ends the run at once. The wait used to
/// count answers up to the number of bodies, so the queued ones that never
/// start kept it waiting out its 30 second deadline, which then replaced the
/// failure with a "timed out" defect.
#[test]
fn bounded_all_failure_with_queued_bodies_returns_the_failure_at_once() {
    let rt = Runtime::new();
    let queued_ran = Arc::new(AtomicBool::new(false));
    let probe = queued_ran.clone();
    let started = std::time::Instant::now();
    let exit = all(
        &rt,
        vec![
            Box::new(|_: &Ctx| Exit::<i32, String>::Failure(Cause::fail("boom".into())))
                as concurrency::Body<i32, String>,
            Box::new(move |_: &Ctx| {
                probe.store(true, Ordering::SeqCst);
                Exit::succeed(2)
            }),
        ],
        Concurrency::Bounded(1),
    );
    assert_eq!(exit, Exit::Failure(Cause::fail("boom".to_string())));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the failure waited out the fan-out deadline"
    );
    assert!(
        !queued_ran.load(Ordering::SeqCst),
        "a queued body ran after the failure"
    );
}

/// `partition` stops on a defect the same way, and had the same wait.
#[test]
fn bounded_partition_defect_with_queued_bodies_returns_the_defect_at_once() {
    let rt = Runtime::new();
    let started = std::time::Instant::now();
    let exit = concurrency::partition(
        &rt,
        vec![
            Box::new(|_: &Ctx| Exit::<i32, String>::Failure(Cause::die(Defect::new("bad"))))
                as concurrency::Body<i32, String>,
            Box::new(|_: &Ctx| Exit::succeed(2)),
        ],
        Concurrency::Bounded(1),
    );
    assert_eq!(exit, Exit::Failure(Cause::die(Defect::new("bad"))));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "the defect waited out the fan-out deadline"
    );
}

// Effect #12054: once the first failure stops a fan-out, a sibling that still
// fails while it stops joins the cause (minus the interrupt it was sent). The
// detached `all`, the in-fiber `all_in` and `for_each_in` all keep it.

/// Bodies for the case: index 0 fails "first" once index 1 is running; index
/// 1 ignores the interrupt for 100 ms (as an uninterruptible region would)
/// and then fails "sibling"; index 2 waits to be interrupted.
fn stopping_siblings(item: usize, ctx: &Ctx, up: &AtomicBool) -> Exit<i32, String> {
    match item {
        0 => {
            while !up.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Exit::Failure(Cause::fail("first".to_owned()))
        }
        1 => {
            up.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(100));
            Exit::Failure(Cause::fail("sibling".to_owned()))
        }
        _ => {
            while !ctx.is_interrupted() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Exit::Failure(Cause::interrupt(None))
        }
    }
}

fn expected_stopping_cause() -> Exit<Vec<i32>, String> {
    Exit::Failure(Cause::from_reasons(vec![
        Reason::Fail("first".to_owned()),
        Reason::Fail("sibling".to_owned()),
    ]))
}

#[test]
fn detached_all_keeps_a_sibling_failure_raised_while_stopping() {
    let rt = Runtime::new();
    let up = Arc::new(AtomicBool::new(false));
    let bodies: Vec<concurrency::Body<i32, String>> = (0..3)
        .map(|item| {
            let up = Arc::clone(&up);
            Box::new(move |ctx: &Ctx| stopping_siblings(item, ctx, &up))
                as concurrency::Body<i32, String>
        })
        .collect();
    assert_eq!(
        all(&rt, bodies, Concurrency::Unbounded),
        expected_stopping_cause()
    );
}

#[test]
fn all_in_keeps_a_sibling_failure_raised_while_stopping() {
    let rt = Runtime::new();
    let up = Arc::new(AtomicBool::new(false));
    let bodies: Vec<concurrency::Body<i32, String>> = (0..3)
        .map(|item| {
            let up = Arc::clone(&up);
            Box::new(move |ctx: &Ctx| stopping_siblings(item, ctx, &up))
                as concurrency::Body<i32, String>
        })
        .collect();
    let exit = rt
        .fork_detach_with(
            move |ctx| concurrency::all_in(ctx, bodies, Concurrency::Unbounded),
            ForkOpts::immediate(),
        )
        .join();
    assert_eq!(exit, expected_stopping_cause());
}

#[test]
fn for_each_in_keeps_a_sibling_failure_raised_while_stopping() {
    let rt = Runtime::new();
    let up = Arc::new(AtomicBool::new(false));
    let exit = rt
        .fork_detach_with(
            move |ctx| {
                concurrency::for_each_in(ctx, vec![0, 1, 2], Concurrency::Unbounded, move |i, c| {
                    stopping_siblings(i, c, &up)
                })
            },
            ForkOpts::immediate(),
        )
        .join();
    assert_eq!(exit, expected_stopping_cause());
}
