// Runs the channels in src/channels/, and the community portal, for the Rust host. The protocol is in src/channels/sidecar.rs.
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { createInterface } from 'node:readline';

const send = ((write) => (line) => write(JSON.stringify(line) + '\n'))(process.stdout.write.bind(process.stdout));
// The channels log to standard output, which carries the protocol here.
process.stdout.write = (chunk) => {
  send({ event: 'output', text: String(chunk) });
  return true;
};

const built = (file) => import(pathToFileURL(path.resolve('dist', file)).href);
const { initDb } = await built('db/connection.js');
const { CENTRAL_DB_PATH } = await built('config.js');
const registry = await built('channels/channel-registry.js');
const { isThreadNotFoundError } = await built('channels/adapter.js');
const { CardTooLongError } = await built('channels/ask-question.js');
await initDb(CENTRAL_DB_PATH, { role: 'host' });
await built('channels/index.js');

// The host has a terminal channel of its own.
registry.registerChannelAdapter('cli', { factory: () => null });

const OPTIONAL = ['setTyping', 'openDM', 'subscribe', 'resolveConversation', 'resolveChannelName'];
const answers = new Map();
let actions = 0;

for (const name of registry.getRegisteredChannelNames()) {
  if (name === 'cli') continue;
  const declared = registry.hasDeclaredChannelDefaults(name);
  send({ event: 'declared', name, defaults: declared ? registry.getChannelDefaults(name) : null });
}

await registry.initChannelAdapters((adapter) => {
  const { channelType } = adapter;
  const key = adapter.instance ?? channelType;
  return {
    onInbound: (platformId, threadId, message) =>
      send({ event: 'message', key, channelType, platformId, threadId: threadId ?? null, message }),
    onInboundEvent: (inbound) => send({ event: 'messageFor', channelType, inbound }),
    onMetadata: (platformId, name, isGroup) => send({ event: 'metadata', channelType, platformId, name, isGroup }),
    onAction: (questionId, value, userId, address) =>
      new Promise((resolve) => {
        const id = ++actions;
        answers.set(id, resolve);
        const response = {
          questionId,
          value,
          userId,
          channelType,
          instance: address?.instance ?? key,
          messageId: address?.messageId,
          platformId: address?.platformId ?? '',
          threadId: address?.threadId ?? null,
        };
        send({ event: 'action', id, response });
      }),
  };
});

const { getWebhookStatus } = await built('webhook-server.js');
let webhook = 'null';
const sendWebhook = () => {
  const now = JSON.stringify(getWebhookStatus());
  if (now !== webhook) send({ event: 'webhook', status: JSON.parse(now) });
  webhook = now;
};

const connected = new Map();
for (const adapter of registry.getActiveAdapters()) {
  const key = adapter.instance ?? adapter.channelType;
  connected.set(key, true);
  send({
    event: 'started',
    key,
    channelType: adapter.channelType,
    supportsThreads: adapter.supportsThreads,
    defaults: adapter.defaults ?? null,
    abilities: OPTIONAL.filter((method) => typeof adapter[method] === 'function'),
  });
}
setInterval(() => {
  for (const [key, before] of connected) {
    const now = registry.getChannelAdapterExact(key)?.isConnected() ?? false;
    if (now !== before) send({ event: 'connection', key, connected: now });
    connected.set(key, now);
  }
  sendWebhook();
}, 1000).unref();
sendWebhook();
send({ event: 'ready' });

async function call({ id, key, method, args }) {
  try {
    const adapter = registry.getChannelAdapterExact(key);
    if (method === 'deliver') {
      const files = args[2].files?.map(({ filename, data }) => ({ filename, data: Buffer.from(data, 'base64') }));
      args[2] = { ...args[2], files };
    }
    send({ id, value: (await adapter[method](...args)) ?? null });
  } catch (err) {
    const kind = isThreadNotFoundError(err) ? 'thread-gone' : err instanceof CardTooLongError ? 'too-long' : undefined;
    send({ id, error: { message: err instanceof Error ? err.message : String(err), kind } });
  }
}

// Reads its own files, and connects once this checkout is signed in at the portal.
const { startPortalRuntime } = await built('modules/community-portal/runtime.js');
const portal = startPortalRuntime({ log: (event) => console.log('Community portal', JSON.stringify(event)) });

async function stop() {
  await portal.stop().catch(() => {});
  await registry.teardownChannelAdapters();
  process.exit(0);
}

const lines = createInterface({ input: process.stdin });
lines.on('line', (text) => {
  const line = JSON.parse(text);
  if (line.stop) void stop();
  else if (line.action !== undefined) {
    answers.get(line.action)?.(line.outcome);
    answers.delete(line.action);
  } else void call(line);
});
// The host is gone.
lines.on('close', () => void stop());
