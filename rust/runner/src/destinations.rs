//! Named destinations: where the agent can send messages, and what it is told about them.
//!
//! The host writes the table before every wake and whenever it changes. It is both the
//! routing map and the ACL the container sees; the host checks again on delivery.
use crate::mailbox::Mailbox;
use anyhow::Result;
use nanoclaw_core::mailbox::{DestinationRecord, DestinationTarget};

/// Where a send to a destination goes: channel type and platform id.
pub fn address(destination: &DestinationRecord) -> (&str, &str) {
    match &destination.target {
        DestinationTarget::Channel { channel_type, platform_id } => (channel_type, platform_id),
        DestinationTarget::Agent { agent_group_id } => ("agent", agent_group_id),
    }
}

pub fn is_agent(destination: &DestinationRecord) -> bool {
    matches!(destination.target, DestinationTarget::Agent { .. })
}

/// ts: container/agent-runner/src/destinations.ts#findByRouting
pub fn find_by_routing(
    mailbox: &Mailbox,
    channel_type: Option<&str>,
    platform_id: Option<&str>,
) -> Result<Option<DestinationRecord>> {
    match (channel_type.filter(|v| !v.is_empty()), platform_id.filter(|v| !v.is_empty())) {
        (Some(channel_type), Some(platform_id)) => mailbox.destination_by_routing(channel_type, platform_id),
        _ => Ok(None),
    }
}

/// `a, b, c`
pub fn names(destinations: &[DestinationRecord]) -> String {
    destinations.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// Whether the session is a chat, or one task run on its own.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionMode {
    Chat,
    Task { id: String },
}

const READING: &str = r#"## Reading messages

Chat turns can include:

- `<message>` — the message you are answering. `<dm-history>` and `<channel-history>` are this thread's own earlier timeline.
- Any other tagged block carries an `about` attribute that says what it holds.
- `<cross-session-context>` — a copy of something from elsewhere in this conversation: another thread, or a message you or a scheduled task posted here. Its `from` says where; `sender="you"` marks your own. If you can't tell whether the current message refers to it or to this thread, ask."#;

const CHAT_DELIVERY: &str = r#"Wrap each delivered message in a `<message to="name">…</message>` block; include several blocks in one response to address several destinations. `<internal>…</internal>` marks thinking you don't want sent.

When replying to an incoming message, default to addressing the destination it came `from` (every inbound `<message>` tag carries a `from="name"` attribute). Pick a different destination when the request asks for it (e.g., "tell Laura that…").

The `send_message` MCP tool is the same delivery, available mid-turn. Always pass its explicit `to` destination. It is handy for a quick acknowledgment ("on it") before a slow tool call, but your answer still has to be sent after it. Each `send_message` call and each final-response `<message>` block lands as its own message in the conversation, so they read as a sequence rather than as one combined reply.

For a short turn, do not narrate. For longer work, send one acknowledgment and then updates only at meaningful milestones, especially before slow operations. Never narrate micro-steps; finish with the outcome, not a play-by-play."#;

/// ts: container/agent-runner/src/destinations.ts#buildSystemPromptAddendum
///
/// What the system prompt gets for this session: who the agent is and where it can send.
/// The name is here, not in the shared project document, because it changes when the
/// operator renames an agent.
pub fn system_prompt_addendum(
    assistant_name: Option<&str>,
    mode: &SessionMode,
    destinations: &[DestinationRecord],
) -> String {
    let mut sections = Vec::new();
    if let Some(name) = assistant_name.filter(|name| !name.is_empty()) {
        sections.push(format!(
            "# You are {name}\n\nYour name is **{name}**. Use it when the channel asks who you are, when introducing yourself, and when signing any message that explicitly calls for a signature."
        ));
    }
    sections.push(sending_section(mode, destinations));
    if *mode == SessionMode::Chat {
        sections.push(READING.into());
    }
    sections.join("\n\n")
}

fn sending_section(mode: &SessionMode, all: &[DestinationRecord]) -> String {
    let mut text = String::from("## Sending messages\n\n");
    match all {
        [] => {
            text +=
                "You currently have no configured destinations. You cannot send messages until an admin wires one up.";
            if *mode == SessionMode::Chat {
                return text;
            }
        }
        [only] => text += &format!("Your destination is `{}`{}.", only.name, label(only)),
        all => {
            text += "You can send messages to the following destinations:\n";
            for destination in all {
                text += &format!("\n- `{}`{}", destination.name, label(destination));
            }
        }
    }
    text += "\n\n";
    let SessionMode::Task { id } = mode else { return text + CHAT_DELIVERY };

    text += r#"This is an isolated task run with no attached chat. Only notify someone when the task asks you to. For a user-visible message, call `send_message({ to: "name", text: "..." })`; for a file, call `send_file` with `to`. Always pass the explicit named destination."#;
    let channels: Vec<String> = all.iter().filter(|d| !is_agent(d)).map(|d| format!("`{}`", d.name)).collect();
    if !channels.is_empty() {
        text += &format!(
            "\n\nFor user-visible escalation output, default to your own channel destination(s): {} — that's the operator's actual conversation with you. Use an agent-type destination like `parent` only when the task explicitly calls for routing through another agent, not as your default escalation path.",
            channels.join(", ")
        );
    }
    text + &format!(
        "\n\nYour final output is not sent to the user. End with a concise work-log summary. It is recorded automatically in `tasks/{id}.md`. Read that file when you need context from earlier runs. Use `ncl tasks append-log --msg \"…\"` only for optional mid-run notes."
    )
}

fn label(destination: &DestinationRecord) -> String {
    let mut parts = Vec::new();
    if let DestinationTarget::Channel { channel_type, .. } = &destination.target {
        parts.push(channel_type.as_str());
    }
    parts.extend(destination.display_name.as_deref().filter(|name| !name.is_empty() && *name != destination.name));
    parts.retain(|part| !part.is_empty());
    if parts.is_empty() { String::new() } else { format!(" ({})", parts.join(" · ")) }
}
