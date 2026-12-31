# Speed of the TypeScript and the Rust version

`bench.mjs` runs both versions with real Docker and the real Claude Code, one after the other, on the same data. It measures host start and stop, memory, idle CPU, CPU per message, and the time of a message. A small server between agent and model separates the model's time from NanoClaw's.

- `--mode stub`: the model answers at once, so what is left is NanoClaw and Claude Code. Use this to compare the two versions.
- `--mode model`: a short conversation with a real local model (`MODEL_URL`, by default the [local model proxy](../../scripts/local-model/README.md)). It waits while the model works for somebody else (`SLOTS_URL`).

## Run it

Use a separate checkout, never a live one: the script stops every agent container of the checkout it runs in.

1. Install, `pnpm run build`, build the Rust release programs and put the runner in `container/agent-runner/bin/` (see [the Rust README](../README.md)), add the OneCLI files, build the agent image, and write a `.env` with the gateway and a free `WEBHOOK_PORT`.
2. `pnpm exec tsx scripts/init-cli-agent.ts --display-name Bench`
3. Start either host once, and with `bin/ncl`:
   - `roles grant --user cli:local --role owner` (the script uses `/clear`)
   - `groups config update --id <id> --model <model>`
   - `groups config add-env --id <id> --key … --value …` for the variables in the [local model README](../../scripts/local-model/README.md), but with `ANTHROPIC_BASE_URL=http://host.docker.internal:11999`
4. Stop that host, then:

```bash
node rust/bench/bench.mjs <group id> --mode stub --out stub.json
node rust/bench/bench.mjs <group id> --mode model --starts 0 --rounds 4 --out model.json
```
