/**
 * Runs inside the original's runtime. Reads JSON lines:
 *   {"id", "clock", "steps": [{"call":"path#name","args":[]} | {"on":"ref","call":"method"} | {"new":"path#Class"} | {"advance":ms}]}
 * and answers {"id","results":[{"ok":value}|{"err":message}]}. "as" keeps a step's value for later {"$":"ref"} arguments.
 */
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

import { Opaque, decode, encode } from './codec.mjs';

const root = process.env.RUSTPORT_ROOT;
const RealDate = Date;
let now = null;
globalThis.Date = class Date extends RealDate {
  constructor(...args) {
    if (args.length === 0 && now !== null) super(now);
    else super(...args);
  }
  static now() {
    return now ?? RealDate.now();
  }
};

// The original may log to stdout, so answers go to their own file.
const answers = fs.openSync(process.env.RUSTPORT_ANSWERS, 'a');

async function lookup(symbol) {
  const [file, name] = symbol.split('#');
  const module = await import(pathToFileURL(path.join(root, file)).href);
  if (!(name in module)) throw new Error(`${symbol} is not exported`);
  return module[name];
}

for (const line of fs.readFileSync(process.env.RUSTPORT_REQUESTS, 'utf8').split('\n')) {
  if (!line) continue;
  const request = JSON.parse(line);
  now = request.clock ?? null;
  const refs = {};
  const results = [];
  for (const step of request.steps) {
    if (step.advance) {
      now += step.advance;
      continue;
    }
    let result;
    try {
      const args = (step.args ?? []).map((arg) => decode(arg, refs));
      let value;
      if (step.new) value = new (await lookup(step.new))(...args);
      else if (step.on) value = await refs[step.on][step.call](...args);
      else if (step.get) value = await lookup(step.get);
      else value = await (await lookup(step.call))(...args);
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
    results.push(result);
  }
  fs.writeSync(answers, JSON.stringify({ id: request.id, results }) + '\n');
}
process.exit(0);
