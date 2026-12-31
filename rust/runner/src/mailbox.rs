//! The runner's side of a session mailbox.
//!
//! The session uses two SQLite files, to eliminate write contention across the
//! host-container mount boundary:
//!
//! - `inbound.db`: the host writes new messages here; the runner opens it READ-ONLY.
//! - `outbound.db`: the runner writes answers and acks here; the host opens it read-only.
//!
//! Each file has one writing side while a container runs, so host and container do not
//! contend for its write lock. Inside the container the runner, the MCP server and each
//! `ncl` call all write `outbound.db`, so its opener must wait for the lock.
//!
//! `inbound.db` MUST be `journal_mode=DELETE` (the host sets it when it creates the file).
//! WAL's `-shm` is memory-mapped and VirtioFS does not propagate mmap coherency from host
//! to guest, so a WAL file would leave this reader frozen on an early snapshot.
use anyhow::{Context, Result};
use jsrt::{Value, date, json};
use nanoclaw_core::mailbox::{self as model, *};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, Row, params};
use std::cell::{OnceCell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MID_WRITE_RETRY: Duration = Duration::from_secs(1);
const MID_WRITE_BACKOFF: Duration = Duration::from_millis(10);
const EPOCH: &str = "1970-01-01T00:00:00.000Z";

/// A VM file share such as Docker Desktop's does not carry the host's SQLite locks into
/// the container, so a read can land mid host write: the host's live journal then looks
/// like one needing rollback, or a page reads torn. Both clear once the host commits.
fn is_mid_write(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error) {
        Some(e) => {
            e.code == ErrorCode::DatabaseCorrupt || e.extended_code.get() == rusqlite::ffi::SQLITE_READONLY_ROLLBACK
        }
        None => false,
    }
}

/// ts: container/agent-runner/src/mailbox/sqlite/index.ts#SqliteAgentMailbox
pub struct Mailbox {
    inbound: PathBuf,
    outbound: PathBuf,
    writer: OnceCell<Connection>,
    has_on_wake: RefCell<Option<bool>>,
}

/// The newest inbound message from a channel: its thread and id.
#[derive(Clone, Debug, PartialEq)]
pub struct LatestRoute {
    pub thread_id: Option<String>,
    pub in_reply_to: String,
}

/// Why a pre-task script skipped its task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// The script said not to wake the agent.
    Gated,
    /// The script broke.
    Error,
}

/// `null` when the row has no such column: older session files lack the newer ones.
fn text(row: &Row<'_>, column: &str) -> Value {
    column_text(row, column).ok().flatten().into()
}

fn timestamp(row: &Row<'_>, column: &str) -> Value {
    column_text(row, column).ok().flatten().map(sqlite_timestamp).into()
}

fn integer(row: &Row<'_>, column: &str) -> Value {
    match row.get_ref(column) {
        Ok(ValueRef::Integer(n)) => n.into(),
        Ok(ValueRef::Real(n)) => json::number(n),
        _ => Value::Null,
    }
}

fn is_one(row: &Row<'_>, column: &str) -> bool {
    integer(row, column) == 1
}

/// A row in the shape the mailbox contract checks.
struct RawInbound {
    id: String,
    record: Value,
}

fn raw_inbound(row: &Row<'_>) -> rusqlite::Result<RawInbound> {
    let record = jsrt::json!({
        "id": text(row, "id"),
        "sequence": integer(row, "seq"),
        "kind": text(row, "kind"),
        "timestamp": timestamp(row, "timestamp"),
        "status": text(row, "status"),
        "processAfter": timestamp(row, "process_after"),
        "recurrence": text(row, "recurrence"),
        "seriesId": text(row, "series_id"),
        "tries": integer(row, "tries"),
        "trigger": is_one(row, "trigger"),
        "platformId": text(row, "platform_id"),
        "channelType": text(row, "channel_type"),
        "threadId": text(row, "thread_id"),
        "content": text(row, "content"),
        "sourceSessionId": text(row, "source_session_id"),
        "onWake": is_one(row, "on_wake"),
    });
    Ok(RawInbound { id: column_text(row, "id")?.unwrap_or_default(), record })
}

fn raw_outbound(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(jsrt::json!({
        "id": text(row, "id"),
        "sequence": integer(row, "seq"),
        "inReplyTo": text(row, "in_reply_to"),
        "timestamp": timestamp(row, "timestamp"),
        "deliverAfter": timestamp(row, "deliver_after"),
        "recurrence": text(row, "recurrence"),
        "kind": text(row, "kind"),
        "platformId": text(row, "platform_id"),
        "channelType": text(row, "channel_type"),
        "threadId": text(row, "thread_id"),
        "content": text(row, "content"),
    }))
}

fn raw_routing(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(jsrt::json!({
        "channelType": text(row, "channel_type"),
        "platformId": text(row, "platform_id"),
        "threadId": text(row, "thread_id"),
    }))
}

fn raw_destination(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(jsrt::json!({
        "name": text(row, "name"),
        "displayName": text(row, "display_name"),
        "type": text(row, "type"),
        "channelType": text(row, "channel_type"),
        "platformId": text(row, "platform_id"),
        "agentGroupId": text(row, "agent_group_id"),
    }))
}

impl Mailbox {
    /// The files are opened when something needs them.
    pub fn new(inbound: PathBuf, outbound: PathBuf) -> Self {
        Self { inbound, outbound, writer: OnceCell::new(), has_on_wake: RefCell::new(None) }
    }

    pub fn in_dir(dir: &Path) -> Self {
        Self::new(dir.join("inbound.db"), dir.join("outbound.db"))
    }

    /// Tells when the host has written something.
    pub fn host_commits(&self) -> Commits {
        let commits = Commits::new(paths::Side::Inbound);
        commits.watch_only(self.inbound.parent().map(|folder| (String::new(), folder.to_path_buf())));
        commits
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/connection.ts#readInbound
    ///
    /// Run `read` against a fresh read-only connection, closed after. Fresh every time
    /// because host writes don't reliably invalidate SQLite's caches across virtiofs/NFS
    /// mounts; opening costs microseconds. `read` may run more than once.
    fn read_inbound<T>(&self, read: impl Fn(&Connection) -> Result<T>) -> Result<T> {
        let deadline = Instant::now() + MID_WRITE_RETRY;
        loop {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let db = Connection::open_with_flags(&self.inbound, flags)?;
            db.busy_timeout(Duration::from_secs(5))?;
            let result = db.pragma_update(None, "mmap_size", 0).map_err(Into::into).and_then(|()| read(&db));
            match result {
                Err(error) if is_mid_write(&error) && Instant::now() < deadline => {
                    drop(db);
                    std::thread::sleep(MID_WRITE_BACKOFF);
                }
                result => return result,
            }
        }
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/connection.ts#getOutboundDb
    fn outbound(&self) -> Result<&Connection> {
        if self.writer.get().is_none() {
            let _ = self.writer.set(open_outbound(&self.outbound)?);
        }
        Ok(self.writer.get().expect("just opened"))
    }

    fn acknowledged(&self) -> Result<HashSet<String>> {
        let mut query = self.outbound()?.prepare_cached("SELECT message_id FROM processing_ack")?;
        Ok(query.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?)
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetPendingMessages
    /// ts: container/agent-runner/src/db/messages-in.ts#getPendingMessages
    ///
    /// Messages due for processing that this runner has not claimed yet.
    ///
    /// Selection is two-phase so accumulated context can never crowd a wake row out of the
    /// batch: all due trigger rows come first (oldest first, up to `limit`), then the
    /// remaining slots fill with the NEWEST due context rows. The combined batch is in
    /// chronological order.
    ///
    /// ORDER MATTERS: claim filtering runs BEFORE the windowing. Rows this runner already
    /// claimed can remain pending until the host sweep syncs; windowing first would let a
    /// batch of those fill the window, and genuinely new rows beyond it would be invisible
    /// for the rest of the turn.
    pub fn pending_messages(&self, limit: f64, is_first_poll: bool) -> Result<Vec<InboundRecord>> {
        struct Pending {
            seq: i64,
            trigger: i64,
            raw: RawInbound,
        }
        let pending = self.read_inbound(|db| {
            let on_wake = if self.has_on_wake_column(db)? { "AND (on_wake = 0 OR ?1 = 1)" } else { "AND ?1 = ?1" };
            let mut query = db.prepare(&format!(
                "SELECT * FROM messages_in
                 WHERE status = 'pending'
                   AND (process_after IS NULL OR datetime(process_after) <= datetime('now'))
                   {on_wake}
                 ORDER BY seq ASC"
            ))?;
            let rows = query.query_map([is_first_poll], |row| {
                Ok(Pending {
                    seq: integer(row, "seq").as_i64().unwrap_or(0),
                    trigger: integer(row, "trigger").as_i64().unwrap_or(-1),
                    raw: raw_inbound(row)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let acknowledged = self.acknowledged()?;
        let unclaimed = pending.into_iter().filter(|row| !acknowledged.contains(&row.raw.id));
        let (mut wake, mut context) = (Vec::new(), Vec::new());
        for row in unclaimed {
            match row.trigger {
                1 => wake.push(row),
                0 => context.push(row),
                _ => {}
            }
        }
        wake.truncate(limit as usize);
        let room = limit - wake.len() as f64;
        // As `slice(-room)` has it: less than one is zero, and `slice(0)` is everything.
        let kept = if room > 0.0 && room < 1.0 { context.len() } else { room as usize };
        wake.extend(context.drain(context.len().saturating_sub(kept)..));
        wake.sort_by_key(|row| row.seq);
        Ok(wake
            .into_iter()
            .filter_map(|row| match parse_inbound_record(&row.raw.record) {
                Ok(message) => Some(message),
                Err(error) => {
                    eprintln!("[agent-runner] Skipping invalid inbound mailbox row {}: Error: {error}", row.raw.id);
                    None
                }
            })
            .collect())
    }

    fn has_on_wake_column(&self, db: &Connection) -> Result<bool> {
        if let Some(known) = *self.has_on_wake.borrow() {
            return Ok(known);
        }
        let known = db.column_exists(None, "messages_in", "on_wake")?;
        *self.has_on_wake.borrow_mut() = Some(known);
        Ok(known)
    }

    /// ts: container/agent-runner/src/db/messages-in.ts#{markProcessing,markCompleted,markFailed}
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#{sqliteMarkProcessing,sqliteMarkCompleted,sqliteMarkFailed}
    pub fn mark(&self, ids: impl IntoIterator<Item = impl AsRef<str>>, status: ProcessingStatus) -> Result<()> {
        let mut ids = ids.into_iter().peekable();
        if ids.peek().is_none() {
            return Ok(());
        }
        let tx = self.outbound()?.unchecked_transaction()?;
        for id in ids {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO processing_ack (message_id, status, status_changed) VALUES (?, ?, ?)",
            )?
            .execute(params![id.as_ref(), status.as_str(), date::now_iso()])?;
        }
        Ok(tx.commit()?)
    }

    /// Give back messages that were claimed but not handled, so that they are pending again.
    pub fn release<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Result<()> {
        for id in ids {
            self.outbound()?
                .prepare_cached("DELETE FROM processing_ack WHERE message_id = ? AND status = 'processing'")?
                .execute([id])?;
        }
        Ok(())
    }

    /// ts: container/agent-runner/src/db/messages-in.ts#markScriptSkipped
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteMarkScriptSkipped
    ///
    /// A script that broke is told apart from one that said no, so the host can count
    /// consecutive failures and back off.
    pub fn mark_script_skipped(&self, skips: &[(String, SkipReason)]) -> Result<()> {
        for (id, reason) in skips {
            let status = match reason {
                SkipReason::Error => ProcessingStatus::ScriptSkipError,
                SkipReason::Gated => ProcessingStatus::Completed,
            };
            self.mark([id], status)?;
        }
        Ok(())
    }

    fn find_inbound(&self, sql: &str, param: &str) -> Result<Option<InboundRecord>> {
        let row = self.read_inbound(|db| Ok(db.prepare(sql)?.query_row([param], raw_inbound).optional()?))?;
        row.map(|row| parse_inbound_record(&row.record)).transpose()
    }

    /// ts: container/agent-runner/src/db/messages-in.ts#findQuestionResponse
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteFindQuestionResponse
    pub fn find_question_response(&self, question_id: &str) -> Result<Option<InboundRecord>> {
        let answer = self.find_inbound(
            "SELECT * FROM messages_in WHERE status = 'pending' AND content LIKE ?",
            &format!("%\"questionId\":\"{question_id}\"%"),
        )?;
        let Some(answer) = answer else { return Ok(None) };
        let taken = self
            .outbound()?
            .prepare_cached("SELECT 1 FROM processing_ack WHERE message_id = ?")?
            .exists([answer.id.as_str()])?;
        Ok((!taken).then_some(answer))
    }

    /// ts: container/agent-runner/src/db/messages-in.ts#findCliResponse
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteFindCliResponse
    pub fn find_cli_response(&self, request_id: &str) -> Result<Option<InboundRecord>> {
        self.find_inbound(
            "SELECT * FROM messages_in WHERE status = 'pending' AND content LIKE ?",
            &format!("%\"requestId\":\"{request_id}\"%"),
        )
    }

    /// ts: container/agent-runner/src/db/messages-out.ts#writeMessageOut
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteWriteMessageOut
    ///
    /// The container uses odd sequence numbers, the host even ones.
    pub fn write_message_out(&self, message: &OutboundWrite) -> Result<i64> {
        let db = self.outbound()?;
        // Dropped on an error, which rolls back.
        let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
        let newest = |db: &Connection, table: &str| {
            db.query_row(&format!("SELECT COALESCE(MAX(seq), 0) FROM {table}"), [], |row| row.get::<_, i64>(0))
        };
        let max = newest(&tx, "messages_out")?.max(self.read_inbound(|db| Ok(newest(db, "messages_in")?))?);
        let sequence = if max % 2 == 0 { max + 1 } else { max + 2 };
        let record = create_outbound_record(message, sequence, &date::now_iso())?;
        tx.prepare_cached(
            "INSERT INTO messages_out
               (id, seq, in_reply_to, timestamp, deliver_after, recurrence, kind, platform_id, channel_type, thread_id, content)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![
            record.id,
            record.sequence,
            record.in_reply_to,
            record.timestamp,
            record.deliver_after,
            record.recurrence,
            record.kind,
            record.platform_id,
            record.channel_type,
            record.thread_id,
            record.content,
        ])?;
        tx.commit()?;
        Ok(sequence)
    }

    /// ts: container/agent-runner/src/db/messages-out.ts#getMessageIdBySeq
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetMessageIdBySeq
    ///
    /// The platform's id once the message is delivered, else its own.
    pub fn message_id_by_seq(&self, sequence: i64) -> Result<Option<String>> {
        let inbound = self.read_inbound(|db| {
            Ok(db
                .prepare("SELECT id FROM messages_in WHERE seq = ?")?
                .query_row([sequence], |r| r.get(0))
                .optional()?)
        })?;
        if inbound.is_some() {
            return Ok(inbound);
        }
        let outbound: Option<String> = self
            .outbound()?
            .prepare_cached("SELECT id FROM messages_out WHERE seq = ?")?
            .query_row([sequence], |row| row.get(0))
            .optional()?;
        let Some(id) = outbound else { return Ok(None) };
        let delivered: Option<Option<String>> = self.read_inbound(|db| {
            Ok(db
                .prepare("SELECT platform_message_id FROM delivered WHERE message_out_id = ?")?
                .query_row([&id], |row| column_text(row, "platform_message_id"))
                .optional()?)
        })?;
        Ok(Some(delivered.flatten().filter(|id| !id.is_empty()).unwrap_or(id)))
    }

    /// ts: container/agent-runner/src/db/messages-out.ts#getDeliveryStatus
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetDeliveryStatus
    ///
    /// `None` until the host delivers the message or gives up on it.
    pub fn delivery_status(&self, message_out_id: &str) -> Result<Option<DeliveryStatus>> {
        let status: Option<Option<String>> = self.read_inbound(|db| {
            Ok(db
                .prepare("SELECT status FROM delivered WHERE message_out_id = ?")?
                .query_row([message_out_id], |row| column_text(row, "status"))
                .optional()?)
        })?;
        Ok(status.map(|status| match status.as_deref() {
            Some("failed") => DeliveryStatus::Failed,
            _ => DeliveryStatus::Delivered,
        }))
    }

    /// ts: container/agent-runner/src/db/messages-out.ts#getRoutingBySeq
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetRoutingBySeq
    pub fn routing_by_seq(&self, sequence: i64) -> Result<Option<SessionRoutingRecord>> {
        let sql = |table: &str| format!("SELECT channel_type, platform_id, thread_id FROM {table} WHERE seq = ?");
        let inbound = self
            .read_inbound(|db| Ok(db.prepare(&sql("messages_in"))?.query_row([sequence], raw_routing).optional()?))?;
        let row = match inbound {
            Some(row) => Some(row),
            None => self.outbound()?.prepare(&sql("messages_out"))?.query_row([sequence], raw_routing).optional()?,
        };
        row.map(|row| parse_session_routing_record(&row)).transpose()
    }

    pub fn latest_inbound_route(&self, channel_type: &str, platform_id: &str) -> Result<Option<LatestRoute>> {
        self.read_inbound(|db| {
            Ok(db
                .prepare(
                    "SELECT id, thread_id FROM messages_in
                     WHERE channel_type = ? AND platform_id = ?
                     ORDER BY seq DESC LIMIT 1",
                )?
                .query_row([channel_type, platform_id], |row| {
                    Ok(LatestRoute { thread_id: column_text(row, "thread_id")?, in_reply_to: row.get("id")? })
                })
                .optional()?)
        })
    }

    /// ts: container/agent-runner/src/db/messages-out.ts#getUndeliveredMessages
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetUndeliveredMessages
    ///
    /// Every message that is due. The runner cannot tell which ones the host has delivered.
    pub fn messages_out(&self) -> Result<Vec<OutboundRecord>> {
        let mut query = self.outbound()?.prepare_cached(
            "SELECT * FROM messages_out
             WHERE (deliver_after IS NULL OR datetime(deliver_after) <= datetime('now'))
             ORDER BY timestamp ASC",
        )?;
        let rows = query.query_map([], raw_outbound)?.collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(parse_outbound_record).collect()
    }

    /// ts: container/agent-runner/src/db/session-routing.ts#getSessionRouting
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetSessionRouting
    pub fn session_routing(&self) -> Result<SessionRoutingRecord> {
        let row = self.read_inbound(|db| {
            if !db.table_exists(None, "session_routing")? {
                return Ok(None);
            }
            Ok(db
                .prepare("SELECT channel_type, platform_id, thread_id FROM session_routing WHERE id = 1")?
                .query_row([], raw_routing)
                .optional()?)
        })?;
        match row {
            Some(row) => parse_session_routing_record(&row),
            None => Ok(SessionRoutingRecord { channel_type: None, platform_id: None, thread_id: None }),
        }
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetState
    pub fn state(&self, key: &str) -> Result<Option<StateRecord>> {
        let row = self
            .outbound()?
            .prepare_cached("SELECT value, updated_at FROM session_state WHERE key = ?")?
            .query_row([key], |row| {
                Ok(jsrt::json!({ "key": key, "value": text(row, "value"), "updatedAt": timestamp(row, "updated_at") }))
            })
            .optional()?;
        row.map(|row| parse_state_record(&row)).transpose()
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteSetState
    pub fn set_state(&self, key: &str, value: &str) -> Result<()> {
        self.outbound()?
            .prepare_cached("INSERT OR REPLACE INTO session_state (key, value, updated_at) VALUES (?, ?, ?)")?
            .execute([key, value, &date::now_iso()])?;
        Ok(())
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteDeleteState
    pub fn delete_state(&self, key: &str) -> Result<()> {
        self.outbound()?.prepare_cached("DELETE FROM session_state WHERE key = ?")?.execute([key])?;
        Ok(())
    }

    /// ts: container/agent-runner/src/destinations.ts#getAllDestinations
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteGetAllDestinations
    ///
    /// The host replaces these whenever they change, so they are read on every lookup.
    pub fn destinations(&self) -> Result<Vec<DestinationRecord>> {
        let rows = self.read_inbound(|db| {
            let mut query = db.prepare("SELECT * FROM destinations ORDER BY name")?;
            Ok(query.query_map([], raw_destination)?.collect::<Result<Vec<_>, _>>()?)
        })?;
        rows.iter().map(parse_destination_record).collect()
    }

    fn find_destination(
        &self,
        condition: &str,
        params: impl rusqlite::Params + Clone,
    ) -> Result<Option<DestinationRecord>> {
        let sql = format!("SELECT * FROM destinations WHERE {condition}");
        let row =
            self.read_inbound(|db| Ok(db.prepare(&sql)?.query_row(params.clone(), raw_destination).optional()?))?;
        row.map(|row| parse_destination_record(&row)).transpose()
    }

    /// ts: container/agent-runner/src/destinations.ts#findByName
    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteFindByName
    pub fn destination_by_name(&self, name: &str) -> Result<Option<DestinationRecord>> {
        self.find_destination("name = ?", [name])
    }

    /// ts: container/agent-runner/src/mailbox/sqlite/operations.ts#sqliteFindByRouting
    pub fn destination_by_routing(&self, channel_type: &str, platform_id: &str) -> Result<Option<DestinationRecord>> {
        if channel_type == "agent" {
            return self.find_destination("type = 'agent' AND agent_group_id = ?", [platform_id]);
        }
        self.find_destination("type = 'channel' AND channel_type = ? AND platform_id = ?", [channel_type, platform_id])
    }

    /// ts: container/agent-runner/src/db/container-state.ts#setContainerToolInFlight
    /// ts: container/agent-runner/src/mailbox/sqlite/connection.ts#sqliteSetContainerToolInFlight
    ///
    /// Record that a tool is starting. `declared_timeout_ms` is the tool's own timeout
    /// hint when it gives one (Bash does), so the host can wait that long for it.
    pub fn set_tool_in_flight(&self, tool: &str, declared_timeout_ms: Option<i64>) -> Result<()> {
        self.set_container_state(Some(tool), declared_timeout_ms.filter(|ms| *ms >= 0))
    }

    /// ts: container/agent-runner/src/db/container-state.ts#clearContainerToolInFlight
    /// ts: container/agent-runner/src/mailbox/sqlite/connection.ts#sqliteClearContainerToolInFlight
    pub fn clear_tool_in_flight(&self) -> Result<()> {
        self.set_container_state(None, None)
    }

    fn set_container_state(&self, tool: Option<&str>, timeout_ms: Option<i64>) -> Result<()> {
        let now = date::now_iso();
        self.outbound()?
            .prepare_cached(
                "INSERT INTO container_state (id, current_tool, tool_declared_timeout_ms, tool_started_at, updated_at)
                 VALUES (1, ?, ?, ?, ?)
                 ON CONFLICT(id) DO UPDATE SET
                   current_tool = excluded.current_tool,
                   tool_declared_timeout_ms = excluded.tool_declared_timeout_ms,
                   tool_started_at = excluded.tool_started_at,
                   updated_at = excluded.updated_at",
            )?
            .execute(params![tool, timeout_ms, tool.map(|_| &now), now])?;
        Ok(())
    }

    /// ts: container/agent-runner/src/db/container-state.ts#clearStaleProcessingAcks
    /// ts: container/agent-runner/src/mailbox/sqlite/connection.ts#sqliteClearStaleProcessingAcks
    ///
    /// Claims a crashed container left behind. Clearing them lets this one process those messages.
    pub fn clear_stale_claims(&self) -> Result<()> {
        self.outbound()?.execute("DELETE FROM processing_ack WHERE status = 'processing'", [])?;
        Ok(())
    }

    /// Repeated read failures of this kind need a fresh runner process.
    pub fn should_restart_after(error: &anyhow::Error) -> bool {
        let message = format!("{error:#}");
        ["database disk image is malformed", "SQLITE_CORRUPT", "file is not a database"]
            .iter()
            .any(|sign| message.contains(sign))
    }
}

fn open_outbound(path: &Path) -> Result<Connection> {
    let db = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    // First: reading the schema fails at once while another process holds the lock.
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "journal_mode", "DELETE")?;
    db.pragma_update(None, "foreign_keys", true)?;
    // Tables and a column that older session files lack.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS session_state (
           key        TEXT PRIMARY KEY,
           value      TEXT NOT NULL,
           updated_at TEXT NOT NULL
         );",
    )?;
    if !db.column_exists(None, "session_state", "updated_at")? {
        db.execute_batch(&format!("ALTER TABLE session_state ADD COLUMN updated_at TEXT NOT NULL DEFAULT '{EPOCH}'"))?;
    }
    db.execute_batch(&format!(
        "UPDATE session_state SET updated_at = '{EPOCH}' WHERE updated_at = '';
         CREATE TABLE IF NOT EXISTS container_state (
           id                       INTEGER PRIMARY KEY CHECK (id = 1),
           current_tool             TEXT,
           tool_declared_timeout_ms INTEGER,
           tool_started_at          TEXT,
           updated_at               TEXT NOT NULL
         );"
    ))?;
    Ok(db)
}

/// ts: container/agent-runner/src/mailbox/index.ts#readMailboxContext
///
/// Check the host's session file. SQLite mailboxes need nothing from it, so a host that
/// predates the file, or one that made it unreadable, is no reason to stop; a file that
/// says something else than it should is.
pub fn check_session_context(path: &Path) -> Result<()> {
    let text = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("[mailbox] Session context is unreadable — assuming pre-seam host");
            return Ok(());
        }
        Err(_) => {
            eprintln!("[mailbox] No session context file — assuming pre-seam host");
            return Ok(());
        }
    };
    let value = json::parse(&String::from_utf8_lossy(&text))?;
    let named = |key: &str| value.get(key).and_then(Value::as_str).is_some_and(|text| !text.is_empty());
    if !named("agentGroupId") || !named("sessionId") || value.get("mailbox").is_none() {
        anyhow::bail!("Invalid NanoClaw session context");
    }
    Ok(())
}

/// A message to write, with nothing but its id, kind and content.
pub fn draft(id: String, kind: &str, content: &Value) -> model::OutboundWrite {
    model::OutboundWrite {
        id,
        in_reply_to: None,
        deliver_after: None,
        recurrence: None,
        kind: kind.into(),
        platform_id: None,
        channel_type: None,
        thread_id: None,
        content: json::stringify(content),
    }
}
