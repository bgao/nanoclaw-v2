//! SQLite task helpers used by the SQLite mailbox driver.
//!
//! Tasks are `messages_in` rows with `kind='task'`; there is no table of their own.
//!
//! cancel/pause/resume match any live row in the series, not just the exact id.
//! Recurring tasks get a new row per occurrence, all sharing series_id. Matching
//! by id alone would only hit the completed row the agent remembers, missing the
//! live next occurrence.
use super::model::{TaskRecord, TaskWrite, create_task_inbound_record, parse_task_record};
use super::rows::{column_text, required, sqlite_timestamp};
use super::{LiveTaskStatus, RecurringMessage, TaskStats, TaskUpdate};
use anyhow::{Result, bail};
use jsrt::{Value, date, json};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, Row, named_params, params, params_from_iter};

/// ts: src/mailbox/sqlite/tasks.ts#insertTaskRow
///
/// Insert one pending task occurrence. `series_id` is the series join key: equal
/// to `id` for a brand-new series, or the existing series for a recurrence clone
/// or an on-demand run. Tasks never set platform/channel/thread (they fire into
/// an isolated system session), so those columns are always NULL.
pub fn insert_task_row(db: &Connection, task: &TaskWrite, sequence: i64) -> Result<()> {
    let r = create_task_inbound_record(task, sequence, &date::now_iso())?;
    db.prepare_cached(
        "INSERT INTO messages_in
           (id, seq, kind, timestamp, status, process_after, recurrence, series_id, tries, trigger,
            platform_id, channel_type, thread_id, content, source_session_id, on_wake)
         VALUES
           (:id, :sequence, :kind, :timestamp, :status, :processAfter, :recurrence, :seriesId, :tries, :trigger,
            NULL, NULL, NULL, :content, NULL, :onWake)",
    )?
    .execute(named_params! {
        ":id": r.id, ":sequence": r.sequence, ":kind": r.kind.as_str(), ":timestamp": r.timestamp,
        ":status": r.status.as_str(), ":processAfter": r.process_after, ":recurrence": r.recurrence,
        ":seriesId": r.series_id, ":tries": r.tries, ":trigger": r.trigger, ":content": r.content,
        ":onWake": r.on_wake,
    })?;
    Ok(())
}

/// ts: src/mailbox/sqlite/tasks.ts#cancelTask
///
/// Cancel marks the live row 'cancelled' (not 'completed') so a never-fired
/// occurrence is distinguishable from a real run and never inflates run history;
/// recurrence is cleared so the series isn't re-armed.
pub fn cancel_task(db: &Connection, task_id: &str) -> Result<usize> {
    Ok(db.execute(
        "UPDATE messages_in SET status = 'cancelled', recurrence = NULL WHERE (id = ?1 OR series_id = ?1) AND kind = 'task' AND status IN ('pending', 'paused')",
        [task_id],
    )?)
}

/// ts: src/mailbox/sqlite/tasks.ts#cancelAllTasks
pub fn cancel_all_tasks(db: &Connection) -> Result<usize> {
    Ok(db.execute(
        "UPDATE messages_in SET status = 'cancelled', recurrence = NULL WHERE kind = 'task' AND status IN ('pending', 'paused')",
        [],
    )?)
}

/// ts: src/mailbox/sqlite/tasks.ts#pauseTask
pub fn pause_task(db: &Connection, task_id: &str) -> Result<usize> {
    Ok(db.execute(
        "UPDATE messages_in SET status = 'paused' WHERE (id = ?1 OR series_id = ?1) AND kind = 'task' AND status = 'pending'",
        [task_id],
    )?)
}

/// ts: src/mailbox/sqlite/tasks.ts#resumeTask
pub fn resume_task(db: &Connection, task_id: &str) -> Result<usize> {
    Ok(db.execute(
        "UPDATE messages_in SET status = 'pending' WHERE (id = ?1 OR series_id = ?1) AND kind = 'task' AND status = 'paused'",
        [task_id],
    )?)
}

/// ts: src/mailbox/sqlite/tasks.ts#deleteTask
pub fn delete_task(db: &Connection, task_id: &str) -> Result<usize> {
    Ok(db.execute("DELETE FROM messages_in WHERE (id = ?1 OR series_id = ?1) AND kind = 'task'", [task_id])?)
}

/// ts: src/mailbox/sqlite/tasks.ts#updateTask
///
/// Merges content JSON in place so callers can update prompt/script without
/// clobbering other fields. Matches by id OR series_id so the live next
/// occurrence of a recurring task is updated, not just the completed row the
/// agent last saw. Due occurrences are already execution candidates and remain
/// immutable; only future pending or paused occurrences are updated. Returns
/// the number of rows touched.
pub fn update_task(db: &Connection, task_id: &str, update: &TaskUpdate) -> Result<usize> {
    let rows: Vec<(String, String)> = db
        .prepare_cached(
            "SELECT id, content FROM messages_in
             WHERE (id = ?1 OR series_id = ?1)
               AND kind = 'task'
               AND (status = 'paused' OR (status = 'pending' AND datetime(process_after) > datetime('now')))",
        )?
        .query_map([task_id], |row| Ok((required(row, "id")?, required(row, "content")?)))?
        .collect::<Result<_, _>>()?;

    let tx = db.unchecked_transaction()?;
    for (id, content) in &rows {
        let mut sets = vec!["content = ?"];
        let mut values = vec![Sql::Text(merge_content(content, update)?)];
        if let Some(at) = &update.process_after {
            sets.push("process_after = ?");
            values.push(Sql::Text(at.clone()));
        }
        if let Some(recurrence) = &update.recurrence {
            sets.push("recurrence = ?");
            values.push(recurrence.clone().map_or(Sql::Null, Sql::Text));
        }
        values.push(Sql::Text(id.clone()));
        tx.execute(&format!("UPDATE messages_in SET {} WHERE id = ?", sets.join(", ")), params_from_iter(values))?;
    }
    tx.commit()?;
    Ok(rows.len())
}

fn merge_content(content: &str, update: &TaskUpdate) -> Result<String> {
    let mut changes: Vec<(&str, Value)> = Vec::new();
    changes.extend(update.prompt.as_ref().map(|prompt| ("prompt", json!(prompt))));
    changes.extend(update.script.as_ref().map(|script| ("script", json!(script))));
    changes.extend(update.schedule_timezone.as_ref().map(|zone| ("scheduleTimezone", json!(zone))));
    if changes.is_empty() {
        return Ok(content.to_string());
    }
    let mut parsed = jsrt::json::parse(content)?;
    let Some(fields) = parsed.as_object_mut() else { bail!("task content is not a JSON object") };
    for (key, value) in changes {
        fields.insert(key.into(), value);
    }
    Ok(jsrt::json::stringify(&parsed))
}

/// ts: src/mailbox/sqlite/tasks.ts#getCompletedRecurring
///
/// Only tasks carry a recurrence, so this only ever returns task rows.
///
/// Failed occurrences (script-skip:error runs) re-arm too: a broken monitor
/// must keep its series alive so backoff can throttle it and the cap can pause
/// it; dropping the row would silently kill the series on first script error.
pub fn completed_recurring(db: &Connection) -> Result<Vec<RecurringMessage>> {
    let mut query = db.prepare_cached(
        "SELECT * FROM messages_in WHERE status IN ('completed', 'failed') AND recurrence IS NOT NULL",
    )?;
    let rows = query.query_map([], |row| {
        Ok(RecurringMessage {
            id: required(row, "id")?,
            content: required(row, "content")?,
            recurrence: required(row, "recurrence")?,
            series_id: column_text(row, "series_id")?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// ts: src/mailbox/sqlite/tasks.ts#trailingFailedRuns
///
/// Trailing consecutive FAILED occurrences of a series, newest backwards until
/// the first completed run. This IS the script-failure streak: derived from
/// the occurrence history, no stored counter to update or reset. Deliberately
/// counts ANY failed occurrence (script-skip:error acks AND stuck-message
/// failures from the host sweep's MAX_TRIES path): a series failing for either
/// reason should throttle, not spin.
pub fn trailing_failed_runs(db: &Connection, series_key: &str) -> Result<usize> {
    let mut query = db.prepare_cached(
        "SELECT status FROM messages_in
          WHERE (series_id = ?1 OR id = ?1) AND kind = 'task' AND status IN ('completed', 'failed')
          ORDER BY seq DESC",
    )?;
    let mut rows = query.query([series_key])?;
    let mut streak = 0;
    while let Some(row) = rows.next()? {
        if required(row, "status")? != "failed" {
            break;
        }
        streak += 1;
    }
    Ok(streak)
}

/// ts: src/mailbox/sqlite/tasks.ts#clearRecurrence
pub fn clear_recurrence(db: &Connection, message_id: &str) -> Result<()> {
    db.execute("UPDATE messages_in SET recurrence = NULL WHERE id = ?", [message_id])?;
    Ok(())
}

/// ts: src/mailbox/sqlite/tasks.ts#SUPERSEDED_TASK_CONTENT
///
/// Content left on an occurrence once a later occurrence of its series exists.
pub const SUPERSEDED_TASK_CONTENT: &str = r#"{"superseded":true}"#;

/// ts: src/mailbox/sqlite/tasks.ts#compactSupersededOccurrences
///
/// Replace the content of a series' finished occurrences older than
/// `before_seq`. Each re-arm copies the full content (prompt + script) into the
/// next occurrence, so without this a recurring series stores one full copy
/// per run, forever. The rows stay: their status and timestamps feed the run
/// stats and the script-failure streak. Only the payload goes, and nothing
/// reads it once a later occurrence exists.
pub fn compact_superseded_occurrences(db: &Connection, series_id: &str, before_seq: i64) -> Result<usize> {
    Ok(db.execute(
        "UPDATE messages_in SET content = ?1
          WHERE series_id = ?2 AND kind = 'task' AND status IN ('completed', 'failed')
            AND recurrence IS NULL AND seq < ?3 AND content != ?1",
        params![SUPERSEDED_TASK_CONTENT, series_id, before_seq],
    )?)
}

const TASK_COLUMNS: &str = "id, series_id, status, process_after, recurrence, content, timestamp, tries, seq";

/// The row as read; it is checked outside the query so its errors keep their text.
fn task_row(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": column_text(row, "id")?,
        "seriesId": column_text(row, "series_id")?,
        "status": column_text(row, "status")?,
        "processAfter": column_text(row, "process_after")?.map(sqlite_timestamp),
        "recurrence": column_text(row, "recurrence")?,
        "content": column_text(row, "content")?,
        "timestamp": column_text(row, "timestamp")?.map(sqlite_timestamp),
        "tries": row.get::<_, Option<i64>>("tries")?,
        "sequence": row.get::<_, Option<i64>>("seq")?,
    }))
}

pub(super) fn list_live_tasks(db: &Connection, status: Option<LiveTaskStatus>) -> Result<Vec<TaskRecord>> {
    let mut query = db.prepare_cached(&format!(
        "SELECT {TASK_COLUMNS}
           FROM (
             SELECT {TASK_COLUMNS},
                    ROW_NUMBER() OVER (
                      PARTITION BY series_id
                      ORDER BY CASE
                                 WHEN status = 'paused' OR datetime(process_after) > datetime('now') THEN 0
                                 ELSE 1
                               END,
                               seq ASC
                    ) AS rank
               FROM messages_in
              WHERE kind = 'task' AND status IN ('pending', 'paused') AND (?1 IS NULL OR status = ?1)
           )
          WHERE rank = 1
          ORDER BY datetime(process_after) ASC, seq ASC"
    ))?;
    let rows: Vec<Value> =
        query.query_map([status.map(LiveTaskStatus::as_str)], task_row)?.collect::<Result<_, _>>()?;
    rows.iter().map(parse_task_record).collect()
}

pub(super) fn get_task(db: &Connection, id: &str) -> Result<Option<TaskRecord>> {
    let row = db
        .query_row(
            &format!(
                "SELECT {TASK_COLUMNS}
                   FROM messages_in
                  WHERE kind = 'task' AND (id = ?1 OR series_id = ?1)
                  ORDER BY CASE
                             WHEN status = 'paused' OR (status = 'pending' AND datetime(process_after) > datetime('now')) THEN 0
                             WHEN status = 'pending' THEN 1
                             ELSE 2
                           END,
                           CASE WHEN status IN ('pending', 'paused') THEN seq END ASC,
                           seq DESC
                  LIMIT 1"
            ),
            [id],
            task_row,
        )
        .optional()?;
    row.as_ref().map(parse_task_record).transpose()
}

pub(super) fn find_task_by_series_slug(db: &Connection, slug: &str) -> Result<Option<TaskRecord>> {
    let row = db
        .query_row(
            &format!(
                "SELECT {TASK_COLUMNS}
                   FROM messages_in
                  WHERE kind = 'task' AND series_id GLOB ?
                  ORDER BY CASE WHEN status IN ('pending', 'paused') THEN 0 ELSE 1 END, seq DESC
                  LIMIT 1"
            ),
            [format!("{slug}-[0-9a-f][0-9a-f][0-9a-f][0-9a-f]")],
            task_row,
        )
        .optional()?;
    row.as_ref().map(parse_task_record).transpose()
}

pub(super) fn task_stats(db: &Connection, series_id: &str) -> Result<TaskStats> {
    Ok(db.query_row(
        "SELECT
           COUNT(*) FILTER (WHERE status = 'completed') AS runs,
           MAX(process_after) FILTER (WHERE status = 'completed') AS last_run,
           COUNT(*) FILTER (WHERE status = 'failed') AS failed_runs
         FROM messages_in
        WHERE kind = 'task' AND (id = ?1 OR series_id = ?1)",
        [series_id],
        |row| {
            Ok(TaskStats {
                runs: row.get("runs")?,
                last_run: column_text(row, "last_run")?.map(sqlite_timestamp),
                failed_runs: row.get("failed_runs")?,
            })
        },
    )?)
}
