//! What the agent is told when its answer went nowhere.
use super::delivery::TaskBlock;
use crate::destinations::{address, names};
use crate::formatter::escape_xml;
use jsrt::json;
use nanoclaw_core::mailbox::{DestinationRecord, OutboundRecord};

/// For a final text with no `<message>` block, when nothing was sent.
pub fn wrap(destinations: &str) -> String {
    format!(
        r#"<system>Your response was not delivered — it was not wrapped in <message to="name">...</message> blocks. All output must be wrapped: use <message to="name"> for content to send, or <internal> for scratchpad. Your destinations: {destinations}. Please re-send your response with the correct wrapping.</system>"#
    )
}

/// ts: container/agent-runner/src/poll-loop.ts#buildNoAnswerNudge
///
/// For a turn that ended with no answer and sent nothing.
pub fn no_answer(destinations: &str) -> String {
    format!(
        r#"<system>Your turn ended without a reply: your final response was empty and no reply was sent. Do not redo the work. Send your answer now in <message to="name">...</message>, or write <internal>no reply needed</internal> if this message needs no answer. Your destinations: {}.</system>"#,
        escape_xml(destinations)
    )
}

const MAX_QUOTE_CHARS: usize = 200;
const MAX_QUOTED_ROWS: usize = 3;

/// ts: container/agent-runner/src/poll-loop.ts#buildInformedWrapNudge
///
/// For a final text with no block after something was sent. The rows can't tell an "on it"
/// from the full reply, so the model sees both, and answers "done" or sends what is missing.
/// The quoted text also ties a retry queued behind a follow-up to its own turn.
pub fn informed_wrap(rows: &[OutboundRecord], final_text: &str, destinations: &[DestinationRecord]) -> String {
    // Where each went, so a reply sent to the wrong place is not taken as done.
    let destination_of = |row: &OutboundRecord| {
        let at = (row.channel_type.as_deref(), row.platform_id.as_deref());
        let found = destinations.iter().find(|d| {
            let (channel, platform) = address(d);
            (Some(channel), Some(platform)) == at
        });
        found.map_or("unknown", |d| d.name.as_str())
    };
    let mut sent: Vec<String> = rows
        .iter()
        .take(MAX_QUOTED_ROWS)
        .map(|row| {
            let text = describe(&row.content);
            let text = if text.is_empty() { "[non-text message]" } else { &text };
            format!(r#"<sent_message to="{}">{}</sent_message>"#, escape_xml(destination_of(row)), quote(text))
        })
        .collect();
    if rows.len() > MAX_QUOTED_ROWS {
        sent.push(format!("(+{} more)", rows.len() - MAX_QUOTED_ROWS));
    }
    format!(
        r#"<system>Your final text was not delivered — it was not wrapped in <message to="name">...</message> blocks:
<undelivered_text>{}</undelivered_text>
Earlier in that turn you already sent:
{}
If what was sent is the full reply, to where it was owed, respond with only <internal>done</internal> and nothing more will be sent. Otherwise send only what is still missing, wrapped in <message to="name">...</message>, without repeating what already went out. Your destinations: {}.</system>"#,
        quote(final_text),
        sent.join("\n"),
        escape_xml(&names(destinations)),
    )
}

/// What a sent row said. A reaction is named as one, so it doesn't pass for a reply.
fn describe(content: &str) -> String {
    let Ok(content) = json::parse(content) else { return String::new() };
    if content["operation"] == "reaction" {
        return format!("[reaction: {}]", content["emoji"].as_str().unwrap_or("?"));
    }
    let files = content["files"].as_array().map(|files| {
        let files: Vec<String> = files.iter().map(json::to_text).collect();
        format!("[file: {}]", files.join(", "))
    });
    let text = content["text"].as_str().unwrap_or("").to_string();
    [text, files.unwrap_or_default()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

fn quote(text: &str) -> String {
    match text.char_indices().nth(MAX_QUOTE_CHARS) {
        Some((end, _)) => escape_xml(&format!("{}…", &text[..end])),
        None => escape_xml(text),
    }
}

/// ts: container/agent-runner/src/poll-loop.ts#buildTaskBlockNudge
///
/// For `<message>` blocks in the final text of a task run, which only `send_message` delivers.
pub fn task_blocks(blocks: &[TaskBlock], destinations: &str) -> String {
    let blocks: Vec<String> = blocks
        .iter()
        .map(|TaskBlock { to, body }| {
            format!(r#"<undelivered_message to="{}">{}</undelivered_message>"#, escape_xml(to), escape_xml(body))
        })
        .collect();
    format!(
        "<system>The final-output content below was not delivered from this task run:\n{}\nIf and only if any of it still needs to be sent, call send_message with an explicit to destination. If it was already sent or no notification is required, do not send it again. Your destinations: {}. The original task result is already recorded in the run log; do not repeat it.</system>",
        blocks.join("\n"),
        escape_xml(destinations)
    )
}
