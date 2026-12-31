#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';

import { CONFIG_NAME, loadConfig } from './lib/config.mjs';
import { fuzz } from './lib/fuzz.mjs';
import { describe, gate, loadLedger, moduleState, runtimeExports } from './lib/gate.mjs';
import { packet } from './lib/packet.mjs';
import { plan } from './lib/plan.mjs';
import { portedFunctions } from './lib/probe.mjs';
import { buildCases, recordInputs, saveCases } from './lib/record.mjs';
import { sourceOf } from './lib/config.mjs';
import { scan } from './lib/scan.mjs';
import { trace } from './lib/trace.mjs';
import { UserError, readJson, run, writeJson } from './lib/util.mjs';
import { loadScenarios, recordScenarios, scenariosOf, verifyCases, verifyScenarios } from './lib/verify.mjs';

const HELP = `rustport: port TypeScript or JavaScript to Rust with the original as the oracle

  init                       write a starter ${CONFIG_NAME}
  scan                       read the original and rebuild the slice plan
  record [--source NAME]     run the original's tests, keep function inputs and answers
                             (--allow-failures also when some of its tests fail)
  record --scenarios [NAME]  play the scenarios through the original
  status [--json]            what is done, stale and left
  next                       the first slice that is ready to port
  packet SLICE               print the work order for a slice
  verify [SLICE|MODULE..]    compare the port with the recorded answers (--live reruns the original)
  fuzz [SLICE|MODULE..]      compare both sides on mutated inputs (--seed N --count N)
  trace NAME                 play a comparison, keep which functions it enters, print the ones it never does
  gate SLICE|MODULE..        decide whether it is done, and record it (--fast skips lint and tests)
  run --worker CMD           loop: work order on the worker's stdin, gate, feedback (--slices N --attempts N --commit)
`;

const { values: flags, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    source: { type: 'string' }, scenarios: { type: 'boolean' }, json: { type: 'boolean' }, live: { type: 'boolean' },
    fast: { type: 'boolean' }, seed: { type: 'string' }, count: { type: 'string' }, worker: { type: 'string' },
    slices: { type: 'string' }, attempts: { type: 'string' }, commit: { type: 'boolean' }, help: { type: 'boolean' },
    'allow-failures': { type: 'boolean' },
  },
});
const [command, ...names] = positionals;
const log = (text) => console.log(text);

function select(inventory, slices, wanted) {
  if (!wanted.length) return Object.keys(inventory.modules);
  return wanted.flatMap((name) => {
    const slice = slices.find((s) => s.id === name);
    if (slice) return slice.modules;
    const ids = Object.keys(inventory.modules).filter((id) => id === name || id.startsWith(name.endsWith('/') ? name : `${name}/`));
    if (!ids.length) throw new UserError(`No slice or module is called ${name}`);
    return ids;
  });
}

function status(config, inventory, slices) {
  const ledger = loadLedger(config);
  const states = Object.values(inventory.modules).map((m) => ({ m, state: moduleState(ledger, m) }));
  const done = states.filter((s) => s.state === 'done');
  const sum = (list) => list.reduce((n, { m }) => n + m.code, 0);
  const proofs = done.flatMap(({ m }) => Object.values(ledger.modules[m.id].evidence));
  return {
    modules: { done: done.length, total: states.length },
    codeLines: { done: sum(done), total: sum(states) },
    stale: states.filter((s) => s.state === 'stale').map((s) => s.m.id),
    evidence: {
      comparedWithOriginal: proofs.filter((p) => /replayed|scenario|compared/.test(p)).length,
      rustTestOnly: proofs.filter((p) => p === 'test').length,
      waived: proofs.filter((p) => p.startsWith('waived')).length,
      constants: proofs.filter((p) => p === 'const' || p === 'enum').length,
    },
    slices: slices.map((s) => ({
      id: s.id, code: s.code, modules: s.modules.length,
      done: s.modules.filter((id) => moduleState(ledger, inventory.modules[id]) === 'done').length,
    })),
  };
}

/** The first unfinished slice whose dependencies are all done. */
function nextSlice(config, inventory, slices) {
  const ledger = loadLedger(config);
  const done = (id) => moduleState(ledger, inventory.modules[id]) === 'done';
  return slices.find(
    (s) =>
      !s.modules.every(done) &&
      s.modules.every((id) => inventory.modules[id].imports.every((i) => i.typeOnly || i.dynamic || s.modules.includes(i.id) || !inventory.modules[i.id] || done(i.id))),
  );
}

async function work(config, inventory, slices) {
  if (!flags.worker) throw new UserError('run needs --worker "command"');
  const attempts = Number(flags.attempts ?? 4);
  for (let n = Number(flags.slices ?? Infinity); n > 0; n--) {
    const slice = nextSlice(config, inventory, slices);
    if (!slice) return log('Nothing is ready to port.');
    let feedback;
    let passed = false;
    for (let attempt = 1; attempt <= attempts && !passed; attempt++) {
      log(`${slice.id} attempt ${attempt} of ${attempts}: ${slice.modules.join(', ')}`);
      const order = packet(config, inventory, slice, { feedback });
      const result = await run(['sh', '-c', flags.worker], { cwd: config.root, input: order, inherit: true, timeoutMs: 7_200_000 });
      if (result.code !== 0) log(`  the worker exited ${result.code}`);
      const verdict = await gate(config, inventory, slice.modules, { log });
      passed = verdict.ok;
      feedback = verdict.problems.join('\n\n');
      if (!passed) log(feedback);
    }
    if (!passed) throw new UserError(`${slice.id} did not pass after ${attempts} attempts`);
    if (flags.commit) {
      const paths = [config.rust.dir, path.relative(config.root, config.stateDir)];
      for (const argv of [['git', 'add', ...paths], ['git', 'commit', '-m', `Port ${slice.id} to Rust`, '--', ...paths]]) {
        const result = await run(argv, { cwd: config.root });
        if (result.code !== 0) throw new UserError(`${argv.join(' ')} failed: ${result.stderr || result.stdout}`);
      }
    }
  }
}

async function main() {
  if (!command || flags.help) return log(HELP);
  if (command === 'init') {
    const file = path.resolve(CONFIG_NAME);
    if (fs.existsSync(file)) throw new UserError(`${CONFIG_NAME} already exists`);
    const tests = ['**/*.test.*', '**/*.spec.*', '**/*.d.ts'];
    return writeJson(file, {
      state: 'rustport',
      sources: [{
        name: 'main', root: '.', ...(fs.existsSync('tsconfig.json') && { tsconfig: 'tsconfig.json' }),
        include: ['src/**/*.ts', 'src/**/*.js'], exclude: tests, runner: ['node', '--import', 'tsx'],
        record: { kind: 'vitest', filter: [] },
      }],
      rust: {
        dir: 'rust', probe: ['rust/target/debug/probe'], build: [['cargo', 'build', '--workspace', '--quiet']],
        checks: [['cargo', 'fmt', '--all', '--check'], ['cargo', 'clippy', '--workspace', '--all-targets', '--quiet', '--', '-D', 'warnings'], ['cargo', 'test', '--workspace', '--quiet']],
      },
    });
  }
  const config = loadConfig();
  // Always read the original afresh, so a stale inventory cannot hide a change.
  const inventory = scan(config);
  const { slices } = plan(config, inventory);

  switch (command) {
    case 'scan': {
      const exports = Object.values(inventory.modules).flatMap(runtimeExports);
      const fns = exports.filter((e) => e.kind === 'function');
      return log(`${Object.keys(inventory.modules).length} modules, ${exports.length} runtime exports, ${fns.filter((e) => e.replayable).length} of ${fns.length} functions replayable, ${slices.length} slices`);
    }
    case 'record': {
      if (flags.scenarios) {
        const list = loadScenarios(config).filter((s) => !names.length || names.some((n) => s.name.startsWith(n)));
        await recordScenarios(config, list, log);
        return log(`${list.length} scenarios recorded`);
      }
      const calls = await recordInputs(config, inventory, { only: flags.source, log, allowFailures: flags['allow-failures'] });
      const { cases, unstable, functions } = await buildCases(config, inventory, calls);
      saveCases(config, inventory, cases, flags.source && ((id) => sourceOf(config, id).name === flags.source));
      return log(`${calls.length} distinct calls seen, ${cases.length} cases kept for ${functions} functions, ${unstable} dropped as not repeatable`);
    }
    case 'status': {
      const report = status(config, inventory, slices);
      if (flags.json) return log(JSON.stringify(report, null, 2));
      const { modules, codeLines, evidence } = report;
      log(`${modules.done} of ${modules.total} modules, ${codeLines.done} of ${codeLines.total} code lines`);
      log(`Exports compared with the original: ${evidence.comparedWithOriginal}, Rust tests only: ${evidence.rustTestOnly}, waived: ${evidence.waived}, constants: ${evidence.constants}`);
      if (report.stale.length) log(`Stale, the original changed: ${report.stale.join(', ')}`);
      for (const s of report.slices) if (s.done < s.modules) log(`  ${s.id}  ${s.done}/${s.modules} modules, ${s.code} lines`);
      return;
    }
    case 'next':
      return log(nextSlice(config, inventory, slices)?.id ?? 'none');
    case 'packet': {
      const slice = slices.find((s) => s.id === names[0]) ?? { id: names.join(' '), modules: select(inventory, slices, names) };
      return process.stdout.write(packet(config, inventory, slice));
    }
    case 'verify': {
      const ids = select(inventory, slices, names);
      const cases = await verifyCases(config, ids, await portedFunctions(config), { live: flags.live });
      const scenarios = names.length ? scenariosOf(config, ids) : loadScenarios(config);
      const failed = await verifyScenarios(config, scenarios);
      describe(cases.failures).forEach(log);
      failed.forEach((f) => log(`Scenario ${f.scenario} ${f.call ?? ''}: ${f.difference}`));
      log(`${cases.checked} cases in ${cases.functions.size} functions, ${cases.failures.length} differ. ${scenarios.length} scenarios, ${failed.length} differ.`);
      process.exitCode = cases.failures.length || failed.length ? 1 : 0;
      return;
    }
    case 'fuzz': {
      const skip = readJson(config.file('fuzz-skip.json'), []).map((s) => s.symbol);
      const result = await fuzz(config, select(inventory, slices, names), await portedFunctions(config), {
        seed: Number(flags.seed ?? 1), perFunction: Number(flags.count ?? 60), skip,
      });
      describe(result.failures).forEach(log);
      log(`${result.checked} mutated inputs in ${result.functions} functions, ${result.failures.length} differ, ${result.outside ?? 0} outside the declared types`);
      process.exitCode = result.failures.length ? 1 : 0;
      return;
    }
    case 'trace': {
      const { covers, missed } = await trace(config, inventory, names[0]);
      missed.forEach((symbol) => log(`Never entered: ${symbol}`));
      return log(`${names[0]} enters ${covers.length} exports. Of the modules it touches, ${missed.length} functions are never entered.`);
    }
    case 'gate': {
      if (!names.length) throw new UserError('gate needs a slice or module');
      const verdict = await gate(config, inventory, select(inventory, slices, names), { checks: !flags.fast, log });
      verdict.problems.forEach(log);
      log(verdict.ok ? `Passed: ${verdict.checked} cases, ${verdict.scenarios} scenarios${flags.fast ? ' (not recorded, --fast)' : ''}` : `Not done: ${verdict.problems.length} problems`);
      process.exitCode = verdict.ok ? 0 : 1;
      return;
    }
    case 'run':
      return work(config, inventory, slices);
    default:
      throw new UserError(`Unknown command ${command}\n\n${HELP}`);
  }
}

main().catch((error) => {
  console.error(error instanceof UserError ? error.message : error);
  process.exitCode = 1;
});
