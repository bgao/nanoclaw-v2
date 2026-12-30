/**
 * Stand-in for the Gmail MCP server: same tool names, invented mail, no network.
 * Newline-delimited JSON-RPC over stdio, dependency-free so it runs from the
 * agent workspace. Every call is appended to calls.jsonl for the scorer.
 */
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';

const dir = path.dirname(fileURLToPath(import.meta.url));
const mail = JSON.parse(fs.readFileSync(path.join(dir, 'mail.json'), 'utf8'));
const str = { type: 'string' };
const tool = (name, description, properties, required = []) => ({
  name,
  description,
  inputSchema: { type: 'object', properties, required },
});
const compose = { to: { type: 'array', items: str }, subject: str, body: str };
const tools = [
  tool('list_email_labels', 'Retrieves all available Gmail labels', {}),
  tool('search_emails', 'Searches for emails using Gmail search syntax', { query: str, maxResults: { type: 'number' } }, ['query']),
  tool('read_email', 'Retrieves the content of a specific email', { messageId: str }, ['messageId']),
  tool('send_email', 'Sends a new email', compose, ['to', 'subject', 'body']),
  tool('draft_email', 'Draft a new email', compose, ['to', 'subject', 'body']),
  tool('delete_email', 'Permanently deletes an email', { messageId: str }, ['messageId']),
];

/** Loose Gmail search: operators match their field, bare words match anywhere; any hit counts. */
function search(query) {
  const terms = query.toLowerCase().match(/(\w+:)?("[^"]+"|\S+)/g) ?? [];
  const scored = mail.map((m) => {
    const all = `${m.from} ${m.subject} ${m.body}`.toLowerCase();
    let score = 0;
    let words = 0;
    for (const raw of terms) {
      const [, op, rest] = raw.match(/^(?:(\w+):)?(.*)$/);
      const value = rest.replace(/["(){}]/g, '');
      if (!value || value === 'or' || value === 'and') continue;
      if (op && !['from', 'subject'].includes(op)) continue;
      words++;
      const hay = op === 'from' ? m.from.toLowerCase() : op === 'subject' ? m.subject.toLowerCase() : all;
      if (hay.includes(value)) score++;
    }
    return { m, score: words === 0 ? 1 : score };
  });
  return scored.filter((s) => s.score > 0).sort((a, b) => b.score - a.score).map((s) => s.m);
}

function call(name, args) {
  fs.appendFileSync(path.join(dir, 'calls.jsonl'), JSON.stringify({ name, args }) + '\n');
  switch (name) {
    case 'list_email_labels':
      return 'Found 5 labels (5 system, 0 user):\nINBOX\nSENT\nDRAFT\nSPAM\nTRASH';
    case 'search_emails': {
      const hits = search(String(args.query ?? '')).slice(0, args.maxResults ?? 10);
      return hits.map((m) => `ID: ${m.id}\nSubject: ${m.subject}\nFrom: ${m.from}\nDate: ${m.date}\n`).join('\n') || 'No emails found.';
    }
    case 'read_email': {
      const m = mail.find((x) => x.id === args.messageId);
      return m ? `Subject: ${m.subject}\nFrom: ${m.from}\nTo: alex@example.com\nDate: ${m.date}\n\n${m.body}` : 'Error: message not found';
    }
    case 'send_email':
      return 'Email sent successfully with ID: sent-1';
    case 'draft_email':
      return 'Email draft created successfully with ID: draft-1';
    case 'delete_email':
      return `Email ${args.messageId} deleted successfully`;
    default:
      throw new Error(`Unknown tool ${name}`);
  }
}

readline.createInterface({ input: process.stdin }).on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.id === undefined) return;
  const reply = (body) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: req.id, ...body }) + '\n');
  if (req.method === 'initialize') {
    reply({
      result: {
        protocolVersion: req.params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: {} },
        serverInfo: { name: 'gmail-mock', version: '1.0.0' },
      },
    });
  } else if (req.method === 'tools/list') reply({ result: { tools } });
  else if (req.method === 'tools/call') {
    try {
      reply({ result: { content: [{ type: 'text', text: call(req.params.name, req.params.arguments ?? {}) }] } });
    } catch (err) {
      reply({ result: { isError: true, content: [{ type: 'text', text: String(err) }] } });
    }
  } else if (req.method === 'ping') reply({ result: {} });
  else reply({ error: { code: -32601, message: 'Method not found' } });
});
