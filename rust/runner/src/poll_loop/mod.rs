//! The loop that turns pending messages into queries.
//!
//! It takes the pending batch, asks the provider, delivers the answer, and marks the batch
//! completed. While a query runs, [`turns`] feeds it the messages that arrive meanwhile.
pub mod delivery;
pub mod nudges;
pub mod turns;

use crate::clock::Clock;
use crate::formatter::{
    CommandCategory, categorize, extract_routing, format_messages, is_chat, is_clear_command, is_session_echo,
};
use crate::mailbox::{Mailbox, draft};
use crate::memory::upkeep::request_upkeep;
use crate::message_id;
use crate::provider::{Commands, Provider, QueryInput};
use crate::session::{self, Route};
use crate::task_script::{Finished, apply_pre_task_scripts};
use crate::upload_trace::{is_upload_trace_command, upload_trace};
use anyhow::Result;
use nanoclaw_core::mailbox::{Commits, InboundRecord, OutboundWrite, ProcessingStatus};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

/// How often to look for messages that no notice came for, such as those that were not due yet.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

fn log(message: &str) {
    eprintln!("[poll-loop] {message}");
}

/// What the loop works with. It lasts as long as the process.
pub struct Runner {
    pub mailbox: Rc<Mailbox>,
    /// Tells when the host has written to the mailbox.
    pub commits: Commits,
    pub provider: Rc<dyn Provider>,
    /// Keys the stored continuation.
    pub provider_name: &'static str,
    /// How many messages go into one prompt.
    pub batch_limit: f64,
    pub clock: Clock,
    pub cwd: PathBuf,
    pub instructions: Option<String>,
    pub finished_scripts: Rc<Finished>,
}

/// A chat message of our own on `route`.
pub(crate) fn reply(route: &Route, content: &jsrt::Value) -> OutboundWrite {
    OutboundWrite {
        in_reply_to: Some(route.in_reply_to.clone()),
        platform_id: Some(route.platform_id.clone()),
        channel_type: Some(route.channel_type.clone()),
        thread_id: Some(route.thread_id.clone()),
        ..draft(message_id(), "chat", content)
    }
}

fn joined<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    ids.into_iter().collect::<Vec<_>>().join(", ")
}

fn is_upload_trace(message: &InboundRecord) -> bool {
    // A copy from another session is context, never a command.
    is_chat(message) && !is_session_echo(message) && is_upload_trace_command(message)
}

fn is_command(message: &InboundRecord) -> bool {
    is_chat(message) && is_clear_command(message) || is_upload_trace(message)
}

/// ts: container/agent-runner/src/poll-loop.ts#runPollLoop
///
/// Returns only on an error that a new container has to recover from.
pub async fn run(runner: &Runner) -> Result<()> {
    let mailbox = &runner.mailbox;
    let mut continuation = resume(runner)?;
    // Left behind by a container that was killed: its claims, so this one processes those
    // messages, and the route it was answering on.
    mailbox.clear_stale_claims()?;
    session::clear_reply_route(mailbox)?;

    let mut polls = 0_u64;
    loop {
        // System messages answer MCP tools, which read them themselves.
        let mut messages = mailbox.pending_messages(runner.batch_limit, polls == 0)?;
        messages.retain(|m| !is_system(m));
        polls += 1;
        if polls.is_multiple_of(30) {
            log(&format!("Poll heartbeat ({polls} iterations, {} pending)", messages.len()));
        }
        // Rows that only add context never wake the agent. They stay pending and go along with
        // the next message that does.
        if !messages.iter().any(|m| m.trigger) {
            let _ = tokio::time::timeout(POLL_INTERVAL, runner.commits.next()).await;
            continue;
        }
        // Nor does a command answer them.
        if !messages.iter().any(|m| m.trigger && !is_command(m)) {
            messages.retain(is_command);
        }
        process(runner, messages, &mut continuation).await?;
    }
}

fn is_system(message: &InboundRecord) -> bool {
    message.kind == nanoclaw_core::mailbox::InboundKind::System
}

/// The conversation an earlier container left, unless it is too large to load in time.
fn resume(runner: &Runner) -> Result<Option<String>> {
    let Some(continuation) = session::migrate_legacy_continuation(&runner.mailbox, runner.provider_name)? else {
        return Ok(None);
    };
    if let Some(reason) = runner.provider.rotate(&continuation) {
        log(&format!("Rotating session — {reason}; starting fresh"));
        session::clear_continuation(&runner.mailbox, runner.provider_name)?;
        return Ok(None);
    }
    log(&format!("Resuming agent session {continuation}"));
    Ok(Some(continuation))
}

async fn process(runner: &Runner, batch: Vec<InboundRecord>, continuation: &mut Option<String>) -> Result<()> {
    let mailbox = &runner.mailbox;
    let total = batch.len();
    mailbox.mark(batch.iter().map(|m| &m.id), ProcessingStatus::Processing)?;

    let (commands, messages): (Vec<_>, Vec<_>) = batch.into_iter().partition(is_command);
    for command in &commands {
        let text = if is_clear_command(command) {
            log("Clearing session (resetting continuation)");
            *continuation = None;
            session::clear_continuation(mailbox, runner.provider_name)?;
            "Session cleared.".into()
        } else {
            log("Uploading session trace to Hugging Face");
            upload_trace(runner.provider.as_ref())
        };
        // Each in its own thread. One route for the batch would put the reply, or the answer to
        // the rest of the batch, in another one.
        let route = extract_routing(std::slice::from_ref(command)).route;
        let answer = OutboundWrite { in_reply_to: None, ..reply(&route, &jsrt::json!({ "text": text })) };
        mailbox.write_message_out(&answer)?;
    }
    mailbox.mark(commands.iter().map(|m| &m.id), ProcessingStatus::Completed)?;
    if messages.is_empty() {
        log(&format!("All {total} message(s) were commands, skipping query"));
        return Ok(());
    }

    let count = messages.len();
    let messages = run_scripts(mailbox, &runner.finished_scripts, messages, "task(s)").await?;
    if messages.is_empty() {
        log(&format!("All {count} non-command message(s) gated by script, skipping query"));
        return Ok(());
    }
    // From the messages the turn answers: a command, or a task its script skipped, never
    // sets the thread.
    let routing = extract_routing(&messages);
    let prompt = prompt(runner, &messages)?;
    let mut kinds: Vec<&str> = messages.iter().map(|m| m.kind.as_str()).collect();
    let mut seen = std::collections::HashSet::new();
    kinds.retain(|kind| seen.insert(*kind));
    log(&format!("Processing {} message(s), kinds: {}", messages.len(), kinds.join(",")));

    let query = runner.provider.query(QueryInput {
        prompt: prompt.clone(),
        continuation: continuation.clone(),
        cwd: runner.cwd.clone(),
        instructions: runner.instructions.clone(),
    });
    let ids: Vec<String> = messages.into_iter().map(|m| m.id).collect();
    // The MCP tools thread their replies by this.
    session::set_reply_route(mailbox, &routing.route)?;
    let result = turns::process_query(runner, query, routing, ids.clone(), prompt, continuation.clone(), || {
        request_upkeep(&runner.cwd, runner.provider.traits().memory_budget)
    })
    .await;
    session::clear_reply_route(mailbox)?;

    match result {
        Ok(Some(new)) if continuation.as_ref() != Some(&new) => {
            session::set_continuation(mailbox, runner.provider_name, &new)?;
            *continuation = Some(new);
        }
        Ok(_) => {}
        Err(error) => {
            log(&format!("Query error: {error:#}"));
            // The query stored its session when it started. Going on from an older one would
            // bring back a chat that a fresh start has left behind.
            if let Some(stored) = session::continuation(mailbox, runner.provider_name)? {
                *continuation = Some(stored);
            }
            if let Some(stale) = continuation.take_if(|_| runner.provider.is_session_invalid(&error)) {
                log(&format!("Stale session detected ({stale}) — clearing for next retry"));
                session::clear_continuation(mailbox, runner.provider_name)?;
            }
            log(&format!("Errored batch will be acked completed — {} message(s), no redelivery", ids.len()));
        }
    }
    // Also when the stream ended without a result.
    mailbox.mark(&ids, ProcessingStatus::Completed)?;
    log(&format!("Completed {total} message(s)"));
    Ok(())
}

/// Run the scripts of the tasks among these messages. A script can say that its task need not
/// wake the agent; that task is dropped, and the other messages stay.
async fn run_scripts(
    mailbox: &Mailbox,
    finished: &Finished,
    messages: Vec<InboundRecord>,
    what: &str,
) -> Result<Vec<InboundRecord>> {
    let (keep, skipped) = apply_pre_task_scripts(messages, finished).await;
    if !skipped.is_empty() {
        mailbox.mark_script_skipped(&skipped)?;
        let ids = joined(skipped.iter().map(|(id, _)| id.as_str()));
        log(&format!("Pre-task script skipped {} {what}: {ids}", skipped.len()));
    }
    Ok(keep)
}

/// A provider that runs slash commands gets them as they were typed, everything else as XML.
fn prompt(runner: &Runner, messages: &[InboundRecord]) -> Result<String> {
    let commands: &Commands = &runner.provider.traits().commands;
    let mut parts = Vec::new();
    let mut plain: Vec<&InboundRecord> = Vec::new();
    for message in messages {
        if commands.native && is_chat(message) {
            let info = categorize(message, commands);
            if matches!(info.category, CommandCategory::Passthrough | CommandCategory::Admin) {
                if !plain.is_empty() {
                    parts.push(format_messages(plain.drain(..), &runner.mailbox, &runner.clock)?);
                }
                parts.push(info.text);
                continue;
            }
        }
        plain.push(message);
    }
    if !plain.is_empty() {
        parts.push(format_messages(plain, &runner.mailbox, &runner.clock)?);
    }
    Ok(parts.join("\n\n"))
}
