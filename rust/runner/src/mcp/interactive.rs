//! Tools that show a card in the current conversation.
use super::{Answer, Args, Tools, log};
use crate::mailbox::draft;
use crate::message_id;
use crate::session::{destination_thread, reply_route};
use anyhow::Result;
use jsrt::regex::{Regex, literal, test};
use jsrt::{Value, json, number, string};
use nanoclaw_core::card_parts::card_problems;
use nanoclaw_core::mailbox::{DeliveryStatus, OutboundWrite, ProcessingStatus};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::time::{Instant, timeout};
use url::Url;

/// The host refuses a longer card. Saying so at once beats waiting for an answer that can't come.
/// ts: container/agent-runner/src/mcp-tools/interactive.ts#MAX_CARD_QUESTION_LENGTH
pub const MAX_CARD_QUESTION_LENGTH: usize = 2000;
const DEFAULT_ANSWER_SECONDS: f64 = 300.0;

impl Tools {
    /// A card in the current conversation: in the thread being answered, or the one this
    /// session belongs to.
    fn card(&self, id: String, content: &Value) -> Result<OutboundWrite> {
        let session = self.mailbox.session_routing()?;
        let thread = match (&session.channel_type, &session.platform_id) {
            (Some(channel), Some(platform)) => {
                let replying_to = reply_route(&self.mailbox)?;
                destination_thread(&self.mailbox, channel, platform, replying_to.as_ref())
                    .and_then(|(thread, _)| thread)
            }
            _ => None,
        };
        Ok(OutboundWrite {
            platform_id: Some(session.platform_id),
            channel_type: Some(session.channel_type),
            thread_id: Some(thread.or(session.thread_id)),
            ..draft(id, "chat-sdk", content)
        })
    }

    /// ts: container/agent-runner/src/mcp-tools/interactive.ts#askUserQuestion
    ///
    /// Waits for the answer, which the host puts in the mailbox. When the client cancels the
    /// call, this is dropped.
    pub(super) async fn ask_user_question(&self, args: &Args<'_>) -> Result<Answer> {
        let options = args.0.get("options").and_then(Value::as_array).filter(|options| !options.is_empty());
        let (Some(title), Some(question), Some(options)) = (args.text("title"), args.text("question"), options) else {
            return Ok(Err("title, question, and options are required".into()));
        };
        let length = string::len(title) + string::len(question);
        if length > MAX_CARD_QUESTION_LENGTH {
            return Ok(Err(format!(
                "title and question are too long to show in full on a card ({length} characters, limit {MAX_CARD_QUESTION_LENGTH}). Shorten the question."
            )));
        }
        let options: Vec<Value> = options
            .iter()
            .map(|option| {
                let label = if option.is_string() { option } else { &option["label"] };
                let or_label = |key: &str| option.get(key).filter(|value| !value.is_null()).unwrap_or(label);
                jsrt::json!({ "label": label, "selectedLabel": or_label("selectedLabel"), "value": or_label("value") })
            })
            .collect();
        let seconds = args.0.get("timeout").and_then(Value::as_f64).filter(|seconds| *seconds != 0.0);
        let seconds = seconds.unwrap_or(DEFAULT_ANSWER_SECONDS);

        let id = message_id();
        let card = jsrt::json!({
            "type": "ask_question",
            "questionId": id,
            "title": title,
            "question": question,
            "options": options,
        });
        let commits = self.mailbox.host_commits();
        self.mailbox.write_message_out(&self.card(id.clone(), &card)?)?;
        log(&format!(r#"ask_user_question: {id} → "{question}""#));

        let limit =
            Duration::try_from_secs_f64(seconds).unwrap_or(if seconds > 0.0 { Duration::MAX } else { Duration::ZERO });
        let started = Instant::now();
        while started.elapsed() < limit {
            // Read before the answer, so an answer that comes between the two still counts.
            let is_undelivered = self.mailbox.delivery_status(&id)? == Some(DeliveryStatus::Failed);
            if let Some(response) = self.mailbox.find_question_response(&id)? {
                let answer = json::parse(&response.content)?["selectedOption"].take();
                self.mailbox.mark([&response.id], ProcessingStatus::Completed)?;
                let answer = json::to_text(&answer);
                log(&format!("ask_user_question response: {id} → {answer}"));
                return Ok(Ok(answer));
            }
            if is_undelivered {
                log(&format!("ask_user_question undeliverable: {id}"));
                return Ok(Err("The question card could not be delivered, so no answer will be collected. Shorten the title, question or option labels, or ask in a plain message.".into()));
            }
            let _ = timeout(Duration::from_secs(1), commits.next()).await;
        }
        log(&format!("ask_user_question timeout: {id}"));
        Ok(Err(format!("Question timed out after {}s", number::to_string(seconds))))
    }

    /// ts: container/agent-runner/src/mcp-tools/interactive.ts#sendCard
    pub(super) fn send_card(&self, args: &Args) -> Result<Answer> {
        let Some(card) = args.0.get("card").filter(|card| json::truthy(card)) else {
            return Ok(Err("card is required".into()));
        };
        let mut card = card.clone();
        let dropped = card.get_mut("actions").and_then(Value::as_array_mut).map_or(0, keep_link_actions);
        let problems = card_problems(&card);
        if !problems.is_empty() {
            return Ok(Err(format!("Card not sent. Fix these and send it again: {}", problems.join("; "))));
        }
        let id = message_id();
        let content =
            jsrt::json!({ "type": "card", "card": card, "fallbackText": args.text("fallbackText").unwrap_or("") });
        self.mailbox.write_message_out(&self.card(id.clone(), &content)?)?;
        log(&format!("send_card: {id}"));
        Ok(Ok(match dropped {
            0 => format!("Card sent (id: {id})"),
            _ => format!(
                "Card sent (id: {id}). {dropped} invalid action(s) were dropped: send_card link actions need a non-empty label and a url that is a web link (http or https), such as https://example.com. Use ask_user_question for callback buttons."
            ),
        }))
    }
}

/// Keeps the actions the host can show, and counts the others. Only a button with a web link
/// works on a card: nobody waits for a click.
fn keep_link_actions(actions: &mut Vec<Value>) -> usize {
    /// The pattern the schema in `tools.json` shows.
    static WEB_LINK: LazyLock<Regex> =
        LazyLock::new(|| literal(r"^[hH][tT][tT][pP][sS]?://[!$-.0->@-[\]-~][!#-[\]-~]*$", ""));
    let before = actions.len();
    for action in actions.iter_mut() {
        // Links such as `https://de.wikipedia.org/wiki/München` are fine once encoded.
        if let Some(url) = action["url"].as_str().filter(|url| !url.is_ascii()).and_then(|url| Url::parse(url).ok()) {
            action["url"] = String::from(url).into();
        }
    }
    actions.retain(|action| {
        action["label"].as_str().is_some_and(|label| !label.is_empty())
            && action["url"].as_str().is_some_and(|url| test(&WEB_LINK, url))
    });
    before - actions.len()
}
