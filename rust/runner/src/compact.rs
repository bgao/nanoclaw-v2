//! What Claude Code is told to keep when it compacts a conversation.
//!
//! It runs as a PreCompact hook, whose output joins the compaction prompt. Without it a
//! summary can drop what the agent needs to address its answers.

/// ts: container/agent-runner/src/compact-instructions.ts#buildDeliverySentences
///
/// How messages are delivered. Providers must not restate it in their own words.
pub fn delivery_sentences(names: &[String], task_id: Option<&str>) -> Vec<String> {
    let destinations = if names.is_empty() {
        "(none)".into()
    } else {
        names.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ")
    };
    let destinations = format!("Available destinations: {destinations}.");
    match task_id.filter(|id| !id.is_empty()) {
        Some(id) => vec![
            "This is an isolated task run. If you need to send the user a message, use send_message with an explicit to destination.".into(),
            format!("Final output is not delivered; it becomes the automatic summary in tasks/{id}.md."),
            destinations,
        ],
        None => vec![r#"You MUST wrap all responses in <message to="name">...</message> blocks."#.into(), destinations],
    }
}

/// ts: container/agent-runner/src/compact-instructions.ts#buildPostCompactionReminder
///
/// For a provider that offers no hook before it compacts: goes with the first prompt after.
pub fn post_compaction_reminder(names: &[String], task_id: Option<&str>) -> String {
    format!(
        "<system>The conversation was just compacted into a summary. Delivery instructions can be lost in that summary, so as a reminder: {}</system>",
        delivery_sentences(names, task_id).join(" ")
    )
}

/// ts: container/agent-runner/src/compact-instructions.ts#buildCompactInstructions
pub fn compact_instructions(names: &[String], task_id: Option<&str>) -> String {
    format!(
        r#"Preserve the following in the compaction summary:

1. For recent messages, keep the full XML structure including all attributes:
   - <message from="..." sender="..." time="..."> for chat messages
   - <task from="..." timezone="..." time="..." current_time="..."> for scheduled tasks (keep timezone when present)
   - <webhook from="..." source="..." event="..."> for webhooks
   The message content can be summarized if long, but the XML tags and attributes must remain.

2. Preserve the chronological message/reply sequence of recent exchanges.
   The agent needs to see: who said what, in what order, and from which destination.

3. At the END of the compaction summary, include this verbatim reminder:
   "{}""#,
        delivery_sentences(names, task_id).join("\n   ")
    )
}
