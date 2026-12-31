//! Messages from one agent to another.
use crate::anchored_dir::AnchoredDir;
use crate::approvals::Request;
use crate::db::destinations::TargetType;
use crate::db::pending::PendingApproval;
use crate::db::sessions::Session;
use crate::guard::{Decision, Denied};
use crate::host::Host;
use crate::sessions::NewMessage;
use anyhow::{Context, Result, bail};
use jsrt::{Value, date, json, string};
use nanoclaw_core::ask_question::MAX_CARD_QUESTION_LENGTH;
use nanoclaw_core::attachments::{inbox_folder_name, is_safe_attachment_name};
use nanoclaw_core::card_text::{fence_for_card, quote_for_card};
use nanoclaw_core::mailbox::InboundKind;
use nanoclaw_core::{id, log};
use std::rc::Rc;

/// ts: src/modules/agent-to-agent/guard.ts#A2A_MESSAGE_GATE_ACTION
pub const GATE_ACTION: &str = "a2a_message_gate";
const GATE_TITLE: &str = "Message approval";
const MAX_GATE_BODY: usize = 1500;

/// ts: src/modules/agent-to-agent/agent-route.ts#RoutableAgentMessage
#[derive(Clone, Debug)]
pub struct AgentMessage {
    pub id: String,
    /// The agent it is for.
    pub to: Option<String>,
    pub content: String,
    pub in_reply_to: Option<String>,
}

fn file_names(content: &Value) -> Vec<&str> {
    content["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

/// ts: src/modules/agent-to-agent/agent-route.ts#buildGateQuestion
pub(crate) fn gate_question(from: &str, to: &str, content: &str) -> String {
    let parsed = serde_json::from_str::<Value>(content);
    let text = match &parsed {
        Ok(parsed) => parsed["text"].as_str().unwrap_or_default(),
        Err(_) => content,
    };
    let files = parsed.as_ref().map(file_names).unwrap_or_default();
    let from = quote_for_card(from);
    let head = format!("Agent {from} wants to send a message to {}:\n\n", quote_for_card(to));
    let mut tail = String::from("\n");
    if !files.is_empty() {
        let files: Vec<String> = files.into_iter().map(quote_for_card).collect();
        tail += &format!("\nAttachments: {}\n", files.join(", "));
    }
    tail += &format!(
        "\nApprove, Reject, or \"Reject with reason…\" to decline and then type a short reason I'll relay to {from}."
    );
    let used = [GATE_TITLE, &head, &tail, &fence_for_card("", None)].iter().map(|part| string::len(part)).sum();
    let room = MAX_CARD_QUESTION_LENGTH.saturating_sub(used).min(MAX_GATE_BODY);
    format!("{head}{}{tail}", fence_for_card(text, Some(room)))
}

impl Host {
    /// ts: src/modules/agent-to-agent/guard.ts#a2aSend
    fn may_send(&self, from: &str, to: &str, message_id: &str) -> Result<Decision> {
        if to != from && !self.db.has_destination(from, TargetType::Agent, to)? {
            return Ok(Decision::deny(format!("unauthorized agent-to-agent: {from} has no destination for {to}")));
        }
        if self.db.agent_group(to)?.is_none() {
            return Ok(Decision::deny(format!("target agent group {to} not found for message {message_id}")));
        }
        let policy = if to == from { None } else { self.db.message_policy(from, to)? };
        Ok(policy.map_or(Decision::Allow, |policy| Decision::Hold { approver: Some(policy.approver) }))
    }

    /// ts: src/modules/agent-to-agent/agent-route.ts#routeAgentMessage
    pub(crate) async fn route_agent_message(
        self: &Rc<Self>,
        message: AgentMessage,
        session: &Session,
        grant: Option<&PendingApproval>,
    ) -> Result<()> {
        let from = &session.agent_group_id;
        let to = message.to.clone().filter(|to| !to.is_empty());
        let to =
            to.with_context(|| format!("agent-to-agent message {} is missing a target agent group id", message.id))?;
        let decision = self.may_send(from, &to, &message.id);
        match self.settle(GATE_ACTION, decision, grant, |approved| approved["platform_id"] == to.as_str()) {
            Decision::Allow => self.send_agent_message(&message, session, &to).await,
            Decision::Deny(reason) => Err(Denied(reason).into()),
            Decision::Hold { approver } => {
                let name =
                    |id: &str| anyhow::Ok(self.db.agent_group(id)?.map_or_else(|| id.into(), |group| group.name));
                let (from_name, to_name) = (name(from)?, name(&to)?);
                self.request_approval(Request {
                    session,
                    agent_name: &from_name,
                    action: GATE_ACTION,
                    payload: json!({"id": message.id, "platform_id": to, "content": message.content,
                        "in_reply_to": message.in_reply_to}),
                    title: GATE_TITLE.into(),
                    question: gate_question(&from_name, &to_name, &message.content),
                    approver,
                })
                .await?;
                log::info("Agent message held for approval", json!({"from": from, "to": to, "msgId": message.id}));
                Ok(())
            }
        }
    }

    async fn send_agent_message(self: &Rc<Self>, message: &AgentMessage, session: &Session, to: &str) -> Result<()> {
        // The other session can be deleted while we write to it. Then there is one more try.
        for attempt in 1..=2 {
            let target = self.answering_session(message, session, to)?;
            let new_id = id::stamped("a2a");
            let content = self.with_forwarded_files(message, &new_id, session, &target);
            let count = serde_json::from_str::<Value>(&content).ok();
            let count = count.and_then(|content| Some(content["attachments"].as_array()?.len())).unwrap_or(0);
            let mut forwarded = NewMessage::new(new_id.clone(), InboundKind::Chat, content);
            forwarded.platform_id = Some(session.agent_group_id.clone());
            forwarded.channel_type = Some("agent".into());
            forwarded.source_session_id = Some(session.id.clone());
            self.write_session_message(to, &target.id, forwarded)?;
            log::info(
                "Agent message routed",
                json!({"from": session.agent_group_id, "to": to, "targetSession": target.id, "a2aMsgId": new_id,
                    "forwardedFileCount": count}),
            );
            if let Some(fresh) = self.db.session(&target.id)? {
                self.wake(&fresh).await;
                return Ok(());
            }
            log::warn(
                "Agent message target session was deleted while routing",
                json!({"to": to, "targetSession": target.id, "a2aMsgId": new_id, "attempt": attempt}),
            );
            if let Some(mailbox) = self.existing_mailbox(to, &target.id)? {
                mailbox.mark_message_failed(&new_id)?;
            }
        }
        bail!("agent-to-agent message {}: target session deleted on every routing attempt", message.id)
    }

    /// The other agent's session for this message: the one that asked, or the last one that wrote here.
    fn answering_session(&self, message: &AgentMessage, session: &Session, to: &str) -> Result<Session> {
        if let Some(mailbox) = self.existing_mailbox(&session.agent_group_id, &session.id)? {
            let asked = message.in_reply_to.as_deref().map(|id| mailbox.inbound_source_session_id(id));
            let origin = match asked.transpose()?.flatten() {
                Some(origin) => Some(origin),
                None => mailbox.most_recent_peer_source_session_id(to)?,
            };
            let origin = origin.map(|id| self.db.session(&id)).transpose()?.flatten();
            if let Some(origin) = origin.filter(|origin| origin.agent_group_id == to && origin.status == "active") {
                return Ok(origin);
            }
        }
        Ok(self.resolve_session(to, None, None, "agent-shared")?.0)
    }

    /// ts: src/modules/agent-to-agent/agent-route.ts#forwardAttachedFiles
    ///
    /// Copy a message's files to the other session. The message with where they are now.
    fn with_forwarded_files(&self, message: &AgentMessage, new_id: &str, from: &Session, to: &Session) -> String {
        let mut content = serde_json::from_str::<Value>(&message.content).unwrap_or_default();
        let names: Vec<String> = file_names(&content).into_iter().map(String::from).collect();
        if names.is_empty() {
            return message.content.clone();
        }
        let copied = self.forward_files(&message.id, new_id, from, to, &names).unwrap_or_else(|error| {
            let fields = json!({"sourceMsgId": message.id, "targetMsgId": new_id, "err": log::err(&error)});
            log::warn("agent-route: no files forwarded", fields);
            vec![]
        });
        let mut attachments = content["attachments"].as_array().cloned().unwrap_or_default();
        attachments.extend(copied);
        content["attachments"] = Value::Array(attachments);
        content.to_string()
    }

    fn forward_files(
        &self,
        message_id: &str,
        new_id: &str,
        from: &Session,
        to: &Session,
        names: &[String],
    ) -> Result<Vec<Value>> {
        anyhow::ensure!(is_safe_attachment_name(message_id), "unsafe source outbox message id");
        let folder = inbox_folder_name(new_id).context("unsafe target inbox message id")?;
        let source = self.session_dir(&from.agent_group_id, &from.id);
        let source = AnchoredDir::open(&source, &["outbox", message_id], false)?.context("source outbox is missing")?;
        let target = self.session_dir(&to.agent_group_id, &to.id);
        let target = AnchoredDir::open(&target, &["inbox", &folder], true)?.context("no target inbox")?;
        let mut copied = Vec::new();
        for name in names {
            let copy = || {
                anyhow::ensure!(is_safe_attachment_name(name), "unsafe attachment filename");
                target.write_new(name, &source.read(name)?)
            };
            match copy() {
                Ok(()) => copied.push(json!({"name": name, "filename": name, "type": "file",
                    "localPath": format!("inbox/{folder}/{name}")})),
                Err(error) => log::warn(
                    "agent-route: skipped forwarding file (missing, unsafe, or already present)",
                    json!({"sourceMsgId": message_id, "targetMsgId": new_id, "filename": name,
                        "err": log::err(&error)}),
                ),
            }
        }
        Ok(copied)
    }

    /// ts: src/modules/agent-to-agent/message-gate.ts#applyA2aMessageGate
    pub(crate) async fn deliver_approved_message(
        self: &Rc<Self>,
        session: &Session,
        payload: Value,
        approval: &PendingApproval,
    ) -> Result<()> {
        let text = |key: &str| payload[key].as_str().map(String::from);
        let Some(to) = text("platform_id").filter(|to| !to.is_empty()) else {
            log::warn("a2a_message_gate apply: missing target", json!({"sessionId": session.id}));
            let what = "Message approved but the target agent group was missing from the request.";
            return self.leave_note(session, "appr-note", what);
        };
        let message = AgentMessage {
            id: text("id").unwrap_or_else(|| format!("a2a-gate-{}", date::now())),
            to: Some(to.clone()),
            content: text("content").unwrap_or_default(),
            in_reply_to: text("in_reply_to"),
        };
        let mut fields = json!({"from": session.agent_group_id, "to": to, "msgId": message.id});
        if let Err(error) = self.route_agent_message(message, session, Some(approval)).await {
            let Some(Denied(reason)) = error.downcast_ref() else { return Err(error) };
            fields["reason"] = json!(reason);
            log::warn("Approved a2a replay refused by the guard", fields);
            let what = format!("Message approved, but not delivered — no longer authorized: {reason}");
            return self.leave_note(session, "appr-note", &what);
        }
        log::info("Held agent message delivered after approval", fields);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/modules/agent-to-agent/agent-route.ts#buildGateQuestion
    #[test]
    fn a_long_message_still_fits_a_card() {
        let content = json!({"text": "x".repeat(5000), "files": ["a.txt"]}).to_string();
        let question = gate_question("Ann", "Bob", &content);
        assert!(string::len(&question) + GATE_TITLE.len() <= MAX_CARD_QUESTION_LENGTH);
        assert!(question.contains("\n\nAttachments: ") && question.contains("a.txt"));
    }
}
