#!/usr/bin/env -S node --no-warnings
/** Stands in for a program the runner starts, such as curl: notes the call and gives the next answer. */
import fs from 'node:fs';
import path from 'node:path';

const root = process.env.PARITY_ROOT;
const name = path.basename(process.argv[1]);
const log = path.join(root, 'programs.jsonl');
const calls = fs.existsSync(log) ? fs.readFileSync(log, 'utf8').trim().split('\n').filter((line) => JSON.parse(line).name === name).length : 0;
const file = process.argv.includes('@-') ? 0 : process.argv.find((arg) => arg.endsWith('.pem'));
const input = file === undefined ? undefined : fs.readFileSync(file, 'utf8');
fs.appendFileSync(log, JSON.stringify({ name, args: process.argv.slice(2), cwd: process.cwd(), input }) + '\n');
const { code = 0, out = '' } = JSON.parse(fs.readFileSync(path.join(root, 'programs.json'), 'utf8'))[name]?.[calls] ?? {};
process.stdout.write(out, () => process.exit(code));
