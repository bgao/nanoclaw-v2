import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { sourceOf } from './config.mjs';
import { UserError, mapLimit, run } from './util.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const parse = (text) => new Map(text.split('\n').filter(Boolean).map((line) => JSON.parse(line)).map((a) => [a.id, a]));

const stepSymbol = (step) => step.call?.includes('#') ? step.call : (step.new ?? step.get);
export function requestSource(config, request) {
  if (request.source) return config.sources.find((s) => s.name === request.source);
  return sourceOf(config, request.steps.map(stepSymbol).find(Boolean).split('#')[0]);
}

/** Answer requests with the original. `cwd` defaults to a scratch folder, so nothing touches the project. */
export async function runOriginal(config, requests, { cwd, env } = {}) {
  const groups = Map.groupBy(requests, (request) => requestSource(config, request));
  const answers = new Map();
  await mapLimit([...groups], 4, async ([source, list]) => {
    const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'rustport-probe-'));
    const home = path.join(scratch, 'home');
    fs.mkdirSync(home);
    try {
      const files = { RUSTPORT_REQUESTS: path.join(scratch, 'requests'), RUSTPORT_ANSWERS: path.join(scratch, 'answers') };
      fs.writeFileSync(files.RUSTPORT_REQUESTS, list.map((r) => JSON.stringify(r)).join('\n'));
      fs.writeFileSync(files.RUSTPORT_ANSWERS, '');
      const base = path.join(config.root, source.root ?? '.');
      // A loader such as tsx has to be found from the project even though the process runs elsewhere.
      const runner = source.runner.map((part, i) => (source.runner[i - 1] === '--import' && !part.startsWith('.') ? importUrl(base, part) : part));
      const result = await run([...runner, path.join(here, 'probe-original.mjs')], {
        cwd: cwd ?? scratch,
        env: { HOME: home, TZ: 'UTC', ...env, ...files, RUSTPORT_ROOT: config.root },
        plain: true,
      });
      const got = parse(fs.readFileSync(files.RUSTPORT_ANSWERS, 'utf8'));
      if (result.code !== 0 || got.size !== list.length) {
        const missing = list.find((r) => !got.has(r.id));
        throw new UserError(
          `The original stopped (exit ${result.code}) at ${JSON.stringify(missing?.steps[0])?.slice(0, 300)}\n${(result.stderr || result.stdout).slice(-2000)}`,
        );
      }
      for (const [id, answer] of got) answers.set(id, answer);
    } finally {
      fs.rmSync(scratch, { recursive: true, force: true });
    }
  });
  return answers;
}

function importUrl(base, name) {
  let at = base;
  while (!fs.existsSync(path.join(at, 'node_modules', name))) {
    if (path.dirname(at) === at) throw new UserError(`Cannot find the package ${name} from ${base}`);
    at = path.dirname(at);
  }
  const dir = path.join(at, 'node_modules', name);
  const pkg = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'));
  const pick = (entry) => (typeof entry === 'string' ? entry : entry && pick(entry.import ?? entry.default));
  return `file://${path.join(dir, pick(pkg.exports?.['.'] ?? pkg.exports) ?? pkg.main)}`;
}

/** The probe runs in a scratch folder, so the parts of its command that are project files become absolute. */
const probeCommand = (config) =>
  config.rust.probe.map((part, i) => {
    const file = path.resolve(config.root, part);
    if (!fs.existsSync(file)) return i === 0 && part.includes('/') ? file : part;
    return part.includes('/') || fs.statSync(file).isFile() ? file : part;
  });

/** Answer requests with the Rust port. */
export async function runPort(config, requests, { cwd, env } = {}) {
  const scratch = cwd ? null : fs.mkdtempSync(path.join(os.tmpdir(), 'rustport-port-'));
  try {
    const result = await run(probeCommand(config), {
      cwd: cwd ?? scratch,
      env: { TZ: 'UTC', HOME: cwd ?? scratch, ...env },
      plain: true,
      input: requests.map((r) => JSON.stringify(r)).join('\n') + '\n',
    });
    const answers = parse(result.stdout);
    if (result.code !== 0 || answers.size !== requests.length) {
      const missing = requests.find((r) => !answers.has(r.id));
      throw new UserError(
        `The Rust probe stopped (exit ${result.code}) at ${JSON.stringify(missing?.steps[0])?.slice(0, 500)}\n${result.stderr.slice(-2000)}`,
      );
    }
    return answers;
  } finally {
    if (scratch) fs.rmSync(scratch, { recursive: true, force: true });
  }
}

export async function portedFunctions(config) {
  const result = await run([...probeCommand(config), '--list'], { cwd: config.root });
  if (result.code !== 0) throw new UserError(`Cannot run the Rust probe: ${result.stderr.slice(-1000)}`);
  return new Set(result.stdout.split('\n').filter(Boolean));
}
