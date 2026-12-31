//! Who writes to an agent, and what happens when the agent does not know them.
use crate::channels::InboundEvent;
use crate::db::dropped_messages::DroppedMessage;
use crate::db::members::{Access, AgentGroupMember};
use crate::db::messaging_groups::{MessagingGroup, Wiring};
use crate::db::pending::{DeclineStamp, PendingSenderApproval};
use crate::db::users::User;
use crate::host::Host;
use crate::registration::ACCESS_WARNING;
use crate::responses::{Card, Outcome, Response};
use anyhow::Result;
use jsrt::{Value, date, json};
use nanoclaw_core::ask_question::normalize_options;
use nanoclaw_core::card_text::quote_for_card;
use nanoclaw_core::{id, log};
use std::rc::Rc;
use tokio::task::spawn_local;

/// ts: src/modules/permissions/sender-approval.ts#DECLINE_NOTIFY_DEDUPE_MS
pub const DECLINE_AGAIN_AFTER_MS: i64 = 24 * 60 * 60 * 1000;

/// Someone unknown and what they wrote.
struct Stranger {
    chat: MessagingGroup,
    agent_group_id: String,
    /// `None` when the platform did not say who it was.
    user: Option<String>,
    name: Option<String>,
    event: InboundEvent,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str()
}

/// ts: src/modules/permissions/access.ts#canAccessAgentGroup
impl Host {
    /// The user who wrote a message, whom the database knows from now on.
    pub(crate) fn sender_of(&self, event: &InboundEvent) -> Result<Option<String>> {
        let Ok(content) = serde_json::from_str::<Value>(&event.message.content) else { return Ok(None) };
        let author = &content["author"];
        let handle = text(&content, "senderId").or(text(&content, "sender")).or(text(author, "userId"));
        let Some(handle) = handle.filter(|handle| !handle.is_empty()) else { return Ok(None) };
        let user_id =
            if handle.contains(':') { handle.to_string() } else { format!("{}:{handle}", event.channel_type) };
        if self.db.user(&user_id)?.is_none() {
            let name = text(&content, "senderName").or(text(author, "fullName")).or(text(author, "userName"));
            self.db.upsert_user(&User {
                id: user_id.clone(),
                kind: event.channel_type.clone(),
                display_name: name.map(String::from),
                created_at: date::now_iso(),
            })?;
        }
        Ok(Some(user_id))
    }

    /// Whether the agent answers this sender. If not, their message is dropped, and what the
    /// chat's policy asks for is under way.
    pub(crate) fn admit_sender(
        self: &Rc<Self>,
        event: &InboundEvent,
        user: Option<&str>,
        chat: &MessagingGroup,
        agent_group_id: &str,
    ) -> Result<bool> {
        if chat.unknown_sender_policy == "public" {
            return Ok(true);
        }
        let access = user.map_or(Ok(Access::UnknownUser), |user| self.db.access(user, agent_group_id))?;
        if access.is_allowed() {
            return Ok(true);
        }
        let stranger = Stranger {
            chat: chat.clone(),
            agent_group_id: agent_group_id.into(),
            user: user.map(String::from),
            name: text(&event.content(), "sender").map(String::from),
            event: event.clone(),
        };
        self.turn_away(stranger, access)?;
        Ok(false)
    }

    /// ts: src/modules/permissions/guard.ts#sendersAdmit
    fn turn_away(self: &Rc<Self>, stranger: Stranger, access: Access) -> Result<()> {
        let chat = &stranger.chat;
        let policy = chat.unknown_sender_policy.as_str();
        let what = match policy {
            "decline_notify" => "MESSAGE DROPPED — unknown sender (decline-and-notify policy)",
            "request_approval" => "MESSAGE DROPPED — unknown sender (approval requested)",
            _ => "MESSAGE DROPPED — unknown sender (strict policy)",
        };
        log::info(
            what,
            json!({"messagingGroupId": chat.id, "agentGroupId": stranger.agent_group_id, "userId": stranger.user,
                "accessReason": access.as_str()}),
        );
        self.db.record_dropped_message(&DroppedMessage {
            channel_type: &stranger.event.channel_type,
            platform_id: &stranger.event.platform_id,
            user_id: stranger.user.as_deref(),
            sender_name: stranger.name.as_deref(),
            reason: &format!("unknown_sender_{policy}"),
            messaging_group_id: Some(&chat.id),
            agent_group_id: Some(&stranger.agent_group_id),
        })?;
        let host = self.clone();
        if policy == "decline_notify" {
            if chat.is_group {
                let fields = json!({"messagingGroupId": chat.id});
                log::warn("decline_notify on a group messaging group — treated as strict (no public decline)", fields);
                return Ok(());
            }
            spawn_local(async move {
                if let Err(error) = host.decline(stranger).await {
                    log::error("decline_notify flow threw", json!({"err": log::err(&error)}));
                }
            });
        } else if policy == "request_approval" && stranger.user.is_some() {
            spawn_local(async move {
                if let Err(error) = host.request_sender_approval(stranger).await {
                    log::error("Sender-approval flow threw", json!({"err": log::err(&error)}));
                }
            });
        }
        Ok(())
    }

    /// Whether a wiring for known senders only takes this one.
    pub(crate) fn is_in_scope(&self, user: Option<&str>, wiring: &Wiring) -> Result<bool> {
        if wiring.sender_scope == "all" {
            return Ok(true);
        }
        Ok(user.map(|user| self.db.access(user, &wiring.agent_group_id)).transpose()?.is_some_and(Access::is_allowed))
    }

    /// ts: src/modules/permissions/sender-approval.ts#requestSenderApproval
    async fn request_sender_approval(self: &Rc<Self>, stranger: Stranger) -> Result<()> {
        let Stranger { chat, agent_group_id, user, name, event } = stranger;
        let Some(user) = user else { return Ok(()) };
        let mut fields = json!({"messagingGroupId": chat.id, "agentGroupId": agent_group_id, "senderIdentity": user});
        self.db.clear_decline(&chat.id, &user)?;
        if self.db.has_sender_approval(&chat.id, &user)? {
            log::debug("Unknown-sender approval already in flight — dropping retry", fields);
            return Ok(());
        }
        let approvers = self.approvers(Some(&agent_group_id))?;
        if approvers.is_empty() {
            log::warn("Unknown-sender approval skipped — no owner or admin configured", fields);
            return Ok(());
        }
        let origin = Some((chat.channel_type.as_str(), chat.instance.as_str()));
        let Some((approver, target)) = self.reach_approver(&approvers, origin).await? else {
            log::warn("Unknown-sender approval skipped — no DM channel for any approver", fields);
            return Ok(());
        };
        let id = id::stamped("nsa");
        let who = quote_for_card(name.as_deref().filter(|name| !name.is_empty()).unwrap_or(&user));
        let place = match &chat.name {
            Some(name) if !name.is_empty() => quote_for_card(name),
            _ => format!("a {} channel", chat.channel_type),
        };
        let title = "👤 New sender";
        let question = format!("{who} wants to talk to your agent in {place}. {ACCESS_WARNING} Allow?");
        let options = normalize_options(&[
            json!({"label": "Allow", "selectedLabel": "✅ Allowed", "value": "approve", "style": "primary"}),
            json!({"label": "Deny", "selectedLabel": "❌ Denied", "value": "reject", "style": "danger"}),
        ]);
        self.db.create_sender_approval(&PendingSenderApproval {
            id: id.clone(),
            messaging_group_id: chat.id,
            agent_group_id,
            sender_identity: user,
            sender_name: name,
            original_message: serde_json::to_string(&event)?,
            approver_user_id: approver.clone(),
            created_at: date::now_iso(),
            title: title.into(),
            question: question.clone(),
            options_json: serde_json::to_string(&options)?,
        })?;
        let card =
            json!({"type": "ask_question", "questionId": id, "title": title, "question": question, "options": options});
        fields["approvalId"] = json!(id);
        match self.send_to(&target, None, card).await {
            Ok(_) => {
                fields["approver"] = json!(approver);
                log::info("Unknown-sender approval card delivered", fields);
            }
            Err(error) => {
                fields["err"] = log::err(&error);
                log::error("Unknown-sender approval card delivery failed", fields);
            }
        }
        Ok(())
    }

    /// A click on the card above.
    pub(crate) async fn answer_sender_approval(
        self: &Rc<Self>,
        row: PendingSenderApproval,
        response: &Response,
        card: &mut Card,
    ) -> Result<Outcome> {
        let clicker = response.user();
        let mut fields = json!({"approvalId": row.id, "senderIdentity": row.sender_identity,
            "agentGroupId": row.agent_group_id, "approverId": clicker});
        let Some(approver) = clicker else { return Ok(Outcome::Refused) };
        if approver != row.approver_user_id && !self.db.has_admin_privilege(&approver, &row.agent_group_id)? {
            fields["expectedApprover"] = json!(row.approver_user_id);
            log::warn("Unknown-sender approval click rejected — unauthorized clicker", fields);
            return Ok(Outcome::Refused);
        }
        let is_approved = response.value == "approve";
        let is_first = self.db.transaction(|| {
            let is_first = self.db.delete_sender_approval(&row.id)?;
            if is_first && is_approved {
                self.db.add_member(&AgentGroupMember {
                    user_id: row.sender_identity.clone(),
                    agent_group_id: row.agent_group_id.clone(),
                    added_by: Some(approver.clone()),
                    added_at: date::now_iso(),
                })?;
            }
            Ok(is_first)
        })?;
        if !is_first {
            return Ok(Outcome::Ignored);
        }
        card.accept();
        if !is_approved {
            log::info("Unknown sender denied", fields);
            return Ok(Outcome::Accepted);
        }
        log::info("Unknown sender approved — member added", fields);
        self.replay(&row.original_message, &row.messaging_group_id).await;
        Ok(Outcome::Accepted)
    }

    /// Route a message again that waited for an approval.
    pub(crate) async fn replay(self: &Rc<Self>, message: &str, messaging_group_id: &str) {
        let routed = async { Box::pin(self.route_inbound(serde_json::from_str(message)?)).await };
        if let Err(error) = routed.await {
            let fields = json!({"messagingGroupId": messaging_group_id, "err": log::err(&error)});
            log::error("Failed to replay message after approval", fields);
        }
    }

    /// ts: src/modules/permissions/sender-approval.ts#declineAndNotify
    ///
    /// Tell the sender no, and the owner about it. Once a day for each sender.
    async fn decline(self: &Rc<Self>, stranger: Stranger) -> Result<()> {
        let Stranger { chat, agent_group_id, user, name, event } = stranger;
        let mut fields = json!({"messagingGroupId": chat.id, "senderIdentity": user});
        let identity = user.as_deref().unwrap_or("unknown");
        let last = self.db.declined_at(&chat.id, identity)?.and_then(|at| date::parse(&at));
        if last.is_some_and(|last| date::now() - last < DECLINE_AGAIN_AFTER_MS) {
            log::debug("decline_notify deduped — declined within the last 24h", fields);
            return Ok(());
        }
        self.db.stamp_decline(&DeclineStamp {
            messaging_group_id: &chat.id,
            agent_group_id: &agent_group_id,
            sender_identity: identity,
            sender_name: name.as_deref(),
            original_message: &serde_json::to_string(&event)?,
        })?;
        let mut owner = "my owner".to_string();
        for role in self.db.owners()? {
            let name = self.db.user(&role.user_id)?.and_then(|user| user.display_name);
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                owner = name;
                break;
            }
        }
        let refusal = format!("I'm {owner}'s personal agent — I can't help you directly.");
        if let Err(error) = self.send_to(&chat, None, json!({"text": refusal})).await {
            let fields = json!({"messagingGroupId": chat.id, "err": log::err(&error)});
            log::warn("decline_notify: decline delivery failed", fields);
        }
        let approvers = self.approvers(Some(&agent_group_id))?;
        if approvers.is_empty() {
            log::warn("decline_notify FYI skipped — no owner or admin configured", fields);
            return Ok(());
        }
        let origin = Some((event.channel_type.as_str(), chat.instance.as_str()));
        let Some((approver, target)) = self.reach_approver(&approvers, origin).await? else {
            log::warn("decline_notify FYI skipped — no DM channel for any approver", fields);
            return Ok(());
        };
        let who = match (name.as_deref().filter(|name| !name.is_empty()), user.as_deref()) {
            (None, None) => "An unknown sender".to_string(),
            (Some(name), Some(user)) if name != user => {
                format!("{} ({})", quote_for_card(name), quote_for_card(user))
            }
            (Some(known), _) | (None, Some(known)) => quote_for_card(known),
        };
        let news = format!(
            "FYI: {who} DMed your agent on {} — I sent a polite decline. Allow them any time with `ncl members add`.",
            event.channel_type
        );
        match self.send_to(&target, None, json!({"text": news})).await {
            Ok(_) => {
                fields["notified"] = json!(approver);
                log::info("decline_notify handled — decline sent, owner notified", fields);
            }
            Err(error) => {
                fields["err"] = log::err(&error);
                log::error("decline_notify: owner FYI delivery failed", fields);
            }
        }
        Ok(())
    }
}
