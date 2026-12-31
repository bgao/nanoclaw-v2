import { createRequire } from 'node:module';
import fs from 'node:fs';
import path from 'node:path';

import { loadTypescript, sourceFiles, sourceOf, toId } from './config.mjs';
import { matchesAny, sha, writeJson } from './util.mjs';

const BUILTINS = new Set(createRequire(import.meta.url)('node:module').builtinModules);
const BUILTIN_EFFECT = {
  fs: 'fs', 'fs/promises': 'fs', child_process: 'process', net: 'net', http: 'net', https: 'net', http2: 'net',
  dgram: 'net', dns: 'net', tls: 'net', crypto: 'crypto', os: 'env', sqlite: 'db', worker_threads: 'process',
  timers: 'timers', 'timers/promises': 'timers', readline: 'process',
};
/** Builtins whose use alone is not an effect. */
const PURE_BUILTINS = new Set(['path', 'url', 'util', 'buffer', 'querystring', 'string_decoder', 'assert', 'module']);
const PURE_CRYPTO = new Set(['createHash', 'createHmac', 'timingSafeEqual']);
const GLOBAL_EFFECT = {
  fetch: 'net', WebSocket: 'net', setTimeout: 'timers', setInterval: 'timers', setImmediate: 'timers',
  clearTimeout: 'timers', clearInterval: 'timers', queueMicrotask: 'timers', Bun: 'process',
  localStorage: 'dom', document: 'dom', window: 'dom',
};
/** Effects a frozen clock and an empty scratch folder make repeatable. */
export const REPLAYABLE = new Set(['time', 'console']);

export function scan(config) {
  const ts = loadTypescript(config);
  const modules = {};
  const nodes = new Map();
  const edges = new Map();

  for (const source of config.sources) {
    const files = sourceFiles(config, source);
    const base = path.join(config.root, source.root ?? '.');
    let options = { allowJs: true, checkJs: false, skipLibCheck: true, module: ts.ModuleKind.NodeNext, target: ts.ScriptTarget.ES2022 };
    if (source.tsconfig) {
      const file = path.join(base, source.tsconfig);
      const parsed = ts.parseJsonConfigFileContent(ts.readConfigFile(file, ts.sys.readFile).config, ts.sys, path.dirname(file));
      options = { ...parsed.options, allowJs: true, skipLibCheck: true };
    }
    const program = ts.createProgram(files, { ...options, noEmit: true, incremental: false, tsBuildInfoFile: undefined });
    const checker = program.getTypeChecker();
    for (const file of files) {
      const id = toId(config, file);
      if (config.generated[id]) continue;
      modules[id] = scanModule({ ts, config, checker, program, options, sf: program.getSourceFile(file), id, nodes, edges });
    }
  }

  const effects = closeEffects(nodes, edges);
  for (const module of Object.values(modules)) {
    for (const entry of module.exports) {
      if (entry.kind === 'type') continue;
      entry.effects = [...(effects.get(entry.symbol) ?? [])].sort();
      entry.replayable = entry.kind === 'function' && !entry.generator && entry.effects.every((e) => REPLAYABLE.has(e));
    }
    module.initEffects = [...(effects.get(`${module.id}#<init>`) ?? [])].sort();
  }
  const inventory = { modules };
  writeJson(config.file('inventory.json'), inventory);
  return inventory;
}

function closeEffects(nodes, edges) {
  const result = new Map([...nodes].map(([id, own]) => [id, new Set(own)]));
  for (let changed = true; changed; ) {
    changed = false;
    for (const [from, targets] of edges) {
      const mine = result.get(from);
      if (!mine) continue;
      for (const to of targets) {
        for (const effect of result.get(to) ?? []) {
          if (!mine.has(effect)) {
            mine.add(effect);
            changed = true;
          }
        }
      }
    }
  }
  return result;
}

function scanModule({ ts, config, checker, program, options, sf, id, nodes, edges }) {
  const text = sf.text;
  const lines = text.split('\n').length;
  const code = text.split('\n').filter((line) => line.trim() && !/^\s*(\/\/|\/?\*)/.test(line)).length;
  const imports = [];
  const packages = new Set();
  const builtins = new Set();
  const inProject = (file) => {
    const target = toId(config, file);
    if (target.startsWith('..') || target.includes('node_modules/')) return null;
    const real = config.generated[target] ?? target;
    try {
      sourceOf(config, real);
      return real;
    } catch {
      return null;
    }
  };

  const addImport = (specifier, typeOnly, dynamic) => {
    const bare = specifier.replace(/^node:/, '');
    if (BUILTINS.has(bare)) return void builtins.add(bare);
    const resolved = ts.resolveModuleName(specifier, sf.fileName, options, ts.sys).resolvedModule;
    const target = resolved && inProject(resolved.resolvedFileName);
    if (target) imports.push({ id: target, typeOnly, ...(dynamic && { dynamic }) });
    else packages.add(specifier.startsWith('@') ? specifier.split('/').slice(0, 2).join('/') : specifier.split('/')[0]);
  };

  for (const statement of sf.statements) {
    if (ts.isImportDeclaration(statement)) {
      const clause = statement.importClause;
      const named = clause?.namedBindings;
      const typeOnly = Boolean(
        clause &&
          (clause.isTypeOnly ||
            (!clause.name && named && ts.isNamedImports(named) && named.elements.length > 0 && named.elements.every((e) => e.isTypeOnly))),
      );
      addImport(statement.moduleSpecifier.text, typeOnly);
    } else if (ts.isExportDeclaration(statement) && statement.moduleSpecifier) {
      addImport(statement.moduleSpecifier.text, statement.isTypeOnly);
    }
  }

  // Names of top-level declarations, so uses can be linked to them.
  const node = (name) => {
    const key = `${id}#${name}`;
    if (!nodes.has(key)) nodes.set(key, new Set());
    return key;
  };
  const init = node('<init>');
  const link = (from, to) => {
    if (!edges.has(from)) edges.set(from, new Set());
    edges.get(from).add(to);
  };
  const assumed = matchesAny(id, config.assumePure);

  const visitUses = (root, owner) => {
    const own = nodes.get(owner);
    const visit = (n) => {
      if (ts.isTypeNode(n) || ts.isInterfaceDeclaration(n) || ts.isTypeAliasDeclaration(n)) return;
      if (ts.isCallExpression(n) && n.expression.kind === ts.SyntaxKind.ImportKeyword) {
        own.add('dynamic-import');
        if (n.arguments[0] && ts.isStringLiteral(n.arguments[0])) addImport(n.arguments[0].text, false, true);
      }
      if (ts.isNewExpression(n) && n.expression.getText(sf) === 'Date' && !n.arguments?.length) own.add('time');
      if (ts.isPropertyAccessExpression(n)) {
        const whole = n.getText(sf);
        if (whole === 'Date.now' || whole === 'performance.now') own.add('time');
        if (whole === 'Math.random') own.add('random');
      }
      if (ts.isIdentifier(n) && !(ts.isPropertyAccessExpression(n.parent) && n.parent.name === n) && !isDeclarationName(ts, n)) {
        classify(n, own, owner);
      }
      ts.forEachChild(n, visit);
    };
    if (!assumed) visit(root);
  };

  const classify = (n, own, owner) => {
    let symbol = checker.getSymbolAtLocation(n);
    if (ts.isShorthandPropertyAssignment(n.parent)) symbol = checker.getShorthandAssignmentValueSymbol(n.parent);
    if (!symbol) return;
    const importing = importedFrom(ts, symbol);
    if (importing) {
      const bare = importing.specifier.replace(/^node:/, '');
      if (BUILTINS.has(bare)) {
        if (PURE_BUILTINS.has(bare)) return;
        const member =
          importing.name ?? (ts.isPropertyAccessExpression(n.parent) && n.parent.expression === n ? n.parent.name.text : null);
        if (bare === 'crypto' && member && PURE_CRYPTO.has(member)) return;
        own.add(bare === 'crypto' ? 'random' : (BUILTIN_EFFECT[bare] ?? `node:${bare}`));
        return;
      }
      symbol = symbol.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(symbol) : symbol;
      const target = symbol.declarations?.[0]?.getSourceFile();
      const targetId = target && inProject(target.fileName);
      if (!targetId) own.add(`pkg:${importing.specifier}`);
      else if (symbol.flags & ts.SymbolFlags.ValueModule) own.add('namespace-import');
      else link(owner, `${targetId}#${symbol.name === 'default' ? 'default' : symbol.name}`);
      return;
    }
    const declaration = symbol.valueDeclaration;
    if (!declaration) return;
    const from = declaration.getSourceFile();
    if (from !== sf) {
      if (n.text === 'process') {
        const member = ts.isPropertyAccessExpression(n.parent) ? n.parent.name.text : '';
        own.add(['stdout', 'stderr'].includes(member) ? 'console' : ['env', 'cwd', 'platform', 'arch', 'getuid'].includes(member) ? 'env' : 'process');
      } else if (n.text === 'console') own.add('console');
      else if (n.text === 'crypto') own.add('random');
      else if (GLOBAL_EFFECT[n.text]) own.add(GLOBAL_EFFECT[n.text]);
      return;
    }
    const top = topLevelName(ts, declaration, sf);
    if (!top) return;
    if (top.mutable) own.add('state');
    link(owner, `${id}#${top.name}`);
  };

  const exported = new Set((checker.getExportsOfModule(checker.getSymbolAtLocation(sf) ?? { exports: new Map() }) ?? []).map((s) => s));
  const exports = [];
  for (const symbol of exported) {
    const target = symbol.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(symbol) : symbol;
    const declaration = target.valueDeclaration ?? target.declarations?.[0];
    if (!declaration || declaration.getSourceFile() !== sf) continue; // A re-export belongs to the module that declares it.
    exports.push(describeExport(ts, checker, sf, id, symbol.name, target, declaration));
  }
  exports.sort((a, b) => a.line - b.line);

  for (const statement of sf.statements) {
    if (ts.isImportDeclaration(statement) || ts.isInterfaceDeclaration(statement) || ts.isTypeAliasDeclaration(statement)) continue;
    if ((ts.isFunctionDeclaration(statement) || ts.isClassDeclaration(statement)) && statement.name) {
      visitUses(statement, node(statement.name.text));
    } else if (ts.isVariableStatement(statement)) {
      for (const declaration of statement.declarationList.declarations) {
        for (const name of boundNames(ts, declaration.name)) {
          const key = node(name);
          if (isMutableContainer(ts, declaration, checker)) nodes.get(key).add('state');
          visitUses(declaration, key);
          if (!declaration.initializer || !isFunctionLike(ts, declaration.initializer)) link(init, key);
        }
      }
    } else if (ts.isFunctionDeclaration(statement) || (ts.isExportAssignment(statement) && isFunctionLike(ts, statement.expression))) {
      visitUses(statement, node('default'));
    } else visitUses(statement, init);
  }

  return {
    id,
    hash: sha(text),
    lines,
    code,
    imports: dedupeImports(imports),
    packages: [...packages].sort(),
    builtins: [...builtins].sort(),
    exports,
    hazards: findHazards(ts, checker, sf),
  };
}

function dedupeImports(imports) {
  const byId = new Map();
  for (const entry of imports) {
    const seen = byId.get(entry.id);
    byId.set(entry.id, seen ? { ...seen, typeOnly: seen.typeOnly && entry.typeOnly } : entry);
  }
  return [...byId.values()].sort((a, b) => a.id.localeCompare(b.id));
}

const isFunctionLike = (ts, n) => ts.isArrowFunction(n) || ts.isFunctionExpression(n);

function isDeclarationName(ts, n) {
  const p = n.parent;
  return (
    (ts.isVariableDeclaration(p) || ts.isParameter(p) || ts.isFunctionDeclaration(p) || ts.isPropertyAssignment(p) ||
      ts.isMethodDeclaration(p) || ts.isPropertyDeclaration(p) || ts.isClassDeclaration(p)) && p.name === n
  );
}

function boundNames(ts, name) {
  if (ts.isIdentifier(name)) return [name.text];
  return name.elements.flatMap((element) => (element.name ? boundNames(ts, element.name) : []));
}

/** `const registry = new Map()` is module state even though the binding is constant. */
function isMutableContainer(ts, declaration, checker) {
  const value = declaration.initializer;
  if (!value) return false;
  if (ts.isNewExpression(value) && !value.arguments?.length) return true;
  return ts.isArrayLiteralExpression(value) && value.elements.length === 0;
}

function topLevelName(ts, declaration, sf) {
  let n = declaration;
  while (ts.isBindingElement(n) || ts.isObjectBindingPattern(n) || ts.isArrayBindingPattern(n)) n = n.parent;
  if (ts.isVariableDeclaration(n) && n.parent.parent.parent === sf) {
    const name = ts.isIdentifier(declaration.name) ? declaration.name.text : null;
    return name && { name, mutable: !(n.parent.flags & ts.NodeFlags.Const) };
  }
  if ((ts.isFunctionDeclaration(n) || ts.isClassDeclaration(n) || ts.isEnumDeclaration(n)) && n.parent === sf && n.name) {
    return { name: n.name.text, mutable: false };
  }
  return null;
}

function importedFrom(ts, symbol) {
  const declaration = symbol.declarations?.[0];
  if (!declaration) return null;
  let n = declaration;
  if (!ts.isImportSpecifier(n) && !ts.isImportClause(n) && !ts.isNamespaceImport(n)) return null;
  const name = ts.isImportSpecifier(n) ? (n.propertyName ?? n.name).text : null;
  while (!ts.isImportDeclaration(n)) n = n.parent;
  return { specifier: n.moduleSpecifier.text, name };
}

function describeExport(ts, checker, sf, id, name, symbol, declaration) {
  const line = sf.getLineAndCharacterOfPosition(declaration.getStart(sf)).line + 1;
  // Use the declared name, so a renamed export and its declaration share one symbol.
  const declared = declaration.name && ts.isIdentifier(declaration.name) ? declaration.name.text : name;
  const entry = { name, symbol: `${id}#${declared}`, line };
  if (ts.isInterfaceDeclaration(declaration) || ts.isTypeAliasDeclaration(declaration)) return { ...entry, kind: 'type' };
  if (ts.isClassDeclaration(declaration)) return { ...entry, kind: 'class' };
  if (ts.isEnumDeclaration(declaration)) return { ...entry, kind: 'enum' };
  const fn = ts.isFunctionDeclaration(declaration)
    ? declaration
    : ts.isExportAssignment(declaration) && isFunctionLike(ts, declaration.expression)
      ? declaration.expression
    : ts.isVariableDeclaration(declaration) && declaration.initializer && isFunctionLike(ts, declaration.initializer)
      ? declaration.initializer
      : null;
  if (!fn) return { ...entry, kind: 'const' };
  const signature = checker.getSignatureFromDeclaration(fn);
  return {
    ...entry,
    kind: 'function',
    signature: signature ? checker.signatureToString(signature, undefined, ts.TypeFormatFlags.NoTruncation) : undefined,
    ...(fn.asteriskToken && { generator: true }),
    ...(fn.modifiers?.some((m) => m.kind === ts.SyntaxKind.AsyncKeyword) && { async: true }),
  };
}

const HAZARDS = [
  ['regex-lookaround', 'Rust `regex` has no lookaround or backreferences. Use `fancy-regex` or rewrite by hand.'],
  ['regex-class', '`\\s`, `\\w`, `\\d`, `\\b` and `/i` differ between JavaScript and Rust. JavaScript `\\w` and `\\d` are ASCII only; `\\s` includes U+FEFF.'],
  ['string-index', 'JavaScript string lengths and offsets count UTF-16 units, not bytes or chars.'],
  ['default-sort', '`sort()` without a comparator orders by UTF-16 units; `localeCompare` is language aware.'],
  ['json-stringify', 'Object key order, undefined, NaN and escapes must match `JSON.stringify`.'],
  ['date-parse', '`new Date(text)` accepts more formats than RFC 3339, and gives Invalid Date instead of throwing.'],
  ['intl', 'Locale formatting must match ICU output, including U+202F before AM and PM.'],
  ['number-parse', '`Number()`, `parseInt` and `parseFloat` accept blanks, prefixes and trailing text that Rust `parse` rejects.'],
  ['truthiness', '`||` falls through on empty strings, 0 and NaN, not only on null. Check each operand type.'],
  ['concurrency', 'Interleaving at every `await` is observable. Keep the same order of effects and the same cancellation.'],
  ['process-hooks', 'Signal and exit handlers need an explicit owner in Rust.'],
];
export const HAZARD_NOTES = Object.fromEntries(HAZARDS);

function findHazards(ts, checker, sf) {
  const found = {};
  const add = (kind, n) => {
    const line = sf.getLineAndCharacterOfPosition(n.getStart(sf)).line + 1;
    const list = (found[kind] ??= []);
    if (!list.includes(line)) list.push(line);
  };
  const isString = (n) => {
    const type = checker.getTypeAtLocation(n);
    return (type.flags & ts.TypeFlags.StringLike) !== 0 || (type.isUnion?.() && type.types.some((t) => t.flags & ts.TypeFlags.StringLike));
  };
  const visit = (n) => {
    if (ts.isTypeNode(n)) return;
    if (n.kind === ts.SyntaxKind.RegularExpressionLiteral) {
      if (/\(\?<?[=!]|\\[1-9]|\\k</.test(n.text)) add('regex-lookaround', n);
      if (/\\[swdbSWDB]|\/[a-z]*i[a-z]*$/.test(n.text)) add('regex-class', n);
    }
    if (ts.isPropertyAccessExpression(n)) {
      const name = n.name.text;
      if (['length', 'slice', 'substring', 'substr', 'charAt', 'charCodeAt', 'indexOf', 'padEnd', 'padStart'].includes(name) && isString(n.expression)) add('string-index', n);
      if (name === 'localeCompare') add('default-sort', n);
      if (/^toLocale/.test(name)) add('intl', n);
      if (['race', 'all', 'allSettled', 'any'].includes(name) && n.expression.getText(sf) === 'Promise') add('concurrency', n);
      const whole = n.getText(sf);
      if (whole === 'JSON.stringify') add('json-stringify', n);
      if (whole === 'Date.parse') add('date-parse', n);
      if (whole === 'process.on' || whole === 'process.once') add('process-hooks', n);
      if (whole.startsWith('Intl.')) add('intl', n);
    }
    if (ts.isCallExpression(n)) {
      if (ts.isPropertyAccessExpression(n.expression) && ['sort', 'toSorted'].includes(n.expression.name.text) && !n.arguments.length) add('default-sort', n);
      if (ts.isIdentifier(n.expression) && ['Number', 'parseInt', 'parseFloat'].includes(n.expression.text)) add('number-parse', n);
    }
    if (ts.isNewExpression(n)) {
      const name = n.expression.getText(sf);
      if (name === 'Date' && n.arguments?.length) add('date-parse', n);
      if (['AbortController', 'EventEmitter', 'Promise'].includes(name)) add('concurrency', n);
    }
    if (ts.isBinaryExpression(n) && n.operatorToken.kind === ts.SyntaxKind.BarBarToken && isString(n.left)) add('truthiness', n);
    ts.forEachChild(n, visit);
  };
  visit(sf);
  return found;
}
