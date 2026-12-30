/**
 * Model evaluation: runs the same tasks through the real NanoClaw pipeline
 * (router -> session DB -> agent container -> delivery) and scores the outcome.
 *
 * Run it FROM A SANDBOX DIRECTORY, never the live checkout: every NanoClaw path
 * derives from the working directory, so the sandbox gets its own database,
 * groups and install slug. The sandbox needs a `container` symlink to the repo's.
 *
 *   cd <sandbox> && EVAL_REPO=<repo> CONTAINER_IMAGE=<image> \
 *     <repo>/node_modules/.bin/tsx <repo>/scripts/model-eval/run.ts \
 *       --arm claude --trials 3 [--model <id>] [--effort <level>] [--only a,b] [--base-url http://127.0.0.1:11434]
 *
 * With --base-url the agent talks to that Anthropic-compatible server through a
 * small logging proxy on the Docker bridge and gets no gateway credentials.
 * Without it, it uses the OneCLI identity named by EVAL_ONECLI_AGENT.
 */
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { parseArgs } from 'node:util';

import Database from 'better-sqlite3';

import { deliveryFault, MAIL, TASKS, type EvalTask, type Observed } from './tasks.js';

const { values: opt } = parseArgs({
  options: {
    arm: { type: 'string' },
    model: { type: 'string' },
    effort: { type: 'string' },
    trials: { type: 'string', default: '1' },
    only: { type: 'string' },
    'base-url': { type: 'string' },
    'compact-window': { type: 'string' },
    'timeout-min': { type: 'string', default: '15' },
  },
});
const arm = opt.arm;
const repo = process.env.EVAL_REPO;
const image = process.env.CONTAINER_IMAGE;
if (!arm || !repo || !image) throw new Error('--arm, EVAL_REPO and CONTAINER_IMAGE are required');
const root = process.cwd();
if (fs.realpathSync(root) === fs.realpathSync(repo) || !fs.lstatSync(path.join(root, 'container')).isSymbolicLink()) {
  throw new Error('Run from a sandbox directory whose `container` is a symlink, not from the checkout');
}
const BRIDGE = process.env.EVAL_BRIDGE_IP || '172.17.0.1';
const PROXY_PORT = 11999;
const TIMEOUT = Number(opt['timeout-min']) * 60_000;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// The gateway module reads these when it loads, so set them before importing the host.
for (const line of fs.readFileSync(path.join(repo, '.env'), 'utf8').split('\n')) {
  const m = line.match(/^(ONECLI_URL|ONECLI_API_KEY|TZ)=(.*)$/);
  if (m && !opt['base-url']) process.env[m[1]] ??= m[2].replace(/^["']|["']$/g, '');
}
process.env.NANOCLAW_GATEWAY_PROVIDER = 'eval';

const { CENTRAL_DB_PATH, DATA_DIR, GROUPS_DIR, INSTALL_SLUG } = await import('../../src/config.js');
const { initDb, closeDb, getDb } = await import('../../src/db/connection.js');
const { runMigrations } = await import('../../src/db/migrations/index.js');
const { getSessionDriver } = await import('../../src/drivers/index.js');
const { resetGatewayProvider } = await import('../../src/gateway-providers/index.js');
const { contributionFromConfig } = await import('../../src/gateway-providers/onecli.js');
const channels = await import('../../src/channels/channel-registry.js');
const delivery = await import('../../src/delivery.js');
const { routeInbound } = await import('../../src/router.js');
await import('../../src/modules/index.js');
await import('../../src/cli/commands/index.js');
await import('../../src/cli/delivery-action.js');
const { startHostInstanceLease, stopHostInstanceLease } = await import('../../src/host-instance.js');
const { startHostSweep, stopHostSweep } = await import('../../src/host-sweep.js');
const { createAgentGroup } = await import('../../src/db/agent-groups.js');
const { initGroupFilesystem } = await import('../../src/group-init.js');
const { updateContainerConfigScalars, updateContainerConfigJson } = await import('../../src/db/container-configs.js');
const { createMessagingGroup, createMessagingGroupAgent } = await import('../../src/db/messaging-groups.js');
const { killContainer, isContainerRunning } = await import('../../src/container-runner.js');
const { OneCLI } = await import('@onecli-sh/sdk');

// ── Local model proxy ── pins the CLI's per-request hash (docs/ollama.md) so the
// server can reuse its prompt cache, and records what each request cost.
interface Call { model: string; ms: number; ttfbMs: number; status: number; input: number; cached: number; output: number }
let calls: Call[] = [];
let inFlight = 0;
let proxy: http.Server | null = null;
if (opt['base-url']) {
  const target = new URL(opt['base-url']);
  proxy = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8').replace(/cch=[0-9a-f]+;/g, 'cch=00000;');
      const body = Buffer.from(raw);
      const t0 = Date.now();
      inFlight++;
      let ttfb = 0;
      let sent = '';
      if (process.env.EVAL_DUMP_SMALL && raw.length < 8000) console.log(`    small request: ${raw.slice(0, 1800)}`);
      const model = raw.match(/"model"\s*:\s*"([^"]+)"/)?.[1] ?? '';
      const up = http.request(
        { host: target.hostname, port: target.port, method: req.method, path: req.url, headers: { ...req.headers, host: target.host, 'content-length': body.length } },
        (r) => {
          res.writeHead(r.statusCode ?? 502, r.headers);
          r.on('data', (c: Buffer) => { ttfb ||= Date.now() - t0; sent = (sent + c.toString('utf8')).slice(-20_000); if (sent.length < 20_000) head = sent; });
          r.on('end', () => {
            const num = (k: string) => Math.max(0, ...[...(head + sent).matchAll(new RegExp(`"${k}"\\s*:\\s*(\\d+)`, 'g'))].map((m) => Number(m[1])));
            if (req.url?.includes('/messages')) {
              calls.push({ model, ms: Date.now() - t0, ttfbMs: ttfb, status: r.statusCode ?? 0, input: num('input_tokens'), cached: num('cache_read_input_tokens'), output: num('output_tokens') });
              if ((r.statusCode ?? 500) >= 400) console.log(`    ! model server ${r.statusCode}: ${sent.slice(0, 300)}`);
            }
          });
          r.pipe(res);
        },
      );
      let head = '';
      res.on('close', () => { inFlight--; up.destroy(); });
      up.on('error', (e) => { if (!res.headersSent) res.writeHead(502); res.end(String(e)); });
      up.end(body);
    });
  });
  await new Promise<void>((ok, bad) => proxy!.once('error', bad).listen(PROXY_PORT, BRIDGE, ok));
}

// ── Gateway ── local arm: only the proxy address. Claude arm: the install's own OneCLI access.
resetGatewayProvider({
  kind: 'eval',
  agentSkills: [],
  sessions: {
    async ensure(input) {
      if (opt['base-url']) {
        // Optional: other traffic (such as web search) goes through OneCLI, as it does live.
        const gateway = process.env.EVAL_LOCAL_VIA_ONECLI
          ? contributionFromConfig(await new OneCLI({ url: process.env.EVAL_LOCAL_VIA_ONECLI }).getContainerConfig({ agent: process.env.EVAL_ONECLI_AGENT! }), input.key.agentGroupId, DATA_DIR)
          : null;
        return {
          contribution: {
            ...(gateway ?? {}),
            env: {
              ...(gateway ? { ...gateway.env, NO_PROXY: 'host.docker.internal', no_proxy: 'host.docker.internal' } : {}),
              ANTHROPIC_BASE_URL: `http://host.docker.internal:${PROXY_PORT}`,
              ANTHROPIC_AUTH_TOKEN: 'gateway-managed',
              // Claude Code also makes small background calls on a Haiku model.
              ANTHROPIC_DEFAULT_HAIKU_MODEL: opt.model!,
              // On-demand tool loading returns `tool_reference` blocks, which llama.cpp's
              // chat template rejects, so load every tool up front.
              ENABLE_TOOL_SEARCH: 'false',
              // Extra settings to try, e.g. EVAL_EXTRA_ENV='{"NAME":"1"}'.
              ...JSON.parse(process.env.EVAL_EXTRA_ENV || '{}'),
              ...(opt['compact-window'] ? { CLAUDE_CODE_AUTO_COMPACT_WINDOW: opt['compact-window'] } : {}),
            },
            networkAccess: { endpoint: 'host.docker.internal', target: { kind: 'external' } } as never,
          },
        };
      }
      const cfg = await new OneCLI({ url: process.env.ONECLI_URL, apiKey: process.env.ONECLI_API_KEY }).getContainerConfig({ agent: process.env.EVAL_ONECLI_AGENT! });
      return {
        contribution: {
          ...contributionFromConfig(cfg, input.key.agentGroupId, DATA_DIR),
          networkAccess: { endpoint: 'host.docker.internal', target: { kind: 'runtime', identity: 'onecli' } },
        },
      };
    },
  },
  approvals: { subscribe: (_d, signal) => new Promise<void>((r) => signal.addEventListener('abort', () => r(), { once: true })) },
});

// ── Mock chat channel ──
interface Sent { platformId: string; at: number; message: any }
const sent: Sent[] = [];
channels.registerChannelAdapter('mock', {
  factory: () => ({
    name: 'mock', channelType: 'mock', supportsThreads: false,
    async setup() {}, async teardown() {}, isConnected: () => true, async setTyping() {},
    async deliver(platformId: string, _t: string | null, message: any) {
      sent.push({ platformId, at: Date.now(), message });
      return `mock-${sent.length}`;
    },
  }),
} as never);

fs.mkdirSync(DATA_DIR, { recursive: true });
fs.mkdirSync(GROUPS_DIR, { recursive: true });
const db = await initDb(CENTRAL_DB_PATH, { role: 'host' });
await runMigrations(db, undefined, { mode: 'auto' });
await getSessionDriver().ensureReady?.();
await startHostInstanceLease();
await channels.initChannelAdapters(() => ({ onInbound() {}, onInboundEvent() {}, onMetadata() {}, onAction() {} }) as never);
delivery.setDeliveryAdapter(channels.createChannelDeliveryAdapter());
delivery.startActiveDeliveryPoll();
delivery.startSweepDeliveryPoll();
startHostSweep(); // includes the stuck-agent check, which a slow model can trip

const now = () => new Date().toISOString();
const query = <T>(file: string, sql: string, ...p: unknown[]): T[] => {
  if (!fs.existsSync(file)) return [];
  const d = new Database(file, { readonly: true, timeout: 5000 });
  try { return d.prepare(sql).all(...p) as T[]; } finally { d.close(); }
};
const walk = (d: string): string[] => fs.existsSync(d) ? fs.readdirSync(d, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? walk(path.join(d, e.name)) : [path.join(d, e.name)])) : [];

/** Token and tool totals from the agent's own transcripts. */
function transcript(agDir: string) {
  const seen = new Map<string, any>();
  const tools: string[] = [];
  let model = '';
  for (const f of walk(path.join(agDir, '.claude-shared', 'projects')).filter((x) => x.endsWith('.jsonl'))) {
    for (const line of fs.readFileSync(f, 'utf8').split('\n')) {
      let d: any;
      try { d = JSON.parse(line); } catch { continue; }
      if (d.type !== 'assistant' || !d.message) continue;
      for (const c of d.message.content ?? []) if (c.type === 'tool_use') tools.push(c.name);
      if (d.message.usage) seen.set(d.message.id, d.message.usage);
      if (d.message.model && d.message.model !== '<synthetic>') model = d.message.model;
    }
  }
  const sum = (k: string) => [...seen.values()].reduce((n, u) => n + (u[k] ?? 0), 0);
  return { model, tools, requests: seen.size, input: sum('input_tokens'), cacheRead: sum('cache_read_input_tokens'), cacheWrite: sum('cache_creation_input_tokens'), output: sum('output_tokens') };
}

const transcripts = (agDir: string) => walk(path.join(agDir, '.claude-shared', 'projects')).filter((x) => x.endsWith('.jsonl'));
const lastEntryAt = (agDir: string) => Math.max(0, ...transcripts(agDir).map((f) => fs.statSync(f).mtimeMs));
/** Last conversation entry is a finished assistant turn, nothing written for 4 s, no request in flight. */
function settled(agDir: string): boolean {
  if (inFlight > 0 || Date.now() - lastEntryAt(agDir) < 4000) return false;
  const newest = transcripts(agDir).sort((a, b) => fs.statSync(b).mtimeMs - fs.statSync(a).mtimeMs)[0];
  if (!newest) return true;
  const turns = fs.readFileSync(newest, 'utf8').split('\n').flatMap((l) => {
    try { const d = JSON.parse(l); return d.type === 'assistant' || d.type === 'user' ? [d] : []; } catch { return []; }
  });
  const end = turns.at(-1);
  return !end || (end.type === 'assistant' && end.message?.stop_reason !== 'tool_use');
}

async function runTrial(task: EvalTask, trial: number) {
  const tag = `${arm}-${task.id}-${trial}-${Date.now().toString(36)}`;
  const agId = `ag-${tag}`;
  const folder = `ev-${tag}`.slice(0, 60);
  const group = { id: agId, name: 'Main', folder, agent_provider: 'claude', created_at: now() };
  await createAgentGroup(group);
  await initGroupFilesystem(group, { instructions: '# Main\n\nYou are Main, a personal assistant. You help with tasks, answer questions, and can schedule reminders.\n' });
  await updateContainerConfigScalars(agId, { model: opt.model ?? null, effort: opt.effort ?? null, assistant_name: 'main', timezone: 'America/New_York' });
  const groupDir = path.join(GROUPS_DIR, folder);
  const agDir = path.join(DATA_DIR, 'v2-sessions', agId);
  if (task.gmail) {
    const g = path.join(groupDir, '.gmail');
    fs.mkdirSync(g);
    fs.copyFileSync(path.join(import.meta.dirname, 'gmail-mock.mjs'), path.join(g, 'server.mjs'));
    fs.writeFileSync(path.join(g, 'mail.json'), JSON.stringify(task.mail ?? MAIL));
    await updateContainerConfigJson(agId, 'mcp_servers', { gmail: { command: 'node', args: ['/workspace/agent/.gmail/server.mjs'], env: {} } });
  }
  // Extra MCP servers to give the agent, as JSON in the container config's shape.
  if (process.env.EVAL_MCP_SERVERS) {
    const gmail = task.gmail ? { gmail: { command: 'node', args: ['/workspace/agent/.gmail/server.mjs'], env: {} } } : {};
    await updateContainerConfigJson(agId, 'mcp_servers', { ...gmail, ...JSON.parse(process.env.EVAL_MCP_SERVERS) });
  }
  task.seed?.(groupDir);

  calls = [];
  const startedAt = Date.now();
  const replies: string[][] = [];
  const files: Observed['files'] = [];
  const reactions: string[] = [];
  const turnMs: number[] = [];
  const firstReplyMs: number[] = [];
  let problem: string | null = null;
  let restarts = 0;
  let chat = '';

  for (const [i, turn] of task.turns.entries()) {
    if (i === 0 || turn.newChat) {
      chat = `chat-${tag}-${i}`;
      await createMessagingGroup({ id: `mg-${tag}-${i}`, channel_type: 'mock', platform_id: chat, name: `Alex ${i}`, is_group: 0, unknown_sender_policy: 'public', created_at: now() } as never);
      await createMessagingGroupAgent({ id: `mga-${tag}-${i}`, messaging_group_id: `mg-${tag}-${i}`, agent_group_id: agId, engage_mode: 'pattern', engage_pattern: '.', sender_scope: 'all', ignored_message_policy: 'drop', session_mode: 'shared', priority: 0, created_at: now() } as never);
    }
    const from = sent.length;
    const t0 = Date.now();
    const msgId = `msg-${tag}-${i}`;
    const attachments = (turn.attach ?? []).map((name) => ({
      type: /\.png$/.test(name) ? 'image' : 'document', name,
      data: fs.readFileSync(path.join(import.meta.dirname, 'fixtures', name)).toString('base64'),
    }));
    await routeInbound({ channelType: 'mock', instance: 'mock', platformId: chat, threadId: null, message: { id: msgId, kind: 'chat', content: JSON.stringify({ sender: 'Alex', senderId: 'mock:alex', text: turn.text, ...(attachments.length ? { attachments } : {}) }), timestamp: now() } } as never);
    const session = (await getDb().all('SELECT s.id FROM sessions s JOIN messaging_groups m ON m.id = s.messaging_group_id WHERE s.agent_group_id = ? AND m.platform_id = ?', agId, chat)) as Array<{ id: string }>;
    const sid = session[0]?.id;
    if (!sid) { problem = 'no session was created'; break; }
    const sDir = path.join(agDir, sid);
    let done = false;
    let up = true;
    while (Date.now() - t0 < TIMEOUT) {
      await sleep(500);
      const running = isContainerRunning(sid);
      if (up && !running && Date.now() - t0 > 20_000) restarts++;
      up = running;
      const ack = query<{ status: string }>(path.join(sDir, 'outbound.db'), "SELECT status FROM processing_ack WHERE message_id LIKE ? || '%'", msgId);
      if (ack.some((a) => a.status === 'completed' || a.status === 'failed')) { done = true; if (ack.some((a) => a.status === 'failed')) problem = 'the turn failed'; break; }
    }
    if (!done) problem = `no result within ${TIMEOUT / 60_000} min`;
    // The ack can precede a follow-up NanoClaw sends itself ("re-send, wrapped"),
    // so wait until the agent has finished its last turn and stayed quiet.
    while (done && Date.now() - t0 < TIMEOUT && !settled(agDir)) await sleep(500);
    await sleep(1500); // let the delivery poll drain
    const mine = sent.slice(from).filter((s) => s.platformId === chat);
    const texts: string[] = [];
    for (const s of mine) {
      const c = s.message.content ?? {};
      if (c.operation === 'reaction' || c.emoji) reactions.push(String(c.emoji));
      else {
        for (const f of s.message.files ?? []) files.push({ name: f.filename ?? f.name, data: f.data });
        if (typeof c.text === 'string' && c.text.trim()) texts.push(c.text);
      }
    }
    replies.push(texts);
    if (mine.length) firstReplyMs.push(mine[0].at - t0);
    turnMs.push(Math.max(lastEntryAt(agDir), mine.at(-1)?.at ?? 0) - t0);
    killContainer(sid, 'eval-turn-finished');
    for (let k = 0; k < 60 && isContainerRunning(sid); k++) await sleep(500);
    if (!done) break;
  }

  const taskRows = walk(agDir).filter((f) => f.endsWith('inbound.db')).flatMap((f) =>
    query<any>(f, "SELECT recurrence, process_after, content, series_id, status FROM messages_in WHERE kind = 'task'"));
  const gmailLog = path.join(groupDir, '.gmail', 'calls.jsonl');
  const observed: Observed = {
    replies, files, reactions, groupDir, image: image!, startedAt,
    gmail: fs.existsSync(gmailLog) ? fs.readFileSync(gmailLog, 'utf8').trim().split('\n').map((l) => JSON.parse(l)) : [],
    tasks: taskRows.map((r) => ({ recurrence: r.recurrence, processAfter: r.process_after, prompt: r.content, status: r.status })),
  };
  const why = problem ?? task.score(observed);
  // A reminder left pending would wake this agent during a later trial and skew its timing.
  for (const f of walk(agDir).filter((x) => x.endsWith('inbound.db'))) {
    const d = new Database(f, { timeout: 5000 });
    try { d.prepare("UPDATE messages_in SET status = 'cancelled' WHERE kind = 'task' AND status IN ('pending', 'paused')").run(); } finally { d.close(); }
  }
  const usage = transcript(agDir);
  return {
    arm, task: task.id, area: task.area, trial, pass: why === null, why, delivery: deliveryFault(observed, task.id), turnMs, firstReplyMs, restarts, usage,
    calls: opt['base-url'] ? calls : undefined,
    replies, reactions, files: files.map((f) => f.name), gmail: observed.gmail, tasks: observed.tasks, folder, at: now(),
  };
}

const wanted = opt.only?.split(',');
const out = path.join(root, `results-${arm}.jsonl`);
console.log(`arm=${arm} model=${opt.model ?? '(Claude Code default)'} slug=${INSTALL_SLUG} -> ${out}`);
try {
  for (let trial = 1; trial <= Number(opt.trials); trial++) {
    for (const task of TASKS.filter((t) => !wanted || wanted.includes(t.id))) {
      const r = await runTrial(task, trial);
      fs.appendFileSync(out, JSON.stringify(r) + '\n');
      console.log(`${r.pass ? 'PASS' : 'FAIL'} ${task.id} #${trial} ${(r.turnMs.reduce((a, b) => a + b, 0) / 1000).toFixed(0)}s model=${r.usage.model} req=${r.usage.requests} out=${r.usage.output}${r.restarts ? ` restarts=${r.restarts}` : ''}${r.why ? ` :: ${r.why}` : ''}${r.delivery ? ` [delivery: ${r.delivery}]` : ''}`);
    }
  }
} finally {
  stopHostSweep();
  delivery.stopDeliveryPolls();
  proxy?.close();
  await stopHostInstanceLease();
  await closeDb();
}
process.exit(0);
