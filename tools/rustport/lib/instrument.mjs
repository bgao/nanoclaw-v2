/**
 * Wrap a module's exported functions so a recorder can see their arguments.
 * Code is only added inside existing lines or after the last one, so stack traces keep their line numbers.
 */
export function instrument(ts, text, id, fileName) {
  const sf = ts.createSourceFile(fileName, text, ts.ScriptTarget.ESNext, true);
  const exported = new Set();
  const has = (n, kind) => n.modifiers?.some((m) => m.kind === kind);
  for (const statement of sf.statements) {
    if (ts.isExportDeclaration(statement) && !statement.moduleSpecifier && statement.exportClause && ts.isNamedExports(statement.exportClause)) {
      for (const e of statement.exportClause.elements) exported.add((e.propertyName ?? e.name).text);
    }
    if (!has(statement, ts.SyntaxKind.ExportKeyword)) continue;
    if (ts.isFunctionDeclaration(statement) && statement.name) exported.add(statement.name.text);
    if (ts.isVariableStatement(statement)) {
      for (const d of statement.declarationList.declarations) if (ts.isIdentifier(d.name)) exported.add(d.name.text);
    }
  }
  const wrap = (name) => `(globalThis.__rustportWrap||((i,f)=>f))(${JSON.stringify(`${id}#${name}`)},`;
  const inserts = [];
  let tail = '';
  for (const statement of sf.statements) {
    if (ts.isFunctionDeclaration(statement) && statement.body && !statement.asteriskToken && exported.has(statement.name?.text)) {
      tail += `;${statement.name.text} = ${wrap(statement.name.text)}${statement.name.text});`;
    }
    if (ts.isVariableStatement(statement)) {
      for (const d of statement.declarationList.declarations) {
        const fn = d.initializer;
        if (!ts.isIdentifier(d.name) || !exported.has(d.name.text) || !fn) continue;
        if (!ts.isArrowFunction(fn) && !(ts.isFunctionExpression(fn) && !fn.asteriskToken)) continue;
        inserts.push([fn.getStart(sf), wrap(d.name.text)], [fn.getEnd(), ')']);
      }
    }
  }
  if (!inserts.length && !tail) return null;
  let out = text;
  for (const [at, piece] of inserts.sort((a, b) => b[0] - a[0])) out = out.slice(0, at) + piece + out.slice(at);
  // A trailing line comment must not swallow the added code.
  return tail ? `${out}\n${tail}\n` : out;
}
