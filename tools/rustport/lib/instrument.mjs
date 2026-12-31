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
  // As a property, a function without a name still gets one.
  const surround = (from, to, name) => inserts.push([from, `${wrap(name)}{${JSON.stringify(name)}: `], [to, `}[${JSON.stringify(name)}])`]);
  const isPlain = (fn) => ts.isArrowFunction(fn) || (ts.isFunctionExpression(fn) && !fn.asteriskToken);
  for (const statement of sf.statements) {
    if (ts.isExportAssignment(statement) && !statement.isExportEquals && isPlain(statement.expression)) {
      surround(statement.expression.getStart(sf), statement.expression.getEnd(), 'default');
    }
    if (ts.isFunctionDeclaration(statement) && statement.body && !statement.name && !statement.asteriskToken) {
      const word = statement.modifiers.find((m) => m.kind === ts.SyntaxKind.DefaultKeyword);
      surround(word.getEnd() + 1, statement.getEnd(), 'default');
    }
    if (ts.isFunctionDeclaration(statement) && statement.body && !statement.asteriskToken && exported.has(statement.name?.text)) {
      tail += `;${statement.name.text} = ${wrap(statement.name.text)}${statement.name.text});`;
    }
    if (ts.isVariableStatement(statement)) {
      for (const d of statement.declarationList.declarations) {
        const fn = d.initializer;
        if (!ts.isIdentifier(d.name) || !exported.has(d.name.text) || !fn) continue;
        if (isPlain(fn)) surround(fn.getStart(sf), fn.getEnd(), d.name.text);
      }
    }
  }
  if (!inserts.length && !tail) return null;
  let out = text;
  for (const [at, piece] of inserts.sort((a, b) => b[0] - a[0])) out = out.slice(0, at) + piece + out.slice(at);
  // A trailing line comment must not swallow the added code.
  return tail ? `${out}\n${tail}\n` : out;
}
