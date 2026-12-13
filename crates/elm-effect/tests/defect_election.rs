//! Effect 4's `causeElectDefects`: once a cause holds a defect, its typed
//! failures become defects too (ED1 in docs/parity/conformance.md).

use elm_effect::{Cause, Defect, Effect, Exit, ManagedRuntime, Reason};

fn run<A: Send + 'static>(effect: Effect<A, String, ()>) -> Exit<A, String> {
    ManagedRuntime::new().run(effect)
}

fn reasons<A>(exit: Exit<A, String>) -> Vec<String> {
    match exit {
        Exit::Success(_) => vec!["success".into()],
        Exit::Failure(cause) => cause
            .reasons
            .into_iter()
            .map(|r| match r {
                Reason::Fail(e) => format!("fail:{e}"),
                Reason::Die(d) => format!("die:{}", d.message),
                Reason::Interrupt { .. } => "interrupt".into(),
            })
            .collect(),
    }
}

#[test]
fn elect_defects_turns_every_fail_into_a_die_once_a_die_is_present() {
    let mixed: Cause<String> = Cause::from_reasons(vec![
        Reason::Fail("a".into()),
        Reason::Die(Defect::new("boom")),
        Reason::Fail("b".into()),
    ]);
    let elected = mixed.elect_defects();
    let messages: Vec<_> = elected
        .reasons
        .iter()
        .map(|r| match r {
            Reason::Die(d) => d.message.clone(),
            other => panic!("expected only defects, got {other:?}"),
        })
        .collect();
    assert_eq!(messages, ["\"a\"", "boom", "\"b\""]);

    // Without a defect nothing changes.
    let fails: Cause<String> = Cause::from_reasons(vec![Reason::Fail("a".into())]);
    assert_eq!(fails.clone().elect_defects(), fails);
}

#[test]
fn a_release_that_fails_after_a_defect_is_elected() {
    let exit = run(Effect::succeed(0).acquire_use_release(
        |_| Effect::<i32, String>::die(Defect::new("use")),
        |_, _| Effect::fail("release".to_string()),
    ));
    assert_eq!(reasons(exit), ["die:use", "die:\"release\""]);
}

#[test]
fn a_release_that_fails_after_a_typed_failure_stays_typed() {
    let exit = run(Effect::succeed(0).acquire_use_release(
        |_| Effect::<i32, String>::fail("use".to_string()),
        |_, _| Effect::fail("release".to_string()),
    ));
    assert_eq!(reasons(exit), ["fail:use", "fail:release"]);
}

#[test]
fn catch_re_raises_a_mixed_cause_with_its_failures_elected() {
    let mixed = Effect::<i32, String>::fail_cause(Cause::from_reasons(vec![
        Reason::Fail("typed".into()),
        Reason::Die(Defect::new("boom")),
    ]));
    let exit = run(mixed.catch(|_| Effect::succeed(1)));
    assert_eq!(reasons(exit), ["die:\"typed\"", "die:boom"]);
}

#[test]
fn an_on_exit_callback_that_panics_after_a_typed_failure_elects_it() {
    let exit = run(Effect::<i32, String>::fail("typed".to_string()).on_exit(|_| panic!("cleanup")));
    let got = reasons(exit);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0], "die:\"typed\"");
    assert!(got[1].starts_with("die:"), "{got:?}");
}

#[test]
fn race_all_with_every_racer_failing_elects_defects_when_one_died() {
    // Effect 4 raceAll: the losers' reasons are combined with
    // causeElectDefects.
    let rt = elm_effect::Runtime::new();
    let body = |exit: Exit<i32, String>| -> elm_effect::Body<i32, String> {
        Box::new(move |_| exit.clone())
    };
    let exit = elm_effect::race_all::<i32, String>(
        &rt,
        vec![
            body(Exit::Failure(Cause::fail("typed".into()))),
            body(Exit::Failure(Cause::die(Defect::new("boom")))),
        ],
    );
    let mut got = reasons(exit);
    got.sort();
    assert_eq!(got, ["die:\"typed\"", "die:boom"]);

    let exit = elm_effect::race_all::<i32, String>(
        &rt,
        vec![
            body(Exit::Failure(Cause::fail("a".into()))),
            body(Exit::Failure(Cause::fail("b".into()))),
        ],
    );
    let mut got = reasons(exit);
    got.sort();
    assert_eq!(got, ["fail:a", "fail:b"], "typed-only failures stay typed");
}
