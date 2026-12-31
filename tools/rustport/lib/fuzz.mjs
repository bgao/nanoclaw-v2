import { compareResult } from './verify.mjs';
import { CLOCK, loadCases } from './record.mjs';
import { runOriginal, runPort } from './probe.mjs';

/** Small deterministic generator, so a seed reproduces a run. */
export function random(seed) {
  let s = seed >>> 0 || 1;
  return (n) => {
    s ^= s << 13;
    s ^= s >>> 17;
    s ^= s << 5;
    return (s >>> 0) % n;
  };
}

const PIECES = ['', ' ', '\n', '\t', '\r\n', '\u00a0', '\ufeff', '\u202f', '0', '-1', '007', '1e3', '0x10', 'null', 'é', 'İ', 'ß', '漢字', '👩‍👩‍👧', '😀', '"', "'", '\\', '/', '../', '@', ':', '-', '--', '.', '<', '>', '&', '*', '_', '`', '[x](y)', '{', '}', '\u0000', '\u200b'];
const NUMBERS = [0, 1, -1, 2, 0.5, 1.005, 1e21, 1e-7, 2 ** 31, 2 ** 53, -(2 ** 53)];

export function mutate(value, pick) {
  if (typeof value === 'string') {
    const chars = [...value];
    const at = pick(chars.length + 1);
    const piece = PIECES[pick(PIECES.length)];
    switch (pick(7)) {
      case 0: return [...chars.slice(0, at), piece, ...chars.slice(at)].join('');
      case 1: return chars.slice(0, at).join('');
      case 2: return chars.slice(at).join('');
      case 3: return [...chars.slice(0, at), piece, ...chars.slice(at + 1)].join('');
      case 4: return pick(2) ? value.toUpperCase() : value.toLowerCase();
      case 5: return piece;
      default: return value + value.slice(0, 200);
    }
  }
  if (typeof value === 'number') return pick(3) ? NUMBERS[pick(NUMBERS.length)] : value + 1;
  if (typeof value === 'boolean') return !value;
  if (value === null || typeof value !== 'object' || value.$) return value;
  if (Array.isArray(value)) {
    if (!value.length) return value;
    const at = pick(value.length);
    const copy = [...value];
    if (pick(5) === 0) copy.splice(at, 1);
    else if (pick(6) === 0) copy.splice(at, 0, copy[at]);
    else copy[at] = mutate(copy[at], pick);
    return copy;
  }
  const keys = Object.keys(value);
  if (!keys.length) return value;
  const key = keys[pick(keys.length)];
  if (pick(6) === 0) return Object.fromEntries(Object.entries(value).filter(([k]) => k !== key));
  return { ...value, [key]: mutate(value[key], pick) };
}

/** Arguments keep their count and outer types, so a mutation stays within what the types allow. */
export async function fuzz(config, ids, ported, { perFunction = 60, seed = 1, skip = [] } = {}) {
  const pick = random(seed);
  const byFunction = Map.groupBy(ids.flatMap((id) => loadCases(config, id)).filter((c) => ported.has(c.fn) && !skip.includes(c.fn)), (c) => c.fn);
  const inputs = [];
  for (const [fn, cases] of byFunction) {
    const seen = new Set(cases.map((c) => JSON.stringify(c.args)));
    for (let i = 0; i < perFunction; i++) {
      const base = cases[pick(cases.length)].args;
      if (!base.length) break;
      let args = base;
      for (let n = 1 + pick(3); n > 0; n--) {
        const at = pick(args.length);
        args = args.map((arg, index) => (index === at ? mutate(arg, pick) : arg));
      }
      const key = JSON.stringify(args);
      if (!seen.has(key)) inputs.push({ fn, args });
      seen.add(key);
    }
  }
  if (!inputs.length) return { checked: 0, functions: 0, failures: [] };
  const requests = inputs.map((c, id) => ({ id, clock: CLOCK, steps: [{ call: c.fn, args: c.args }] }));
  const [original, port] = await Promise.all([runOriginal(config, requests), runPort(config, requests)]);
  const failures = [];
  let outside = 0;
  inputs.forEach((c, id) => {
    const expected = original.get(id).results[0];
    // A JavaScript TypeError means the input broke the declared types, which Rust would not accept either.
    if (/is not a function|Cannot (read|convert|destructure)|is not iterable|undefined is not|must be of type|The "\w+" argument/.test(expected.err ?? '')) return void outside++;
    const answer = port.get(id).results[0];
    // The probe refuses arguments the Rust signature has no room for, such as a fraction for a count.
    if (/^argument \d+/.test(answer.err ?? '')) return void outside++;
    const found = compareResult(expected, answer);
    if (found) failures.push({ ...c, difference: found });
  });
  return { checked: inputs.length - outside, outside, functions: byFunction.size, failures };
}
