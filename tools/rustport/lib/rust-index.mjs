import fs from 'node:fs';
import path from 'node:path';

import { globToRegExp, readJson, walk } from './util.mjs';

/** `path#{a,b}` stands for several symbols of one module. */
export function expand(marker) {
  return [...marker.matchAll(/([^\s,#{}]+)#(?:\{([^}]*)\}|([\w$.<>]+))/g)].flatMap(([, file, many, one]) =>
    (many ? many.split(',').map((s) => s.trim()).filter(Boolean) : [one]).map((name) => `${file}#${name}`),
  );
}

/**
 * Read traceability comments from the Rust sources:
 *   `/// ts: src/a.ts#name`        this item ports that export
 *   `// verifies: src/a.ts#name`   the test right below checks it
 */
export function indexRust(config) {
  const ports = new Map();
  const tests = new Map();
  const stubs = [];
  const dir = path.join(config.root, config.rust.dir);
  if (!fs.existsSync(dir)) return { ports, tests, stubs };
  walk(dir, (file) => {
    if (!file.endsWith('.rs')) return;
    const local = path.relative(config.root, file).split(path.sep).join('/');
    const lines = fs.readFileSync(file, 'utf8').split('\n');
    lines.forEach((line, i) => {
      const port = /^\s*\/\/[/!]?\s*ts:\s*(.+)$/.exec(line);
      if (port) for (const symbol of expand(port[1])) push(ports, symbol, { file: local, line: i + 1, item: itemAfter(lines, i) });
      const test = /^\s*\/\/[/!]?\s*verifies:\s*(.+)$/.exec(line);
      if (test) {
        const near = lines.slice(i + 1, i + 6).findIndex((l) => /#\[(tokio::)?test\b/.test(l));
        if (near >= 0) for (const symbol of expand(test[1])) push(tests, symbol, { file: local, line: i + 1 });
      }
      if (/\b(todo|unimplemented)!\s*\(/.test(line.replace(/\/\/.*$/, ''))) stubs.push({ file: local, line: i + 1 });
    });
  });
  return { ports, tests, stubs };
}

const push = (map, key, value) => (map.has(key) ? map.get(key).push(value) : map.set(key, [value]));

/** The signature below a marker, for work orders of later slices. */
function itemAfter(lines, from) {
  let text = '';
  for (let i = from + 1; i < Math.min(lines.length, from + 40); i++) {
    if (!text && /^\s*(\/\/|#\[|$)/.test(lines[i])) continue;
    text += `${lines[i].trim()} `;
    if (/[{;]\s*$/.test(lines[i])) break;
  }
  return text.replace(/\s*[{;]\s*$/, '').trim();
}

/** Inputs whose answer depends on the original's JavaScript engine, listed one by one with "args". */
export function loadWaivedInputs(config) {
  const list = readJson(config.file('waivers.json'), []).filter((waiver) => waiver.args);
  const keys = new Set(list.map((waiver) => JSON.stringify([waiver.symbol, waiver.args])));
  return (symbol, args) => keys.has(JSON.stringify([symbol, args]));
}

export function loadWaivers(config) {
  const list = readJson(config.file('waivers.json'), []);
  for (const waiver of list) if (!waiver.symbol || !waiver.reason) throw new Error('Every waiver needs "symbol" and "reason"');
  return (symbol) => list.find((waiver) => !waiver.args && globToRegExp(waiver.symbol).test(symbol));
}
