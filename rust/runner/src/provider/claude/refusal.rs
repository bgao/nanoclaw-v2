//! Recovery from a refusal by the model's safeguard (#4625).
//!
//! When the safeguard refuses a turn, Claude Code retries once on a fallback model and, for
//! the main thread, moves the session to that model for good. The refused exchange stays in
//! the transcript, so every later turn that resumes the session is flagged again and the chat
//! is dead until someone sends /clear.
//!
//! - The fallback answered: put the session back on the configured model. Nothing else changes.
//! - The refusal ended the turn: end the query, and resume the next one at the last entry
//!   before the refused message, so the exchange and the model swap are gone from the history.
//! - The refusal cannot be placed (no message named, no readable transcript): start a fresh
//!   session. The agent's memory files carry what matters.
//!
//! Claude Code checks the rewind too. If it would drop anything but the refused turn, it
//! refuses the resume and the next query starts fresh. A plain resume is no option there: the
//! refused exchange would still be in the history.
//!
//! What to do is saved next to the transcripts, one file per session, and removed only once
//! the next query has started, so a container restart in between keeps it.
//!
//! A rewind drops one turn. When the very next turn is refused too, the history that was kept
//! is what the safeguard objects to, and rewinding again would never end. The next query then
//! starts fresh. So does one whose rewind keeps failing before the session starts.
use jsrt::regex::{Regex, literal, test};
use jsrt::{Value, json, string};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// ts: container/agent-runner/src/providers/claude-refusal.ts#isSafeguardRefusalText
///
/// The text a refused turn ends with, such as "API Error: Opus 4.8's safeguards flagged this
/// message." The structured events are better; a resumed session that is already on the
/// fallback model has only this.
pub fn is_refusal_text(text: &str) -> bool {
    static REFUSED: LazyLock<Regex> = LazyLock::new(|| literal("safeguards (?:flagged|stopped)", "i"));
    test(&REFUSED, text)
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#isResumeRejectedText
///
/// Claude Code's answer when it refuses the rewind. It is final: the same rewind fails every time.
pub fn is_resume_rejected(text: &str) -> bool {
    string::trim_start(text).starts_with("Resume rejected by --resume-drops-turn:")
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#RESUME_REJECTED_NOTICE
pub const RESUME_REJECTED_NOTICE: &str = "I couldn't pick the chat back up after the blocked message, so I've started a fresh conversation. Please send your last message again.";

/// ts: container/agent-runner/src/providers/claude-refusal.ts#HISTORY_REFUSED_NOTICE
pub const HISTORY_REFUSED_NOTICE: &str = "The AI model's safety filter blocked this message too, so I've started a fresh conversation. Earlier messages in this chat are no longer in view.";

/// ts: container/agent-runner/src/providers/claude-refusal.ts#SAFEGUARD_REFUSAL_NOTICE
pub const REFUSAL_NOTICE: &str = "I couldn't answer that one: the AI model's safety filter blocked the request. I've set it aside, so you can keep chatting normally.";

/// ts: container/agent-runner/src/providers/claude-refusal.ts#MAX_REWIND_ATTEMPTS
///
/// Two, not one: a container killed before Claude Code starts is no fault of the rewind, and
/// its restart should get the same one once more.
pub const MAX_REWIND_ATTEMPTS: u32 = 2;

/// What is remembered between a refused turn and the next query.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PendingRefusal {
    pub session_id: String,
    /// The refused message, when Claude Code named it.
    pub refused_message: Option<String>,
    pub category: Option<String>,
    /// The turn right after a rewind was refused too: the kept history is the problem.
    pub history_refused: bool,
    /// Queries that tried this rewind and never got as far as a session.
    pub rewind_attempts: u32,
}

/// How the next query starts.
#[derive(Clone, Debug, PartialEq)]
pub enum Resume {
    Rewind { at: String, drops: String },
    Fresh { reason: String },
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#findRewindPoint
///
/// The entry the refused message hangs off. Resuming at it keeps everything up to it and drops
/// the refused turn. `None` when the transcript does not say, or the refusal was the first turn.
pub fn rewind_point(transcript: &Path, refused: &str) -> Option<String> {
    let content = std::fs::read(transcript).ok()?;
    let content = String::from_utf8_lossy(&content);
    let entries = content.split('\n').filter(|line| line.contains(refused)).filter_map(|line| json::parse(line).ok());
    let entry = entries.into_iter().find(|entry| entry["uuid"] == refused)?;
    entry["parentUuid"].as_str().filter(|id| !id.is_empty()).map(String::from)
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#planRefusalResume
pub fn plan_resume(pending: &PendingRefusal, transcript: Option<&Path>) -> Resume {
    let fresh = |reason: &str| Resume::Fresh { reason: reason.into() };
    if pending.history_refused {
        return fresh("refused again right after a rewind");
    }
    let Some(refused) = pending.refused_message.as_deref().filter(|id| !id.is_empty()) else {
        return fresh("refused message not identified");
    };
    let Some(transcript) = transcript else { return fresh("transcript not found") };
    if pending.rewind_attempts >= MAX_REWIND_ATTEMPTS {
        return fresh(&format!("the rewind did not start in {MAX_REWIND_ATTEMPTS} tries"));
    }
    match rewind_point(transcript, refused) {
        Some(at) => Resume::Rewind { at, drops: refused.into() },
        None => fresh("no entry before the refused turn"),
    }
}

/// One file per session: every session of an agent group shares the folder.
fn recovery_file(config: &Path, session_id: &str) -> Option<PathBuf> {
    // Session ids are UUIDs. Anything else could leave the folder.
    let safe = !session_id.is_empty() && session_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    safe.then(|| config.join("nanoclaw-refusal-recovery").join(format!("{session_id}.json")))
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#saveRefusalRecovery
///
/// Best effort: what is in memory still covers the running container.
pub fn save(config: &Path, pending: &PendingRefusal) {
    let Some(file) = recovery_file(config, &pending.session_id) else { return };
    let mut value = jsrt::json!({
        "sessionId": pending.session_id,
        "refusedUserMessageUuid": pending.refused_message,
        "category": pending.category,
    });
    if pending.history_refused {
        value["historyRefused"] = true.into();
    }
    if pending.rewind_attempts > 0 {
        value["rewindAttempts"] = pending.rewind_attempts.into();
    }
    let temporary = file.with_extension(format!("json.{}.tmp", std::process::id()));
    let folder = file.parent().unwrap_or(config);
    let written = std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(&temporary, json::stringify(&value)))
        .and_then(|()| std::fs::rename(&temporary, &file));
    if written.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#loadRefusalRecovery
pub fn load(config: &Path, session_id: &str) -> Option<PendingRefusal> {
    let value = json::parse(&std::fs::read_to_string(recovery_file(config, session_id)?).ok()?).ok()?;
    if value["sessionId"] != session_id {
        return None;
    }
    let text = |key: &str| value[key].as_str().map(String::from);
    Some(PendingRefusal {
        session_id: session_id.into(),
        refused_message: text("refusedUserMessageUuid"),
        category: text("category"),
        history_refused: value["historyRefused"] == Value::Bool(true),
        rewind_attempts: value["rewindAttempts"].as_f64().map_or(0, |n| n as u32),
    })
}

/// ts: container/agent-runner/src/providers/claude-refusal.ts#clearRefusalRecovery
///
/// Never fails: a stale file only costs one more recovery.
pub fn clear(config: &Path, session_id: &str) {
    if let Some(file) = recovery_file(config, session_id) {
        let _ = std::fs::remove_file(file);
    }
}
