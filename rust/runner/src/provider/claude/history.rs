//! Claude Code's transcripts: archiving them, and leaving one that is too big to resume.
use crate::clock::Clock;
use crate::provider::{clipped, slug};
use anyhow::{Result, bail};
use jsrt::json::{to_text, truthy};
use jsrt::{Value, date, json, string};
use nanoclaw_core::timezone::local;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

const DAY_MS: f64 = 86_400_000.0;
const MB: f64 = 1_048_576.0;

fn log(message: &str) {
    super::log(message);
}

fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_default()
}

/// ts: container/agent-runner/src/providers/claude-history.ts#claudeConfigDirectory
///
/// Where Claude Code keeps `settings.json` and its transcripts.
pub fn config_dir() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => dir.into(),
        None => home().join(".claude"),
    }
}

fn folders(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    std::fs::read_dir(root)?.map(|entry| Ok(entry?.path())).collect()
}

/// ts: container/agent-runner/src/providers/claude-history.ts#newestClaudeTranscript
pub fn newest_transcript() -> Option<PathBuf> {
    let mut newest = None;
    for folder in folders(&home().join(".claude/projects")).ok()? {
        for file in folders(&folder).unwrap_or_default() {
            if file.extension().is_none_or(|extension| extension != "jsonl") {
                continue;
            }
            let Ok(modified) = file.metadata().and_then(|metadata| metadata.modified()) else { continue };
            if newest.as_ref().is_none_or(|(at, _)| modified > *at) {
                newest = Some((modified, file));
            }
        }
    }
    newest.map(|(_, file)| file)
}

pub struct Archive<'a> {
    pub transcript: Option<&'a Path>,
    pub session_id: Option<&'a str>,
    pub assistant_name: Option<&'a str>,
}

/// ts: container/agent-runner/src/providers/claude-history.ts#archiveClaudeTranscript
///
/// Keep a transcript as markdown in the conversations folder. Never fails; returns whether
/// there was something to keep.
pub fn archive(input: &Archive, now: i64, clock: &Clock) -> bool {
    let Some(transcript) = input.transcript.filter(|path| path.exists()) else {
        log("No transcript found for archiving");
        return false;
    };
    match write_archive(transcript, input, now, clock) {
        Ok(Some(name)) => {
            log(&format!("Archived conversation to {name}"));
            true
        }
        Ok(None) => false,
        Err(error) => {
            log(&format!("Failed to archive transcript: {error}"));
            false
        }
    }
}

fn read_text(path: &Path) -> std::io::Result<String> {
    Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned())
}

fn write_archive(transcript: &Path, input: &Archive, now: i64, clock: &Clock) -> Result<Option<String>> {
    let messages = parse_transcript(&read_text(transcript)?);
    if messages.is_empty() {
        return Ok(None);
    }
    // An index that cannot be read leaves the conversation without a title.
    let index = read_text(&transcript.with_file_name("sessions-index.json")).ok();
    let index = index.and_then(|text| json::parse(&text).ok()).unwrap_or_default();
    let entry = index["entries"].as_array().into_iter().flatten().find(|e| e["sessionId"].as_str() == input.session_id);
    let title = entry.map(|entry| &entry["summary"]).filter(|title| truthy(title)).map(to_text);

    let at = local(now, &clock.timezone).unwrap_or_default();
    let name = match &title {
        Some(title) => string::head(&slug(title), 50).to_string(),
        None => format!("conversation-{}", at.format("%H%M")),
    };
    let name = format!("{}-{name}.md", clock.day(now));
    if name.contains('/') {
        bail!("Archive planner returned unsafe path '{name}'");
    }
    let mut text = format!(
        "# {}\n\nArchived: {}\n\n---\n\n",
        title.as_deref().unwrap_or("Conversation"),
        at.format("%b %-d, %-I:%M %p")
    );
    let assistant = input.assistant_name.filter(|name| !name.is_empty()).unwrap_or("Assistant");
    let blocks = messages.iter().map(|(is_user, content)| {
        let sender = if *is_user { "User" } else { assistant };
        format!("**{sender}**: {}\n", clipped(content))
    });
    text += &blocks.collect::<Vec<_>>().join("\n");
    let folder = crate::paths::conversations();
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join(&name), text)?;
    Ok(Some(name))
}

/// Whether the user said it, and what. Lines that cannot be read are left out.
fn parse_transcript(content: &str) -> Vec<(bool, String)> {
    let text_of = |part: &Value| if truthy(&part["text"]) { to_text(&part["text"]) } else { String::new() };
    let mut messages = Vec::new();
    for entry in content.split('\n').filter_map(|line| json::parse(line).ok()) {
        let content = &entry["message"]["content"];
        let parts = content.as_array().map(Vec::as_slice).unwrap_or_default();
        let (is_user, text) = match entry["type"].as_str() {
            Some("user") => match content.as_str() {
                Some(text) => (true, text.to_string()),
                None => (true, parts.iter().map(text_of).collect()),
            },
            Some("assistant") => (false, parts.iter().filter(|part| part["type"] == "text").map(text_of).collect()),
            _ => continue,
        };
        if !text.is_empty() {
            messages.push((is_user, text));
        }
    }
    messages
}

/// ts: container/agent-runner/src/providers/claude-history.ts#rotateClaudeContinuation
///
/// Before a resume: when the transcript is gone, or too big or too old to load within the
/// time the host waits, archive what there is, move it aside and say why. `None` resumes.
pub fn rotate(session_id: &str, assistant_name: Option<&str>, now: i64, clock: &Clock) -> Option<String> {
    let transcript = match find_transcript_or_error(session_id) {
        // A lookup that failed proves nothing, so keep resuming.
        Err(_) => return None,
        // Claude Code deletes old transcripts, after 30 days by default. Resuming one fails
        // the turn with "No conversation found".
        Ok(None) => return Some("transcript not found".into()),
        Ok(Some(path)) => path,
    };
    let size = transcript.metadata().ok()?.len();
    let started = first_timestamp(&transcript).ok().flatten();
    let reason = rotation_reason(size, started, now)?;
    let input = Archive { transcript: Some(&transcript), session_id: Some(session_id), assistant_name };
    archive(&input, now, clock);
    let mut aside = transcript.clone().into_os_string();
    aside.push(format!(".rotated-{now}"));
    if let Err(error) = std::fs::rename(&transcript, aside) {
        log(&format!("Failed to move rotated transcript aside: {error}"));
    }
    Some(reason)
}

fn rotation_reason(size: u64, started: Option<i64>, now: i64) -> Option<String> {
    let setting =
        |name: &str| std::env::var(name).ok().filter(|v| !string::trim(v).is_empty()).map(|v| jsrt::number::parse(&v));
    let max_bytes = setting("CLAUDE_TRANSCRIPT_ROTATE_BYTES").filter(|n| !n.is_nan() && *n != 0.0).unwrap_or(12.0 * MB);
    let max_age_ms = match setting("CLAUDE_TRANSCRIPT_ROTATE_AGE_DAYS") {
        Some(days) if days.is_finite() && days <= 0.0 => f64::INFINITY,
        Some(days) if days.is_finite() => days * DAY_MS,
        _ => 14.0 * DAY_MS,
    };
    let size = size as f64;
    if size > max_bytes {
        return Some(format!("transcript {:.1}MB > {:.0}MB cap", size / MB, max_bytes / MB));
    }
    let age_ms = (now - started?) as f64;
    (age_ms > max_age_ms).then(|| format!("transcript {:.1}d old > {:.0}d cap", age_ms / DAY_MS, max_age_ms / DAY_MS))
}

/// ts: container/agent-runner/src/providers/claude-history.ts#findClaudeTranscript
pub fn find_transcript(session_id: &str) -> Option<PathBuf> {
    find_transcript_or_error(session_id).ok().flatten()
}

fn find_transcript_or_error(session_id: &str) -> std::io::Result<Option<PathBuf>> {
    let root = config_dir().join("projects");
    let folders = match folders(&root) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        folders => folders?,
    };
    for folder in folders {
        let file = folder.join(format!("{session_id}.jsonl"));
        match file.metadata() {
            Ok(_) => return Ok(Some(file)),
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// A transcript's age is that of its first entry with a timestamp, not of its first line:
/// Claude Code 2.1.321 opens one with a record that has none.
fn first_timestamp(path: &Path) -> std::io::Result<Option<i64>> {
    let mut start = Vec::new();
    std::fs::File::open(path)?.take(64 * 1024).read_to_end(&mut start)?;
    // A line cut off at the end is not JSON, so it dates nothing.
    let entries = String::from_utf8_lossy(&start);
    let mut stamps = entries.split('\n').filter_map(|line| {
        let entry = json::parse(line).ok()?;
        entry["timestamp"].as_str().map(date::parse)
    });
    Ok(stamps.next().flatten())
}
