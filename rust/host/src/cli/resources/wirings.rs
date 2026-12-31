use crate::cli::Args;
use crate::cli::resource::{Access, Column, Operation, Resource, Run, as_number, stored_flag};
use crate::db::messaging_groups::MessagingGroup;
use crate::host::Host;
use anyhow::{Context, Result, bail, ensure};
use jsrt::{Map, Value, date, json};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::{id, log};
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
 name: "wiring",
 plural: "wirings",
 table: "messaging_group_agents",
 description: "Wiring — connects a messaging group to an agent group. Determines which agent handles messages from which chat. The same messaging group can be wired to multiple agents; the same agent can be wired to multiple messaging groups.",
 id_column: "id",
scope_field: Some("agent_group_id"),
columns: &[Column::text("id", "UUID.").generated(),
Column::text("messaging_group_id", "The chat/channel to route from. References messaging_groups.id.").required(),
Column::text("agent_group_id", "The agent that handles messages. References agent_groups.id.").required(),
Column::text("engage_mode", r#"When the agent engages. "mention" — only when @mentioned or in DMs. "mention-sticky" — once mentioned in a thread, the agent subscribes and responds to all subsequent messages in that thread without needing further mentions. "pattern" — matches every message against engage_pattern regex. Default: declared by the channel adapter for the target chat (DM vs group); "mention" when the channel has no declaration."#).updatable().one_of(&["pattern", "mention", "mention-sticky"]).or("mention"),
Column::text("engage_pattern", r#"Regex for engage_mode=pattern. Required when mode is pattern. Use "." to match every message (always-on). Ignored for mention modes."#).updatable(),
Column::text("sender_scope", r#""all" — any sender (subject to unknown_sender_policy). "known" — only users with a role or membership in this agent group."#).updatable().one_of(&["all", "known"]).or("all"),
Column::text("ignored_message_policy", r#"What happens to messages that don't trigger engagement. "drop" — agent never sees them. "accumulate" — stored as background context so the agent has prior context when eventually triggered."#).updatable().one_of(&["drop", "accumulate"]).or("drop"),
Column::text("session_mode", r#""shared" — one session per (agent, messaging group). "per-thread" — separate session per thread/topic; requires the wiring to honor thread ids (rejected when its thread policy resolves off — pair with --threads true where the channel context does not honor them). "agent-shared" — one session across all messaging groups wired to this agent. Note: threaded adapters in group chats force per-thread regardless of this setting."#).updatable().one_of(&["shared", "per-thread", "agent-shared"]).or("shared"),
Column::flag("threads", "Per-wiring thread override: honor platform thread ids for this wiring (per-thread sessions in groups; replies, typing, and cards land in-thread). NULL = inherit channel default. Can disable threads on a threaded platform, never enable them on a non-threaded one.").updatable(),
Column::number("priority", "Fanout order when multiple agents are wired to the same messaging group — higher priority first.").updatable().or_number(0),
Column::text("created_at", "Auto-set.").generated()],
list: Some(Access::Open),
get: Some(Access::Open),
update: Some(Access::Approval),
delete: Some(Access::Approval),
check_update: Some(check_update),
operations: &[Operation {
verb: "create",
access: Access::Approval,
description: "Wire a messaging group to an agent group. Identify the messaging group by --messaging-group-id OR --channel-type + --platform-id (+ --instance); identify the agent by --agent-group-id OR --agent-group <folder>. Idempotent on (messaging group, agent group). Engagement flags: --engage-mode, --engage-pattern, --session-mode, --sender-scope, --ignored-message-policy, --threads, --priority. Omitted engage flags default from the channel adapter declaration.",
run: Run::Now(create),
..Operation::BASE
}],
..Resource::BASE
};

/// Keep an update within what the chat's channel can do.
fn check_update(host: &Host, updates: &mut Map<String, Value>, current: &Map<String, Value>) -> Result<()> {
    let chat = chat(host, current["messaging_group_id"].as_str().unwrap_or_default())?;
    if let Some(threads) = updates.get_mut("threads") {
        *threads = stored_flag("threads", threads)?;
    }
    let mut merged = current.clone();
    merged.extend(updates.clone());
    // What the update does not touch is not the reason to refuse it.
    let is_new = |name: &str| updates.contains_key(name);
    let has_pattern = merged.get("engage_pattern").is_some_and(|pattern| !pattern.is_null());
    if !is_new("engage_mode") && !is_new("engage_pattern") && merged["engage_mode"] == "pattern" && !has_pattern {
        merged.insert("engage_pattern".into(), json!("."));
    }
    if !is_new("session_mode") && !is_new("threads") {
        merged.shift_remove("session_mode");
    }
    let before = merged["engage_mode"].clone();
    host.channels.check_engagement(&mut merged, &chat)?;
    if merged["engage_mode"] != before {
        updates.insert("engage_mode".into(), merged["engage_mode"].clone());
    }
    Ok(())
}

fn chat(host: &Host, id: &str) -> Result<MessagingGroup> {
    host.db.messaging_group(id)?.with_context(|| format!("messaging group not found: {id}"))
}

fn create(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let chat_id = match args.text("messaging_group_id") {
        Some(id) => id,
        None => {
            let (Some(kind), Some(platform_id)) = (args.text("channel_type"), args.text("platform_id")) else {
                bail!("provide --messaging-group-id, or --channel-type and --platform-id to resolve it");
            };
            let instance = args.given("instance").unwrap_or_else(|| kind.clone());
            let chat = host.db.messaging_group_at(&kind, &platform_id, Some(&instance))?;
            chat.with_context(|| format!("no messaging group for {kind} {platform_id} — create it first"))?.id
        }
    };
    let agent_id = match args.text("agent_group_id") {
        Some(id) => id,
        None => {
            let name = args.text("agent_group").context("provide --agent-group-id or --agent-group <folder>")?;
            let agent =
                host.db.agent_group(&name)?.map_or_else(|| host.db.agent_group_by_folder(&name), |a| Ok(Some(a)));
            agent?.with_context(|| format!("no agent group \"{name}\" (by id or folder)"))?.id
        }
    };
    let existing = host.db.json(
        "SELECT * FROM messaging_group_agents WHERE messaging_group_id = ? AND agent_group_id = ?",
        [&chat_id, &agent_id],
    )?;
    if let Some(existing) = existing.into_iter().next() {
        return Ok(Value::Object(existing));
    }
    let now = date::now_iso();
    let mut values = Map::from_iter([
        ("id".to_string(), json!(id::random_uuid())),
        ("messaging_group_id".into(), json!(chat_id)),
        ("agent_group_id".into(), json!(agent_id)),
        ("created_at".into(), json!(now)),
    ]);
    for (name, choices) in CHOICES {
        let Some(value) = args.get(name) else { continue };
        let is_known = choices.contains(&jsrt::json::to_text(value).as_str());
        ensure!(is_known, "{name} must be one of: {}", choices.join(", "));
        values.insert((*name).into(), value.clone());
    }
    for name in ["engage_pattern", "threads", "priority"] {
        let Some(value) = args.get(name) else { continue };
        let value = match name {
            "threads" => stored_flag(name, value)?,
            "priority" => as_number(value),
            _ => value.clone(),
        };
        values.insert(name.into(), value);
    }
    let chat = chat(host, &chat_id)?;
    if !values.contains_key("engage_mode") {
        let (key, kind) = (chat.instance.as_str(), Some(chat.channel_type.as_str()));
        if host.channels.has_declared_defaults(key, kind) {
            let agent = host.db.agent_group(&agent_id)?;
            let agent = agent.with_context(|| format!("agent group not found: {agent_id}"))?;
            let defaults = host.channels.wiring_defaults(key, kind, chat.is_group, &agent.name)?;
            values.insert("engage_mode".into(), json!(defaults.engage_mode));
            if let Some(pattern) = defaults.engage_pattern
                && !values.contains_key("engage_pattern")
            {
                values.insert("engage_pattern".into(), json!(pattern));
            }
        } else {
            let what = "has no declared defaults (adapter not installed or stale) — using legacy static defaults";
            log::warn(&format!("wiring create: channel '{key}' {what}"), json!({}));
        }
    }
    host.channels.check_engagement(&mut values, &chat)?;
    let defaults = [
        ("engage_mode", json!("mention")),
        ("sender_scope", json!("all")),
        ("ignored_message_policy", json!("drop")),
        ("session_mode", json!("shared")),
        ("priority", json!(0)),
    ];
    for (name, value) in defaults {
        values.entry(name).or_insert(value);
    }
    host.db.transaction(|| {
        host.insert_row("messaging_group_agents", &values)?;
        host.db.ensure_destination_for(&agent_id, &chat_id, &now)
    })?;
    host.tell_sessions_destinations(&agent_id)?;
    Ok(Value::Object(values))
}

const CHOICES: &[(&str, &[&str])] = &[
    ("engage_mode", &["pattern", "mention", "mention-sticky"]),
    ("sender_scope", &["all", "known"]),
    ("ignored_message_policy", &["drop", "accumulate"]),
    ("session_mode", &["shared", "per-thread", "agent-shared"]),
];
