import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { difference } from './codec.mjs';
import { loadCases } from './record.mjs';
import { runOriginal, runPort } from './probe.mjs';
import { CLOCK } from './record.mjs';
import { loadWaivedInputs } from './rust-index.mjs';
import { UserError, globToRegExp, mapLimit, readJson, walk, writeJson } from './util.mjs';

/** Compare the port with the stored answers of the original. */
export async function verifyCases(config, ids, ported, { live = false } = {}) {
  const cases = ids.flatMap((id) => loadCases(config, id)).filter((c) => ported.has(c.fn));
  const requests = cases.map((c, id) => ({ id, clock: CLOCK, steps: [{ call: c.fn, args: c.args }] }));
  if (!requests.length) return { checked: 0, failures: [], functions: new Set() };
  const port = await runPort(config, requests);
  const original = live ? await runOriginal(config, requests) : null;
  const waived = loadWaivedInputs(config);
  const failures = [];
  cases.forEach((c, id) => {
    const expected = original ? original.get(id).results[0] : c.out;
    const found = compareResult(expected, port.get(id).results[0]);
    if (found && !waived(c.fn, c.args)) failures.push({ fn: c.fn, args: c.args, difference: found });
  });
  return { checked: cases.length, failures, functions: new Set(cases.map((c) => c.fn)) };
}

export function compareResult(original, port) {
  if (original.opaque) return null;
  if ('err' in original !== 'err' in port) return `original ${short(original)}, Rust ${short(port)}`;
  if ('err' in original) return original.err === port.err ? null : `original threw ${short(original.err)}, Rust ${short(port.err)}`;
  return difference(original.ok, port.ok);
}
const short = (value) => (JSON.stringify(value) ?? 'nothing').slice(0, 400);

export function loadScenarios(config) {
  const dir = config.file('scenarios');
  if (!fs.existsSync(dir)) return [];
  const list = [];
  walk(dir, (file) => {
    if (!file.endsWith('.json')) return;
    const name = path.relative(dir, file).slice(0, -5).split(path.sep).join('/');
    list.push({ name, ...readJson(file) });
  });
  return list.sort((a, b) => a.name.localeCompare(b.name));
}

export const scenarioSymbols = (scenario) => [
  ...scenario.steps.flatMap((s) => (s.new ? [s.new] : s.get ? [s.get] : s.call?.includes('#') ? [s.call] : [])),
  ...(scenario.covers ?? []),
];

/** The scenarios that say something about these modules. */
export const scenariosOf = (config, ids) =>
  loadScenarios(config).filter((s) => scenarioSymbols(s).some((symbol) => ids.includes(symbol.split('#')[0])));

/** The steps that have a result. */
const compared = (scenario) => scenario.steps.filter((step) => !('advance' in step));

/** Run one side of a scenario in its own folder and return the answers plus the files and databases left behind. */
async function play(config, scenario, side) {
  const cwd = fs.mkdtempSync(path.join(os.tmpdir(), 'rustport-scenario-'));
  try {
    for (const [name, content] of Object.entries(scenario.files ?? {})) {
      const file = path.join(cwd, name);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, content);
    }
    for (const [name, script] of Object.entries(scenario.sqlite ?? {})) {
      const file = path.join(cwd, name);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      const { DatabaseSync } = await import('node:sqlite');
      const db = new DatabaseSync(file);
      db.exec(script);
      db.close();
    }
    const request = { id: 0, clock: scenario.clock ? Date.parse(scenario.clock) : CLOCK, steps: scenario.steps, source: scenario.source };
    const env = { HOME: cwd, ...scenario.env };
    const answers = side === 'original' ? await runOriginal(config, [request], { cwd, env }) : await runPort(config, [request], { cwd, env });
    const observed = { results: answers.get(0).results, files: {}, sqlite: {} };
    const wanted = (scenario.observe?.files ?? []).map(globToRegExp);
    walk(cwd, (file) => {
      const local = path.relative(cwd, file).split(path.sep).join('/');
      if (wanted.some((glob) => glob.test(local))) observed.files[local] = fs.readFileSync(file, 'utf8');
    });
    for (const name of scenario.observe?.sqlite ?? []) observed.sqlite[name] = await dumpSqlite(path.join(cwd, name));
    const root = fs.realpathSync(cwd);
    return normalize(config, scenario, JSON.parse(JSON.stringify(observed).replaceAll(root, '<cwd>').replaceAll(cwd, '<cwd>')));
  } finally {
    fs.rmSync(cwd, { recursive: true, force: true });
  }
}

/** Without comments and line breaks, except in what is quoted. */
const tidySql = (sql) =>
  sql?.replace(/('[^']*'|"[^"]*"|`[^`]*`|\[[^\]]*\])|(?:--.*|\/\*[^]*?\*\/|\s)+/g, (_, quoted) => quoted ?? ' ').trim();

export async function dumpSqlite(file) {
  if (!fs.existsSync(file)) return null;
  const { DatabaseSync } = await import('node:sqlite');
  const db = new DatabaseSync(file, { readOnly: true });
  try {
    const objects = db.prepare("SELECT type, name, sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name").all();
    const out = { schema: {}, tables: {}, userVersion: db.prepare('PRAGMA user_version').get().user_version };
    for (const { type, name, sql } of objects) {
      out.schema[`${type} ${name}`] = tidySql(sql) ?? null;
      if (type === 'table') {
        const rows = db.prepare(`SELECT * FROM "${name.replaceAll('"', '""')}"`).all();
        out.tables[name] = rows.map((row) =>
          Object.fromEntries(Object.entries(row).map(([k, v]) => [k, v instanceof Uint8Array ? { $: 'bytes', v: Buffer.from(v).toString('hex') } : v])),
        );
      }
    }
    return out;
  } finally {
    db.close();
  }
}

/** Random ids become numbered names in order of appearance, so both sides agree when their structure does. */
function normalize(config, scenario, value) {
  const rules = [
    { name: 'uuid', pattern: '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}' },
    ...config.normalize,
    ...(scenario.normalize ?? []),
  ];
  const names = new Map();
  const text = (s) =>
    rules.reduce(
      (out, rule) =>
        out.replace(new RegExp(rule.pattern, 'g'), (found) => {
          const key = `${rule.name}\0${found}`;
          if (!names.has(key)) names.set(key, `<${rule.name}:${[...names.keys()].filter((k) => k.startsWith(`${rule.name}\0`)).length + 1}>`);
          return names.get(key);
        }),
      s,
    );
  // Names are given in the order of the keys, so that two objects with the same content get the same.
  const nameAll = (v) => {
    if (typeof v === 'string') text(v);
    else if (Array.isArray(v)) v.forEach(nameAll);
    else if (v && typeof v === 'object') {
      for (const key of Object.keys(v).sort()) {
        text(key);
        nameAll(v[key]);
      }
    }
  };
  nameAll(value);
  const visit = (v) => {
    if (typeof v === 'string') return text(v);
    if (Array.isArray(v)) return v.map(visit);
    if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, item]) => [text(k), visit(item)]));
    return v;
  };
  return visit(value);
}

const goldenFile = (config, name) => config.file('golden', `${name}.json`);

export async function recordScenarios(config, scenarios, log) {
  await mapLimit(scenarios, 4, async (scenario) => {
    const [first, second] = await Promise.all([play(config, scenario, 'original'), play(config, scenario, 'original')]);
    const unstable = difference(first, second);
    if (unstable) throw new UserError(`Scenario ${scenario.name} gives a different answer each time. Add a "normalize" rule. ${unstable}`);
    first.results.forEach((result, index) => {
      const step = compared(scenario)[index];
      if (result.err !== undefined && !step.throws) log(`  ${scenario.name} step ${index} (${step.call ?? step.new}) throws: ${result.err.slice(0, 200)}`);
      if (result.opaque) log(`  ${scenario.name} step ${index} returns a ${result.opaque}, which cannot be compared. Use "as".`);
    });
    writeJson(goldenFile(config, scenario.name), first);
  });
}

const OUTDATED = 'the golden result is out of date. Run "rustport record --scenarios".';

/** Whether the original still gives the answers that are stored. */
export async function verifyRecordings(config, ids, ported, scenarios) {
  const cases = ids.flatMap((id) => loadCases(config, id)).filter((c) => ported.has(c.fn));
  const answers = await runOriginal(config, cases.map((c, id) => ({ id, clock: CLOCK, watch: true, steps: [{ call: c.fn, args: c.args }] })));
  const changing = new Set(cases.filter((c, id) => answers.get(id).results[0].changes).map((c) => c.fn));
  const changed = new Set(cases.filter((c, id) => compareResult(answers.get(id).results[0], c.out)).map((c) => c.fn));
  const problems = [...changed].map((fn) => `The recorded cases of ${fn} are out of date. Run "rustport record"`);
  for (const fn of changing) problems.push(`${fn} changes its arguments, which recorded cases do not show. Run "rustport record", and prove it with a scenario or a test`);
  await mapLimit(scenarios, 4, async (scenario) => {
    const golden = readJson(goldenFile(config, scenario.name));
    if (golden && difference(golden, await play(config, scenario, 'original'))) problems.push(`Scenario ${scenario.name}: ${OUTDATED}`);
  });
  return problems;
}

export async function verifyScenarios(config, scenarios) {
  const failures = [];
  await mapLimit(scenarios, 4, async (scenario) => {
    const golden = readJson(goldenFile(config, scenario.name));
    if (!golden) return void failures.push({ scenario: scenario.name, difference: 'no golden result. Run "rustport record --scenarios".' });
    let port;
    try {
      port = await play(config, scenario, 'port');
    } catch (error) {
      return void failures.push({ scenario: scenario.name, difference: error.message });
    }
    const steps = compared(scenario);
    if (golden.results.length !== steps.length) return void failures.push({ scenario: scenario.name, difference: OUTDATED });
    const [given, wanted] = [port.results.length, steps.length];
    if (given !== wanted) return void failures.push({ scenario: scenario.name, difference: `Rust gave ${given} results for ${wanted} steps` });
    for (const [i, expected] of golden.results.entries()) {
      const found = compareResult(expected, port.results[i]);
      if (found) return void failures.push({ scenario: scenario.name, step: i, call: steps[i].call ?? steps[i].new, difference: found });
    }
    const found = difference(golden.files, port.files, {}, 'files') ?? difference(golden.sqlite, port.sqlite, {}, 'sqlite');
    if (found) failures.push({ scenario: scenario.name, difference: found });
  });
  return failures;
}
