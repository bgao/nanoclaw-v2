/**
 * Runs the same commands through the TypeScript `ncl` and the Rust one, against one
 * TypeScript host in a scratch folder, and compares output and exit codes.
 *
 *   node rust/parity/ncl.mjs
 */
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const original = process.env.RUSTPORT_ORIGINAL ?? root;
const cwd = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'ncl-parity-')));
fs.mkdirSync(path.join(cwd, 'data'));
fs.mkdirSync(path.join(cwd, 'groups'));
const tsx = path.join(root, 'node_modules/tsx/dist/cli.mjs');
const env = { ...process.env, TZ: 'America/New_York', HOME: cwd };
const clients = {
  typescript: ['node', [tsx, path.join(original, 'src/cli/client.ts')]],
  rust: [path.join(root, 'rust/target/debug/ncl'), []],
};

const run = (client, args, { input = '', at = cwd } = {}) =>
  new Promise((resolve) => {
    const [command, lead] = clients[client];
    const child = spawn(command, [...lead, ...args], { cwd: at, env });
    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => (stdout += d));
    child.stderr.on('data', (d) => (stderr += d));
    child.stdin.on('error', () => {});
    child.stdin.end(input);
    child.on('close', (code) => resolve({ code, stdout, stderr }));
  });

let failed = 0;
let checked = 0;
async function compare(args, options) {
  // Every request has an id of its own, which --json shows.
  const [ts, rust] = (await Promise.all([run('typescript', args, options), run('rust', args, options)])).map((result) => ({
    ...result,
    // The age of a task goes up between the two calls.
    stdout: result.stdout.replace(/"id": "[0-9a-f-]{36}"/, '"id": "<request>"').replace(/  \ds  /g, '  <age>  ').replace(/"(\w*age\w*)": \d+/g, '"$1": "<age>"'),
  }));
  checked++;
  if (JSON.stringify(ts) === JSON.stringify(rust)) return ts;
  failed++;
  console.log(`DIFFERENT: ncl ${args.join(' ')}\n  typescript ${JSON.stringify(ts).slice(0, 600)}\n  rust       ${JSON.stringify(rust).slice(0, 600)}`);
  return ts;
}

/** A host that answers whatever bytes it is told to. */
async function fakeHost(reply) {
  const at = fs.mkdtempSync(path.join(cwd, 'fake-'));
  fs.mkdirSync(path.join(at, 'data'));
  const server = net.createServer((conn) => conn.on('data', () => conn.end(reply)));
  await new Promise((done) => server.listen(path.join(at, 'data/ncl.sock'), done));
  return { at, close: () => server.close() };
}

const host = spawn('node', [tsx, path.join(root, 'rust/parity/ts-host.ts')], { cwd, env });
try {
  let log = '';
  await new Promise((resolve, reject) => {
    host.stderr.on('data', (d) => (log += d));
    host.stdout.on('data', (d) => (log += d).split('\n').includes('ready') && resolve());
    host.on('exit', (code) => reject(new Error(`the host exited with ${code}:\n${log}`)));
  });

  await Promise.all([
    compare([]),
    compare(['--help']),
    compare(['--json']),
    compare(['help']),
    compare(['groups', 'help']),
    compare(['tasks', 'create', '--help']),
    compare(['no', 'such', 'command']),
    compare(['groups', 'list']),
    compare(['groups', 'get', 'nope']),
    compare(['groups', 'list', '--stdin-json'], { input: '' }),
    compare(['groups', 'list', '--stdin-json'], { input: '[1]' }),
    compare(['groups', 'list', '--id', 'x', '--stdin-json'], { input: '{"id":"y"}' }),
    compare(['groups', 'list', '--stdin-json', '--json'], { input: `{"x":"${'a'.repeat(70_000)}"}` }),
    compare(['groups', 'list'], { at: '/tmp' }),
  ]);

  const created = await run('rust', ['groups', 'create', '--name', 'Älpha 漢字', '--folder', 'alpha', '--json']);
  if (created.code !== 0) throw new Error(`groups create failed: ${created.stdout}${created.stderr}`);
  const group = JSON.parse(created.stdout).data.id;
  await run('typescript', ['groups', 'create', '--name', 'Beta', '--folder', 'beta']);
  const task = await run('rust', ['tasks', 'create', '--group', group, '--stdin-json', '--process-after', '2999-01-01 09:00'], {
    input: '{"prompt":"Say \\"hi\\" to 世界\\nand more","name":"greet"}',
  });
  if (task.code !== 0) throw new Error(`tasks create failed: ${task.stdout}${task.stderr}`);
  await Promise.all([
    compare(['groups', 'list']),
    compare(['groups', 'list', '--json']),
    compare(['groups', 'get', group]),
    compare(['groups', 'config', 'get', '--id', group]),
    compare(['groups', 'create', '--name', 'Beta', '--folder', '../x']),
    compare(['tasks', 'list']),
    compare(['tasks', 'list', '--group', group, '--json']),
    compare(['sessions', 'list']),
  ]);

  const replies = [
    'not json\n', '{"id":"1","ok":true', '', '{"id":"1","ok":true,"human":"","data":[1]}\n', '{"id":"1","ok":true,"extra":1,"data":null}\n',
    `{"id":"1","ok":true,"data":[{"at":"2026-07-05T14:30:00.000Z","n":1.50}]}\nignored`, `{"ok":true,"data":"${'e'.repeat(200_000)}"}\n`,
  ];
  for (const reply of replies) {
    const fake = await fakeHost(reply);
    if (reply === replies[0]) {
      // The parser's own words differ; what comes before them, the stream and the exit code do not.
      const [ts, rust] = await Promise.all(['typescript', 'rust'].map((c) => run(c, ['x'], { at: fake.at })));
      const lead = 'ncl: transport error: malformed response from host: ';
      checked++;
      if (![ts, rust].every((r) => r.code === 2 && r.stderr.startsWith(lead))) failed++, console.log('DIFFERENT:', ts, rust);
    } else {
      await compare(['x'], { at: fake.at });
      await compare(['x', '--json'], { at: fake.at });
    }
    fake.close();
  }

  // The TypeScript client garbles a character that two chunks of a long answer share. The Rust one must not.
  const long = await fakeHost(`{"ok":true,"data":"x${'é'.repeat(200_000)}"}\n`);
  const whole = await run('rust', ['x'], { at: long.at });
  checked++;
  if (whole.stdout !== `x${'é'.repeat(200_000)}\n`) failed++, console.log('DIFFERENT: a long answer is garbled');
  long.close();

  const time = (client) => {
    const start = process.hrtime.bigint();
    for (let i = 0; i < 3; i++) spawnSync(clients[client][0], [...clients[client][1], 'groups', 'list'], { cwd, env });
    return Number(process.hrtime.bigint() - start) / 3e6;
  };
  console.log(`${checked} commands compared, ${failed} differ. One "groups list": TypeScript ${time('typescript').toFixed(0)} ms, Rust ${time('rust').toFixed(0)} ms (debug build).`);
} finally {
  host.removeAllListeners('exit');
  host.kill();
  fs.rmSync(cwd, { recursive: true, force: true });
}
process.exitCode = failed ? 1 : 0;
