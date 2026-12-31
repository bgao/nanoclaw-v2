/**
 * Runs the TypeScript agent runner and the Rust one through the same conversations, each with
 * a stand-in for Claude Code and a mailbox of its own, and compares everything that can be
 * seen from outside: what the agent is told, what is sent, and what is left in the mailbox.
 *
 *   node rust/parity/runner.mjs [part of a scenario's name]
 */
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { create, insert, rows } from './mailbox.mjs';
import { commands, scenarios } from './runner-scenarios.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.resolve(here, '../..');
const scratch = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'runner-parity-')));
const only = process.argv[2] ?? '';
const binary = path.join(repo, 'rust/target/debug/agent-runner');
const source = path.join(scratch, 'source');

/** The original with its fixed paths under a folder of our choice. */
function copyOriginal() {
  const from = path.join(process.env.RUSTPORT_ORIGINAL ?? repo, 'container/agent-runner');
  fs.cpSync(path.join(from, 'src'), path.join(source, 'src'), { recursive: true, filter: (file) => !file.endsWith('.test.ts') });
  for (const name of ['node_modules', 'package.json', 'tsconfig.json']) fs.symlinkSync(path.join(from, name), path.join(source, name));
  for (const file of fs.readdirSync(path.join(source, 'src'), { recursive: true })) {
    if (!file.endsWith('.ts')) continue;
    const at = path.join(source, 'src', file);
    const text = fs.readFileSync(at, 'utf8');
    const moved = text.replace(/^(?!\s*(?:\*|\/\/|description)).*$/gm, (line) =>
      line.replace(/'(\/workspace|\/app\/\.nanoclaw|\/pnpm\/claude)([^' ]*)'/g, (_, lead, rest) => `(process.env.PARITY_ROOT + '${lead}${rest}')`));
    if (moved !== text) fs.writeFileSync(at, moved);
  }
}

const implementations = {
  typescript: { runner: ['bun', ['run', path.join(source, 'src/index.ts')]], ncl: ['bun', ['run', path.join(source, 'src/cli/ncl.ts')]],
    'memory-hook': ['bun', [path.join(source, 'src/memory/hook.ts')]] },
  rust: { runner: [binary, []], ncl: [binary, ['ncl']], 'memory-hook': [binary, ['memory-hook']] },
};

// Both roots have names of one length: text that is cut to a limit can hold a path.
function prepare(name, scenario, schema) {
  const root = path.join(scratch, name);
  create(path.join(root, 'workspace'), schema, scenario);
  const files = {
    'steps.json': JSON.stringify(scenario.launches ?? []),
    'programs.json': JSON.stringify(scenario.programs ?? {}),
    'app/.nanoclaw-session.json': '{"agentGroupId":"ag-1","sessionId":"se-1","mailbox":{}}',
    'workspace/agent/container.json': JSON.stringify({ provider: 'claude', ...scenario.config }),
    ...scenario.files,
  };
  for (const [file, content] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.writeFileSync(path.join(root, file), content);
  }
  for (const [file, target] of Object.entries(scenario.links ?? {})) {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true });
    fs.symlinkSync(target, path.join(root, file));
  }
  for (const dir of ['home', 'pnpm', 'bin']) fs.mkdirSync(path.join(root, dir), { recursive: true });
  fs.symlinkSync(path.join(here, 'fake-claude.mjs'), path.join(root, 'pnpm/claude'));
  for (const program of ['curl', 'ncl', 'certutil']) fs.symlinkSync(path.join(here, 'fake-program.mjs'), path.join(root, 'bin', program));
  const env = {
    PATH: `${path.join(root, 'bin')}:${process.env.PATH}`,
    TZ: 'America/New_York',
    HOME: path.join(root, 'home'),
    PARITY_ROOT: root,
    NANOCLAW_WORKSPACE: path.join(root, 'workspace'),
    NANOCLAW_HEARTBEAT_PATH: path.join(root, 'workspace/.heartbeat'),
    NANOCLAW_SESSION_CONTEXT: path.join(root, 'app/.nanoclaw-session.json'),
    NODE_EXTRA_CA_CERTS: path.join(root, 'app/ca.pem'),
    NANOCLAW_CLAUDE_PATH: path.join(root, 'pnpm/claude'),
  };
  return { root, env };
}

const lines = (file) => (fs.existsSync(file) ? fs.readFileSync(file, 'utf8').trim().split('\n').filter(Boolean) : []);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function converse(implementation, name, scenario, schema) {
  const { root, env } = prepare(`${implementation.padEnd(10, '-')}-${name.replace(/\W+/g, '-')}`, scenario, schema);
  const [command, args] = implementations[implementation].runner;
  const log = fs.openSync(path.join(root, 'stderr.log'), 'w');
  const child = spawn(command, args, { env, cwd: root, stdio: ['ignore', log, log] });
  let exited;
  const exit = new Promise((resolve) => child.on('exit', (code) => resolve((exited = code ?? 'signal'))));
  const deadline = Date.now() + 40_000;
  const played = path.join(root, 'claude.jsonl');
  const isDone = () => lines(played).some((line) => line === '{"done":true}') || (scenario.launches.length === 0 && rows(path.join(root, 'workspace/outbound.db'), 'SELECT 1 FROM messages_out').length > 0);
  while (!isDone() && exited === undefined && Date.now() < deadline) {
    await sleep(50);
  }
  // For what the runner does after the last step.
  await sleep(1200);
  if (exited !== undefined) throw new Error(`"${name}": the runner ended by itself with ${exited} in ${implementation}:\n${fs.readFileSync(path.join(root, 'stderr.log'), 'utf8').slice(-3000)}`);
  child.kill('SIGTERM');
  await exit;
  if (!isDone()) throw new Error(`"${name}" did not finish in ${implementation}:\n${fs.readFileSync(path.join(root, 'stderr.log'), 'utf8').slice(-3000)}`);
  const outbound = path.join(root, 'workspace/outbound.db');
  const listed = (dir) =>
    fs.existsSync(path.join(root, dir))
      ? fs.readdirSync(path.join(root, dir), { recursive: true }).filter((f) => fs.statSync(path.join(root, dir, f)).isFile()).sort()
          .map((f) => [f, fs.readFileSync(path.join(root, dir, f), 'utf8')])
      : [];
  return tidy(root, {
    claude: lines(played).map((line) => JSON.parse(line)),
    sent: rows(outbound, 'SELECT id, seq, in_reply_to, kind, platform_id, channel_type, thread_id, content FROM messages_out ORDER BY seq'),
    acknowledged: rows(outbound, 'SELECT message_id, status FROM processing_ack ORDER BY message_id'),
    state: rows(outbound, 'SELECT key, value FROM session_state ORDER BY key'),
    log: lines(path.join(root, 'stderr.log')).filter((line) => /^\[(poll-loop|claude-provider)\]/.test(line)).map((line) => line.replace('Query error: Error: ', 'Query error: ')),
    outbox: listed('workspace/outbox'),
    conversations: listed('workspace/agent/conversations'),
    memory: listed('workspace/agent/memory').map(([file, content]) => [file, content.length]),
    upkeep: listed('workspace/agent/.upkeep'),
    programs: lines(path.join(root, 'programs.jsonl')).map((line) => JSON.parse(line)),
    settings: listed('home/.claude').filter(([file]) => !file.endsWith('.jsonl')),
    heartbeat: fs.existsSync(path.join(root, 'workspace/.heartbeat')),
  });
}

/** Take out what may differ: ids, times, folders, and how each starts its own helpers. */
function tidy(root, seen) {
  const ids = new Map();
  const name = (id) => (ids.has(id) || ids.set(id, `<id ${ids.size + 1}>`), ids.get(id));
  for (const { launch, request } of seen.claude ?? []) {
    if (request?.mcpServers?.nanoclaw) request.mcpServers.nanoclaw = '<ours>';
    // Newer than what the SDK's version check wants; the CLI ignores what it does not know.
    if (launch) launch.args = launch.args.map((arg) => arg.replace('"env":{},', ''));
  }
  const text = JSON.stringify(seen, null, 1)
    .replaceAll(root, '<root>')
    .replace(/\.rotated-\d+/g, '.rotated-<now>')
    .replace(/\d{4}-\d\d-\d\d-conversation-\d{4}/g, '<now>-conversation')
    .replace(/Archived: [^\\]*/g, 'Archived: <now>')
    .replace(/bun \/app\/src\/memory\/hook\.ts|[^"\\]*agent-runner memory-hook/g, '<memory hook>')
    .replace(/(?:msg|cli)-\d+-[a-z0-9]{1,6}/g, name)
    .replace(/[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}/g, name)
    .replace(/"--process-after",\s*"[^"]*"/g, '"--process-after", "<now>"')
    .replace(/"[^"]*gateway-ca-[^"]*\.pem"/g, '"<certificate>"')
    .replace(/current_time=\\+"[^"]*"/g, 'current_time=<now>')
    .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/g, (time) => (time < '2026-06' || time.startsWith('2026-07-05') ? time : '<time>'));
  return JSON.parse(text);
}

async function runCommand(implementation, index, { program = 'ncl', args, input, frame, ...scenario }, schema) {
  const { root, env } = prepare(`${implementation.padEnd(10, '-')}-command-${index}`, { state: { current_reply_route: '{"inReplyTo":"in-9"}' }, ...scenario }, schema);
  const [command, lead] = implementations[implementation][program];
  const child = spawn(command, [...lead, ...args], { env, cwd: root });
  let stdout = '';
  let stderr = '';
  child.stdout.setEncoding('utf8').on('data', (d) => (stdout += d));
  child.stderr.setEncoding('utf8').on('data', (d) => (stderr += d));
  // It may not read its input at all.
  child.stdin.on('error', () => {}).end(input ?? '');
  let isOver = false;
  let isLate = false;
  const exit = new Promise((resolve) => child.on('close', (code) => resolve((isOver = true) && code)));
  const limit = setTimeout(() => (isLate = child.kill('SIGKILL')), 40_000);
  const outbound = path.join(root, 'workspace/outbound.db');
  for (let sent = []; frame && !sent.length && !isOver; await sleep(50)) {
    sent = rows(outbound, 'SELECT id FROM messages_out');
    if (sent.length) insert(path.join(root, 'workspace/inbound.db'), [{ id: 'answer', kind: 'system', content: { type: 'cli_response', requestId: sent[0].id, frame: { id: sent[0].id, ...frame } } }]);
  }
  const code = await exit;
  clearTimeout(limit);
  if (isLate) throw new Error(`${program} ${args.join(' ')} did not end in ${implementation}:\n${stdout}${stderr}`);
  const sent = rows(outbound, 'SELECT id, kind, content FROM messages_out');
  return tidy(root, { code, stdout, stderr, sent, acknowledged: rows(outbound, 'SELECT message_id, status FROM processing_ack') });
}

/** The first places where two values differ. */
function* differences(a, b, at = '') {
  if (JSON.stringify(a) === JSON.stringify(b)) return;
  if (a && b && typeof a === 'object' && typeof b === 'object') {
    if (Array.isArray(a) !== Array.isArray(b)) return void (yield `${at}: a list on one side only`);
    for (const key of new Set([...Object.keys(a), ...Object.keys(b)])) yield* differences(a[key], b[key], `${at}/${key}`);
    if (JSON.stringify(Object.keys(a)) !== JSON.stringify(Object.keys(b)) && !Array.isArray(a)) yield `${at}: keys in another order or missing`;
  } else {
    const from = [...String(a)].findIndex((c, i) => c !== String(b)[i]);
    const part = (value) => (typeof value === 'string' ? JSON.stringify(value.slice(Math.max(0, from - 40), from + 160)) : JSON.stringify(value));
    yield `${at}\n      typescript ${part(a)}\n      rust       ${part(b)}`;
  }
}

/** Run at most `limit` at a time. */
async function pool(limit, jobs) {
  const queue = [...jobs];
  await Promise.all(Array.from({ length: limit }, async () => {
    for (let job; (job = queue.shift()); ) await job();
  }));
}

let failed = 0;
let checked = 0;
const judge = (name, ts, rust, expected = []) => {
  checked++;
  const found = [...differences(ts, rust)].filter((difference) => !expected.some((known) => difference.includes(known)));
  if (!found.length) return;
  failed++;
  console.log(`DIFFERENT: ${name}`);
  for (const difference of found.slice(0, 12)) console.log(`    ${difference}`);
};

try {
  copyOriginal();
  const schema = JSON.parse(spawnSync('node', ['--import', path.join(repo, 'node_modules/tsx/dist/loader.mjs'), '-e',
    `import(${JSON.stringify(path.join(repo, 'src/mailbox/sqlite/schema.ts'))}).then((m) => console.log(JSON.stringify(m)))`], { encoding: 'utf8' }).stdout);
  const jobs = Object.entries(scenarios).filter(([name]) => name.includes(only)).map(([name, scenario]) => async () => {
    const [ts, rust] = await Promise.all(['typescript', 'rust'].map((implementation) => converse(implementation, name, scenario, schema)));
    if (!ts.claude.length && scenario.launches.length) throw new Error(`"${name}" never started: ${fs.readFileSync(path.join(scratch, `typescript-${name.replace(/\W+/g, '-')}`, 'stderr.log'), 'utf8')}`);
    judge(name, ts, rust, scenario.expected);
  });
  if (!only || only === 'commands') {
    jobs.push(...commands.map((command, index) => async () => {
      const [ts, rust] = await Promise.all(['typescript', 'rust'].map((implementation) => runCommand(implementation, index, command, schema)));
      judge(`${command.program ?? 'ncl'} ${command.args.join(' ')} (${JSON.stringify(command.frame ?? command.input)})`, ts, rust);
    }));
  }
  await pool(2 * os.availableParallelism(), jobs);
  console.log(`${checked} conversations and commands compared, ${failed} differ.`);
} finally {
  if (process.env.KEEP) console.log(scratch);
  else fs.rmSync(scratch, { recursive: true, force: true });
}
process.exitCode = failed || !checked ? 1 : 0;
