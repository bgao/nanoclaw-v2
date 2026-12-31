import path from 'node:path';

import { loadCases } from './record.mjs';
import { portedFunctions } from './probe.mjs';
import { expand, indexRust, loadWaivers } from './rust-index.mjs';
import { coversOf } from './trace.mjs';
import { scenarioSymbols, scenariosOf, verifyCases, verifyRecordings, verifyScenarios } from './verify.mjs';
import { readJson, run, writeJson } from './util.mjs';

const ledgerFile = (config) => config.file('ledger.json');
export const loadLedger = (config) => readJson(ledgerFile(config), { modules: {} });

/** What a module must account for: everything it exports that exists at run time. */
export const runtimeExports = (module) => [...new Map(module.exports.filter((e) => e.kind !== 'type').map((e) => [e.symbol, e])).values()];

/** `done`, `stale` when the original changed since, or `todo`. */
export function moduleState(ledger, module) {
  const entry = ledger.modules[module.id];
  if (!entry) return 'todo';
  return entry.hash === module.hash ? 'done' : 'stale';
}

export async function gate(config, inventory, ids, { checks = true, log = () => {} } = {}) {
  const problems = [];
  const index = indexRust(config);
  const waived = loadWaivers(config);
  const known = new Set(Object.values(inventory.modules).flatMap((m) => m.exports.map((e) => e.symbol)));

  for (const symbol of index.ports.keys()) if (!known.has(symbol)) problems.push(`A marker names ${symbol}, which the original does not export`);
  const files = new Set();
  for (const id of ids) {
    for (const entry of runtimeExports(inventory.modules[id])) {
      const at = index.ports.get(entry.symbol);
      if (at) at.forEach((place) => files.add(place.file));
      else if (!waived(entry.symbol)) problems.push(`Not ported: ${entry.symbol} (line ${entry.line})`);
    }
  }
  for (const stub of index.stubs) if (files.has(stub.file)) problems.push(`Stub left in ${stub.file}:${stub.line}`);

  const steps = [...config.rust.build, ...(checks ? config.rust.checks : [])];
  for (const argv of steps) {
    log(`  ${argv.join(' ')}`);
    const result = await run(argv, { cwd: path.join(config.root, config.rust.dir) });
    if (result.code !== 0) problems.push(`${argv.join(' ')} failed:\n${(result.stdout + result.stderr).slice(-6000)}`);
    if (result.code !== 0 && config.rust.build.includes(argv)) return { ok: false, problems, evidence: {} };
  }

  const registered = await portedFunctions(config);
  const cases = await verifyCases(config, ids, registered);
  problems.push(...describe(cases.failures));
  const scenarios = scenariosOf(config, ids);
  if (checks) problems.push(...(await verifyRecordings(config, ids, registered, scenarios)));
  const failed = await verifyScenarios(config, scenarios);
  problems.push(...failed.map((f) => `Scenario ${f.scenario}${f.step === undefined ? '' : ` step ${f.step} ${f.call}`}: ${f.difference}`));
  const played = new Set(scenarios.flatMap(scenarioSymbols));
  const compared = await runComparisons(config, ids, problems, log);

  const evidence = {};
  for (const id of ids) {
    const recorded = new Set(loadCases(config, id).map((c) => c.fn));
    evidence[id] = {};
    for (const entry of runtimeExports(inventory.modules[id])) {
      const waiver = waived(entry.symbol);
      if (waiver) {
        evidence[id][entry.name] = `waived: ${waiver.reason}`;
        continue;
      }
      if (recorded.has(entry.symbol) && !registered.has(entry.symbol)) {
        problems.push(`${entry.symbol} has recorded cases, but the Rust probe does not register it`);
      }
      const proof = [
        cases.functions.has(entry.symbol) && 'replayed',
        [...played].some((s) => s === entry.symbol || s.startsWith(`${entry.symbol}.`)) && 'scenario',
        compared.has(entry.symbol) && 'compared',
        index.tests.has(entry.symbol) && 'test',
      ].filter(Boolean);
      if (!proof.length && entry.kind !== 'const' && entry.kind !== 'enum') {
        problems.push(`No evidence for ${entry.symbol}. Add a scenario, or a Rust test marked "// verifies: ${entry.symbol}"`);
      }
      evidence[id][entry.name] = proof.join('+') || entry.kind;
    }
  }
  if (!problems.length && checks) {
    const ledger = loadLedger(config);
    for (const id of ids) ledger.modules[id] = { hash: inventory.modules[id].hash, evidence: evidence[id] };
    ledger.modules = Object.fromEntries(Object.entries(ledger.modules).sort(([a], [b]) => a.localeCompare(b)));
    writeJson(ledgerFile(config), ledger);
  }
  return { ok: !problems.length, problems, evidence, checked: cases.checked, scenarios: scenarios.length };
}

/**
 * The project's own programs that run both sides as a whole, such as a command line against its server.
 * `rustport trace` measures what each exercises. It exits with 0 when both sides agree.
 */
async function runComparisons(config, ids, problems, log) {
  const covered = new Set();
  for (const comparison of config.comparisons) {
    const argv = comparison.run;
    const symbols = coversOf(config, comparison).flatMap(expand);
    if (!symbols.some((symbol) => ids.includes(symbol.split('#')[0]))) continue;
    log(`  ${argv.join(' ')}`);
    const result = await run(argv, { cwd: config.root });
    if (result.code === 0) symbols.forEach((symbol) => covered.add(symbol));
    else problems.push(`${argv.join(' ')} failed:\n${(result.stdout + result.stderr).slice(-6000)}`);
  }
  return covered;
}

/** At most three examples per function, so one bug does not hide the others. */
export function describe(failures) {
  return [...Map.groupBy(failures, (f) => f.fn)].map(
    ([fn, list]) =>
      `${list.length} differences in ${fn}:\n` +
      list.slice(0, 3).map((f) => `    args ${JSON.stringify(f.args).slice(0, 500)}\n    ${f.difference}`).join('\n'),
  );
}
