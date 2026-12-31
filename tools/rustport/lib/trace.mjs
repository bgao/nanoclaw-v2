import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { loadTypescript } from './config.mjs';
import { runtimeExports } from './gate.mjs';
import { UserError, readJson, run, writeJson } from './util.mjs';

const coversFile = (config, comparison) => config.file('covers', `${comparison.name}.json`);

/** What a comparison exercises: measured by `trace`, or else as listed in the config. */
export const coversOf = (config, comparison) => comparison.covers ?? readJson(coversFile(config, comparison), []);

/**
 * Play a comparison against a copy of the original that notes every function it enters. Its
 * script takes the original from $RUSTPORT_ORIGINAL when that is set.
 *
 * Returns, per module it touched, the functions it never entered: what to write a scenario for.
 */
export async function trace(config, inventory, name) {
  const comparison = config.comparisons.find((c) => c.name === name);
  if (!comparison) throw new UserError(`No comparison is called ${name}. There are: ${config.comparisons.map((c) => c.name).join(', ')}`);
  const scratch = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'rustport-trace-')));
  try {
    const log = path.join(scratch, 'entered');
    fs.writeFileSync(log, '');
    const functions = copyWithNotes(config, inventory, path.join(scratch, 'original'), log);
    const result = await run(comparison.run, { cwd: config.root, env: { RUSTPORT_ORIGINAL: path.join(scratch, 'original') } });
    if (result.code !== 0) throw new UserError(`${comparison.run.join(' ')} failed:\n${(result.stdout + result.stderr).slice(-6000)}`);
    const entered = new Set(fs.readFileSync(log, 'utf8').split('\n'));
    const covers = Object.values(inventory.modules).flatMap(runtimeExports).map((e) => e.symbol).filter((symbol) => entered.has(symbol));
    writeJson(coversFile(config, comparison), covers.sort());
    const touched = new Set([...entered].map((symbol) => symbol.split('#')[0]));
    return { covers, missed: functions.filter((symbol) => touched.has(symbol.split('#')[0]) && !entered.has(symbol)) };
  } finally {
    fs.rmSync(scratch, { recursive: true, force: true });
  }
}

/** Folders without a module of the original are linked, all others are copied. */
function copyWithNotes(config, inventory, to, log) {
  const ts = loadTypescript(config);
  const modules = new Set(Object.keys(inventory.modules));
  const holds = new Set([...modules].flatMap((id) => id.split('/').map((_, i, parts) => parts.slice(0, i).join('/'))));
  const functions = [];
  const copy = (dir) => {
    fs.mkdirSync(path.join(to, dir), { recursive: true });
    for (const entry of fs.readdirSync(path.join(config.root, dir), { withFileTypes: true })) {
      const id = dir ? `${dir}/${entry.name}` : entry.name;
      const from = path.join(config.root, id);
      if (entry.isDirectory() && holds.has(id)) copy(id);
      else if (modules.has(id)) {
        const noted = withNotes(ts, id, fs.readFileSync(from, 'utf8'), log);
        functions.push(...noted.functions);
        fs.writeFileSync(path.join(to, id), noted.text);
      } else if (entry.isFile() && dir) fs.copyFileSync(from, path.join(to, id));
      else fs.symlinkSync(from, path.join(to, id));
    }
  };
  copy('');
  return functions;
}

/** Every function notes the top-level name it belongs to, and a method its own name as well. */
function withNotes(ts, id, text, log) {
  const file = ts.createSourceFile(id, text, ts.ScriptTarget.Latest, true);
  const inserts = [];
  const functions = new Set();
  const visit = (node, name) => {
    if (ts.isFunctionLike(node) && node.body) {
      const method = ts.isClassElement(node) && node.name ? `${name}.${node.name.getText()}` : undefined;
      functions.add(method ?? name);
      const names = [name, method].filter(Boolean).map((n) => JSON.stringify(`${id}#${n}`));
      if (ts.isBlock(node.body)) {
        // After any "use strict", which has to stay first.
        const first = node.body.statements.find((s) => !(ts.isExpressionStatement(s) && ts.isStringLiteral(s.expression)));
        inserts.push([first ? first.getStart() : node.body.getStart() + 1, names.map((n) => `__entered(${n});`).join('')]);
      } else {
        inserts.push([node.body.getStart(), `(${names.map((n) => `__entered(${n}), `).join('')}`], [node.body.getEnd(), ')']);
      }
    }
    ts.forEachChild(node, (child) => visit(child, name));
  };
  for (const statement of file.statements) {
    if (ts.isVariableStatement(statement)) statement.declarationList.declarations.forEach((d) => visit(d, d.name.getText()));
    else if (statement.name) visit(statement, statement.name.getText());
    else if (ts.isExportAssignment(statement)) visit(statement.expression, 'default');
    else if (ts.isFunctionDeclaration(statement)) visit(statement, 'default');
  }
  let noted = text;
  for (const [at, note] of inserts.sort(([a], [b]) => b - a)) noted = noted.slice(0, at) + note + noted.slice(at);
  // At the end, so that line numbers and a leading "#!" stay as they are. A function, so it is hoisted.
  noted += `\nfunction __entered(name) {
  const seen = (globalThis.__entered_names ??= new Set());
  if (seen.has(name)) return;
  seen.add(name);
  process.getBuiltinModule('node:fs').appendFileSync(${JSON.stringify(log)}, name + '\\n');
}\n`;
  return { text: noted, functions: [...functions].map((name) => `${id}#${name}`) };
}
