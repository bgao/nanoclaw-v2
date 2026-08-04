import type { Migration } from './index.js';

// Renumbered 016 → 017 → 019 → 020 → 022 across successive upstream merges (upstream
// took 016 for `messaging-group-instance`, then 017/018 for agent-message-policies,
// 019 for wiring-threads, 020 for container-config-timezone and 021 for
// approval-question). The `name` stays '016-container-env-vars' so
// installs that already applied it (tracking is keyed on name) don't re-run it.
export const migration022: Migration = {
  version: 22,
  name: '016-container-env-vars',
  up: (db) => {
    db.exec(`ALTER TABLE container_configs ADD COLUMN env_vars TEXT NOT NULL DEFAULT '{}'`);
  },
};
