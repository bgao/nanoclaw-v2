//! "Reject with reason": the approver's next message is the reason.
use super::card_thread;
use crate::channels::InboundEvent;
use crate::db::pending::{ApprovalStatus, PendingApproval};
use crate::db::sessions::Session;
use crate::host::Host;
use crate::responses::Card;
use anyhow::Result;
use jsrt::{date, json, string};
use nanoclaw_core::log;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

const WINDOW_MS: i64 = 5 * 60 * 1000;
const MAX_LENGTH: usize = 280;
const PROMPT: &str = "Reply with a one-line reason for the rejection — I'll relay it to the agent. \
                      No reply within ~5 min declines it without a reason.";

struct Awaited {
    approval_id: String,
    user: String,
}

/// By adapter and chat. A restart forgets it; the sweep then settles the row without a reason.
#[derive(Default)]
pub struct AwaitedReasons(RefCell<HashMap<(String, String), Awaited>>);

fn shortened(reason: &str) -> String {
    let reason = string::trim(reason);
    if string::len(reason) <= MAX_LENGTH {
        reason.into()
    } else {
        format!("{}…", string::head(reason, MAX_LENGTH - 1))
    }
}

impl Host {
    /// ts: src/modules/approvals/reason-capture.ts#armReasonCapture
    pub(super) async fn ask_for_reason(
        self: &Rc<Self>,
        approval: &PendingApproval,
        session: &Session,
        user: &str,
        card: &mut Card,
    ) -> Result<bool> {
        let id = &approval.approval_id;
        let expires_at = date::to_iso(date::now() + WINDOW_MS).unwrap_or_default();
        if !self.db.mark_approval_awaiting_reason(id, &expires_at)? {
            return Ok(false);
        }
        let from = ApprovalStatus::AwaitingReason;
        let address = approval.channel_type.as_deref().zip(approval.platform_id.as_deref());
        let Some((channel_type, platform_id)) = address.filter(|_| !user.is_empty()) else {
            let fields = json!({"approvalId": id, "userId": user, "hasDeliveryAddress": address.is_some()});
            log::warn("reject-with-reason: cannot reach approver, finalizing plain reject", fields);
            self.reject(approval, session, user, from, None, card).await?;
            return Ok(true);
        };
        let instance = approval.instance.as_deref().unwrap_or(channel_type);
        let chat = self.db.messaging_group_at(channel_type, platform_id, Some(instance))?;
        let thread_id = chat.as_ref().and_then(|chat| card_thread(session, chat));
        let route = crate::channels::Route { channel_type, instance: Some(instance), platform_id, thread_id };
        let prompt = crate::channels::Outgoing::new("chat-sdk", json!({"text": PROMPT}));
        if let Err(error) = self.channels.deliver(route, prompt).await {
            let fields = json!({"approvalId": id, "err": log::err(&error)});
            log::error("reject-with-reason: reason prompt delivery failed, finalizing plain reject", fields);
            self.reject(approval, session, user, from, None, card).await?;
            return Ok(true);
        }
        let awaited = Awaited { approval_id: id.clone(), user: user.into() };
        self.awaited_reasons.0.borrow_mut().insert((instance.into(), platform_id.into()), awaited);
        log::info("reject-with-reason: awaiting reason reply", json!({"approvalId": id, "userId": user}));
        Ok(true)
    }

    /// ts: src/modules/approvals/reason-capture.ts#captureReasonReply
    ///
    /// Whether the message was a reason, and not one for an agent.
    pub(crate) async fn take_reason(self: &Rc<Self>, event: &InboundEvent) -> Result<bool> {
        let key = (event.channel_key().to_string(), event.platform_id.clone());
        let Some(awaited) = self.awaited_reasons.0.borrow_mut().remove(&key) else { return Ok(false) };
        let approval = self.db.pending_approval(&awaited.approval_id)?;
        let Some(approval) = approval.filter(|row| row.status == ApprovalStatus::AwaitingReason) else {
            return Ok(false);
        };
        let session = approval.session_id.as_deref().map(|id| self.db.session(id)).transpose()?.flatten();
        let Some(session) = session else {
            self.db.delete_pending_approval(&approval.approval_id)?;
            return Ok(true);
        };
        let content: jsrt::Value = serde_json::from_str(&event.message.content).unwrap_or_default();
        let reason = shortened(content["text"].as_str().unwrap_or_default());
        let given = Some(reason.as_str()).filter(|reason| !reason.is_empty());
        let from = ApprovalStatus::AwaitingReason;
        self.reject(&approval, &session, &awaited.user, from, given, &mut Card::none()).await?;
        let fields = json!({"approvalId": approval.approval_id, "hasReason": given.is_some()});
        log::info("reject-with-reason: reason captured and relayed", fields);
        Ok(true)
    }

    /// ts: src/modules/approvals/reason-capture.ts#sweepAwaitingReasonRejects
    ///
    /// Settle those whose reason did not come.
    pub(crate) async fn sweep_awaited_reasons(self: &Rc<Self>) -> Result<()> {
        for approval in self.db.approvals_past_reason(&date::now_iso())? {
            let session = approval.session_id.as_deref().map(|id| self.db.session(id)).transpose()?.flatten();
            let Some(session) = session else {
                self.db.delete_pending_approval(&approval.approval_id)?;
                continue;
            };
            self.reject(&approval, &session, "", approval.status, None, &mut Card::none()).await?;
            let fields = json!({"approvalId": approval.approval_id});
            log::info("reject-with-reason: window elapsed, finalized as plain reject", fields);
        }
        Ok(())
    }
}
