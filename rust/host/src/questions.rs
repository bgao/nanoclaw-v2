//! Questions that agents ask on cards.
use crate::db::is_unique_violation;
use crate::db::pending::PendingQuestion;
use crate::host::Host;
use crate::responses::{Card, Outcome, Response};
use crate::sessions::NewMessage;
use anyhow::Result;
use jsrt::json;
use nanoclaw_core::log;
use nanoclaw_core::mailbox::InboundKind;
use std::rc::Rc;
use tokio::task::spawn_local;

/// ts: src/modules/interactive/index.ts#handleInteractiveResponse
impl Host {
    pub(crate) async fn answer_question(
        self: &Rc<Self>,
        question: PendingQuestion,
        response: &Response,
        card: &mut Card,
    ) -> Result<Outcome> {
        let id = &response.question_id;
        let Some(session) = self.db.session(&question.session_id)? else {
            let fields = json!({"questionId": id, "sessionId": question.session_id});
            log::warn("Session not found for pending question", fields);
            self.db.delete_pending_question(id)?;
            return Ok(Outcome::Closed);
        };
        let content = json!({"type": "question_response", "questionId": id, "selectedOption": response.value,
            "userId": response.user_id.as_deref().unwrap_or_default()});
        let answer = NewMessage {
            platform_id: question.platform_id,
            channel_type: question.channel_type,
            thread_id: question.thread_id,
            ..NewMessage::new(format!("qr-{id}"), InboundKind::System, content.to_string())
        };
        if let Err(error) = self.write_session_message(&session.agent_group_id, &session.id, answer) {
            if !is_unique_violation(&error) {
                let fields = json!({"questionId": id, "err": log::err(&error)});
                log::error("Question answer could not be written to the agent", fields);
                return Ok(Outcome::Ignored);
            }
            // The agent has an answer already.
            self.db.delete_pending_question(id)?;
            let host = self.clone();
            spawn_local(async move { host.wake(&session).await });
            return Ok(Outcome::Closed);
        }
        card.accept();
        self.db.delete_pending_question(id)?;
        let fields = json!({"questionId": id, "selectedOption": response.value, "sessionId": session.id});
        log::info("Question response routed", fields);
        self.wake(&session).await;
        Ok(Outcome::Accepted)
    }
}
