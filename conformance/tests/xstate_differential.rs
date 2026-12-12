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

/// `(source, trigger)` for every transition that runs `assign:count+=1`.
fn assigning_transitions(machine: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, node) in machine["states"].as_object().into_iter().flatten() {
        let assigns = |rule: &Value| {
            rule["actions"].as_array().is_some_and(|a| {
                a.iter()
                    .any(|x| x.as_str().is_some_and(|x| x.starts_with("assign:")))
            })
        };
        for (event, rules) in node["on"].as_object().into_iter().flatten() {
            for rule in rules.as_array().into_iter().flatten() {
                if assigns(rule) {
                    out.push((name.clone(), event.clone()));
                }
            }
        }
        for rule in node["always"].as_array().into_iter().flatten() {
            if assigns(rule) {
                out.push((name.clone(), String::new()));
            }
        }
    }
    out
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
fn known(machine: &Value, _ours: &Value, _theirs: &Value) -> Option<&'static str> {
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
    // X8: transitions declared on a final state. Upstream still takes a
    // final state's `always` transitions (and some event transitions); we
    // never select a transition from a final state.
    if ts.iter().any(|(s, _, _, _)| kind(s) == "final") {
        return Some("x8-transition-on-final-state");
    }
    // X9: two transitions that update context fire in the same microstep.
    // Upstream computes each transition's context patch from the snapshot
    // the microstep started from, so the last patch wins (both set
    // `count = 1`); our actions run in order on the same context, so both
    // updates land (`count = 2`). Only possible when one of the sources
    // sits under a parallel state.
    let parallel_ancestor = |n: &str| ancestors(machine, n).iter().any(|a| kind(a) == "parallel");
    let assigning = assigning_transitions(machine);
    if assigning.iter().enumerate().any(|(i, (a, ea))| {
        assigning[i + 1..]
            .iter()
            .any(|(b, eb)| ea == eb && (parallel_ancestor(a) || parallel_ancestor(b)))
    }) {
        return Some("x9-parallel-context-patches");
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

/// The same run on plusthree (crates.io, pinned to XState 6.0.0-beta.3), with
/// the machine translated to MachineJSON. Plain actions become registry
/// effects so the trace is the effect order; `assign:count+=1` and
/// `count < n` become a registry action and guard.
fn plusthree(machine: &Value, events: &[Value]) -> Value {
    use plusthree_core::{Effect, Effects, Machine};
    use plusthree_json::{FromJson, Json, JsonEvent, Registry};

    let states = machine["states"].as_object().cloned().unwrap_or_default();
    let names = std::cell::RefCell::new(Vec::<String>::new());
    let mut registry = Registry::<Json>::new()
        .action("inc", |a, _| {
            let n = a.context().get("count").as_u64().unwrap_or(0);
            Ok(Some(vec![("count".into(), Some(json!(n + 1)))]))
        })
        .guard("count_lt", |a| {
            let n = a.context().get("count").as_u64().unwrap_or(0);
            Ok(n < a.param("n").as_u64().unwrap_or(0))
        });
    let action = |name: &str| -> Value {
        if name.starts_with("assign:") {
            return json!({ "type": "inc" });
        }
        let mut names = names.borrow_mut();
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
        json!({ "type": name })
    };
    let actions = |list: &Value| -> Value {
        Value::Array(
            list.as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(action)
                .collect(),
        )
    };
    let target = |t: &str| json!(format!("#{t}"));
    let rule = |r: &Value| -> Value {
        let mut out = Map::new();
        if let Some(t) = r["target"].as_str() {
            out.insert("target".into(), target(t));
        }
        if r["reenter"] == json!(true) {
            out.insert("reenter".into(), json!(true));
        }
        if let Some(g) = r["guard"].as_str() {
            let n: u64 = g
                .strip_prefix("count < ")
                .and_then(|n| n.parse().ok())
                .expect("generated guards are `count < n`");
            out.insert(
                "guard".into(),
                json!({ "type": "count_lt", "params": { "n": n } }),
            );
        }
        out.insert("actions".into(), actions(&r["actions"]));
        Value::Object(out)
    };
    // Build nodes bottom-up from the flat map, keeping document order.
    fn node(
        name: &str,
        states: &Map<String, Value>,
        rule: &dyn Fn(&Value) -> Value,
        actions: &dyn Fn(&Value) -> Value,
    ) -> Value {
        let raw = &states[name];
        let mut out = Map::new();
        out.insert("id".into(), json!(name));
        match raw["type"].as_str() {
            Some("history") => {
                out.insert("type".into(), json!("history"));
                out.insert("history".into(), raw["history"].clone());
                if let Some(t) = raw["target"].as_str() {
                    out.insert("target".into(), json!(format!("#{t}")));
                }
                return Value::Object(out);
            }
            Some(kind @ ("parallel" | "final")) => {
                out.insert("type".into(), json!(kind));
            }
            _ => {}
        }
        if let Some(initial) = raw["initial"].as_str() {
            out.insert("initial".into(), json!(initial));
        }
        out.insert("entry".into(), actions(&raw["entry"]));
        out.insert("exit".into(), actions(&raw["exit"]));
        let children: Map<String, Value> = states
            .iter()
            .filter(|(_, n)| n["parent"].as_str() == Some(name))
            .map(|(child, _)| (child.clone(), node(child, states, rule, actions)))
            .collect();
        if !children.is_empty() {
            out.insert("states".into(), Value::Object(children));
        }
        if let Some(on) = raw["on"].as_object() {
            let on: Map<String, Value> = on
                .iter()
                .map(|(event, rules)| {
                    let list = rules.as_array().into_iter().flatten().map(rule);
                    (event.clone(), Value::Array(list.collect()))
                })
                .collect();
            out.insert("on".into(), Value::Object(on));
        }
        if let Some(always) = raw["always"].as_array() {
            out.insert(
                "always".into(),
                Value::Array(always.iter().map(rule).collect()),
            );
        }
        Value::Object(out)
    }
    let top: Map<String, Value> = states
        .iter()
        .filter(|(_, n)| n["parent"].is_null())
        .map(|(name, _)| (name.clone(), node(name, &states, &rule, &actions)))
        .collect();
    let definition = json!({
        "id": "generated",
        "initial": machine["initial"],
        "context": machine["context"],
        "states": top,
    });
    for name in names.into_inner() {
        registry = registry.effect(name);
    }
    let built = Machine::<Json>::from_json(&definition, &registry);
    let machine = match built {
        Ok(machine) => machine,
        Err(error) => return json!({ "error": format!("load: {error:?}") }),
    };
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut trace = Vec::new();
        let mut record = |fx: &mut Effects<Json>| {
            for effect in fx.drain() {
                if let Effect::Action(a) = effect {
                    trace.push(a.name);
                }
            }
        };
        let mut fx = Effects::new();
        let mut snap = match machine.initial(None, &mut fx) {
            Ok(snap) => snap,
            Err(error) => return json!({ "error": format!("initial: {error:?}") }),
        };
        record(&mut fx);
        for event in events {
            let ty = event["type"].as_str().expect("events have a type");
            machine.step(&mut snap, JsonEvent::named(ty), &mut fx);
            record(&mut fx);
        }
        fn leaves(value: &plusthree_core::StateValue<'_>, out: &mut BTreeSet<String>) {
            match value {
                plusthree_core::StateValue::Leaf(k) => {
                    out.insert((*k).to_owned());
                }
                plusthree_core::StateValue::Map(entries) => {
                    for (k, v) in entries {
                        match v {
                            plusthree_core::StateValue::Map(m) if m.is_empty() => {
                                out.insert((*k).to_owned());
                            }
                            _ => leaves(v, out),
                        }
                    }
                }
            }
        }
        let mut active = BTreeSet::new();
        leaves(&snap.value(machine.def()), &mut active);
        let status = snap.status();
        if status == plusthree_core::Status::Error {
            return json!({ "error": "status error" });
        }
        json!({
            "leaves": active,
            "done": status == plusthree_core::Status::Done,
            "context": Value::Object(snap.context().0.clone()),
            "trace": trace,
        })
    }));
    run.unwrap_or_else(|_| json!({ "error": "plusthree panicked" }))
}

/// Our engine against plusthree on generated statecharts. Runs offline (no
/// JavaScript). A difference must be one `known_plusthree` lists
/// (docs/parity/conformance.md, plusthree section), or the test fails;
/// `PLUSTHREE_KNOWN=fail` turns the list off. When the XState oracle is
/// configured, every difference is also run on upstream and the tally says
/// which engine upstream agrees with.
#[tear_pbt::test(runs = 300)]
fn generated_statecharts_agree_with_plusthree() {
    property(plan(), |cx, plan| {
        let machine = machine(&plan);
        let events = events(&plan);
        let theirs = plusthree(&machine, &events);
        // A machine plusthree rejects says nothing about runtime behaviour.
        cx.filter(theirs.get("error").is_none());
        let ours = ours(&machine, &events);
        if ours == theirs {
            *p3_tally()
                .lock()
                .unwrap()
                .entry("agree".into())
                .or_default() += 1;
            return;
        }
        let side = oracle().map(|o| {
            let upstream = upstream(o, &machine, &events);
            if upstream == ours {
                "xstate agrees with ours"
            } else if upstream == theirs {
                "xstate agrees with plusthree"
            } else {
                "xstate differs from both"
            }
        });
        if let Some(known) = known_plusthree(&machine, &ours, &theirs) {
            cx.collect(format!("known: {known}"));
            let mut tally = p3_tally().lock().unwrap();
            *tally.entry(known.into()).or_default() += 1;
            if let Some(side) = side {
                *tally.entry(format!("{known} ({side})")).or_default() += 1;
            }
            return;
        }
        assert_eq!(
            ours,
            theirs,
            "elm-effect-xstate and plusthree disagree ({})\n{}",
            side.unwrap_or("no xstate oracle"),
            json!({ "machine": machine, "events": events })
        );
    })
    .check();
    eprintln!("plusthree differential: {:?}", p3_tally().lock().unwrap());
}

/// Known differences between our engine and plusthree 0.1.9 (which follows
/// XState 6.0.0-beta.3). P1 to P4 are plusthree's (upstream beta.12 agrees
/// with us); X8 and X9 are ours (plusthree agrees with upstream).
fn known_plusthree(machine: &Value, ours: &Value, theirs: &Value) -> Option<&'static str> {
    if std::env::var("PLUSTHREE_KNOWN").is_ok_and(|v| v == "fail") {
        return None;
    }
    let kind = |n: &str| {
        machine["states"][n]["type"]
            .as_str()
            .unwrap_or("atomic")
            .to_owned()
    };
    // P1: plusthree re-runs the entry actions of a state that stays active
    // (a non-reentering transition whose target is the source's region or
    // the source's own ancestor under a parallel state), with no exit.
    let entered_twice = |run: &Value| {
        let mut active = BTreeSet::new();
        run["trace"].as_array().into_iter().flatten().any(|a| {
            let a = a.as_str().unwrap_or_default();
            if let Some(s) = a.strip_prefix("in:") {
                !active.insert(s.to_owned())
            } else {
                if let Some(s) = a.strip_prefix("out:") {
                    active.remove(s);
                }
                false
            }
        })
    };
    if entered_twice(theirs) && !entered_twice(ours) {
        return Some("p1-entry-without-exit");
    }
    let ts = transitions(machine);
    // X8 (ours): plusthree, like upstream, takes transitions on final states.
    if ts.iter().any(|(s, _, _, _)| kind(s) == "final") {
        return Some("x8-transition-on-final-state");
    }
    // P2: a parallel state targeting itself without `reenter` is a no-op in
    // plusthree; upstream and we exit and re-enter its regions.
    if ts
        .iter()
        .any(|(s, t, re, _)| !re && kind(s) == "parallel" && t.as_deref() == Some(s.as_str()))
    {
        return Some("p2-parallel-self-target");
    }
    // P3: plusthree drops an ancestor's transition whenever a descendant
    // takes one for the same event (beta.3 selection); upstream and we keep
    // it unless their exit sets meet.
    let under_parallel = |n: &str| ancestors(machine, n).iter().any(|a| kind(a) == "parallel");
    if ts.iter().any(|(a, _, _, ea)| {
        under_parallel(a)
            && ts
                .iter()
                .any(|(d, _, _, ed)| ed == ea && d != a && ancestors(machine, d).contains(a))
    }) {
        return Some("p3-ancestor-transition-dropped");
    }
    // P4: a transition that leaves its parallel region keeps the parallel
    // state (and the source region) in plusthree, as beta.1 did; beta.12 and
    // we exit and re-enter the parallel state (X1, fixed on our side).
    if ts.iter().any(|(s, t, _, _)| {
        let Some(t) = t.as_deref() else { return false };
        let up = ancestors(machine, s);
        up.windows(2).any(|w| {
            let (region, parallel) = (&w[0], &w[1]);
            kind(parallel) == "parallel" && t != region && !ancestors(machine, t).contains(region)
        })
    }) {
        return Some("p4-region-leaving-transition-keeps-parallel");
    }
    let assigning = assigning_transitions(machine);
    if assigning.iter().enumerate().any(|(i, (a, ea))| {
        assigning[i + 1..]
            .iter()
            .any(|(b, eb)| ea == eb && (under_parallel(a) || under_parallel(b)))
    }) {
        return Some("x9-parallel-context-patches");
    }
    None
}

fn p3_tally() -> &'static Mutex<std::collections::BTreeMap<String, usize>> {
    static TALLY: OnceLock<Mutex<std::collections::BTreeMap<String, usize>>> = OnceLock::new();
    TALLY.get_or_init(Default::default)
}
