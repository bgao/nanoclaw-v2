# Local model (Mistral 5 Nano) TODOs

The live main agent has run on the local model since 2026-12-29.

## Must fix

- [x] **1. Images and PDFs, using Claude.** The proxy has Claude read each newly opened image or PDF once and gives Nano the text (`scripts/local-model/claude-reader.mjs`). The Claude login stays in OneCLI. Photo, scanned PDF and malicious image tasks: 9/9.
  - Saved text is in `~/.local/share/nanoclaw-claude-reader`; nothing deletes old entries yet.
  - Since 2026-12-31 Nano reads images itself (`IMAGES=model` and `--mmproj`), about 2 s for a full page. PDFs still go to Claude. Image tasks: 15/15.
- [x] **2. Web search, using a tool.** Tavily, with an API key held in OneCLI and attached to `main` only. The built-in search is hidden from Nano. All searches in the final run worked.
- [x] **3. Leaked reasoning.** Removed by the proxy (`scripts/local-model/local-model-proxy.mjs`, tests next to it). Cleans all 11 past leaks and changes none of the other 267 text blocks.
- [x] **4. Repeated replies and actions.** Two causes, both fixed in the proxy.
  - Replies: drafts quoted in leaked reasoning were delivered, and the leftover text made NanoClaw ask again. The filter removes both, and drops a message repeated after a leak. 0 of 12 runs repeat; no leak occurred in those runs, so the repeat rule is proven on past output only.
  - Reactions: Nano did not know how to end a turn silently and reacted again. The tool result now says how. Repeats went from 4 of 8 runs to 0 of 16.
  - Still possible: a reworded second answer after Nano answers first and then checks a file.
- [x] **5. Bot is silent when the model is down or loading.** The proxy says "I'm still starting up" at once, holds the question and answers it in the same turn. Tested with a real model restart: notice after 3 s, answer after 133 s. No fallback to Claude.
  - Scheduled tasks wait without a notice. If the model is not up after 7 min, the chat is told so (tested with a fake server only).
  - Not covered: a model crash partway through an answer. The agent retries without a notice.

## Should improve

- [ ] **6. Long waits on long chats.** Summarising history took about 3 min. Try low reasoning effort, and a different summary threshold (now 120,000 tokens).
- [ ] **7. Memory use.** The cache for old prompts is limited to 3 GB (`--cache-ram 3072`); at least 7 GB of RAM stayed free in tests. Decide: always on, or start and stop on demand?
- [ ] **8. Check the 6000 RAM setting** with an overnight MemTest86 run. Only a few hours of use so far.

## Housekeeping

- [ ] **9. Move the model out of the test folder.** The live bot runs from `~/.local/share/nanoclaw-model-eval`, which looks safe to delete but is not. Remove unused model files at the same time.
- [x] **10. Commit the local changes.** Done, with the proxy, its tests and service files in `scripts/local-model/`. The bot runs the copies in `~/.config/nanoclaw/`, so change both. Commit edits to this list too, or they block `/update-nanoclaw`.
- [x] **11. Rerun all tasks.** 2026-12-29, in the live agent's setup: 27/27, no repeated or leaked messages. The 24 original tasks took 756 s (Claude 192 s). Slips the scoring missed: one wrong weekday, and one finished job with no closing message.
- [ ] **12. Decide: keep Nano or go back to Claude.** Then delete the chat backup in `~/.local/share/nanoclaw-local-model-backup-20261229`.

- [x] **13. Uncensored model.** Since 2026-12-31 the live bot runs Heretic (`synthetic0x/NemoChonk-Nano-95B-A7B-Heretic-GGUF`, MXFP4_MOE) with the official image reader; `serve.sh` here still names the original model. 14/15 in the final test. Weak spot: forgets or invents a saved fact in about 1 of 8 memory tests, even when told to check its notes.
- [x] **14. Ask before sending or deleting email.** OneCLI holds every Gmail write except drafts until approved in Telegram. Needs `ONECLI_GATEWAY_URL` in `.env` when the gateway listens on the Docker bridge only, or no card arrives and nothing is logged.
- [ ] **15. Lock down the gateway.** Agent containers can reach OneCLI's settings and approval list without a login.

## From Telegram testing

- [ ] **16. Promised work that never started.** 2026-12-30: the bot said it was making a smaller PDF, but had typed the command as text (`Bash[ARGS]{...}`) instead of running it. NanoClaw only asked it to resend its message, so it repeated the promise, and later said the job was still running without checking.
  - 6 cases in about 2,800 tool calls since 2026-12-28, tests included. Proposed fix: the proxy turns such a block into a real tool call when it is the whole block, the JSON is valid and the tool was offered.
- [ ]
