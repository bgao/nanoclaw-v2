import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

export const sha = (text) => crypto.createHash('sha256').update(text).digest('hex').slice(0, 16);

export function readJson(file, fallback) {
  if (!fs.existsSync(file)) return fallback;
  return JSON.parse(fs.readFileSync(file, 'utf8'));
}

export function writeJson(file, value) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const tmp = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(value, null, 2) + '\n');
  fs.renameSync(tmp, file);
}

/** `*` stays inside a path segment, `**` crosses segments. */
export function globToRegExp(glob) {
  let out = '';
  for (let i = 0; i < glob.length; i++) {
    if (glob.startsWith('**/', i)) {
      out += '(?:.*/)?';
      i += 2;
    } else if (glob.startsWith('**', i)) {
      out += '.*';
      i += 1;
    } else if (glob[i] === '*') out += '[^/]*';
    else out += glob[i].replace(/[.+?^${}()|[\]\\]/g, '\\$&');
  }
  return new RegExp(`^${out}$`);
}

export const matchesAny = (value, globs = []) => globs.some((glob) => globToRegExp(glob).test(value));

export function walk(dir, visit, skip = new Set(['node_modules', '.git', 'target', 'dist'])) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (skip.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, visit, skip);
    else if (entry.isFile()) visit(full);
  }
}

/** What a program needs to run at all. None of it is anybody's secret. */
const PLAIN = ['PATH', 'HOME', 'TMPDIR', 'SHELL', 'USER', 'LANG', 'LC_ALL', 'TZ', 'TERM'];

/**
 * The environment for the code under test. Recorded calls are committed, and a test may pass all
 * of `process.env` to a function, so it must hold no token, account or session of this machine.
 */
export function plainEnv(more = {}) {
  return { ...Object.fromEntries(PLAIN.filter((name) => name in process.env).map((name) => [name, process.env[name]])), ...more };
}

/** Ways to end the commands that run now. They do not hear Ctrl-C themselves. */
const running = new Set();
process.on('exit', () => running.forEach((kill) => kill()));
for (const [signal, code] of [['SIGINT', 130], ['SIGTERM', 143], ['SIGHUP', 129]]) process.on(signal, () => process.exit(code));

/** Everything a process has started, and what that has started. */
function startedBy(pid) {
  const all = spawnSync('ps', ['-A', '-o', 'pid=,ppid='], { encoding: 'utf8' }).stdout ?? '';
  const parents = all.trim().split('\n').map((line) => line.trim().split(/\s+/).map(Number));
  const below = (of) => parents.filter(([, parent]) => parent === of).flatMap(([child]) => [child, ...below(child)]);
  return below(pid);
}

/** Run a command to completion. Kills it, and says so, when it outlives `timeoutMs`. */
export function run(argv, { cwd, input, env, timeoutMs = 600_000, inherit = false, plain = false } = {}) {
  return new Promise((resolve) => {
    // A group of its own, so that what it started ends with it. One that uses our terminal has to stay in ours.
    const child = spawn(argv[0], argv.slice(1), {
      cwd,
      detached: !inherit,
      env: plain ? plainEnv(env) : { ...process.env, ...env },
      stdio: [input === undefined ? 'ignore' : 'pipe', inherit ? 'inherit' : 'pipe', inherit ? 'inherit' : 'pipe'],
    });
    const out = [];
    const err = [];
    let timedOut = false;
    const kill = () => {
      for (const pid of inherit ? [child.pid, ...startedBy(child.pid)] : [-child.pid]) {
        try {
          process.kill(pid, 'SIGKILL');
        } catch {
          // It has ended.
        }
      }
    };
    if (!inherit) running.add(kill);
    const timer = setTimeout(() => {
      timedOut = true;
      kill();
      // Something that left the group can still hold the pipes open.
      setTimeout(() => [child.stdout, child.stderr].forEach((pipe) => pipe?.destroy()), 2000).unref();
    }, timeoutMs);
    child.stdout?.on('data', (chunk) => out.push(chunk));
    child.stderr?.on('data', (chunk) => err.push(chunk));
    child.on('error', (error) => {
      running.delete(kill);
      clearTimeout(timer);
      resolve({ code: 127, stdout: '', stderr: String(error), timedOut });
    });
    child.on('close', (code) => {
      running.delete(kill);
      clearTimeout(timer);
      resolve({ code: timedOut ? 124 : (code ?? 1), stdout: Buffer.concat(out).toString(), stderr: Buffer.concat(err).toString(), timedOut });
    });
    if (input !== undefined) {
      child.stdin.on('error', () => {}); // The child may exit before it reads everything.
      child.stdin.end(input);
    }
  });
}

export async function mapLimit(items, limit, fn) {
  const results = new Array(items.length);
  let next = 0;
  await Promise.all(
    Array.from({ length: Math.min(limit, items.length) }, async () => {
      while (next < items.length) {
        const index = next++;
        results[index] = await fn(items[index], index);
      }
    }),
  );
  return results;
}

export class UserError extends Error {}
