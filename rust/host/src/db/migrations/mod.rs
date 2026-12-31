//! The central database's schema, as the changes that led to it.
//!
//! The `.sql` files are the original's text to the letter: SQLite keeps it, so a database made
//! by either host looks the same to the other.
use super::{Db, normalize_name};
use anyhow::{Result, bail};
use jsrt::{Map, Value, date, json};
use nanoclaw_core::log;
use rusqlite::params;
use std::collections::{HashMap, HashSet};

pub struct Migration {
    /// How an applied migration is remembered. Never rename one after its release.
    pub name: &'static str,
    up: Up,
}

enum Up {
    Sql(&'static str),
    Code(fn(&Db) -> Result<()>),
    /// Replaces a table that others refer to, so foreign keys are off meanwhile and checked after.
    Rebuild(fn(&Db) -> Result<()>),
}

const fn sql(name: &'static str, text: &'static str) -> Migration {
    Migration { name, up: Up::Sql(text) }
}
const fn code(name: &'static str, up: fn(&Db) -> Result<()>) -> Migration {
    Migration { name, up: Up::Code(up) }
}

/// ts: src/db/migrations/index.ts#migrations
///
/// In the order they are applied.
pub const MIGRATIONS: &[Migration] = &[
    sql("initial-v2-schema", include_str!("001-initial.sql")),
    sql("chat-sdk-state", include_str!("002-chat-sdk-state.sql")),
    sql("pending-approvals", include_str!("module-approvals-pending-approvals.sql")),
    code("agent-destinations", agent_destinations),
    sql("agent-message-policies", include_str!("017-agent-message-policies.sql")),
    code("pending-approvals-title-options", approval_title_options),
    sql("approvals-approver-user-id", "ALTER TABLE pending_approvals ADD COLUMN approver_user_id TEXT;"),
    sql("dropped-messages", include_str!("008-dropped-messages.sql")),
    sql("drop-pending-credentials", include_str!("009-drop-pending-credentials.sql")),
    code("engage-modes", engage_modes),
    sql("pending-sender-approvals", include_str!("011-pending-sender-approvals.sql")),
    code("channel-registration", channel_registration),
    sql(
        "approval-render-metadata",
        "ALTER TABLE pending_channel_approvals ADD COLUMN title TEXT NOT NULL DEFAULT '';
         ALTER TABLE pending_channel_approvals ADD COLUMN options_json TEXT NOT NULL DEFAULT '[]';
         ALTER TABLE pending_sender_approvals ADD COLUMN title TEXT NOT NULL DEFAULT '';
         ALTER TABLE pending_sender_approvals ADD COLUMN options_json TEXT NOT NULL DEFAULT '[]';",
    ),
    sql("container-configs", include_str!("014-container-configs.sql")),
    sql("cli-scope", "ALTER TABLE container_configs ADD COLUMN cli_scope TEXT NOT NULL DEFAULT 'group'"),
    Migration { name: "messaging-group-instance", up: Up::Rebuild(messaging_group_instance) },
    sql("wiring-threads-override", "ALTER TABLE messaging_group_agents ADD COLUMN threads INTEGER;"),
    sql("container-config-timezone", "ALTER TABLE container_configs ADD COLUMN timezone TEXT;"),
    sql(
        "approval-question-render-metadata",
        "ALTER TABLE pending_approvals ADD COLUMN question TEXT NOT NULL DEFAULT '';
         ALTER TABLE pending_channel_approvals ADD COLUMN question TEXT NOT NULL DEFAULT '';
         ALTER TABLE pending_sender_approvals ADD COLUMN question TEXT NOT NULL DEFAULT '';",
    ),
    sql("messaging-group-detached-at", "ALTER TABLE messaging_groups ADD COLUMN detached_at TEXT;"),
    sql("approvals-instance", "ALTER TABLE pending_approvals ADD COLUMN instance TEXT;"),
    sql("host-coordination", include_str!("024-host-coordination.sql")),
    sql("container-config-speed", "ALTER TABLE container_configs ADD COLUMN speed TEXT;"),
    sql("pending-question-body", "ALTER TABLE pending_questions ADD COLUMN question TEXT NOT NULL DEFAULT ''"),
    sql("016-container-env-vars", "ALTER TABLE container_configs ADD COLUMN env_vars TEXT NOT NULL DEFAULT '{}'"),
];

fn applied(db: &Db) -> Result<HashSet<String>> {
    let mut statement = db.raw().prepare("SELECT name FROM schema_version")?;
    let names = statement.query_map([], |row| row.get(0))?;
    Ok(names.collect::<rusqlite::Result<_>>()?)
}

/// ts: src/db/migrations/index.ts#runMigrations
pub fn run(db: &Db) -> Result<()> {
    db.exec(
        "
      CREATE TABLE IF NOT EXISTS schema_version (
        version INTEGER PRIMARY KEY,
        name    TEXT NOT NULL,
        applied TEXT NOT NULL
      );
      CREATE UNIQUE INDEX IF NOT EXISTS idx_schema_version_name ON schema_version(name);
    ",
    )?;
    let applied = applied(db)?;
    let pending: Vec<_> = MIGRATIONS.iter().filter(|migration| !applied.contains(migration.name)).collect();
    if pending.is_empty() {
        return Ok(());
    }
    log::info("Running migrations", json!({ "count": pending.len() }));
    pending.into_iter().try_for_each(|migration| apply(db, migration))
}

fn apply(db: &Db, migration: &Migration) -> Result<()> {
    let rebuilds = matches!(migration.up, Up::Rebuild(_));
    // Has no effect inside a transaction, so it goes around it.
    if rebuilds {
        db.raw().pragma_update(None, "foreign_keys", false)?;
    }
    let is_applied = db.transaction(|| {
        // Another process may have been faster. We hold the write lock now.
        if db.exists("SELECT name FROM schema_version WHERE name = ?", [migration.name])? {
            return Ok(false);
        }
        match migration.up {
            Up::Sql(text) => db.exec(text)?,
            Up::Code(up) => up(db)?,
            Up::Rebuild(up) => {
                // A live database can hold broken references already. Only new ones are our fault.
                let before = broken_references(db)?;
                up(db)?;
                let after = broken_references(db)?;
                let (known, new): (Vec<_>, Vec<_>) = after.into_iter().partition(|found| before.contains(found));
                if !known.is_empty() {
                    log::warn(
                        "Pre-existing FK violations carried through migration (not introduced by it)",
                        json!({ "migration": migration.name, "count": known.len() }),
                    );
                }
                if !new.is_empty() {
                    let some = &new[..new.len().min(5)];
                    bail!("migration {} left FK violations: {}", migration.name, json!(some));
                }
            }
        }
        db.run(
            "INSERT INTO schema_version (version, name, applied)
             VALUES ((SELECT COALESCE(MAX(version), 0) + 1 FROM schema_version), ?, ?)",
            params![migration.name, date::now_iso()],
        )?;
        Ok(true)
    });
    if rebuilds {
        db.raw().pragma_update(None, "foreign_keys", true)?;
    }
    if is_applied? {
        log::info("Migration applied", json!({ "name": migration.name }));
    }
    Ok(())
}

fn broken_references(db: &Db) -> Result<Vec<Map<String, Value>>> {
    db.json("PRAGMA foreign_key_check", [])
}

fn has_column(db: &Db, table: &str, column: &str) -> Result<bool> {
    Ok(db.raw().column_exists(None, table, column)?)
}

/// ts: src/db/migrations/module-agent-to-agent-destinations.ts#moduleAgentToAgentDestinations
///
/// Every chat an agent is wired to becomes a destination, under a name of its own.
fn agent_destinations(db: &Db) -> Result<()> {
    db.exec(include_str!("module-agent-to-agent-destinations.sql"))?;
    let rows = db.json(
        "SELECT mga.agent_group_id, mga.messaging_group_id, mg.channel_type, mg.name
         FROM messaging_group_agents mga
         JOIN messaging_groups mg ON mg.id = mga.messaging_group_id",
        [],
    )?;
    let now = date::now_iso();
    let mut taken: HashMap<String, HashSet<String>> = HashMap::new();
    for row in &rows {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let (agent, chat) = (text("agent_group_id"), text("messaging_group_id"));
        let base = match text("name") {
            "" => normalize_name(&super::messaging_groups::fallback_name(text("channel_type"), chat)),
            name => normalize_name(name),
        };
        let taken = taken.entry(agent.into()).or_default();
        let name =
            super::messaging_groups::numbered(&base).find(|name| !taken.contains(name)).expect("the names never end");
        db.run(
            "INSERT INTO agent_destinations (agent_group_id, local_name, target_type, target_id, created_at)
             VALUES (?, ?, 'channel', ?, ?)",
            params![agent, name, chat, now],
        )?;
        taken.insert(name);
    }
    Ok(())
}

/// ts: src/db/migrations/module-approvals-title-options.ts#moduleApprovalsTitleOptions
///
/// Only databases from before these columns were in `pending-approvals` lack them.
fn approval_title_options(db: &Db) -> Result<()> {
    for (column, default) in [("title", "''"), ("options_json", "'[]'")] {
        if !has_column(db, "pending_approvals", column)? {
            db.exec(&format!("ALTER TABLE pending_approvals ADD COLUMN {column} TEXT NOT NULL DEFAULT {default}"))?;
        }
    }
    Ok(())
}

/// ts: src/db/migrations/010-engage-modes.ts#migration010
///
/// Four columns that each say one thing, instead of `trigger_rules` and `response_scope`.
fn engage_modes(db: &Db) -> Result<()> {
    db.exec(
        "ALTER TABLE messaging_group_agents ADD COLUMN engage_mode            TEXT;
      ALTER TABLE messaging_group_agents ADD COLUMN engage_pattern         TEXT;
      ALTER TABLE messaging_group_agents ADD COLUMN sender_scope           TEXT;
      ALTER TABLE messaging_group_agents ADD COLUMN ignored_message_policy TEXT;",
    )?;
    let rows = db.json("SELECT id, trigger_rules, response_scope FROM messaging_group_agents", [])?;
    for row in &rows {
        let rules = row["trigger_rules"].as_str().and_then(|text| json::parse(text).ok()).unwrap_or_default();
        let (mode, pattern) = match rules["pattern"].as_str().filter(|pattern| !pattern.is_empty()) {
            Some(pattern) => ("pattern", Some(pattern)),
            None if rules["requiresTrigger"] == false || row["response_scope"] == "all" => ("pattern", Some(".")),
            None => ("mention", None),
        };
        let scope = if row["response_scope"] == "allowlisted" { "known" } else { "all" };
        db.run(
            "UPDATE messaging_group_agents
             SET engage_mode = ?, engage_pattern = ?, sender_scope = ?, ignored_message_policy = 'drop'
             WHERE id = ?",
            params![mode, pattern, scope, row["id"].as_str()],
        )?;
    }
    db.exec(
        "ALTER TABLE messaging_group_agents DROP COLUMN trigger_rules;
      ALTER TABLE messaging_group_agents DROP COLUMN response_scope;",
    )?;
    log::info("engage-modes migration: backfilled rows", json!({ "count": rows.len() }));
    Ok(())
}

/// ts: src/db/migrations/012-channel-registration.ts#migration012
fn channel_registration(db: &Db) -> Result<()> {
    if !has_column(db, "messaging_groups", "denied_at")? {
        db.exec("ALTER TABLE messaging_groups ADD COLUMN denied_at TEXT")?;
    }
    db.exec(include_str!("012-channel-registration.sql"))
}

/// ts: src/db/migrations/016-messaging-group-instance.ts#migration016
///
/// SQLite cannot relax a table's `UNIQUE` in place.
fn messaging_group_instance(db: &Db) -> Result<()> {
    if has_column(db, "messaging_groups", "instance")? {
        return Ok(());
    }
    db.exec(include_str!("016-messaging-group-instance.sql"))
}
