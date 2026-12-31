//! What an agent says and hears in one conversation of a chat, its other conversations there hear
//! too, as context that does not wake them.
use crate::channels::InboundEvent;
use crate::db::agent_groups::AgentGroup;
use crate::db::messaging_groups::MessagingGroup;
use crate::db::sessions::{Session, is_task_thread};
use crate::host::Host;
use anyhow::Result;
use jsrt::{Value, date, json, string};
use nanoclaw_core::log;
use nanoclaw_core::mailbox::{InboundKind, InboundWrite, MailboxSession, OutboundDelivery};
use nanoclaw_core::session_echo::{
    ECHO_CHANNEL_TIMELINE_SURFACE, ECHO_CHANNEL_TYPE, ECHO_MAX_AGE_MS, ECHO_SIBLING_SURFACE, ECHO_TASK_SURFACE,
    ECHO_TEXT_MAX_CHARS, ECHO_TIMELINE_SURFACE, HOT_SESSION_LIMIT,
};

/// ts: src/modules/cross-session-context/fan.ts#truncateEchoText
pub fn truncated(text: &str) -> String {
    if string::len(text) <= ECHO_TEXT_MAX_CHARS {
        return text.into();
    }
    format!("{}…", string::head(text, ECHO_TEXT_MAX_CHARS))
}

/// ts: src/modules/cross-session-context/fan.ts#buildEchoLabel
pub fn chat_label(chat: &MessagingGroup, sender: Option<&str>) -> String {
    let name = chat.name.as_deref();
    if chat.is_group {
        return format!("#{} room", name.unwrap_or(&chat.platform_id));
    }
    match name.or(sender).filter(|who| !who.is_empty()) {
        Some(who) => format!("DM with {who}"),
        None => format!("DM ({})", chat.platform_id),
    }
}

/// ts: src/modules/cross-session-context/fan.ts#buildSiblingEchoLabel
pub fn sibling_label(chat: &MessagingGroup, sender: Option<&str>) -> String {
    match chat.name.as_deref().or(sender).filter(|who| !who.is_empty() && !chat.is_group) {
        Some(who) => format!("another conversation with {who}"),
        None => format!("another conversation in {}", chat_label(chat, sender)),
    }
}

/// ts: src/modules/cross-session-context/fan.ts#buildDeliveredEchoLabel
pub fn delivered_label(chat: &MessagingGroup, from_task: bool) -> String {
    let place = if chat.is_group { "this room" } else { "this DM" };
    let author = if from_task { "your scheduled task" } else { "you from another conversation" };
    format!("{place}, posted by {author}")
}

/// ts: src/modules/cross-session-context/fan.ts#selectHotSessions
///
/// The chat's conversations that were active lately, newest first, and its main one.
pub fn hot_sessions(candidates: Vec<Session>, chat_id: &str, now: i64) -> Vec<Session> {
    let active_at = |session: &Session| session.last_active.as_deref().and_then(date::parse);
    let mut hot: Vec<Session> = Vec::new();
    for session in candidates {
        let is_recent = active_at(&session).is_some_and(|at| at >= now - ECHO_MAX_AGE_MS);
        let is_here = session.status == "active" && session.messaging_group_id.as_deref() == Some(chat_id);
        if is_here && is_recent && !hot.iter().any(|known| known.id == session.id) {
            hot.push(session);
        }
    }
    hot.sort_by_key(|session| std::cmp::Reverse(active_at(session)));
    let rest = hot.split_off(hot.len().min(HOT_SESSION_LIMIT));
    if !hot.iter().any(|session| session.thread_id.is_none()) {
        hot.extend(rest.into_iter().find(|session| session.thread_id.is_none()));
    }
    hot
}

/// A message to repeat elsewhere.
struct Echo<'a> {
    source: &'a Session,
    chat: &'a MessagingGroup,
    message_id: &'a str,
    platform_message_id: Option<&'a str>,
    timestamp: &'a str,
    surface: &'a str,
    label: String,
    text: &'a str,
    sender: &'a str,
    sender_id: Option<&'a str>,
    /// The agent said it.
    is_own: bool,
}

/// Context for a session: it does not wake the agent, and nothing answers it.
fn context_message(id: String, timestamp: &str, content: &Value) -> InboundWrite {
    InboundWrite {
        id,
        kind: InboundKind::Chat,
        timestamp: timestamp.into(),
        platform_id: None,
        channel_type: Some(ECHO_CHANNEL_TYPE.into()),
        thread_id: None,
        content: content.to_string(),
        process_after: None,
        recurrence: None,
        trigger: Some(false),
        source_session_id: Some(None),
        on_wake: Some(false),
    }
}

/// A message in the past of a chat.
struct Line {
    timestamp: String,
    sender: String,
    sender_id: String,
    text: String,
    is_own: bool,
    platform_message_id: Option<String>,
}

/// ts: src/modules/cross-session-context/backfill.ts#BACKFILL_LIMIT
pub const BACKFILL_LIMIT: usize = 12;
const LAST_LINE_MAX_CHARS: usize = 4000;

impl Host {
    /// ts: src/modules/cross-session-context/fan.ts#loadHotCandidates
    fn hot_candidates(&self, agent_group_id: &str, chat_id: &str, now: i64) -> Result<Vec<Session>> {
        let since = date::to_iso(now - ECHO_MAX_AGE_MS).unwrap_or_default();
        let limit = i64::try_from(HOT_SESSION_LIMIT + 1)?;
        let mut found = self.db.recent_sessions_in_chat(agent_group_id, chat_id, &since, limit)?;
        found.extend(self.db.session_for_chat(agent_group_id, chat_id, None)?);
        Ok(found)
    }

    /// The other conversations to repeat a message to.
    fn echo_targets(&self, source: &Session, chat_id: &str, now: i64) -> Result<Vec<Session>> {
        let mut candidates = self.hot_candidates(&source.agent_group_id, chat_id, now)?;
        candidates.retain(|session| session.id != source.id);
        Ok(hot_sessions(candidates, chat_id, now))
    }

    fn write_echo(&self, echo: &Echo) -> Result<()> {
        let mut content = json!({"text": truncated(echo.text), "sender": echo.sender, "senderId": echo.sender_id});
        if echo.is_own {
            content["self"] = json!(true);
        }
        if let Some(id) = echo.platform_message_id {
            content["platformMessageId"] = json!(id);
        }
        content["echo"] = json!({"surface": echo.surface, "label": echo.label});
        for target in self.echo_targets(echo.source, &echo.chat.id, date::now())? {
            let message = InboundWrite {
                platform_id: Some(echo.chat.platform_id.clone()),
                source_session_id: Some(Some(echo.source.id.clone())),
                ..context_message(echo_id(echo.message_id, &target.id), echo.timestamp, &content)
            };
            let write = || match self.existing_mailbox(&target.agent_group_id, &target.id)? {
                Some(mailbox) => mailbox.insert_message(&message),
                None => Ok(()),
            };
            if let Err(error) = write() {
                let fields =
                    json!({"targetSessionId": target.id, "origMessageId": echo.message_id, "err": log::err(&error)});
                log::warn("Echo fan write failed", fields);
            }
        }
        Ok(())
    }

    /// ts: src/modules/cross-session-context/fan.ts#fanInboundMessage
    pub(crate) fn echo_inbound(
        &self,
        session: &Session,
        chat: &MessagingGroup,
        message_id: &str,
        reply_channel: &str,
        event: &InboundEvent,
    ) {
        let content = event.content();
        let text = content["text"].as_str().unwrap_or_default();
        let is_chat = reply_channel != "agent" && reply_channel != ECHO_CHANNEL_TYPE;
        if !is_chat || text.is_empty() || is_task_thread(session.thread_id.as_deref()) {
            return;
        }
        let sender = content["sender"].as_str();
        let echoed = self.write_echo(&Echo {
            source: session,
            chat,
            message_id,
            platform_message_id: content["id"].as_str().filter(|id| !id.is_empty()),
            timestamp: &event.message.timestamp,
            surface: ECHO_SIBLING_SURFACE,
            label: sibling_label(chat, sender),
            text,
            sender: sender.unwrap_or("unknown"),
            sender_id: content["senderId"].as_str(),
            is_own: false,
        });
        if let Err(error) = echoed {
            let fields = json!({"sessionId": session.id, "err": log::err(&error)});
            log::warn("Inbound echo fan failed", fields);
        }
    }

    /// ts: src/modules/cross-session-context/fan.ts#fanOutboundMessage
    pub(crate) fn echo_outbound(
        &self,
        message: &OutboundDelivery,
        platform_message_id: Option<&str>,
        session: &Session,
        agent: &AgentGroup,
    ) {
        if let Err(error) = self.try_echo_outbound(message, platform_message_id, session, agent) {
            let fields = json!({"sessionId": session.id, "messageId": message.id, "err": log::err(&error)});
            log::warn("Outbound echo fan failed", fields);
        }
    }
    fn try_echo_outbound(
        &self,
        message: &OutboundDelivery,
        platform_message_id: Option<&str>,
        session: &Session,
        agent: &AgentGroup,
    ) -> Result<()> {
        let address = message.channel_type.as_deref().zip(message.platform_id.as_deref());
        let Some((channel_type, platform_id)) = address else { return Ok(()) };
        let is_internal = matches!(message.kind.as_str(), "system" | "task_log");
        if is_internal || channel_type == "agent" || channel_type == ECHO_CHANNEL_TYPE {
            return Ok(());
        }
        let own = session.messaging_group_id.as_deref().map(|id| self.db.messaging_group(id)).transpose()?.flatten();
        let own = own.filter(|chat| chat.channel_type == channel_type && chat.platform_id == platform_id);
        let is_own_chat = own.is_some();
        let chat = match own {
            Some(chat) => Some(chat),
            None => match self.db.messaging_group_for_destination(&agent.id, channel_type, platform_id)? {
                Some(chat) => Some(chat),
                None => self.db.messaging_group_at(channel_type, platform_id, None)?,
            },
        };
        let Some(chat) = chat else { return Ok(()) };
        let is_own_chat = is_own_chat || session.messaging_group_id.as_ref() == Some(&chat.id);
        let content = text_of(&message.content);
        let text = content["text"].as_str().unwrap_or_default();
        if text.is_empty() {
            return Ok(());
        }
        let from_task = is_task_thread(session.thread_id.as_deref());
        self.write_echo(&Echo {
            source: session,
            chat: &chat,
            message_id: &message.id,
            platform_message_id: platform_message_id.filter(|id| !id.is_empty()),
            timestamp: &date::now_iso(),
            surface: if from_task { ECHO_TASK_SURFACE } else { ECHO_SIBLING_SURFACE },
            label: if is_own_chat && !from_task {
                sibling_label(&chat, chat.name.as_deref())
            } else {
                delivered_label(&chat, from_task)
            },
            text,
            sender: &agent.name,
            sender_id: Some(&agent.id),
            is_own: true,
        })
    }

    /// ts: src/modules/cross-session-context/backfill.ts#backfillSession
    ///
    /// Before a conversation starts, or wakes after a long sleep, tell it what was said in the chat
    /// meanwhile.
    pub(crate) fn backfill_session(&self, agent: &AgentGroup, session: &Session, chat: &MessagingGroup, created: bool) {
        if let Err(error) = self.try_backfill(agent, session, chat, created) {
            let fields = json!({"sessionId": session.id, "err": log::err(&error)});
            log::warn("Session backfill failed (continuing without context)", fields);
        }
    }
    fn try_backfill(&self, agent: &AgentGroup, session: &Session, chat: &MessagingGroup, created: bool) -> Result<()> {
        if is_task_thread(session.thread_id.as_deref()) {
            return Ok(());
        }
        let now = date::now();
        if !created {
            let candidates = self.hot_candidates(&agent.id, &chat.id, now)?;
            // It heard everything as it happened.
            if hot_sessions(candidates, &chat.id, now).iter().any(|hot| hot.id == session.id) {
                return Ok(());
            }
        }
        let sources = self.echo_targets(session, &chat.id, now)?;
        if sources.is_empty() {
            return Ok(());
        }
        let mut since = now - ECHO_MAX_AGE_MS;
        if !created {
            let Some(mailbox) = self.existing_mailbox(&agent.id, &session.id)? else { return Ok(()) };
            let newest = mailbox.inbound_history(1)?.pop().and_then(|message| date::parse(&message.timestamp));
            since = since.max(newest.unwrap_or(since));
        }
        let mut lines = Vec::new();
        for source in &sources {
            let read = || match self.existing_mailbox(&agent.id, &source.id)? {
                Some(mailbox) => timeline(&mailbox, agent),
                None => Ok(vec![]),
            };
            match read() {
                Ok(found) => lines.extend(found),
                Err(error) => {
                    let fields = json!({"sessionId": session.id, "siblingId": source.id, "err": log::err(&error)});
                    log::warn("Backfill sibling read failed", fields);
                }
            }
        }
        lines.retain(|line| date::parse(&line.timestamp).is_some_and(|at| at > since));
        lines.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
        let lines = lines.split_off(lines.len().saturating_sub(BACKFILL_LIMIT));
        if lines.is_empty() {
            return Ok(());
        }
        let place = if chat.is_group { "this channel" } else { "this DM" };
        let when = if created { "just before this conversation" } else { "while this conversation was idle" };
        let surface = if chat.is_group { ECHO_CHANNEL_TIMELINE_SURFACE } else { ECHO_TIMELINE_SURFACE };
        let batch = date::to_iso(now).unwrap_or_default();
        let mailbox = self.mailbox(&agent.id, &session.id)?;
        for (at, line) in lines.iter().enumerate() {
            let is_last = at + 1 == lines.len();
            let text =
                if is_last { string::head(&line.text, LAST_LINE_MAX_CHARS).to_string() } else { truncated(&line.text) };
            let mut content = json!({"text": text, "sender": line.sender, "senderId": line.sender_id});
            if line.is_own {
                content["self"] = json!(true);
            }
            if let Some(id) = &line.platform_message_id {
                content["platformMessageId"] = json!(id);
            }
            content["echo"] = json!({"surface": surface, "label": format!("{place}, {when}")});
            let id = format!("{}:backfill:{batch}:{at}", session.id);
            mailbox.insert_message(&context_message(id, &line.timestamp, &content))?;
        }
        log::debug(
            "Backfilled session with conversation timeline",
            json!({"sessionId": session.id, "rows": lines.len(), "sources": sources.len(), "created": created}),
        );
        Ok(())
    }
}

/// ts: src/modules/cross-session-context/fan.ts#echoRowId
pub(crate) fn echo_id(message_id: &str, target_session_id: &str) -> String {
    format!("{message_id}:echo:{target_session_id}")
}

fn text_of(content: &str) -> Value {
    serde_json::from_str(content).unwrap_or_else(|_| json!({"text": content}))
}

/// The message that started a conversation, and what the agent answered at the chat's top level.
fn timeline(mailbox: &MailboxSession, agent: &AgentGroup) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    if let Some(root) = mailbox.conversation_root()? {
        let content: Value = serde_json::from_str(&root.content).unwrap_or_default();
        let field = |key: &str| content[key].as_str();
        let text = field("text").unwrap_or_default();
        let is_system = field("senderId") == Some("system")
            || field("sender") == Some("system")
            || text.starts_with("System instruction:");
        if !text.is_empty() && !is_system {
            lines.push(Line {
                timestamp: root.timestamp,
                sender: field("sender").unwrap_or("user").into(),
                sender_id: field("senderId").unwrap_or_default().into(),
                text: text.into(),
                is_own: false,
                platform_message_id: field("id").map(String::from),
            });
        }
    }
    for message in mailbox.top_level_outbound(i64::try_from(BACKFILL_LIMIT)?)? {
        let content: Value = serde_json::from_str(&message.content).unwrap_or_default();
        let Some(text) = content["text"].as_str().filter(|text| !text.is_empty()) else { continue };
        lines.push(Line {
            timestamp: message.timestamp,
            sender: agent.name.clone(),
            sender_id: agent.id.clone(),
            text: text.into(),
            is_own: true,
            platform_message_id: message.platform_message_id,
        });
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, thread: Option<&str>, active: i64) -> Session {
        Session {
            id: id.into(),
            agent_group_id: "ag".into(),
            messaging_group_id: Some("mg".into()),
            thread_id: thread.map(String::from),
            agent_provider: None,
            status: "active".into(),
            container_status: "stopped".into(),
            last_active: date::to_iso(active),
            created_at: String::new(),
        }
    }

    // verifies: src/modules/cross-session-context/fan.ts#selectHotSessions
    #[test]
    fn the_main_conversation_is_always_among_the_hot_ones() {
        let now = 1_700_000_000_000;
        let mut all: Vec<_> = (0..10).map(|n| session(&format!("t{n}"), Some("x"), now - n)).collect();
        all.push(session("main", None, now - 100));
        all.push(session("main", None, now - 100));
        all.push(session("old", Some("y"), now - ECHO_MAX_AGE_MS - 1));
        let ids: Vec<_> = hot_sessions(all, "mg", now).into_iter().map(|session| session.id).collect();
        assert_eq!(ids, ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "main"]);
    }
}
