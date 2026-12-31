//! Clicks on cards: which question they answer, and what the card shows then.
use crate::host::Host;
use anyhow::Result;
use jsrt::json;
use nanoclaw_core::log;
use serde::Deserialize;
use std::rc::Rc;
use tokio::sync::oneshot;
use tokio::task::spawn_local;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub question_id: String,
    /// The adapter it came through.
    pub instance: Option<String>,
    /// The card that was clicked.
    pub message_id: Option<String>,
    pub value: String,
    pub user_id: Option<String>,
    pub channel_type: String,
    pub platform_id: String,
    pub thread_id: Option<String>,
}

impl Response {
    /// ts: src/modules/approvals/response-handler.ts#namespacedUserId
    pub fn user(&self) -> Option<String> {
        let id = self.user_id.as_deref().filter(|id| !id.is_empty())?;
        Some(if id.contains(':') { id.into() } else { format!("{}:{id}", self.channel_type) })
    }
}

/// ts: src/response-registry.ts#ResponseOutcome
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The card shows the choice.
    Accepted,
    /// Not this person's to answer. The card keeps its buttons.
    Refused,
    /// There is nothing left to answer.
    Closed,
    /// Nothing happened.
    Ignored,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Refused => "refused",
            Self::Closed => "closed",
            Self::Ignored => "ignored",
        }
    }
}

/// Lets the card show the choice as soon as it counts, before its consequences are done.
pub struct Card(Option<oneshot::Sender<Outcome>>);

impl Card {
    pub fn accept(&mut self) {
        self.settle(Outcome::Accepted);
    }
    fn settle(&mut self, outcome: Outcome) {
        if let Some(card) = self.0.take() {
            let _ = card.send(outcome);
        }
    }
    /// For an answer that did not come from a card.
    pub fn none() -> Self {
        Self(None)
    }
}

impl Host {
    /// ts: src/response-registry.ts#dispatchResponse
    pub async fn dispatch_response(self: &Rc<Self>, response: Response) -> Outcome {
        let (card, outcome) = oneshot::channel();
        let host = self.clone();
        spawn_local(async move {
            let mut card = Card(Some(card));
            let outcome = match host.answer(&response, &mut card).await {
                Ok(Some(outcome)) => outcome,
                Ok(None) => {
                    let fields = json!({"questionId": response.question_id, "value": response.value});
                    log::warn("Unclaimed response", fields);
                    Outcome::Ignored
                }
                Err(error) => {
                    let fields = json!({"questionId": response.question_id, "err": log::err(&error)});
                    log::error("Response handler threw", fields);
                    Outcome::Ignored
                }
            };
            card.settle(outcome);
        });
        outcome.await.unwrap_or(Outcome::Ignored)
    }

    /// `None` when nobody asked this question.
    async fn answer(self: &Rc<Self>, response: &Response, card: &mut Card) -> Result<Option<Outcome>> {
        let id = &response.question_id;
        if let Some(outcome) = self.answer_gateway_approval(response, card).await? {
            return Ok(Some(outcome));
        }
        if let Some(approval) = self.db.pending_approval(id)? {
            return self.answer_approval(approval, response, card).await.map(Some);
        }
        if let Some(question) = self.db.pending_question(id)? {
            return self.answer_question(question, response, card).await.map(Some);
        }
        if let Some(row) = self.db.sender_approval(id)? {
            return self.answer_sender_approval(row, response, card).await.map(Some);
        }
        if let Some(row) = self.db.channel_approval(id)? {
            return self.answer_channel_approval(row, response, card).await.map(Some);
        }
        Ok(None)
    }
}
