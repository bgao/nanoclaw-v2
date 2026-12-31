#!/usr/bin/env -S node --no-warnings
/**
 * Plays Claude Code for `runner.mjs`: does what the scenario says and records what it is told.
 *
 * A scenario has one list of steps per launch:
 *   {user: n}         wait until n prompts have arrived in this launch
 *   {emit: message}   say something; "$user0" becomes the id of the first prompt
 *   {hook, input}     ask a hook, and wait for the answer
 *   {tool, args}      call one of the agent's tools, over its real MCP server
 *   {insert: rows}    messages the host receives now
 *   {sleep: ms}  {exit: code, stderr: text, insert: rows}   with rows that arrive after the exit
 */
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { insert } from './mailbox.mjs';

const root = process.env.PARITY_ROOT;
const at = (name) => path.join(root, name);
const record = (kind, value) => fs.appendFileSync(at('claude.jsonl'), JSON.stringify({ [kind]: value }) + '\n');
const launches = JSON.parse(fs.readFileSync(at('steps.json'), 'utf8'));
const counter = at('launches');
const launch = fs.existsSync(counter) ? Number(fs.readFileSync(counter, 'utf8')) : 0;
fs.writeFileSync(counter, String(launch + 1));

const env = Object.fromEntries(
  ['CLAUDE_CODE_ENTRYPOINT', 'CLAUDE_AGENT_SDK_VERSION', 'CLAUDE_CODE_AUTO_COMPACT_WINDOW', 'CLAUDE_CODE_DISABLE_AUTO_MEMORY', 'NODE_OPTIONS']
    .map((name) => [name, process.env[name]]),
);
record('launch', { args: process.argv.slice(2), cwd: process.cwd(), env });

const say = (message) => process.stdout.write(JSON.stringify(message) + '\n');
const users = [];
const waiting = [];
let servers = {};
const settle = () => {
  for (const wait of [...waiting]) if (wait.ready()) waiting.splice(waiting.indexOf(wait), 1), wait.resolve();
};
const until = (ready) => new Promise((resolve) => (waiting.push({ ready, resolve }), settle()));
const answers = new Map();
let closed = false;

readline
  .createInterface({ input: process.stdin })
  .on('line', (line) => {
    const message = JSON.parse(line);
    if (message.type === 'user') {
      users.push(message.uuid);
      record('user', message);
    } else if (message.type === 'control_request') {
      record('request', message.request);
      if (message.request.subtype === 'initialize') servers = message.request.mcpServers;
      say({ type: 'control_response', response: { subtype: 'success', request_id: message.request_id, response: { commands: [], models: [], account: {}, mcp_servers_applied: true } } });
    } else if (message.type === 'control_response') {
      answers.set(message.response.request_id, message.response);
      record('answer', message.response);
    }
    settle();
  })
  .on('close', () => ((closed = true), settle()));

let mcp;
let calls = 0;
async function tool(name, args) {
  if (!mcp) {
    const { command, args: argv, env: extra } = servers.nanoclaw;
    const child = spawn(command, argv, { env: { ...process.env, ...extra }, stdio: ['pipe', 'pipe', 'ignore'] });
    mcp = { child, replies: new Map() };
    readline.createInterface({ input: child.stdout }).on('line', (line) => {
      const { id, ...rest } = JSON.parse(line);
      const reply = { id, jsonrpc: rest.jsonrpc, ...rest };
      mcp.replies.set(reply.id, reply);
      settle();
    });
    process.on('exit', () => child.kill());
    const send = (message) => child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n');
    mcp.send = send;
    send({ id: 'init', method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'fake', version: '1' } } });
    await until(() => mcp.replies.has('init'));
    record('mcp', mcp.replies.get('init'));
    send({ method: 'notifications/initialized' });
    for (const method of ['ping', 'tools/list', 'no/such']) {
      send({ id: method, method });
      await until(() => mcp.replies.has(method));
      record('mcp', mcp.replies.get(method));
    }
  }
  const id = ++calls;
  mcp.send({ id, method: 'tools/call', params: { name, arguments: args } });
  await until(() => mcp.replies.has(id));
  record('tool', { name, ...mcp.replies.get(id) });
}

const filled = (value) => JSON.parse(JSON.stringify(value).replace(/\$user(\d+)/g, (_, n) => users[n]).replaceAll('$root', root));
const hooks = ['PreToolUse', 'PostToolUse', 'PostToolUseFailure', 'PreCompact'];
const steps = launches[launch] ?? [];
for (const step of steps) {
  if (step.user) await until(() => users.length >= step.user);
  if (step.emit) say(filled(step.emit));
  if (step.tool) await tool(step.tool, filled(step.args ?? {}));
  if (step.insert && step.exit === undefined) {
    // Someone writes after what was said so far has been read. The Rust runner takes a message at once.
    await new Promise((resolve) => setTimeout(resolve, 600));
    insert(at('workspace/inbound.db'), step.insert);
  }
  if (step.sleep) await new Promise((resolve) => setTimeout(resolve, step.sleep));
  if (step.hook) {
    const id = `hook-${answers.size}`;
    say({ type: 'control_request', request_id: id, request: { subtype: 'hook_callback', callback_id: `hook_${hooks.indexOf(step.hook)}`, input: filled({ hook_event_name: step.hook, ...step.input }), tool_use_id: 't1' } });
    await until(() => answers.has(id));
    if (step.snapshot) record('state', (await import('./mailbox.mjs')).rows(at('workspace/outbound.db'), 'SELECT id, current_tool, tool_declared_timeout_ms FROM container_state'));
  }
  if (step.exit !== undefined) {
    if (launch >= launches.length - 1) record('done', true);
    if (step.insert) {
      const later = `import { insert } from ${JSON.stringify(new URL('./mailbox.mjs', import.meta.url).href)};
        // Once this process is gone, and after a moment for the runner to see that.
        const gone = () => setTimeout(() => insert(${JSON.stringify(at('workspace/inbound.db'))}, ${JSON.stringify(step.insert)}), 200);
        process.connected ? process.on('disconnect', gone) : gone();`;
      spawn(process.execPath, ['--no-warnings', '--input-type=module', '-e', later], { detached: true, stdio: ['ignore', 'ignore', 'ignore', 'ipc'] });
    }
    process.stderr.write(step.stderr ?? '', () => process.exit(step.exit));
    await new Promise(() => {});
  }
}
if (launch >= launches.length - 1) record('done', true);
await until(() => closed);
process.exit(0);
