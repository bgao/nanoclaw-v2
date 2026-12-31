//! One session's mailbox, realized as its `inbound.db` and `outbound.db`.
use super::model::*;
use super::paths::{Side, session_mailbox_dir, session_mailbox_path};
use super::rows::{column_text, required, sqlite_timestamp};
use super::{
    ContainerState, DueMessage, InboundRoute, MailboxHistoryMessage, MailboxSessionKey, MailboxTimelineMessage,
    MessageRetry, ProcessingClaim, RecurringMessage, TaskStats, TaskUpdate, WakeEvidence, session_db, tasks,
};
use crate::log;
use anyhow::{Result, bail};
use jsrt::{Value, date, json};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, named_params, params};
use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Channel traffic: `agent` is host notes and agent-to-agent mail, `session-echo` other sessions' messages.
const CHANNEL_ROW: &str = "(channel_type IS NULL OR channel_type NOT IN ('session-echo', 'agent'))";

/// The files stay open for as long as this lives, so drop it before awaiting anything slow.
pub struct MailboxSession {
    inbound: Connection,
    outbound_path: PathBuf,
    outbound: OnceCell<Connection>,
    outbound_writer: OnceCell<Connection>,
}

fn opened(cell: &OnceCell<Connection>, open: impl FnOnce() -> Result<Connection>) -> Result<&Connection> {
    if cell.get().is_none() {
        let _ = cell.set(open()?);
    }
    Ok(cell.get().expect("just opened"))
}

fn exists(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<bool> {
    Ok(db.prepare_cached(sql)?.exists(params)?)
}

/// ts: src/mailbox/sqlite/index.ts#wrapSqliteInbound
impl MailboxSession {
    /// The outbound file is only opened when something reads or writes it.
    pub fn open(inbound: &Path, outbound: &Path) -> Result<Self> {
        Ok(Self {
            inbound: session_db::open_rw(inbound)?,
            outbound_path: outbound.to_path_buf(),
            outbound: OnceCell::new(),
            outbound_writer: OnceCell::new(),
        })
    }
    pub fn set_routing(&self, routing: &SessionRoutingRecord) -> Result<()> {
        session_db::upsert_session_routing(&self.inbound, routing)
    }
    pub fn replace_destinations(&self, entries: &[DestinationRecord]) -> Result<()> {
        session_db::replace_destinations(&self.inbound, entries)
    }
    /// Sequences are allocated per file. The host must never read the container-owned
    /// outbound DB just to insert an inbound row; the split exists to avoid exactly that.
    pub fn insert_message(&self, message: &InboundWrite) -> Result<()> {
        session_db::insert_message(&self.inbound, message, session_db::next_even_seq(&self.inbound)?)
    }
    pub fn count_due_messages(&self) -> Result<i64> {
        session_db::count_due_messages(&self.inbound)
    }
    /// The pending trigger messages a container would pick up now (system rows excluded).
    pub fn due_inbound_messages(&self) -> Result<Vec<DueMessage>> {
        let rows = session_db::due_inbound_messages(&self.inbound)?;
        let due = rows.into_iter().map(|(message_id, timestamp, process_after)| {
            let sent = sqlite_timestamp(timestamp);
            let later = process_after
                .map(sqlite_timestamp)
                .filter(|due| matches!((date::parse(due), date::parse(&sent)), (Some(due), Some(sent)) if due > sent));
            DueMessage { message_id, due_since: later.unwrap_or(sent) }
        });
        Ok(due.collect())
    }
    pub fn mark_message_failed(&self, message_id: &str) -> Result<()> {
        session_db::mark_message_failed(&self.inbound, message_id)
    }
    pub fn retry_with_backoff(&self, message_id: &str, backoff_sec: i64) -> Result<()> {
        session_db::retry_with_backoff(&self.inbound, message_id, backoff_sec)
    }
    pub fn message_for_retry(&self, message_id: &str, status: InboundStatus) -> Result<Option<MessageRetry>> {
        let row = session_db::message_for_retry(&self.inbound, message_id, status.as_str())?;
        Ok(row.map(|(id, tries, process_after)| MessageRetry {
            id,
            tries,
            process_after: process_after.map(sqlite_timestamp),
        }))
    }
    /// Where an inbound chat row came from; `None` for any other kind of row.
    pub fn inbound_route(&self, message_id: &str) -> Result<Option<InboundRoute>> {
        Ok(self
            .inbound
            .query_row(
                "SELECT channel_type, platform_id, thread_id FROM messages_in WHERE id = ? AND kind IN ('chat', 'chat-sdk')",
                [message_id],
                |row| {
                    Ok(InboundRoute {
                        channel_type: column_text(row, "channel_type")?,
                        platform_id: column_text(row, "platform_id")?,
                        thread_id: column_text(row, "thread_id")?,
                    })
                },
            )
            .optional()?)
    }
    /// `script-skip:error` (pre-task script crashed) lands as a FAILED run, which is
    /// true, and lets recurrence derive the trailing failed streak from the rows themselves.
    /// ts: src/mailbox/sqlite/session-db.ts#syncProcessingAcks
    pub fn apply_processing_acks(&self, acks: &[ProcessingAckRecord]) -> Result<()> {
        if acks.is_empty() {
            return Ok(());
        }
        let tx = self.inbound.unchecked_transaction()?;
        for ack in acks {
            let status = if ack.status == ProcessingStatus::ScriptSkipError { "failed" } else { "completed" };
            tx.prepare_cached(
                "UPDATE messages_in SET status = ? WHERE id = ? AND status NOT IN ('completed', 'failed')",
            )?
            .execute([status, &ack.message_id])?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn delivered_ids(&self) -> Result<HashSet<String>> {
        session_db::delivered_ids(&self.inbound)
    }
    pub fn mark_delivered(&self, message_out_id: &str, platform_message_id: Option<&str>) -> Result<()> {
        session_db::mark_delivered(&self.inbound, message_out_id, platform_message_id)
    }
    pub fn mark_delivery_failed(&self, message_out_id: &str) -> Result<()> {
        session_db::mark_delivery_failed(&self.inbound, message_out_id)
    }
    pub fn inbound_source_session_id(&self, message_id: &str) -> Result<Option<String>> {
        session_db::inbound_source_session_id(&self.inbound, message_id)
    }
    pub fn most_recent_peer_source_session_id(&self, peer_agent_group_id: &str) -> Result<Option<String>> {
        session_db::most_recent_peer_source_session_id(&self.inbound, peer_agent_group_id)
    }
    /// True once another agent has messaged this session, answered or not.
    pub fn has_messages_from_other_agents(&self, self_agent_group_id: &str) -> Result<bool> {
        let sql = "SELECT 1 FROM messages_in WHERE channel_type = 'agent' AND platform_id != ? LIMIT 1";
        exists(&self.inbound, sql, [self_agent_group_id])
    }
    /// Whether anything woke this session, or it holds only silent chat (echoes ignored).
    /// Both probes are answered from idx_messages_in_trigger_seq.
    pub fn wake_evidence(&self) -> Result<WakeEvidence> {
        let woken = format!("SELECT 1 FROM messages_in WHERE trigger = 1 AND {CHANNEL_ROW} LIMIT 1");
        if exists(&self.inbound, &woken, [])? {
            return Ok(WakeEvidence::Woken);
        }
        let chatter = format!(
            "SELECT 1 FROM messages_in WHERE trigger = 0 AND kind IN ('chat', 'chat-sdk') AND {CHANNEL_ROW} LIMIT 1"
        );
        Ok(if exists(&self.inbound, &chatter, [])? { WakeEvidence::Chatter } else { WakeEvidence::None })
    }
    pub fn insert_task(&self, task: &TaskWrite) -> Result<()> {
        tasks::insert_task_row(&self.inbound, task, session_db::next_even_seq(&self.inbound)?)
    }
    /// Atomically insert a series' next occurrence and clear the recurrence on
    /// the completed original. Split writes tear on a crash: an inserted next
    /// occurrence with the original's recurrence intact re-clones the series on
    /// the following tick (duplicate runs), while the reverse order silently
    /// kills the series. The same step drops the content of the series' older
    /// finished occurrences, so a series keeps one copy of its payload.
    pub fn arm_next_task(&self, original_id: &str, task: &TaskWrite) -> Result<()> {
        let sequence = session_db::next_even_seq(&self.inbound)?;
        let tx = self.inbound.unchecked_transaction()?;
        tasks::insert_task_row(&tx, task, sequence)?;
        tasks::clear_recurrence(&tx, original_id)?;
        tasks::compact_superseded_occurrences(&tx, &task.series_id, sequence)?;
        tx.commit()?;
        Ok(())
    }
    /// All live tasks when no id is given.
    pub fn cancel_task(&self, task_id: Option<&str>) -> Result<usize> {
        match task_id {
            None => tasks::cancel_all_tasks(&self.inbound),
            Some(id) => tasks::cancel_task(&self.inbound, id),
        }
    }
    pub fn pause_task(&self, task_id: &str) -> Result<usize> {
        tasks::pause_task(&self.inbound, task_id)
    }
    pub fn resume_task(&self, task_id: &str) -> Result<usize> {
        tasks::resume_task(&self.inbound, task_id)
    }
    pub fn delete_task(&self, task_id: &str) -> Result<usize> {
        tasks::delete_task(&self.inbound, task_id)
    }
    pub fn update_task(&self, task_id: &str, update: &TaskUpdate) -> Result<usize> {
        tasks::update_task(&self.inbound, task_id, update)
    }
    pub fn list_live_tasks(&self, status: Option<LiveTaskStatus>) -> Result<Vec<TaskRecord>> {
        tasks::list_live_tasks(&self.inbound, status)
    }
    pub fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>> {
        tasks::get_task(&self.inbound, task_id)
    }
    pub fn task_stats(&self, series_id: &str) -> Result<TaskStats> {
        tasks::task_stats(&self.inbound, series_id)
    }
    pub fn completed_recurring(&self) -> Result<Vec<RecurringMessage>> {
        tasks::completed_recurring(&self.inbound)
    }
    pub fn trailing_failed_runs(&self, series_id: &str) -> Result<usize> {
        tasks::trailing_failed_runs(&self.inbound, series_id)
    }
    pub fn clear_recurrence(&self, message_id: &str) -> Result<()> {
        tasks::clear_recurrence(&self.inbound, message_id)
    }
    pub fn count_live_tasks(&self) -> Result<i64> {
        Ok(self.inbound.query_row(
            "SELECT COUNT(*) FROM messages_in WHERE kind = 'task' AND status IN ('pending', 'paused')",
            [],
            |row| row.get(0),
        )?)
    }
    /// Drop pending rows of a channel type older than `before`, then all but the newest `keep`.
    pub fn prune_pending_messages(&self, channel_type: &str, before: &str, keep: i64) -> Result<usize> {
        let expired = self.inbound.execute(
            "DELETE FROM messages_in
              WHERE channel_type = ? AND status = 'pending'
                AND datetime(timestamp) < datetime(?)",
            [channel_type, before],
        )?;
        let overflow = self.inbound.execute(
            "DELETE FROM messages_in
              WHERE channel_type = ?1 AND status = 'pending'
                AND seq NOT IN (
                  SELECT seq FROM messages_in
                   WHERE channel_type = ?1 AND status = 'pending'
                   ORDER BY seq DESC LIMIT ?2
                )",
            params![channel_type, keep],
        )?;
        Ok(expired + overflow)
    }
    pub fn inbound_history(&self, limit: i64) -> Result<Vec<MailboxHistoryMessage>> {
        let mut query = self
            .inbound
            .prepare_cached("SELECT timestamp, kind, content FROM messages_in ORDER BY seq DESC LIMIT ?")?;
        let rows = query.query_map([limit], |row| {
            Ok(MailboxHistoryMessage {
                timestamp: sqlite_timestamp(required(row, "timestamp")?),
                kind: required(row, "kind")?,
                content: required(row, "content")?,
                platform_message_id: None,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
    pub fn conversation_root(&self) -> Result<Option<MailboxTimelineMessage>> {
        let sql = format!(
            "SELECT timestamp, content FROM messages_in WHERE kind IN ('chat','chat-sdk') AND trigger = 1 AND {CHANNEL_ROW} ORDER BY seq ASC LIMIT 1"
        );
        let root = self.inbound.query_row(&sql, [], |row| {
            Ok(MailboxTimelineMessage {
                timestamp: sqlite_timestamp(required(row, "timestamp")?),
                content: required(row, "content")?,
                platform_message_id: None,
            })
        });
        Ok(root.optional()?)
    }
    pub fn find_task_by_series_slug(&self, slug: &str) -> Result<Option<TaskRecord>> {
        tasks::find_task_by_series_slug(&self.inbound, slug)
    }
}

/// ts: src/mailbox/sqlite/index.ts#wrapSqliteOutbound
impl MailboxSession {
    fn readable(&self) -> Result<&Connection> {
        opened(&self.outbound, || session_db::open_read_only(&self.outbound_path))
    }
    fn writable(&self) -> Result<&Connection> {
        opened(&self.outbound_writer, || session_db::open_rw(&self.outbound_path))
    }
    /// The inbound DB's delivered table holds the platform's id for each delivered post.
    fn platform_message_id(&self, outbound_id: &str) -> Result<Option<String>> {
        let mut query =
            self.inbound.prepare_cached("SELECT platform_message_id FROM delivered WHERE message_out_id = ?")?;
        let found = query.query_row([outbound_id], |row| column_text(row, "platform_message_id")).optional()?;
        Ok(found.flatten())
    }

    pub fn terminal_processing_acks(&self) -> Result<Vec<ProcessingAckRecord>> {
        let rows: Vec<Value> = self
            .readable()?
            .prepare_cached(
                "SELECT message_id, status, status_changed FROM processing_ack WHERE status IN ('completed', 'failed', 'script-skip:error')",
            )?
            .query_map([], |row| {
                Ok(json!({
                    "messageId": column_text(row, "message_id")?,
                    "status": column_text(row, "status")?,
                    "statusChanged": column_text(row, "status_changed")?.map(sqlite_timestamp),
                }))
            })?
            .collect::<Result<_, _>>()?;
        rows.iter().map(parse_processing_ack_record).collect()
    }
    pub fn processing_claims(&self) -> Result<Vec<ProcessingClaim>> {
        let claims = session_db::processing_claims(self.readable()?)?;
        let checked = claims.into_iter().map(|(message_id, changed)| {
            let record = parse_processing_ack_record(&json!({
                "messageId": message_id, "status": "processing", "statusChanged": sqlite_timestamp(changed),
            }))?;
            Ok(ProcessingClaim { message_id: record.message_id, status_changed: record.status_changed })
        });
        checked.collect()
    }
    pub fn delete_orphan_processing_claims(&self) -> Result<usize> {
        session_db::delete_orphan_processing_claims(self.writable()?)
    }
    /// ts: src/mailbox/sqlite/session-db.ts#getContainerState
    ///
    /// The container's tool in flight. `None` too for a session DB from before the table existed.
    pub fn container_state(&self) -> Result<Option<ContainerState>> {
        let row = self.readable()?.query_row(
            "SELECT current_tool, tool_declared_timeout_ms, tool_started_at, updated_at
               FROM container_state WHERE id = 1",
            [],
            |row| {
                Ok(json!({
                    "currentTool": column_text(row, "current_tool")?,
                    "toolDeclaredTimeoutMs": row.get::<_, Option<i64>>("tool_declared_timeout_ms")?,
                    "toolStartedAt": column_text(row, "tool_started_at")?.map(sqlite_timestamp),
                    "updatedAt": column_text(row, "updated_at")?.map(sqlite_timestamp),
                }))
            },
        );
        match row {
            Ok(row) => Ok(Some(parse_container_record(&row)?.into())),
            Err(_) => Ok(None),
        }
    }
    /// ts: src/mailbox/sqlite/session-db.ts#getDueOutboundMessages
    pub fn due_messages(&self, exclude: &HashSet<String>) -> Result<Vec<OutboundDelivery>> {
        let mut query = self.readable()?.prepare_cached(
            "SELECT * FROM messages_out
             WHERE (deliver_after IS NULL OR datetime(deliver_after) <= datetime('now'))
             ORDER BY timestamp ASC",
        )?;
        let mut rows = query.query([])?;
        let mut due = Vec::new();
        while let Some(row) = rows.next()? {
            let id = column_text(row, "id")?;
            if exclude.contains(id.as_deref().unwrap_or("null")) {
                continue;
            }
            due.push(match strict_delivery(row) {
                Ok(delivery) => delivery,
                // One malformed row must not block the whole delivery queue: fall
                // back to a best-effort read so the row goes through the normal
                // per-message retry and mark-failed path instead of throwing
                // out of the entire drain on every poll.
                Err(error) => {
                    log::warn(
                        "Malformed outbound row — delivering best-effort",
                        json!({"id": id, "err": log::err(&error)}),
                    );
                    OutboundDelivery {
                        id: required(row, "id")?,
                        kind: required(row, "kind")?,
                        platform_id: column_text(row, "platform_id")?,
                        channel_type: column_text(row, "channel_type")?,
                        thread_id: column_text(row, "thread_id")?,
                        content: required(row, "content")?,
                        in_reply_to: column_text(row, "in_reply_to")?,
                    }
                }
            });
        }
        Ok(due)
    }
    pub fn write_direct(&self, message: &DirectOutboundWrite) -> Result<()> {
        let db = self.writable()?;
        let max = db.query_row("SELECT COALESCE(MAX(seq), 0) FROM messages_out", [], |row| row.get(0))?;
        let r = create_direct_outbound_record(message, session_db::next_even(max), &date::now_iso())?;
        db.execute(
            "INSERT OR IGNORE INTO messages_out
               (id, seq, in_reply_to, timestamp, deliver_after, recurrence, kind, platform_id, channel_type, thread_id, content)
             VALUES
               (:id, :sequence, :inReplyTo, :timestamp, :deliverAfter, :recurrence, :kind, :platformId, :channelType, :threadId, :content)",
            named_params! {
                ":id": r.id, ":sequence": r.sequence, ":inReplyTo": r.in_reply_to, ":timestamp": r.timestamp,
                ":deliverAfter": r.deliver_after, ":recurrence": r.recurrence, ":kind": r.kind,
                ":platformId": r.platform_id, ":channelType": r.channel_type, ":threadId": r.thread_id,
                ":content": r.content,
            },
        )?;
        Ok(())
    }
    pub fn outbound_history(&self, limit: i64) -> Result<Vec<MailboxHistoryMessage>> {
        let rows: Vec<(String, MailboxHistoryMessage)> = self
            .readable()?
            .prepare_cached("SELECT id, timestamp, kind, content FROM messages_out ORDER BY seq DESC LIMIT ?")?
            .query_map([limit], |row| {
                let message = MailboxHistoryMessage {
                    timestamp: sqlite_timestamp(required(row, "timestamp")?),
                    kind: required(row, "kind")?,
                    content: required(row, "content")?,
                    platform_message_id: None,
                };
                Ok((required(row, "id")?, message))
            })?
            .collect::<Result<_, _>>()?;
        rows.into_iter()
            .map(|(id, message)| {
                Ok(MailboxHistoryMessage { platform_message_id: self.platform_message_id(&id)?, ..message })
            })
            .collect()
    }
    pub fn top_level_outbound(&self, limit: i64) -> Result<Vec<MailboxTimelineMessage>> {
        let rows: Vec<(String, String, String)> = self
            .readable()?
            .prepare_cached(
                "SELECT id, timestamp, content FROM messages_out WHERE kind NOT IN ('system','task_log') \
                 AND (channel_type IS NULL OR channel_type != 'agent') \
                 AND (thread_id IS NULL OR thread_id = '' OR thread_id LIKE '%:') \
                 ORDER BY seq DESC LIMIT ?",
            )?
            .query_map([limit], |row| {
                Ok((required(row, "id")?, required(row, "timestamp")?, required(row, "content")?))
            })?
            .collect::<Result<_, _>>()?;
        rows.into_iter()
            .map(|(id, timestamp, content)| {
                Ok(MailboxTimelineMessage {
                    timestamp: sqlite_timestamp(timestamp),
                    content,
                    platform_message_id: self.platform_message_id(&id)?,
                })
            })
            .collect()
    }
    /// True once this session has messaged another agent, which routes its replies back here.
    pub fn has_messages_to_other_agents(&self, self_agent_group_id: &str) -> Result<bool> {
        let sql = "SELECT 1 FROM messages_out WHERE channel_type = 'agent' AND platform_id != ? LIMIT 1";
        exists(self.readable()?, sql, [self_agent_group_id])
    }
}

fn strict_delivery(row: &Row<'_>) -> Result<OutboundDelivery> {
    let get = |column: &str| -> Result<Value> {
        Ok(match row.get_ref(column)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(n) => json!(n),
            ValueRef::Real(n) => jsrt::json::number(n),
            ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
            ValueRef::Blob(bytes) => json!(bytes),
        })
    };
    let time = |column: &str| -> Result<Value> {
        Ok(match get(column)? {
            Value::String(text) => json!(sqlite_timestamp(text)),
            other => other,
        })
    };
    outbound_delivery(&parse_outbound_record(&json!({
        "id": get("id")?, "sequence": get("seq")?, "inReplyTo": get("in_reply_to")?,
        "timestamp": time("timestamp")?, "deliverAfter": time("deliver_after")?,
        "recurrence": get("recurrence")?, "kind": get("kind")?, "platformId": get("platform_id")?,
        "channelType": get("channel_type")?, "threadId": get("thread_id")?, "content": get("content")?,
    }))?)
}

/// ts: src/mailbox/sqlite/index.ts#SqliteAgentMailbox
///
/// Every session mailbox under one data directory.
pub struct SqliteAgentMailbox {
    data_dir: PathBuf,
    /// Inbound DB paths whose legacy-shape migrations already ran this process.
    migrated: RefCell<HashSet<PathBuf>>,
}

impl SqliteAgentMailbox {
    pub fn new(data_dir: &Path) -> Self {
        Self { data_dir: data_dir.to_path_buf(), migrated: RefCell::default() }
    }
    fn path(&self, key: &MailboxSessionKey, side: Side) -> PathBuf {
        session_mailbox_path(&self.data_dir, key, side)
    }
    /// True only when storage for the key is already there. Never creates it.
    pub fn exists(&self, key: &MailboxSessionKey) -> bool {
        self.path(key, Side::Inbound).exists() && self.path(key, Side::Outbound).exists()
    }
    pub fn prepare(&self, key: &MailboxSessionKey) -> Result<()> {
        std::fs::create_dir_all(session_mailbox_dir(&self.data_dir, key))?;
        for side in [Side::Inbound, Side::Outbound] {
            let path = self.path(key, side);
            if !path.exists() {
                session_db::ensure_schema(&path, side)?;
            }
        }
        Ok(())
    }
    pub fn destroy(&self, key: &MailboxSessionKey) -> Result<()> {
        self.migrated.borrow_mut().remove(&self.path(key, Side::Inbound));
        for side in [Side::Inbound, Side::Outbound] {
            for suffix in ["", "-journal", "-shm", "-wal"] {
                let mut file = self.path(key, side).into_os_string();
                file.push(suffix);
                match std::fs::remove_file(file) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
                    _ => {}
                }
            }
        }
        Ok(())
    }
    /// Open a prepared mailbox. It closes when the session is dropped.
    pub fn session(&self, key: &MailboxSessionKey) -> Result<MailboxSession> {
        if !self.exists(key) {
            bail!("Mailbox is not prepared: {}/{}", key.agent_group_id, key.session_id);
        }
        let path = self.path(key, Side::Inbound);
        let mailbox = MailboxSession::open(&path, &self.path(key, Side::Outbound))?;
        if !self.migrated.borrow().contains(&path) {
            session_db::migrate_messages_in_table(&mailbox.inbound)?;
            session_db::migrate_delivered_table(&mailbox.inbound)?;
            self.migrated.borrow_mut().insert(path);
        }
        Ok(mailbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> MailboxSessionKey {
        MailboxSessionKey { agent_group_id: "ag-1".into(), session_id: "s-1".into() }
    }

    // verifies: src/mailbox/sqlite/index.ts#SqliteAgentMailbox
    // verifies: src/mailbox/sqlite/paths.ts#{sessionMailboxDir,sessionMailboxPath,inboundDbPath,outboundDbPath}
    // verifies: src/mailbox/sqlite/session-db.ts#{migrateMessagesInTable,migrateDeliveredTable}
    #[test]
    fn an_old_mailbox_is_upgraded_when_opened() {
        let data = std::env::temp_dir().join(format!("nanoclaw-mailbox-{}", std::process::id()));
        let mailbox = SqliteAgentMailbox::new(&data);
        let error = mailbox.session(&key()).err().unwrap().to_string();
        assert_eq!(error, "Mailbox is not prepared: ag-1/s-1");
        mailbox.prepare(&key()).unwrap();
        let path = data.join("v2-sessions/ag-1/s-1/inbound.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP TABLE messages_in; DROP TABLE delivered;
                 CREATE TABLE messages_in (id TEXT PRIMARY KEY, seq INTEGER UNIQUE, kind TEXT NOT NULL,
                   timestamp TEXT NOT NULL, status TEXT DEFAULT 'pending', process_after TEXT, recurrence TEXT,
                   tries INTEGER DEFAULT 0, platform_id TEXT, channel_type TEXT, thread_id TEXT, content TEXT NOT NULL);
                 INSERT INTO messages_in (id, seq, kind, timestamp, content) VALUES ('t', 5, 'task', '2020-01-01 10:00:00', '{}');
                 CREATE TABLE delivered (message_out_id TEXT PRIMARY KEY, delivered_at TEXT NOT NULL);
                 INSERT INTO delivered VALUES ('o', '2020-01-01 10:00:00');",
            )
            .unwrap();
        let session = mailbox.session(&key()).unwrap();
        let task = session.get_task("t").unwrap().unwrap();
        assert_eq!((task.series_id.as_deref(), task.timestamp.as_str()), (Some("t"), "2020-01-01T10:00:00.000Z"));
        assert_eq!(session.count_due_messages().unwrap(), 1);
        session.mark_delivered("o2", Some("p")).unwrap();
        assert_eq!(session.delivered_ids().unwrap().len(), 2);
        drop(session);
        mailbox.destroy(&key()).unwrap();
        assert!(!mailbox.exists(&key()));
        std::fs::remove_dir_all(&data).unwrap();
    }

    // A container-written row the contract refuses still goes out, so it cannot block the queue.
    #[test]
    fn a_malformed_outbound_row_is_delivered_best_effort() {
        let data = std::env::temp_dir().join(format!("nanoclaw-malformed-{}", std::process::id()));
        let mailbox = SqliteAgentMailbox::new(&data);
        mailbox.prepare(&key()).unwrap();
        Connection::open(data.join("v2-sessions/ag-1/s-1/outbound.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO messages_out (id, seq, timestamp, kind, content) VALUES ('bad', 1, 'yesterday', 'chat', x'6869');
                 INSERT INTO messages_out (id, seq, timestamp, kind, content) VALUES ('good', 3, '2020-01-01 10:00:00', 'chat', 'yo');",
            )
            .unwrap();
        let session = mailbox.session(&key()).unwrap();
        let due = session.due_messages(&HashSet::new()).unwrap();
        let due: Vec<_> = due.iter().map(|m| (m.id.as_str(), m.content.as_str())).collect();
        assert_eq!(due, [("good", "yo"), ("bad", "hi")]);
        std::fs::remove_dir_all(&data).unwrap();
    }
}
