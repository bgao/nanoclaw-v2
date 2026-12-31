//! Where things are inside the container. A test can move them.
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

fn dir(variable: &str, default: &str) -> PathBuf {
    std::env::var_os(variable).filter(|dir| !dir.is_empty()).map_or_else(|| default.into(), PathBuf::from)
}

/// Mailbox files, heartbeat, outbox and the agent's folder.
pub fn workspace() -> PathBuf {
    dir("NANOCLAW_WORKSPACE", "/workspace")
}

/// The agent's own folder: project document, memory and working files.
pub fn agent_dir() -> PathBuf {
    workspace().join("agent")
}

/// Written by the host for each container.
pub fn session_context() -> PathBuf {
    dir("NANOCLAW_SESSION_CONTEXT", "/app/.nanoclaw-session.json")
}

/// The Claude Code command line.
pub fn claude() -> PathBuf {
    dir("NANOCLAW_CLAUDE_PATH", "/pnpm/claude")
}

/// Where conversations are archived as markdown.
pub fn conversations() -> PathBuf {
    std::env::var_os("NANOCLAW_CONVERSATIONS_DIR")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| agent_dir().join("conversations"), PathBuf::from)
}

/// ts: container/agent-runner/src/heartbeat.ts#heartbeatPath
pub fn heartbeat() -> PathBuf {
    std::env::var_os("NANOCLAW_HEARTBEAT_PATH")
        .filter(|path| !path.is_empty())
        .map_or_else(|| workspace().join(".heartbeat"), PathBuf::from)
}

/// ts: container/agent-runner/src/heartbeat.ts#touchHeartbeat
///
/// The host watches this file to tell that the runner is alive.
pub fn touch_heartbeat() {
    // The folder may not exist in tests.
    // Opening a named pipe there must not wait for a reader.
    let file = std::fs::File::options().create(true).append(true).custom_flags(libc::O_NONBLOCK).open(heartbeat());
    let _ = file.and_then(|file| file.set_modified(std::time::SystemTime::now()));
}
