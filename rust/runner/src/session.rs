//! What this session keeps between turns, and where its replies go.
use crate::mailbox::Mailbox;
use anyhow::Result;
use jsrt::{Value, json};

const LEGACY_KEY: &str = "sdk_session_id";
const REPLY_ROUTE_KEY: &str = "current_reply_route";
const TASK_THREAD_PREFIX: &str = "system:tasks:";

/// Continuations are private to a provider, so each has its own. Switching providers and
/// back resumes the conversation that was left.
fn continuation_key(provider: &str) -> String {
    format!("continuation:{}", provider.to_lowercase())
}

/// ts: container/agent-runner/src/db/session-state.ts#migrateLegacyContinuation
///
/// The continuation to start with. An old session file may hold one under a key that names
/// no provider: the provider that runs now takes it over unless it has one of its own. The
/// old row always goes, so a later provider never reads it through the wrong lens.
pub fn migrate_legacy_continuation(mailbox: &Mailbox, provider: &str) -> Result<Option<String>> {
    let legacy = mailbox.state(LEGACY_KEY)?;
    let current = continuation(mailbox, provider)?;
    let Some(legacy) = legacy else { return Ok(current) };
    mailbox.delete_state(LEGACY_KEY)?;
    if current.is_some() {
        return Ok(current);
    }
    set_continuation(mailbox, provider, &legacy.value)?;
    Ok(Some(legacy.value))
}

/// ts: container/agent-runner/src/db/session-state.ts#getContinuation
pub fn continuation(mailbox: &Mailbox, provider: &str) -> Result<Option<String>> {
    Ok(mailbox.state(&continuation_key(provider))?.map(|state| state.value))
}

/// ts: container/agent-runner/src/db/session-state.ts#setContinuation
pub fn set_continuation(mailbox: &Mailbox, provider: &str, id: &str) -> Result<()> {
    mailbox.set_state(&continuation_key(provider), id)
}

/// ts: container/agent-runner/src/db/session-state.ts#clearContinuation
pub fn clear_continuation(mailbox: &Mailbox, provider: &str) -> Result<()> {
    mailbox.delete_state(&continuation_key(provider))
}

/// Where a message came from, and its id for the agent-to-agent return path. No channel
/// means a task run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Route {
    pub in_reply_to: Option<String>,
    pub channel_type: Option<String>,
    pub platform_id: Option<String>,
    pub thread_id: Option<String>,
}

/// ts: container/agent-runner/src/db/session-state.ts#setCurrentReplyRoute
///
/// Publish the route of the message being answered. The MCP tools read it to thread a reply
/// into that conversation and to stamp `in_reply_to`. They run in another process, so it is
/// kept in the mailbox. It has no age limit: every query publishes or clears it first.
pub fn set_reply_route(mailbox: &Mailbox, route: &Route) -> Result<()> {
    let Some(in_reply_to) = &route.in_reply_to else { return clear_reply_route(mailbox) };
    let value = jsrt::json!({
        "inReplyTo": in_reply_to,
        "channelType": route.channel_type,
        "platformId": route.platform_id,
        "threadId": route.thread_id,
    });
    mailbox.set_state(REPLY_ROUTE_KEY, &json::stringify(&value))
}

/// ts: container/agent-runner/src/db/session-state.ts#clearCurrentReplyRoute
pub fn clear_reply_route(mailbox: &Mailbox) -> Result<()> {
    mailbox.delete_state(REPLY_ROUTE_KEY)
}

/// ts: container/agent-runner/src/db/session-state.ts#{getCurrentReplyRoute,getCurrentInReplyTo}
pub fn reply_route(mailbox: &Mailbox) -> Result<Option<Route>> {
    let Some(state) = mailbox.state(REPLY_ROUTE_KEY)? else { return Ok(None) };
    let Ok(value) = json::parse(&state.value) else { return Ok(None) };
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(String::from);
    let Some(in_reply_to) = text("inReplyTo") else { return Ok(None) };
    Ok(Some(Route {
        in_reply_to: Some(in_reply_to),
        channel_type: text("channelType"),
        platform_id: text("platformId"),
        thread_id: text("threadId"),
    }))
}

/// ts: container/agent-runner/src/db/session-routing.ts#resolveDestinationThread
///
/// The thread a send to a channel should land in, and the message it answers.
///
/// When the message being answered came from that channel, its thread is the answer: a reply
/// lands where the request was made even if a newer message from another thread arrived
/// mid-turn. Otherwise the latest inbound row from that channel decides, and there is no
/// thread at all when nothing has arrived from it.
///
/// Never the session's bound thread: it is null for every session that isn't per-thread,
/// even when the request arrived in one. The poll loop and the send tools share this, so
/// `<message to>`, `send_message` and `send_file` thread identically.
pub fn destination_thread(
    mailbox: &Mailbox,
    channel_type: &str,
    platform_id: &str,
    replying_to: Option<&Route>,
) -> Option<(Option<String>, Option<String>)> {
    if let Some(route) = replying_to
        && route.channel_type.as_deref() == Some(channel_type)
        && route.platform_id.as_deref() == Some(platform_id)
    {
        return Some((route.thread_id.clone(), route.in_reply_to.clone()));
    }
    match mailbox.latest_inbound_route(channel_type, platform_id) {
        Ok(route) => route.map(|route| (route.thread_id, Some(route.in_reply_to))),
        Err(error) => {
            eprintln!("[session-routing] resolveDestinationThread error: {error}");
            None
        }
    }
}

/// ts: container/agent-runner/src/db/session-routing.ts#getTaskSeriesId
///
/// The task this session runs, when it runs one: its thread id names it.
pub fn task_series_id(mailbox: &Mailbox) -> Result<Option<String>> {
    let thread = mailbox.session_routing()?.thread_id;
    Ok(thread.and_then(|thread| thread.strip_prefix(TASK_THREAD_PREFIX).map(String::from)))
}
