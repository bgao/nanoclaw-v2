
      CREATE TABLE host_instances (
        instance_id TEXT PRIMARY KEY,
        install_id TEXT NOT NULL,
        hostname TEXT,
        pid INTEGER,
        started_at TEXT NOT NULL,
        lease_expires_at TEXT NOT NULL,
        stopped_at TEXT
      );

      CREATE TABLE session_claims (
        session_id TEXT PRIMARY KEY,
        incarnation INTEGER NOT NULL DEFAULT 0,
        claimed_by TEXT,
        claimed_at TEXT,
        container_ref TEXT,
        stop_intent TEXT,
        updated_at TEXT NOT NULL
      );

      CREATE TABLE delivery_attempts (
        message_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        attempts INTEGER NOT NULL DEFAULT 0,
        last_attempt_at TEXT,
        next_attempt_at TEXT,
        last_error TEXT
      );
      CREATE INDEX idx_delivery_attempts_session ON delivery_attempts(session_id);

      CREATE TABLE wake_signals (
        id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        reason TEXT NOT NULL,
        created_at TEXT NOT NULL,
        consumed_at TEXT,
        consumed_by TEXT
      );
      CREATE INDEX idx_wake_signals_session_pending ON wake_signals(session_id, consumed_at);
