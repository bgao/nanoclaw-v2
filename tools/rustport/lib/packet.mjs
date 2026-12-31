import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { loadCases } from './record.mjs';
import { runtimeExports } from './gate.mjs';
import { indexRust } from './rust-index.mjs';
import { HAZARD_NOTES } from './scan.mjs';

const guide = fileURLToPath(new URL('../GUIDE.md', import.meta.url));

/** One self-contained work order: everything a worker needs, and nothing about other slices. */
export function packet(config, inventory, slice, { feedback } = {}) {
  const { ports } = indexRust(config);
  const out = [`# Port slice ${slice.id} to Rust`, '', fs.readFileSync(guide, 'utf8').trim(), ''];
  const extra = config.file('RULES.md');
  if (fs.existsSync(extra)) out.push('## Rules of this project', '', fs.readFileSync(extra, 'utf8').trim(), '');
  if (feedback) out.push('## The last attempt did not pass', '', feedback, '');

  out.push('## Symbols to account for', '', '| Symbol | Kind | Evidence the gate expects |', '| --- | --- | --- |');
  for (const id of slice.modules) {
    const recorded = Map.groupBy(loadCases(config, id), (c) => c.fn);
    for (const entry of runtimeExports(inventory.modules[id])) {
      const cases = recorded.get(entry.symbol)?.length;
      const need = cases ? `register in the probe, ${cases} recorded cases` : ['const', 'enum'].includes(entry.kind) ? 'marker' : 'scenario or marked test';
      out.push(`| \`${entry.symbol}\` | ${entry.kind} | ${need} |`);
    }
  }

  const used = new Set(slice.modules.flatMap((id) => inventory.modules[id].imports.map((i) => i.id)).filter((id) => !slice.modules.includes(id)));
  const signatures = [...ports].filter(([symbol]) => used.has(symbol.split('#')[0]));
  if (signatures.length) {
    out.push('', '## Already ported dependencies', '');
    for (const [symbol, [place]] of signatures) out.push(`- \`${symbol}\` in ${place.file}:${place.line}: \`${place.item}\``);
  }

  for (const id of slice.modules) {
    const module = inventory.modules[id];
    out.push('', `## ${id}`, '');
    if (module.packages.length) out.push(`External packages: ${module.packages.join(', ')}`, '');
    const hazards = Object.entries(module.hazards);
    if (hazards.length) {
      out.push('Watch for:', '');
      for (const [kind, lines] of hazards) out.push(`- lines ${lines.join(', ')}: ${HAZARD_NOTES[kind]}`);
      out.push('');
    }
    out.push('```ts', fs.readFileSync(path.join(config.root, id), 'utf8').trimEnd(), '```');
    const test = path.join(config.root, id.replace(/\.(\w+)$/, '.test.$1'));
    if (fs.existsSync(test)) out.push('', `Tests: \`${path.relative(config.root, test)}\``);
  }
  return out.join('\n') + '\n';
}
