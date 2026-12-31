use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::db::sessions::Session;
use crate::host::Host;
use anyhow::{Context, Result, bail};
use jsrt::{Value, date, json, string};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::timezone::format_local_stamp;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
 name: "session",
 plural: "sessions",
 table: "sessions",
 description: "Session — the runtime unit. Maps one (agent_group, messaging_group, thread) combination to a container with its own inbound.db and outbound.db. Created automatically by the router when a message arrives.",
 id_column: "id",
scope_field: Some("agent_group_id"),
columns: &[Column::text("id", "UUID.").generated(),
Column::text("agent_group_id", "Agent group this session runs."),
Column::text("messaging_group_id", "Messaging group this session serves. Null for agent-shared sessions."),
Column::text("thread_id", "Thread ID. Only set for per-thread session mode."),
Column::text("agent_provider", "Provider override. Null means inherit from agent group."),
Column::text("status", r#""active" receives messages. "closed" is archived."#).one_of(&["active", "closed"]),
Column::text("container_status", r#""running" — container alive and polling. "stopped" — container exited; the sweep will restart it automatically when due messages arrive. "idle" — reserved, currently unused."#).one_of(&["running", "idle", "stopped"]),
Column::text("last_active", "Last message or heartbeat. Used for stale detection."),
Column::text("created_at", "Auto-set.").generated()],
list: Some(Access::Open),
get: Some(Access::Open),
operations: &[Operation {
verb: "history",
access: Access::Open,
description: r#"Read a session transcript: inbound + outbound messages merged chronologically.

Output: pipe-separated lines "timestamp|direction(in/out)|kind|sender|text" (text capped at 200 chars), the newest --limit rows in chronological order; `--json` returns the raw rows with ISO timestamps and uncapped text. Use after `ncl sessions list` to catch up fully on another conversation of your agent group (you only ever see your own group's sessions)."#,
args: Some(&[Column::text("id", "Session id (from `ncl sessions list`).").required(),
Column::number("limit", "Max rows returned, newest first (default 50).").or_number(50)]),
examples: &["# Catch up on another session of your group:\nncl sessions history sess-1751234-abc123 --limit 100"],
run: Run::Now(history),
human: Some(history_lines),
..Operation::BASE
}],
..Resource::BASE
};

/// ts: src/modules/cross-session-context/history.ts#sessionHistory
///
/// The latest messages in and out of a session, oldest first.
fn history(host: &Rc<Host>, args: &Args, caller: &CallerContext) -> Result<Value> {
    let id = args.text("id").context("session id is required")?;
    let limit = args.get("limit").and_then(Value::as_f64).filter(|limit| *limit >= 1.0).unwrap_or(50.0) as i64;
    let is_foreign = |session: &Session| match caller {
        CallerContext::Agent { agent_group_id, .. } => session.agent_group_id != *agent_group_id,
        CallerContext::Host => false,
    };
    let Some(session) = host.db.session(&id)?.filter(|session| !is_foreign(session)) else {
        bail!("session not found: {id}");
    };
    let agent = host.db.agent_group(&session.agent_group_id)?.map_or_else(|| "agent".into(), |group| group.name);
    let mut rows = Vec::new();
    if let Some(mailbox) = host.existing_mailbox(&session.agent_group_id, &session.id)? {
        for message in mailbox.inbound_history(limit)? {
            let (text, sender) = parse(&message.content);
            rows.push(json!({"timestamp": message.timestamp, "direction": "in", "kind": message.kind,
                "sender": sender.unwrap_or_default(), "text": text}));
        }
        for message in mailbox.outbound_history(limit)? {
            let (text, _) = parse(&message.content);
            rows.push(json!({"timestamp": message.timestamp, "direction": "out", "kind": message.kind,
                "sender": agent, "text": text}));
        }
    }
    rows.sort_by(|a, b| a["timestamp"].as_str().cmp(&b["timestamp"].as_str()));
    let older = rows.len().saturating_sub(limit as usize);
    Ok(Value::Array(rows.split_off(older)))
}

/// The text and the sender of a message.
fn parse(content: &str) -> (String, Option<String>) {
    let Ok(parsed) = serde_json::from_str::<Value>(content) else { return (content.into(), None) };
    if parsed.is_null() {
        return (content.into(), None);
    }
    let text = match (parsed["text"].as_str(), parsed["action"].as_str()) {
        (Some(text), _) if !text.is_empty() => text.into(),
        (_, Some(action)) => format!("[{action}]"),
        _ => String::new(),
    };
    (text, parsed["sender"].as_str().map(String::from))
}

/// ts: src/modules/cross-session-context/history.ts#formatHistoryLines
fn history_lines(host: &Host, rows: &Value) -> String {
    let cell = |value: &Value| {
        let words: Vec<&str> = string::split_space(value.as_str().unwrap_or_default());
        string::head(&words.join(" ").replace('|', "/"), 200).to_string()
    };
    let zone = host.config.timezone();
    let lines = rows.as_array().into_iter().flatten().map(|row| {
        let text = |key: &str| row[key].as_str().unwrap_or_default();
        let stamp = format_local_stamp(date::parse(text("timestamp")), &zone);
        format!("{stamp}|{}|{}|{}|{}", text("direction"), text("kind"), cell(&row["sender"]), cell(&row["text"]))
    });
    lines.collect::<Vec<_>>().join("\n")
}
