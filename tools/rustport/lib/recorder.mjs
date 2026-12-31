/** Loaded into the test process. Appends every distinct serializable call to RUSTPORT_RECORD_DIR. */
import fs from 'node:fs';
import path from 'node:path';

import { encodeArguments } from './codec.mjs';

// Tests may mock timers, fs and globals, so take what is needed before they run.
const { appendFileSync } = fs;
const dir = process.env.RUSTPORT_RECORD_DIR;
const maxPerFunction = 400;
const maxBytes = 32 * 1024;
const seen = (globalThis.__rustportSeen ??= new Map());
const file = dir && path.join(dir, `${process.pid}-${process.hrtime.bigint()}.jsonl`);

globalThis.__rustportWrap = (id, fn) =>
  new Proxy(fn, {
    apply(target, self, args) {
      if (dir) {
        const calls = seen.get(id) ?? seen.set(id, new Set()).get(id);
        if (calls.size < maxPerFunction) {
          try {
            const line = JSON.stringify({ fn: id, args: encodeArguments(args) });
            if (line.length <= maxBytes && !calls.has(line)) {
              calls.add(line);
              appendFileSync(file, `${line}\n`);
            }
          } catch {
            // Not serializable: a callback, a handle or a class instance. A scenario has to cover it.
          }
        }
      }
      return Reflect.apply(target, self, args);
    },
  });
