//! `Exit` module combinators, after effect@4.2.1 `packages/effect/src/Exit.ts`
//! and `test/Exit.test.ts` (commit pinned in docs/parity/upstream.toml).

use elm_effect::{Cause, Defect, Exit, FiberId, Reason};

fn mixed() -> Exit<i32, &'static str> {
    Exit::fail_cause(Cause::from_reasons(vec![
        Reason::Fail("error"),
        Reason::Interrupt {
            fiber_id: Some(FiberId(1)),
        },
        Reason::Die(Defect::new("boom")),
    ]))
}

/// Exit.test.ts: `error mapping keeps defects and interrupts`.
#[test]
fn error_mapping_keeps_defects_and_interrupts() {
    let expected: Exit<i32, &str> = Exit::fail_cause(Cause::from_reasons(vec![
        Reason::Fail("mapped"),
        Reason::Interrupt {
            fiber_id: Some(FiberId(1)),
        },
        Reason::Die(Defect::new("boom")),
    ]));
    assert_eq!(mixed().map_error(|_| "mapped"), expected);
    assert_eq!(mixed().map_both(|a| a, |_| "mapped"), expected);
}

/// Exit.test.ts `toString` for `Exit.interrupt`.
#[test]
fn interrupt_renders_its_fiber() {
    assert_eq!(
        Exit::<(), ()>::interrupt(Some(FiberId(1))).to_string(),
        "Failure(Cause([Interrupt(1)]))"
    );
    assert!(Exit::<(), ()>::interrupt(None).has_interrupts());
}

#[test]
fn success_side_combinators() {
    let ok: Exit<i32, &str> = Exit::succeed(2);
    assert_eq!(ok.clone().map(|n| n * 10), Exit::succeed(20));
    assert_eq!(ok.clone().as_("x"), Exit::succeed("x"));
    assert_eq!(ok.clone().as_void(), Exit::succeed(()));
    assert_eq!(ok.clone().zip_right(Exit::succeed('z')), Exit::succeed('z'));
    assert_eq!(ok.clone().get_success(), Some(2));
    assert_eq!(ok.clone().get_cause(), None);
    assert_eq!(ok.clone().into_result(), Ok(2));
    assert_eq!(ok.clone().find_error_option(), None);
    assert_eq!(ok.clone().find_error(), Err(Exit::succeed(2)));
    assert_eq!(ok.clone().match_(|n| n + 1, |_| 0), 3);
    assert!(!ok.is_failure() && !ok.has_fails() && !ok.has_dies() && !ok.has_interrupts());
}

#[test]
fn failure_side_combinators() {
    let failed = mixed();
    assert!(failed.is_failure() && failed.has_fails() && failed.has_dies());
    assert!(failed.has_interrupts());
    assert_eq!(
        failed.clone().map(|n| n * 10),
        failed.clone().map_error(|e| e)
    );
    assert_eq!(
        failed.clone().as_void().get_cause(),
        failed.clone().get_cause()
    );
    assert_eq!(
        failed
            .clone()
            .zip_right(Exit::<char, &str>::succeed('z'))
            .get_cause(),
        failed.clone().get_cause()
    );
    assert_eq!(failed.clone().get_success(), None);
    assert_eq!(failed.find_error_option(), Some(&"error"));
    assert_eq!(failed.clone().find_error(), Ok("error"));
    assert_eq!(failed.clone().find_defect(), Ok(Defect::new("boom")));
    assert_eq!(failed.clone().match_(|_| 0, |cause| cause.reasons.len()), 3);
    let result: Result<i32, Cause<&str>> = failed.clone().into();
    assert_eq!(result.unwrap_err(), failed.get_cause().unwrap());

    let died: Exit<i32, &str> = Exit::die(Defect::new("boom"));
    assert_eq!(died.clone().find_error(), Err(died.clone()));
    let interrupted: Exit<i32, &str> = Exit::interrupt(None);
    assert_eq!(interrupted.clone().find_defect(), Err(interrupted));
}

/// `Exit.asVoidAll`: every failed exit's reasons, in order; success when
/// none failed.
#[test]
fn as_void_all_collects_every_failure() {
    let all_ok = Exit::as_void_all(vec![Exit::<i32, &str>::succeed(1), Exit::succeed(2)]);
    assert_eq!(all_ok, Exit::succeed(()));
    let some_failed = Exit::as_void_all(vec![
        Exit::<i32, &str>::fail("a"),
        Exit::succeed(2),
        Exit::fail("b"),
        Exit::die(Defect::new("d")),
    ]);
    assert_eq!(
        some_failed,
        Exit::fail_cause(Cause::from_reasons(vec![
            Reason::Fail("a"),
            Reason::Fail("b"),
            Reason::Die(Defect::new("d")),
        ]))
    );
    assert_eq!(
        Exit::<i32, &str>::as_void_all(Vec::new()),
        Exit::succeed(())
    );
}
