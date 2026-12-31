# rustport

Port a TypeScript or JavaScript codebase to Rust, piece by piece, with the original as the judge.

The tool runs the original's own tests, keeps what every function was given and what it answered, and asks the Rust port the same questions. A piece counts as done when every export is ported or waived with a reason, every function has evidence, and the answers are the same. It knows nothing about the project it ports: all of that is in `rustport.config.json` and the state folder.

It needs Node 22.13 or later, Cargo, and the project's own `typescript`. It has no dependencies.

## Start

```bash
node tools/rustport/rustport.mjs init      # writes rustport.config.json: edit it
node tools/rustport/rustport.mjs scan      # reads the original, cuts it into slices, dependencies first
node tools/rustport/rustport.mjs record    # runs the original's tests and keeps the calls
node tools/rustport/rustport.mjs next      # the first slice that is ready
node tools/rustport/rustport.mjs packet s001   # its work order: source, rules, evidence needed
```

Then port the slice, and repeat `gate` until it passes:

```bash
node tools/rustport/rustport.mjs gate --fast s001   # compare only
node tools/rustport/rustport.mjs gate s001          # with format, lint and tests; notes the slice as done
```

`run --worker CMD` does this in a loop with a coding agent: the work order goes to the command's standard input, and what the gate says comes back to it. [GUIDE.md](GUIDE.md) has the rules for whoever writes the port, and is part of each work order.

## Configuration

| Field | Meaning |
|---|---|
| `state` | Folder for everything the tool writes. Commit it. |
| `sources` | The parts of the original: `root`, `tsconfig`, `include`, `exclude`, `runner` (how to run a module) and `record` (`vitest` or `bun`, and which tests). |
| `generated` | Files that are copies of another, so they are ported once. |
| `assumePure` | Modules whose effects do not matter to a replay, such as a logger. |
| `comparisons` | Programs of your own that run both sides as a whole. See below. |
| `rust` | `dir`, the `probe` command, `build` commands, and `checks` (format, lint, tests). |
| `sliceLines`, `casesPerFunction` | Size of a slice, and how many recorded calls to keep of each function. |

## The three kinds of evidence

**Recorded calls** cover functions that depend only on their arguments and the clock. The port has a small program, the probe, that registers its functions under their original names with `jsrt::probe`:

```rust
probe.call("src/text.ts#shorten", |a| Ok(json!(shorten(&a.text(0)?, a.integer(1)?))));
```

`record` saves nothing when the tests fail, because the calls they did not reach would be lost. With `--allow-failures` it does. `gate` also asks the original again, and refuses recorded answers that it no longer gives.

`verify` replays the calls, and `fuzz` changes the recorded arguments at random and asks both sides.

**Scenarios** cover functions with files, a SQLite database or state. A scenario is a JSON file in `scenarios/` with `files` and `sqlite` to begin with, `env`, a `clock`, `steps`, and what to `observe` afterwards. `record --scenarios` plays it through the original.

**Comparisons** cover whole programs. A comparison is a script you write: it starts the original and the port side by side, does the same to both, and exits with 0 when nothing differs. `trace NAME` plays it against a copy of the original that notes which functions it enters. Those count as proven, and the ones it never enters are printed: they are what to extend the script with. The script takes the original from `$RUSTPORT_ORIGINAL` when that is set.

A Rust test marked `// verifies: path#name` is accepted too. It is the weakest kind, because the original does not check it.

## Markers and waivers

`/// ts: path#name` above an item in Rust says what it ports. A marker for something the original does not export is an error, so markers stay true.

What is left out goes into `waivers.json`:

```json
[
  { "symbol": "src/plugins.ts#*", "reason": "Loads TypeScript plugins, which the port cannot." },
  { "symbol": "src/zone.ts#name", "args": ["us/pacific"], "reason": "The answer comes from the JavaScript engine." }
]
```

With `args`, only that one input is excused.

## When the original changes

The ledger keeps a hash of each module. After a change, `status` lists the module as stale, and `gate` has to pass again.

## Secrets

Recorded calls can hold what your tests saw. Tests run with a minimal environment, and `record` refuses to save a value of an environment variable that looks like a secret. Look through the cases before you publish them all the same.

## `jsrt`

`crates/jsrt` has the JavaScript behavior that ports depend on: text length and slicing in UTF-16, `JSON.stringify`, number and date parsing, and regular expressions.

## Tests

```bash
node --test tools/rustport/test/*.test.mjs
cargo test --manifest-path tools/rustport/crates/jsrt/Cargo.toml
```
