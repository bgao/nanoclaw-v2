import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';

import { UserError, matchesAny, readJson, walk } from './util.mjs';

export const CONFIG_NAME = 'rustport.config.json';

export function loadConfig(start = process.cwd()) {
  let dir = path.resolve(start);
  while (!fs.existsSync(path.join(dir, CONFIG_NAME))) {
    const parent = path.dirname(dir);
    if (parent === dir) throw new UserError(`No ${CONFIG_NAME} here or in a parent folder. Run "rustport init".`);
    dir = parent;
  }
  const raw = readJson(path.join(dir, CONFIG_NAME));
  if (!raw.sources?.length) throw new UserError(`${CONFIG_NAME} needs at least one entry in "sources"`);
  const config = {
    root: dir,
    sliceLines: 600,
    casesPerFunction: 40,
    generated: {},
    assumePure: [],
    normalize: [],
    comparisons: [],
    ...raw,
    rust: { dir: 'rust', probe: ['rust/target/debug/probe'], checks: [], ...raw.rust },
    stateDir: path.join(dir, raw.state ?? 'rustport'),
  };
  config.file = (...parts) => path.join(config.stateDir, ...parts);
  return config;
}

export function sourceFiles(config, source) {
  const files = [];
  const base = path.join(config.root, source.root ?? '.');
  walk(base, (file) => {
    const local = path.relative(base, file).split(path.sep).join('/');
    if (matchesAny(local, source.include) && !matchesAny(local, source.exclude)) files.push(file);
  });
  return files.sort();
}

export const toId = (config, file) => path.relative(config.root, file).split(path.sep).join('/');

export function sourceOf(config, id) {
  const owner = config.sources.find((source) => {
    const root = path.posix.join(source.root ?? '.', '.').replace(/\/$/, '');
    const local = root === '.' ? id : id.startsWith(`${root}/`) ? id.slice(root.length + 1) : null;
    return local !== null && matchesAny(local, source.include);
  });
  if (!owner) throw new UserError(`${id} is not in any configured source`);
  return owner;
}

/** The target project's own compiler, so its syntax is always understood. */
export function loadTypescript(config) {
  for (const source of config.sources) {
    try {
      return createRequire(path.join(config.root, source.root ?? '.', 'package.json'))('typescript');
    } catch {
      // Try the next source root.
    }
  }
  throw new UserError('Cannot load "typescript" from any source root. Install the project dependencies first.');
}
