//! Cross-session context caps. One source of truth for the router and delivery
//! fan hooks, the backfill, the host-sweep pruner, and tests.
use crate::mailbox::MailboxSession;
use anyhow::{Context, Result};

/// ts: src/modules/cross-session-context/config.ts#ECHO_CHANNEL_TYPE
///
/// channel_type stamped on fanned rows (the container formatter renders these as
/// `<cross-session-context>` blocks).
pub const ECHO_CHANNEL_TYPE: &str = "session-echo";

/// ts: src/modules/cross-session-context/config.ts#ECHO_SIBLING_SURFACE
///
/// echo.surface value stamped on same-messaging-group sibling echoes: a DM's
/// parallel conversation-threads seeing each other (same DM = same audience).
pub const ECHO_SIBLING_SURFACE: &str = "dm-thread";

/// ts: src/modules/cross-session-context/config.ts#ECHO_TASK_SURFACE
///
/// echo.surface value stamped on task-session-source echoes: a scheduled task's
/// delivered user-facing send, fanned ONLY into sessions of the messaging group it
/// was delivered to. That surface already displayed the message, so the fan widens nothing.
pub const ECHO_TASK_SURFACE: &str = "task-delivery";

/// ts: src/modules/cross-session-context/config.ts#ECHO_TEXT_MAX_CHARS
///
/// Per-message text cap on echo rows: head-truncated, '…' appended when cut.
pub const ECHO_TEXT_MAX_CHARS: usize = 500;

/// ts: src/modules/cross-session-context/config.ts#ECHO_BACKLOG_CAP
///
/// Pending echo rows the sweep pruner keeps per session (newest first).
pub const ECHO_BACKLOG_CAP: i64 = 50;

/// ts: src/modules/cross-session-context/config.ts#ECHO_MAX_AGE_DAYS
///
/// The ambient-context horizon, in days. One number bounds which sessions of a
/// conversation count as recently active, how far back a backfill reaches, and how
/// long a pending echo row lives before the sweep pruner drops it.
pub const ECHO_MAX_AGE_DAYS: i64 = 3;
/// ts: src/modules/cross-session-context/config.ts#ECHO_MAX_AGE_MS
pub const ECHO_MAX_AGE_MS: i64 = ECHO_MAX_AGE_DAYS * 24 * 60 * 60 * 1000;

/// ts: src/modules/cross-session-context/config.ts#HOT_SESSION_LIMIT
///
/// The hot set: a conversation's most recently active sessions, plus its top-level
/// session. Live echoes fan ONLY into the hot set, and a session outside it catches up
/// from the hot set when it next wakes, so the work per message never grows with sessions.
pub const HOT_SESSION_LIMIT: usize = 8;

/// ts: src/modules/cross-session-context/config.ts#ECHO_CONCURRENCY
///
/// Mailbox sessions in flight at once during a fan or a backfill read.
pub const ECHO_CONCURRENCY: usize = 8;

/// ts: src/modules/cross-session-context/config.ts#ECHO_TIMELINE_SURFACE
///
/// Backfill prelude surface: THIS DM's preceding timeline (first-class
/// conversation history), distinct from live cross-thread fan echoes.
pub const ECHO_TIMELINE_SURFACE: &str = "dm-timeline";

/// ts: src/modules/cross-session-context/config.ts#ECHO_CHANNEL_TIMELINE_SURFACE
///
/// Backfill prelude surface for group conversations: a new thread session is seeded
/// with the channel's top-level timeline.
pub const ECHO_CHANNEL_TIMELINE_SURFACE: &str = "channel-timeline";

/// ts: src/modules/cross-session-context/prune.ts#pruneEchoBacklog
///
/// Pending trigger=0 rows have no other TTL. Only pending echo rows are touched;
/// delivered context is history, not backlog. Returns the number of rows deleted.
pub fn prune_echo_backlog(mailbox: &MailboxSession, now: i64) -> Result<usize> {
    let cutoff = jsrt::date::to_iso(now - ECHO_MAX_AGE_MS).context("Invalid time value")?;
    mailbox.prune_pending_messages(ECHO_CHANNEL_TYPE, &cutoff, ECHO_BACKLOG_CAP)
}
