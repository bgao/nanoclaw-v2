use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::db::sessions::{Session, is_task_thread, task_thread_id};
use crate::host::Host;
use crate::scheduling::{self, Origin};
use anyhow::{Context, Result, bail, ensure};
use jsrt::{Value, date, json, string};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::cli::format_tasks_table;
use nanoclaw_core::mailbox::{LiveTaskStatus, MailboxSession, TaskRecord, TaskUpdate, TaskWrite};
use nanoclaw_core::task_content::parse_task_content;
use nanoclaw_core::timezone;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
 name: "task",
 plural: "tasks",
 table: "messages_in",
 description: "Scheduled task — prompt plus run time. Tasks run from the agent group system session and the agent chooses delivery destination at fire time.",
 id_column: "series_id",
scope_field: Some("agent_group_id"),
columns: &[Column::text("series_id", "Stable task handle.").generated(),
Column::text("agent_group_id", "Agent group that owns the task."),
Column::text("session_id", "System session that runs the task."),
Column::text("status", "Live state.").one_of(&["pending", "paused"]),
Column::text("process_after", "Next run time (ISO 8601 or naive local). Required for one-shots; with --recurrence the first run is derived from the cron grid.").updatable(),
Column::text("recurrence", "Optional cron expression.").updatable(),
Column::text("prompt", "Task prompt.").required().updatable(),
Column::text("script", "Optional pre-task bash script.").updatable()],
operations: &[Operation {
verb: "list",
access: Access::Open,
description: "List live tasks with per-series run history (schedule, runs, failures, next fire).",
args: Some(&[Column::text("status", "Filter by live state.").one_of(&["pending", "paused"]),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id."),
Column::flag("all", "List across all groups (host default when no --group; accepted for explicitness).")]),
run: Run::Now(list),
human: Some(|_, rows| format_tasks_table(rows.as_array().map_or(&[][..], Vec::as_slice), date::now())),
..Operation::BASE
},
Operation {
verb: "get",
access: Access::Open,
description: "Get a task by series id.",
args: Some(&[Column::text("id", "Task series id.").required(),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(get),
..Operation::BASE
},
Operation {
verb: "create",
access: Access::Open,
description: r#"Create a scheduled task (recurring or one-shot) in the agent group system session.

Requires --prompt plus EITHER --recurrence (recurring; first run derived from the cron grid) OR --process-after (one-shot, ISO 8601 or naive local). Always pass --name for a readable id.

--script contract (pre-task gate, runs BEFORE the agent wakes):
  bash, 30s timeout, 1MB output cap. Its LAST stdout line must be JSON:
    {"wakeAgent": <bool>, "data": {...}}
  wakeAgent=false marks the run handled without waking the agent (zero tokens);
  wakeAgent=true wakes the agent with data attached to the prompt.
  DO: print the JSON as the very last line, exit 0, keep data small (a summary, not a dump).
  DON'T: print anything after the JSON, prompt for input, or rely on state from previous runs.
  Always test with bash -c '<script>' before scheduling.
  Persist state between fires under the group workspace (e.g. a last-seen id file).
  Use good judgement on whether to share with the user the script (only if they are technical), a description of the script condition, or whether there's no need.

Frequency limit: recurrences more frequent than 4 fires/day are refused unless the task
carries a --script gate (the script decides whether each fire needs you — a gated fire that
finds nothing costs zero tokens) or you pass --dangerously-override-recurrence-limit after
the user explicitly confirmed they want an ungated frequent task.

Failure backoff: a script that ERRORS repeatedly backs the series off (2,4,8,…60 min between fires; each errored fire counts as a failed run); after 8 consecutive failures the series is auto-paused with a note in its run log — fix the script, then `ncl tasks resume <id>`. A deliberate wakeAgent=false is a normal run and never backs off. `ncl tasks get <id>` shows failed_runs and the run log."#,
args: Some(&[Column::text("name", "Short descriptive name → readable task id (<slug>-<hex>). Without it, ids are t-<hex>."),
Column::text("prompt", "Task prompt the agent wakes to.").required(),
Column::text("recurrence", "Cron expression in the task timezone. First run derives from the cron grid when --process-after is omitted."),
Column::text("timezone", "IANA timezone for local times and cron, e.g. Europe/Lisbon."),
Column::flag("dangerously_override_recurrence_limit", "Schedule more than 4 fires/day anyway. Only after the user explicitly confirmed they understand the quota/token cost and you agree it is right."),
Column::text("process_after", "First/next run time (ISO 8601 or naive local). Required for one-shots."),
Column::text("script", "Pre-task gate script (bash) — see the --script contract above."),
Column::flag("top_level", "Reply at the top level of the chat, not in the thread the task was asked from."),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container).")]),
examples: &[r#"# Recurring — --recurrence alone is enough; the first run comes off the cron grid:
ncl tasks create --name "sales briefing" --prompt "Send the weekday sales briefing" --recurrence "0 9 * * 1-5""#, r#"# One-shot — --process-after required (UTC, offset, or local in the task timezone):
ncl tasks create --name "ping" --prompt "Remind me to call" --process-after "2030-06-01T18:00""#, r#"# Monitor — script gates the run; the agent wakes only when something matters:
ncl tasks create --name "alert watch" --recurrence "*/15 * * * *" \
  --prompt "Investigate the alerts in the script data and notify me if serious" \
  --script 'c=$(curl -sf https://example.com/api/alerts | jq length) || exit 0
echo "{\"wakeAgent\": $([ "$c" -gt 0 ] && echo true || echo false), \"data\": {\"alerts\": $c}}"'"#],
run: Run::Now(create),
..Operation::BASE
},
Operation {
verb: "append-log",
access: Access::Open,
description: "Append a one-line note to a task run log (tasks/<id>.md).\n\nOptional: every task run auto-logs its final text, so use this only for additive mid-run notes. The host stamps the local timestamp; you supply --msg. This is a LOG ENTRY, not a message — it sends nothing to anyone. Inside a task run --id is auto-derived from your session.",
args: Some(&[Column::text("msg", "Your work-log entry: what you did and why it mattered (like a human work log). The host prepends the local timestamp; this is logged, never sent to the user.").required(),
Column::text("id", "Task series id. Auto-derived when called from inside a task run; required otherwise."),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container).")]),
examples: &[r#"# Inside a task run (--id auto-derived) — optional progress note:
ncl tasks append-log --msg "one feed returned 403; continuing with the remaining feeds""#],
run: Run::Now(append_log),
..Operation::BASE
},
Operation {
verb: "update",
access: Access::Open,
description: "Update a live task by series id.",
args: Some(&[Column::text("id", "Task series id.").required(),
Column::text("prompt", "Replace the task prompt."),
Column::text("process_after", "New next-run time (ISO 8601 or naive local)."),
Column::text("recurrence", r#"New cron expression; "null"/"none" clears it (one-shot)."#),
Column::text("timezone", "IANA timezone for local times and cron, e.g. Europe/Lisbon."),
Column::flag("dangerously_override_recurrence_limit", "Schedule more than 4 fires/day anyway. Only after the user explicitly confirmed they understand the quota/token cost and you agree it is right."),
Column::text("script", r#"New pre-task script; "null"/"none" removes it."#),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(update),
..Operation::BASE
},
Operation {
verb: "cancel",
access: Access::Open,
description: "Cancel a live task by series id, or use --all as a kill switch.",
args: Some(&[Column::text("id", "Task series id (omit with --all)."),
Column::flag("all", "Cancel every live task in scope — kill switch."),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(cancel),
..Operation::BASE
},
Operation {
verb: "run",
access: Access::Open,
description: "Fire a task now without changing its schedule (queues an extra run due immediately). Safe for testing — unlike update --process-after now, it neither consumes a one-shot nor advances a recurring series.",
args: Some(&[Column::text("id", "Task series id.").required(),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(run),
..Operation::BASE
},
Operation {
verb: "pause",
access: Access::Open,
description: "Pause a pending task by series id.",
args: Some(&[Column::text("id", "Task series id.").required(),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(pause),
..Operation::BASE
},
Operation {
verb: "resume",
access: Access::Open,
description: "Resume a paused task by series id.",
args: Some(&[Column::text("id", "Task series id.").required(),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(resume),
..Operation::BASE
},
Operation {
verb: "delete",
access: Access::Open,
description: "Hard-delete a task series and its history.",
args: Some(&[Column::text("id", "Task series id.").required(),
Column::text("group", "Agent group id (host callers; auto-filled to your own group inside a container)."),
Column::text("session", "Limit to one task session id.")]),
run: Run::Now(delete),
..Operation::BASE
}],
..Resource::BASE
};

/// ts: src/cli/resources/tasks.ts#normalizeNullableString
///
/// `Some(None)` clears a field.
fn clearable(args: &Args, name: &str) -> Option<Option<String>> {
    let value = args.get(name)?;
    let text = jsrt::json::to_text(value);
    Some(Some(text).filter(|text| !value.is_null() && !matches!(string::trim(text), "" | "null" | "none")))
}

fn group_of(args: &Args, caller: &CallerContext) -> Option<String> {
    match caller {
        CallerContext::Agent { agent_group_id, .. } => Some(agent_group_id.clone()),
        CallerContext::Host => args.text("group").or_else(|| args.text("agent_group_id")),
    }
}

/// ts: src/cli/resources/tasks.ts#selectedSessions
///
/// The sessions where the tasks may be, with their mailboxes.
fn sessions(host: &Host, args: &Args, caller: &CallerContext, closed: bool) -> Result<Vec<(Session, MailboxSession)>> {
    let sessions = if let Some(id) = args.text("session") {
        let is_own = |session: &Session| match caller {
            CallerContext::Agent { agent_group_id, .. } => session.agent_group_id == *agent_group_id,
            CallerContext::Host => true,
        };
        let session = host.db.session(&id)?.filter(is_own);
        vec![session.with_context(|| format!("session not found: {id}"))?]
    } else if let Some(group) = group_of(args, caller) {
        host.db.task_sessions(&group, closed)?
    } else {
        host.db.active_sessions()?
    };
    let mut open = Vec::new();
    for session in sessions {
        if let Some(mailbox) = host.existing_mailbox(&session.agent_group_id, &session.id)? {
            open.push((session, mailbox));
        }
    }
    Ok(open)
}

fn task_id(args: &Args) -> Result<String> {
    args.text("id").context("task series id is required")
}

/// ts: src/cli/resources/tasks.ts#toOutput
fn output(session: &Session, row: &TaskRecord, zone: &str) -> Value {
    let content = parse_task_content(&row.content);
    let zone = content.schedule_timezone.unwrap_or_else(|| zone.into());
    let prompt = if string::len(&content.prompt) > 120 {
        format!("{}...", string::head(&content.prompt, 117))
    } else {
        content.prompt
    };
    json!({
        "agent_group_id": session.agent_group_id,
        "session_id": session.id,
        "series_id": series(row),
        "row_id": row.id,
        "status": row.status,
        "process_after": row.process_after,
        "timezone": zone,
        "next_run_local": next_run_local(row, &zone),
        "recurrence": row.recurrence,
        "prompt": prompt,
        "has_script": u8::from(content.script.is_some_and(|script| !script.is_empty())),
        "origin_session_id": content.origin_session_id,
        "created_at": row.timestamp,
        "tries": row.tries,
    })
}
fn next_run_local(row: &TaskRecord, zone: &str) -> Option<String> {
    let at = row.process_after.as_deref().filter(|at| !at.is_empty())?;
    Some(timezone::format_local_time(at, zone))
}
fn series(row: &TaskRecord) -> &str {
    row.series_id.as_deref().unwrap_or(&row.id)
}

/// ts: src/cli/resources/tasks.ts#taskTimezone
///
/// The timezone of a schedule, and whether the task keeps it when the group's changes.
fn task_timezone(host: &Host, group: &str, args: &Args, stored: Option<String>) -> Result<(String, bool)> {
    if let Some(zone) = args.get("timezone").map(jsrt::json::to_text) {
        ensure!(timezone::is_iana_timezone(&zone), "--timezone must be an IANA timezone id, e.g. Europe/Lisbon");
        return Ok((timezone::resolve_timezone(&zone), true));
    }
    let stored = stored.filter(|zone| !zone.is_empty());
    Ok((stored.map_or_else(|| host.group_timezone(group), Ok)?, false))
}

/// ts: src/cli/resources/tasks.ts#createTask
fn create(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let group = group_of(args, caller).context("--group is required")?;
    let prompt = args.required("prompt")?;
    let (recurrence, script) = (clearable(args, "recurrence").flatten(), clearable(args, "script").flatten());
    let (zone, keeps_zone) = task_timezone(host, &group, args, None)?;
    let after = args.text("process_after");
    let often = args.is_set("dangerously_override_recurrence_limit");
    let task = scheduling::prepare(args.text("name"), prompt, recurrence, after.as_deref(), script, often, &zone)?;
    let origin = match caller {
        CallerContext::Agent { session_id, thread_id, messaging_group_id, .. } => Origin {
            session_id: Some(session_id.clone()),
            thread_id: thread_id.clone().filter(|_| !args.is_set("top_level")),
            messaging_group_id: Some(messaging_group_id.clone()).filter(|id| !id.is_empty()),
        },
        CallerContext::Host => Origin::default(),
    };
    let kept = keeps_zone.then_some(zone.as_str());
    let (session, row) = host.create_task(&group, &task, LiveTaskStatus::Pending, kept, &origin)?;
    Ok(output(&session, &row, &zone))
}

/// ts: src/cli/resources/tasks.ts#appendTaskLog
fn append_log(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let message = args.required("msg")?;
    let mut series = args.text("id");
    if let (None, CallerContext::Agent { session_id, .. }) = (&series, caller) {
        // A task's own session.
        let thread = host.db.session(session_id)?.and_then(|session| session.thread_id);
        let thread = thread.filter(|thread| is_task_thread(Some(thread)));
        series = thread.and_then(|thread| thread.split_once(':').map(|(_, series)| series.to_string()));
    }
    let series = series.context("--id is required (no task session to derive it from)")?;
    let group = group_of(args, caller).context("could not resolve the agent group")?;
    let (stamp, path) = host.append_run_log(&group, &series, &message)?;
    Ok(json!({"series": series, "timestamp": stamp, "path": path.to_string_lossy(), "ok": true}))
}

/// ts: src/cli/resources/tasks.ts#listTasks
fn list(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let status = args.text("status").map(|status| match status.as_str() {
        "pending" => Ok(LiveTaskStatus::Pending),
        "paused" => Ok(LiveTaskStatus::Paused),
        _ => bail!("--status must be pending or paused"),
    });
    let status = status.transpose()?;
    let mut rows = Vec::new();
    for (session, mailbox) in sessions(host, args, caller, false)? {
        let zone = host.group_timezone(&session.agent_group_id)?;
        for task in mailbox.list_live_tasks(status)? {
            let stats = mailbox.task_stats(series(&task))?;
            let mut row = output(&session, &task, &zone);
            row["schedule"] = json!(task.recurrence.as_deref().unwrap_or("once"));
            row["runs"] = json!(stats.runs);
            row["failed_runs"] = json!(stats.failed_runs);
            row["last_run"] = json!(stats.last_run);
            row["next_run"] = json!(task.process_after);
            row["log"] = json!(format!("tasks/{}.md", series(&task)));
            rows.push(row);
        }
    }
    Ok(Value::Array(rows))
}

/// ts: src/cli/resources/tasks.ts#getTask
fn get(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let id = task_id(args)?;
    for (session, mailbox) in sessions(host, args, caller, false)? {
        let Some(task) = mailbox.get_task(&id)? else { continue };
        let stats = mailbox.task_stats(series(&task))?;
        let content = parse_task_content(&task.content);
        let mut row = output(&session, &task, &host.group_timezone(&session.agent_group_id)?);
        row["prompt"] = json!(content.prompt);
        row["script"] = json!(content.script);
        row["completed_runs"] = json!(stats.runs);
        row["failed_runs"] = json!(stats.failed_runs);
        row["recent_log"] = json!(host.run_log_tail(&session.agent_group_id, series(&task), 10));
        return Ok(row);
    }
    bail!("task not found: {id}")
}

/// ts: src/cli/resources/tasks.ts#mutateTask
fn change(
    host: &Host,
    args: &Args,
    caller: &CallerContext,
    change: fn(&MailboxSession, &str) -> Result<usize>,
) -> Result<Value> {
    let id = task_id(args)?;
    let mut touched = 0;
    for (_, mailbox) in sessions(host, args, caller, false)? {
        touched += change(&mailbox, &id)?;
    }
    ensure!(touched > 0, "no live task matched: {id}");
    Ok(json!({"series_id": id, "touched": touched}))
}

fn pause(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    change(host, args, caller, MailboxSession::pause_task)
}
fn resume(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    change(host, args, caller, MailboxSession::resume_task)
}
fn cancel(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    if !args.is_set("all") {
        return change(host, args, caller, |mailbox, id| mailbox.cancel_task(Some(id)));
    }
    let mut touched = 0;
    for (_, mailbox) in sessions(host, args, caller, false)? {
        touched += mailbox.cancel_task(None)?;
    }
    Ok(json!({"cancelled": touched}))
}

/// ts: src/cli/resources/tasks.ts#deleteTaskCommand
///
/// Remove a task with its session and its log.
fn delete(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let id = task_id(args)?;
    let mut touched = 0;
    for (session, mailbox) in sessions(host, args, caller, true)? {
        if mailbox.get_task(&id)?.is_none() {
            continue;
        }
        if host.containers.is_running(&session.id) {
            bail!("task is running; wait for it to finish before deleting: {id}");
        }
        let group = &session.agent_group_id;
        if session.thread_id == Some(task_thread_id(&id)) {
            drop(mailbox);
            host.destroy_session_mailbox(group, &session.id)?;
            match std::fs::remove_dir_all(host.session_dir(group, &session.id)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
            host.db.delete_session(&session.id)?;
            touched += 1;
        } else {
            let deleted = mailbox.delete_task(&id)?;
            if deleted == 0 {
                continue;
            }
            touched += deleted;
        }
        host.delete_run_log(group, &id)?;
    }
    ensure!(touched > 0, "no task matched: {id}");
    Ok(json!({"series_id": id, "touched": touched}))
}

/// ts: src/cli/resources/tasks.ts#updateTaskCommand
fn update(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let id = task_id(args)?;
    let prompt = args.given("prompt");
    if prompt.as_deref().is_some_and(|prompt| string::trim(prompt).is_empty()) {
        bail!("--prompt must not be empty; omit it to keep the current prompt");
    }
    let (recurrence, script) = (clearable(args, "recurrence"), clearable(args, "script"));
    let (sets_after, sets_zone) = (args.get("process_after").is_some(), args.get("timezone").is_some());
    if prompt.is_none() && script.is_none() && !sets_after && recurrence.is_none() && !sets_zone {
        bail!("nothing to update");
    }
    let mut touched = 0;
    let mut saved = None;
    for (session, mailbox) in sessions(host, args, caller, false)? {
        let Some(row) = mailbox.get_task(&id)? else { continue };
        let content = parse_task_content(&row.content);
        let group = &session.agent_group_id;
        let mut update = TaskUpdate { prompt: prompt.clone(), script: script.clone(), ..TaskUpdate::default() };
        let current_zone = content.schedule_timezone.clone().map_or_else(|| host.group_timezone(group), Ok)?;
        let new_recurrence = recurrence.as_ref().is_some_and(|recurrence| *recurrence != row.recurrence);
        let (zone, keeps_zone) = if sets_zone || new_recurrence || sets_after {
            task_timezone(host, group, args, content.schedule_timezone.clone())?
        } else {
            (current_zone.clone(), false)
        };
        update.schedule_timezone = keeps_zone.then(|| zone.clone());
        if let Some(recurrence) = &recurrence {
            if let Some(cron) = recurrence {
                scheduling::check_recurrence(cron)?;
                let has_script = script.clone().unwrap_or(content.script).is_some();
                if !has_script && !args.is_set("dangerously_override_recurrence_limit") {
                    scheduling::check_frequency(cron, &zone)?;
                }
            }
            update.recurrence = Some(recurrence.clone());
        }
        let new_zone = keeps_zone && !timezone::is_same_timezone(&zone, &current_zone);
        if sets_after {
            let after = args.given("process_after");
            update.process_after = Some(scheduling::parse_process_after(after.as_deref(), &zone)?);
        } else if let Some(cron) = recurrence.clone().unwrap_or_else(|| row.recurrence.clone())
            && (new_recurrence || new_zone)
        {
            update.process_after = Some(scheduling::next_run(&cron, &zone)?);
        }
        let count = mailbox.update_task(&id, &update)?;
        if count == 0 {
            continue;
        }
        touched += count;
        let task = mailbox.get_task(&id)?.with_context(|| format!("no live task matched: {id}"))?;
        let zone = parse_task_content(&task.content).schedule_timezone.unwrap_or(current_zone);
        let fields = [
            ("prompt", update.prompt.is_some()),
            ("script", update.script.is_some()),
            ("scheduleTimezone", update.schedule_timezone.is_some()),
            ("recurrence", update.recurrence.is_some()),
            ("processAfter", update.process_after.is_some()),
        ];
        let fields: Vec<&str> = fields.iter().filter(|(_, is_set)| *is_set).map(|(name, _)| *name).collect();
        saved = Some((fields, next_run_local(&task, &zone), zone));
    }
    let (fields, next_run, zone) = saved.with_context(|| format!("no live task matched: {id}"))?;
    Ok(json!({"series_id": id, "touched": touched, "fields": fields, "timezone": zone, "next_run_local": next_run}))
}

/// ts: src/cli/resources/tasks.ts#runTaskCommand
///
/// Run a task once, now, next to its schedule.
fn run(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let id = task_id(args)?;
    for (_, mailbox) in sessions(host, args, caller, false)? {
        let Some(row) = mailbox.get_task(&id)? else { continue };
        let series = series(&row).to_string();
        let content = mailbox.get_task(&series)?.map_or(row.content.clone(), |current| current.content);
        let row_id = scheduling::new_task_id(Some(&format!("{series}-run")));
        mailbox.insert_task(&TaskWrite {
            id: row_id.clone(),
            series_id: series.clone(),
            process_after: Some(date::now_iso()),
            recurrence: None,
            content,
            status: None,
        })?;
        return Ok(json!({"series_id": series, "row_id": row_id, "status": "pending"}));
    }
    bail!("task not found: {id}")
}
