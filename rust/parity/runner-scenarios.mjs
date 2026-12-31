/** What the two agent runners are put through. See `fake-claude.mjs` for the steps. */
const said = (text) => ({ emit: { type: 'assistant', message: { content: [{ type: 'text', text }] } } });
const to = (name, text) => `<message to="${name}">${text}</message>`;
const result = (text, more = {}) => ({ emit: { type: 'result', subtype: 'success', is_error: false, result: text, ...more } });
const failed = (more) => ({ emit: { type: 'result', subtype: 'success', is_error: true, ...more } });
const init = (id = 's1') => ({ emit: { type: 'system', subtype: 'init', session_id: id } });
const user = (n) => ({ user: n });
const system = (subtype, more) => ({ emit: { type: 'system', subtype, ...more } });
const START = [user(1), init()];
const hello = { id: 'in-1', text: 'Hello & <welcome>', thread: 'T1' };

const destinations = [
  { name: 'team', label: 'The Team', channel: 'slack', platform: 'C1' },
  { name: 'bo', channel: 'telegram', platform: 'tg:9' },
  { name: 'helper', agent: 'ag-2' },
];
const routing = ['slack', 'C1', null];
const base = { destinations, routing };
const transcript = (started) => [
  { type: 'user', uuid: 'u1', parentUuid: null, timestamp: started, message: { role: 'user', content: 'What is up?' } },
  { type: 'assistant', uuid: 'a1', parentUuid: 'u1', message: { role: 'assistant', content: [{ type: 'text', text: 'All good.' }, { type: 'tool_use', name: 'x' }] } },
  { type: 'user', uuid: 'u2', parentUuid: 'a1', message: { role: 'user', content: [{ type: 'text', text: 'And now?' }] } },
  { type: 'assistant', uuid: 'a2', parentUuid: 'u2', message: { role: 'assistant', content: [{ type: 'text', text: 'Refused.' }] } },
];
const jsonl = (rows) => rows.map((row) => JSON.stringify(row)).join('\n') + '\n';
const TRANSCRIPT = 'home/.claude/projects/-workspace-agent/s0.jsonl';
const resumed = { ...base, state: { 'continuation:claude': 's0' }, files: { [TRANSCRIPT]: jsonl(transcript(new Date().toISOString())) } };

export const scenarios = {
  'answers, then a follow-up in another thread': {
    ...base,
    messages: [hello],
    launches: [[...START, said('thinking'), said(to('team', 'Hi')), said(to('team', 'Hi')), result(to('team', 'Hi'), { user_message_uuids: ['$user0'] }),
      { insert: [{ id: 'in-2', text: 'More', thread: 'T2' }] }, user(2), said(`${to('team', 'Sure')} and ${to('bo', 'FYI')} ${to('nobody', 'x')}`), result(to('bo', 'FYI'), { user_message_uuids: ['$user1'] })]],
  },
  'follow-ups folded into a turn': {
    ...base,
    messages: [hello],
    launches: [[...START, { insert: [{ id: 'in-2', text: 'Also', thread: 'T2' }] }, user(2), { insert: [{ id: 'in-3', text: 'And', thread: 'T3' }, { id: 'in-4', text: 'context', trigger: 0 }] }, user(3),
      said(to('team', 'Both')), result('', { user_message_uuids: ['$user0', '$user1'] }), said(to('team', 'Third')), result('done', { user_message_uuids: ['$user2'] })]],
  },
  'follow-ups without ids in the results': {
    ...base,
    messages: [hello],
    launches: [[...START, { insert: [{ id: 'in-2', text: 'Also', thread: 'T2' }] }, user(2), said(to('team', 'One')), result(''), said(to('team', 'Two')), result('')]],
  },
  'nudges for an unwrapped answer once': {
    ...base,
    messages: [hello],
    launches: [[...START, said('Plain answer'), result('Plain answer'), user(2), said('Still plain'), result('Still plain')]],
  },
  'quotes what was sent when it nudges': {
    ...base,
    messages: [hello],
    launches: [[...START, { tool: 'send_message', args: { to: 'team', text: 'On it "now" ' } }, { tool: 'add_reaction', args: { messageId: 2, emoji: 'eyes' } }, { tool: 'send_message', args: { to: 'helper', text: 'x'.repeat(250) } },
      { tool: 'send_message', args: { to: 'bo', text: 'four' } }, said('The <answer> & more'), result(`The <answer> & more ${'😀'.repeat(210)}`), user(2), said(`${to('team', 'On it "now"')}${to('team', 'The answer')}`), result(`${to('team', 'The answer')}`)]],
  },
  'nudges for an empty answer': {
    ...base,
    messages: [hello],
    launches: [[...START, result(''), user(2), said('<internal>no reply needed</internal>'), result('<internal>no reply needed</internal>')]],
  },
  'asks again for a block that did not stream': {
    ...base,
    messages: [hello],
    launches: [[...START, result(to('team', 'Unstreamed')), user(2), said(to('team', 'Unstreamed')), result(to('team', 'Unstreamed'))]],
  },
  'a delegation is no reply': {
    ...base,
    messages: [hello],
    launches: [[...START, said(to('helper', 'Do this')), result('I asked the helper'), user(2), said('<internal>done</internal>'), result('<internal>done</internal>')]],
  },
  'answers another agent': {
    ...base,
    messages: [{ id: 'in-1', channel: 'agent', platform: 'ag-2', text: 'Please' }],
    launches: [[...START, said(to('helper', 'Here')), result('Sent it')]],
  },
  'blocks split over several messages': {
    ...base,
    messages: [hello],
    launches: [[...START, said('a <mess'), said('age to="team">part one'), said(' part two</message> then <internal>draft '), said(to('team', 'never')), said('</internal>'), said(to('team', '  ')),
      said(`${to('team', 'bye</invoke>\n')}<INTERNAL x="1">${to('bo', 'secret')}</INTERNAL>`), result('end <message to="team">open')]],
  },
  'failures with a notice': {
    ...base,
    messages: [hello],
    launches: [[...START, { insert: [{ id: 'in-2', text: 'Also', thread: 'T2' }] }, user(2), failed({ result: ' Credit balance is too low ', user_message_uuids: ['$user0', '$user1'] }),
      { insert: [{ id: 'in-3', text: 'Again', thread: 'T3' }] }, user(3), failed({ subtype: 'error_during_execution', errors: ['first', 'second'] }),
      { insert: [{ id: 'in-4', text: 'Again', thread: 'T4' }] }, user(4), said(to('team', 'partial')), failed({ result: 'API Error: raw stuff' })]],
  },
  'a crash tells everyone who waits': {
    ...base,
    messages: [hello],
    launches: [[...START, { insert: [{ id: 'in-2', text: 'Also', thread: 'T2' }] }, user(2), said(to('team', 'partial')), { insert: [{ id: 'in-3', text: 'Also', thread: 'T2' }] }, user(3), { exit: 3, stderr: 'Boom\nat line 1' }]],
  },
  'a failure notice from another agent gets none back': {
    ...base,
    messages: [{ id: 'in-1', channel: 'agent', platform: 'ag-2', content: { text: '/clear failed', failureNotice: true } }],
    launches: [[...START, { exit: 1 }]],
  },
  'an error result, then an exit': {
    ...resumed,
    messages: [hello],
    launches: [[user(1), failed({ subtype: 'error_during_execution', errors: ['No conversation found with session ID: s0'] }), { insert: [{ id: 'in-2', text: 'Again' }] }, { exit: 1 }],
      [...START, said(to('team', 'Hi')), result('')]],
  },
  'an old session is left behind': {
    ...resumed,
    files: { [TRANSCRIPT]: jsonl(transcript('2026-03-01T10:00:00.000Z')) },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
  'clears the session': {
    ...resumed,
    messages: [{ id: 'in-1', text: '/clear', thread: 'T1' }, { id: 'in-2', text: 'Fresh', thread: 'T2' }],
    launches: [[...START, said(to('team', 'New')), result(to('team', 'New')), { insert: [{ id: 'in-3', text: ' /CLEAR@bot now', thread: 'T3' }, { id: 'in-4', text: 'Next', thread: 'T4' }] }, { sleep: 10_000 }],
      [user(1), init('s2'), said(to('team', 'Next')), result('')]],
  },
  'native commands get a query of their own': {
    ...base,
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result(''), { insert: [{ id: 'in-2', text: 'before' }, { id: 'in-3', text: '/compact keep all' }, { id: 'in-4', text: 'after' }] }, { sleep: 10_000 }],
      [...START, system('compact_boundary', { compact_metadata: { pre_tokens: 123456 } }), said(to('team', 'Done')), result('')]],
  },
  'context rides along': {
    ...base,
    messages: [{ id: 'in-1', text: 'chatter', trigger: 0, thread: 'T9' }, { id: 'in-2', text: 'Hey', thread: 'T2', content: { sender: 'Ann', text: 'Hey', replyTo: { id: '7', sender: 'Bob', text: 'q "x"' }, attachments: [{ name: 'a.png', type: 'image', localPath: 'inbox/a.png' }], links: [{ url: 'https://x.y/?a&b' }] } },
      { id: 'in-3', kind: 'webhook', content: { source: 'gh', event: 'push', payload: { a: '<b>' } } }, { id: 'in-4', kind: 'system', content: { action: 'x', status: 'ok', result: [1] } }],
    launches: [[...START, said(to('team', 'Hey')), result('')]],
  },
  'a task run': {
    ...base,
    routing: ['slack', 'C1', 'system:tasks:greet'],
    messages: [
      { id: 't-1', kind: 'task', platform: null, channel: null, content: { prompt: 'Say hi <b>', script: 'echo noise; echo \'{"wakeAgent":true,"data":{"n":1}}\'', scheduleTimezone: 'Asia/Tokyo' }, due: '2026-03-04T05:00:00.000Z' },
      { id: 't-2', kind: 'task', content: { prompt: 'Never', script: 'echo \'{"wakeAgent":false}\'' } },
      { id: 't-3', kind: 'task', content: { prompt: 'Broken', script: 'exit 3' } },
    ],
    launches: [[...START, said(to('team', 'ignored')), result(`Did it. ${to('team', 'Lost  one')}\n\n<internal>x</internal> end`), user(2), result('Second summary')]],
  },
  'a failed task run': {
    ...base,
    routing: [null, null, 'system:tasks:greet'],
    messages: [{ id: 't-1', kind: 'task', content: { prompt: 'Go' } }],
    launches: [[...START, failed({ result: 'partly', errors: ['quota'] })]],
  },
  'a script holds back a follow-up task': {
    ...base,
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result(''), { insert: [{ id: 't-1', kind: 'task', content: { prompt: 'Never', script: 'echo \'{"wakeAgent":false}\'' } }] }, { sleep: 1500 },
      { insert: [{ id: 'in-5', text: 'last' }] }, user(2), result(to('team', 'x'))]],
  },
  hooks: {
    ...resumed,
    messages: [hello],
    launches: [[user(1), init('s0'), { hook: 'PreToolUse', input: { tool_name: 'Bash', tool_input: { timeout: 60000 } }, snapshot: true }, { hook: 'PostToolUse', input: { tool_name: 'Bash' }, snapshot: true },
      { hook: 'PreToolUse', input: { tool_name: 'AskUserQuestion' }, snapshot: true }, { hook: 'PreToolUse', input: { tool_name: 'Read', tool_input: {} }, snapshot: true }, { hook: 'PostToolUseFailure', input: {} , snapshot: true},
      { hook: 'PreCompact', input: { transcript_path: `$root/${TRANSCRIPT}`, session_id: 's0' } }, { hook: 'PreCompact', input: { transcript_path: '/nowhere.jsonl', session_id: 's0' } }, said(to('team', 'Hi')), result('')]],
  },
  'a refused turn is taken back': {
    ...resumed,
    messages: [hello],
    launches: [[user(1), init('s0'), system('model_refusal_no_fallback', { api_refusal_category: 'cyber', refused_user_message_uuid: 'u2' }), result('I cannot'), { insert: [{ id: 'in-2', text: 'Other' }] }],
      [user(1), init('s2'), said(to('team', 'Fine')), result('')]],
  },
  'a rewind that is refused starts fresh': {
    ...resumed,
    messages: [hello],
    launches: [[user(1), init('s0'), system('model_refusal_no_fallback', { refused_user_message_uuid: 'u2' }), failed({ result: 'x' }), { insert: [{ id: 'in-2', text: 'Other' }] }],
      [user(1), init('s0'), system('model_refusal_no_fallback', { refused_user_message_uuid: 'u2' }), failed({ result: 'x' }), { insert: [{ id: 'in-3', text: 'Third' }] }],
      [user(1), init('s3'), said(to('team', 'Fine')), result('')]],
  },
  'the fallback model answers': {
    ...base,
    config: { model: 'opus' },
    messages: [hello],
    launches: [[...START, system('model_refusal_fallback', { fallback_model: 'sonnet', scope: 'local' }), system('model_refusal_fallback', { fallback_model: 'sonnet', api_refusal_category: 'x' }), said(to('team', 'Hi')), result('')]],
  },
  'limits, retries and progress': {
    ...base,
    messages: [hello],
    launches: [[...START, { emit: { type: 'stream_event', event: {} } }, system('api_retry', {}), system('task_notification', { summary: 'half way' }), system('task_notification', {}),
      { emit: { type: 'rate_limit_event', rate_limit_info: { status: 'allowed_warning', utilization: 0.876, rateLimitType: 'five_hour' } } }, { emit: { type: 'rate_limit_event', rate_limit_info: { status: 'allowed' } } },
      { emit: { type: 'rate_limit_event', rate_limit_info: { status: 'rejected', rateLimitType: 'seven_day', resetsAt: 1772600000 } } }, { emit: { type: 'rate_limit_event', rate_limit_info: { status: 'rejected', errorCode: 'credits_required' } } },
      failed({ result: 'Not logged in · Please run /login' })]],
  },
  tools: {
    ...base,
    files: { 'workspace/agent/report.txt': 'numbers' },
    messages: [hello],
    launches: [[...START,
      ...[
        ['send_message', {}], ['send_message', { to: 'team' }], ['send_message', { to: 'nobody', text: 'x' }], ['send_message', { to: 'bo', text: 'x' }],
        ['send_file', { to: 'team', path: 'report.txt', text: 'see' }], ['send_file', { to: 'helper', path: '$root/workspace/agent/report.txt', filename: 'r.txt' }], ['send_file', { to: 'team', path: 'none' }], ['send_file', { to: 'team' }], ['send_file', { path: 'x' }],
        ['edit_message', { messageId: 3, text: 'new' }], ['edit_message', { messageId: 99, text: 'new' }], ['edit_message', { messageId: 0, text: 'new' }], ['add_reaction', { messageId: '2', emoji: 'heart' }], ['add_reaction', { messageId: 2 }],
        ['ask_user_question', { title: 'T' }], ['ask_user_question', { title: 'T', question: 'q'.repeat(2000), options: ['a'] }], ['ask_user_question', { title: 'Go?', question: 'Now?', options: ['Yes', { label: 'No', value: 'n' }], timeout: 1.5 }],
        ['send_card', {}], ['send_card', { card: { title: 'Hi', actions: [{ label: 'Go', url: 'https://de.wikipedia.org/wiki/München' }, { label: '', url: 'https://x.y' }, { label: 'x', url: '#' }, null, { label: 'S', url: 'HTTP://x.y/a b' }], children: ['a', { type: 'Divider' }] }, fallbackText: 'f' }], ['send_card', { card: { title: 'T', children: [{ type: 'Table', props: {} }, { type: 'Nope' }] } }], ['send_card', { card: { title: 'plain' } }],
        ['create_agent', {}], ['create_agent', { name: 'Ann', instructions: 'be', template: 'a/b' }], ['create_agent', { name: 'Ann' }],
        ['install_packages', {}], ['install_packages', { apt: ['curl', 'git'], npm: ['@a/b'], reason: 'why' }], ['install_packages', { apt: ['Bad!'] }], ['install_packages', { npm: ['a@1'] }], ['install_packages', { apt: Array(21).fill('a') }],
        ['add_mcp_server', {}], ['add_mcp_server', { name: 'a b' }], ['add_mcp_server', { name: 'x' }], ['add_mcp_server', { name: 'x', command: 'npx', url: 'https://x.y' }], ['add_mcp_server', { name: 'x', command: 'npx', args: ['-y'], env: { A: 'b' } }], ['add_mcp_server', { name: 'x', command: 'npx' }],
        ['add_mcp_server', { name: 'x', command: 'npx', env: { '1A': 'b' } }], ['add_mcp_server', { name: 'x', url: ' https://x.y/mcp?a=1 ' }], ['add_mcp_server', { name: 'x', url: 'http://x.y/' }], ['add_mcp_server', { name: 'x', url: 'http://localhost:3/' }], ['add_mcp_server', { name: 'x', url: 'nope' }],
        ['no_such_tool', {}],
      ].map(([tool, args]) => ({ tool, args })),
      result('<internal>done</internal>')]],
  },
  'history and events of other kinds': {
    ...base,
    messages: [
      { id: 'e-1', content: { sender: 'Ann', text: 'Earlier <1>', echo: { surface: 'dm-timeline' } }, trigger: 0 },
      { id: 'e-2', content: { self: true, text: 'Mine', echo: { surface: 'channel-timeline' } }, trigger: 0 },
      { id: 'e-3', content: { text: 'Elsewhere', echo: { surface: 'dm', label: 'A & B' } }, trigger: 0 },
      { id: 'e-4', content: { echo: {}, block: { tag: 'open-threads', about: 'the "chat"', lines: [{ sender: 'Cy', time: '2026-03-04T01:02:03.000Z', text: 'a < b' }, { self: true, text: 'me' }, {}] } }, trigger: 0 },
      { id: 'e-5', content: { echo: {}, text: 'bad tag', block: { tag: 'Message', lines: [] } }, trigger: 0 },
      { id: 's-1', kind: 'system', content: { action: 'create_agent', status: 'ok', result: { name: 'x', note: '</system_response>' } } },
      { id: 's-2', kind: 'system', content: {} },
      hello,
    ],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
  'trusts the gateway in the browser': {
    ...base,
    files: { 'app/ca.pem': '# two\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\nx\n-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n' },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
  'cannot trust the gateway in the browser': {
    ...base,
    files: { 'app/ca.pem': '-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n' },
    programs: { certutil: [{}, { code: 1 }] },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
  'settings that are not a file': {
    ...base,
    links: { 'home/.claude/settings.json': '/etc/hostname' },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
  'memory that outgrew its budget': {
    ...base,
    files: { 'workspace/agent/memory/index.md': '# Index\n' + 'line of memory\n'.repeat(900), 'workspace/agent/instructions.prepend.md': 'x'.repeat(13_000) },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result(''), { insert: [{ id: 'in-2', text: 'Again' }] }, user(2), said(to('team', 'Hi')), result('')]],
  },
  'instructions that outgrew their budget': {
    ...base,
    files: { 'workspace/agent/instructions.prepend.md': 'x'.repeat(13_000) },
    programs: { ncl: [{ code: 1 }] },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
  'uploads a trace': {
    ...resumed,
    programs: { curl: [{ out: '{"name":"ann"}\n200' }, { code: 22 }, {}] },
    messages: [{ id: 'in-1', text: '/upload-trace', thread: 'T1' }],
    launches: [],
  },
  'uploads a trace, too large': {
    ...resumed,
    programs: { curl: [{ out: '{"name":"ann"}\n200' }, {}, { code: 22 }] },
    messages: [{ id: 'in-1', text: '/upload-trace' }],
    launches: [],
  },
  'uploads a trace without a token': {
    ...resumed,
    programs: { curl: [{ out: '{"secret_url":"https://gw/add?path=/api/whoami&x=1"}\n401' }] },
    messages: [{ id: 'in-1', text: '/upload-trace' }],
    launches: [],
  },
  'uploads a trace, connecting an app': {
    ...resumed,
    programs: { curl: [{ out: '{"manage_url":"https://gw/manage"}\n403' }] },
    messages: [{ id: 'in-1', text: '/upload-trace' }],
    launches: [],
  },
  'has no trace to upload': {
    ...base,
    messages: [{ id: 'in-1', text: '/upload-trace' }],
    launches: [],
  },
  configuration: {
    ...base,
    config: { assistantName: 'Nano "Q"', model: 'opus', effort: 'high', speed: 'fast', mcpServers: {
      web: { type: 'http', url: 'https://x.y', headers: { A: 'b' }, instructions: 'use it' }, 'my.tool': { command: 'node', args: ['s.js'], env: { K: 'v' } },
      plug: { command: '${PLUGIN_ROOT}/run', args: ['${PLUGIN_DATA}/d'], env: { P: '${PLUGIN_ROOT}' }, cwd: './sub', pluginRoot: '/workspace/agent/plugins/plug' } } },
    files: {
      'workspace/extra/docs/a.txt': 'a', 'workspace/extra/file.txt': 'f',
      'home/.claude/settings.json': '{"env":{"A":"1"},"hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"bun /app/src/memory-hook.ts"},{"type":"command","command":"mine"}]}]}}',
    },
    messages: [hello],
    launches: [[...START, said(to('team', 'Hi')), result('')]],
  },
};

/** `ncl` in the container: arguments, stdin, and the frame the host answers with (none: no answer needed). */
const memory = (index, definition) => ({
  'workspace/agent/memory/index.md': `# Index 😀\n${'remember é this\n'.repeat(index / 16)}`,
  'workspace/agent/memory/system/definition.md': `# How\n${'a rule\n'.repeat(definition / 7)}`,
});
const data = [{ id: 'ag-1', name: '漢字', at: '2026-07-05T14:30:00.000Z', n: null }, { id: 'ag-22', name: 'b', at: 'x', n: 2.5 }];
export const commands = [
  { args: [] },
  { args: ['-h'] },
  { args: ['--json'] },
  { args: ['groups', 'list'], frame: { ok: true, data } },
  { args: ['groups', 'list', '--json', '--limit', '3', '--all'], frame: { ok: true, data } },
  { args: ['groups', 'get', 'x'], frame: { ok: true, data: data[0] } },
  { args: ['groups', 'get', 'x'], frame: { ok: true, data: [{ a: [1] }] } },
  { args: ['tasks', 'list'], frame: { ok: true, data: [], human: 'No tasks.' } },
  { args: ['tasks', 'list'], frame: { ok: true, data: [] } },
  { args: ['tasks', 'list'], frame: { ok: true, data: null } },
  { args: ['tasks', 'list'], frame: { ok: true, data: 'text' } },
  { args: ['tasks', 'x'], frame: { ok: false, error: { code: 'not-found', message: 'no such' } } },
  { args: ['tasks', 'x', '--json'], frame: { ok: false, error: { code: 'not-found', message: 'no such' } } },
  { args: ['tasks', 'create', '--name', 'n', '--stdin-json'], input: '{"prompt":"a\\nb"}', frame: { ok: true, data: { done: true } } },
  { args: ['tasks', 'create', '--stdin-json'], input: '[1]' },
  ...['startup', 'clear', 'compact', 'resume', 'other'].map((source) => ({ program: 'memory-hook', args: [], input: JSON.stringify({ source }), files: memory(500, 100) })),
  { program: 'memory-hook', args: [], input: 'nonsense', files: memory(500, 100) },
  { program: 'memory-hook', args: [], input: '{"source":"startup"}' },
  { program: 'memory-hook', args: [], input: '{"source":"startup"}', files: memory(20_000, 100) },
  { program: 'memory-hook', args: [], input: '{"source":"startup"}', files: memory(9_000, 9_000) },
  { program: 'memory-hook', args: ['workspace/agent', '3000'], input: '{"source":"startup"}', files: memory(9_000, 9_000) },
  { program: 'memory-hook', args: ['workspace/agent', 'x'], input: '{"source":"startup"}', files: memory(100, 9_000) },
];
