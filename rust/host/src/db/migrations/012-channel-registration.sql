
      CREATE TABLE IF NOT EXISTS pending_channel_approvals (
        messaging_group_id   TEXT PRIMARY KEY REFERENCES messaging_groups(id),
        agent_group_id       TEXT NOT NULL REFERENCES agent_groups(id),
                             -- The agent the approved wiring will target.
                             -- Picked at request time (currently: earliest
                             -- agent_group by created_at).
        original_message     TEXT NOT NULL,      -- JSON serialized InboundEvent
        approver_user_id     TEXT NOT NULL,
        created_at           TEXT NOT NULL
      );
