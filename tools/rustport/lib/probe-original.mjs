/**
 * Runs inside the original's runtime. Reads JSON lines:
 *   {"id", "clock", "steps": [{"call":"path#name","args":[]} | {"on":"ref","call":"method"} | {"new":"path#Class"} | {"advance":ms}]}
 * With "watch", an answer says "changes" when the call changed what it was given.
 * Answers {"id","results":[{"ok":value}|{"err":message}]}. "as" keeps a step's value for later {"$":"ref"} arguments.
 */
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

import { Opaque, decode, encode } from './codec.mjs';

const root = process.env.RUSTPORT_ROOT;
const RealDate = Date;
let now = null;
const clock = () => now ?? RealDate.now();
globalThis.Date = new Proxy(RealDate, {
  construct: (target, args, self) => Reflect.construct(target, args.length ? args : [clock()], self),
  apply: () => new RealDate(clock()).toString(),
  get: (target, key) => (key === 'now' ? clock : Reflect.get(target, key)),
});
RealDate.prototype.constructor = globalThis.Date;

// The original may log to stdout, so answers go to their own file.
const answers = fs.openSync(process.env.RUSTPORT_ANSWERS, 'a');

/** Symbols have the name of the declaration, which may be exported under another. */
function exportedAs(file, name) {
  const text = fs.readFileSync(path.join(root, file), 'utf8').replace(/\/\*[^]*?\*\/|\/\/.*/g, ' ');
  if (new RegExp(`\\bexport\\s+default\\s+(?:(?:async\\s+)?function\\*?\\s*|class\\s+)?${name}\\b`).test(text)) return 'default';
  return text.match(new RegExp(`\\bexport\\s*\\{[^}]*\\b${name}\\s+as\\s+(\\w+)`))?.[1];
}

/** Describes the arguments, and everything in them, each time it is called. What `encode` leaves out counts here. */
function camera(args) {
  const ids = new Map();
  const id = (object) => ids.get(object) ?? ids.set(object, ids.size).get(object);
  return () => {
    const seen = new Map();
    const see = (value) => {
      if (value === null || !['object', 'function'].includes(typeof value)) return `${typeof value} ${Object.is(value, -0) ? '-0' : String(value)}`;
      if (seen.has(value)) return id(value);
      seen.set(value, null);
      const fields = Reflect.ownKeys(value).map((key) => {
        const property = Object.getOwnPropertyDescriptor(value, key);
        return [String(key), property.get ? id(property.get) : see(property.value)];
      });
      let inside = null;
      if (value instanceof Map) inside = [...value].map((entry) => entry.map(see));
      if (value instanceof Set) inside = [...value].map(see);
      if (value instanceof RealDate) inside = value.getTime();
      seen.set(value, [fields, inside]);
      return id(value);
    };
    return JSON.stringify([args.map(see), [...seen].map(([object, content]) => [id(object), content])]);
  };
}

async function lookup(symbol) {
  const [file, name] = symbol.split('#');
  const module = await import(pathToFileURL(path.join(root, file)).href);
  const exported = name in module ? name : exportedAs(file, name);
  if (!(exported in module)) throw new Error(`${symbol} is not exported`);
  return module[exported];
}

for (const line of fs.readFileSync(process.env.RUSTPORT_REQUESTS, 'utf8').split('\n')) {
  if (!line) continue;
  const request = JSON.parse(line);
  now = request.clock ?? null;
  const refs = {};
  const results = [];
  for (const step of request.steps) {
    if ('advance' in step) {
      now += step.advance;
      continue;
    }
    let result;
    let changes = false;
    try {
      const args = (step.args ?? []).map((arg) => decode(arg, refs));
      let value;
      if (step.new) value = new (await lookup(step.new))(...args);
      else if (step.on) value = await refs[step.on][step.call](...args);
      else if (step.get) value = await lookup(step.get);
      else {
        const fn = await lookup(step.call);
        const picture = request.watch ? camera(args) : () => null;
        const before = picture();
        try {
          value = await fn(...args);
        } finally {
          changes = before !== picture();
        }
      }
      if (step.as) refs[step.as] = value;
      try {
        result = step.as && !step.show ? { ok: null } : { ok: encode(value) };
      } catch (error) {
        if (!(error instanceof Opaque)) throw error;
        result = { opaque: error.message };
      }
    } catch (error) {
      result = { err: String(error instanceof Error ? error.message : error).toWellFormed() };
    }
    results.push(changes ? { ...result, changes } : result);
  }
  fs.writeSync(answers, JSON.stringify({ id: request.id, results }) + '\n');
}
process.exit(0);
