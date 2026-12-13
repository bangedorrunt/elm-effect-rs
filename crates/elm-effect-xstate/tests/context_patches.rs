//! XState v6 context patches (X9): when two transitions in one microstep
//! write the same field, upstream keeps the last write, because each
//! transition's patch is computed from the context the microstep started
//! with. Typed machines opt in with `MachineBuilder::context_patches`;
//! without it, transition actions run in order on the live context.

use elm_effect_xstate::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Region {
    Root,
    Left,
    Right,
}

#[derive(Debug, Clone)]
struct Go;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Counts {
    count: u32,
    other: u32,
    log: Vec<String>,
}

/// Field-wise merge: copy what this transition changed from `base`, and
/// append the log lines it added.
fn merge(live: &mut Counts, base: &Counts, patched: Counts) {
    if patched.count != base.count {
        live.count = patched.count;
    }
    if patched.other != base.other {
        live.other = patched.other;
    }
    live.log.extend_from_slice(&patched.log[base.log.len()..]);
}

fn builder() -> MachineBuilder<Region, Go, Counts, ()> {
    Machine::builder(Region::Root, Counts::default())
        .parallel(Region::Root, |node| node)
        .state(Region::Left, |node| {
            let go = node.targetless().on(|_| true).assign(|ctx, _| {
                ctx.count += 1;
                ctx.log.push(format!("left saw {}", ctx.count));
            });
            node.with_parent(Region::Root)
                .exit(|ctx, _| ctx.log.push("exit_left".into()))
                .on(go)
        })
        .state(Region::Right, |node| {
            let go = node.targetless().on(|_| true).assign(|ctx, _| {
                ctx.count += 1;
                ctx.other += 1;
                ctx.log.push(format!("right saw {}", ctx.count));
            });
            node.with_parent(Region::Root).on(go)
        })
}

fn after_two_events(machine: &Machine<Region, Go, Counts, ()>) -> Counts {
    let entered = machine.enter(&Counts::default());
    let mut state = MachineState::new(entered.configuration, entered.context);
    for _ in 0..2 {
        let outcome = machine.step_state(&state, &Go);
        state = MachineState::new(outcome.configuration, outcome.context);
    }
    state.context
}

#[test]
fn with_context_patches_the_last_write_to_a_field_wins_as_in_xstate() {
    let context = after_two_events(&builder().context_patches(merge).build());
    assert_eq!(context.count, 2, "one increment per event");
    assert_eq!(
        context.other, 2,
        "a field only one transition writes keeps it"
    );
    // Each transition saw the context the microstep started with.
    assert_eq!(
        context.log,
        ["left saw 1", "right saw 1", "left saw 2", "right saw 2"]
    );
}

#[test]
fn without_context_patches_transition_actions_run_in_order() {
    let context = after_two_events(&builder().build());
    assert_eq!(context.count, 4, "both increments land");
    assert_eq!(context.other, 2);
    assert_eq!(
        context.log,
        ["left saw 1", "right saw 2", "left saw 3", "right saw 4"]
    );
}
