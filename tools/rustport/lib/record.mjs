import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { loadTypescript } from './config.mjs';
import { runOriginal } from './probe.mjs';
import { UserError, mapLimit, plainEnv, run, sha } from './util.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
export const CLOCK = Date.UTC(2026, 0, 15, 12, 34, 56, 789);

/** Run the project's own tests with exported functions instrumented and return the raw calls. */
export async function recordInputs(config, inventory, { only, log, allowFailures = false }) {
  loadTypescript(config);
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'rustport-record-'));
  const calls = new Map();
  try {
    await mapLimit(config.sources, 2, async (source) => {
      if (!source.record || (only && source.name !== only)) return;
      const dir = path.join(scratch, source.name);
      fs.mkdirSync(dir);
      const base = path.join(config.root, source.root ?? '.');
      const modules = {};
      for (const id of [...Object.keys(inventory.modules), ...Object.keys(config.generated)]) {
        if (!path.join(config.root, id).startsWith(base + path.sep)) continue;
        modules[path.join(config.root, id)] = config.generated[id] ?? id;
      }
      const list = path.join(scratch, `${source.name}.json`);
      fs.writeFileSync(list, JSON.stringify({ typescriptFrom: path.join(base, 'package.json'), modules }));
      const env = { RUSTPORT_RECORD_DIR: dir, RUSTPORT_MODULES: list };
      const command = source.record.kind === 'bun' ? bunCommand(source) : vitestCommand(source, base, list);
      const result = await run(command.argv, { cwd: base, env, plain: true, timeoutMs: 1_200_000 });
      command.cleanup?.();
      const files = fs.readdirSync(dir);
      log(`${source.name}: tests exited ${result.code}, ${files.length} recordings`);
      if (!files.length) throw new Error(`Nothing was recorded for ${source.name}:\n${(result.stdout + result.stderr).slice(-3000)}`);
      // What a broken run did not reach would silently lose its cases.
      if (result.timedOut || (result.code !== 0 && !allowFailures)) {
        const why = result.timedOut ? 'took too long' : 'failed. If only some tests fail, and did before, add --allow-failures';
        throw new UserError(`The tests of ${source.name} ${why}. Nothing was saved.\n${(result.stdout + result.stderr).slice(-3000)}`);
      }
      for (const file of files) {
        for (const line of fs.readFileSync(path.join(dir, file), 'utf8').split('\n')) if (line) calls.set(line, JSON.parse(line));
      }
    });
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
  return [...calls.values()];
}

function bunCommand(source) {
  return { argv: ['bun', 'test', '--isolate', '--preload', path.join(here, 'bun-preload.mjs'), ...(source.record.filter ?? [])] };
}

function vitestCommand(source, base, list) {
  // Vite resolves a config's imports from the folder the config is in, so it has to sit in the project.
  const file = path.join(base, `.rustport-vitest-${process.pid}.config.mjs`);
  const user = source.record.config ? pathToFileURL(path.join(base, source.record.config)).href : null;
  fs.writeFileSync(
    file,
    `import fs from 'node:fs';
import { createRequire } from 'node:module';
import { mergeConfig } from 'vitest/config';
import { instrument } from ${JSON.stringify(pathToFileURL(path.join(here, 'instrument.mjs')).href)};
${user ? `import user from './${source.record.config}';` : 'const user = {};'}
const { typescriptFrom, modules } = JSON.parse(fs.readFileSync(${JSON.stringify(list)}, 'utf8'));
const ts = createRequire(typescriptFrom)('typescript');
export default mergeConfig(typeof user === 'function' ? await user({}) : user, {
  plugins: [{
    name: 'rustport-record',
    enforce: 'pre',
    transform(code, file) {
      const id = modules[file.split('?')[0]];
      return id ? instrument(ts, code, id, file) : null;
    },
  }],
  test: { setupFiles: [${JSON.stringify(path.join(here, 'recorder.mjs'))}] },
});
`,
  );
  return {
    argv: ['node', 'node_modules/vitest/vitest.mjs', 'run', '--config', path.basename(file), ...(source.record.filter ?? [])],
    cleanup: () => fs.rmSync(file, { force: true }),
  };
}

/**
 * Replay recorded inputs through the original with a frozen clock, twice and in opposite orders.
 * Only answers that agree become cases. Functions with outside effects are never replayed, and
 * those that change their arguments are left out: the answer does not show what they did.
 */
export async function buildCases(config, inventory, calls) {
  const replayable = new Set(
    Object.values(inventory.modules).flatMap((m) => m.exports.filter((e) => e.replayable).map((e) => e.symbol)),
  );
  const usable = calls.filter((call) => replayable.has(call.fn));
  const requests = usable.map((call, id) => ({ id, clock: CLOCK, watch: true, steps: [{ call: call.fn, args: call.args }] }));
  const [first, second] = await Promise.all([runOriginal(config, requests), runOriginal(config, [...requests].reverse())]);
  const byFunction = new Map();
  const changing = new Set(usable.filter((call, id) => [first, second].some((answers) => answers.get(id)?.results?.[0]?.changes)).map((call) => call.fn));
  let unstable = 0;
  usable.forEach((call, id) => {
    if (changing.has(call.fn)) return;
    const out = first.get(id)?.results?.[0];
    if (!out || out.opaque || JSON.stringify(out) !== JSON.stringify(second.get(id)?.results?.[0])) return void unstable++;
    if (!byFunction.has(call.fn)) byFunction.set(call.fn, []);
    byFunction.get(call.fn).push({ fn: call.fn, args: call.args, out });
  });
  const kept = [...byFunction.values()].flatMap((cases) => choose(cases, config.casesPerFunction));
  return { cases: kept, unstable, functions: byFunction.size };
}

/** Prefer cases that produce different answers, then short ones. */
function choose(cases, limit) {
  const size = (c) => JSON.stringify(c.args).length;
  const sorted = [...cases].sort((a, b) => size(a) - size(b));
  const outcomes = new Set();
  const distinct = [];
  const rest = [];
  for (const item of sorted) {
    const key = sha(JSON.stringify(item.out));
    (outcomes.has(key) ? rest : distinct).push(item);
    outcomes.add(key);
  }
  return [...distinct, ...rest].slice(0, limit);
}

/** A second look before anything is written: no case may repeat a long value of this machine's environment. */
export function refuseSecrets(cases, env = process.env) {
  const plain = plainEnv();
  const own = Object.entries(env).filter(([name, value]) => value.length >= 16 && !(name in plain) && !Object.values(plain).includes(value));
  for (const item of cases) {
    const text = JSON.stringify(item);
    const found = own.find(([, value]) => text.includes(JSON.stringify(value).slice(1, -1)));
    if (found) throw new Error(`A recorded call of ${item.fn} contains the value of ${found[0]} from this machine's environment. Nothing was saved.`);
  }
}

export function saveCases(config, inventory, cases, sources) {
  refuseSecrets(cases);
  const root = config.file('cases');
  const byModule = Map.groupBy(cases, (c) => c.fn.split('#')[0]);
  for (const id of Object.keys(inventory.modules)) {
    if (sources && !sources(id)) continue;
    fs.rmSync(path.join(root, `${id}.jsonl`), { force: true });
  }
  for (const [id, list] of byModule) {
    if (sources && !sources(id)) continue;
    const file = path.join(root, `${id}.jsonl`);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    list.sort((a, b) => a.fn.localeCompare(b.fn));
    fs.writeFileSync(file, list.map((c) => JSON.stringify(c)).join('\n') + '\n');
  }
}

export function loadCases(config, moduleId) {
  const file = config.file('cases', `${moduleId}.jsonl`);
  if (!fs.existsSync(file)) return [];
  return fs.readFileSync(file, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));
}
