/** Reads and writes a session's mailbox as the host would. */
import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';

export function create(workspace, schema, { messages = [], destinations = [], routing, state = {} }) {
  fs.mkdirSync(workspace, { recursive: true });
  const inbound = new DatabaseSync(path.join(workspace, 'inbound.db'));
  inbound.exec(schema.INBOUND_SCHEMA);
  for (const d of destinations) {
    inbound
      .prepare('INSERT INTO destinations (name, display_name, type, channel_type, platform_id, agent_group_id) VALUES (?, ?, ?, ?, ?, ?)')
      .run(d.name, d.label ?? null, d.agent ? 'agent' : 'channel', d.agent ? null : d.channel, d.agent ? null : d.platform, d.agent ?? null);
  }
  if (routing) {
    inbound.prepare('INSERT INTO session_routing (id, channel_type, platform_id, thread_id) VALUES (1, ?, ?, ?)').run(...routing);
  }
  inbound.close();
  const outbound = new DatabaseSync(path.join(workspace, 'outbound.db'));
  outbound.exec(schema.OUTBOUND_SCHEMA);
  for (const [key, value] of Object.entries(state)) {
    outbound.prepare('INSERT INTO session_state (key, value, updated_at) VALUES (?, ?, ?)').run(key, value, '2026-01-01T00:00:00.000Z');
  }
  outbound.close();
  insert(path.join(workspace, 'inbound.db'), messages);
}

export function insert(file, messages) {
  const db = new DatabaseSync(file);
  db.exec('PRAGMA busy_timeout = 5000; BEGIN IMMEDIATE');
  for (const m of messages) {
    const seq = db.prepare('SELECT COALESCE(MAX(seq), 0) + 2 AS seq FROM messages_in').get().seq;
    db.prepare(
      'INSERT INTO messages_in (id, seq, kind, timestamp, trigger, platform_id, channel_type, thread_id, content, process_after) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)',
    ).run(m.id, seq, m.kind ?? 'chat', m.at ?? '2026-03-04T05:06:07.000Z', m.trigger ?? 1, m.platform === undefined ? 'C1' : m.platform, m.channel === undefined ? 'slack' : m.channel, m.thread ?? null,
      JSON.stringify(m.content ?? { sender: 'Ann', text: m.text }), m.due ?? null);
  }
  db.exec('COMMIT');
  db.close();
}

export function rows(file, sql) {
  const db = new DatabaseSync(file, { readOnly: true });
  db.exec('PRAGMA busy_timeout = 5000');
  const found = db.prepare(sql).all();
  db.close();
  return found;
}
