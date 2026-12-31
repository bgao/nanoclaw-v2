/**
 * Values cross the language boundary as JSON. What JSON cannot say is tagged:
 *   {"$":"undefined"} {"$":"number","v":"NaN"} {"$":"bigint","v":"1"} {"$":"Date","v":0}
 *   {"$":"bytes","v":"00ff"} {"$":"Map","v":[[k,v]]} {"$":"Set","v":[v]} {"$":"Error","v":"message"}
 * An undefined property is dropped, so `{a: undefined}` equals `{}`.
 */
export class Opaque extends Error {}

const wellFormed = (text) => (text.isWellFormed() ? text : text.toWellFormed());

export function encode(value, seen = new Set()) {
  switch (typeof value) {
    case 'string':
      return wellFormed(value);
    case 'boolean':
      return value;
    case 'undefined':
      return { $: 'undefined' };
    case 'bigint':
      return { $: 'bigint', v: String(value) };
    case 'number':
      if (Object.is(value, -0)) return { $: 'number', v: '-0' };
      return Number.isFinite(value) ? value : { $: 'number', v: String(value) };
    case 'object':
      break;
    default:
      throw new Opaque(typeof value);
  }
  if (value === null) return null;
  if (seen.has(value)) throw new Opaque('cycle');
  seen.add(value);
  try {
    if (Array.isArray(value)) return Array.from(value, (item) => encode(item, seen));
    if (value instanceof Uint8Array) return { $: 'bytes', v: Buffer.from(value).toString('hex') };
    if (value instanceof Map) return { $: 'Map', v: [...value].map(([k, v]) => [encode(k, seen), encode(v, seen)]) };
    if (value instanceof Set) return { $: 'Set', v: [...value].map((item) => encode(item, seen)) };
    // The other side has only the message, so an error with more than that is not the same there.
    if (value instanceof Error && Reflect.ownKeys(value).some((key) => !OF_EVERY_ERROR.has(key))) throw new Opaque('Error with fields');
    if (value instanceof Error) return { $: 'Error', v: wellFormed(value.message) };
    // `Date` can be frozen, and so replaced, in the process that encodes.
    if (Object.prototype.toString.call(value) === '[object Date]') {
      const time = value.getTime();
      return { $: 'Date', v: Number.isNaN(time) ? null : time };
    }
    const proto = Object.getPrototypeOf(value);
    if (proto !== null && Object.getPrototypeOf(proto) !== null) throw new Opaque(proto.constructor?.name ?? 'object');
    // Without a prototype, `__proto__` is a key like any other.
    const out = Object.create(null);
    for (const key of Object.keys(value)) {
      if (value[key] !== undefined) out[wellFormed(key)] = encode(value[key], seen);
    }
    return '$' in out ? { $: 'object', v: Object.entries(out) } : out;
  } finally {
    seen.delete(value);
  }
}

/** `message`, and where it happened: the rest is how Bun says that. */
const OF_EVERY_ERROR = new Set(['message', 'stack', 'line', 'column', 'sourceURL', 'originalLine', 'originalColumn']);

/**
 * The arguments of a call that is about to happen. Reading them must change nothing, and the copy
 * must be what the function saw: no getters, no symbol keys, and no object that is there twice.
 */
export function encodeArguments(args) {
  const met = new Set();
  const check = (value) => {
    if (value === null || typeof value !== 'object') return;
    if (met.has(value)) throw new Opaque('shared');
    met.add(value);
    if (Object.getOwnPropertySymbols(value).length) throw new Opaque('symbol key');
    if (value instanceof Map) return value.forEach((item, key) => (check(key), check(item)));
    if (value instanceof Set) return value.forEach(check);
    if (value instanceof Uint8Array) return;
    for (const property of Object.values(Object.getOwnPropertyDescriptors(value))) {
      if (property.enumerable && property.get) throw new Opaque('getter');
      if (property.enumerable) check(property.value);
    }
  };
  check(args);
  return args.map((arg) => encode(arg));
}

export function decode(value, refs = {}) {
  if (value === null || typeof value !== 'object') return value;
  if (Array.isArray(value)) return value.map((item) => decode(item, refs));
  switch (value.$) {
    case undefined:
      return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, decode(item, refs)]));
    case 'undefined':
      return undefined;
    case 'number':
      return value.v === '-0' ? -0 : Number(value.v);
    case 'bigint':
      return BigInt(value.v);
    case 'Date':
      return new Date(value.v ?? NaN);
    case 'bytes':
      return Buffer.from(value.v, 'hex');
    case 'Map':
      return new Map(value.v.map(([k, v]) => [decode(k, refs), decode(v, refs)]));
    case 'Set':
      return new Set(value.v.map((item) => decode(item, refs)));
    case 'Error':
      return new Error(value.v);
    case 'object':
      return Object.fromEntries(value.v.map(([k, v]) => [k, decode(v, refs)]));
    case 'ref':
      if (!(value.v in refs)) throw new Error(`unknown ref ${value.v}`);
      return refs[value.v];
    default:
      throw new Error(`unknown tag ${value.$}`);
  }
}

/** First difference between two encoded values, or null. Key order counts only when `ordered`. */
export function difference(a, b, { ordered = false } = {}, at = '$') {
  if (Object.is(a, b)) return null;
  const show = (value) => {
    const text = JSON.stringify(value) ?? 'missing';
    return text.length > 300 ? `${text.slice(0, 300)}...` : text;
  };
  const mismatch = `${at}: original ${show(a)}, Rust ${show(b)}`;
  if (a === null || b === null || typeof a !== 'object' || typeof b !== 'object') return mismatch;
  if (Array.isArray(a) !== Array.isArray(b)) return mismatch;
  if (Array.isArray(a)) {
    if (a.length !== b.length) return `${at}: original has ${a.length} items, Rust ${b.length}: ${show(a)} vs ${show(b)}`;
    for (let i = 0; i < a.length; i++) {
      const found = difference(a[i], b[i], { ordered }, `${at}[${i}]`);
      if (found) return found;
    }
    return null;
  }
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  for (const key of new Set([...keysA, ...keysB])) {
    if (!Object.hasOwn(a, key) || !Object.hasOwn(b, key)) {
      return `${at}.${key}: original ${show(a[key])}, Rust ${show(b[key])}`;
    }
    const found = difference(a[key], b[key], { ordered }, `${at}.${key}`);
    if (found) return found;
  }
  if (ordered && keysA.some((key, i) => key !== keysB[i])) return `${at}: key order ${keysA} vs ${keysB}`;
  return null;
}
