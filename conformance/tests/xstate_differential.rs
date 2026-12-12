//! Random-machine differential: elm-effect-xstate's `DynamicMachine` against
//! upstream XState v6 on generated statecharts.
//!
//! tear-pbt generates a small statechart (compound and parallel nesting,
//! final states, guarded and reentering transitions, bounded `always`
//! transitions, shallow and deep history) and an event sequence. Both engines
//! run it; active leaves, `done`, context and the action trace must agree.
//! A failing case shrinks to a minimal machine, printed as fixture JSON.
//!
//! The oracle is `conformance/xstate/oracle.mjs`, kept running for the whole
//! test. Point `XSTATE_MODULE` at an XState checkout's
//! `packages/core/src/index.ts` (the commit pinned in
//! docs/parity/upstream.toml) and set `XSTATE_RUNNER=bun`, or at an installed
//! `xstate` package with node. Without `XSTATE_MODULE` the test is skipped
//! with a message, so plain `cargo test` stays offline.
//!
//! Known differences are listed in `known` and in docs/parity/conformance.md;
//! `XSTATE_KNOWN=fail` makes them fail again.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

use elm_effect_xstate::prelude::*;
use serde_json::{Map, Value, json};
use tear_pbt::prelude::*;

const EVENTS: usize = 3;

#[derive(Clone, Debug)]
enum Kind {
    Atomic,
    Compound,
    Parallel,
    Final,
    History { deep: bool },
}

#[derive(Clone, Debug)]
struct Node {
    /// Index into the containers declared before this node; past the end
    /// means a top-level state.
    parent: usize,
    kind: Kind,
}

#[derive(Clone, Debug)]
struct Edge {
    source: usize,
    event: usize,
    target: Option<usize>,
    reenter: bool,
    /// Guard `count < n`; the transition also increments `count`.
    bound: Option<u64>,
    action: bool,
}

#[derive(Clone, Debug)]
struct Plan {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    /// Eventless transitions: always guarded by `count < 2` and incrementing
    /// `count`, so a run takes at most two of them.
    always: Vec<(usize, usize)>,
    events: Vec<usize>,
}

fn kind() -> Gen<Kind> {
    gens::frequency([
        (4, gens::constant(Kind::Atomic)),
        (3, gens::constant(Kind::Compound)),
        (2, gens::constant(Kind::Parallel)),
        (1, gens::constant(Kind::Final)),
        (1, gens::bool().map(|deep| Kind::History { deep })),
    ])
}

fn plan() -> Gen<Plan> {
    let node =
        gens::tuple((gens::usize_range(0..=4), kind())).map(|(parent, kind)| Node { parent, kind });
    let edge = gens::tuple((
        gens::usize_range(0..=8),
        gens::usize_range(0..=EVENTS - 1),
        gens::option(gens::usize_range(0..=8)),
        gens::bool(),
        gens::option(gens::u64_range(1..=2)),
        gens::bool(),
    ))
    .map(|(source, event, target, reenter, bound, action)| Edge {
        source,
        event,
        target,
        reenter,
        bound,
        action,
    });
    gens::tuple((
        gens::vec(node, 1..=8),
        gens::vec(edge, 0..=8),
        gens::vec(
            gens::tuple((gens::usize_range(0..=8), gens::usize_range(0..=8))),
            0..=2,
        ),
        gens::vec(gens::usize_range(0..=EVENTS - 1), 0..=6),
    ))
    .map(|(nodes, edges, always, events)| Plan {
        nodes,
        edges,
        always,
        events,
    })
}

/// The statechart a plan describes, in the fixture schema both engines read.
/// Nodes are named `s0..`; history nodes `h3`. Every state traces `in:` and
/// `out:` actions; transition actions trace `t<i>`.
fn machine(plan: &Plan) -> Value {
    // Node 0 is the initial top-level state, so it is never a history node.
    let mut plan = plan.clone();
    if matches!(plan.nodes[0].kind, Kind::History { .. }) {
        plan.nodes[0].kind = Kind::Atomic;
    }
    let plan = &plan;
    let mut parent: Vec<Option<usize>> = Vec::new();
    let mut containers: Vec<usize> = Vec::new();
    for (i, node) in plan.nodes.iter().enumerate() {
        // Node 0 is always top-level, so the machine has an initial state.
        let p = if i == 0 {
            None
        } else {
            containers.get(node.parent).copied()
        };
        parent.push(p);
        if matches!(node.kind, Kind::Compound | Kind::Parallel) {
            containers.push(i);
        }
    }
    let name = |i: usize| match plan.nodes[i].kind {
        Kind::History { .. } => format!("h{i}"),
        _ => format!("s{i}"),
    };
    let children = |p: Option<usize>| -> Vec<usize> {
        (0..plan.nodes.len())
            .filter(|&i| parent[i] == p && !matches!(plan.nodes[i].kind, Kind::History { .. }))
            .collect()
    };
    // History needs a compound parent; elsewhere it is dropped.
    let keep = |i: usize| match plan.nodes[i].kind {
        Kind::History { .. } => parent[i].is_some_and(|p| {
            matches!(plan.nodes[p].kind, Kind::Compound) && !children(Some(p)).is_empty()
        }),
        _ => true,
    };
    let kept: Vec<usize> = (0..plan.nodes.len()).filter(|&i| keep(i)).collect();
    let real: Vec<usize> = kept
        .iter()
        .copied()
        .filter(|&i| !matches!(plan.nodes[i].kind, Kind::History { .. }))
        .collect();
    let pick = |n: usize| real[n % real.len()];

    let mut states = Map::new();
    for &i in &kept {
        let mut node = Map::new();
        if let Some(p) = parent[i] {
            node.insert("parent".into(), json!(name(p)));
        }
        let own = children(Some(i));
        match plan.nodes[i].kind {
            Kind::History { deep } => {
                node.insert("type".into(), json!("history"));
                node.insert(
                    "history".into(),
                    json!(if deep { "deep" } else { "shallow" }),
                );
                let p = parent[i].expect("kept history has a parent");
                node.insert("target".into(), json!(name(children(Some(p))[0])));
                states.insert(name(i), Value::Object(node));
                continue;
            }
            Kind::Compound if !own.is_empty() => {
                node.insert("type".into(), json!("compound"));
                node.insert("initial".into(), json!(name(own[0])));
            }
            Kind::Parallel if !own.is_empty() => {
                node.insert("type".into(), json!("parallel"));
            }
            Kind::Final
                if parent[i].is_none_or(|p| !matches!(plan.nodes[p].kind, Kind::Parallel)) =>
            {
                node.insert("type".into(), json!("final"));
            }
            _ => {}
        }
        node.insert("entry".into(), json!([format!("in:{}", name(i))]));
        node.insert("exit".into(), json!([format!("out:{}", name(i))]));
        states.insert(name(i), Value::Object(node));
    }

    let targets: Vec<usize> = kept.clone();
    for (k, edge) in plan.edges.iter().enumerate() {
        let source = pick(edge.source);
        let mut rule = Map::new();
        if let Some(t) = edge.target {
            rule.insert("target".into(), json!(name(targets[t % targets.len()])));
        }
        if edge.reenter && edge.target.is_some() {
            rule.insert("reenter".into(), json!(true));
        }
        let mut actions = Vec::new();
        if let Some(n) = edge.bound {
            rule.insert("guard".into(), json!(format!("count < {n}")));
            actions.push(json!("assign:count+=1"));
        }
        if edge.action {
            actions.push(json!(format!("t{k}")));
        }
        rule.insert("actions".into(), json!(actions));
        let node = states[&name(source)]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let mut node = node;
        let on = node.entry("on").or_insert_with(|| json!({}));
        let slot = on
            .as_object_mut()
            .expect("on is an object")
            .entry(format!("E{}", edge.event))
            .or_insert_with(|| json!([]));
        slot.as_array_mut()
            .expect("rules are a list")
            .push(Value::Object(rule));
        states.insert(name(source), Value::Object(node));
    }
    for &(s, t) in &plan.always {
        let source = pick(s);
        let rule = json!({
            "target": name(targets[t % targets.len()]),
            "guard": "count < 2",
            "actions": ["assign:count+=1", format!("a{s}")],
        });
        let mut node = states[&name(source)]
            .as_object()
            .cloned()
            .unwrap_or_default();
        node.entry("always")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("always is a list")
            .push(rule);
        states.insert(name(source), Value::Object(node));
    }
    json!({
        "initial": name(0),
        "context": { "count": 0 },
        "states": states,
    })
}

fn events(plan: &Plan) -> Vec<Value> {
    plan.events
        .iter()
        .map(|e| json!({ "type": format!("E{e}") }))
        .collect()
}

/// What a run ended with, in the oracle's answer shape.
fn ours(machine: &Value, events: &[Value]) -> Value {
    let config: MachineConfig = match serde_json::from_value(machine.clone()) {
        Ok(config) => config,
        Err(error) => return json!({ "error": format!("config: {error}") }),
    };
    let built = std::panic::catch_unwind(|| DynamicMachine::builder(config).try_build());
    let machine = match built {
        Ok(Ok(machine)) => machine,
        Ok(Err(error)) => return json!({ "error": format!("build: {error}") }),
        Err(_) => return json!({ "error": "build panicked" }),
    };
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let started = machine.start(machine.initial_context(), &DynamicEvent::new("xstate.init"));
        let mut done = started.done;
        let mut state = MachineState {
            configuration: started.configuration,
            history: started.history,
            context: started.context,
            armed: started.armed,
        };
        for event in events {
            let event: DynamicEvent = serde_json::from_value(event.clone()).expect("event");
            let outcome = machine.step_state(&state, &event);
            done = outcome.done;
            state = MachineState {
                configuration: outcome.configuration,
                history: outcome.history,
                context: outcome.context,
                armed: outcome.armed,
            };
        }
        let leaves: BTreeSet<String> = state.configuration.leaves().cloned().collect();
        json!({
            "leaves": leaves,
            "done": done,
            "context": state.context.data,
            "trace": state.context.log,
        })
    }));
    run.unwrap_or_else(|_| json!({ "error": "step panicked" }))
}

/// Every transition in `machine`: (source, target, reenter, trigger), the
/// trigger being the event type or "" for `always`.
fn transitions(machine: &Value) -> Vec<(String, Option<String>, bool, String)> {
    let mut out = Vec::new();
    for (name, node) in machine["states"].as_object().into_iter().flatten() {
        let on = node["on"]
            .as_object()
            .into_iter()
            .flatten()
            .flat_map(|(event, rules)| {
                rules
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |rule| (event.clone(), rule))
            });
        let always = node["always"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|rule| (String::new(), rule));
        for (trigger, rule) in on.chain(always) {
            out.push((
                name.clone(),
                rule["target"].as_str().map(str::to_owned),
                rule["reenter"] == json!(true),
                trigger,
            ));
        }
    }
    out
}

fn is_descendant(machine: &Value, node: &str, of: &str) -> bool {
    let mut at = machine["states"][node]["parent"].as_str();
    while let Some(p) = at {
        if p == of {
            return true;
        }
        at = machine["states"][p]["parent"].as_str();
    }
    false
}

fn ancestors(machine: &Value, node: &str) -> Vec<String> {
    let mut out = vec![node.to_owned()];
    let mut at = machine["states"][node]["parent"].as_str();
    while let Some(p) = at {
        out.push(p.to_owned());
        at = machine["states"][p]["parent"].as_str();
    }
    out
}

/// Known, documented differences from upstream (docs/parity/conformance.md).
/// A run that differs and contains one is counted under its name and passes,
/// so the search goes on past it. `XSTATE_KNOWN=fail` turns them off.
fn known(machine: &Value, ours: &Value, theirs: &Value) -> Option<&'static str> {
    if std::env::var("XSTATE_KNOWN").is_ok_and(|v| v == "fail") {
        return None;
    }
    let kind = |n: &str| {
        machine["states"][n]["type"]
            .as_str()
            .unwrap_or("atomic")
            .to_owned()
    };
    let ts = transitions(machine);
    // X2: a parallel state targeting one of its own descendants without
    // `reenter` leaves the targeted region in place upstream; we exit and
    // re-enter it, as for a compound source.
    if ts.iter().any(|(s, t, re, _)| {
        !re && kind(s) == "parallel" && t.as_deref().is_some_and(|t| is_descendant(machine, t, s))
    }) {
        return Some("x2-parallel-source-to-own-region");
    }
    // X1: a transition that leaves its parallel region (to a sibling region,
    // the parallel state itself or above). Upstream takes the domain from
    // the nearest compound ancestor and resolves conflicts by comparing exit
    // sets, so such a transition exits and re-enters the parallel state and
    // conflicts with the other regions' transitions. We use the parallel
    // state as the domain and never let two regions' transitions conflict.
    if ts.iter().any(|(s, t, _, _)| {
        let Some(t) = t.as_deref() else { return false };
        let up = ancestors(machine, s);
        up.windows(2).any(|w| {
            let (region, parallel) = (&w[0], &w[1]);
            kind(parallel) == "parallel" && t != region && !is_descendant(machine, t, region)
        })
    }) {
        return Some("x1-region-leaving-transition");
    }
    // X5: a reentering transition whose targets stay inside its source.
    // Upstream's domain is the source itself, so only the source's subtree is
    // exited; ours is the source's parent, which exits the sibling regions
    // too when that parent is parallel.
    if ts.iter().any(|(s, t, re, _)| {
        *re && t
            .as_deref()
            .is_some_and(|t| t == s || is_descendant(machine, t, s))
            && machine["states"][s.as_str()]["parent"]
                .as_str()
                .is_some_and(|p| kind(p) == "parallel")
    }) {
        return Some("x5-reenter-inside-region-exits-siblings");
    }
    // X6: transition selection under a parallel state. Upstream selects a
    // transition per active leaf (so an ancestor's transition is still taken
    // for a region that has none) and drops one only when exit sets meet; we
    // drop an ancestor's transition whenever any descendant takes one, and
    // treat a non-reentering self-target as conflicting with it.
    let parallel_ancestor = |n: &str| ancestors(machine, n).iter().any(|a| kind(a) == "parallel");
    if ts.iter().any(|(s, t, re, _)| {
        !re && t.as_deref() == Some(s.as_str())
            && matches!(kind(s).as_str(), "compound" | "parallel")
    }) || ts.iter().any(|(a, _, _, ea)| {
        parallel_ancestor(a)
            && ts
                .iter()
                .any(|(d, _, _, ed)| ed == ea && is_descendant(machine, d, a))
    }) {
        return Some("x6-selection-under-parallel");
    }
    // X8: transitions declared on a final state. Upstream still takes a
    // final state's `always` transitions (and some event transitions); we
    // never select a transition from a final state.
    if ts.iter().any(|(s, _, _, _)| kind(s) == "final") {
        return Some("x8-transition-on-final-state");
    }
    // X3: when the initial top-level state is compound or parallel and
    // completes, we end the whole machine (`root_done` treats it as the
    // declared root); upstream only a top-level final state or the root
    // completing ends it.
    let initial = machine["initial"].as_str().unwrap_or_default();
    // After that, the configuration stays as it was and later events still
    // run, so the same exits can run twice.
    let exits = |run: &Value| {
        run["trace"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a.as_str() == Some(&format!("out:{initial}")))
            .count()
    };
    if matches!(kind(initial).as_str(), "compound" | "parallel")
        && ((ours["done"] == json!(true) && theirs["done"] == json!(false))
            || exits(ours) > exits(theirs))
    {
        return Some("x3-initial-state-completion-ends-machine");
    }
    None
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
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("xstate");
            if std::env::var_os("XSTATE_MODULE").is_none() {
                eprintln!("skipping: set XSTATE_MODULE (see the test's doc comment)");
                return None;
            }
            let runner = std::env::var("XSTATE_RUNNER").unwrap_or_else(|_| "node".into());
            let mut child = Command::new(runner)
                .arg(dir.join("oracle.mjs"))
                .current_dir(&dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("start the XState oracle");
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

fn upstream(oracle: &Mutex<Oracle>, machine: &Value, events: &[Value]) -> Value {
    let mut o = oracle.lock().unwrap_or_else(|e| e.into_inner());
    let line = json!({ "machine": machine, "events": events }).to_string();
    writeln!(o.stdin, "{line}").expect("write to the oracle");
    o.stdin.flush().expect("flush the oracle");
    let mut answer = String::new();
    o.stdout.read_line(&mut answer).expect("read the oracle");
    serde_json::from_str(&answer).expect("oracle answers JSON")
}

#[tear_pbt::test(runs = 300)]
fn generated_statecharts_agree_with_xstate_v6() {
    let Some(oracle) = oracle() else { return };
    property(plan(), |cx, plan| {
        let machine = machine(&plan);
        let events = events(&plan);
        let theirs = upstream(oracle, &machine, &events);
        // A machine upstream rejects says nothing about runtime behaviour.
        cx.filter(theirs.get("error").is_none());
        let ours = ours(&machine, &events);
        cx.collect(if theirs["done"] == json!(true) {
            "done"
        } else {
            "running"
        });
        if ours != theirs
            && let Some(known) = known(&machine, &ours, &theirs)
        {
            cx.collect(format!("known: {known}"));
            *tally().lock().unwrap().entry(known).or_default() += 1;
            return;
        }
        *tally().lock().unwrap().entry("agree").or_default() += 1;
        assert_eq!(
            ours,
            theirs,
            "engines disagree on\n{}",
            json!({ "machine": machine, "events": events })
        );
    })
    .check();
    eprintln!("xstate differential: {:?}", tally().lock().unwrap());
}

/// Runs that agreed, and runs that differed only by a known difference.
fn tally() -> &'static Mutex<std::collections::BTreeMap<&'static str, usize>> {
    static TALLY: OnceLock<Mutex<std::collections::BTreeMap<&'static str, usize>>> =
        OnceLock::new();
    TALLY.get_or_init(Default::default)
}
