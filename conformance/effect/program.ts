// Upstream oracle for the Effect program differential
// (conformance/tests/effect_program.rs). Reads one JSON program per line on
// stdin, runs it with Effect's own runtime, and answers one JSON line:
// { exit, trace } where `exit` is { ok: number } or { reasons: [...] }
// (each reason "fail:<e>", "die:<msg>" or "interrupt") and `trace` lists the
// finalizers and handlers that ran, in order. An oracle crash answers
// { error }.
//
// EFFECT_SRC points at an Effect checkout's packages/effect/src; run with bun.
const src = process.env.EFFECT_SRC;
if (!src) throw new Error('set EFFECT_SRC to packages/effect/src');
const Effect = await import(`${src}/Effect.ts`);
const Exit = await import(`${src}/Exit.ts`);
const Cause = await import(`${src}/Cause.ts`);
import readline from 'node:readline';

type P =
  | { k: 'succeed'; n: number }
  | { k: 'fail'; e: string }
  | { k: 'die'; m: string }
  | { k: 'interrupt' }
  | { k: 'map'; p: P; n: number }
  | { k: 'then'; a: P; b: P }
  | { k: 'catch' | 'catchCause' | 'catchDefect'; p: P; h: P; l: string }
  | { k: 'orElseSucceed'; p: P; n: number }
  | { k: 'mapError'; p: P; s: string }
  | { k: 'ensuring' | 'onExit' | 'onError' | 'onInterrupt'; p: P; l: string }
  | { k: 'acquireUseRelease'; acquire: P; use: P; l: string; releaseFails: boolean }
  | { k: 'uninterruptible'; p: P }
  | { k: 'result'; p: P }
  | { k: 'firstSuccessOf'; ps: P[] }
  | { k: 'all'; cs: Child[]; concurrency: number | 'unbounded' };

// A fan-out child: it sleeps `ms` first, so Effect forks every child (an item
// that completes synchronously is settled without forking), then runs `p`. A
// stubborn child is uninterruptible as a whole, so it finishes after the
// batch stops it.
type Child = { ms: number; stubborn: boolean; p: P };

function kind(exit: any): string {
  if (Exit.isSuccess(exit)) return 'success';
  const reasons = exit.cause.reasons;
  if (reasons.some(Cause.isInterruptReason)) return 'interrupt';
  if (reasons.some(Cause.isDieReason)) return 'die';
  return 'fail';
}

function build(p: P, trace: string[]): any {
  const log = (s: string) => Effect.sync(() => void trace.push(s));
  switch (p.k) {
    case 'succeed': return Effect.succeed(p.n);
    case 'fail': return Effect.fail(p.e);
    case 'die': return Effect.die(p.m);
    case 'interrupt': return Effect.interrupt;
    case 'map': return Effect.map(build(p.p, trace), (v: number) => v + p.n);
    case 'then': return Effect.flatMap(build(p.a, trace), () => build(p.b, trace));
    case 'catch':
      return Effect.catch(build(p.p, trace), (e: string) =>
        Effect.flatMap(log(`${p.l}:${e}`), () => build(p.h, trace)));
    case 'catchCause':
      return Effect.catchCause(build(p.p, trace), (c: any) =>
        Effect.flatMap(log(`${p.l}:${c.reasons.length}`), () => build(p.h, trace)));
    case 'catchDefect':
      return Effect.catchDefect(build(p.p, trace), (d: unknown) =>
        Effect.flatMap(log(`${p.l}:${String(d)}`), () => build(p.h, trace)));
    case 'orElseSucceed': return Effect.orElseSucceed(build(p.p, trace), () => p.n);
    case 'mapError': return Effect.mapError(build(p.p, trace), (e: string) => e + p.s);
    case 'ensuring': return Effect.ensuring(build(p.p, trace), log(p.l));
    case 'onExit': return Effect.onExit(build(p.p, trace), (exit: any) => log(`${p.l}:${kind(exit)}`));
    case 'onError': return Effect.onError(build(p.p, trace), () => log(p.l));
    case 'onInterrupt': return Effect.onInterrupt(build(p.p, trace), () => log(p.l));
    case 'acquireUseRelease':
      return Effect.acquireUseRelease(
        build(p.acquire, trace),
        () => build(p.use, trace),
        (_: unknown, exit: any) =>
          Effect.flatMap(log(`${p.l}:${kind(exit)}`), () =>
            p.releaseFails ? Effect.fail(`${p.l}!`) : Effect.void));
    case 'uninterruptible': return Effect.uninterruptible(build(p.p, trace));
    case 'result':
      return Effect.map(Effect.result(build(p.p, trace)), (r: any) =>
        r._tag === 'Success' ? r.success : -r.failure.length);
    case 'firstSuccessOf': return Effect.firstSuccessOf(p.ps.map((q) => build(q, trace)));
    case 'all':
      return Effect.map(
        Effect.all(p.cs.map((c) => {
          const child = Effect.flatMap(Effect.sleep(c.ms), () => build(c.p, trace));
          return c.stubborn ? Effect.uninterruptible(child) : child;
        }), { concurrency: p.concurrency }),
        (xs: number[]) => xs.reduce((a, b) => a + b, 0));
  }
}

function reason(r: any): string {
  if (Cause.isFailReason(r)) return `fail:${r.error}`;
  if (Cause.isDieReason(r)) return `die:${String(r.defect)}`;
  return 'interrupt';
}

async function answer(line: string) {
  try {
    const program = JSON.parse(line);
    const trace: string[] = [];
    const exit = await Effect.runPromiseExit(build(program, trace));
    const out = Exit.isSuccess(exit)
      ? { ok: exit.value }
      : { reasons: exit.cause.reasons.map(reason) };
    return { exit: out, trace };
  } catch (error: any) {
    return { error: String(error?.message ?? error) };
  }
}

const lines = readline.createInterface({ input: process.stdin });
for await (const line of lines) {
  if (line.trim()) process.stdout.write(JSON.stringify(await answer(line)) + '\n');
}
