# Local model proxy

Runs a NanoClaw agent on a local llama.cpp model (tested with Mistral 5 Nano). The proxy sits between the agent containers and `llama-server` and covers what the model lacks:

- keeps the prompt cache working by pinning Claude Code's per-request `cch=` hash
- has Claude read newly opened PDFs and saves the text (`claude-reader.mjs`); does the same for images unless `IMAGES=model` is set, which passes them to a model with its own image reader (`--mmproj`)
- removes leaked `[THINK]` reasoning, and messages repeated because of it
- tells the model how to end a turn silently after a reaction
- hides the built-in WebSearch, which returns nothing here; add a tool such as `/add-tavily-tool`
- while the model loads, replies "I'm still starting up", then answers in the same turn

**Privacy:** chat text stays local, and so do images with `IMAGES=model`. Every PDF the agent opens goes to Claude. Without `IMAGES=model`, so does every image, browser screenshots included.

Background: [docs/ollama.md](../../docs/ollama.md). Evaluation: [scripts/model-eval](../model-eval/TODO.md).

## Set up (Linux, systemd, OneCLI)

1. Put `serve.sh` next to your `gguf/` and `ollama/` folders and adjust its paths. The memory and batch settings are tuned for a 16 GB GPU and 61 GB of RAM. The model takes 2 to 3 minutes to load. The image reader needs about 2.6 GB of GPU memory; without it, `--ubatch-size 8192 --moe-cache-mib 1600` is about 9% faster on text.
2. Copy `local-model-proxy.mjs` and `claude-reader.mjs` to `~/.config/nanoclaw/`. Running the copies keeps the bot working while a NanoClaw update changes this checkout.
3. Copy the two `.service` files to `~/.config/systemd/user/`, fill in the `<...>` values, then:

   ```bash
   systemctl --user daemon-reload
   systemctl --user enable --now nanoclaw-local-model nanoclaw-local-model-proxy
   ```

4. Point the agent group at the proxy, then restart it with `ncl groups restart --id <id>`:

   ```bash
   ncl groups config update --id <id> --model mistral-5-nano
   ncl groups config add-env --id <id> --key <KEY> --value <VALUE>   # once per row
   ```

   | Key | Value |
   |---|---|
   | `ANTHROPIC_BASE_URL` | `http://host.docker.internal:8090` |
   | `ANTHROPIC_DEFAULT_HAIKU_MODEL` | `mistral-5-nano` |
   | `ENABLE_TOOL_SEARCH` | `false` (llama.cpp rejects `tool_reference` blocks) |
   | `CLAUDE_CODE_DISABLE_TERMINAL_TITLE` | `1` |
   | `CLAUDE_CODE_AUTO_COMPACT_WINDOW` | `120000` |
   | `NO_PROXY` and `no_proxy` | `host.docker.internal` |

The first message in an existing chat can take several minutes while its history is summarised. Back up `data/v2-sessions/<id>` first if you may want the full history back.

To return to Claude, clear the model with `--model ""`, remove each variable with `config remove-env`, restart the group, and disable both services.

## Test

```bash
node --test scripts/local-model/*.test.mjs
```
