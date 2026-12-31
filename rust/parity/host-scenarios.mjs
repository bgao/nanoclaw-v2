/** What people and agents do in `host.mjs`. */
import fs from 'node:fs';
import path from 'node:path';

const script = (...steps) => `@@${JSON.stringify(steps)}`;
const out = (content, row = {}) => ({ out: { content, ...row } });
const cli = (command, args = {}) => ({ cli: { command, args } });
const system = (action, payload) => out({ action, ...payload }, { kind: 'system', platform_id: '', channel_type: '', thread_id: '' });

/** An owner, an agent and the chat the two have. */
async function start(w, { name = 'Pal', folder = 'pal', chat = 'dm-boss', scope } = {}) {
  await w.ncl('users-create', { id: 'threaded:boss', kind: 'threaded', display_name: 'Boss' });
  await w.ncl('roles-grant', { user: 'threaded:boss', role: 'owner' });
  const agent = await w.ncl('groups-create', { name, folder });
  if (scope) await w.ncl('groups-config-update', { id: agent.id, cli_scope: scope });
  await w.ncl('messaging-groups-create', { channel_type: 'threaded', platform_id: chat, name: 'Boss' });
  await w.ncl('wirings-create', { channel_type: 'threaded', platform_id: chat, agent_group: folder });
  return agent;
}
const say = (w, text, more) => w.message('threaded', 'dm-boss', text, { user: 'boss', ...more });
/** The newest card that asks something, and its answer. */
async function answer(w, value, { user = 'boss', key = 'threaded', nth = -1 } = {}) {
  const cards = w.calls().filter(([, method, , , message]) => method === 'deliver' && message.content?.type === 'ask_question');
  const card = cards.at(nth);
  if (!card) return w.note('no card to answer', value);
  const choice = typeof value === 'function' ? value(card[4].content.options) : value;
  await w.platform(card[0], 'onAction', card[4].content.questionId, choice, user, { platformId: card[2], threadId: card[3], messageId: 'pm-1' });
  await w.settle();
}
const label = (text) => (options) => options.find((option) => option.label.includes(text))?.value ?? `no option ${text}`;

const RESOURCES = ['groups', 'messaging-groups', 'wirings', 'users', 'roles', 'members', 'destinations', 'policies', 'user-dms', 'dropped-messages', 'approvals', 'sessions', 'tasks', 'templates'];

const SCHEMA = 'https://agent-plugins.org/schemas/1.0.0';
const template = (folder, { price = '9', skill = 'Hi', crm = 'npx', more = {} } = {}) => Object.fromEntries(Object.entries({
  'plugin.json': JSON.stringify({ $schema: `${SCHEMA}/plugin.schema.json`, name: 'sdr', description: 'Sells things', x: 1, extensions: { 'ai.nanoco.nanoclaw': { agentName: ' Sam ' } } }),
  'mcp.json': JSON.stringify({ $schema: `${SCHEMA}/mcp.schema.json`, mcpServers: { crm: { type: 'stdio', command: crm, args: ['crm'], cwd: '${PLUGIN_DATA}/crm' }, old: { type: 'sse', url: 'https://x.test' }, web: { type: 'http', url: 'https://mcp.test/x' } } }),
  'skills/call/SKILL.md': `---\nname: call\ndescription: Calls\n---\n${skill}`,
  'skills/bad/SKILL.md': 'Hi',
  'ai.nanoco.nanoclaw/context/instructions.md': 'Sell.\n\n',
  'ai.nanoco.nanoclaw/context/docs/price.md': price,
  'ai.nanoco.nanoclaw/tasks/report.md': '---\nschedule: 0 9 * * 1\n---\nWrite it\n',
  ...more,
}).map(([file, text]) => [`${folder}/${file}`, text]));

export const scenarios = {
  'a first chat in the terminal': {
    async play(w) {
      const agent = await w.ncl('groups-create', { name: 'Pal', folder: 'pal' });
      const chat = await w.ncl('messaging-groups-create', { channel_type: 'cli', platform_id: 'local', name: 'Terminal' });
      await w.ncl('wirings-create', { messaging_group_id: chat.id, agent_group: 'pal' });
      await w.terminal({ text: 'hello' });
      await w.terminal('not json');
      await w.terminal({ text: `three times ${script(out({ text: 'one' }), out({ text: 'two' }), out({ text: 'three' }))}` });
      await w.terminal({ text: 'for another', to: { channelType: 'threaded', platformId: 'X', threadId: null }, sender: 'Bo', senderId: 'threaded:bo' });
      await w.terminal({ text: 'and back', reply_to: { channelType: 'threaded', platformId: 'X', threadId: null } });
      await w.ncl('groups-get', { id: agent.id });
    },
  },

  'help and mistakes': {
    // How a parser complains.
    expected: ['bad frame: Unexpected token'],
    async play(w) {
      await w.ncl('help');
      for (const resource of RESOURCES) {
        await w.ncl(`${resource}-help`);
        for (const verb of ['list', 'get', 'create', 'update', 'delete', 'add', 'remove', 'grant', 'revoke', 'set', 'send', 'restart', 'connect', 'config-update', 'config update', 'config add-mount', 'history', 'run', 'append-log', 'cancel']) {
          await w.ncl(`${resource}-help`, { id: verb });
          await w.ncl(`${resource}-${verb.replace(' ', '-')}`, { help: true });
        }
        await w.ncl(`${resource}-get`);
        await w.ncl(`${resource}-get-no-such-thing`);
        await w.ncl(`${resource}-list`, { limit: 3 });
        await w.ncl(`${resource}-list`, { limit: 'many' });
        await w.ncl(`${resource}-create`);
        await w.ncl(`${resource}-update`, { id: 'x' });
        await w.ncl(`${resource}-delete`, { id: 'x' });
      }
      for (const command of ['', 'hlep', 'group-list', 'groups', 'groups-lst', 'grps-list', 'wirings-config-update', 'statsu', 'tasks-appendlog']) await w.ncl(command);
      for (const text of ['{}\n', 'nonsense\n', '\n\n{"id":"7","command":"help"}\n', '{"id":"7","command":"help","args":[]}\n', '{"id":7,"command":"help","args":{}}\n', '[]\n', '{"id":"8","command":"help","args":{},"x":1}\n{"id":"9","command":"help","args":{}}\n']) await w.raw(text);
      await w.ncl('users-list', { 'kind': 'a', '--kind': 'b' });
      await w.ncl('users-list', { 'dry-run': true, dry_run: true });
    },
  },

  'the central tables': {
    async play(w) {
      const pal = await start(w);
      const other = await w.ncl('groups-create', { folder: 'other' });
      await w.ncl('groups-create', { name: 'Again', folder: 'other' });
      await w.ncl('groups-create', { folder: '../up' });
      await w.ncl('groups-create', { folder: 'global' });
      await w.ncl('groups-create', { folder: 'x'.repeat(70) });
      await w.ncl('groups-create', { folder: 'zoned', timezone: 'Asia/Tokyo' });
      await w.ncl('groups-create', { folder: 'mars', timezone: 'Mars/Base' });
      await w.ncl('groups-update', { id: pal.id, name: 'Best Pal' });
      await w.ncl('groups-update', { id: pal.id, folder: 'elsewhere' });
      await w.ncl('users-create', { id: 'threaded:ann', kind: 'threaded' });
      await w.ncl('users-create', { id: 'threaded:ann', kind: 'other' });
      await w.ncl('users-create', { id: 'threaded:eve', kind: true });
      await w.ncl('users-update', { id: 'threaded:ann', display_name: 'Ann' });
      await w.ncl('users-update', { id: 'threaded:nobody', display_name: 'Ann' });
      await w.ncl('users-get', { id: 'threaded:ann' });
      await w.ncl('users-list', { kind: 'threaded' });
      await w.ncl('users-list', { display_name: 5 });
      for (const role of ['admin', 'owner', 'king']) await w.ncl('roles-grant', { user: 'threaded:ann', role, group: pal.id, granted_by: 'threaded:boss' });
      await w.ncl('roles-grant', { user: 'threaded:nobody', role: 'admin' });
      await w.ncl('roles-grant', { role: 'admin' });
      await w.ncl('roles-list', { role: 'admin' });
      await w.ncl('roles-revoke', { user: 'threaded:ann', role: 'admin' });
      await w.ncl('roles-revoke', { user: 'threaded:ann', role: 'admin', group: pal.id });
      await w.ncl('members-add', { user: 'threaded:ann', group: other.id });
      await w.ncl('members-add', { user: 'threaded:ann', group: other.id });
      await w.ncl('members-add', { user: 'threaded:ann' });
      await w.ncl('members-list');
      await w.ncl('members-remove', { user: 'threaded:ann', group: other.id });
      await w.ncl('members-remove', { user: 'threaded:ann', group: other.id });
      for (const args of [{ channel_type: 'threaded', platform_id: 'room', is_group: 1 }, { channel_type: 'threaded', platform_id: 'room', instance: 'threaded-two', is_group: '1', name: 'Room Two' }, { channel_type: 'plain', platform_id: 'p1' }, { channel_type: 'strange', platform_id: 's1' }, { channel_type: 'threaded', platform_id: 'room', unknown_sender_policy: 'wrong' }, { platform_id: 'room' }]) {
        await w.ncl('messaging-groups-create', args);
        await w.ncl('messaging-groups-create', args);
      }
      const [room] = await w.ncl('messaging-groups-list', { platform_id: 'room', instance: 'threaded' });
      await w.ncl('messaging-groups-list', { is_group: 'x' });
      await w.ncl('messaging-groups-update', { id: room.id, name: 'The Room', unknown_sender_policy: 'strict' });
      await w.ncl('messaging-groups-update', { id: room.id, is_group: 'yes' });
      await w.ncl('messaging-groups-update', { id: room.id, is_group: 1 });
      const at = { channel_type: 'threaded', platform_id: 'room' };
      await w.ncl('wirings-create', { ...at, agent_group: 'nobody' });
      await w.ncl('wirings-create', { ...at });
      await w.ncl('wirings-create', { agent_group: 'pal' });
      await w.ncl('wirings-create', { ...at, platform_id: 'nowhere', agent_group: 'pal' });
      await w.ncl('wirings-create', { ...at, agent_group: 'pal', engage_mode: 'sometimes' });
      await w.ncl('wirings-create', { ...at, agent_group: 'pal', engage_mode: 'pattern' });
      await w.ncl('wirings-create', { ...at, agent_group: 'pal', session_mode: 'per-thread', threads: 'false' });
      await w.ncl('wirings-create', { ...at, agent_group: 'pal', threads: 'maybe' });
      const wiring = await w.ncl('wirings-create', { ...at, agent_group: 'pal', priority: '7' });
      await w.ncl('wirings-create', { ...at, agent_group: 'pal' });
      await w.ncl('wirings-create', { ...at, instance: 'threaded-two', agent_group: 'pal', engage_mode: 'mention-sticky', threads: false });
      await w.ncl('wirings-create', { channel_type: 'plain', platform_id: 'p1', agent_group: 'other' });
      await w.ncl('wirings-create', { channel_type: 'strange', platform_id: 's1', agent_group: 'other', session_mode: 'agent-shared', ignored_message_policy: 'accumulate', sender_scope: 'known' });
      for (const args of [{ engage_mode: 'pattern' }, { engage_mode: 'pattern', engage_pattern: '^pal' }, { threads: '0' }, { threads: 'x' }, { session_mode: 'per-thread' }, { session_mode: 'per-thread', threads: 'true' }, { engage_mode: 'mention-sticky', threads: 'false' }, { session_mode: 'shared' }, { priority: 'high' }, { priority: 3 }, {}]) {
        await w.ncl('wirings-update', { id: wiring.id, ...args });
      }
      await w.ncl('wirings-list', { agent_group_id: pal.id, priority: 3 });
      await w.ncl('destinations-list');
      await w.ncl('destinations-list', { id: pal.id });
      await w.ncl('destinations-add', { agent_group_id: pal.id, local_name: 'mate', target_type: 'agent', target_id: other.id });
      await w.ncl('destinations-add', { agent_group_id: pal.id, local_name: 'mate', target_type: 'agent', target_id: other.id });
      await w.ncl('destinations-add', { agent_group_id: pal.id, local_name: 'x', target_type: 'planet', target_id: other.id });
      await w.ncl('destinations-remove', { agent_group_id: pal.id, local_name: 'nobody' });
      await w.ncl('policies-set', { from: pal.id, to: pal.id, approver: 'threaded:boss' });
      await w.ncl('policies-set', { from: pal.id, to: 'ag-x', approver: 'threaded:boss' });
      await w.ncl('policies-set', { from: pal.id, to: other.id, approver: 'threaded:boss' });
      await w.ncl('policies-list');
      await w.ncl('policies-remove', { from: pal.id, to: other.id });
      await w.ncl('policies-remove', { from: pal.id, to: other.id });
      await say(w, 'a session to lose');
      await w.message('threaded', 'room', 'pal, come', { user: 'boss', thread: 't1', group: true, mention: true });
      await w.ncl('sessions-list');
      const [session] = await w.ncl('sessions-list', { thread_id: 't1' });
      await w.ncl('sessions-history', { id: session?.id });
      await w.ncl('sessions-history', { id: session?.id, limit: '1' });
      await w.ncl('sessions-history', { id: session?.id, limit: '0.5' });
      await w.ncl('sessions-history');
      await w.ncl('messaging-groups-delete', { id: room.id });
      await w.ncl('messaging-groups-delete', { id: room.id });
      await w.ncl('wirings-delete', { id: wiring.id });
      await w.ncl('destinations-remove', { agent_group_id: pal.id, local_name: 'mate' });
      await w.ncl('groups-delete', { id: pal.id });
      await w.ncl('groups-delete', { id: pal.id });
      await w.ncl('groups-create', { folder: 'pal' });
      await w.ncl('groups-list');
      await w.ncl('groups-connect', { id: other.id, host: 'mail.test' });
      await w.ncl('groups-connect', { id: 'nobody', host: 'mail.test' });
      await w.ncl('messaging-groups-send', { channel_type: 'plain', platform_id: 'p1', text: 'hello plain' });
      await w.settle();
      await w.ncl('messaging-groups-send', { channel_type: 'plain', platform_id: 'p2', text: 'hello plain' });
      await w.ncl('messaging-groups-send', { channel_type: 'plain' });
    },
  },

  'an agent\'s settings': {
    // How a parser complains. The original forgets that --host-path is renamed before it looks for it.
    expected: ['is not valid JSON'],
    env: 'ONECLI_CONSOLE_URL=https://console.test/x\nNANOCLAW_FAST_MODE=true\nCONTAINER_CPU_LIMIT=2\nCONTAINER_MEMORY_LIMIT=4g\n',
    async play(w) {
      const { id } = await start(w);
      for (const args of [{}, { provider: 'codex' }, { speed: 'fast' }, { speed: '' }, { provider: '' }, { speed: 'warp' }, { speed: 'standard' }, { model: 'opus', effort: 'high', image_tag: '', assistant_name: 'Pally' }, { max_messages_per_prompt: '3' }, { max_messages_per_prompt: 'x' }, { 'cli-scope': 'galaxy' }, { cli_scope: 'global' }, { timezone: 'Mars/X' }, { timezone: 'America/New_York' }, { timezone: '' }, { model: '' }, { effort: '5' }]) {
        await w.ncl('groups-config-update', { id, ...args });
      }
      for (const args of [{ name: 'files', command: 'npx', args: '["-y","files"]', env: '{"A":"b"}' }, { name: 'web', url: 'https://mcp.test/sse', headers: '{"X":"y"}' }, { name: 'bad name', command: 'x' }, { name: 'x' }, { name: 'x', command: 'x', args: 'nope' }, { name: 'x', command: 'x', args: '"nope"' }, { name: 'x', url: 'http://mcp.test' }, { name: 'x', url: 'https://mcp.test?token=1' }, { command: 'x' }]) {
        await w.ncl('groups-config-add-mcp-server', { id, ...args });
      }
      await w.ncl('groups-config-remove-mcp-server', { id, name: 'web' });
      await w.ncl('groups-config-remove-mcp-server', { id, name: 'web' });
      for (const args of [{ apt: 'jq' }, { apt: 'jq', npm: 'cowsay' }, {}]) await w.ncl('groups-config-add-package', { id, ...args });
      for (const args of [{ npm: 'cowsay' }, { npm: 'cowsay' }]) await w.ncl('groups-config-remove-package', { id, ...args });
      for (const args of [{ key: 'COLOR', value: 'red' }, { key: 'COLOR', value: '' }, { key: 'SIZE', value: 5 }, { key: 'X' }, { value: 'x' }]) await w.ncl('groups-config-add-env', { id, ...args });
      await w.ncl('groups-config-remove-env', { id, key: 'SIZE' });
      await w.ncl('groups-config-remove-env', { id, key: 'SIZE' });
      const outside = `${w.home}/home/photos`;
      const { mkdirSync, writeFileSync } = await import('node:fs');
      mkdirSync(outside, { recursive: true });
      mkdirSync(`${w.home}/home/.config/nanoclaw`, { recursive: true });
      writeFileSync(`${w.home}/home/.config/nanoclaw/mount-allowlist.json`, JSON.stringify({ allowedRoots: [{ path: '~/photos', allowReadWrite: true }], blockedPatterns: ['private'] }));
      for (const args of [{ host: outside, container: 'photos' }, { host: outside, container: 'photos' }, { host: outside, container: 'photos', rw: true }, { host: outside, container: 'photos', rw: true }, { host: '/nowhere', container: 'gone', ro: true }, { host: outside, container: 'photos', rw: true, readonly: 'true' }, { host: outside, container: 'x', rw: 'yes' }, { host: outside }, { host: w.at('data'), container: 'data' }, { host: w.at('groups/pal/plugins'), container: 'p' }, { host: w.at('container/skills'), container: 'p' }]) {
        await w.ncl('groups-config-add-mount', { id, ...args });
      }
      await w.ncl('groups-config-get', { id });
      await w.ncl('groups-config-get', { id: 'nobody' });
      await say(w, 'are you set up?');
      await w.ncl('groups-config-remove-mount', { id, host: '/nowhere', container: 'gone' });
      await w.ncl('groups-restart', { id });
      await w.settle();
      await w.ncl('groups-restart', { id, message: 'you were restarted' });
      await w.settle();
      await say(w, 'back?');
      await w.ncl('groups-restart', { id, message: 'and again' });
      await w.settle();
      await w.ncl('groups-restart', { id, rebuild: true });
      await w.settle();
      await say(w, 'rebuilt?');
      await w.ncl('groups-connect', { id, host: 'Mail.Test' });
      await w.ncl('groups-connect', { id, host: 'https://mail.test/x' });
      await w.ncl('groups-connect', { id });
    },
  },

  'scheduled tasks': {
    async play(w) {
      const { id: group } = await start(w);
      const task = async (name, args) => {
        const made = await w.ncl('tasks-create', { group, name, ...args });
        return made ? w.name(name, made.series_id) : `no-${name}`;
      };
      const daily = await task('daily', { prompt: `Report ${script(out({ text: 'the report' }, { channel_type: 'threaded', platform_id: 'dm-boss' }), out({ text: 'done it' }, { kind: 'task_log' }))}`, recurrence: '0 9 * * *' });
      const once = await task('once', { prompt: 'x'.repeat(150), process_after: '2099-05-06T07:08' });
      await task('zoned', { prompt: 'z', recurrence: '30 7 * * 1-5', timezone: 'America/New_York' });
      await task('often', { prompt: 'o', recurrence: '* * * * *' });
      await task('often-script', { prompt: 'o', recurrence: '*/5 * * * *', script: 'echo {}' });
      await task('often-anyway', { prompt: 'o', recurrence: '0 * * * *', dangerously_override_recurrence_limit: true });
      await task('bad', { prompt: 'b', recurrence: 'not a cron' });
      await task('bad', { prompt: 'b', process_after: 'soon' });
      await task('bad', { prompt: 'b' });
      await task('bad', { process_after: '2099-01-01' });
      await task('bad', { prompt: 'b', process_after: '2099-01-01T00:00:00Z', timezone: 'Mars' });
      await task('bad', { prompt: 'b', process_after: '2099-01-01T00:00:00Z', what: 'x' });
      await w.ncl('tasks-create', { prompt: 'x' });
      await w.ncl('tasks-list', { group });
      await w.ncl('tasks-list', { status: 'paused' });
      await w.ncl('tasks-list', { status: 'odd' });
      await w.ncl('tasks-get', { id: daily, group });
      await w.ncl('tasks-get', { id: 'nothing', group });
      await w.ncl('tasks-pause', { id: daily });
      await w.ncl('tasks-list', { group, status: 'paused' });
      await w.ncl('tasks-resume', { id: daily });
      await w.ncl('tasks-append-log', { id: daily, group, msg: 'by hand' });
      await w.ncl('tasks-append-log', { id: daily, msg: 'by hand' });
      await w.ncl('tasks-append-log', { id: '../x', group, msg: 'by hand' });
      for (const args of [{}, { prompt: ' ' }, { recurrence: '15 8 * * *' }, { recurrence: '15 8 * * *' }, { timezone: 'Asia/Tokyo' }, { timezone: 'x' }, { recurrence: '* * * * *' }, { script: 'echo {}' }, { recurrence: '*/10 * * * *' }, { script: 'none' }, { process_after: '2099-02-03T04:05' }, { process_after: 'x' }, { recurrence: 'none' }, { recurrence: 'x' }]) {
        await w.ncl('tasks-update', { id: once, group, ...args });
      }
      await w.ncl('tasks-get', { id: once, group });
      await w.ncl('tasks-run', { id: daily, group }).then((run) => run && w.name('run', run.row_id));
      await w.stop();
      await w.start();
      await w.ncl('tasks-get', { id: daily, group });
      await w.ncl('tasks-delete', { id: daily, group });
      await w.ncl('tasks-cancel', { id: once, group });
      await w.ncl('tasks-cancel', { id: once, group });
      await w.ncl('tasks-cancel', { all: true, group });
      await w.ncl('tasks-delete', { id: once, group });
      await w.ncl('tasks-delete', { id: 'nothing', group });
      await w.ncl('tasks-list');
    },
  },

  'agents from templates': {
    files: { ...template('templates/sales/sdr'), ...template('templates/old', { more: { 'plugin.json': '{"name":"x"}' } }) },
    async play(w) {
      const { writeFileSync, rmSync, mkdirSync } = await import('node:fs');
      await w.ncl('templates-list');
      const sam = await w.ncl('groups-create', { template: 'sales/sdr' });
      await w.ncl('tasks-list', { group: sam.id }).then((tasks) => tasks?.forEach((task, i) => w.name(`task ${i}`, task.series_id)));
      await w.ncl('groups-create', { template: 'sales/sdr' });
      const second = await w.ncl('groups-create', { template: 'sales/sdr', new: true, name: 'Sue', timezone: 'Asia/Tokyo' });
      await w.ncl('tasks-list', { group: second.id }).then((tasks) => tasks?.forEach((task, i) => w.name(`task of sue ${i}`, task.series_id)));
      const third = await w.ncl('groups-create', { template: 'sales/sdr', new: true });
      if (third) w.name('sam folder', third.folder);
      await w.ncl('tasks-list', { group: third.id }).then((tasks) => tasks?.forEach((task, i) => w.name(`task of third ${i}`, task.series_id)));
      await w.ncl('groups-create', { template: 'sales/sdr' });
      for (const args of [{ template: 'sales/none' }, { template: '../x' }, { template: 'old' }, { template: 'sales/sdr', folder: 'x' }, { template: 'sales/sdr', id: 'nobody' }]) await w.ncl('groups-create', args);
      writeFileSync(w.at('groups/sam/instructions.prepend.md'), 'Sell more.\n');
      const next = template('templates/sales/sdr', { price: '10', skill: 'Hello', crm: 'bunx' });
      for (const [file, text] of Object.entries(next)) writeFileSync(w.at(file), text);
      rmSync(w.at('templates/sales/sdr/skills/bad'), { recursive: true });
      mkdirSync(w.at('templates/sales/sdr/skills/mail'));
      writeFileSync(w.at('templates/sales/sdr/skills/mail/SKILL.md'), '---\nname: mail\ndescription: Mails\n---\nHi');
      await w.ncl('groups-create', { template: 'sales/sdr', id: sam.id });
      await w.ncl('groups-create', { template: 'sales/sdr', id: sam.id, yes: true });
      await w.ncl('groups-create', { template: 'sales/sdr', id: sam.id, yes: true });
      await w.ncl('groups-config-add-mcp-server', { id: sam.id, name: 'crm', command: 'x' });
      await w.ncl('groups-config-remove-mcp-server', { id: sam.id, name: 'crm' });
      await w.ncl('groups-config-get', { id: sam.id });
      const chat = await w.ncl('messaging-groups-create', { channel_type: 'threaded', platform_id: 'dm-boss' });
      await w.ncl('wirings-create', { messaging_group_id: chat.id, agent_group_id: sam.id });
      await say(w, 'hello Sam');
      rmSync(w.at('templates/old'), { recursive: true });
      await w.ncl('templates-list');
    },
  },

  'new chats and strangers': {
    async play(w) {
      const pal = await start(w);
      const group = { group: true, mention: true };
      await w.message('threaded', 'room', 'hey bot', { ...group, thread: 't1' });
      await answer(w, label('Pal'), { user: 'ann' });
      await answer(w, label('Pal'));
      await w.message('threaded', 'room', 'and now?', { ...group, thread: 't1', user: 'boss' });
      await w.message('threaded', 'room', 'no mention', { group: true, thread: 't1', user: 'boss' });
      await w.message('threaded', 'room', 'other thread, no mention', { group: true, thread: 't2', user: 'boss' });
      await w.message('threaded', 'room', 'a stranger', { ...group, thread: 't3', user: 'zed', senderName: 'Zed' });
      await answer(w, 'approve');
      await w.message('threaded', 'room', 'me again', { ...group, thread: 't3', user: 'zed' });
      await w.message('threaded', 'room', 'another stranger', { ...group, thread: 't3', user: 'yan' });
      await answer(w, 'reject');
      await w.message('threaded', 'room', 'yan again', { ...group, thread: 't3', user: 'yan' });
      await w.message('threaded', 'unnamed-1', 'a new room', group);
      await answer(w, label('new agent'));
      await say(w, 'Newton');
      await w.message('threaded', 'unnamed-1', 'hello Newton', { ...group, user: 'boss' });
      await w.message('threaded', 'room-3', 'one more', group);
      await answer(w, label('Choose'));
      await answer(w, label('Cancel'));
      await w.message('threaded', 'room-3', 'still there?', group);
      await w.message('threaded', 'dm-stranger', 'hi there', { user: 'sam', mention: true });
      await answer(w, label('Reject'));
      await w.message('threaded-two', 'room', 'on the second bot', { ...group, thread: 't1' });
      await answer(w, label('Pal'), { key: 'threaded-two' });
      await w.message('plain', 'p1', 'plain talk', { user: 'ann' });
      await w.message('plain', 'p1', 'plain talk again', { user: 'ann', mention: true });
      await w.platform('threaded', 'onMetadata', 'room', 'Renamed Room', true);
      await w.platform('threaded', 'onMetadata', 'nowhere', 'Nowhere', false);
      for (const policy of ['strict', 'decline_notify', 'public']) {
        const [room] = await w.ncl('messaging-groups-list', { platform_id: 'room', instance: 'threaded' });
        await w.ncl('messaging-groups-update', { id: room.id, unknown_sender_policy: policy });
        await w.message('threaded', 'room', `with ${policy}`, { ...group, thread: 't9', user: `guest-${policy}` });
      }
      await w.ncl('dropped-messages-list');
      await w.ncl('user-dms-list');
      await w.ncl('sessions-list', { agent_group_id: pal.id });
    },
  },

  'when an agent listens': {
    async play(w) {
      const pal = await start(w);
      const room = await w.ncl('messaging-groups-create', { channel_type: 'plain', platform_id: 'p1', is_group: 1, unknown_sender_policy: 'public' });
      const wiring = await w.ncl('wirings-create', { messaging_group_id: room.id, agent_group: 'pal', engage_mode: 'pattern', engage_pattern: '^pal\\b', ignored_message_policy: 'accumulate' });
      const talk = (text, more) => w.message('plain', 'p1', text, { group: true, ...more });
      await talk('nothing for you');
      await talk('still nothing');
      await talk('pal, what did they say?');
      await talk('PAL?');
      await w.ncl('wirings-update', { id: wiring.id, ignored_message_policy: 'drop', sender_scope: 'known' });
      await talk('dropped');
      await talk('pal, a stranger asks');
      await w.ncl('members-add', { user: 'plain:ann', group: pal.id });
      await talk('pal, a member asks');
      const mate = await w.ncl('groups-create', { name: 'Mate', folder: 'mate' });
      await w.ncl('wirings-create', { messaging_group_id: room.id, agent_group: 'mate', engage_mode: 'mention', priority: 5 });
      await talk('both of you, pal', { mention: true });
      await talk('pal alone');
      await w.ncl('wirings-update', { id: wiring.id, engage_mode: 'pattern', engage_pattern: '(' });
      await talk('a broken pattern');
      await w.ncl('wirings-update', { id: wiring.id, session_mode: 'agent-shared' });
      await w.ncl('wirings-update', { id: wiring.id, engage_mode: 'pattern', engage_pattern: '.' });
      await talk('one session for all');
      for (const command of ['/clear', '/help', '/compact now', '/start', '/unknown thing', '/clear@pal']) {
        await say(w, command);
        await w.message('threaded', 'dm-boss', command, { user: 'ann' });
      }
      await say(w, 'the same message', { id: 'twice' });
      await say(w, 'the same message', { id: 'twice' });
      await w.ncl('sessions-list', { agent_group_id: mate.id });
    },
  },

  'what an agent sends': {
    async play(w) {
      const pal = await start(w);
      await w.ncl('messaging-groups-create', { channel_type: 'threaded', platform_id: 'news', name: 'News', is_group: 1 });
      await w.ncl('messaging-groups-create', { channel_type: 'threaded', platform_id: 'secret', name: 'Secret', is_group: 1 });
      const [news] = await w.ncl('messaging-groups-list', { platform_id: 'news' });
      await w.ncl('destinations-add', { agent_group_id: pal.id, local_name: 'news', target_type: 'channel', target_id: news.id });
      const to = (platform_id) => ({ channel_type: 'threaded', platform_id });
      await say(w, script(
        { file: 'a.txt', text: 'file one' }, out({ text: 'with a file', files: ['a.txt', 'missing.txt', '../../inbound.db'] }),
        out({ operation: 'edit', messageId: `in-1:${pal.id}`, text: 'edited' }),
        out({ operation: 'reaction', messageId: 'pm-1', emoji: 'eyes' }),
        out({ markdown: '*hi*' }, to('news')), out({ text: 'not allowed' }, to('secret')), out({ text: 'nowhere' }, to('nowhere')),
        out({ text: 'in a thread' }, { ...to('news'), thread_id: 't7' }), out({ text: 'no address' }, { platform_id: '', channel_type: '' }),
        out({ text: 'later' }, { deliver_after: '2099-01-01T00:00:00.000Z' }), out({ text: 'odd kind' }, { kind: 'status' }), out({ text: 'log line' }, { kind: 'task_log' }),
        system('no_such_action', { x: 1 }), system('cli_request', { x: 1 })));
      // Until it has given up on those not allowed. The Rust host sends the next one between two tries.
      await w.settle(4000);
      const { writeFileSync } = await import('node:fs');
      writeFileSync(w.at('data/fake/fail.json'), JSON.stringify({ news: 'the platform is down' }));
      await say(w, script(out({ text: 'fails' }, to('news')), out({ text: 'goes on' })));
      await w.settle(6000);
      writeFileSync(w.at('data/fake/fail.json'), '{}');
      await say(w, script(out({ type: 'ask_question', questionId: 'q1', title: 'Lunch', question: 'What?', options: ['Pizza', { label: 'Soup', value: 'soup', selectedLabel: 'Soup it is' }] })));
      await answer(w, 'soup');
      await answer(w, 'soup');
      await say(w, script(out({ type: 'ask_question', questionId: 'q2', title: '', question: 'What?', options: ['Pizza'] }), out({ type: 'ask_question', questionId: 'q3', title: 'T', question: 'What?' })));
      await w.platform('threaded', 'onAction', 'q-unknown', 'x', 'boss');
      await w.ncl('messaging-groups-update', { id: news.id, detached_at: 'x' });
      w.query("UPDATE messaging_groups SET detached_at = '2026-01-01T00:00:00.000Z' WHERE id = ?", news.id);
      await say(w, script(out({ text: 'detached' }, to('news'))));
      await w.settle(4000);
    },
  },

  'what an agent asks of its host': {
    files: template('templates/sales/sdr'),
    async play(w) {
      const pal = await start(w);
      await say(w, script(cli('help'), cli('groups-help'), cli('groups-list'), cli('users-list'), cli('groups-get', { id: 'ag-other' }), cli('wirings-get'), cli('wirings-get', { help: true }), cli('sessions-list'), cli('status'), cli('sessions-get', { id: 'sess-x' }), cli('groups-config-get'), cli('destinations-list'),
        cli('tasks-list'), cli('templates-list'), cli('tasks-create', { prompt: 'p', process_after: '2099-01-01T10:00' }), cli('groups-config-update', { cli_scope: 'global' }), cli('groups-config-add-mount', { host: '/', container: 'x' }), cli('wirings-update', { priority: 5 }), cli('hlep')));
      await w.ncl('tasks-list', { group: pal.id }).then((tasks) => tasks?.forEach((task) => w.name('task', task.series_id)));
      await say(w, script(cli('groups-config-update', { model: 'opus', assistant_name: 'P\u200bal' })));
      await w.ncl('approvals-list');
      await answer(w, 'approve', { user: 'ann' });
      await answer(w, 'approve');
      await answer(w, 'approve');
      await say(w, script(cli('groups-update', { name: 'Renamed' })));
      await answer(w, 'reject');
      await say(w, script(cli('wirings-update', { engage_mode: 'pattern', engage_pattern: '^x' })));
      await answer(w, 'reject_with_reason');
      await say(w, 'because I like it as it is');
      await say(w, script(cli('members-add', { user: 'threaded:nobody' })));
      await answer(w, 'approve');
      await say(w, script(cli('groups-config-add-env', { key: 'X', value: 'y'.repeat(3000) })));
      await say(w, script(system('install_packages', { apt: ['jq'], npm: ['cowsay'], reason: 'for fun' })));
      await answer(w, 'approve');
      await say(w, script(system('install_packages', { apt: ['jq; rm'], npm: [] }), system('install_packages', {}), system('install_packages', { apt: ['curl'], reason: 'again' })));
      await answer(w, 'reject');
      await say(w, script(system('add_mcp_server', { name: 'web', url: 'https://mcp.test/x', headers: { Authorization: 'Bearer abcdefghijklmnopqrstuvwxyz' } }), system('add_mcp_server', { name: 'web', command: 'npx', url: 'x' })));
      await answer(w, 'approve');
      await say(w, script(system('create_agent', { name: 'Helper', instructions: 'Help out.' })));
      await answer(w, 'approve');
      await say(w, script(system('create_agent', { name: 'Seller', template: 'sales/sdr' }), system('create_agent', { name: 'Nope', template: 'none' }), system('create_agent', { name: '' })));
      await answer(w, 'approve');
      for (const { id, folder } of w.query('SELECT id, folder FROM agent_groups')) {
        if (folder === 'pal') continue;
        await w.ncl('tasks-list', { group: id }).then((tasks) => tasks?.forEach((task, i) => w.name(`task of ${folder} ${i}`, task.series_id)));
      }
      await w.ncl('destinations-list');
      await w.ncl('groups-config-update', { id: pal.id, cli_scope: 'disabled' });
      await say(w, script(cli('groups-list')));
      await w.ncl('groups-config-update', { id: pal.id, cli_scope: 'global' });
      await say(w, script(cli('groups-list'), cli('users-list'), cli('groups-get', { id: 'ag-other' }), cli('wirings-list'), cli('groups-config-add-mount', { host: '/', container: 'x' }), system('create_agent', { name: 'Trusted', instructions: 'Go.' })));
      await answer(w, 'approve');
      await say(w, script(cli('groups-restart', { message: 'I am back' })));
      await answer(w, 'approve');
    },
  },

  'agents among themselves': {
    async play(w) {
      const pal = await start(w);
      const mate = await w.ncl('groups-create', { name: 'Mate', folder: 'mate' });
      const hidden = await w.ncl('groups-create', { name: 'Hidden', folder: 'hidden' });
      await w.ncl('destinations-add', { agent_group_id: pal.id, local_name: 'mate', target_type: 'agent', target_id: mate.id });
      await w.ncl('destinations-add', { agent_group_id: mate.id, local_name: 'pal', target_type: 'agent', target_id: pal.id });
      const tell = (id, text, more = {}) => ({ out: { channel_type: 'agent', platform_id: id, thread_id: '', content: { text, ...more } } });
      await say(w, script(tell(mate.id, `do this ${script(tell(pal.id, 'it is done'))}`), tell(hidden.id, 'psst'), tell('ag-none', 'hello?'), tell(pal.id, 'note to self')));
      await say(w, script({ file: 'plan.txt', text: 'the plan' }, tell(mate.id, 'see file', { files: ['plan.txt'] })));
      await w.ncl('policies-set', { from: pal.id, to: mate.id, approver: 'threaded:boss' });
      await say(w, script(tell(mate.id, 'may I?')));
      await answer(w, 'approve');
      await say(w, script(tell(mate.id, 'and this?')));
      await answer(w, 'reject');
      await say(w, script(tell(mate.id, 'or this?')));
      await answer(w, 'reject_with_reason');
      await say(w, 'not today');
      await w.ncl('policies-list');
      const [chat] = await w.ncl('messaging-groups-list', { platform_id: 'dm-boss' });
      await w.ncl('messaging-groups-delete', { id: chat.id });
      await w.ncl('groups-delete', { id: mate.id });
      await w.ncl('destinations-list');
    },
  },

  'containers come and go': {
    async play(w) {
      await start(w);
      const { writeFileSync, rmSync } = await import('node:fs');
      await say(w, 'hello');
      await w.stop();
      await w.start();
      await say(w, 'the same container?');
      await w.stop('SIGINT');
      const { readdirSync, readFileSync } = await import('node:fs');
      for (const file of readdirSync(`${w.docker}/containers`)) process.kill(JSON.parse(readFileSync(`${w.docker}/containers/${file}`, 'utf8')).pid, 'SIGTERM');
      await w.start();
      await say(w, 'a new container');
      await say(w, script(out({ text: 'dying' }), { exit: 3, stderr: 'out of luck' }));
      await say(w, 'and after that');
      writeFileSync(`${w.docker}/refuse`, 'Cannot connect to the Docker daemon');
      await say(w, script({ exit: 0 }));
      await say(w, 'without docker');
      rmSync(`${w.docker}/refuse`);
      await say(w, 'with docker');
      await w.ncl('sessions-list');
    },
  },

  'credentials that need a yes': {
    async play(w) {
      const pal = await start(w);
      await say(w, 'hello');
      const hold = async (id, more = {}) => {
        w.hold({ id, method: 'POST', host: 'api.mail.test', path: '/send?x=*1*', agent: { name: 'Pal', externalId: pal.id }, createdAt: new Date().toISOString(), expiresAt: new Date(Date.now() + 600_000).toISOString(), summary: { action: 'Send mail', details: [{ label: 'To', value: 'ann@x.test' }, { label: 'Body', value: 'two\nlines' }] }, ...more });
        await new Promise((resolve) => setTimeout(resolve, 2200));
        await w.settle();
      };
      await hold('hold-1');
      await w.ncl('approvals-list');
      await answer(w, 'approve', { user: 'ann' });
      await answer(w, 'approve');
      await hold('hold-2', { summary: undefined });
      await answer(w, 'reject');
      await hold('hold-3', { agent: { name: 'Nobody', externalId: 'ag-none' } });
      await hold('hold-4', { expiresAt: new Date(Date.now() + 4000).toISOString() });
      await w.settle(5000);
      await hold('hold-5');
      await w.stop();
      await w.start();
      await w.settle(2500);
      await w.ncl('approvals-list');
    },
  },

  'one host takes over from the other': {
    first: 'ts',
    async play(w) {
      const pal = await start(w);
      const mate = await w.ncl('groups-create', { name: 'Mate', folder: 'mate' });
      await w.ncl('destinations-add', { agent_group_id: pal.id, local_name: 'mate', target_type: 'agent', target_id: mate.id });
      await w.ncl('policies-set', { from: pal.id, to: mate.id, approver: 'threaded:boss' });
      const { series_id } = await w.ncl('tasks-create', { group: pal.id, name: 'daily', prompt: 'Report', recurrence: '0 9 * * *' });
      w.name('daily', series_id);
      await say(w, `hello ${script(out({ text: 'for you' }, { platform_id: mate.id, channel_type: 'agent', thread_id: '' }))}`);
      for (const kind of [w.kind, 'ts']) {
        await w.stop();
        await w.start(kind);
        await say(w, 'still there?');
        await answer(w, 'approve');
        await w.ncl('tasks-get', { id: series_id, group: pal.id });
        await say(w, `again ${script(out({ text: 'for you' }, { platform_id: mate.id, channel_type: 'agent', thread_id: '' }))}`);
        await w.ncl('approvals-list');
        await w.ncl('sessions-list');
      }
    },
  },

  'strangers turned away': {
    // The same complaint, with or without a number that is none.
    expected: ['Constraint error, got range'],
    async play(w) {
      const pal = await start(w);
      await w.ncl('messaging-groups-create', { channel_type: 'threaded', platform_id: 'dm-zed', name: 'Zed', unknown_sender_policy: 'decline_notify' });
      await w.ncl('wirings-create', { channel_type: 'threaded', platform_id: 'dm-zed', agent_group: 'pal', sender_scope: 'known' });
      const zed = (text) => w.message('threaded', 'dm-zed', text, { user: 'zed', senderName: 'Zed' });
      await zed('let me in');
      await zed('let me in, please');
      await w.ncl('members-add', { user: 'threaded:zed', group: pal.id });
      await zed('and now?');
      await w.ncl('members-remove', { user: 'threaded:zed', group: pal.id });
      await zed('out again?');
      await w.ncl('messaging-groups-create', { channel_type: 'threaded', platform_id: 'news', name: 'News', is_group: 1, unknown_sender_policy: 'public' });
      await w.ncl('wirings-create', { channel_type: 'threaded', platform_id: 'news', agent_group: 'pal', engage_mode: 'mention', threads: 'true' });
      fs.writeFileSync(w.at('data/fake/fail.json'), '{"news":"no thread"}');
      await w.message('threaded', 'news', `the thread is gone ${script(out({ text: 'an answer' }), out({ operation: 'edit', messageId: 'pm-1', text: 'an edit' }))}`, { user: 'zed', group: true, mention: true, thread: 't1' });
      for (const recurrence of ['0 9 * * MON-FRI', '0 9 * JAN,jul *', '0 9 * * 5-7', '0 9 * * 5,7', '0 9,/6 * * *', '/20,5 9 * * *', '0 9 L * *', '0 9 L,15 * *', '0 9 * * 5L', '0 9 * * 1#2', '@daily', '0 0 9 * * *', '0 9 31 2 *', '0 9 * * 8', '0 9 ? * 1/2', '0  9 * *  1,,2', '0 9 * *']) {
        const made = await w.ncl('tasks-create', { group: pal.id, name: 'odd', prompt: 'x', recurrence });
        if (made) w.name(`odd ${recurrence}`, made.series_id);
      }
      await w.ncl('groups-delete', { id: pal.id });
    },
  },

  'a locked network': {
    env: 'NANOCLAW_EGRESS_LOCKDOWN=true\n',
    files: { 'data/community-portal.json': '{}' },
    async play(w) {
      await start(w);
      w.note('the portal runs', fs.existsSync(w.at('data/community-portal-runtime.lock')));
      const networks = path.join(w.docker, 'networks');
      await say(w, 'hello');
      await say(w, 'is it still locked?');
      for (const state of ['{"nanoclaw-egress":{"internal":false}}', '{"nanoclaw-egress":{"internal":true,"stuck":true}}', '{"broken":true}', '{}']) {
        await w.stop();
        fs.writeFileSync(networks, state);
        await w.start();
        await say(w, `with ${state} ${script({ exit: 0 })}`);
      }
    },
  },

  'an old installation, and a gateway that is gone': {
    async play(w) {
      const pal = await start(w);
      await w.ncl('status');
      const plain = await w.ncl('messaging-groups-create', { channel_type: 'plain', platform_id: 'p1', unknown_sender_policy: 'public' });
      const other = await w.ncl('messaging-groups-create', { channel_type: 'plain', platform_id: 'p2', unknown_sender_policy: 'public' });
      const wire = (chat) => w.ncl('wirings-create', { messaging_group_id: chat.id, agent_group: 'pal', session_mode: 'agent-shared', engage_mode: 'pattern', engage_pattern: '.' });
      await wire(plain);
      await w.message('plain', 'p1', 'hello');
      await w.ncl('messaging-groups-delete', { id: plain.id });
      await w.ncl('sessions-list');
      await wire(other);
      await w.message('plain', 'p2', 'and from here');
      await w.ncl('sessions-list');
      await w.stop();
      const claude = w.at('data/v2-sessions', pal.id, '.claude-shared');
      fs.writeFileSync(path.join(claude, 'settings.json'), JSON.stringify({ model: 'x', autoMemoryEnabled: true, env: { A: '1' }, hooks: { SessionStart: [{ hooks: [{ type: 'command', command: 'bun /app/src/memory-hook.ts' }, { type: 'command', command: 'mine' }] }] } }));
      fs.symlinkSync('/app/skills/gone', path.join(claude, 'skills/gone'));
      fs.unlinkSync(path.join(claude, 'skills/welcome'));
      fs.mkdirSync(path.join(claude, 'skills/welcome'));
      w.broken = 'gateway-url';
      await w.start();
      await say(w, 'is anyone there?');
      w.broken = undefined;
      await w.settle(9000);
      await say(w, 'and now?');
      await w.stop();
      fs.writeFileSync(path.join(claude, 'settings.json'), 'not json');
      await w.start();
      await w.ncl('groups-restart', { id: pal.id, message: 'again' });
      await w.settle();
    },
  },
};
