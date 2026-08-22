import type { Migration } from './index.js';

// Renumbered 016 → 017 → 019 → 020 → 022 → 024 across successive upstream merges
// (upstream took 016 for `messaging-group-instance`, 017/018 for
// agent-message-policies, 019 for wiring-threads, 020 for
// container-config-timezone, 021 for approval-question, 022 for
// messaging-group-detached and 023 for approvals-instance). The `name` stays
// '016-container-env-vars' so installs that already applied it (tracking is
// keyed on name) don't re-run it.
export const migration024: Migration = {
  version: 24,
  name: '016-container-env-vars',
  async up(db) {
    await db.exec(`ALTER TABLE container_configs ADD COLUMN env_vars TEXT NOT NULL DEFAULT '{}'`);
  },
};
