import assert from 'node:assert/strict';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';

import { decode, difference, encode, encodeArguments } from '../lib/codec.mjs';
import { loadConfig } from '../lib/config.mjs';
import { mutate, random } from '../lib/fuzz.mjs';
import { gate, loadLedger, moduleState } from '../lib/gate.mjs';
import { instrument } from '../lib/instrument.mjs';
import { packet } from '../lib/packet.mjs';
import { components, plan } from '../lib/plan.mjs';
import { runOriginal } from '../lib/probe.mjs';
import { buildCases, refuseSecrets, saveCases } from '../lib/record.mjs';
import { expand } from '../lib/rust-index.mjs';
import { scan } from '../lib/scan.mjs';
import { trace } from '../lib/trace.mjs';
import { globToRegExp, plainEnv, run } from '../lib/util.mjs';
import { recordScenarios } from '../lib/verify.mjs';

const fixture = fileURLToPath(new URL('./fixture', import.meta.url));
const ts = createRequire(import.meta.url)('typescript');
const dirs = [];
after(() => dirs.forEach((dir) => fs.rmSync(dir, { recursive: true, force: true })));

/** The port is a Node script here: the harness only sees the probe protocol, so no compiler is needed. */
const PROBE = `
import fs from 'node:fs';
const ported = {
  'src/text.js#shorten': ([text, limit]) => {
    if (limit < 1) throw new Error('bad limit ' + limit);
    return text.length > limit ? text.slice(0, limit) + '…' : text;
  },
  'src/text.js#join': ([parts]) => parts.join(', '),
  'src/text.js#stamp': (args, now) => new Date(now).toISOString(),
  'src/text.js#save': ([file, text]) => { fs.writeFileSync(file, text.slice(0, 5) + '…'); return { $: 'undefined' }; },
};
if (process.argv.includes('--list')) console.log(Object.keys(ported).join('\\n'));
else for (const line of fs.readFileSync(0, 'utf8').split('\\n').filter(Boolean)) {
  const { id, clock, steps } = JSON.parse(line);
  const results = steps.map((s) => { try { return { ok: ported[s.call](s.args ?? [], clock) }; } catch (e) { return { err: e.message }; } });
  console.log(JSON.stringify({ id, results }));
}
`;
const PORT = `/// ts: src/shared.js#SEPARATOR
const SEPARATOR: &str = ", ";
/// ts: src/text.js#{shorten,join}
fn shorten() {}
/// ts: src/text.js#stamp
/// ts: src/text.js#save
fn save(file: &Path) {
}
`;

function project() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'rustport-test-'));
  dirs.push(dir);
  fs.cpSync(fixture, dir, { recursive: true });
  fs.symlinkSync(path.dirname(path.dirname(createRequire(import.meta.url).resolve('typescript/package.json'))), path.join(dir, 'node_modules'));
  fs.writeFileSync(path.join(dir, 'package.json'), '{"type":"module"}');
  fs.mkdirSync(path.join(dir, 'port'));
  fs.writeFileSync(path.join(dir, 'port/lib.rs'), PORT);
  fs.writeFileSync(path.join(dir, 'probe.mjs'), PROBE);
  const config = loadConfig(dir);
  return { dir, config, inventory: scan(config) };
}
const calls = [
  { fn: 'src/text.js#shorten', args: ['hello', 3] },
  { fn: 'src/text.js#shorten', args: ['hi', 0] },
  { fn: 'src/text.js#join', args: [['a', 'b']] },
  { fn: 'src/text.js#stamp', args: [] },
  { fn: 'src/text.js#save', args: ['/etc/should-never-run', 'x'] },
];
const saveScenario = {
  steps: [{ call: 'src/text.js#save', args: ['out.txt', 'a long text'] }],
  observe: { files: ['*.txt'] },
};

test('values survive the trip between languages', () => {
  const value = { a: [undefined, NaN, -0, 10n], d: new Date(5), m: new Map([[1, new Set(['x'])]]), b: new Uint8Array([255]), $: 'x' };
  assert.deepEqual(encode(decode(encode(value))), encode(value));
  assert.throws(() => encode({ f: () => {} }));
  assert.equal(difference({ a: [1, 2] }, { a: [1, 2] }), null);
  assert.match(difference({ a: null }, {}), /\$\.a: original null, Rust missing/);
});

test('what a copy would change is not recorded', () => {
  assert.equal(JSON.stringify(encode(JSON.parse('{"__proto__":1}'))), '{"__proto__":1}');
  assert.throws(() => encode(Object.assign(new Error('missing'), { code: 'ENOENT' })), /fields/);
  assert.throws(() => encode(Object.defineProperty(new Error('missing'), 'code', { value: 'ENOENT' })), /fields/);
  assert.throws(() => encode(new Error('missing', { cause: 1 })), /fields/);
  assert.deepEqual(encode(new TypeError('missing')), { $: 'Error', v: 'missing' });
  const shared = {};
  assert.throws(() => encodeArguments([shared, { shared }]), /shared/);
  const list = [];
  assert.throws(() => encodeArguments([new Set([list]), list]), /shared/);
  assert.throws(() => encodeArguments([{ [Symbol('brand')]: 1 }]), /symbol/);
  assert.match(difference({ '': 1, '\0': 1 }, { '\0': 1, '': 1 }, { ordered: true }), /key order/);
  let reads = 0;
  assert.throws(() => encodeArguments([{ get value() { return ++reads; } }]), /getter/);
  assert.equal(reads, 0);
  assert.equal(JSON.stringify(encodeArguments([1, { a: [2] }])), '[1,{"a":[2]}]');
});

test('the original is found under any name and has a working clock', async () => {
  const { dir, config } = project();
  fs.writeFileSync(path.join(dir, 'src/names.js'), 'function local(x) { return x + 1; }\nexport { local /* that is */ as other }; // renamed\nexport default function main() { return [Date().slice(0, 15), Date.now(), new Date() instanceof Date, new Date(5).getTime()]; }\n');
  const steps = [{ call: 'src/names.js#local', args: [2] }, { advance: 0 }, { call: 'src/names.js#main', args: [] }];
  const { results } = (await runOriginal(config, [{ id: 0, clock: 86_400_000, steps }])).get(0);
  assert.deepEqual(results, [{ ok: 3 }, { ok: ['Fri Jan 02 1970', 86_400_000, true, 5] }]);
});

test('a command that takes too long ends with all it started', async () => {
  const began = Date.now();
  const result = await run(['sh', '-c', 'sleep 60 & echo $!; wait'], { timeoutMs: 300 });
  assert.ok(result.timedOut && Date.now() - began < 10_000);
  assert.notEqual(result.code, 0);
  // Gone, or a zombie where nobody collects them.
  const isGone = async (pid) => assert.match((await run(['ps', '-o', 'stat=', '-p', pid])).stdout, /^(Z.*)?\s*$/);
  await isGone(result.stdout.trim());
  // Also when it shares our terminal.
  const { dir } = project();
  const note = path.join(dir, 'pid');
  const started = Date.now();
  const shared = await run(['sh', '-c', `sleep 60 & echo $! > ${note}; wait`], { timeoutMs: 300, inherit: true });
  assert.ok(shared.timedOut && shared.code !== 0 && Date.now() - started < 10_000);
  await isGone(fs.readFileSync(note, 'utf8').trim());
});

test('instrumented code records calls and keeps line numbers', () => {
  const source = 'export function a(x) { return x }\nexport const b = (x) => a(x) + 1;\nfunction c() {}\nexport { c } // end';
  const out = instrument(ts, source, 'm.js', 'm.js');
  assert.deepEqual(out.split('\n').length - 2, source.split('\n').length);
  assert.match(out, /export const b = \(globalThis/);
  assert.match(out, /;c = /);
  assert.equal(instrument(ts, 'export const x = 1;', 'm.js', 'm.js'), null);
  assert.match(instrument(ts, 'export default (x) => x + 1;', 'm.js', 'm.js'), /export default \(globalThis.*"m\.js#default"/);
  const wrapped = instrument(ts, 'export const label = () => label.name;', 'm.js', 'm.js').replace('export ', '');
  assert.equal(new Function(`${wrapped}\nreturn label();`)(), 'label');
});

test('effects decide what may be replayed', () => {
  const { inventory } = project();
  const by = Object.fromEntries(inventory.modules['src/text.js'].exports.map((e) => [e.name, e]));
  assert.deepEqual([by.shorten.replayable, by.join.replayable, by.stamp.replayable, by.save.replayable], [true, true, true, false]);
  assert.deepEqual(by.save.effects, ['fs']);
});

test('slices put dependencies first and keep cycles whole', () => {
  const edges = { a: ['b'], b: ['c'], c: ['b'], d: [] };
  assert.deepEqual(components(Object.keys(edges), (id) => edges[id]), [['b', 'c'], ['a'], ['d']]);
  const { config, inventory } = project();
  assert.deepEqual(plan(config, inventory).slices.map((s) => s.modules), [['src/shared.js'], ['src/text.js']]);
});

test('a slice passes only with a faithful port, and goes stale when the original changes', async () => {
  const { dir, config, inventory } = project();
  const { cases } = await buildCases(config, inventory, calls);
  assert.equal(cases.length, 4, 'the function that writes files is not replayed');
  saveCases(config, inventory, cases);
  const ids = Object.keys(inventory.modules);

  let verdict = await gate(config, inventory, ids);
  assert.deepEqual(verdict.problems.map((p) => p.split('.')[0]), ['No evidence for src/text'], verdict.problems.join('\n'));

  fs.mkdirSync(config.file('scenarios'), { recursive: true });
  fs.writeFileSync(config.file('scenarios/save.json'), JSON.stringify(saveScenario));
  await recordScenarios(config, [{ name: 'save', ...saveScenario }], () => {});
  verdict = await gate(config, inventory, ids);
  assert.deepEqual(verdict.problems, []);
  assert.equal(verdict.evidence['src/text.js'].save, 'scenario');

  fs.writeFileSync(path.join(dir, 'probe.mjs'), PROBE.replace("+ '…' : text", "+ '...' : text").replace("text.slice(0, 5) + '…'", 'text'));
  verdict = await gate(config, inventory, ids);
  assert.match(verdict.problems.join('\n'), /1 differences in src\/text.js#shorten/);
  assert.match(verdict.problems.join('\n'), /Scenario save: files.out.txt/);

  // Recorded answers count only while the original still gives them.
  fs.writeFileSync(path.join(dir, 'probe.mjs'), PROBE);
  const text = fs.readFileSync(path.join(dir, 'src/text.js'), 'utf8');
  fs.writeFileSync(path.join(dir, 'src/text.js'), text.replaceAll('…', '~'));
  verdict = await gate(config, scan(config), ids);
  assert.match(verdict.problems.join('\n'), /recorded cases of src\/text.js#shorten are out of date/);
  assert.match(verdict.problems.join('\n'), /Scenario save: the golden result is out of date/);

  fs.appendFileSync(path.join(dir, 'src/text.js'), '\n// changed\n');
  assert.equal(moduleState(loadLedger(config), scan(config).modules['src/text.js']), 'stale');
});

test('a comparison counts for the functions it is seen to enter', async () => {
  const { dir, config, inventory } = project();
  fs.writeFileSync(path.join(dir, 'compare.mjs'), `
    import path from 'node:path';
    import { pathToFileURL } from 'node:url';
    const { save } = await import(pathToFileURL(path.resolve(process.env.RUSTPORT_ORIGINAL ?? '.', 'src/text.js')));
    save('compared.txt', 'x');
    process.exitCode = (await import('node:fs')).existsSync('broken') ? 1 : 0;`);
  config.comparisons = [{ name: 'whole', run: [process.execPath, 'compare.mjs'] }];
  saveCases(config, inventory, (await buildCases(config, inventory, calls)).cases);
  const { covers, missed } = await trace(config, inventory, 'whole');
  assert.deepEqual(covers, ['src/text.js#save', 'src/text.js#shorten']);
  assert.ok(missed.includes('src/text.js#join'), missed.join());
  const ids = Object.keys(inventory.modules);
  assert.deepEqual((await gate(config, inventory, ids)).problems, []);

  fs.writeFileSync(path.join(dir, 'broken'), '');
  const { problems } = await gate(config, inventory, ids);
  assert.match(problems.join('\n'), /compare.mjs failed/);
  assert.match(problems.join('\n'), /No evidence for src\/text.js#save/);
});

test('a waiver with an input excuses that input only', async () => {
  const { config, inventory } = project();
  const wrong = (args) => ({ fn: 'src/text.js#join', args, out: { ok: 'not what the port says' } });
  saveCases(config, inventory, [wrong([['a', 'b']]), wrong([['c']])]);
  fs.writeFileSync(config.file('waivers.json'), JSON.stringify([{ symbol: 'src/text.js#join', args: [['a', 'b']], reason: 'engine' }]));
  const text = (await gate(config, inventory, ['src/text.js'])).problems.join('\n');
  assert.match(text, /1 differences in src\/text.js#join/);
  assert.match(text, /args \[\["c"\]\]/);
});

test('missing exports, unknown markers and stubs are refused', async () => {
  const { dir, config, inventory } = project();
  fs.writeFileSync(path.join(dir, 'port/lib.rs'), '/// ts: src/text.js#{shorten,gone}\nfn shorten() { todo!() }\n');
  const { problems } = await gate(config, inventory, ['src/text.js']);
  const text = problems.join('\n');
  assert.match(text, /names src\/text.js#gone/);
  assert.match(text, /Not ported: src\/text.js#join/);
  assert.match(text, /Stub left in port\/lib.rs:2/);
});

test('a work order carries the source, the evidence needed and ported signatures', () => {
  const { config, inventory } = project();
  const text = packet(config, inventory, { id: 's002', modules: ['src/text.js'] });
  assert.match(text, /`src\/text.js#save` \| function \| scenario or marked test/);
  assert.match(text, /src\/shared.js#SEPARATOR` in port\/lib.rs:1: `const SEPARATOR: &str = ", "`/);
  assert.match(text, /export function shorten/);
});

test('nothing of this machine gets into the recorded cases', () => {
  const env = { API_TOKEN: 'a-real-secret-0123456789', SHORT: 'x' };
  assert.throws(() => refuseSecrets([{ fn: 'a.ts#f', args: [{ deep: `Bearer ${env.API_TOKEN}` }] }], env), /API_TOKEN.*Nothing was saved/);
  refuseSecrets([{ fn: 'a.ts#f', args: ['x'] }], env);
  const before = process.env.API_TOKEN;
  process.env.API_TOKEN = env.API_TOKEN;
  after(() => (before === undefined ? delete process.env.API_TOKEN : (process.env.API_TOKEN = before)));
  assert.ok(!('API_TOKEN' in plainEnv()) && plainEnv({ A: '1' }).A === '1' && 'PATH' in plainEnv());
});

test('the command line accepts every option its help names', async () => {
  const cli = fileURLToPath(new URL('../rustport.mjs', import.meta.url));
  const help = await run(['node', cli, '--help'], { cwd: os.tmpdir() });
  const options = [...new Set(help.stdout.match(/--[a-z][a-z-]*/g))];
  assert.ok(options.includes('--allow-failures'));
  // `1` is the value of an option that takes one, and a plain word after any other.
  const results = await Promise.all(options.map((option) => run(['node', cli, option, '1', '--help'], { cwd: os.tmpdir() })));
  assert.deepEqual(options.filter((_, i) => results[i].code !== 0), []);
});

test('a wrapped default function can still be called before its module has run', async () => {
  const { dir } = project();
  const text = "import './early.js';\nexport default/* note */function () { return 1; }\n(() => {})();\n";
  fs.writeFileSync(path.join(dir, 'src/late.js'), instrument(ts, text, 'late.js', 'late.js'));
  fs.writeFileSync(path.join(dir, 'src/early.js'), "import late from './late.js';\nif (late() !== 1) throw new Error('not 1');\n");
  const seen = [];
  globalThis.__rustportWrap = (id, fn) => (seen.push([id, fn.name]), fn);
  try {
    const { default: late } = await import(path.join(dir, 'src/late.js'));
    assert.equal(late(), 1);
  } finally {
    delete globalThis.__rustportWrap;
  }
  assert.deepEqual(seen, [['late.js#default', 'default']]);
});

test('a function that changes its arguments is not proven by its answers', async () => {
  const { dir, config } = project();
  const source = `export function grow(list) { list.push(1); }
export function hide(x) { x.hidden = undefined; }
export function link(x) { x.a = x.b; }
const state = { armed: false };
export function late(list, arm) { if (arm) state.armed = true; else if (state.armed && !list.length) list.push(1); return 0; }
export function look(x) { return x.a; }
export default () => 5;
`;
  fs.writeFileSync(path.join(dir, 'src/grow.js'), source);
  const inventory = scan(config);
  assert.ok(inventory.modules['src/grow.js'].exports.every((e) => e.replayable));
  const call = (name, ...args) => ({ fn: `src/grow.js#${name}`, args });
  const recorded = [
    call('grow', []), call('hide', {}), call('link', { a: {}, b: {} }),
    // Only the second replay, in the opposite order, sees this one change its list.
    call('late', [], false), call('late', [9], false), call('late', [], true),
    call('look', { a: [1] }), call('default'),
  ];
  const { cases } = await buildCases(config, inventory, recorded);
  assert.deepEqual(cases.map((c) => [c.fn, c.out]), [['src/grow.js#look', { ok: [1] }], ['src/grow.js#default', { ok: 5 }]]);
});

test('small helpers', () => {
  assert.deepEqual(expand('a.ts#{x, y}, b.ts#z'), ['a.ts#x', 'a.ts#y', 'b.ts#z']);
  assert.ok(globToRegExp('src/**/*.ts').test('src/a.ts') && globToRegExp('**/*.test.ts').test('a/b.test.ts'));
  assert.ok(!globToRegExp('src/*.ts').test('src/a/b.ts'));
  const a = random(7);
  const b = random(7);
  for (let i = 0; i < 50; i++) assert.deepEqual(mutate({ a: 'xy', b: [1] }, a), mutate({ a: 'xy', b: [1] }, b));
});
