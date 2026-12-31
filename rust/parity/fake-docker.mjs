#!/usr/bin/env -S node --no-warnings
/**
 * Plays Docker for `host.mjs`. A container is a file, and the agent in it is this program again.
 * That agent answers what it is told, or does what a message says after "@@":
 *   {out: row}        write a message, by default to where the asking one came from
 *   {cli: {command, args}}   ask the host for an `ncl` command
 *   {file, for, text} put a file next to message `for`
 *   {exit: code, stderr}  {silent: true}  {wait: ms}
 */
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';

const root = process.env.PARITY_DOCKER;
const at = (...names) => path.join(root, ...names);
const [command, ...args] = process.argv.slice(2);
const note = (file, value) => fs.appendFileSync(at(file), JSON.stringify(value) + '\n');
const fail = (text) => (console.error(text), process.exit(1));
const read = (name) => {
  try {
    return JSON.parse(fs.readFileSync(at('containers', name), 'utf8'));
  } catch {
    return fail(`Error response from daemon: No such container: ${name}`);
  }
};
const all = () => fs.readdirSync(at('containers')).filter((n) => !n.endsWith('.tmp')).sort().flatMap((name) => {
  try {
    return [JSON.parse(fs.readFileSync(at('containers', name), 'utf8'))];
  } catch {
    return [];
  }
});
const write = (container) => {
  fs.writeFileSync(at('containers', `${container.name}.tmp`), JSON.stringify(container));
  fs.renameSync(at('containers', `${container.name}.tmp`), at('containers', container.name));
};
const optionsOf = (list) => {
  const found = {};
  list.forEach((arg, i) => arg.startsWith('--') && (found[arg] ??= []).push(list[i + 1]));
  return found;
};
const ended = (container) => {
  fs.rmSync(at('containers', container.name), { force: true });
  for (const Action of ['die', 'destroy']) note('events', { Type: 'container', Action, Actor: { Attributes: { name: container.name, ...container.labels } } });
};
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

if (command !== 'agent' && command !== 'events') note('calls.jsonl', [command, ...args]);

switch (command) {
  case 'info': break;
  case 'create': {
    const options = optionsOf(args);
    const labels = Object.fromEntries((options['--label'] ?? []).map((label) => label.split(/=(.*)/s)));
    const mounts = args.flatMap((arg, i) => (args[i - 1] === '-v' ? [arg.split(':')] : []));
    const env = Object.fromEntries(args.flatMap((arg, i) => (args[i - 1] === '-e' ? [arg.split(/=(.*)/s)] : [])));
    if (fs.existsSync(at('refuse'))) fail(fs.readFileSync(at('refuse'), 'utf8'));
    write({ name: options['--name'][0], labels, mounts, env, state: 'created', code: 0 });
    break;
  }
  case 'start': {
    const container = read(args.at(-1));
    const child = spawn(process.execPath, ['--no-warnings', process.argv[1], 'agent', container.name], { detached: true, stdio: ['ignore', 'ignore', 'pipe'] });
    write({ ...container, state: 'running', pid: child.pid });
    child.stderr.pipe(process.stderr);
    child.on('exit', (code) => process.exit(code ?? 137));
    break;
  }
  case 'stop': {
    const container = read(args.at(-1));
    if (container.pid) {
      try {
        process.kill(container.pid, 'SIGTERM');
      } catch { /* it has ended */ }
      for (let i = 0; i < 200 && fs.existsSync(at('containers', container.name)); i++) await sleep(10);
    }
    break;
  }
  case 'rm': {
    const container = read(args.at(-1));
    try {
      if (container.pid) process.kill(container.pid, 'SIGKILL');
    } catch { /* it has ended */ }
    ended(container);
    break;
  }
  case 'ps': {
    const filters = args.flatMap((arg, i) => (args[i - 1] === '--filter' ? [arg] : []));
    const labels = filters.filter((f) => f.startsWith('label=')).map((f) => f.slice(6).split('='));
    const states = filters.filter((f) => f.startsWith('status=')).map((f) => f.slice(7));
    const format = optionsOf(args)['--format'][0];
    for (const c of all()) {
      if (!labels.every(([k, v]) => (v === undefined ? k in c.labels : c.labels[k] === v))) continue;
      if (states.length ? !states.includes(c.state) : !args.includes('-a') && c.state !== 'running') continue;
      console.log(format.replace('{{.Names}}', c.name).replace('{{.State}}', c.state).replace(/\{\{\.Label "([^"]+)"\}\}/g, (_, label) => c.labels[label] ?? ''));
    }
    break;
  }
  case 'inspect': {
    const c = read(args.at(-1));
    const format = optionsOf(args)['--format'][0];
    console.log(format.replace('{{.State.Status}}', c.state).replace('{{.State.ExitCode}}', c.code).replace('{{json .NetworkSettings.Networks}}', '{"bridge":{}}')
      .replace(/\{\{index \.Config\.Labels "([^"]+)"\}\}/g, (_, label) => c.labels[label] ?? ''));
    break;
  }
  case 'image': {
    const images = fs.existsSync(at('images')) ? JSON.parse(fs.readFileSync(at('images'), 'utf8')) : {};
    const image = images[args.at(-1)];
    if (!image) fail(`Error response from daemon: No such image: ${args.at(-1)}`);
    console.log(optionsOf(args)['--format'][0].replace('{{.Id}}', image.id).replace(/\{\{index \.Config\.Labels "([^"]+)"\}\}/g, (_, label) => image.labels?.[label] ?? ''));
    break;
  }
  case 'build': {
    note('builds.jsonl', fs.readFileSync(args[args.indexOf('-f') + 1], 'utf8'));
    const images = JSON.parse(fs.readFileSync(at('images'), 'utf8'));
    images[args[args.indexOf('-t') + 1]] = { id: `sha256:built-${fs.readFileSync(at('builds.jsonl'), 'utf8').split('\n').length}` };
    fs.writeFileSync(at('images'), JSON.stringify(images));
    break;
  }
  case 'network': {
    const networks = fs.existsSync(at('networks')) ? JSON.parse(fs.readFileSync(at('networks'), 'utf8')) : {};
    const save = () => fs.writeFileSync(at('networks'), JSON.stringify(networks));
    if (networks.broken) fail('Cannot connect to the Docker daemon');
    if (args[0] === 'create') {
      networks[args.at(-1)] = { internal: args.includes('--internal') };
      save();
    }
    if (args[0] === 'connect') {
      const network = networks[args.at(-2)];
      if (!network || network.stuck) fail('Error response from daemon: it does not fit');
      network.names = [...(network.names ?? []), args.at(-1)];
      save();
    }
    if (args[0] === 'inspect') {
      const network = networks[args[1]];
      if (!network) fail(`Error response from daemon: network ${args[1]} not found`);
      console.log(args.at(-1) === '{{.Internal}}' ? network.internal : (network.names ?? []).map((name) => `${name} `).join(''));
    }
    break;
  }
  case 'events': {
    let seen = fs.existsSync(at('events')) ? fs.statSync(at('events')).size : 0;
    for (;;) {
      const text = fs.existsSync(at('events')) ? fs.readFileSync(at('events'), 'utf8') : '';
      if (text.length > seen && text.endsWith('\n')) {
        process.stdout.write(text.slice(seen));
        seen = text.length;
      }
      await sleep(50);
    }
  }
  case 'agent': await agent(args[0]); break;
  default: fail(`docker: '${command}' is not a docker command.`);
}

async function agent(name) {
  const container = read(name);
  const workspace = container.mounts.find(([, target]) => target === '/workspace')[0];
  const finish = (code) => (ended(container), process.exit(code));
  process.on('SIGTERM', () => finish(143));
  const outbound = new DatabaseSync(path.join(workspace, 'outbound.db'));
  outbound.exec('PRAGMA busy_timeout = 5000');
  const now = () => new Date().toISOString();
  const send = (id, row) =>
    outbound
      .prepare('INSERT INTO messages_out (id, seq, in_reply_to, timestamp, deliver_after, kind, platform_id, channel_type, thread_id, content) VALUES (?, (SELECT COALESCE(MAX(seq), -1) + 2 FROM messages_out), ?, ?, ?, ?, ?, ?, ?, ?)')
      .run(row.id ?? id, row.in_reply_to ?? null, now(), row.deliver_after ?? null, row.kind ?? 'chat', row.platform_id ?? null, row.channel_type ?? null, row.thread_id ?? null, JSON.stringify(row.content));
  let isFirst = true;
  for (;;) {
    fs.writeFileSync(path.join(workspace, '.heartbeat'), '');
    const inbound = new DatabaseSync(path.join(workspace, 'inbound.db'), { readOnly: true });
    inbound.exec('PRAGMA busy_timeout = 5000');
    const done = new Set(outbound.prepare('SELECT message_id FROM processing_ack').all().map((row) => row.message_id));
    const waiting = inbound
      .prepare("SELECT * FROM messages_in WHERE status = 'pending' AND (process_after IS NULL OR datetime(process_after) <= datetime('now')) ORDER BY seq")
      .all()
      .filter((row) => !done.has(row.id) && (isFirst || !row.on_wake));
    inbound.close();
    isFirst = false;
    if (waiting.some((row) => row.trigger)) {
      for (const row of waiting) {
        note('heard.jsonl', { container: name, ...row });
        outbound.prepare("INSERT OR REPLACE INTO processing_ack VALUES (?, 'completed', ?)").run(row.id, now());
        const text = JSON.parse(row.content).text ?? JSON.parse(row.content).prompt ?? '';
        const route = { in_reply_to: row.id, platform_id: row.platform_id, channel_type: row.channel_type, thread_id: row.thread_id };
        const [, script] = text.match(/@@(\[.*\])/s) ?? [];
        const steps = script ? JSON.parse(script) : row.channel_type && row.channel_type !== 'agent' && row.trigger ? [{ out: { content: { text: `heard: ${text}` } } }] : [];
        for (const [i, step] of steps.entries()) {
          const id = `out-${row.id}-${i}`;
          if (step.file) {
            const folder = path.join(workspace, 'outbox', step.for ?? `out-${row.id}-${i + 1}`);
            fs.mkdirSync(folder, { recursive: true });
            fs.writeFileSync(path.join(folder, step.file), step.text);
          } else if (step.out) send(id, { ...route, ...step.out });
          else if (step.cli) send(id, { kind: 'system', content: { action: 'cli_request', requestId: id, inReplyTo: row.id, args: {}, ...step.cli } });
          else if (step.wait) await sleep(step.wait);
          else if ('exit' in step) {
            if (step.stderr) console.error(step.stderr);
            await sleep(100);
            finish(step.exit);
          }
        }
      }
    }
    await sleep(60);
  }
}
