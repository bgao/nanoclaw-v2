//! Takes the `<message to="name">` blocks out of what the agent writes, and sends them.
//!
//! Text outside a block is scratchpad: logged, never sent. What was sent is known from the
//! outbound rows, so nothing here keeps a record of its own.
use super::{log, reply};
use crate::destinations::{address, is_agent};
use crate::formatter::{FAILURE_NOTICE_FIELD, Routing, strip_harness_tags, strip_internal_tags};
use crate::mailbox::{Mailbox, draft};
use crate::message_id;
use crate::session::destination_thread;
use anyhow::Result;
use jsrt::regex::{Regex, literal, replace_all};
use jsrt::{json, string};
use nanoclaw_core::mailbox::{DestinationRecord, OutboundRecord, OutboundWrite};
use std::sync::LazyLock;

static MESSAGE: LazyLock<Regex> = LazyLock::new(|| literal(r#"<message\s+to="([^"]+)"\s*>([\s\S]*?)<\/message>"#, "g"));
/// Wider than what [`strip_internal_tags`] drops: with attributes, and in any case. A draft
/// quoted inside one is never sent.
static INTERNAL_SPAN: LazyLock<Regex> = LazyLock::new(|| literal(r"<internal\b[\s\S]*?<\/internal>", "gi"));

/// Outbound rows by sequence number: after `after`, up to and including `upto`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub after: i64,
    pub upto: i64,
}

impl Window {
    pub fn since(after: i64) -> Self {
        Self { after, upto: i64::MAX }
    }
    fn holds(self, row: &OutboundRecord) -> bool {
        let sequence = row.sequence.unwrap_or(0);
        sequence > self.after && sequence <= self.upto
    }
}

/// The newest outbound sequence number, 0 when there is none.
pub fn newest_sequence(mailbox: &Mailbox) -> Result<i64> {
    Ok(mailbox.messages_out()?.iter().filter_map(|row| row.sequence).max().unwrap_or(0).max(0))
}

fn rows(mailbox: &Mailbox, window: Window) -> Vec<OutboundRecord> {
    match mailbox.messages_out() {
        Ok(mut rows) => {
            rows.retain(|row| window.holds(row));
            rows
        }
        Err(error) => {
            // The callers then nudge or deliver, and the write shows what is broken.
            log(&format!("Outbound lookup failed: {error}"));
            Vec::new()
        }
    }
}

/// Everything sent to a chat: by blocks, by tools, and failure notices.
pub fn chat_rows(mailbox: &Mailbox, window: Window) -> Vec<OutboundRecord> {
    let mut rows = rows(mailbox, window);
    rows.retain(|row| row.kind == "chat");
    rows
}

/// Whether a send to `channel`/`platform` is the reply this turn owes. One to another agent
/// may be delegation, so text after it still gets the nudge, except when that agent's message
/// woke the turn.
fn is_reply(channel: Option<&str>, platform: Option<&str>, routing: &Routing) -> bool {
    channel != Some("agent")
        || routing.route.channel_type.as_deref() == Some("agent") && routing.route.platform_id.as_deref() == platform
}

/// Whether a reply was sent since, by any means: text, files, reactions, cards or questions.
pub fn has_replied(mailbox: &Mailbox, after: i64, routing: &Routing) -> bool {
    rows(mailbox, Window::since(after)).iter().any(|row| {
        matches!(row.kind.as_str(), "chat" | "chat-sdk")
            && is_reply(row.channel_type.as_deref(), row.platform_id.as_deref(), routing)
    })
}

fn is_to(row: &OutboundRecord, destination: &DestinationRecord) -> bool {
    let (channel, platform) = address(destination);
    row.channel_type.as_deref() == Some(channel) && row.platform_id.as_deref() == Some(platform)
}

/// Whether a block with exactly this body has been sent.
fn was_written(mailbox: &Mailbox, to: &DestinationRecord, body: &str, window: Window) -> bool {
    let content = json::stringify(&jsrt::json!({ "text": body }));
    window.upto > window.after && chat_rows(mailbox, window).iter().any(|row| is_to(row, to) && row.content == content)
}

/// Whether the nudged turn sent this body, as a block or with a tool. A tool send keeps the
/// white space that a block loses.
fn was_sent_before_nudge(mailbox: &Mailbox, to: &DestinationRecord, body: &str, window: Option<Window>) -> bool {
    let Some(window) = window else { return false };
    chat_rows(mailbox, window).iter().filter(|row| is_to(row, to)).any(|row| {
        json::parse(&row.content).is_ok_and(|content| {
            content.get("operation").is_none() && content["text"].as_str().map(string::trim) == Some(body)
        })
    })
}

fn send(mailbox: &Mailbox, to: &DestinationRecord, body: &str, routing: &Routing) -> Result<()> {
    let (channel, platform) = address(to);
    // In a session that several channels share, each has its own thread.
    let (thread, answers) = destination_thread(mailbox, channel, platform, Some(&routing.route)).unwrap_or_default();
    mailbox.write_message_out(&OutboundWrite {
        in_reply_to: Some(answers.or_else(|| routing.route.in_reply_to.clone())),
        platform_id: Some(Some(platform.into())),
        channel_type: Some(Some(channel.into())),
        thread_id: Some(thread),
        ..draft(message_id(), "chat", &jsrt::json!({ "text": body }))
    })?;
    Ok(())
}

/// Tell a chat that its request failed. `text` is made for the user.
pub fn send_failure_notice(mailbox: &Mailbox, routing: &Routing, text: &str) -> Result<()> {
    log("Error result notice — delivering to channel");
    let content = jsrt::json!({ "text": strip_harness_tags(text), FAILURE_NOTICE_FIELD: true });
    mailbox.write_message_out(&reply(&routing.route, &content))?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scan {
    pub delivered: usize,
    /// Of those, the ones that count as the reply.
    pub replied: usize,
    /// What has to wait for the next piece of text.
    pub tail: String,
}

/// ts: container/agent-runner/src/poll-loop.ts#deliverMidTurnBlocks
///
/// Send the complete blocks in a piece of text that streamed. `carry` is the tail of the
/// piece before, so a block that is opened in one and closed in another is sent once, when it
/// closes. The settled part is read exactly once. In a task run only tools send.
///
/// `turn_start` is the newest sequence number when the turn began. After a tool call the model
/// often writes a block it has already sent again; one that an earlier piece of this turn sent
/// is skipped. The same block twice in one piece, or again in a later turn, is meant.
pub fn deliver_streamed(
    mailbox: &Mailbox,
    text: &str,
    routing: &Routing,
    turn_start: Option<i64>,
    carry: &str,
    nudged: Option<Window>,
) -> Result<Scan> {
    if routing.task_run {
        return Ok(Scan::default());
    }
    let input = format!("{carry}{text}");
    let (settled, tail) = input.split_at(unresolved_tail_start(&input));
    if !tail.is_empty() && carry != tail {
        log(&format!("Mid-turn scan: carrying {}-char unresolved tail to the next segment", string::len(tail)));
    }
    let mut scan = Scan { tail: tail.into(), ..Scan::default() };
    let earlier = turn_start.map(|after| anyhow::Ok(Window { after, upto: newest_sequence(mailbox)? })).transpose()?;
    for (name, body) in blocks(&INTERNAL_SPAN.replace_all(settled, "")) {
        // The result reports a name nobody has, and lets the nudge decide.
        let Some(to) = mailbox.destination_by_name(&name)? else { continue };
        if body.is_empty() {
            log(&format!(r#"Mid-turn <message to="{name}"> empty after sanitization — skipped"#));
            continue;
        }
        if earlier.is_some_and(|earlier| was_written(mailbox, &to, &body, earlier)) {
            log(&format!(
                r#"Mid-turn <message to="{name}"> is a verbatim repeat of a message already sent this turn — skipped"#
            ));
            continue;
        }
        if was_sent_before_nudge(mailbox, &to, &body, nudged) {
            log(&format!(r#"Mid-turn <message to="{name}"> repeats a message the nudged turn already sent — skipped"#));
            continue;
        }
        send(mailbox, &to, &body, routing)?;
        scan.delivered += 1;
        scan.replied += usize::from(counts_as_reply(&to, routing));
        log(&format!(r#"Mid-turn delivery: <message to="{name}"> ({} chars)"#, string::len(&body)));
    }
    Ok(scan)
}

fn counts_as_reply(to: &DestinationRecord, routing: &Routing) -> bool {
    let (channel, platform) = address(to);
    !is_agent(to) || is_reply(Some(channel), Some(platform), routing)
}

/// The name and the text to send of each block.
fn blocks(text: &str) -> Vec<(String, String)> {
    let blocks = MESSAGE.captures_iter(text).map_while(Result::ok);
    blocks.map(|block| (block[1].into(), strip_harness_tags(string::trim(&block[2])))).collect()
}

/// ts: container/agent-runner/src/poll-loop.ts#unresolvedTailStart
///
/// Where the part starts that must wait for more text: the earliest of
/// - an `<internal` that is not closed. A draft quoted inside must not be sent;
/// - a `<message` that is not closed, after the last `</message>`;
/// - the beginning of either tag at the very end, cut off in the middle.
///
/// The length of the text when nothing has to wait.
pub fn unresolved_tail_start(input: &str) -> usize {
    const CLOSE: &str = "</message>";
    static OPEN_INTERNAL: LazyLock<Regex> = LazyLock::new(|| literal(r"<internal\b", "i"));
    static OPEN_MESSAGE: LazyLock<Regex> = LazyLock::new(|| literal(r"<message\b", ""));
    // A tag inside a closed span is no reason to wait. Blanked, so positions stay the same.
    let masked = replace_all(&INTERNAL_SPAN, input, |span| " ".repeat(span[0].len()));
    let find = |re: &Regex, from: usize| re.find(&masked[from..]).ok().flatten().map(|found| from + found.start());
    let after_blocks = masked.rfind(CLOSE).map_or(0, |at| at + CLOSE.len());
    let open = find(&OPEN_INTERNAL, 0).into_iter().chain(find(&OPEN_MESSAGE, after_blocks)).min();
    open.unwrap_or_else(|| cut_off_tag(&masked).unwrap_or(input.len()))
}

fn cut_off_tag(text: &str) -> Option<usize> {
    // Neither tag has a second '<'.
    let start = text.rfind('<')?;
    let end = &text[start..];
    let is_internal = "<internal".len() > end.len()
        && "<internal".is_char_boundary(end.len())
        && "<internal"[..end.len()].eq_ignore_ascii_case(end);
    ("<message".starts_with(end) && end != "<message" || is_internal).then_some(start)
}

/// A `<message>` block that a task run left in its final text.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskBlock {
    pub to: String,
    pub body: String,
}

/// The turn that a result closes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Closing {
    /// Blocks already delivered from streamed text, and those of them that are the reply.
    pub delivered: usize,
    pub replied: usize,
    pub nudged: Option<Window>,
    /// Set for a provider whose blocks are delivered as they stream: the newest sequence
    /// number when the turn began. The result then sends nothing. A block in it that did not
    /// go out counts as undelivered, and the model is asked to send it again.
    pub streamed_since: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dispatched {
    pub sent: usize,
    /// Something in the result was meant for the user and did not get there.
    pub has_unwrapped: bool,
    pub task_blocks: Vec<TaskBlock>,
    pub undelivered: String,
}

/// ts: container/agent-runner/src/poll-loop.ts#dispatchResultText
///
/// Read the final text of a turn: send its blocks, unless they were sent as they streamed, and
/// tell whether the turn left anything undelivered.
pub fn dispatch_result(mailbox: &Mailbox, text: &str, routing: &Routing, turn: Closing) -> Result<Dispatched> {
    let text = INTERNAL_SPAN.replace_all(text, "");
    let (mut sent, mut replied) = (turn.delivered, turn.replied);
    // Always nudged for, even when another block went out.
    let mut missed = false;
    let mut task_blocks = Vec::new();
    let mut scratchpad = String::new();
    let mut last = 0;
    for block in MESSAGE.captures_iter(text.as_ref()).map_while(Result::ok) {
        let whole = block.get(0).map_or(last..last, |whole| whole.range());
        scratchpad += &text[last..whole.start];
        last = whole.end;
        let name = &block[1];
        let body = strip_harness_tags(string::trim(&block[2]));

        if routing.task_run {
            // It repeats a tool send, or goes down the wrong path.
            log(&format!(
                r#"Task run: <message to="{name}"> block not delivered — task sessions send only via explicit tools"#
            ));
            scratchpad +=
                &format!(r#"[not delivered — task sessions send only via the send_message tool; to="{name}"] {body}"#);
            task_blocks.push(TaskBlock { to: name.into(), body });
            continue;
        }
        let Some(to) = mailbox.destination_by_name(name)? else {
            log(&format!(r#"Unknown destination in <message to="{name}">, dropping block"#));
            scratchpad += &format!(r#"[dropped: unknown destination "{name}"] {body}"#);
            missed = true;
            continue;
        };
        if body.is_empty() {
            log(&format!(r#"Empty <message to="{name}"> body after sanitization — not delivered"#));
            scratchpad += &format!(r#"[not delivered — empty after sanitization; to="{name}"]"#);
            continue;
        }
        let is_repeat = was_sent_before_nudge(mailbox, &to, &body, turn.nudged);
        if let Some(turn_start) = turn.streamed_since {
            if is_repeat || was_written(mailbox, &to, &body, Window::since(turn_start)) {
                log(&format!(
                    r#"<message to="{name}"> in final result after a same-turn delivery — repeat, result door does not send"#
                ));
            } else {
                log(&format!(
                    r#"<message to="{name}"> in final result was not delivered this turn — nudging for a mid-turn resend"#
                ));
                scratchpad += &format!(r#"[not delivered — the result door does not send; to="{name}"] {body}"#);
                missed = true;
            }
            continue;
        }
        if is_repeat {
            log(&format!(r#"<message to="{name}"> repeats a message the nudged turn already sent — not sent again"#));
            continue;
        }
        send(mailbox, &to, &body, routing)?;
        sent += 1;
        replied += usize::from(counts_as_reply(&to, routing));
    }
    scratchpad += &text[last..];

    let undelivered = strip_internal_tags(&scratchpad);
    if !undelivered.is_empty() {
        let more = if string::len(&undelivered) > 500 { "…" } else { "" };
        log(&format!("[scratchpad] {}{more}", string::head(&undelivered, 500)));
    }
    // Plain text is how a task run normally ends: it goes into the run log.
    let has_unwrapped = !routing.task_run && (missed || replied == 0 && !undelivered.is_empty());
    if has_unwrapped {
        log(match replied {
            0 => r#"WARNING: agent output had no <message to="..."> blocks — nothing was sent"#,
            _ => r#"WARNING: a <message to="..."> block in the final text was not delivered"#,
        });
    }
    Ok(Dispatched { sent, has_unwrapped, task_blocks, undelivered })
}

/// ts: container/agent-runner/src/poll-loop.ts#autoAppendTaskLog
///
/// The final text of a task run becomes its entry in `tasks/<id>.md`. The host writes it.
pub fn append_task_log(mailbox: &Mailbox, text: &str) -> Result<()> {
    static SPACE: LazyLock<Regex> = LazyLock::new(|| literal(r"\s+", "g"));
    // The text of a block belongs in the log, its XML does not.
    let prose =
        replace_all(&MESSAGE, text, |block| format!("[undelivered → {}] {}", &block[1], string::trim(&block[2])));
    let prose = strip_internal_tags(&prose);
    let line = SPACE.replace_all(&prose, " ");
    let line = string::head(string::trim(&line), 500);
    if line.is_empty() {
        return Ok(());
    }
    mailbox.write_message_out(&draft(message_id(), "task_log", &jsrt::json!({ "text": line })))?;
    log("Task run log auto-appended from final text");
    Ok(())
}
