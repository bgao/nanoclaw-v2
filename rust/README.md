# NanoClaw in Rust

A port of the parts of NanoClaw that run all the time. The TypeScript is still here and still the default.

| Crate | Port of | Program |
|---|---|---|
| `core` | what the others share: config, mailbox, command line format | |
| `host` | `src/` | `nanoclaw-host` |
| `runner` | `container/agent-runner/src/` | `agent-runner` |
| `ncl` | `src/cli/client.ts` | `ncl` |
| `probe` | nothing: answers [rustport](../tools/rustport/README.md)'s questions | `probe` |

## Try it

The Rust host uses the same `data/`, `groups/` and `.env`, so you can stop one host and start the other, in both directions. Never run both at once.

```bash
pnpm run build                                      # the chat channels still run from dist/
cargo build --release --manifest-path rust/Cargo.toml
# stop the service first, then from the project root:
rust/target/release/nanoclaw-host
```

Containers go on running the TypeScript agent runner. For the Rust one, build it for the image (Linux, and the image's C library or an older one), then:

```bash
mkdir -p container/agent-runner/bin
cp rust/target/release/agent-runner container/agent-runner/bin/
echo NANOCLAW_AGENT_RUNNER=rust >> .env
```

A group that ran with the Rust runner keeps a memory hook for it in its Claude settings. Remove that hook if you go back to the TypeScript runner for good.

## What stays in TypeScript

- **Chat channels and the community portal.** The Chat SDK exists for npm only. The host starts one Node program, `host/sidecar.mjs`, and talks to it over standard input and output. `/add-<channel>` skills work as before after `pnpm run build`.
- **`setup/` and `scripts/`.**

## What is faster

The TypeScript host and runner look for new messages every 0.5 to 1 second. On Linux the Rust ones are told by the kernel when the other side has written (`core/src/mailbox/commits.rs`), and look on a timer only for what is due later, for retries, and where there is no such notice, such as in Docker Desktop. With the TypeScript runner, the Rust host still sends answers at once, but the runner takes new messages on its timer.

## What the Rust host does not do

- **Other agent providers.** It runs Claude, and refuses to start a group on Codex, OpenCode or Cursor.
- **Other gateways.** It has OneCLI built in, and refuses to start when `.env` names Iron Proxy.
- **TypeScript extension points.** Skills that add code to the host itself, such as `slack-a2a-rooms` and `slack-agent-flow`, need the TypeScript host.

Every function that is left out is in [`../rustport/waivers.json`](../rustport/waivers.json) with the reason.

## How it is checked

```bash
cargo test --manifest-path rust/Cargo.toml
cargo build --workspace --manifest-path rust/Cargo.toml   # what the next lines run
node tools/rustport/rustport.mjs verify       # recorded calls
node --no-warnings rust/parity/host.mjs       # both hosts, side by side, about a minute
node --no-warnings rust/parity/host.mjs task  # only the scripted days with "task" in the name
node --no-warnings rust/parity/runner.mjs     # both agent runners
node rust/parity/ncl.mjs                      # both ncl clients
```

`host.mjs` plays scripted days on both hosts, with stand-ins for Docker, the chat platform, the gateway and the agent. It then compares every message, card, Docker command, gateway request, file and database row. `SHOW=50` prints more differences, and `KEEP=1` keeps the folders and logs. Add days in `host-scenarios.mjs`.
