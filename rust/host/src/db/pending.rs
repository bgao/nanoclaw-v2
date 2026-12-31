//! What waits for a person: questions of agents, and approvals.
use super::{Db, FromRow, row, text_enum};
use anyhow::Result;
use jsrt::{Value, date, json};
use nanoclaw_core::ask_question::NormalizedOption;
use rusqlite::{Row, params};

text_enum!(
    /// ts: src/types.ts#PENDING_APPROVAL_STATUSES
    ApprovalStatus {
        Pending = "pending",
        Approved = "approved",
        Rejected = "rejected",
        Expired = "expired",
        AwaitingReason = "awaiting_reason",
    }
);

/// A question an agent asked on a card.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingQuestion {
    pub question_id: String,
    pub session_id: String,
    pub message_out_id: String,
    pub platform_id: Option<String>,
    pub channel_type: Option<String>,
    pub thread_id: Option<String>,
    pub title: String,
    pub question: String,
    pub options: Vec<NormalizedOption>,
    pub created_at: String,
}
impl FromRow for PendingQuestion {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            question_id: row.get("question_id")?,
            session_id: row.get("session_id")?,
            message_out_id: row.get("message_out_id")?,
            platform_id: row.get("platform_id")?,
            channel_type: row.get("channel_type")?,
            thread_id: row.get("thread_id")?,
            title: row.get("title")?,
            question: row.get("question")?,
            options: options(row)?,
            created_at: row.get("created_at")?,
        })
    }
}

fn options(row: &Row<'_>) -> rusqlite::Result<Vec<NormalizedOption>> {
    let text: String = row.get("options_json")?;
    serde_json::from_str(&text)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into()))
}

impl Default for ApprovalStatus {
    fn default() -> Self {
        Self::Pending
    }
}

row!(
    #[derive(Default)]
    PendingApproval {
    approval_id: String,
    session_id: Option<String>,
    request_id: String,
    action: String,
    /// JSON.
    payload: String,
    created_at: String,
    agent_group_id: Option<String>,
    channel_type: Option<String>,
    platform_id: Option<String>,
    instance: Option<String>,
    platform_message_id: Option<String>,
    expires_at: Option<String>,
    status: ApprovalStatus,
    title: String,
    question: String,
    options_json: String,
    approver_user_id: Option<String>,
}
);

row!(
    /// A chat no agent serves asked for one.
    PendingChannelApproval {
        messaging_group_id: String,
        agent_group_id: String,
        original_message: String,
        approver_user_id: String,
        created_at: String,
        title: String,
        question: String,
        options_json: String,
    }
);
row!(
    /// Someone unknown wrote to an agent.
    PendingSenderApproval {
        id: String,
        messaging_group_id: String,
        agent_group_id: String,
        sender_identity: String,
        sender_name: Option<String>,
        original_message: String,
        approver_user_id: String,
        created_at: String,
        title: String,
        question: String,
        options_json: String,
    }
);

/// When someone was last told that the agent does not talk to them.
#[derive(Clone, Copy, Debug)]
pub struct DeclineStamp<'a> {
    pub messaging_group_id: &'a str,
    pub agent_group_id: &'a str,
    pub sender_identity: &'a str,
    pub sender_name: Option<&'a str>,
    pub original_message: &'a str,
}

/// What a card that was answered needs to be drawn again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AskQuestionRender {
    pub title: String,
    pub question: Option<String>,
    /// The text is an agent's, not ours.
    pub from_agent: bool,
    pub options: Vec<NormalizedOption>,
    /// Whoever asked says when the card is settled, not the click.
    pub defer_resolution: bool,
    pub platform_id: Option<String>,
}
impl FromRow for AskQuestionRender {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self { title: row.get("title")?, question: row.get("question")?, options: options(row)?, ..Self::default() })
    }
}

/// ts: src/db/sessions.ts#{createPendingQuestion,getPendingQuestion,deletePendingQuestion,createPendingApproval,getPendingApproval,transitionPendingApprovalStatus,markApprovalAwaitingReason,getExpiredAwaitingReasonApprovals,deletePendingApproval,getPendingApprovalsByAction,getAskQuestionRender,bindPendingApprovalMessage}
impl Db {
    /// False when the question is there already.
    pub fn create_pending_question(&self, question: &PendingQuestion) -> Result<bool> {
        let created = self.run(
            "INSERT INTO pending_questions (question_id, session_id, message_out_id, platform_id, channel_type,
                                            thread_id, title, question, options_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (question_id) DO NOTHING",
            params![
                question.question_id,
                question.session_id,
                question.message_out_id,
                question.platform_id,
                question.channel_type,
                question.thread_id,
                question.title,
                question.question,
                serde_json::to_string(&question.options)?,
                question.created_at
            ],
        )?;
        Ok(created > 0)
    }
    pub fn pending_question(&self, question_id: &str) -> Result<Option<PendingQuestion>> {
        self.get("SELECT * FROM pending_questions WHERE question_id = ?", [question_id])
    }
    pub fn delete_pending_question(&self, question_id: &str) -> Result<()> {
        self.run("DELETE FROM pending_questions WHERE question_id = ?", [question_id])?;
        Ok(())
    }

    /// False when the approval is there already.
    pub fn create_pending_approval(&self, approval: &PendingApproval) -> Result<bool> {
        let created = self.run(
            "INSERT INTO pending_approvals
               (approval_id, session_id, request_id, action, payload, created_at, agent_group_id, channel_type,
                platform_id, instance, platform_message_id, expires_at, status, title, question, options_json,
                approver_user_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (approval_id) DO NOTHING",
            params![
                approval.approval_id,
                approval.session_id,
                approval.request_id,
                approval.action,
                approval.payload,
                approval.created_at,
                approval.agent_group_id,
                approval.channel_type,
                approval.platform_id,
                approval.instance,
                approval.platform_message_id,
                approval.expires_at,
                approval.status,
                approval.title,
                approval.question,
                approval.options_json,
                approval.approver_user_id
            ],
        )?;
        Ok(created > 0)
    }
    pub fn pending_approval(&self, approval_id: &str) -> Result<Option<PendingApproval>> {
        self.get("SELECT * FROM pending_approvals WHERE approval_id = ?", [approval_id])
    }
    pub fn pending_approvals(&self, action: &str) -> Result<Vec<PendingApproval>> {
        self.all("SELECT * FROM pending_approvals WHERE action = ?", [action])
    }
    /// False when the status was no longer the expected one: somebody else was faster.
    pub fn transition_approval(&self, id: &str, expected: ApprovalStatus, status: ApprovalStatus) -> Result<bool> {
        let changed = self.run(
            "UPDATE pending_approvals SET status = ? WHERE approval_id = ? AND status = ?",
            params![status, id, expected],
        )?;
        Ok(changed > 0)
    }
    pub fn mark_approval_awaiting_reason(&self, approval_id: &str, expires_at: &str) -> Result<bool> {
        let changed = self.run(
            "UPDATE pending_approvals SET status = 'awaiting_reason', expires_at = ?
              WHERE approval_id = ? AND status = 'pending'",
            [expires_at, approval_id],
        )?;
        Ok(changed > 0)
    }
    pub fn approvals_past_reason(&self, now: &str) -> Result<Vec<PendingApproval>> {
        self.all("SELECT * FROM pending_approvals WHERE status = 'awaiting_reason' AND expires_at <= ?", [now])
    }
    pub fn delete_pending_approval(&self, approval_id: &str) -> Result<()> {
        self.run("DELETE FROM pending_approvals WHERE approval_id = ?", [approval_id])?;
        Ok(())
    }
    /// Remember which message is the approval's card.
    pub fn bind_approval_message(&self, approval_id: &str, message_id: &str) -> Result<()> {
        self.update("pending_approvals", ("approval_id", approval_id), &[("platform_message_id", &message_id)])
    }

    /// The card with this id, whichever kind it is.
    pub fn ask_question_render(&self, id: &str) -> Result<Option<AskQuestionRender>> {
        if let Some(asked) = self.pending_question(id)? {
            let question = Some(asked.question).filter(|question| !question.is_empty());
            let from_agent = question.is_some();
            let (title, options) = (asked.title, asked.options);
            return Ok(Some(AskQuestionRender { title, question, from_agent, options, ..Default::default() }));
        }
        if let Some(approval) = self.pending_approval(id)?.filter(|approval| !approval.title.is_empty()) {
            return Ok(Some(AskQuestionRender {
                title: approval.title,
                question: Some(approval.question),
                from_agent: false,
                options: serde_json::from_str(&approval.options_json)?,
                defer_resolution: approval.action == "gateway_request",
                platform_id: approval.platform_id.filter(|id| !id.is_empty()),
            }));
        }
        for (table, key) in [("pending_channel_approvals", "messaging_group_id"), ("pending_sender_approvals", "id")] {
            let sql = format!("SELECT title, question, options_json FROM {table} WHERE {key} = ? AND title <> ''");
            if let Some(render) = self.get(&sql, [id])? {
                return Ok(Some(render));
            }
        }
        Ok(None)
    }
}

/// ts: src/modules/permissions/db/pending-channel-approvals.ts#{createPendingChannelApproval,getPendingChannelApproval,hasInFlightChannelApproval,updatePendingChannelApprovalCard,deletePendingChannelApproval}
impl Db {
    pub fn create_channel_approval(&self, approval: &PendingChannelApproval) -> Result<()> {
        self.run(
            "INSERT INTO pending_channel_approvals (messaging_group_id, agent_group_id, original_message,
                                                    approver_user_id, created_at, title, question, options_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                approval.messaging_group_id,
                approval.agent_group_id,
                approval.original_message,
                approval.approver_user_id,
                approval.created_at,
                approval.title,
                approval.question,
                approval.options_json
            ],
        )?;
        Ok(())
    }
    pub fn channel_approval(&self, messaging_group_id: &str) -> Result<Option<PendingChannelApproval>> {
        self.get("SELECT * FROM pending_channel_approvals WHERE messaging_group_id = ?", [messaging_group_id])
    }
    /// The next step's card. False when the approval is gone, or a newer one.
    pub fn update_channel_approval_card(
        &self,
        approval: &PendingChannelApproval,
        title: &str,
        question: &str,
        options: &Value,
    ) -> Result<bool> {
        let changed = self.run(
            "UPDATE pending_channel_approvals SET title = ?, question = ?, options_json = ?
              WHERE messaging_group_id = ? AND created_at = ?",
            params![title, question, json::stringify(options), approval.messaging_group_id, approval.created_at],
        )?;
        Ok(changed > 0)
    }
    pub fn delete_channel_approval(&self, messaging_group_id: &str) -> Result<bool> {
        let sql = "DELETE FROM pending_channel_approvals WHERE messaging_group_id = ?";
        Ok(self.run(sql, [messaging_group_id])? > 0)
    }
}

/// ts: src/modules/permissions/db/pending-sender-approvals.ts#{createPendingSenderApproval,getPendingSenderApproval,hasInFlightSenderApproval,deletePendingSenderApproval,getDeclineStampAt,upsertDeclineStamp,clearDeclineStamp}
///
/// Stamps share the approvals' table and have ids that begin with `decline:`.
impl Db {
    pub fn create_sender_approval(&self, approval: &PendingSenderApproval) -> Result<()> {
        self.run(
            "INSERT INTO pending_sender_approvals (id, messaging_group_id, agent_group_id, sender_identity, sender_name,
                                                   original_message, approver_user_id, created_at, title, question,
                                                   options_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                approval.id,
                approval.messaging_group_id,
                approval.agent_group_id,
                approval.sender_identity,
                approval.sender_name,
                approval.original_message,
                approval.approver_user_id,
                approval.created_at,
                approval.title,
                approval.question,
                approval.options_json
            ],
        )?;
        Ok(())
    }
    pub fn sender_approval(&self, id: &str) -> Result<Option<PendingSenderApproval>> {
        self.get("SELECT * FROM pending_sender_approvals WHERE id = ?", [id])
    }
    pub fn has_sender_approval(&self, messaging_group_id: &str, sender_identity: &str) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM pending_sender_approvals WHERE messaging_group_id = ? AND sender_identity = ?",
            [messaging_group_id, sender_identity],
        )
    }
    pub fn delete_sender_approval(&self, id: &str) -> Result<bool> {
        Ok(self.run("DELETE FROM pending_sender_approvals WHERE id = ?", [id])? > 0)
    }
    pub fn declined_at(&self, messaging_group_id: &str, sender_identity: &str) -> Result<Option<String>> {
        self.value(
            "SELECT created_at FROM pending_sender_approvals
              WHERE messaging_group_id = ? AND sender_identity = ? AND id LIKE 'decline:%'",
            [messaging_group_id, sender_identity],
        )
    }
    pub fn stamp_decline(&self, stamp: &DeclineStamp) -> Result<()> {
        self.run(
            "INSERT INTO pending_sender_approvals (id, messaging_group_id, agent_group_id, sender_identity, sender_name,
                                                   original_message, approver_user_id, created_at)
             VALUES (?, ?, ?, ?, ?, ?, '', ?)
             ON CONFLICT(messaging_group_id, sender_identity) DO UPDATE SET
               id = excluded.id,
               created_at = excluded.created_at,
               sender_name = excluded.sender_name,
               original_message = excluded.original_message,
               approver_user_id = excluded.approver_user_id,
               title = excluded.title,
               options_json = excluded.options_json",
            params![
                format!("decline:{}:{}", stamp.messaging_group_id, stamp.sender_identity),
                stamp.messaging_group_id,
                stamp.agent_group_id,
                stamp.sender_identity,
                stamp.sender_name,
                stamp.original_message,
                date::now_iso()
            ],
        )?;
        Ok(())
    }
    pub fn clear_decline(&self, messaging_group_id: &str, sender_identity: &str) -> Result<()> {
        self.run(
            "DELETE FROM pending_sender_approvals
              WHERE messaging_group_id = ? AND sender_identity = ? AND id LIKE 'decline:%'",
            [messaging_group_id, sender_identity],
        )?;
        Ok(())
    }
}
