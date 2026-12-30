# Local model (Mistral 5 Nano) TODOs

The live main agent has run on the local model since 2026-12-29.

## Must fix

- [ ] **1. Images and PDFs, using Claude.** Nano is text-only; the proxy currently swaps them for a note.
  - Send each image or PDF to Claude once, and give Nano the text it returns.
  - Save that text, so old images in the chat are not sent again on every message.
  - Keep the Claude login in OneCLI, not in the proxy.
  - Decide: should text PDFs be read locally (`/add-anydoc`), with Claude only for images and scans? Anything sent to Claude leaves this PC.
- [ ] **2. Web search, using a tool.** Tavily is installed and the built-in search is hidden from Nano.
  - Still open: Tavily refuses most keyless searches from this address (`ip_rate_limit_exceeded`; 5 of 6 on 2026-12-29). Needs a free API key saved in OneCLI and attached to `main`, then the server re-registered without the keyless header.
- [x] **3. Leaked reasoning.** Removed by the proxy (`~/.config/nanoclaw/local-model-proxy.mjs`, tests next to it). Cleans all 11 past leaks and changes none of the other 267 text blocks.
- [ ] **4. Repeated replies and actions.** The latest run sent one answer three times; an earlier run reacted twice. Find the cause, then block exact repeats within a turn.
- [ ] **5. Bot is silent when the model is down or loading** (2-3 min after a restart). Send a "model is loading" message, or fall back to Claude. Decide: is automatic fallback OK, given the cost and that chats would leave this PC?

## Should improve

- [ ] **6. Long waits on long chats.** Summarising history took about 3 min. Try low reasoning effort, and a different summary threshold (now 120,000 tokens).
- [ ] **7. Memory use.** Only about 4 GB of RAM is free while the model is loaded. Decide: always on, or start and stop on demand?
- [ ] **8. Check the 6000 RAM setting** with an overnight MemTest86 run. Only a few hours of use so far.

## Housekeeping

- [ ] **9. Move the model out of the test folder.** The live bot runs from `~/.local/share/nanoclaw-model-eval`, which looks safe to delete but is not. Remove unused model files at the same time.
- [ ] **10. Commit or remove the local changes:** `scripts/model-eval/`, `container/cli-tools.json`, `src/tavily-manifest.test.ts`. Uncommitted files block `/update-nanoclaw`.
- [ ] **11. Add tests** for images, PDFs, repeated replies and leaked reasoning, then rerun all tasks after fixes 1-4.
- [ ] **12. Decide: keep Nano or go back to Claude.** Then delete the chat backup in `~/.local/share/nanoclaw-local-model-backup-20261229`.

## From Telegram testing

- [ ]
