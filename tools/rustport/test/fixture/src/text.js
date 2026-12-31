import fs from 'node:fs';

import { SEPARATOR } from './shared.js';

export function shorten(text, limit) {
  if (limit < 1) throw new Error(`bad limit ${limit}`);
  return text.length > limit ? text.slice(0, limit) + '…' : text;
}

export const join = (parts) => parts.join(SEPARATOR);

export function stamp() {
  return new Date().toISOString();
}

export function save(file, text) {
  fs.writeFileSync(file, shorten(text, 5));
}
