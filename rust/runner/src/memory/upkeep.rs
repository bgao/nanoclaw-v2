//! Asks the agent to look after a file that always loads and outgrew its budget.
use super::files::*;
use crate::number::grouped;
use jsrt::date;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::process::Command;

/// In the workspace, because every session of the agent shares it.
const RECORD_DIR: &str = ".upkeep";
const HOUR: Duration = Duration::from_secs(60 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// ts: container/agent-runner/src/memory/upkeep.ts#requestUpkeep
///
/// It runs as a one-off scheduled task: a silent session of its own on every provider, so
/// no chat waits for it or spends context on it.
pub fn request_upkeep(base: &Path, memory_budget: Option<usize>) {
    let memory_budget = memory_budget.unwrap_or(HOOK_BUDGET);
    let chars = |name: &str| ContextFile::read(&base.join(name)).map_or(0, |file| file.chars);
    let (index, definition) = (chars(INDEX_FILE), chars(DEFINITION_FILE));
    let memory_is_over = index + definition + SECTION_OVERHEAD > memory_budget;
    // Memory is being cut meanwhile, so this one comes back daily.
    if is_due(base, "tidy-memory", memory_is_over, DAY) {
        create_task(base, "tidy-memory", DAY, memory_prompt(index, definition, memory_budget));
    }
    // This one writes to memory too, so it waits until memory fits.
    if memory_is_over {
        return;
    }
    let instructions = chars(INSTRUCTIONS_FILE);
    if is_due(base, "review-instructions", instructions > INSTRUCTIONS_BUDGET, 7 * DAY) {
        create_task(base, "review-instructions", 7 * DAY, instructions_prompt(instructions));
    }
}

fn record(base: &Path, name: &str) -> PathBuf {
    base.join(RECORD_DIR).join(name)
}

fn create_task(base: &Path, name: &'static str, every: Duration, prompt: String) {
    // --top-level: it is not about the thread whose answer happened to come before it.
    // From '/': conversations can write to the workspace, and nothing there may change how this runs.
    let child = Command::new("ncl")
        .args(["tasks", "create", "--name", name, "--process-after", &date::now_iso(), "--top-level", "--prompt"])
        .arg(prompt)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn();
    let record = record(base, name);
    // There is no task, so ask again in an hour.
    let retry_soon = move || {
        let at = SystemTime::now() - every + HOUR;
        let _ = std::fs::File::options().write(true).open(record).and_then(|file| file.set_modified(at));
    };
    match child {
        Err(error) => {
            eprintln!("[upkeep] Could not request {name}: {error}");
            retry_soon();
        }
        Ok(mut child) => {
            tokio::task::spawn_local(async move {
                // 1 is a refusal. After a timeout (2) there may be a task.
                if child.wait().await.is_ok_and(|status| status.code() == Some(1)) {
                    retry_soon();
                }
            });
        }
    }
}

/// True for the one session that gets to request this upkeep now. A file that fits again
/// clears the record, so outgrowing the budget later counts at once.
fn is_due(base: &Path, name: &str, is_over: bool, every: Duration) -> bool {
    let record = record(base, name);
    let due = || -> std::io::Result<bool> {
        let requested_at = match std::fs::metadata(&record) {
            Ok(metadata) => Some(metadata.modified()?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if requested_at.is_some_and(|at| !is_over || at.elapsed().is_ok_and(|age| age >= every)) {
            std::fs::remove_file(&record)?;
        }
        if !is_over {
            return Ok(false);
        }
        std::fs::create_dir_all(base.join(RECORD_DIR))?;
        // Fails if the file exists, so only one of several sessions gets past it.
        std::fs::File::create_new(&record)?;
        Ok(true)
    };
    // Already requested, or the workspace cannot hold the record. Staying quiet is the safe
    // side: an unrecorded request would repeat after every answer.
    due().unwrap_or(false)
}

fn memory_prompt(index: usize, definition: usize, budget: usize) -> String {
    let (index, definition, budget) = (grouped(index), grouped(definition), grouped(budget));
    format!("It is time to look after your own memory. Nobody asked for this, so nobody is waiting for an answer.

{INDEX_FILE} ({index} characters) and {DEFINITION_FILE} ({definition}) load at every startup and after every compaction. Together they are over the {budget} that fit, so part of them is cut and you start without it.

Reorganize them so they fit with some room to grow and nothing is lost. Core Memory keeps who the user is and every rule or hard limit that applies across conversations. Word them briefly without changing how strict they are or who they cover, and keep the original wording on a linked page. Everything else moves to the linked page it belongs to, with a line in the index that says when to open it. Save the linked pages first, then the shorter file. Your other conversations share these files and may be using them now, so read them again right before you edit.

This is routine upkeep, so it needs no message. If fitting would mean dropping something that may still matter, or moving a rule out of Core Memory, leave it in place, ask the person who manages you, and note in memory that you asked, so you ask only once. If you cannot tell which chat is theirs, leave yourself a line in memory to raise it when you next talk to them.")
}

fn instructions_prompt(chars: usize) -> String {
    let (chars, budget) = (grouped(chars), grouped(INSTRUCTIONS_BUDGET));
    format!("It is time to look after your standing instructions. Nobody asked for this, so nobody is waiting for an answer.

{INSTRUCTIONS_FILE} is {chars} characters, over its budget of {budget}. It loads into every conversation, so its size leaves you less room to work and brings compaction sooner.

It holds your role, your persona and what the user asked of you, so its meaning is theirs to change. On your own, move out facts that belong in memory and remove exact repeats. Your other conversations share these files, so read them again right before you edit. If it is still over, send the person who manages you a short message that suggests specific edits, such as rules that contradict each other or a procedure that could live in a linked file. They will answer in your chat with them, so note in memory what you suggested, and apply only what they approve. If you cannot tell which chat is theirs, leave yourself a line in memory to raise it when you next talk to them. If memory says you already suggested this or they chose to keep the file as it is, leave it be.")
}
