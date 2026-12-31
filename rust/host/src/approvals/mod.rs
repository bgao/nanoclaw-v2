//! What an agent may do only after a person approved it.
pub mod reasons;

use crate::channels::{Outgoing, Route};
use crate::db::messaging_groups::MessagingGroup;
use crate::db::pending::{ApprovalStatus, PendingApproval};
use crate::db::sessions::Session;
use crate::host::Host;
use crate::responses::{Card, Outcome, Response};
use crate::sessions::NewMessage;
use anyhow::{Result, bail};
use jsrt::{Value, date, json};
use nanoclaw_core::ask_question::{CardTooLong, MAX_CARD_QUESTION_LENGTH, card_question_too_long, normalize_options};
use nanoclaw_core::{id, log};
use std::rc::Rc;

/// ts: src/modules/approvals/primitive.ts#REJECT_WITH_REASON_VALUE
pub const REJECT_WITH_REASON: &str = "reject_with_reason";

fn options() -> Vec<Value> {
    vec![
        json!({"label": "Approve", "selectedLabel": "✅ Approved", "value": "approve", "style": "primary"}),
        json!({"label": "Reject", "selectedLabel": "❌ Rejected", "value": "reject", "style": "danger"}),
        json!({"label": "Reject with reason…", "selectedLabel": "📝 Rejected (awaiting reason)",
            "value": REJECT_WITH_REASON}),
    ]
}

/// ts: src/modules/approvals/primitive.ts#RequestApprovalOptions
pub struct Request<'a> {
    pub session: &'a Session,
    pub agent_name: &'a str,
    pub action: &'a str,
    /// What `apply_approved` gets back.
    pub payload: Value,
    pub title: String,
    pub question: String,
    /// Only this person may approve. Otherwise any admin of the agent.
    pub approver: Option<String>,
}

fn channel_of(user_id: &str) -> &str {
    user_id.split_once(':').map_or("", |(channel, _)| channel)
}

/// ts: src/modules/approvals/primitive.ts#approvalCardThread
///
/// The thread for a card: the conversation's own, if the card goes to the same chat.
fn card_thread<'a>(session: &'a Session, chat: &MessagingGroup) -> Option<&'a str> {
    session.thread_id.as_deref().filter(|_| session.messaging_group_id.as_ref() == Some(&chat.id))
}

impl Host {
    /// Send to a chat the host knows.
    pub async fn send_to(
        &self,
        chat: &MessagingGroup,
        thread_id: Option<&str>,
        content: Value,
    ) -> Result<Option<String>> {
        let route = Route {
            channel_type: &chat.channel_type,
            instance: Some(&chat.instance),
            platform_id: &chat.platform_id,
            thread_id,
        };
        self.channels.deliver(route, Outgoing::new("chat-sdk", content)).await
    }

    /// ts: src/modules/approvals/primitive.ts#notifyAgent
    ///
    /// Tell the agent something, and wake it.
    pub async fn notify_agent(self: &Rc<Self>, session: &Session, text: &str) -> Result<()> {
        self.leave_note(session, "sys", text)?;
        if let Some(fresh) = self.db.session(&session.id)? {
            self.wake(&fresh).await;
        }
        Ok(())
    }

    /// Tell the agent something, without waking it.
    pub fn leave_note(self: &Rc<Self>, session: &Session, prefix: &str, text: &str) -> Result<()> {
        let note = NewMessage {
            platform_id: Some(session.agent_group_id.clone()),
            channel_type: Some("agent".into()),
            ..NewMessage::from_system(prefix, text)
        };
        self.write_session_message(&session.agent_group_id, &session.id, note)
    }

    /// ts: src/modules/approvals/primitive.ts#pickApprover
    ///
    /// Who may approve for an agent, those closest to it first.
    pub fn approvers(&self, agent_group_id: Option<&str>) -> Result<Vec<String>> {
        let own = agent_group_id.map(|id| self.db.admins_of(id)).transpose()?.unwrap_or_default();
        let mut approvers: Vec<String> = Vec::new();
        for role in own.into_iter().chain(self.db.global_admins()?).chain(self.db.owners()?) {
            if !approvers.contains(&role.user_id) {
                approvers.push(role.user_id);
            }
        }
        Ok(approvers)
    }

    /// ts: src/modules/approvals/primitive.ts#pickApprovalDelivery
    ///
    /// The first of these people that can be reached directly. Those on the channel the request
    /// came from go first.
    pub async fn reach_approver(
        &self,
        approvers: &[String],
        origin: Option<(&str, &str)>,
    ) -> Result<Option<(String, MessagingGroup)>> {
        let is_near = |user: &&String| origin.is_some_and(|(channel, _)| channel_of(user) == channel);
        for user in approvers.iter().filter(is_near) {
            if let Some(chat) = self.direct_chat(user, origin.map(|(_, instance)| instance)).await? {
                return Ok(Some((user.clone(), chat)));
            }
        }
        for user in approvers.iter().filter(|user| !is_near(user)) {
            if let Some(chat) = self.direct_chat(user, None).await? {
                return Ok(Some((user.clone(), chat)));
            }
        }
        Ok(None)
    }

    /// ts: src/modules/approvals/primitive.ts#requestApproval
    ///
    /// Ask a person. When nobody can be asked, the agent hears why.
    pub async fn request_approval(self: &Rc<Self>, request: Request<'_>) -> Result<()> {
        let Request { session, action, title, question, .. } = &request;
        let fail = async |why: String| self.notify_agent(session, &format!("{action} failed: {why}")).await;
        if let Some(problem) = card_question_too_long(title, question, MAX_CARD_QUESTION_LENGTH) {
            return fail(format!("{problem}. Shorten the request and try again.")).await;
        }
        let approvers = match &request.approver {
            Some(approver) => vec![approver.clone()],
            None => self.approvers(Some(&session.agent_group_id))?,
        };
        if approvers.is_empty() {
            return fail("no owner or admin configured to approve.".into()).await;
        }
        let origin = session.messaging_group_id.as_deref().map(|id| self.db.messaging_group(id));
        let origin = origin.transpose()?.flatten();
        let origin = origin.as_ref().map(|chat| (chat.channel_type.as_str(), chat.instance.as_str()));
        let Some((user, chat)) = self.reach_approver(&approvers, origin).await? else {
            return fail("no DM channel found for any eligible approver.".into()).await;
        };
        let approval_id = id::stamped("appr");
        self.db.create_pending_approval(&PendingApproval {
            approval_id: approval_id.clone(),
            session_id: Some(session.id.clone()),
            request_id: approval_id.clone(),
            action: action.to_string(),
            payload: request.payload.to_string(),
            created_at: date::now_iso(),
            channel_type: Some(chat.channel_type.clone()),
            platform_id: Some(chat.platform_id.clone()),
            instance: Some(chat.instance.clone()),
            title: title.clone(),
            question: question.clone(),
            options_json: serde_json::to_string(&normalize_options(&options()))?,
            approver_user_id: Some(user.clone()),
            ..Default::default()
        })?;
        let card = json!({"type": "ask_question", "questionId": approval_id, "title": title, "question": question,
            "options": options()});
        if let Err(error) = self.send_to(&chat, card_thread(session, &chat), card).await {
            let fields = json!({"action": action, "approvalId": approval_id, "err": log::err(&error)});
            log::error("Failed to deliver approval card", fields);
            self.db.delete_pending_approval(&approval_id)?;
            return fail(match error.downcast_ref::<CardTooLong>() {
                Some(problem) => format!("{problem}. Shorten the request and try again."),
                None => format!("could not deliver approval request to {user}."),
            })
            .await;
        }
        let fields =
            json!({"action": action, "approvalId": approval_id, "agentName": request.agent_name, "approver": user});
        log::info("Approval requested", fields);
        Ok(())
    }

    /// ts: src/modules/approvals/response-handler.ts#isAuthorizedApprovalClick
    pub fn may_approve(&self, approval: &PendingApproval, user: Option<&str>) -> Result<bool> {
        let Some(user) = user else { return Ok(false) };
        if let Some(approver) = approval.approver_user_id.as_deref().filter(|approver| !approver.is_empty()) {
            return Ok(user == approver);
        }
        let session = approval.session_id.as_deref().map(|id| self.db.session(id)).transpose()?.flatten();
        let agent = approval.agent_group_id.clone().or(session.map(|session| session.agent_group_id));
        match agent {
            Some(agent) => self.db.has_admin_privilege(user, &agent),
            None => Ok(self.db.is_owner(user)? || self.db.is_global_admin(user)?),
        }
    }

    /// ts: src/modules/approvals/response-handler.ts#handleApprovalsResponse
    pub(crate) async fn answer_approval(
        self: &Rc<Self>,
        approval: PendingApproval,
        response: &Response,
        card: &mut Card,
    ) -> Result<Outcome> {
        let (id, action) = (&approval.approval_id, &approval.action);
        let user = response.user();
        if !self.may_approve(&approval, user.as_deref())? {
            log::warn(
                "Ignoring unauthorized approval response",
                json!({"approvalId": id, "action": action, "userId": response.user_id,
                    "channelType": response.channel_type}),
            );
            return Ok(Outcome::Refused);
        }
        let user = user.unwrap_or_default();
        let session = approval.session_id.as_deref().map(|id| self.db.session(id)).transpose()?.flatten();
        let Some(session) = session else {
            self.db.delete_pending_approval(id)?;
            return Ok(Outcome::Closed);
        };
        let taken = |done| if done { Outcome::Accepted } else { Outcome::Ignored };
        if response.value == REJECT_WITH_REASON {
            return self.ask_for_reason(&approval, &session, &user, card).await.map(taken);
        }
        if response.value != "approve" {
            let from = ApprovalStatus::Pending;
            return self.reject(&approval, &session, &user, from, None, card).await.map(taken);
        }
        if !self.db.transition_approval(id, ApprovalStatus::Pending, ApprovalStatus::Approved)? {
            return Ok(Outcome::Ignored);
        }
        card.accept();
        match self.apply_approved(&session, &approval, &user).await {
            Ok(()) => {
                log::info("Approval handled", json!({"approvalId": id, "action": action, "userId": user}));
            }
            Err(error) => {
                let fields = json!({"approvalId": id, "action": action, "err": log::err(&error)});
                log::error("Approval handler threw", fields);
                let note = format!("Your {action} was approved, but applying it failed: {error}.");
                self.leave_note(&session, "appr-note", &note)?;
            }
        }
        self.db.delete_pending_approval(id)?;
        self.wake(&session).await;
        Ok(Outcome::Accepted)
    }

    /// Do what was approved. The guard is asked again, with the approval as its grant.
    async fn apply_approved(self: &Rc<Self>, session: &Session, approval: &PendingApproval, user: &str) -> Result<()> {
        let payload: Value = serde_json::from_str(&approval.payload)?;
        match approval.action.as_str() {
            "create_agent" | "install_packages" | "add_mcp_server" => {
                self.run_guarded_action(&approval.action, payload, session, Some(approval)).await
            }
            crate::agents::messages::GATE_ACTION => self.deliver_approved_message(session, payload, approval).await,
            "cli_command" => self.run_approved_command(session, payload, approval, user).await,
            other => bail!("no handler is installed for {other}"),
        }
    }

    /// ts: src/modules/approvals/finalize.ts#finalizeReject
    ///
    /// False when it is settled already.
    async fn reject(
        self: &Rc<Self>,
        approval: &PendingApproval,
        session: &Session,
        user: &str,
        from: ApprovalStatus,
        reason: Option<&str>,
        card: &mut Card,
    ) -> Result<bool> {
        let (id, action) = (&approval.approval_id, &approval.action);
        if !self.db.transition_approval(id, from, ApprovalStatus::Rejected)? {
            return Ok(false);
        }
        card.accept();
        let why = reason.map(|reason| format!(": \"{reason}\"")).unwrap_or_else(|| ".".into());
        self.leave_note(session, "appr-note", &format!("Your {action} request was rejected by admin{why}"))?;
        let fields = json!({"approvalId": id, "action": action, "userId": user, "withReason": reason.is_some()});
        log::info("Approval rejected", fields);
        self.db.delete_pending_approval(id)?;
        self.wake(session).await;
        Ok(true)
    }
}
