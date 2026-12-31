//! Runs inside an agent container: takes messages from the session's mailbox to the agent, and
//! its answers back.
//!
//! The host mounts, under `/workspace`:
//! - the mailbox: `inbound.db`, which the host writes, and `outbound.db`, which is ours;
//! - `.heartbeat`, touched whenever something happens, so the host knows the runner is alive;
//! - `outbox/`, for files on their way to a chat;
//! - `agent/`, the agent's own folder, with `container.json` and the project document.
pub mod browser_trust;
pub mod clock;
pub mod compact;
pub mod config;
pub mod destinations;
pub mod formatter;
pub mod mailbox;
pub mod mcp;
pub mod mcp_config;
pub mod memory;
pub mod ncl;
pub mod number;
pub mod paths;
pub mod poll_loop;
pub mod provider;
pub mod session;
pub mod task_script;
pub mod upload_trace;

/// `<prefix>-<ms>-<6 random letters and digits>`
fn base36_id(prefix: &str) -> String {
    let random = nanoclaw_core::id::random_bytes::<6>();
    let random: String = random.iter().map(|byte| char::from_digit(u32::from(*byte) % 36, 36).unwrap_or('0')).collect();
    format!("{prefix}-{}-{random}", jsrt::date::now())
}

pub(crate) fn message_id() -> String {
    base36_id("msg")
}
