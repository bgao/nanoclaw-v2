//! SQL operations on per-session inbound/outbound DBs.
//!
//! These are NOT the central app DB: they are the cross-mount SQLite files
//! shared between host and container. Callers own the connection lifecycle
//! (open, write, close per operation).
use super::model::{DestinationRecord, InboundWrite, SessionRoutingRecord, create_inbound_record};
use super::paths::Side;
use super::rows::{column_text, required};
use super::schema::{INBOUND_SCHEMA, OUTBOUND_SCHEMA};
use anyhow::{Context, Result};
use jsrt::date;
use rusqlite::{Connection, OpenFlags, OptionalExtension, named_params, params};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

/// ts: src/mailbox/sqlite/session-db.ts#ensureSchema
///
/// Apply the inbound or outbound schema to a DB file. Idempotent.
pub fn ensure_schema(path: &Path, side: Side) -> Result<()> {
    let db = open_rw(path)?;
    db.execute_batch(match side {
        Side::Inbound => INBOUND_SCHEMA,
        Side::Outbound => OUTBOUND_SCHEMA,
    })?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#{openInboundDb,openOutboundDbRw}
///
/// `journal_mode=DELETE` is what makes writes visible across the container mount.
/// Writing the outbound DB is only safe when no container is running.
pub fn open_rw(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "journal_mode", "DELETE")?;
    Ok(db)
}

/// ts: src/mailbox/sqlite/session-db.ts#openOutboundDb
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

/// ts: src/mailbox/sqlite/session-db.ts#upsertSessionRouting
pub fn upsert_session_routing(db: &Connection, routing: &SessionRoutingRecord) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO session_routing (id, channel_type, platform_id, thread_id)
         VALUES (1, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
           channel_type = excluded.channel_type,
           platform_id  = excluded.platform_id,
           thread_id    = excluded.thread_id",
    )?
    .execute(params![routing.channel_type, routing.platform_id, routing.thread_id])?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#replaceDestinations
pub fn replace_destinations(db: &Connection, entries: &[DestinationRecord]) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM destinations", [])?;
    for entry in entries {
        let (kind, channel_type, platform_id, agent_group_id) = entry.columns();
        tx.prepare_cached(
            "INSERT INTO destinations (name, display_name, type, channel_type, platform_id, agent_group_id)
             VALUES (?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![entry.name, entry.display_name, kind, channel_type, platform_id, agent_group_id])?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn next_even(max: i64) -> i64 {
    if max < 2 { 2 } else { max + 2 - max % 2 }
}

/// ts: src/mailbox/sqlite/session-db.ts#nextEvenSeq
///
/// Next even seq number for the host-owned inbound DB; the container writes odd ones.
pub fn next_even_seq(db: &Connection) -> Result<i64> {
    Ok(next_even(db.query_row("SELECT COALESCE(MAX(seq), 0) FROM messages_in", [], |row| row.get(0))?))
}

/// ts: src/mailbox/sqlite/session-db.ts#insertMessage
pub fn insert_message(db: &Connection, message: &InboundWrite, sequence: i64) -> Result<()> {
    let r = create_inbound_record(message, sequence)?;
    db.prepare_cached(
        "INSERT INTO messages_in (id, seq, kind, timestamp, status, platform_id, channel_type, thread_id, content, process_after, recurrence, series_id, trigger, source_session_id, on_wake)
         VALUES (:id, :sequence, :kind, :timestamp, :status, :platformId, :channelType, :threadId, :content, :processAfter, :recurrence, :seriesId, :trigger, :sourceSessionId, :onWake)",
    )?
    .execute(named_params! {
        ":id": r.id, ":sequence": r.sequence, ":kind": r.kind.as_str(), ":timestamp": r.timestamp,
        ":status": r.status.as_str(), ":platformId": r.platform_id, ":channelType": r.channel_type,
        ":threadId": r.thread_id, ":content": r.content, ":processAfter": r.process_after,
        ":recurrence": r.recurrence, ":seriesId": r.series_id, ":trigger": r.trigger,
        ":sourceSessionId": r.source_session_id, ":onWake": r.on_wake,
    })?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#countDueMessages
pub fn count_due_messages(db: &Connection) -> Result<i64> {
    Ok(db.query_row(
        "SELECT COUNT(*) as count FROM messages_in
         WHERE status = 'pending'
           AND trigger = 1
           AND (process_after IS NULL OR datetime(process_after) <= datetime('now'))",
        [],
        |row| row.get(0),
    )?)
}

/// ts: src/mailbox/sqlite/session-db.ts#getDueInboundMessages
///
/// `(id, timestamp, process_after)` of each.
pub fn due_inbound_messages(db: &Connection) -> Result<Vec<(String, String, Option<String>)>> {
    let mut query = db.prepare_cached(
        "SELECT id, timestamp, process_after FROM messages_in
         WHERE status = 'pending'
           AND trigger = 1
           AND kind != 'system'
           AND (process_after IS NULL OR datetime(process_after) <= datetime('now'))",
    )?;
    let rows = query.query_map([], |row| {
        Ok((required(row, "id")?, required(row, "timestamp")?, column_text(row, "process_after")?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// ts: src/mailbox/sqlite/session-db.ts#markMessageFailed
pub fn mark_message_failed(db: &Connection, message_id: &str) -> Result<()> {
    db.execute("UPDATE messages_in SET status = 'failed' WHERE id = ?", [message_id])?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#retryWithBackoff
pub fn retry_with_backoff(db: &Connection, message_id: &str, backoff_sec: i64) -> Result<()> {
    let process_after = date::to_iso(date::now() + backoff_sec * 1000).context("Invalid time value")?;
    db.execute(
        "UPDATE messages_in SET tries = tries + 1, process_after = ? WHERE id = ?",
        [process_after.as_str(), message_id],
    )?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#getMessageForRetry
pub fn message_for_retry(
    db: &Connection,
    message_id: &str,
    status: &str,
) -> Result<Option<(String, i64, Option<String>)>> {
    Ok(db
        .query_row(
            "SELECT id, tries, process_after FROM messages_in WHERE id = ? AND status = ?",
            [message_id, status],
            |row| Ok((required(row, "id")?, row.get("tries")?, column_text(row, "process_after")?)),
        )
        .optional()?)
}

/// ts: src/mailbox/sqlite/session-db.ts#getProcessingClaims
///
/// Rows still in 'processing' as `(message_id, status_changed)`.
pub fn processing_claims(db: &Connection) -> Result<Vec<(String, String)>> {
    let mut query =
        db.prepare_cached("SELECT message_id, status_changed FROM processing_ack WHERE status = 'processing'")?;
    let rows = query.query_map([], |row| Ok((required(row, "message_id")?, required(row, "status_changed")?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// ts: src/mailbox/sqlite/session-db.ts#deleteOrphanProcessingClaims
///
/// Called by the host after killing a container so the leftover claim doesn't trip
/// claim-stuck on the next sweep tick, which would kill the freshly respawned container
/// before its agent-runner can run its own startup cleanup.
///
/// Safe because the host only writes the outbound DB when no container is running.
pub fn delete_orphan_processing_claims(db: &Connection) -> Result<usize> {
    Ok(db.execute("DELETE FROM processing_ack WHERE status = 'processing'", [])?)
}

/// ts: src/mailbox/sqlite/session-db.ts#getDeliveredIds
pub fn delivered_ids(db: &Connection) -> Result<HashSet<String>> {
    let mut query = db.prepare_cached("SELECT message_out_id FROM delivered")?;
    let rows = query.query_map([], |row| required(row, "message_out_id"))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// ts: src/mailbox/sqlite/session-db.ts#markDelivered
pub fn mark_delivered(db: &Connection, message_out_id: &str, platform_message_id: Option<&str>) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO delivered (message_out_id, platform_message_id, status, delivered_at) VALUES (?, ?, 'delivered', ?)",
        params![message_out_id, platform_message_id, date::now_iso()],
    )?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#markDeliveryFailed
pub fn mark_delivery_failed(db: &Connection, message_out_id: &str) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO delivered (message_out_id, platform_message_id, status, delivered_at) VALUES (?, NULL, 'failed', ?)",
        params![message_out_id, date::now_iso()],
    )?;
    Ok(())
}

fn columns(db: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut query = db.prepare("SELECT name FROM pragma_table_info(?)")?;
    let rows = query.query_map([table], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// ts: src/mailbox/sqlite/session-db.ts#migrateDeliveredTable
///
/// Adds the columns that came after the first schema. A DB without the table is left alone.
pub fn migrate_delivered_table(db: &Connection) -> Result<()> {
    let columns = columns(db, "delivered")?;
    if columns.is_empty() {
        return Ok(());
    }
    if !columns.contains("platform_message_id") {
        db.execute("ALTER TABLE delivered ADD COLUMN platform_message_id TEXT", [])?;
    }
    if !columns.contains("status") {
        db.execute("ALTER TABLE delivered ADD COLUMN status TEXT NOT NULL DEFAULT 'delivered'", [])?;
    }
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#migrateMessagesInTable
///
/// LEGACY-COMPAT(v1-tasks): adds columns added to messages_in after the initial
/// v2 schema to pre-existing session DBs. This lazy, on-open migration IS the
/// upgrade path for old installs (there is no central migration for session DBs).
/// Backfills existing rows so invariants hold (series_id = id).
pub fn migrate_messages_in_table(db: &Connection) -> Result<()> {
    let columns = columns(db, "messages_in")?;
    if !columns.contains("series_id") {
        db.execute("ALTER TABLE messages_in ADD COLUMN series_id TEXT", [])?;
        db.execute("UPDATE messages_in SET series_id = id WHERE series_id IS NULL", [])?;
        db.execute("CREATE INDEX IF NOT EXISTS idx_messages_in_series ON messages_in(series_id)", [])?;
    }
    if !columns.contains("trigger") {
        // All pre-existing rows got written with the old "every inbound wakes
        // the agent" semantics, so backfill 1 and default 1 for new inserts.
        db.execute("ALTER TABLE messages_in ADD COLUMN trigger INTEGER NOT NULL DEFAULT 1", [])?;
    }
    if !columns.contains("source_session_id") {
        // For agent-to-agent return-path routing. NULL on existing rows is fine:
        // their replies fall back to the legacy "newest active session" lookup.
        db.execute("ALTER TABLE messages_in ADD COLUMN source_session_id TEXT", [])?;
    }
    if !columns.contains("on_wake") {
        // 1 = only deliver on the container's first poll (fresh start).
        db.execute("ALTER TABLE messages_in ADD COLUMN on_wake INTEGER NOT NULL DEFAULT 0", [])?;
    }
    // Inboxes created before this index existed (see INBOUND_SCHEMA).
    db.execute("CREATE INDEX IF NOT EXISTS idx_messages_in_trigger_seq ON messages_in(\"trigger\", seq)", [])?;
    Ok(())
}

/// ts: src/mailbox/sqlite/session-db.ts#getInboundSourceSessionId
///
/// `None` if the row doesn't exist or the column is NULL (channel inbound or
/// pre-migration a2a inbound). Used by a2a routing to send replies back to the
/// originating session.
pub fn inbound_source_session_id(db: &Connection, message_id: &str) -> Result<Option<String>> {
    let found = db
        .query_row("SELECT source_session_id FROM messages_in WHERE id = ?", [message_id], |row| {
            column_text(row, "source_session_id")
        })
        .optional()?;
    Ok(found.flatten())
}

/// ts: src/mailbox/sqlite/session-db.ts#getMostRecentPeerSourceSessionId
///
/// "The last time this peer talked to me, which session was it?" A peer-affinity
/// fallback in a2a routing when an outbound reply has no `in_reply_to` (e.g. the
/// container's send_message MCP tool path didn't thread the batch's through).
pub fn most_recent_peer_source_session_id(db: &Connection, peer_agent_group_id: &str) -> Result<Option<String>> {
    let found = db
        .query_row(
            "SELECT source_session_id FROM messages_in
              WHERE channel_type = 'agent'
                AND platform_id = ?
                AND source_session_id IS NOT NULL
              ORDER BY seq DESC
              LIMIT 1",
            [peer_agent_group_id],
            |row| column_text(row, "source_session_id"),
        )
        .optional()?;
    Ok(found.flatten())
}
