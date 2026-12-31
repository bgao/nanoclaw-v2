import path from 'node:path';

import { writeJson } from './util.mjs';

/** Tarjan's algorithm. Components come out with dependencies first. */
export function components(ids, edgesOf) {
  const index = new Map();
  const low = new Map();
  const onStack = new Set();
  const stack = [];
  const out = [];
  const visit = (root) => {
    const work = [{ id: root, next: 0 }];
    while (work.length) {
      const frame = work.at(-1);
      const { id } = frame;
      if (frame.next === 0) {
        index.set(id, index.size);
        low.set(id, index.get(id));
        stack.push(id);
        onStack.add(id);
      }
      const edges = edgesOf(id);
      if (frame.next < edges.length) {
        const to = edges[frame.next++];
        if (!index.has(to)) work.push({ id: to, next: 0 });
        else if (onStack.has(to)) low.set(id, Math.min(low.get(id), index.get(to)));
        continue;
      }
      if (edges.length === 0) frame.next = 1;
      work.pop();
      const parent = work.at(-1);
      if (parent) low.set(parent.id, Math.min(low.get(parent.id), low.get(id)));
      if (low.get(id) === index.get(id)) {
        const group = [];
        let member;
        do {
          member = stack.pop();
          onStack.delete(member);
          group.push(member);
        } while (member !== id);
        out.push(group.sort());
      }
    }
  };
  for (const id of ids) if (!index.has(id)) visit(id);
  return out;
}

export function plan(config, inventory) {
  const ids = Object.keys(inventory.modules).sort();
  const known = new Set(ids);
  // Type-only imports do not order the work: Rust modules in one crate may refer to each other.
  const runtime = new Map(ids.map((id) => [id, inventory.modules[id].imports.filter((i) => !i.typeOnly && !i.dynamic && known.has(i.id)).map((i) => i.id)]));
  const groups = components(ids, (id) => runtime.get(id));
  const groupOf = new Map(groups.flatMap((group, index) => group.map((id) => [id, index])));
  const depth = [];
  groups.forEach((group, index) => {
    const deps = group.flatMap((id) => runtime.get(id)).map((id) => groupOf.get(id)).filter((dep) => dep !== index);
    depth[index] = deps.length ? Math.max(...deps.map((dep) => depth[dep])) + 1 : 0;
  });

  // Same depth means no dependency between groups, so any batch of them is safe.
  const order = groups.map((group, index) => ({ group, index, depth: depth[index], dir: path.posix.dirname(group[0]) }));
  order.sort((a, b) => a.depth - b.depth || a.dir.localeCompare(b.dir) || a.group[0].localeCompare(b.group[0]));
  const slices = [];
  let current = null;
  for (const { group, depth: level, dir } of order) {
    const code = group.reduce((sum, id) => sum + inventory.modules[id].code, 0);
    const scope = config.sources.length > 1 ? group[0].split('/').slice(0, 2).join('/') : '';
    const top = config.sources.findIndex((source) => group[0].startsWith(source.root && source.root !== '.' ? `${source.root}/` : '\0'));
    if (!current || current.depth !== level || current.source !== top || current.code + code > config.sliceLines) {
      current = { id: '', depth: level, source: top, code: 0, modules: [], dirs: new Set(), scope };
      slices.push(current);
    }
    current.modules.push(...group);
    current.dirs.add(dir);
    current.code += code;
    if (group.length > 1) (current.cycles ??= []).push(group);
  }
  const result = {
    slices: slices.map((slice, index) => ({
      id: `s${String(index + 1).padStart(3, '0')}`,
      depth: slice.depth,
      code: slice.code,
      modules: slice.modules,
      ...(slice.cycles && { cycles: slice.cycles }),
    })),
  };
  writeJson(config.file('plan.json'), result);
  return result;
}
