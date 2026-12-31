//! The memory files every conversation starts with, and what of them fits.
use crate::number::grouped;
use jsrt::string;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// ts: container/agent-runner/src/memory/context-files.ts#MEMORY_INDEX_FILE
pub const INDEX_FILE: &str = "memory/index.md";
/// ts: container/agent-runner/src/memory/context-files.ts#MEMORY_DEFINITION_FILE
pub const DEFINITION_FILE: &str = "memory/system/definition.md";
/// ts: container/agent-runner/src/memory/context-files.ts#INSTRUCTIONS_PREPEND_FILE
pub const INSTRUCTIONS_FILE: &str = "instructions.prepend.md";

/// ts: container/agent-runner/src/memory/context-files.ts#MEMORY_HOOK_BUDGET_CHARS
///
/// The most the whole memory section may take. Claude Code replaces a SessionStart hook's
/// output over 10,000 characters with a 2 KB preview.
pub const HOOK_BUDGET: usize = 9_800;
/// ts: container/agent-runner/src/memory/context-files.ts#MEMORY_INDEX_SHARE
///
/// When the files do not both fit, the index's share before the definition takes the rest.
pub const INDEX_SHARE: f64 = 0.55;
/// ts: container/agent-runner/src/memory/context-files.ts#INSTRUCTIONS_BUDGET_CHARS
///
/// For the standing instructions, which load into every conversation. Never cut, only noted.
pub const INSTRUCTIONS_BUDGET: usize = 12_000;
/// ts: container/agent-runner/src/memory/context-files.ts#MEMORY_SECTION_OVERHEAD_CHARS
pub const SECTION_OVERHEAD: usize = compose_len();

/// Far above every budget, so only a runaway file is read in part.
const MAX_READ_BYTES: u64 = 256 * 1024;

const HEAD: &str = "## Memory\n\n### memory/index.md\n\n";
const MIDDLE: &str = "\n\n### memory/system/definition.md\n\n";

const fn compose_len() -> usize {
    HEAD.len() + MIDDLE.len() + 1
}

/// ts: container/agent-runner/src/memory/context-files.ts#composeMemorySection
///
/// Headings only, so the budget goes to the files themselves.
pub fn compose_section(index: &str, definition: &str) -> String {
    format!("{HEAD}{index}{MIDDLE}{definition}\n")
}

/// ts: container/agent-runner/src/memory/context-files.ts#readContextFile
#[derive(Clone, Debug, PartialEq)]
pub struct ContextFile {
    /// Trimmed, as it is shown to the agent.
    pub content: String,
    /// Exact for a complete read; scaled up from the part that was read otherwise.
    pub chars: usize,
    pub complete: bool,
}

impl ContextFile {
    /// `None` when the file is missing, unreadable or not a regular file.
    pub fn read(path: &Path) -> Option<Self> {
        // The agent can put anything at this path, and a blocking open of a FIFO that
        // nobody writes to would hang the runner.
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        // To the end of the file, not to the size above: another session may be writing it.
        let mut bytes = Vec::new();
        file.take(MAX_READ_BYTES + 1).read_to_end(&mut bytes).ok()?;
        let raw = String::from_utf8_lossy(&bytes);
        let content = string::trim(&raw).to_string();
        let read = bytes.len() as u64;
        let complete = read <= MAX_READ_BYTES;
        let chars = if complete {
            string::len(&content)
        } else {
            (string::len(&raw) as f64 * metadata.len().max(read) as f64 / read as f64).round() as usize
        };
        Some(Self { content, chars, complete })
    }
}

/// ts: container/agent-runner/src/memory/context.ts#MEMORY_TRUNCATION_MARKER
pub const TRUNCATION_MARKER: &str = "[TRUNCATED:";

/// ts: container/agent-runner/src/memory/context.ts#renderMemorySection
///
/// The two files that always load. The host never reads them: the agent controls what they hold.
pub fn render_section(base: &Path, budget: usize) -> String {
    let index = Shown::read(&base.join(INDEX_FILE), budget);
    let definition = Shown::read(&base.join(DEFINITION_FILE), budget);
    let room = budget as i64 - SECTION_OVERHEAD as i64;
    // The index gets its share, and whatever a small definition leaves unused.
    let share = (budget as f64 * INDEX_SHARE).round() as i64;
    let spare = if definition.complete { room - string::len(&definition.text) as i64 } else { i64::MIN };
    let index = index.fit(share.max(spare));
    let left = room - string::len(&index) as i64;
    compose_section(&index, &definition.fit(left))
}

struct Shown {
    text: String,
    complete: bool,
    /// Goes in front when not all of the text can be shown.
    notice: String,
}

impl Shown {
    fn read(path: &Path, budget: usize) -> Self {
        let Some(file) = ContextFile::read(path) else {
            let text = "(unavailable during this hook invocation)".into();
            return Self { text, complete: true, notice: String::new() };
        };
        let notice = format!(
            "{TRUNCATION_MARKER} Combined startup memory exceeded the {}-char hook limit, so this {}-char file was cut here to keep the rest of startup memory intact. Read {} in full from disk so you do not miss context.]",
            grouped(budget),
            grouped(file.chars),
            path.display()
        );
        Self { text: file.content, complete: file.complete, notice }
    }

    /// The notice goes first: a cut file's end is where an agent is least likely to look.
    fn fit(&self, room: i64) -> String {
        if self.complete && string::len(&self.text) as i64 <= room {
            return self.text.clone();
        }
        string::head(&format!("{}\n{}", self.notice, self.text), room.max(0) as usize).into()
    }
}
