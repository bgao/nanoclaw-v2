//! Sessions: which conversation a message belongs to, its folder, its mailbox and its files.
use crate::anchored_dir::{AnchoredDir, errno};
use crate::channels::OutboundFile;
use crate::db::is_unique_violation;
use crate::db::sessions::{Session, task_thread_id};
use crate::host::Host;
use anyhow::{Context, Result, anyhow};
use base64::Engine;
use jsrt::{Value, date, json};
use nanoclaw_core::attachments::{derive_attachment_name, inbox_folder_name, is_safe_attachment_name};
use nanoclaw_core::mailbox::{
    DestinationRecord, DestinationTarget, DirectOutboundWrite, InboundKind, InboundWrite, MailboxSession,
    MailboxSessionKey, SessionRoutingRecord,
};
use nanoclaw_core::{id, log};
use rustix::io::Errno;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::rc::Rc;

/// A message for a session. The rest of its columns are `InboundWrite`'s.
#[derive(Clone, Debug)]
pub struct NewMessage {
    pub id: String,
    pub kind: InboundKind,
    pub timestamp: String,
    pub platform_id: Option<String>,
    pub channel_type: Option<String>,
    pub thread_id: Option<String>,
    pub content: String,
    /// Whether it wakes the agent, or only waits for the next message that does.
    pub trigger: bool,
    pub source_session_id: Option<String>,
    /// Only for a container that has just started.
    pub on_wake: bool,
}

impl NewMessage {
    pub fn new(id: String, kind: InboundKind, content: String) -> Self {
        Self {
            id,
            kind,
            timestamp: date::now_iso(),
            platform_id: None,
            channel_type: None,
            thread_id: None,
            content,
            trigger: true,
            source_session_id: None,
            on_wake: false,
        }
    }

    /// A chat message from the host itself, that the agent sees as coming from "system".
    pub fn from_system(prefix: &str, text: &str) -> Self {
        let content = json!({"text": text, "sender": "system", "senderId": "system"});
        Self::new(id::stamped(prefix), InboundKind::Chat, content.to_string())
    }
}

fn mailbox_key(agent_group_id: &str, session_id: &str) -> MailboxSessionKey {
    MailboxSessionKey { agent_group_id: agent_group_id.into(), session_id: session_id.into() }
}

/// ts: src/session-manager.ts#{sessionsBaseDir,sessionDir,sessionContextPath,heartbeatPath}
impl Host {
    pub fn sessions_base_dir(&self) -> PathBuf {
        self.config.data_dir().join("v2-sessions")
    }
    pub fn session_dir(&self, agent_group_id: &str, session_id: &str) -> PathBuf {
        self.sessions_base_dir().join(agent_group_id).join(session_id)
    }
    /// The file that tells a container which session it serves. Outside the folder the agent can write.
    pub fn session_context_path(&self, agent_group_id: &str, session_id: &str) -> PathBuf {
        self.sessions_base_dir().join(agent_group_id).join(".context").join(format!("{session_id}.json"))
    }
    pub fn heartbeat_path(&self, agent_group_id: &str, session_id: &str) -> PathBuf {
        self.session_dir(agent_group_id, session_id).join(".heartbeat")
    }

    /// ts: src/session-manager.ts#writeSessionContext
    pub fn write_session_context(&self, agent_group_id: &str, session_id: &str) -> Result<()> {
        let path = self.session_context_path(agent_group_id, session_id);
        let folder = path.parent().context("no folder")?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
        let context = json!({"agentGroupId": agent_group_id, "sessionId": session_id, "mailbox": null});
        let mut options = std::fs::OpenOptions::new();
        let mut file = options.write(true).create(true).truncate(true).mode(0o600).open(&path)?;
        std::io::Write::write_all(&mut file, context.to_string().as_bytes())?;
        Ok(file.set_permissions(PermissionsExt::from_mode(0o600))?)
    }

    /// When the container last showed a sign of life, in ms since 1970.
    pub fn heartbeat_at(&self, agent_group_id: &str, session_id: &str) -> Option<i64> {
        let modified = std::fs::metadata(self.heartbeat_path(agent_group_id, session_id)).ok()?.modified().ok()?;
        i64::try_from(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis()).ok()
    }
}

/// ts: src/session-manager.ts#{resolveSession,resolveTaskSession,initSessionFolder,destroySessionMailbox}
impl Host {
    /// The session a message belongs to, and whether this call created it.
    pub fn resolve_session(
        &self,
        agent_group_id: &str,
        messaging_group_id: Option<&str>,
        thread_id: Option<&str>,
        mode: &str,
    ) -> Result<(Session, bool)> {
        let thread_id = thread_id.filter(|_| mode == "per-thread");
        let find = || match (mode, messaging_group_id) {
            ("agent-shared", _) => self.db.session_of_agent(agent_group_id),
            (_, Some(chat)) => self.db.session_for_chat(agent_group_id, chat, thread_id),
            (_, None) => Ok(None),
        };
        if let Some(mut existing) = find()? {
            if mode == "agent-shared"
                && existing.messaging_group_id.is_none()
                && let Some(chat) = messaging_group_id
                && self.db.bind_unbound_session(&existing.id, chat)?
            {
                if let Err(error) = self.write_session_routing(agent_group_id, &existing.id) {
                    self.db.unbind_session(&existing.id, chat)?;
                    return Err(error);
                }
                existing.messaging_group_id = Some(chat.into());
            }
            return Ok((existing, false));
        }
        let created = self.create_session(agent_group_id, messaging_group_id, thread_id, find)?;
        if created.1 {
            let fields = json!({"id": created.0.id, "agentGroupId": agent_group_id,
                "messagingGroupId": messaging_group_id, "threadId": thread_id, "sessionMode": mode});
            log::info("Session created", fields);
        }
        Ok(created)
    }

    /// Each series of a scheduled task has a session of its own.
    pub fn resolve_task_session(&self, agent_group_id: &str, series_id: &str) -> Result<(Session, bool)> {
        let thread_id = task_thread_id(series_id);
        let find = || self.db.system_session(agent_group_id, &thread_id);
        if let Some(existing) = find()? {
            return Ok((existing, false));
        }
        let created = self.create_session(agent_group_id, None, Some(&thread_id), find)?;
        if created.1 {
            let fields = json!({"id": created.0.id, "agentGroupId": agent_group_id, "seriesId": series_id});
            log::info("Task session created", fields);
        }
        Ok(created)
    }

    fn create_session(
        &self,
        agent_group_id: &str,
        messaging_group_id: Option<&str>,
        thread_id: Option<&str>,
        find: impl Fn() -> Result<Option<Session>>,
    ) -> Result<(Session, bool)> {
        let session = Session {
            id: id::stamped("sess"),
            agent_group_id: agent_group_id.into(),
            messaging_group_id: messaging_group_id.map(String::from),
            thread_id: thread_id.map(String::from),
            agent_provider: None,
            status: "active".into(),
            container_status: "stopped".into(),
            last_active: None,
            created_at: date::now_iso(),
        };
        if let Err(error) = self.db.create_session(&session) {
            // Another process was faster.
            let winner = if is_unique_violation(&error) { find()? } else { None };
            return winner.map(|session| (session, false)).ok_or(error);
        }
        self.init_session_folder(agent_group_id, &session.id)?;
        Ok((session, true))
    }

    pub fn init_session_folder(&self, agent_group_id: &str, session_id: &str) -> Result<()> {
        std::fs::create_dir_all(self.session_dir(agent_group_id, session_id).join("outbox"))?;
        self.mailboxes.prepare(&mailbox_key(agent_group_id, session_id))
    }

    pub fn destroy_session_mailbox(&self, agent_group_id: &str, session_id: &str) -> Result<()> {
        self.mailboxes.destroy(&mailbox_key(agent_group_id, session_id))?;
        match std::fs::remove_file(self.session_context_path(agent_group_id, session_id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

/// ts: src/session-manager.ts#{withMailboxSession,withExistingMailboxSession,writeSessionRouting,writeSessionMessage,writeOutboundDirect}
impl Host {
    /// A session's mailbox, created if it has none.
    pub fn mailbox(&self, agent_group_id: &str, session_id: &str) -> Result<MailboxSession> {
        let key = mailbox_key(agent_group_id, session_id);
        self.mailboxes.prepare(&key)?;
        self.mailboxes.session(&key)
    }

    /// `None` when the session has no mailbox: it was deleted, or never started.
    pub fn existing_mailbox(&self, agent_group_id: &str, session_id: &str) -> Result<Option<MailboxSession>> {
        let key = mailbox_key(agent_group_id, session_id);
        self.mailboxes.exists(&key).then(|| self.mailboxes.session(&key)).transpose()
    }

    /// Tell the session which chat its replies go to.
    pub fn write_session_routing(&self, agent_group_id: &str, session_id: &str) -> Result<()> {
        let Some(session) = self.db.session(session_id)? else { return Ok(()) };
        let chat = session.messaging_group_id.as_deref().map(|id| self.db.messaging_group(id)).transpose()?.flatten();
        let (channel_type, platform_id) = chat.map(|chat| (chat.channel_type, chat.platform_id)).unzip();
        log::debug(
            "Session routing written",
            json!({"sessionId": session_id, "channelType": channel_type, "platformId": platform_id,
                "threadId": session.thread_id}),
        );
        let routing = SessionRoutingRecord { channel_type, platform_id, thread_id: session.thread_id };
        self.mailbox(agent_group_id, session_id)?.set_routing(&routing)
    }

    /// ts: src/modules/agent-to-agent/write-destinations.ts#writeDestinations
    ///
    /// Tell the session where its agent may send.
    pub fn write_destinations(&self, agent_group_id: &str, session_id: &str) -> Result<()> {
        use crate::db::destinations::TargetType;
        let mut known = Vec::new();
        for row in self.db.destinations(agent_group_id)? {
            let found = match row.target_type {
                TargetType::Channel => self.db.messaging_group(&row.target_id)?.map(|chat| {
                    let target =
                        DestinationTarget::Channel { channel_type: chat.channel_type, platform_id: chat.platform_id };
                    (chat.name.unwrap_or_else(|| row.local_name.clone()), target)
                }),
                TargetType::Agent => self
                    .db
                    .agent_group(&row.target_id)?
                    .map(|agent| (agent.name, DestinationTarget::Agent { agent_group_id: agent.id })),
            };
            if let Some((display_name, target)) = found {
                known.push(DestinationRecord { name: row.local_name, display_name: Some(display_name), target });
            }
        }
        self.mailbox(agent_group_id, session_id)?.replace_destinations(&known)?;
        log::debug("Destination map written", json!({"sessionId": session_id, "count": known.len()}));
        Ok(())
    }

    /// Put a message in a session's inbox, its attachments in a folder beside it.
    pub fn write_session_message(
        self: &Rc<Self>,
        agent_group_id: &str,
        session_id: &str,
        message: NewMessage,
    ) -> Result<()> {
        self.init_session_folder(agent_group_id, session_id)?;
        let content = self.save_attachments(agent_group_id, session_id, &message.id, message.content)?;
        self.mailbox(agent_group_id, session_id)?.insert_message(&InboundWrite {
            id: message.id,
            kind: message.kind,
            timestamp: message.timestamp,
            platform_id: message.platform_id,
            channel_type: message.channel_type,
            thread_id: message.thread_id,
            content,
            process_after: None,
            recurrence: None,
            trigger: Some(message.trigger),
            source_session_id: Some(message.source_session_id),
            on_wake: Some(message.on_wake),
        })?;
        self.db.touch_session(session_id, &date::now_iso())?;
        self.reconcile_soon(session_id);
        Ok(())
    }

    /// Write to a session's outbox on the agent's behalf.
    pub fn write_outbound(&self, agent_group_id: &str, session_id: &str, message: &DirectOutboundWrite) -> Result<()> {
        self.mailbox(agent_group_id, session_id)?.write_direct(message)
    }

    /// Attachments arrive inside the message. Give it their paths instead.
    fn save_attachments(
        &self,
        agent_group_id: &str,
        session_id: &str,
        message_id: &str,
        content: String,
    ) -> Result<String> {
        let Ok(mut parsed) = serde_json::from_str::<Value>(&content) else { return Ok(content) };
        let Some(attachments) = parsed.get_mut("attachments").and_then(Value::as_array_mut) else { return Ok(content) };
        let Some(folder) = inbox_folder_name(message_id) else {
            log::warn("Rejecting unsafe inbound message id", json!({"messageId": message_id}));
            return Ok(content);
        };
        let mut inbox = None;
        let mut changed = false;
        for attachment in attachments {
            let Some(data) = attachment.get("data").and_then(Value::as_str) else { continue };
            let raw_name = derive_attachment_name(attachment);
            let mut filename = raw_name.clone();
            if !is_safe_attachment_name(&raw_name) {
                filename = format!("attachment-{}", date::now());
                let fields = json!({"messageId": message_id, "rawName": raw_name, "replacement": filename});
                log::warn("Refused unsafe attachment filename, would escape inbox", fields);
            }
            if inbox.is_none() {
                match AnchoredDir::open(&self.session_dir(agent_group_id, session_id), &["inbox", &folder], true) {
                    Ok(opened) => inbox = opened,
                    Err(error) => {
                        let fields = json!({"messageId": message_id, "err": log::err(&error)});
                        log::warn("Rejecting unsafe inbox directory", fields);
                    }
                }
            }
            let Some(inbox) = &inbox else { break };
            match inbox.write_new(&filename, &decode_base64(data)) {
                Err(error) if errno(&error) == Some(Errno::EXIST) => {
                    let fields = json!({"messageId": message_id, "filename": filename});
                    log::warn("Inbox attachment target already exists, refusing to overwrite", fields);
                    continue;
                }
                written => written?,
            }
            let fields = attachment.as_object_mut().ok_or_else(|| anyhow!("attachment is not an object"))?;
            fields.insert("name".into(), json!(filename));
            fields.insert("localPath".into(), json!(format!("inbox/{folder}/{filename}")));
            fields.shift_remove("data");
            changed = true;
            let fields = json!({"messageId": message_id, "filename": filename, "size": fields.get("size")});
            log::debug("Saved attachment to inbox", fields);
        }
        Ok(if changed { parsed.to_string() } else { content })
    }
}

/// As `Buffer.from(text, 'base64')`: both alphabets, and whatever is not in them is skipped.
fn decode_base64(text: &str) -> Vec<u8> {
    use base64::alphabet::STANDARD;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    let config = GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent);
    let clean = text.bytes().take_while(|byte| *byte != b'=').filter_map(|byte| match byte {
        b'-' => Some(b'+'),
        b'_' => Some(b'/'),
        b'+' | b'/' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => Some(byte),
        _ => None,
    });
    let mut clean: Vec<u8> = clean.collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    GeneralPurpose::new(&STANDARD, config).decode(clean).unwrap_or_default()
}

/// ts: src/session-manager.ts#{readOutboxFiles,clearOutbox}
impl Host {
    /// The files an agent attached to a message.
    pub fn read_outbox_files(
        &self,
        agent_group_id: &str,
        session_id: &str,
        message_id: &str,
        filenames: &[&str],
    ) -> Vec<OutboundFile> {
        if !is_safe_attachment_name(message_id) {
            log::warn("Rejecting unsafe outbox message id", json!({"messageId": message_id}));
            return vec![];
        }
        let outbox =
            match AnchoredDir::open(&self.session_dir(agent_group_id, session_id), &["outbox", message_id], false) {
                Ok(Some(outbox)) => outbox,
                Ok(None) => return vec![],
                Err(error) => {
                    let fields = json!({"messageId": message_id, "err": log::err(&error)});
                    log::warn("Rejecting unsafe outbox directory", fields);
                    return vec![];
                }
            };
        let read = |filename: &&str| {
            let mut fields = json!({"messageId": message_id, "filename": filename});
            if !is_safe_attachment_name(filename) {
                log::warn("Refused unsafe outbox filename, would escape outbox", fields);
                return None;
            }
            match outbox.read(filename) {
                Ok(data) => Some(OutboundFile { filename: filename.to_string(), data }),
                Err(error) => {
                    fields["err"] = log::err(&error);
                    log::warn("Outbox file missing or not a regular file", fields);
                    None
                }
            }
        };
        filenames.iter().filter_map(read).collect()
    }

    /// Remove the files of a message that was delivered.
    pub fn clear_outbox(&self, agent_group_id: &str, session_id: &str, message_id: &str) {
        if !is_safe_attachment_name(message_id) {
            log::warn("Rejecting unsafe outbox cleanup message id", json!({"messageId": message_id}));
            return;
        }
        let clear = || -> Result<()> {
            let session = self.session_dir(agent_group_id, session_id);
            let Some(outbox) = AnchoredDir::open(&session, &["outbox"], false)? else { return Ok(()) };
            let Some(folder) = outbox.open_dir(message_id, false)? else { return Ok(()) };
            for name in folder.entries()? {
                folder.unlink(&name)?;
            }
            outbox.rmdir(message_id)
        };
        if let Err(error) = clear() {
            let fields = json!({"messageId": message_id, "err": log::err(&error)});
            log::warn("Outbox cleanup failed (message already delivered)", fields);
        }
    }
}
