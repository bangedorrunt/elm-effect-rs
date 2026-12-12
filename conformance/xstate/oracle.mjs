// Upstream oracle for the random-machine XState differential
// (conformance/tests/xstate_differential.rs). Reads one JSON case per line on
// stdin: { machine, events } in the elm-effect-xstate fixture schema, and
// answers one JSON line: { leaves, done, context, trace } or { error }.
//
// The machine mapping follows scripts/xstate-differential/run.mjs with two
// fixes: plain actions are enqueued with `enq` (so they run in the effect
// order, not when a transition function is evaluated) and `reenter` is kept.
//
// XSTATE_MODULE overrides the import, e.g. a checkout's
// packages/core/src/index.ts when run under bun.
import readline from 'node:readline';

const { createActor, createMachine } = await import(
  process.env.XSTATE_MODULE ?? 'xstate'
);

function childrenByParent(states) {
  const children = new Map();
  for (const [name, node] of Object.entries(states)) {
    const parent = node.parent ?? null;
    if (!children.has(parent)) children.set(parent, []);
    children.get(parent).push(name);
  }
  return children;
}

function normalizeActions(actions) {
  if (!actions) return [];
  return Array.isArray(actions) ? actions : [actions];
}

function runActions(actions, args, enq, trace) {
  const patch = {};
  const next = { ...args.context, ...patch };
  for (const action of normalizeActions(actions)) {
    if (action.startsWith('raise:')) {
      enq.raise({ type: action.slice('raise:'.length) });
    } else if (action.startsWith('emit:')) {
      enq.emit({ type: action.slice('emit:'.length) });
    } else if (action.startsWith('assign:')) {
      const match = /^assign:([A-Za-z0-9_]+)\+=(-?\d+)$/.exec(action);
      if (!match) throw new Error(`unsupported assign action: ${action}`);
      const [, key, amount] = match;
      next[key] = (next[key] ?? 0) + Number(amount);
      patch[key] = next[key];
    } else if (action.startsWith('assign_event:')) {
      const key = action.slice('assign_event:'.length);
      next[key] = args.event?.[key];
      patch[key] = next[key];
    } else {
      enq(() => trace.push(action));
    }
  }
  return Object.keys(patch).length > 0 ? patch : undefined;
}

function lifecycle(actions, trace) {
  if (!actions) return undefined;
  return (args, enq) => {
    const patch = runActions(actions, args, enq, trace);
    return patch ? { context: patch } : undefined;
  };
}

function stateIn(value, path) {
  if (path.length === 0) return true;
  if (typeof value === 'string') {
    return path.length === 1 && value === path[0];
  }
  if (!value || typeof value !== 'object') return false;
  const [head, ...rest] = path;
  return head in value && stateIn(value[head], rest);
}

function stateInAny(value, path) {
  if (stateIn(value, path)) return true;
  if (!value || typeof value !== 'object') return false;
  return Object.values(value).some(
    (child) => child && typeof child === 'object' && stateInAny(child, path)
  );
}

function guardPasses(expression, args) {
  if (!expression) return true;
  if (expression.startsWith('state_in:')) {
    const value =
      args.value ??
      args.self?.getSnapshot?.().value ??
      args.snapshot?.value;
    return stateInAny(value, expression.slice('state_in:'.length).split('.'));
  }
  if (expression.startsWith('event_type:')) {
    return args.event?.type === expression.slice('event_type:'.length);
  }
  if (expression.startsWith('event:')) {
    return Boolean(
      expression
        .slice('event:'.length)
        .split('.')
        .reduce((value, key) => value?.[key], args.event)
    );
  }
  const keys = Object.keys(args.context);
  const predicate = new Function(
    'context',
    'event',
    ...keys,
    `return (${expression});`
  );
  return predicate(
    args.context,
    args.event,
    ...keys.map((key) => args.context[key])
  );
}

function toXStateEvent(event) {
  const payload =
    event.payload && typeof event.payload === 'object' && !Array.isArray(event.payload)
      ? event.payload
      : {};
  return { ...payload, ...event };
}

function xstateTarget(target) {
  if (target.startsWith('#') || target.startsWith('.') || target.includes('.')) {
    return target;
  }
  return `#${target}`;
}

function transition(rule, trace) {
  return (args, enq) => {
    if (rule.matches) {
      for (const [key, value] of Object.entries(rule.matches)) {
        if (JSON.stringify(args.event?.[key]) !== JSON.stringify(value)) {
          return undefined;
        }
      }
    }
    if (!guardPasses(rule.guard, args)) return undefined;
    const patch = runActions(rule.actions, args, enq, trace);
    const result = {};
    if (rule.target) {
      result.target = (Array.isArray(rule.target) ? rule.target : [rule.target]).map(
        xstateTarget
      );
    }
    if (rule.reenter) result.reenter = true;
    if (patch) result.context = patch;
    return result;
  };
}

function rule(value, trace) {
  if (typeof value === 'string') {
    return () => ({ target: xstateTarget(value) });
  }
  if (Array.isArray(value)) {
    return value.map((entry) => transition(entry, trace));
  }
  return transition(value, trace);
}

function state(name, states, children, trace) {
  const raw = states[name];
  const node = { id: raw.id ?? name };

  if (raw.type === 'parallel') node.type = 'parallel';
  if (raw.type === 'final') node.type = 'final';
  if (raw.type === 'history') {
    node.type = 'history';
    if (raw.history) node.history = raw.history;
    if (raw.target) {
      node.target = (Array.isArray(raw.target) ? raw.target : [raw.target]).map(
        xstateTarget
      );
    } else if (raw.initial) {
      node.target = xstateTarget(raw.initial);
    }
    return node;
  }

  if (raw.initial) node.initial = raw.initial;
  const entry = lifecycle(raw.entry, trace);
  if (entry) node.entry = entry;
  const exit = lifecycle(raw.exit, trace);
  if (exit) node.exit = exit;

  const childNames = children.get(name) ?? [];
  if (childNames.length > 0) {
    node.states = Object.fromEntries(
      childNames.map((child) => [child, state(child, states, children, trace)])
    );
  }
  if (raw.on) {
    node.on = Object.fromEntries(
      Object.entries(raw.on).map(([event, value]) => [event, rule(value, trace)])
    );
  }
  if (raw.always) {
    node.always = raw.always.map((entry) => transition(entry, trace));
  }
  if (raw.onDone) {
    node.onDone = rule(raw.onDone, trace);
  }
  return node;
}

function machineFor(config, trace) {
  const states = config.states ?? {};
  const children = childrenByParent(states);
  const root = {
    context: config.context ?? {},
    states: Object.fromEntries(
      (children.get(null) ?? []).map((name) => [
        name,
        state(name, states, children, trace)
      ])
    )
  };
  if (config.type === 'parallel') {
    root.type = 'parallel';
  } else {
    root.initial = config.initial;
  }
  const entry = lifecycle(config.entry, trace);
  if (entry) root.entry = entry;
  const exit = lifecycle(config.exit, trace);
  if (exit) root.exit = exit;
  return createMachine(root);
}

function leaves(value, out = []) {
  if (typeof value === 'string') {
    out.push(value);
    return out;
  }
  if (value && typeof value === 'object') {
    for (const [key, child] of Object.entries(value)) {
      if (child && typeof child === 'object' && Object.keys(child).length === 0) {
        out.push(key);
      } else {
        leaves(child, out);
      }
    }
  }
  return out;
}

function answer(line) {
  const { machine, events } = JSON.parse(line);
  const trace = [];
  try {
    const actor = createActor(machineFor(machine, trace)).start();
    let error;
    actor.subscribe({ error: (e) => (error = e) });
    for (const event of events) actor.send(toXStateEvent(event));
    const snapshot = actor.getSnapshot();
    if (error || snapshot.status === 'error') {
      return { error: String((error ?? snapshot.error)?.message ?? 'error') };
    }
    return {
      leaves: [...new Set(leaves(snapshot.value))].sort(),
      done: snapshot.status === 'done',
      context: snapshot.context,
      trace
    };
  } catch (error) {
    return { error: String(error?.message ?? error) };
  }
}

const lines = readline.createInterface({ input: process.stdin });
for await (const line of lines) {
  if (line.trim()) process.stdout.write(JSON.stringify(answer(line)) + '\n');
}
