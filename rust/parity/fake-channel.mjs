/** A chat platform for `host.mjs`: says what the script sends to its socket, and notes what it is told. */
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import readline from 'node:readline';
import { ThreadNotFoundError } from './adapter.js';
import { registerChannelAdapter } from './channel-registry.js';

const folder = path.resolve('data/fake');
const setups = new Map();
let sent = 0;
const note = (value) => fs.appendFileSync(path.join(folder, 'calls.jsonl'), JSON.stringify(value) + '\n');
const failures = () => JSON.parse(fs.existsSync(path.join(folder, 'fail.json')) ? fs.readFileSync(path.join(folder, 'fail.json'), 'utf8') : '{}');

const adapter = (key, channelType, extra) => ({
  name: channelType,
  channelType,
  ...(key === channelType ? {} : { instance: key }),
  supportsThreads: true,
  isConnected: () => true,
  async setup(config) {
    setups.set(key, config);
    if (setups.size === 1) listen();
  },
  async teardown() {},
  async deliver(platformId, threadId, message) {
    const files = message.files?.map(({ filename, data }) => ({ filename, data: Buffer.from(data).toString() }));
    note([key, 'deliver', platformId, threadId, { ...message, files }]);
    const failure = failures()[platformId];
    if (failure === 'no thread' && threadId) throw new ThreadNotFoundError('thread not found');
    if (failure && failure !== 'no thread') throw new Error(failure);
    return `pm-${++sent}`;
  },
  async openDM(handle) {
    note([key, 'openDM', handle]);
    return `dm-${handle}`;
  },
  async subscribe(...args) {
    note([key, 'subscribe', ...args]);
  },
  async resolveChannelName(platformId) {
    return platformId.startsWith('unnamed') ? null : `Name of ${platformId}`;
  },
  ...extra,
});

function listen() {
  const socket = path.join(folder, 'channel.sock');
  fs.rmSync(socket, { force: true });
  net
    .createServer((client) => {
      readline.createInterface({ input: client }).on('line', async (line) => {
        const [key, method, ...args] = JSON.parse(line);
        const value = await setups.get(key)[method](...args);
        client.end(JSON.stringify(value ?? null) + '\n');
      });
    })
    .listen(socket);
}

const context = { threads: true, unknownSenderPolicy: 'request_approval' };
const defaults = {
  dm: { ...context, engageMode: 'pattern', engagePattern: '.', threads: false },
  group: { ...context, engageMode: 'mention-sticky', sessionMode: 'per-thread' },
  mentions: 'platform',
};
registerChannelAdapter('threaded', { factory: () => adapter('threaded', 'threaded', { defaults }), defaults });
registerChannelAdapter('threaded-two', { factory: () => adapter('threaded-two', 'threaded', { defaults }), defaults });
registerChannelAdapter('plain', { factory: () => adapter('plain', 'plain', { supportsThreads: false, openDM: undefined }) });
