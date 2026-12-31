/** `bun test --preload`: instrument the modules listed in RUSTPORT_MODULES. */
import fs from 'node:fs';
import { createRequire } from 'node:module';

import { instrument } from './instrument.mjs';
import './recorder.mjs';

const { typescriptFrom, modules } = JSON.parse(fs.readFileSync(process.env.RUSTPORT_MODULES, 'utf8'));
const ts = createRequire(typescriptFrom)('typescript');
Bun.plugin({
  name: 'rustport-record',
  setup(build) {
    build.onLoad({ filter: /\.[cm]?[jt]sx?$/ }, (args) => {
      const text = fs.readFileSync(args.path, 'utf8');
      const loader = /\.tsx?$|\.[cm]ts$/.test(args.path) ? 'ts' : 'js';
      const id = modules[args.path];
      return { contents: (id && instrument(ts, text, id, args.path)) ?? text, loader };
    });
  },
});
