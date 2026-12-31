## How to port

Write Rust that behaves like the original below. The gate compares both sides, so when this order and the original disagree, the original is right.

**Trace every export.** Put `/// ts: path#name` above the item that ports it. One comment can name several: `/// ts: src/a.ts#{one,two}`. If an export has no meaning in Rust, add it to `waivers.json` with the reason.

**Prove every function.**

- *Recorded cases*: register the function in the probe binary under its original name. The gate replays every case.
- *Scenario*: for code with files, a database or state, write `scenarios/<name>.json` with steps that call the original, then run `rustport record --scenarios <name>`. The same steps run against the port.
- *Test*: when neither fits, write a Rust test and put `// verifies: path#name` above it. It is the weakest proof, because the original does not check it. Take the cases from the original's own tests.

**Keep**

- Every string that leaves the program: error messages, log text, SQL, file names, JSON keys and their order.
- The order of side effects, and what is already done when an error is thrown.
- Comments that explain why. Drop comments that only explain TypeScript.

**Use `jsrt`** wherever text length, slicing, trimming, number parsing, JSON output, date parsing or a regular expression is involved. Do not use `str::len`, `str::trim`, `parse::<f64>` or `regex` directly on text that came from outside.

**Change** what only exists because of JavaScript: module cycles, `undefined` next to `null` where nothing can tell them apart, defensive checks a Rust type already makes. Do not improve behavior. Report a bug you find in the original and copy it.

**Never** leave `todo!()`, edit recorded cases or golden files by hand, or make a difference disappear with a waiver. The one exception is an answer that comes from the original's JavaScript engine rather than its code, and that its own tests leave open: list that exact input in `waivers.json` with `args` and the reason.
