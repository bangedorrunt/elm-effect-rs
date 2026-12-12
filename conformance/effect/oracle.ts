// Upstream oracle for the Schedule differential
// (conformance/tests/effect_schedule.rs). Reads one JSON case per line on
// stdin: { schedule, nows } where `schedule` is a term (see `build`) and
// `nows` the timestamps (ms) of successive steps. Answers one JSON line: the
// decision of each step, [delayMs] to continue or null when done (and no
// steps after it), or { error }.
//
// EFFECT_SRC points at an Effect checkout's packages/effect/src; run with bun.
const src = process.env.EFFECT_SRC;
if (!src) throw new Error('set EFFECT_SRC to packages/effect/src');
const Schedule = await import(`${src}/Schedule.ts`);
const Effect = await import(`${src}/Effect.ts`);
const Exit = await import(`${src}/Exit.ts`);
const Duration = await import(`${src}/Duration.ts`);
const Pull = await import(`${src}/Pull.ts`);
import readline from 'node:readline';

type Term =
  | { k: 'recurs'; n: number }
  | { k: 'spaced' | 'exponential' | 'fibonacci' | 'fixed' | 'windowed' | 'during' | 'duration'; ms: number }
  | { k: 'once' }
  | { k: 'forever' }
  | { k: 'upTo'; times: number; of: Term }
  | { k: 'max' | 'min' | 'concat'; a: Term; b: Term };

function build(t: Term): any {
  switch (t.k) {
    case 'recurs': return Schedule.recurs(t.n);
    case 'spaced': return Schedule.spaced(Duration.millis(t.ms));
    case 'exponential': return Schedule.exponential(Duration.millis(t.ms));
    case 'fibonacci': return Schedule.fibonacci(Duration.millis(t.ms));
    case 'fixed': return Schedule.fixed(Duration.millis(t.ms));
    case 'windowed': return Schedule.windowed(Duration.millis(t.ms));
    case 'during': return Schedule.during(Duration.millis(t.ms));
    case 'duration': return Schedule.duration(Duration.millis(t.ms));
    case 'once': return Schedule.once;
    case 'forever': return Schedule.forever;
    case 'upTo': return Schedule.upTo(build(t.of), { times: t.times });
    case 'max': return Schedule.max([build(t.a), build(t.b)]);
    case 'min': return Schedule.min([build(t.a), build(t.b)]);
    case 'concat': return Schedule.concat(build(t.a), build(t.b));
  }
}

function answer(line: string) {
  try {
    const { schedule, nows } = JSON.parse(line);
    const step = Effect.runSync(Schedule.toStep(build(schedule)));
    const out: Array<number | null> = [];
    for (const now of nows) {
      const exit = Effect.runSyncExit(step(now, undefined));
      if (Exit.isSuccess(exit)) {
        out.push(Duration.toMillis(exit.value[1]));
      } else if (Pull.isDoneCause(exit.cause)) {
        out.push(null);
        break;
      } else {
        return { error: String(exit.cause) };
      }
    }
    return out;
  } catch (error: any) {
    return { error: String(error?.message ?? error) };
  }
}

const lines = readline.createInterface({ input: process.stdin });
for await (const line of lines) {
  if (line.trim()) process.stdout.write(JSON.stringify(answer(line)) + '\n');
}
