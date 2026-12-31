//! Turns mailbox rows into the prompt the agent reads.
use crate::clock::{Clock, full_date_and_time};
use crate::destinations::find_by_routing;
use crate::mailbox::Mailbox;
use crate::provider::Commands;
use crate::session::Route;
use anyhow::Result;
use jsrt::json::{to_text, truthy};
use jsrt::regex::{Regex, literal, test};
use jsrt::{Value, date, json, string};
use nanoclaw_core::mailbox::{InboundKind, InboundRecord};
use nanoclaw_core::session_echo::ECHO_CHANNEL_TYPE;
use nanoclaw_core::slash_command::{command_text, slash_command_name, without_bot_suffix};
use nanoclaw_core::timezone::{format_local_time, normalize_stored_timezone};
use std::sync::LazyLock;

/// ts: container/agent-runner/src/formatter.ts#{SESSION_ECHO_CHANNEL,isSessionEcho}
///
/// A copy of something from another of the agent group's sessions. It is ambient context
/// only: it never decides where a reply goes and never counts as a command.
pub fn is_session_echo(message: &InboundRecord) -> bool {
    message.channel_type.as_deref() == Some(ECHO_CHANNEL_TYPE)
}

/// ts: container/agent-runner/src/formatter.ts#FAILURE_NOTICE_FIELD
///
/// Content flag the runner sets on its own failure notices. The host passes agent-to-agent
/// content through unchanged, so the flag reaches the receiving agent and a failure there
/// sends no notice back (never answer an error with an error).
pub const FAILURE_NOTICE_FIELD: &str = "failureNotice";

/// ts: container/agent-runner/src/formatter.ts#GENERIC_FAILURE_NOTICE
///
/// Notice text when the provider gave no error of its own.
pub const GENERIC_FAILURE_NOTICE: &str = "Sorry, something went wrong and I couldn't answer. Whoever runs this NanoClaw can look into it using the logs: https://docs.nanoclaw.dev/operate/troubleshooting#start-here";

/// ts: container/agent-runner/src/formatter.ts#isFailureNotice
pub fn is_failure_notice(message: &InboundRecord) -> bool {
    json::parse(&message.content).is_ok_and(|content| content.get(FAILURE_NOTICE_FIELD) == Some(&Value::Bool(true)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandCategory {
    /// Admin only; the host router checks who sent it.
    Admin,
    /// Dropped without a word.
    Filtered,
    /// Goes to the agent as it is, with no XML around it.
    Passthrough,
    /// Not a command.
    None,
}

/// Commands the runner itself handles, whatever provider is active.
const RUNNER_ADMIN_COMMANDS: [&str; 2] = ["/clear", "/upload-trace"];

#[derive(Clone, Debug, PartialEq)]
pub struct CommandInfo {
    pub category: CommandCategory,
    /// Such as `/clear`.
    pub command: String,
    /// The full text; a command's `@botname` suffix is dropped.
    pub text: String,
    pub sender_id: Option<String>,
}

/// ts: container/agent-runner/src/formatter.ts#categorizeMessage
///
/// `commands` are the active provider's own.
pub fn categorize(message: &InboundRecord, commands: &Commands) -> CommandInfo {
    let text = command_text(&message.content);
    let sender_id = sender_id(message);
    // A copied "/clear" must never execute here. Nor may a failure notice whose error text
    // happens to start with a slash.
    let command = if is_session_echo(message) || is_failure_notice(message) { None } else { slash_command_name(&text) };
    let Some(command) = command else {
        return CommandInfo { category: CommandCategory::None, command: String::new(), text, sender_id };
    };
    let named = |list: &[&str]| list.contains(&command.as_str());
    let category = if named(&RUNNER_ADMIN_COMMANDS) || named(commands.native_admin) {
        CommandCategory::Admin
    } else if named(commands.native_filtered) {
        CommandCategory::Filtered
    } else {
        CommandCategory::Passthrough
    };
    CommandInfo { category, command, text: without_bot_suffix(&text), sender_id }
}

pub fn is_chat(message: &InboundRecord) -> bool {
    matches!(message.kind, InboundKind::Chat | InboundKind::ChatSdk)
}

/// ts: container/agent-runner/src/formatter.ts#isClearCommand
///
/// The exact name, never a prefix: the host only checks for an admin on `/clear`.
pub fn is_clear_command(message: &InboundRecord) -> bool {
    !is_session_echo(message)
        && !is_failure_notice(message)
        && slash_command_name(&command_text(&message.content)).as_deref() == Some("/clear")
}

/// ts: container/agent-runner/src/formatter.ts#isRunnerCommand
///
/// True for any chat that needs a query of its own: `/clear`, and the slash commands the
/// provider can only run when they are a query's first input.
pub fn is_runner_command(message: &InboundRecord, commands: &Commands) -> bool {
    is_chat(message)
        && matches!(categorize(message, commands).category, CommandCategory::Admin | CommandCategory::Passthrough)
}

/// `<channel_type>:<raw>`, the form user ids have. An id with a colon already has it.
fn sender_id(message: &InboundRecord) -> Option<String> {
    let content = parse_content(&message.content);
    let raw = [&content["senderId"], &content["author"]["userId"]].into_iter().find(|id| truthy(id)).map(to_text)?;
    match message.channel_type.as_deref().filter(|channel| !channel.is_empty()) {
        Some(channel) if !raw.contains(':') => Some(format!("{channel}:{raw}")),
        _ => Some(raw),
    }
}

/// Where the replies of a turn go.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Routing {
    pub route: Route,
    /// The batch is a task run: only an explicitly addressed tool delivers, `<message to>`
    /// blocks in the final text are inert, and that text goes to the task's run log.
    pub task_run: bool,
    /// Every row that woke this turn is a failure notice.
    pub failure_notice_wake: bool,
}

/// ts: container/agent-runner/src/formatter.ts#extractRouting
///
/// Replies go where the turn was woken: the first message that woke it decides. Context
/// rides along but never routes, nor does a copy from another session. A failure notice
/// yields to a real message, so a failure answers the requester and not the agent that
/// failed. When nothing woke the turn, the first row that is no copy decides.
pub fn extract_routing(messages: &[InboundRecord]) -> Routing {
    let own = || messages.iter().filter(|m| !is_session_echo(m));
    let waking = || own().filter(|m| m.trigger);
    let first = waking().find(|m| !is_failure_notice(m)).or(waking().next()).or(own().next()).or(messages.first());
    let is_task = |m: &InboundRecord| m.kind == InboundKind::Task;
    Routing {
        route: first.map_or_else(Route::default, |m| Route {
            in_reply_to: Some(m.id.clone()),
            channel_type: m.channel_type.clone(),
            platform_id: m.platform_id.clone(),
            thread_id: m.thread_id.clone(),
        }),
        task_run: messages.iter().any(is_task) && messages.iter().all(|m| is_task(m) || is_session_echo(m)),
        failure_notice_wake: waking().next().is_some() && waking().all(is_failure_notice),
    }
}

/// ts: container/agent-runner/src/formatter.ts#formatMessages
///
/// The prompt for a batch. Platform ids stay out of it: the agent sees names only.
pub fn format_messages<'a>(
    messages: impl IntoIterator<Item = &'a InboundRecord>,
    mailbox: &Mailbox,
    clock: &Clock,
) -> Result<String> {
    let format = Formatter { mailbox, clock };
    let header = format!("<context timezone=\"{}\" />\n", escape_xml(clock.label()));
    let (mut chat, mut tasks, mut webhooks, mut system) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for message in messages {
        match message.kind {
            InboundKind::Chat | InboundKind::ChatSdk => chat.push(format.chat(message)?),
            InboundKind::Task => tasks.push(format.task(message)?),
            InboundKind::Webhook => webhooks.push(format.webhook(message)?),
            InboundKind::System => system.push(format.system(message)?),
        }
    }
    // Chat messages follow each other with nothing around them. An outer <messages> element
    // made the Agent SDK answer with a synthetic "No response requested." (#2555).
    let chat = (!chat.is_empty()).then(|| chat.join("\n"));
    let parts: Vec<String> = chat.into_iter().chain(tasks).chain(webhooks).chain(system).collect();
    Ok(header + &parts.join("\n\n"))
}

struct Formatter<'a> {
    mailbox: &'a Mailbox,
    clock: &'a Clock,
}

/// The first value JavaScript would not skip in `a || b || fallback`.
fn first_text<'a>(values: impl IntoIterator<Item = &'a Value>, fallback: &str) -> String {
    values.into_iter().find(|value| truthy(value)).map_or_else(|| fallback.into(), to_text)
}

impl Formatter<'_> {
    fn chat(&self, message: &InboundRecord) -> Result<String> {
        let content = parse_content(&message.content);
        if is_session_echo(message) {
            return Ok(self.echo(message, &content));
        }
        let author = &content["author"];
        let sender = first_text([&content["sender"], &author["fullName"], &author["userName"]], "Unknown");
        let text = first_text([&content["text"]], "");
        let id = message.sequence.map_or_else(String::new, |seq| format!(" id=\"{seq}\""));
        let reply_id = &content["replyTo"]["id"];
        let reply_to =
            if truthy(reply_id) { format!(" reply_to=\"{}\"", escape_xml(&to_text(reply_id))) } else { String::new() };
        Ok(format!(
            "<message{id}{} sender=\"{}\" time=\"{}\"{reply_to}>{}{}{}{}{}</message>",
            self.origin(message)?,
            escape_xml(&sender),
            escape_xml(&self.clock.time(&message.timestamp)),
            quoted_reply(&content["replyTo"]),
            escape_xml(&text),
            links(&content["links"], &text),
            attachments(&content["attachments"]),
            app_context(&content["app_context"]),
        ))
    }

    /// A copy from another session has no id: it cannot be answered. The host wrote `from`
    /// and has already cut the text.
    fn echo(&self, message: &InboundRecord, content: &Value) -> String {
        if let Some(block) = self.context_block(&content["block"], &message.timestamp) {
            return block;
        }
        let echo = &content["echo"];
        // The host marks the agent's own post with `self`.
        let sender = if truthy(&content["self"]) { "you".into() } else { first_text([&content["sender"]], "Unknown") };
        let time = self.clock.stamp(date::parse(&message.timestamp));
        let text = escape_xml(&first_text([&content["text"]], ""));
        let attributes = format!("sender=\"{}\" time=\"{}\"", escape_xml(&sender), escape_xml(&time));
        // Timeline rows are this conversation's own history, which the thread continues from.
        // Everything else is ambient, and must not be acted on.
        let tag = match echo["surface"].as_str() {
            Some("dm-timeline") => "dm-history",
            Some("channel-timeline") => "channel-history",
            _ => {
                let label = first_text([&echo["label"]], "another conversation");
                return format!(
                    "<cross-session-context from=\"{}\" {attributes}>{text}</cross-session-context>",
                    escape_xml(&label)
                );
            }
        };
        format!("<{tag} {attributes}>{text}</{tag}>")
    }

    /// One row, many lines, written by the host. `about` says what the block holds, so no
    /// block needs a branch of its own here.
    fn context_block(&self, block: &Value, fallback_time: &str) -> Option<String> {
        // Nothing that could close or open other markup.
        static TAG: LazyLock<Regex> = LazyLock::new(|| literal("^[a-z][a-z-]{0,39}$", ""));
        let tag = block["tag"].as_str().filter(|tag| test(&TAG, tag))?;
        let lines = block["lines"].as_array()?.iter().map(|line| {
            let sender = if truthy(&line["self"]) { "you".into() } else { first_text([&line["sender"]], "Unknown") };
            let time = line["time"].as_str().unwrap_or(fallback_time);
            let text = if line["text"].is_null() { String::new() } else { to_text(&line["text"]) };
            format!(
                "<line sender=\"{}\" time=\"{}\">{}</line>",
                escape_xml(&sender),
                escape_xml(&self.clock.stamp(date::parse(time))),
                escape_xml(&text)
            )
        });
        let about = escape_xml(block["about"].as_str().unwrap_or(""));
        Some(format!("<{tag} about=\"{about}\">\n{}\n</{tag}>", lines.collect::<Vec<_>>().join("\n")))
    }

    /// ` from="name"`, so the agent always knows where a message came from.
    fn origin(&self, message: &InboundRecord) -> Result<String> {
        let (channel, platform) = (message.channel_type.as_deref(), message.platform_id.as_deref());
        if let Some(destination) = find_by_routing(self.mailbox, channel, platform)? {
            return Ok(format!(" from=\"{}\"", escape_xml(&destination.name)));
        }
        let (channel, platform) = (channel.unwrap_or(""), platform.unwrap_or(""));
        if channel.is_empty() && platform.is_empty() {
            return Ok(String::new());
        }
        Ok(format!(" from=\"unknown:{}:{}\"", escape_xml(channel), escape_xml(platform)))
    }

    fn task(&self, message: &InboundRecord) -> Result<String> {
        let content = parse_content(&message.content);
        let pinned = content["scheduleTimezone"].as_str().and_then(normalize_stored_timezone);
        let timezone = pinned.as_deref().unwrap_or(&self.clock.timezone);
        let zone = pinned.as_deref().map_or_else(String::new, |tz| format!(" timezone=\"{}\"", escape_xml(tz)));
        let due = format_local_time(message.process_after.as_ref().unwrap_or(&message.timestamp), timezone);
        let mut body = String::new();
        if truthy(&content["scriptOutput"]) {
            body = format!("Script output:\n{}\n\n", for_block(&content["scriptOutput"], 2));
        }
        // Only '<' can close the block. Prompts often hold shell commands and URLs, so '&',
        // '>' and '"' must reach the agent unchanged.
        let prompt = strip_legacy_task_contract(&first_text([&content["prompt"]], "")).replace('<', "&lt;");
        Ok(format!(
            "<task{}{zone} time=\"{}\" current_time=\"{}\">{body}Instructions:\n{prompt}</task>",
            self.origin(message)?,
            escape_xml(&due),
            escape_xml(&full_date_and_time(date::now(), timezone)),
        ))
    }

    fn webhook(&self, message: &InboundRecord) -> Result<String> {
        let content = parse_content(&message.content);
        let payload = if truthy(&content["payload"]) { &content["payload"] } else { &content };
        Ok(format!(
            "<webhook{} source=\"{}\" event=\"{}\">{}</webhook>",
            self.origin(message)?,
            escape_xml(&first_text([&content["source"]], "unknown")),
            escape_xml(&first_text([&content["event"]], "unknown")),
            for_block(payload, 2),
        ))
    }

    fn system(&self, message: &InboundRecord) -> Result<String> {
        let content = parse_content(&message.content);
        let result = if truthy(&content["result"]) { &content["result"] } else { &Value::Null };
        Ok(format!(
            "<system_response{} action=\"{}\" status=\"{}\">{}</system_response>",
            self.origin(message)?,
            escape_xml(&first_text([&content["action"]], "unknown")),
            escape_xml(&first_text([&content["status"]], "unknown")),
            for_block(result, 0),
        ))
    }
}

/// ts: container/agent-runner/src/formatter.ts#stripLegacyTaskContract
///
/// Older tasks carry a generated delivery contract at the end of their prompt. The system
/// prompt holds it now, so a known one is dropped when the task is read.
pub fn strip_legacy_task_contract(prompt: &str) -> String {
    const MARKERS: [&str; 2] = ["\n\n[A task serves the user two separate ways —", "\n\n[Task delivery contract:"];
    if !string::trim_end(prompt).ends_with(']') {
        return prompt.into();
    }
    match MARKERS.iter().filter_map(|marker| prompt.rfind(marker)).max() {
        Some(at) => string::trim_end(&prompt[..at]).into(),
        None => prompt.into(),
    }
}

/// The quoted original, when both its sender and its text are known.
fn quoted_reply(reply_to: &Value) -> String {
    let (sender, text) = (&reply_to["sender"], &reply_to["text"]);
    if !truthy(sender) || !truthy(text) {
        return String::new();
    }
    format!(
        "\n  <quoted_message from=\"{}\">{}</quoted_message>\n",
        escape_xml(&to_text(sender)),
        escape_xml(&to_text(text))
    )
}

/// What the user was looking at when they sent the message.
fn app_context(context: &Value) -> String {
    let named = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(String::from);
    let entities = context["entities"].as_array().map(Vec::as_slice).unwrap_or_default();
    let items: Vec<String> =
        entities.iter().filter_map(|e| Some(format!("{} {}", named(&e["type"])?, named(&e["id"])?))).collect();
    if items.is_empty() { String::new() } else { format!("\n(viewing: {})", escape_xml(&items.join(", "))) }
}

/// The links the text itself does not show.
fn links(links: &Value, text: &str) -> String {
    let mut urls: Vec<&str> = Vec::new();
    for link in links.as_array().into_iter().flatten() {
        if let Some(url) =
            link["url"].as_str().filter(|url| !url.is_empty() && !text.contains(url) && !urls.contains(url))
        {
            urls.push(url);
        }
    }
    urls.iter().map(|url| format!("\n[link: {}]", escape_xml(url))).collect()
}

fn attachments(attachments: &Value) -> String {
    let line = |a: &Value| {
        let name = escape_xml(&first_text([&a["name"], &a["filename"]], "attachment"));
        let kind = escape_xml(&first_text([&a["type"]], "file"));
        if truthy(&a["localPath"]) {
            let path = escape_xml(&format!("/workspace/{}", to_text(&a["localPath"])));
            return format!("\n[{kind}: {name} — saved to {path}]");
        }
        if truthy(&a["url"]) {
            return format!("\n[{kind}: {name} ({})]", escape_xml(&to_text(&a["url"])));
        }
        format!("\n[{kind}: {name}]")
    };
    attachments.as_array().into_iter().flatten().map(line).collect()
}

fn parse_content(content: &str) -> Value {
    json::parse(content).unwrap_or_else(|_| jsrt::json!({ "text": content }))
}

pub fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// JSON inside a prompt block. '<' only ever occurs inside JSON strings, where `\u003c`
/// means the same, so the payload cannot close its block and stays valid, readable JSON.
fn for_block(value: &Value, spaces: usize) -> String {
    let text = if spaces == 0 { json::stringify(value) } else { json::stringify_pretty(value, spaces) };
    text.replace('<', "\\u003c")
}

/// ts: container/agent-runner/src/formatter.ts#stripInternalTags
///
/// Drop `<internal>` blocks: the agent's scratchpad is not for a channel.
pub fn strip_internal_tags(text: &str) -> String {
    static INTERNAL: LazyLock<Regex> = LazyLock::new(|| literal(r"<internal>[\s\S]*?<\/internal>", "g"));
    string::trim(&INTERNAL.replace_all(text, "")).into()
}

/// ts: container/agent-runner/src/harness-tag-strip.ts#stripHarnessTagArtifacts
///
/// The model occasionally leaks tool syntax such as `</invoke>` at the very end of a message
/// body, and it would reach the user as it is. Only a run of such tags at the END goes, so
/// text that discusses them is never touched.
pub fn strip_harness_tags(text: &str) -> String {
    static TRAILING: LazyLock<Regex> = LazyLock::new(|| {
        literal(r"(?:\s*<\/?(?:parameter|invoke|function_calls|function_results|dispatch)(?:\s[^<>]*)?>)+\s*$", "i")
    });
    TRAILING.replace(text, "").into_owned()
}
