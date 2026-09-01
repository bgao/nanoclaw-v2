import type { Migration } from './index.js';

// Renumbered 016 → 017 → 019 → 020 → 022 → 024 → 025 across successive upstream merges
// (upstream took 016 for `messaging-group-instance`, 017/018 for
// agent-message-policies, 019 for wiring-threads, 020 for
// container-config-timezone, 021 for approval-question, 022 for
// messaging-group-detached, 023 for approvals-instance, and 024 for
// host-coordination). The `name` stays '016-container-env-vars' so installs
// that already applied it (tracking is keyed on name) don't re-run it.
export const migration025: Migration = {
  version: 25,
  name: '016-container-env-vars',
  async up(db) {
    await db.exec(`ALTER TABLE container_configs ADD COLUMN env_vars TEXT NOT NULL DEFAULT '{}'`);
  },
};
