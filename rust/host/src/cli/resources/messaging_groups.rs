use crate::channels::{InboundEvent, InboundMessage};
use crate::cli::resource::{Access, Column, Operation, Resource, Run};
use crate::cli::{Answer, Args};
use crate::db::sessions::Session;
use crate::host::Host;
use anyhow::{Context, Result, bail};
use jsrt::{Map, Value, date, json};
use nanoclaw_core::cli::CallerContext;
use nanoclaw_core::{id, log};
use rusqlite::params;
use std::rc::Rc;

pub static RESOURCE: Resource = Resource {
 name: "messaging-group",
 plural: "messaging-groups",
 table: "messaging_groups",
 description: "Messaging group — one chat or channel on one platform (a Telegram DM, a Discord channel, a Slack thread root, an email address). Identity is the (channel_type, platform_id, instance) triple, which must be unique.",
 id_column: "id",
columns: &[Column::text("id", "UUID.").generated(),
Column::text("channel_type", "Channel adapter type — matches the adapter registered by /add-<channel> (e.g. telegram, discord, slack, whatsapp).").required(),
Column::text("platform_id", "Platform-specific chat ID. Format varies: Telegram chat ID, Discord channel snowflake, Slack channel ID, phone number, email address.").required(),
Column::text("instance", "Adapter instance that owns this chat, when running N adapters of one channel type. Defaults to channel_type (the default instance) when omitted.").updatable().or_same_as("channel_type"),
Column::text("name", "Display name. Often auto-populated by the channel adapter.").updatable(),
Column::number("is_group", "Multi-user group chat (1) or direct message (0). Affects session scoping.").updatable().or_number(0),
Column::text("unknown_sender_policy", r#"What happens when an unrecognized sender posts. "strict" drops silently. "request_approval" sends an approval card to an admin. "decline_notify" declines the sender politely and sends the owner a one-line FYI. "public" allows anyone. Default: declared by the channel adapter for this context (DM vs group); "strict" when the channel has no declaration."#).updatable().one_of(&["strict", "request_approval", "decline_notify", "public"]).or("strict"),
Column::text("denied_at", "Set when the owner explicitly denies registering this channel. While set, the router drops all messages silently without re-escalating. Cleared by any explicit wiring mutation.").updatable(),
Column::text("created_at", "Auto-set.").generated()],
list: Some(Access::Open),
get: Some(Access::Open),
create: Some(Access::Approval),
update: Some(Access::Approval),
natural_key: &["channel_type", "platform_id", "instance"],
fill: Some(fill),
operations: &[Operation {
verb: "delete",
access: Access::Approval,
description: "Delete a messaging group and the rows that point at it (its sessions with their questions, approvals and host bookkeeping; channel destinations; DM cache entries; pending sender and channel approvals; wirings). FK-ordered cascade in a single transaction. Use --id <messaging-group-id>. The session an agent-shared agent reuses is kept when it started in this chat: it moves to another of the agent's agent-shared chats (or to none), so the conversation carries on there. A session in a conversation with another agent (sent or received) is kept too, with no chat, so it carries on; the next agent-shared chat that resumes a session with no chat becomes its chat. The host sweep stops the deleted sessions' containers within about a minute. Their folders under data/v2-sessions/ stay on disk on purpose: they hold the conversation history, and a container can still have them mounted until the sweep stops it.",
run: Run::Now(delete),
..Operation::BASE
},
Operation {
verb: "send",
access: Access::Approval,
description: "Inject a message into a messaging group as if a sender posted it, waking the wired agent — used to send a welcome on first wire. Use --channel-type, --platform-id, --text, optionally --instance, --sender-id, --sender.",
run: Run::Later(send),
..Operation::BASE
}],
..Resource::BASE
};

/// ts: src/cli/resources/messaging-groups.ts
fn fill(host: &Host, values: &mut Map<String, Value>) {
    if values.contains_key("unknown_sender_policy") {
        return;
    }
    let text = |name: &str| values.get(name).map(jsrt::json::to_text);
    let kind = text("channel_type").unwrap_or_default();
    let key = text("instance").unwrap_or_else(|| kind.clone());
    if !host.channels.has_declared_defaults(&key, Some(&kind)) {
        let what = "has no declared defaults (adapter not installed or stale) — using legacy static defaults";
        log::warn(&format!("messaging-group create: channel '{key}' {what}"), json!({}));
        return;
    }
    let is_group = text("is_group").is_some_and(|flag| flag == "1");
    let policy = host.channels.unknown_sender_policy(&key, Some(&kind), is_group);
    values.insert("unknown_sender_policy".into(), json!(policy));
}

/// A session that outlives its chat, and the chat it goes to.
struct Kept {
    id: String,
    agent_group_id: String,
    chat: Option<String>,
}

fn delete(host: &Rc<Host>, args: &Args, _: &CallerContext) -> Result<Value> {
    let id = args.required("id")?;
    let db = &host.db;
    let chat = db.messaging_group(&id)?.with_context(|| format!("messaging-group not found: {id}"))?;
    let sessions = db.all::<Session>("SELECT * FROM sessions WHERE messaging_group_id = ?", [&id])?;
    // Other agents may still answer in these.
    let mut with_peers = Vec::new();
    for session in &sessions {
        let own = &session.agent_group_id;
        if let Some(mailbox) = host.existing_mailbox(own, &session.id)?
            && (mailbox.has_messages_to_other_agents(own)? || mailbox.has_messages_from_other_agents(own)?)
        {
            with_peers.push(session);
        }
    }
    let mut kept: Vec<Kept> = Vec::new();
    let mut destination_owners = Vec::new();
    let removed = db.transaction(|| {
        let mut questions = 0;
        let mut keep = |session: &Session, next: Option<String>| -> Result<()> {
            let sql = "UPDATE sessions SET messaging_group_id = ?, thread_id = NULL
                        WHERE id = ? AND messaging_group_id = ?";
            if db.run(sql, params![next, session.id, id])? > 0 {
                questions += db.run(
                    "DELETE FROM pending_questions WHERE session_id = ? AND channel_type = ? AND platform_id = ?",
                    [&session.id, &chat.channel_type, &chat.platform_id],
                )?;
                let (id, agent_group_id) = (session.id.clone(), session.agent_group_id.clone());
                kept.push(Kept { id, agent_group_id, chat: next });
            }
            Ok(())
        };
        // A session that serves all chats of its agent goes to another of them.
        let shared = db.json(
            "SELECT DISTINCT agent_group_id FROM messaging_group_agents WHERE session_mode = 'agent-shared'
                AND agent_group_id IN (SELECT agent_group_id FROM sessions WHERE messaging_group_id = ?)",
            [&id],
        )?;
        for agent in shared.iter().filter_map(|row| row["agent_group_id"].as_str()) {
            let session = db.session_of_agent(agent)?;
            let Some(session) = session.filter(|session| session.messaging_group_id.as_ref() == Some(&id)) else {
                continue;
            };
            let next = db.value::<String>(
                "SELECT mga.messaging_group_id FROM messaging_group_agents mga
                   JOIN messaging_groups m ON m.id = mga.messaging_group_id
                  WHERE mga.agent_group_id = ? AND mga.session_mode = 'agent-shared' AND mga.messaging_group_id != ?
               ORDER BY m.detached_at IS NOT NULL, mga.created_at, mga.messaging_group_id LIMIT 1",
                [agent, &id],
            )?;
            keep(&session, next)?;
        }
        for session in with_peers {
            keep(session, None)?;
        }
        let of_sessions = |table: &str| {
            let sessions = "SELECT id FROM sessions WHERE messaging_group_id = ?";
            db.run(&format!("DELETE FROM {table} WHERE session_id IN ({sessions})"), [&id])
        };
        let of_chat = |table: &str| db.run(&format!("DELETE FROM {table} WHERE messaging_group_id = ?"), [&id]);
        let destinations = "FROM agent_destinations WHERE target_type = 'channel' AND target_id = ?";
        let owners = db.json(&format!("SELECT DISTINCT agent_group_id {destinations}"), [&id])?;
        destination_owners.extend(owners.iter().filter_map(|row| row["agent_group_id"].as_str().map(String::from)));
        let destinations = db.run(&format!("DELETE {destinations}"), [&id])?;
        let removed = json!({
            "pending_questions": questions + of_sessions("pending_questions")?,
            "pending_approvals": of_sessions("pending_approvals")?,
            "session_claims": of_sessions("session_claims")?,
            "delivery_attempts": of_sessions("delivery_attempts")?,
            "wake_signals": of_sessions("wake_signals")?,
            "sessions": of_chat("sessions")?,
            "agent_destinations": destinations,
            "user_dms": of_chat("user_dms")?,
            "pending_sender_approvals": of_chat("pending_sender_approvals")?,
            "pending_channel_approvals": of_chat("pending_channel_approvals")?,
            "messaging_group_agents": of_chat("messaging_group_agents")?,
            "unregistered_senders": db.run(
                "DELETE FROM unregistered_senders WHERE messaging_group_id = ?
                    OR (channel_type = ? AND platform_id = ?
                        AND (messaging_group_id IS NULL OR messaging_group_id NOT IN (SELECT id FROM messaging_groups)))",
                [&id, &chat.channel_type, &chat.platform_id],
            )?,
        });
        db.delete_messaging_group(&id)?;
        Ok(removed)
    })?;
    for agent in destination_owners {
        host.tell_sessions_destinations(&agent)?;
    }
    for session in &kept {
        if let Err(error) = host.write_session_routing(&session.agent_group_id, &session.id) {
            let fields = json!({"sessionId": session.id, "err": log::err(&error)});
            log::warn("Failed to rewrite session routing after rebind", fields);
        }
    }
    let kept: Vec<Value> =
        kept.iter().map(|session| json!({"id": session.id, "messaging_group_id": session.chat})).collect();
    Ok(json!({"deleted": id, "removed": removed, "kept_sessions": kept}))
}

fn send<'a>(host: &'a Rc<Host>, args: &'a Args, _: &'a CallerContext) -> Answer<'a> {
    Box::pin(async move {
        let (kind, platform_id, text) = (args.text("channel_type"), args.text("platform_id"), args.text("text"));
        let (Some(kind), Some(platform_id), Some(text)) = (kind, platform_id, text) else {
            bail!("--channel-type, --platform-id and --text are required");
        };
        let instance = args.given("instance").unwrap_or_else(|| kind.clone());
        if host.db.messaging_group_at(&kind, &platform_id, Some(&instance))?.is_none() {
            bail!("no messaging group for {kind} {platform_id} — create + wire it first");
        }
        let content = json!({"text": text, "sender": args.given("sender").unwrap_or_else(|| "cli".into()),
            "senderId": args.given("sender_id").unwrap_or_else(|| "cli:local".into())});
        host.route_inbound(InboundEvent {
            channel_type: kind.clone(),
            instance: Some(instance),
            platform_id: platform_id.clone(),
            thread_id: Some(platform_id.clone()),
            message: InboundMessage {
                id: format!("send-{}", id::random_uuid()),
                kind: "chat".into(),
                content: content.to_string(),
                timestamp: date::now_iso(),
                is_mention: None,
                is_group: None,
            },
            reply_to: None,
        })
        .await?;
        Ok(json!({"sent": {"channel_type": kind, "platform_id": platform_id}}))
    })
}
