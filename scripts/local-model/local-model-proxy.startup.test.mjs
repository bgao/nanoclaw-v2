// Run: node --test scripts/local-model/*.test.mjs
import assert from 'node:assert/strict';
import http from 'node:http';
import { after, test as run } from 'node:test';

const test = (name, fn) => run(name, { timeout: 5000 }, fn);

const MODEL_PORT = 18089;
Object.assign(process.env, { MODEL_PORT, STARTUP_WAIT_MS: 1500, STARTUP_POLL_MS: 50 });
const { forward } = await import('./local-model-proxy.mjs');
const proxy = http.createServer(forward);
await new Promise((r) => proxy.listen(0, '127.0.0.1', r));
after(() => proxy.close());

const sse = (d) => `event: ${d.type}\ndata: ${JSON.stringify(d)}\n\n`;
const ANSWER = [
  { type: 'message_start', message: { id: 'm', role: 'assistant', content: [], usage: { input_tokens: 42, output_tokens: 0 } } },
  { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
  { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: '<message to="a">Paris</message>' } },
  { type: 'content_block_stop', index: 0 },
  { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 7 } },
  { type: 'message_stop' },
];
/** A model server that reports "loading" for `ms`, then answers. */
async function model(ms) {
  const from = Date.now();
  const s = http.createServer((req, res) => {
    req.resume();
    if (Date.now() - from < ms) return res.writeHead(503).end('{"error":{"message":"Loading model"}}');
    if (req.url === '/health') return res.end('{"status":"ok"}');
    res.writeHead(200, { 'content-type': 'text/event-stream' }).end(ANSWER.map(sse).join(''));
  });
  await new Promise((r) => s.listen(MODEL_PORT, '127.0.0.1', r));
  return s;
}
// As Claude Code sends it: reminders before the message, and a system note after it.
const chat = (id) => [
  { role: 'user', content: [
    { type: 'text', text: '<system-reminder>\nReply to `<message from="name">`.\n</system-reminder>' },
    { type: 'text', text: `<context timezone="UTC" />\n<message id="${id}" from="a" sender="A" time="now">Capital of France?</message>` },
  ] },
  { role: 'system', content: [{ type: 'text', text: 'SessionStart hook success: ## Memory' }] },
];
async function ask(messages) {
  const res = await fetch(`http://127.0.0.1:${proxy.address().port}/v1/messages`, { method: 'POST', body: JSON.stringify({ model: 'x', stream: true, messages }) });
  const raw = await res.text();
  const events = res.status === 200 ? raw.trim().split('\n\n').map((e) => JSON.parse(e.split('\n').find((l) => l.startsWith('data:')).slice(5))) : [];
  const text = [];
  for (const e of events) if (e.delta?.type === 'text_delta') text[e.index] = (text[e.index] ?? '') + e.delta.text;
  return { status: res.status, events, text };
}

test('while the model loads, a chat gets a notice and then the answer in one reply', async () => {
  const s = await model(400);
  const { events, text } = await ask(chat(1));
  s.close();
  assert.match(text[0], /^<message to="a">I'm still starting up/);
  assert.equal(text[1], '<message to="a">Paris</message>');
  assert.equal(events.filter((e) => e.type === 'message_start').length, 1);
  assert.equal(events.filter((e) => e.type === 'message_stop').length, 1);
  assert.deepEqual(events.filter((e) => e.type === 'content_block_stop').map((e) => e.index), [0, 1]);
  assert.deepEqual(events.find((e) => e.type === 'message_delta').usage, { input_tokens: 42, output_tokens: 7 });
});
test('no notice when the model is ready', async () => {
  const s = await model(0);
  const { text } = await ask(chat(2));
  s.close();
  assert.deepEqual(text, ['<message to="a">Paris</message>']);
});
test('scheduled tasks and later steps of a turn wait without a notice', async () => {
  for (const messages of [
    [{ role: 'user', content: '<task time="now">check mail</task>' }],
    [...chat(3), { role: 'assistant', content: 'x' }, { role: 'user', content: [{ type: 'tool_result', tool_use_id: 't', content: '<message id="9" from="a">quoted</message>' }] }],
  ]) {
    const s = await model(200);
    const { text } = await ask(messages);
    s.close();
    assert.deepEqual(text, ['<message to="a">Paris</message>']);
  }
});
test('a connection check is not held', async () => {
  const t0 = Date.now();
  await fetch(`http://127.0.0.1:${proxy.address().port}/api/hello`, { method: 'HEAD' });
  assert.ok(Date.now() - t0 < 500);
});
test('a retry of the same message does not repeat the notice', async () => {
  const s = await model(400);
  const [one, two] = await Promise.all([ask(chat(4)), ask(chat(4))]);
  s.close();
  assert.equal([...one.text, ...two.text].filter((t) => /starting up/.test(t)).length, 1);
});
test('if the model never starts, the chat is told and a task gets an error', async () => {
  const { text, events } = await ask(chat(5));
  assert.match(text[0], /starting up/);
  assert.match(text[1], /^<message to="a">.*could not start/);
  assert.equal(events.at(-1).type, 'message_stop');
  assert.equal((await ask([{ role: 'user', content: '<task>x</task>' }])).status, 503);
});
