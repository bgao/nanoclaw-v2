#!/usr/bin/env node
/**
 * Speed and resource use of the two NanoClaw versions: the TypeScript host and runner, and the Rust ones.
 *
 * Run it from the root of a checkout made for this, never from a live install: it starts and stops
 * hosts, and stops every agent container of this checkout. See README.md next to this file.
 *
 *   node rust/bench/bench.mjs <group id> [--mode stub|model] [--rounds 2] [--warm 20] [--cold 5] [--starts 5]
 *                             [--idle 30] [--only ts|rust] [--out results.json]
 *
 * A small server stands between the agent and the model and notes when each model call starts and ends,
 * so the time of the model can be told from the time of NanoClaw.
 *   stub   that server answers at once: what is left is NanoClaw and Claude Code
 *   model  it passes calls on to MODEL_URL, with temperature 0
 */
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

const { values: opt, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    mode: { type: 'string', default: 'stub' },
    rounds: { type: 'string', default: '2' },
    warm: { type: 'string', default: '20' },
    cold: { type: 'string', default: '5' },
    starts: { type: 'string', default: '5' },
    idle: { type: 'string', default: '30' },
    only: { type: 'string' },
    out: { type: 'string', default: 'bench-results.json' },
  },
});
const group = positionals[0];
if (!group) throw new Error('Which agent group? Give its id.');
if (!['stub', 'model'].includes(opt.mode)) throw new Error('--mode is stub or model');
const root = process.cwd();
const BRIDGE = process.env.BENCH_BRIDGE_IP || '172.17.0.1';
const PORT = Number(process.env.BENCH_PORT || 11999);
const MODEL_URL = new URL(process.env.MODEL_URL || 'http://172.17.0.1:8090');
// Where the model server says whether it is busy with somebody else's request. Empty: do not ask.
const SLOTS_URL = process.env.SLOTS_URL ?? 'http://127.0.0.1:8089/slots';
const REPLY_LIMIT = opt.mode === 'model' ? 10 * 60_000 : 60_000;
const { CONTAINER_INSTALL_LABEL } = await import(pathToFileURL(path.join(root, 'dist/config.js')).href);

const HOSTS = {
  ts: { command: [process.execPath, 'dist/index.js'], runner: 'typescript' },
  rust: { command: [path.join(root, 'rust/target/release/nanoclaw-host')], runner: 'rust' },
};
// The same conversation every time: a plain answer, two tool calls, and a look back.
const CONVERSATION = [
  'What is the capital of Australia? Answer in one short sentence.',
  'Use the Bash tool to write the word alpha to bench.txt in your workspace, then read the file with a second Bash call, and tell me in one short sentence what it says.',
  'What was my first question to you? Answer in one short sentence.',
];

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const now = () => performance.now();
const docker = (...args) => execFileSync('docker', args, { encoding: 'utf8' }).trim();
const containers = () => docker('ps', '-q', '--no-trunc', '--filter', `label=${CONTAINER_INSTALL_LABEL}`).split('\n').filter(Boolean);

// ── The server in between ──

let calls = [];
let open = 0;

const event = (type, data) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`;
function stubReply(body, res) {
  const target = [...JSON.stringify(body.messages ?? '').matchAll(/<message [^>]*?from=\\"([^"\\]+)\\"/g)].at(-1)?.[1];
  const text = target ? `<message to="${target}">ok</message>` : 'ok';
  const usage = { input_tokens: 10, output_tokens: 5, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 };
  const message = { id: `msg_${calls.length}_${Date.now()}`, type: 'message', role: 'assistant', model: body.model, stop_sequence: null, usage };
  if (!body.stream) {
    res.writeHead(200, { 'content-type': 'application/json' });
    return res.end(JSON.stringify({ ...message, content: [{ type: 'text', text }], stop_reason: 'end_turn' }));
  }
  res.writeHead(200, { 'content-type': 'text/event-stream' });
  res.end(
    event('message_start', { message: { ...message, content: [], stop_reason: null } }) +
      event('content_block_start', { index: 0, content_block: { type: 'text', text: '' } }) +
      event('content_block_delta', { index: 0, delta: { type: 'text_delta', text } }) +
      event('content_block_stop', { index: 0 }) +
      event('message_delta', { delta: { stop_reason: 'end_turn', stop_sequence: null }, usage }) +
      event('message_stop', {}),
  );
}

const server = http.createServer((req, res) => {
  const chunks = [];
  const call = { start: now() };
  req.on('data', (chunk) => chunks.push(chunk));
  req.on('end', () => {
    const raw = Buffer.concat(chunks).toString('utf8');
    const counts = req.method === 'POST' && new URL(req.url, 'http://x').pathname === '/v1/messages';
    let body = {};
    try { body = JSON.parse(raw); } catch { /* not a model call */ }
    if (counts) {
      calls.push(call);
      open++;
      call.bytes = raw.length;
    }
    let seen = '';
    res.on('close', () => {
      call.end = now();
      if (!counts) return;
      open--;
      const most = (key) => Math.max(0, ...[...seen.matchAll(new RegExp(`"${key}"\\s*:\\s*(\\d+)`, 'g'))].map((m) => Number(m[1])));
      Object.assign(call, { input: most('input_tokens'), cached: most('cache_read_input_tokens'), output: most('output_tokens') });
    });
    if (opt.mode === 'stub') {
      if (counts) return stubReply(body, res);
      res.writeHead(200, { 'content-type': 'application/json' });
      return res.end(req.method === 'HEAD' ? undefined : JSON.stringify({ input_tokens: 10 }));
    }
    const sent = counts ? JSON.stringify({ ...body, temperature: 0 }) : raw;
    const headers = { ...req.headers, host: MODEL_URL.host, 'content-length': Buffer.byteLength(sent) };
    delete headers['transfer-encoding'];
    const up = http.request({ host: MODEL_URL.hostname, port: MODEL_URL.port, method: req.method, path: req.url, headers }, (answer) => {
      call.status = answer.statusCode;
      res.writeHead(answer.statusCode, answer.headers);
      answer.on('data', (chunk) => ((call.first ??= now()), (seen += chunk.toString('utf8'))));
      answer.pipe(res);
    });
    up.on('error', (error) => (res.headersSent || res.writeHead(502), res.end(String(error))));
    res.on('close', () => up.destroy());
    up.end(sent);
  });
});

// ── The host ──

let host;
async function startHost(kind) {
  const { command, runner } = HOSTS[kind];
  const log = fs.openSync(path.join(root, `logs/bench-${kind}.log`), 'a');
  const began = now();
  const child = spawn(command[0], command.slice(1), {
    cwd: root,
    env: { ...process.env, NANOCLAW_AGENT_RUNNER: runner },
    stdio: ['ignore', 'pipe', log],
  });
  host = child;
  const ready = new Promise((resolve, reject) => {
    let text = '';
    child.stdout.on('data', (chunk) => {
      fs.writeSync(log, chunk);
      if (text === null) return;
      text += chunk;
      if (text.includes('NanoClaw running')) (resolve(now() - began), (text = null));
    });
    child.once('exit', (code) => reject(new Error(`the ${kind} host ended with ${code}; see logs/bench-${kind}.log`)));
  });
  return ready;
}

async function stopHost() {
  if (!host || host.exitCode !== null) return 0;
  const began = now();
  const ended = new Promise((resolve) => host.once('exit', resolve));
  host.kill('SIGTERM');
  const late = setTimeout(() => host.kill('SIGKILL'), 20_000);
  await ended;
  clearTimeout(late);
  const took = now() - began;
  host = undefined;
  return took;
}

function stopContainers() {
  const running = containers();
  if (running.length) docker('stop', '-t', '5', ...running);
}

// ── What it costs ──

const read = (file) => { try { return fs.readFileSync(file, 'utf8'); } catch { return ''; } };
const TICK = 1000 / Number(execFileSync('getconf', ['CLK_TCK'], { encoding: 'utf8' }));
function processUse(pid) {
  const fields = read(`/proc/${pid}/stat`).replace(/^.*\) /s, '').split(' ');
  const kb = (file, key) => Number(read(file).match(new RegExp(`^${key}:\\s+(\\d+)`, 'm'))?.[1] ?? NaN);
  return {
    command: read(`/proc/${pid}/cmdline`).split('\0').join(' ').trim().slice(0, 90),
    rssMb: kb(`/proc/${pid}/status`, 'VmRSS') / 1024,
    pssMb: kb(`/proc/${pid}/smaps_rollup`, 'Pss') / 1024,
    cpuMs: (Number(fields[11]) + Number(fields[12])) * TICK,
  };
}
const childrenOf = (pid) => read(`/proc/${pid}/task/${pid}/children`).split(' ').filter(Boolean).map(Number);
const tree = (pid) => [pid, ...childrenOf(pid).flatMap(tree)];
const hostUse = () => tree(host.pid).map(processUse).filter((use) => use.command);
const cpuOf = (uses) => uses.reduce((sum, use) => sum + (use.cpuMs || 0), 0);

function containerUse() {
  const [id] = containers();
  if (!id) return null;
  const pid = docker('inspect', '-f', '{{.State.Pid}}', id);
  const folder = `/sys/fs/cgroup${read(`/proc/${pid}/cgroup`).trim().split('::').at(-1)}`;
  const number = (file, key) => Number(read(path.join(folder, file)).match(new RegExp(`^${key} (\\d+)`, 'm'))?.[1] ?? NaN);
  const pids = read(path.join(folder, 'cgroup.procs')).split('\n').filter(Boolean);
  return { anonMb: number('memory.stat', 'anon') / 2 ** 20, cpuMs: number('cpu.stat', 'usage_usec') / 1000, processes: pids.map(processUse) };
}
// The runner and its tool server. Everything else in the container is Claude Code and its shells.
const isRunner = (use) => /^(\/app\/bin\/agent-runner|bun (run )?\/app\/src\/|\/\S*bun (run )?\/app\/src\/)/.test(use.command);

// ── Messages ──

let socket;
let arrived = [];
async function connect() {
  arrived = [];
  socket = net.connect(path.join(root, 'data/cli.sock'));
  await new Promise((resolve, reject) => socket.once('connect', resolve).once('error', reject));
  let rest = '';
  socket.on('data', (chunk) => {
    rest += chunk.toString('utf8');
    for (let end; (end = rest.indexOf('\n')) >= 0; rest = rest.slice(end + 1)) arrived.push({ at: now(), ...JSON.parse(rest.slice(0, end)) });
  });
}

/** The parts of a turn during which at least one model call was open. */
function covered(list) {
  let sum = 0;
  let until = -Infinity;
  for (const { start, end } of [...list].sort((a, b) => a.start - b.start)) {
    sum += Math.max(0, end - Math.max(start, until));
    until = Math.max(until, end);
  }
  return sum;
}

async function modelIsFree() {
  if (opt.mode === 'stub' || !SLOTS_URL) return;
  for (let waited = false; ; waited = true) {
    const slots = await fetch(SLOTS_URL).then((r) => r.json()).catch(() => []);
    if (!Array.isArray(slots) || !slots.some((slot) => slot.is_processing)) return;
    if (!waited) console.log('  the model is busy with another request; waiting');
    await sleep(2000);
  }
}

async function say(text) {
  await modelIsFree();
  calls = [];
  arrived = [];
  const began = now();
  socket.write(JSON.stringify({ text }) + '\n');
  while (!arrived.length) {
    if (now() - began > REPLY_LIMIT) throw new Error(`no reply to: ${text}`);
    if (host.exitCode !== null) throw new Error('the host is gone');
    await sleep(2);
  }
  const reply = arrived[0];
  // Quiet: no model call for two seconds. A late one belongs to this turn, not to the next.
  for (let quiet = now(); now() - quiet < 2000; await sleep(50)) if (open) quiet = now();
  const mine = calls.filter((call) => call.start < reply.at).map((call) => ({ ...call, end: Math.min(call.end, reply.at) }));
  if (!mine.length) throw new Error(`a reply without a model call: ${reply.text}`);
  const total = reply.at - began;
  const model = covered(mine);
  return {
    total,
    model,
    own: total - model,
    before: Math.min(...mine.map((call) => call.start)) - began,
    after: reply.at - Math.max(...mine.map((call) => call.end)),
    calls: mine.length,
    callsAfterReply: calls.length - mine.length,
    replies: arrived.length,
    failed: reply.failureNotice || mine.some((call) => call.status >= 400) || undefined,
    input: mine.reduce((sum, call) => sum + (call.input ?? 0), 0),
    cached: mine.reduce((sum, call) => sum + (call.cached ?? 0), 0),
    output: mine.reduce((sum, call) => sum + (call.output ?? 0), 0),
    reply: arrived.map((line) => line.text).join(' | ').slice(0, 300),
  };
}

// The polls run once a second: do not always send at the same point of that second.
let seed = 7;
const jitter = () => sleep(((seed = (seed * 16807) % 2147483647) / 2147483647) * 1000);

/** A new conversation. `/clear` is answered by the runner itself, without the model. */
async function forget() {
  arrived = [];
  socket.write(JSON.stringify({ text: '/clear' }) + '\n');
  for (const began = now(); !arrived.length && now() - began < 15_000; ) await sleep(20);
  await sleep(1000);
}

async function coldStart() {
  stopContainers();
  for (const began = now(); containers().length && now() - began < 15_000; ) await sleep(100);
  await sleep(2000); // the host has to see that it is gone
  await jitter();
}

// ── The run ──

async function round(kind, number) {
  const result = { kind, round: number, starts: [], stops: [], cold: [], warm: [], talks: [] };
  console.log(`round ${number}, ${kind}`);
  stopContainers();
  for (let i = 0; i < Number(opt.starts); i++) {
    result.starts.push(await startHost(kind));
    await sleep(1000);
    result.stops.push(await stopHost());
  }
  await startHost(kind);
  await sleep(3000);
  result.hostFresh = hostUse();
  await connect();
  await say(CONVERSATION[0]); // fills the caches, not counted
  if (opt.mode === 'stub') {
    for (let i = 0; i < Number(opt.cold); i++) (await coldStart(), result.cold.push(await say('hello')));
    const cpu = { host: cpuOf(hostUse()), container: containerUse() };
    for (let i = 0; i < Number(opt.warm); i++) (await jitter(), result.warm.push(await say(`hello ${i}`)));
    const after = containerUse();
    result.warmCpu = {
      host: cpuOf(hostUse()) - cpu.host,
      runner: cpuOf(after.processes.filter(isRunner)) - cpuOf(cpu.container.processes.filter(isRunner)),
      container: after.cpuMs - cpu.container.cpuMs,
    };
  } else {
    await forget();
    await coldStart();
    const talk = [];
    for (const text of CONVERSATION) {
      talk.push(await say(text));
      const { total, model, calls: n, reply } = talk.at(-1);
      console.log(`  ${(total / 1000).toFixed(1)} s, model ${(model / 1000).toFixed(1)} s, ${n} calls: ${reply}`);
    }
    result.talks.push(talk);
  }
  if (Number(opt.idle)) {
    await sleep(3000);
    const [hostBefore, containerBefore, began] = [hostUse(), containerUse(), now()];
    await sleep(Number(opt.idle) * 1000);
    const [hostAfter, containerAfter, seconds] = [hostUse(), containerUse(), (now() - began) / 1000];
    result.idle = {
      hostCpuMsPerS: (cpuOf(hostAfter) - cpuOf(hostBefore)) / seconds,
      runnerCpuMsPerS: (cpuOf(containerAfter.processes.filter(isRunner)) - cpuOf(containerBefore.processes.filter(isRunner))) / seconds,
      host: hostAfter,
      container: containerAfter,
    };
  }
  socket.destroy();
  await stopHost();
  stopContainers();
  return result;
}

const median = (list) => {
  const sorted = [...list].sort((a, b) => a - b);
  return sorted.length ? (sorted[(sorted.length - 1) >> 1] + sorted[sorted.length >> 1]) / 2 : NaN;
};
const range = (list) => (list.length ? `${median(list).toFixed(1)} (${Math.min(...list).toFixed(1)} to ${Math.max(...list).toFixed(1)}, n=${list.length})` : '-');

function summary(results) {
  const row = (name, pick) => {
    const cells = Object.keys(HOSTS).map((kind) => range(results.filter((r) => r.kind === kind).flatMap(pick).filter(Number.isFinite)));
    console.log(`| ${name} | ${cells.join(' | ')} |`);
  };
  const mb = (uses, key = 'pssMb') => uses.reduce((sum, use) => sum + use[key], 0);
  console.log('\nMedian (lowest to highest)\n\n| | TypeScript | Rust |\n|---|---|---|');
  row('host start, ms', (r) => r.starts);
  row('host stop, ms', (r) => r.stops);
  row('host memory after start, MB (PSS)', (r) => [mb(r.hostFresh)]);
  if (opt.idle !== '0') {
    row('host memory after the messages, MB (PSS)', (r) => [mb(r.idle.host)]);
    row('host memory after the messages, MB (RSS)', (r) => [mb(r.idle.host, 'rssMb')]);
    row('runner memory, MB (RSS)', (r) => [mb(r.idle.container.processes.filter(isRunner), 'rssMb')]);
    row('whole container memory, MB', (r) => [r.idle.container.anonMb]);
    row('host CPU while idle, ms per s', (r) => [r.idle.hostCpuMsPerS]);
    row('runner CPU while idle, ms per s', (r) => [r.idle.runnerCpuMsPerS]);
  }
  for (const [name, key] of [['cold', 'cold'], ['warm', 'warm']]) {
    if (!results.some((r) => r[key].length)) continue;
    for (const part of ['total', 'before', 'after']) row(`${name} message, ${part}, ms`, (r) => r[key].map((turn) => turn[part]));
  }
  if (results.some((r) => r.warmCpu)) {
    for (const part of ['host', 'runner', 'container']) row(`CPU per warm message, ${part}, ms`, (r) => [r.warmCpu[part] / r.warm.length]);
  }
  for (const [i, text] of CONVERSATION.entries()) {
    if (!results.some((r) => r.talks.length)) break;
    for (const part of ['total', 'model', 'own', 'calls', 'output']) row(`"${text.slice(0, 24)}…", ${part}`, (r) => r.talks.map((talk) => talk[i][part]));
  }
}

fs.mkdirSync(path.join(root, 'logs'), { recursive: true });
await new Promise((resolve, reject) => server.once('error', reject).listen(PORT, BRIDGE, resolve));
const results = [];
let failure;
try {
  for (let i = 0; i < Number(opt.rounds); i++) {
    // Every second round the other way round, so that neither always comes first.
    const order = Object.keys(HOSTS).filter((kind) => !opt.only || kind === opt.only);
    for (const kind of i % 2 ? order.reverse() : order) {
      results.push(await round(kind, i + 1));
      fs.writeFileSync(opt.out, JSON.stringify({ mode: opt.mode, results }, null, 1));
    }
  }
} catch (error) {
  failure = error;
} finally {
  socket?.destroy();
  await stopHost();
  stopContainers();
  server.closeAllConnections();
  server.close();
}
if (results.length) summary(results);
if (failure) throw failure;
