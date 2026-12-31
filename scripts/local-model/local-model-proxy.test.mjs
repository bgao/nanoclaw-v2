// Run: node --test scripts/local-model/*.test.mjs
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { prepare, replyFilter, stripReasoning, toolCallFromText } from './local-model-proxy.mjs';

const M = (t) => `<message to="a">${t}</message>`;

test('normal text is unchanged', () => {
  for (const t of ['', 'plain', M('hi') + '\n' + M('there'), '<internal>note</internal>' + M('x'), 'The `[THINK]` and `[/THINK]` markers'])
    assert.equal(stripReasoning(t), t);
});
test('a marked span is removed, with any message quoted in it', () => {
  assert.equal(stripReasoning(M('real') + `[THINK]maybe ${M('draft')}?[/THINK]`), M('real'));
  assert.equal(stripReasoning(`[THINK]a[/THINK]${M('1')}[THINK]b[/THINK]${M('2')}`), M('1') + M('2'));
});
test('a span that never closes is removed to the end', () => {
  assert.equal(stripReasoning(M('real') + `[THINK]hmm ${M('draft')}`), M('real'));
});
test('a span that never opened keeps the leading messages and the answer after it', () => {
  assert.equal(stripReasoning(`${M('1')}\n${M('2')}\n\nI should ${M('draft')} ok[/THINK]`), `${M('1')}\n${M('2')}`);
  assert.equal(stripReasoning(`reasoning ${M('draft')}[/THINK]${M('answer')}`), M('answer'));
});

const sse = (d) => `event: ${d.type}\ndata: ${JSON.stringify(d)}\n\n`;
test('a stream is filtered however it is split, and other blocks pass through', () => {
  const text = M('real ü') + `[THINK]secret ${M('draft')}[/THINK]`;
  const tool = { type: 'content_block_delta', index: 1, delta: { type: 'input_json_delta', partial_json: '{"a":"[THINK]"}' } };
  const input = [
    { type: 'message_start', message: {} },
    { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
    ...[...text].map((c) => ({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: c } })),
    { type: 'content_block_stop', index: 0 },
    { type: 'content_block_start', index: 1, content_block: { type: 'tool_use', id: 't', name: 'n', input: {} } },
    tool,
    { type: 'content_block_stop', index: 1 },
    { type: 'message_stop' },
  ].map(sse).join('');
  for (const size of [1, 7, 100000]) {
    let out = '';
    let stripped = 0;
    const f = replyFilter((s) => { out += s; }, (n) => { stripped += n; });
    for (let i = 0; i < input.length; i += size) f.push(input.slice(i, i + size));
    f.end();
    const events = out.trim().split('\n\n').map((e) => JSON.parse(e.split('\n').find((l) => l.startsWith('data:')).slice(5)));
    assert.equal(events.filter((e) => e.delta?.type === 'text_delta').map((e) => e.delta.text).join(''), M('real ü'));
    assert.ok(!out.includes('secret') && stripped > 0);
    assert.deepEqual(events.find((e) => e.delta?.type === 'input_json_delta'), tool);
    const stop = events.findIndex((e) => e.type === 'content_block_stop');
    assert.equal(events[stop - 1].delta.text, M('real ü'));
    assert.equal(events.at(-1).type, 'message_stop');
  }
});
const file = (type, data) => ({ type, source: { type: 'base64', data } });
const fakeReader = (known = {}) => ({
  asked: [],
  saved: (b) => known[b.source.data] ?? null,
  async read(b) { this.asked.push(b.source.data); if (b.source.data === 'bad') throw new Error('down'); return `text of ${b.source.data}`; },
});
const result = (...content) => ({ role: 'user', content: [{ type: 'tool_result', tool_use_id: 't', content }] });
test('requests lose WebSearch and the changing hash', async () => {
  const r = JSON.parse(await prepare(JSON.stringify({ system: 'cch=abc123;', tools: [{ name: 'WebSearch' }, { name: 'WebFetch' }], messages: [{ role: 'user', content: 'hi' }] }), fakeReader()));
  assert.equal(r.system, 'cch=00000;');
  assert.deepEqual(r.tools, [{ name: 'WebFetch' }]);
  assert.equal(r.messages[0].content, 'hi');
});
test('only new images and PDFs go to Claude, and none reach the model', async () => {
  const reader = fakeReader({ known: 'saved text' });
  const out = await prepare(JSON.stringify({ messages: [
    result(file('image', 'old'), file('image', 'known')),
    { role: 'assistant', content: [{ type: 'text', text: 'ok' }] },
    result(file('image', 'new'), file('image', 'bad')),
    { role: 'user', content: [file('document', 'pdf')] },
  ] }), reader);
  assert.deepEqual(reader.asked.sort(), ['bad', 'new', 'pdf']);
  assert.doesNotMatch(out, /"type":"(image|document)"/);
  const m = JSON.parse(out).messages;
  assert.match(m[0].content[0].content[0].text, /earlier image/);
  assert.match(m[0].content[0].content[1].text, /saved text/);
  assert.match(m[2].content[0].content[0].text, /text of new/);
  assert.match(m[2].content[0].content[1].text, /could not be read/);
  assert.match(m[3].content[0].text, /PDF[^]*text of pdf/);
});
test('a model with its own image reader gets the images; PDFs still go to Claude', async () => {
  const reader = fakeReader();
  const out = await prepare(JSON.stringify({ messages: [
    result(file('image', 'old')),
    { role: 'assistant', content: [{ type: 'text', text: 'ok' }] },
    { role: 'user', content: [file('image', 'new'), file('document', 'pdf')] },
  ] }), reader, true);
  assert.deepEqual(reader.asked, ['pdf']);
  const m = JSON.parse(out).messages;
  assert.deepEqual(m[0].content[0].content[0], file('image', 'old'));
  assert.deepEqual(m[2].content[0], file('image', 'new'));
  assert.match(m[2].content[1].text, /PDF[^]*text of pdf/);
});
test('a leaked answer that repeats a message keeps it once; other repeats are left alone', () => {
  const leak = '[THINK]should I send it? yes[/THINK]';
  assert.equal(stripReasoning(`${M('\n{"a":1}\n')}${leak}\n${M('{"a":1}')}`).match(/<message/g).length, 1);
  assert.equal(stripReasoning(`${M('one')}${leak}${M('two')}`), M('one') + M('two'));
  assert.equal(stripReasoning(`${M('one')}${leak}<message to="b">one</message>`), `${M('one')}<message to="b">one</message>`);
  assert.equal(stripReasoning(M('hip') + M('hip')), M('hip') + M('hip')); // asked for, nothing leaked
});
test('a queued reaction tells the model how to finish without a message', async () => {
  const say = async (text) => JSON.parse(await prepare(JSON.stringify({ messages: [result({ type: 'text', text })] }), fakeReader())).messages[0].content[0].content[0].text;
  assert.match(await say('Reaction queued for #2'), /^Reaction queued for #2\. .*<internal>done<\/internal>/);
  assert.equal(await say('Message #2 not found'), 'Message #2 not found');
});

// Run a whole reply (one text block of `text`) through the filter with the given offered
// tools, in one-character chunks (the worst case for streaming), and return the events it
// emitted and the names of any text tool calls it ran.
const runStream = (text, tools, after = 0) => {
  const input = [
    { type: 'message_start', message: { usage: { input_tokens: 5, output_tokens: 0 } } },
    { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
    ...[...text].map((c) => ({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text: c } })),
    { type: 'content_block_stop', index: 0 },
    { type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 3 } },
    { type: 'message_stop' },
  ].map(sse).join('');
  let out = '';
  const names = [];
  const f = replyFilter((s) => { out += s; }, () => {}, after, new Set(tools), (n) => names.push(n));
  for (let i = 0; i < input.length; i += 1) f.push(input[i]);
  f.end();
  const events = out.trim().split('\n\n').map((e) => JSON.parse(e.split('\n').find((l) => l.startsWith('data:')).slice(5)));
  const text_deltas = events.filter((e) => e.delta?.type === 'text_delta').map((e) => e.delta.text).join('');
  const toolUse = events.find((e) => e.type === 'content_block_start' && e.content_block?.type === 'tool_use');
  const stopReason = events.find((e) => e.type === 'message_delta')?.delta?.stop_reason;
  return { events, names, text_deltas, toolUse, stopReason };
};

test('toolCallFromText recognises only a whole-block call for an offered tool', () => {
  const tools = new Set(['Bash', 'mcp__gmail__send_message']);
  assert.deepEqual(toolCallFromText('Bash[ARGS]{"command":"echo hi"}', tools), { mode: 'tool', name: 'Bash', input: { command: 'echo hi' } });
  assert.deepEqual(toolCallFromText('  mcp__gmail__send_message[ARGS]{"to":"a"}', tools), { mode: 'tool', name: 'mcp__gmail__send_message', input: { to: 'a' } });
  assert.equal(toolCallFromText('Bash[ARGS]{"command":"x"}', new Set()).mode, 'text'); // not offered
  assert.equal(toolCallFromText('Bash[ARGS][1,2]', tools).mode, 'text'); // input is not an object
  assert.equal(toolCallFromText('Let me run Bash[ARGS]{}', tools).mode, 'text'); // not the whole block
  assert.equal(toolCallFromText('Bash[ARGS]{"a":1} and then done', tools).mode, 'maybe'); // trailing text: never completes as a call
  assert.equal(toolCallFromText('Read the file I sent', tools).mode, 'text');
  for (const partial of ['', '  ', 'Bas', 'Bash', 'Bash[AR', 'Bash[ARGS]', 'Bash[ARGS]{"command"'])
    assert.equal(toolCallFromText(partial, tools).mode, 'maybe', partial); // still arriving
});
test('a whole-block tool call written as text is run instead of delivered', () => {
  const { names, text_deltas, toolUse, events, stopReason } = runStream('Bash[ARGS]{"command":"echo hi","run_in_background":true}', ['Bash', 'Read']);
  assert.deepEqual(names, ['Bash']);
  assert.equal(toolUse.content_block.name, 'Bash');
  assert.match(toolUse.content_block.id, /^toolu_/);
  assert.deepEqual(JSON.parse(events.find((e) => e.delta?.type === 'input_json_delta').delta.partial_json), { command: 'echo hi', run_in_background: true });
  assert.equal(text_deltas, ''); // nothing delivered as a dead line of text
  assert.equal(stopReason, 'tool_use'); // the turn ends in the tool, so the agent runs it and continues
  assert.deepEqual(events.filter((e) => e.type === 'content_block_stop').map((e) => e.index), [0]);
  assert.equal(events.at(-1).type, 'message_stop');
});
test('a text tool call is also run on the non-streamed continuation of a start-up reply', () => {
  const { names, toolUse, stopReason } = runStream('Read[ARGS]{"file_path":"/workspace/agent/out.txt"}', ['Read'], 1);
  assert.deepEqual(names, ['Read']);
  assert.equal(toolUse.index, 1); // shifted past the block the start-up notice already sent
  assert.equal(stopReason, 'tool_use');
});
test('prose, a malformed call, an unoffered tool and a trailing-text call all stay text', () => {
  for (const [text, tools] of [
    ['Read the file I sent', ['Read']],
    ['Bash[ARGS]{"command": "oops"', ['Bash']], // JSON never closes
    ['Bash[ARGS]{"command":"x"}', ['Read']], // Bash not offered
    ['Bash[ARGS]{"command":"x"} and then done', ['Bash']], // more than just the call
  ]) {
    const { names, text_deltas, toolUse, stopReason } = runStream(text, tools);
    assert.deepEqual(names, [], text);
    assert.equal(toolUse, undefined, text);
    assert.equal(text_deltas, text, text);
    assert.equal(stopReason, 'end_turn', text);
  }
});
