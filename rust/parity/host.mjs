/**
 * Runs the TypeScript host and the Rust one through the same days: each gets an installation of
 * its own, a chat platform, a credential gateway and a Docker that are stand-ins, and a script
 * of what people and agents do. Then compares all that can be seen from outside: answers of
 * `ncl`, what reached the chats and the agents, calls to Docker and the gateway, the databases
 * and the files.
 *
 *   node rust/parity/host.mjs [part of a scenario's name]
 */
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath } from 'node:url';
import { scenarios } from './host-scenarios.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.resolve(here, '../..');
const scratch = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'host-parity-')));
const only = process.argv[2] ?? '';
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const read = (file) => (fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : '');
const lines = (file) => read(file).split('\n').filter(Boolean).map((line) => JSON.parse(line));

/** The host's source as plain JavaScript, with our platform in its list of channels. */
async function build(from, to) {
  const require = createRequire(createRequire(path.join(repo, 'package.json')).resolve('tsx'));
  const { transform } = require('esbuild');
  fs.mkdirSync(to, { recursive: true });
  fs.symlinkSync(path.join(repo, 'node_modules'), path.join(path.dirname(to), 'node_modules'));
  fs.writeFileSync(path.join(path.dirname(to), 'package.json'), '{"type":"module"}');
  const files = fs.readdirSync(from, { recursive: true }).filter((file) => fs.statSync(path.join(from, file)).isFile());
  await Promise.all(files.map(async (file) => {
    const target = path.join(to, file.replace(/\.ts$/, '.js'));
    fs.mkdirSync(path.dirname(target), { recursive: true });
    if (/\.test\.ts$|\.d\.ts$/.test(file)) return;
    if (!file.endsWith('.ts')) return fs.copyFileSync(path.join(from, file), target);
    const { code } = await transform(fs.readFileSync(path.join(from, file), 'utf8'), { loader: 'ts', format: 'esm', target: 'node22' });
    fs.writeFileSync(target, code);
  }));
  fs.copyFileSync(path.join(here, 'fake-channel.mjs'), path.join(to, 'channels/fake.js'));
  fs.writeFileSync(path.join(to, 'channels/index.js'), "import './cli.js';\nimport './fake.js';\n");
}

/** The credential gateway. */
async function gateway(world) {
  const agents = [];
  const held = [];
  const decided = [];
  const server = http.createServer(async (request, response) => {
    let body = '';
    for await (const chunk of request) body += chunk;
    const answer = (value, code = 200) => (response.writeHead(code, { 'content-type': 'application/json' }), response.end(JSON.stringify(value)));
    const { pathname } = new URL(request.url, 'http://x');
    const input = body ? JSON.parse(body) : undefined;
    const isPoll = pathname === '/v1/approvals/pending';
    if (!isPoll) world.requests.push([request.method, request.url, input, request.headers.authorization]);
    if (world.broken && pathname.includes(world.broken)) return answer({ error: 'out of order' }, 500);
    if (isPoll) {
      for (let i = 0; i < 40 && !held.some((h) => !request.url.includes(h.id)) && !response.destroyed; i++) await sleep(50);
      return answer({ requests: held.filter((h) => !request.url.includes(h.id)) });
    }
    if (pathname === '/v1/agents' && request.method === 'POST') {
      if (agents.some((agent) => agent.identifier === input.identifier)) return answer({ error: 'exists' }, 409);
      agents.push({ id: `gw-${agents.length + 1}`, ...input });
      return answer(agents.at(-1), 201);
    }
    if (pathname === '/v1/agents') return answer(agents);
    if (pathname.endsWith('/grants')) return answer({ secrets: [] });
    if (pathname === '/v1/secrets') return answer([{ id: 'sec-1', name: 'Anthropic', type: 'anthropic' }]);
    if (pathname === '/v1/gateway-url') return answer({ url: world.gatewayUrl });
    if (pathname === '/v1/container-config') {
      return answer({ env: { HTTPS_PROXY: 'http://proxy.test:10255', NODE_EXTRA_CA_CERTS: '/tmp/ca.pem' }, caCertificate: 'CERT\n', caCertificateContainerPath: '/tmp/ca.pem' });
    }
    if (pathname.endsWith('/decision')) {
      const id = pathname.split('/').at(-2);
      held.splice(held.findIndex((h) => h.id === id), 1);
      decided.push([id, input]);
      return answer({ ok: true });
    }
    return answer({});
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  world.gatewayUrl = `http://127.0.0.1:${server.address().port}`;
  world.hold = (request) => held.push(request);
  world.closeGateway = () => (server.close(), server.closeAllConnections());
}

class World {
  constructor(kind, name, scenario, builds) {
    Object.assign(this, { kind, scenario, builds, log: [], requests: [], hidden: [] });
    this.home = path.join(scratch, name.replace(/\W+/g, '-'), kind);
    this.root = path.join(this.home, 'app');
    this.docker = path.join(this.home, 'docker');
  }
  at(...names) {
    return path.join(this.root, ...names);
  }

  async prepare() {
    await gateway(this);
    for (const folder of ['docker/containers', 'bin', 'home']) fs.mkdirSync(path.join(this.home, folder), { recursive: true });
    for (const folder of ['data/fake', 'groups', 'src/channels', 'container/agent-runner', 'rust/host']) fs.mkdirSync(this.at(folder), { recursive: true });
    const linked = ['container/skills', 'container/CLAUDE.md', 'container/agent-runner/src', 'rust/host/sidecar.mjs', 'package.json'];
    for (const name of linked) fs.symlinkSync(path.join(repo, name), this.at(name));
    fs.symlinkSync(this.builds.repo, this.at('dist'));
    fs.writeFileSync(this.at('src/channels/index.ts'), "import './cli.js';\nimport './fake.js';\n");
    const { version } = JSON.parse(read(path.join(repo, 'package.json')));
    fs.writeFileSync(this.at('data/upgrade-state.json'), JSON.stringify({ version, commit: 'unknown', tree: 'unknown', updatedAt: '2026-01-01T00:00:00.000Z', via: 'parity' }));
    fs.writeFileSync(this.at('.env'), `NANOCLAW_GATEWAY_PROVIDER=onecli\nONECLI_URL=${this.gatewayUrl}\nONECLI_API_KEY=key-1\n${this.scenario.env ?? ''}`);
    fs.writeFileSync(path.join(this.docker, 'images'), JSON.stringify({ 'nanoclaw-agent-v2-parity:latest': { id: 'sha256:base' } }));
    for (const [file, text] of Object.entries(this.scenario.files ?? {})) {
      fs.mkdirSync(path.dirname(this.at(file)), { recursive: true });
      fs.writeFileSync(this.at(file), text);
    }
    fs.symlinkSync(path.join(here, 'fake-docker.mjs'), path.join(this.home, 'bin/docker'));
  }

  /** Start the host, and wait until it serves. `kind` is for a day on which one host takes over from the other. */
  async start(kind = this.kind) {
    const [program, args] = kind === 'ts' ? [process.execPath, ['--no-warnings', path.join(this.builds.original, 'index.js')]] : [path.join(repo, 'rust/target/debug/nanoclaw-host'), []];
    const env = {
      PATH: `${path.join(this.home, 'bin')}:${process.env.PATH}`, HOME: path.join(this.home, 'home'), TZ: 'Europe/Berlin', NANOCLAW_INSTALL_ID: 'parity',
      PARITY_DOCKER: this.docker, LOG_LEVEL: 'debug',
    };
    const finished = this.unmarked();
    const log = fs.openSync(path.join(this.home, 'host.log'), 'a');
    this.host = spawn(program, args, { cwd: this.root, env, stdio: ['ignore', log, log] });
    this.exit = new Promise((resolve) => this.host.on('exit', (code, signal) => resolve(code ?? signal)));
    let code;
    void this.exit.then((ended) => (code = ended));
    for (let i = 0; i < 300; i++) {
      if (code !== undefined) throw new Error(`the ${this.kind} host ended with ${code}:\n${read(path.join(this.home, 'host.log')).slice(-3000)}`);
      if (read(path.join(this.home, 'host.log')).split('NanoClaw running').length > (this.starts ?? 0) + 1) break;
      await sleep(50);
    }
    this.starts = (this.starts ?? 0) + 1;
    await this.settle();
    // Its first look at the sessions has to mark them.
    const left = this.unmarked().filter((id) => finished.includes(id));
    if (process.env.KEEP) console.log(`${this.kind}: ${finished.length} finished before the start, ${left.length} not marked`);
    this.note('finished before the start and not marked', left.length);
  }
  async stop(signal = 'SIGTERM') {
    this.host.kill(signal);
    const impatience = setTimeout(() => this.host.kill('SIGKILL'), 10_000);
    this.note('exit', await this.exit);
    clearTimeout(impatience);
  }

  note(what, value) {
    this.log.push([what, value]);
  }
  /** Call a random value by a name, so that both sides have the same one. */
  name(name, value) {
    this.hidden.push([value, `<${name}>`]);
    return value;
  }

  /** Messages that containers have finished and the host has not marked so yet. `tidy` hides them. */
  unmarked() {
    return this.sessions().filter((file) => file.endsWith('inbound.db')).flatMap((file) => {
      const ids = (name, sql) => {
        if (!fs.existsSync(name)) return [];
        const db = new DatabaseSync(name, { readOnly: true });
        db.exec('PRAGMA busy_timeout = 5000');
        const found = db.prepare(sql).all().map(({ id }) => id);
        db.close();
        return found;
      };
      const done = ids(file.replace('inbound', 'outbound'), "SELECT message_id AS id FROM processing_ack WHERE status = 'completed'");
      return ids(file, "SELECT id FROM messages_in WHERE status = 'pending'").filter((id) => done.includes(id));
    });
  }

  /** Wait until nothing moves any more. */
  async settle(quiet = 1300) {
    const mark = () => {
      const seen = [this.requests.length];
      const add = (file) => fs.existsSync(file) && seen.push(fs.statSync(file).mtimeMs, fs.statSync(file).size);
      for (const file of ['calls.jsonl', 'heard.jsonl']) add(path.join(this.docker, file));
      add(this.at('data/fake/calls.jsonl'));
      for (const file of this.sessions()) add(file);
      return seen.join();
    };
    let before = mark();
    let since = Date.now();
    for (const end = Date.now() + 30_000; Date.now() < end && Date.now() - since < quiet; await sleep(60)) {
      const after = mark();
      if (after !== before) [before, since] = [after, Date.now()];
    }
  }
  sessions(order) {
    const folder = this.at('data/v2-sessions');
    if (!fs.existsSync(folder)) return [];
    const found = fs.readdirSync(folder).sort().flatMap((group) => fs.readdirSync(path.join(folder, group)).filter((name) => name.startsWith('sess-')).map((name) => [group, name]));
    if (order) found.sort(([, a], [, b]) => order.indexOf(a) - order.indexOf(b));
    return found.flatMap(([group, name]) => ['inbound.db', 'outbound.db'].map((file) => path.join(folder, group, name, file))).filter((file) => fs.existsSync(file));
  }

  async talk(socket, text) {
    const client = net.connect(this.at(socket));
    let answer = '';
    client.setEncoding('utf8').on('data', (chunk) => (answer += chunk));
    client.write(text + '\n');
    await new Promise((resolve, reject) => client.on('close', resolve).on('error', reject));
    return answer;
  }
  async ncl(command, args = {}) {
    const answer = JSON.parse(await this.talk('data/ncl.sock', JSON.stringify({ id: '1', command, args })));
    // Ordered by random ids.
    if (command === 'destinations-list' && Array.isArray(answer.data)) answer.data.sort((a, b) => (a.created_at + a.local_name < b.created_at + b.local_name ? -1 : 1));
    this.note(`ncl ${command} ${JSON.stringify(args)}`, answer);
    return answer.data;
  }
  async raw(text) {
    this.note(`ncl raw ${text}`, await this.talk('data/ncl.sock', text));
  }
  /** Something the platform tells the host. */
  async platform(key, method, ...args) {
    const answer = JSON.parse((await this.talk('data/fake/channel.sock', JSON.stringify([key, method, ...args]))) || 'null');
    if (method === 'onAction') this.note(`answer to ${key} ${JSON.stringify(args.slice(1))}`, answer);
  }
  /** Someone writes in a chat. */
  async message(key, chat, text, { thread = null, user = 'ann', mention, group, id, wait = true, ...more } = {}) {
    this.sent = (this.sent ?? 0) + 1;
    const content = { text, sender: user, senderId: user, ...more };
    await this.platform(key, 'onInbound', chat, thread, {
      id: id ?? `in-${this.sent}`, kind: 'chat', content, timestamp: `2026-05-06T07:08:${String(this.sent).padStart(2, '0')}.000Z`, isMention: mention, isGroup: group,
    });
    if (wait) await this.settle();
  }
  /** Chat in the terminal, and return what comes back. */
  async terminal(line) {
    const client = net.connect(this.at('data/cli.sock'));
    let answer = '';
    client.setEncoding('utf8').on('data', (chunk) => (answer += chunk));
    client.write((typeof line === 'string' ? line : JSON.stringify(line)) + '\n');
    await this.settle();
    client.destroy();
    this.note(`terminal ${JSON.stringify(line)}`, answer);
  }
  /** What the chats got so far. */
  calls() {
    return lines(this.at('data/fake/calls.jsonl'));
  }
  query(sql, ...args) {
    const db = new DatabaseSync(this.at('data/v2.db'));
    db.exec('PRAGMA busy_timeout = 5000');
    const rows = /^\s*select/i.test(sql) ? db.prepare(sql).all(...args) : void db.prepare(sql).run(...args);
    db.close();
    return rows;
  }

  /** What it asked to be done, in order, and what it looked up, in any order and number. */
  dockerCalls() {
    const calls = lines(path.join(this.docker, 'calls.jsonl'));
    // The original also looks for helper containers, which nothing here starts.
    const isForHelpers = (call) => call.at(-1) === '{{.Names}}|{{.Label "nanoclaw-role"}}';
    const isQuery = ([verb, action]) => ['info', 'ps', 'inspect', 'image'].includes(verb) || (verb === 'network' && ['inspect', 'ls'].includes(action));
    return { done: calls.filter((call) => !isQuery(call)), asked: [...new Set(calls.filter((call) => isQuery(call) && !isForHelpers(call)).map((call) => call.join(' ')))].sort() };
  }

  result() {
    const dump = (file) => {
      const db = new DatabaseSync(file, { readOnly: true });
      const tables = db.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name").all();
      const found = Object.fromEntries(tables.map(({ name }) => [name, db.prepare(`SELECT * FROM "${name}"`).all()]));
      db.close();
      return found;
    };
    const files = {};
    const walk = (folder) => {
      for (const entry of fs.existsSync(this.at(folder)) ? fs.readdirSync(this.at(folder), { withFileTypes: true }) : []) {
        const name = `${folder}/${entry.name}`;
        if (entry.isDirectory()) walk(name);
        else if (entry.isSymbolicLink()) files[name] = `link to ${fs.readlinkSync(this.at(name))}`;
        else if (!/\.db(-\w+)?$|\.heartbeat$|\.sock$|data\/fake/.test(name)) files[name] = entry.isFile() ? read(this.at(name)) : 'other';
      }
    };
    walk('groups');
    walk('data');
    const central = dump(this.at('data/v2.db'));
    for (const instance of central.host_instances ?? []) delete instance.pid;
    const schema = new DatabaseSync(this.at('data/v2.db'), { readOnly: true }).prepare('SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name').all();
    // Containers run side by side: keep the order within each only.
    const place = (item) => central.sessions.findIndex(({ id }) => JSON.stringify(item).includes(`ncl-parity-${id}`));
    const bySession = (items) => items.map((item) => [place(item), item]).sort(([a], [b]) => a - b).map(([, item]) => item);
    const docker = this.dockerCalls();
    const result = {
      log: this.log, chats: this.calls(), heard: bySession(lines(path.join(this.docker, 'heard.jsonl')).sort((a, b) => a.seq - b.seq)), docker: { ...docker, done: bySession(docker.done) },
      builds: lines(path.join(this.docker, 'builds.jsonl')), gateway: this.requests.filter(([, url]) => !['/v1/health', '/v1/gateway-url'].includes(url)), central, schema,
      sessions: Object.fromEntries(this.sessions(central.sessions.map(({ id }) => id)).map((file) => [path.relative(this.root, file), dump(file)])),
      files,
    };
    return this.tidy(result);
  }
  /** Without what differs from one run to the next. */
  tidy(value) {
    const known = new Map();
    const alias = (kind) => (found) => known.get(found) ?? (known.set(found, `<${kind} ${known.size + 1}>`), known.get(found));
    const near = (ms) => Math.abs(ms - Date.now()) < 3_600_000;
    // A deadline or a pause must be the same on both sides, give or take how long the scenario took.
    const about = (ms) => (ms > -300_000 && ms < 150_000 ? '<now>' : `<now and ${5 * Math.ceil(ms / 300_000)} min>`);
    let text = JSON.stringify(value).replaceAll(this.home, '<home>').replaceAll(this.gatewayUrl, '<gateway>');
    for (const [hidden, name] of [...this.hidden].sort(([a], [b]) => b.length - a.length)) text = text.replaceAll(hidden, name);
    text = text
      .replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/g, alias('uuid'))
      .replace(/\b(\d{13})-([a-z0-9]{4,12})\b/g, alias('stamped'))
      .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z/g, (iso) => (near(Date.parse(iso)) ? about(Date.parse(iso) - Date.now()) : iso))
      .replace(/\bga-[0-9a-f]{20}\b/g, alias('approval'))
      .replace(/,\\+"requestBinding\\+":\\+"[0-9a-f]{64}\\+"/g, '')
      .replace(/(\\?"pid\\?":)\d+/g, '$1"<pid>"')
      .replace(/\(in \d+s\) */g, '(soon) ')
      .replace(/  [0-2]s  /g, '  <short>  ')
      .replace(/\b\d{13}\b/g, (ms) => (near(Number(ms)) ? '<ms>' : ms))
      .replace(/(?<!\d)\d{4}-\d\d-\d\d \d\d:\d\d(:\d\d)?\b/g, (local) => (near(Date.parse(local)) || near(Date.parse(local) - 3_600_000) ? '<local now>' : local));
    // Names made from the start of an id.
    for (const [id, name] of known) if (name.startsWith('<uuid')) text = text.replaceAll(new RegExp(`(?<=-)${id.slice(0, 8)}\\b`, 'g'), `start of ${name}`);
    const tidied = JSON.parse(text);
    // What the container has done shows on the host's side at its next look.
    for (const [file, tables] of Object.entries(tidied.sessions)) {
      const acks = tidied.sessions[file.replace('inbound', 'outbound')]?.processing_ack ?? [];
      const done = new Set(acks.filter(({ status }) => status === 'completed').map(({ message_id }) => message_id));
      if (file.endsWith('inbound.db')) for (const message of tables.messages_in) if (message.status === 'pending' && done.has(message.id)) message.status = 'completed';
      const at = ({ message_id }) => tables.messages_in.findIndex(({ id }) => id === message_id);
      if (file.endsWith('inbound.db')) acks.sort((a, b) => at(a) - at(b));
    }
    const sorted = (value) => Object.fromEntries(Object.entries(value).sort(([a], [b]) => (a < b ? -1 : 1)));
    return { ...tidied, files: sorted(tidied.files), sessions: sorted(tidied.sessions) };
  }
}

/** The first places where two values differ. */
function* differences(a, b, at = '') {
  if (JSON.stringify(a) === JSON.stringify(b)) return;
  if (a && b && typeof a === 'object' && typeof b === 'object') {
    if (Array.isArray(a) !== Array.isArray(b)) return void (yield `${at}: a list on one side only`);
    if (Array.isArray(a) && a.length !== b.length) yield `${at}: ${a.length} items in typescript, ${b.length} in rust`;
    for (const key of new Set([...Object.keys(a), ...Object.keys(b)])) yield* differences(a[key], b[key], `${at}/${key}`);
    const keys = (value) => Object.keys(value).filter((key) => key in a && key in b).join();
    if (!Array.isArray(a) && keys(a) !== keys(b)) yield `${at}: keys in another order`;
  } else {
    const [x, y] = [a, b].map((value) => (typeof value === 'string' ? value : JSON.stringify(value) ?? 'nothing'));
    let from = 0;
    while (from < x.length && x[from] === y[from]) from++;
    const part = (value) => JSON.stringify(value.slice(Math.max(0, from - 60), from + 200));
    yield `${at}\n      typescript ${part(x)}\n      rust       ${part(y)}`;
  }
}

let failed = 0;
let checked = 0;
const chosen = Object.entries(scenarios).filter(([name]) => name.includes(only));
try {
  const builds = { repo: path.join(scratch, 'build/js'), original: path.join(scratch, 'original/js') };
  await Promise.all([build(path.join(repo, 'src'), builds.repo), build(path.join(process.env.RUSTPORT_ORIGINAL ?? repo, 'src'), builds.original)]);
  const queue = [...chosen];
  const work = async () => {
    for (let job; (job = queue.shift()); ) {
      const [name, scenario] = job;
      const began = Date.now();
      const results = await Promise.all(['ts', 'rs'].map(async (kind) => {
        const world = new World(kind, name, scenario, builds);
        try {
          await world.prepare();
          if (scenario.before) await scenario.before(world);
          await world.start(scenario.first);
          await scenario.play(world);
          await world.stop();
          return world.result();
        } catch (error) {
          throw new Error(`"${name}" on ${kind}: ${error.stack}`);
        } finally {
          world.host?.kill('SIGKILL');
          world.closeGateway();
          for (const file of fs.readdirSync(path.join(world.docker, 'containers'))) {
            const { pid } = JSON.parse(read(path.join(world.docker, 'containers', file)));
            if (pid) try { process.kill(pid, 'SIGKILL'); } catch { /* it has ended */ }
          }
        }
      }));
      if (process.env.KEEP) results.forEach((result, i) => fs.writeFileSync(path.join(scratch, `${name.replace(/\W+/g, '-')}.${['ts', 'rs'][i]}.json`), JSON.stringify(result, null, 1)));
      checked++;
      const found = [...differences(...results)].filter((difference) => !(scenario.expected ?? []).some((known) => difference.includes(known)));
      console.log(`${found.length ? 'DIFFERENT' : 'same'}: ${name} (${Math.round((Date.now() - began) / 1000)} s)`);
      if (found.length) failed++;
      for (const difference of found.slice(0, Number(process.env.SHOW ?? 12))) console.log(`    ${difference}`);
    }
  };
  await Promise.all(Array.from({ length: Math.max(chosen.length, 1) }, work));
  console.log(`${checked} scenarios compared, ${failed} differ.`);
} finally {
  // When a scenario breaks off, the others still run. Their files must not hide why.
  if (process.env.KEEP) console.log(scratch);
  else try { fs.rmSync(scratch, { recursive: true, force: true }); } catch (error) { console.log(`left behind: ${scratch} (${error.code})`); }
}
process.exitCode = failed || !checked ? 1 : 0;
