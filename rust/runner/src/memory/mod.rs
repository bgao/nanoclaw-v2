//! The agent's persistent memory: files it keeps in its own folder.
pub mod files;
pub mod upkeep;

use anyhow::{Context, Result};
use jsrt::json;
use std::io::{ErrorKind, Write};
use std::path::Path;

/// When a new context window starts, so memory has to be shown again.
pub const HOOK_SOURCES: [&str; 3] = ["startup", "clear", "compact"];

/// The TypeScript runner's hook, in each form it has had. It must not run beside this one.
const EARLIER_COMMANDS: [&str; 2] = ["bun /app/src/memory/hook.ts", "bun /app/src/memory-hook.ts"];

/// ts: container/agent-runner/src/memory/session-hook.ts#MEMORY_SESSION_HOOK
///
/// The command a provider runs when a session starts. What it prints goes into the context.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryHook {
    pub command: String,
    /// Commands this one replaces where a provider keeps its hooks on disk.
    pub replaces: Vec<String>,
}

impl MemoryHook {
    pub fn new(program: &str) -> Self {
        Self { command: format!("{program} memory-hook"), replaces: EARLIER_COMMANDS.map(String::from).into() }
    }

    /// ts: container/agent-runner/src/memory/session-hook.ts#withMemoryBudget
    ///
    /// The same hook for a command line that takes a different amount of memory.
    pub fn with_budget(self, budget: Option<usize>) -> Self {
        let Some(budget) = budget else { return self };
        let command = format!("{} {} {budget}", self.command, crate::paths::agent_dir().display());
        Self { command, replaces: [self.command].into_iter().chain(self.replaces).collect() }
    }
}

/// ts: container/agent-runner/src/memory/session-hook.ts#memoryContextForSessionStart
///
/// What the hook prints for the event it reads. A resumed session has its memory already.
/// Input it cannot read gets no answer.
pub fn session_start(input: &str, base: &Path, budget: usize) -> Option<String> {
    let input = json::parse(input).ok()?;
    let source = input["source"].as_str()?;
    HOOK_SOURCES.contains(&source).then(|| files::render_section(base, budget))
}

/// ts: container/agent-runner/src/memory/scaffold.ts#ensureMemoryScaffold
///
/// Give a new agent its memory files. Only what is missing is written, so the agent's own
/// edits are never lost.
pub fn ensure_scaffold(base: &Path) -> Result<()> {
    macro_rules! template {
        ($name:literal) => {
            ($name, include_str!(concat!("../../../../container/agent-runner/src/memory/templates/", $name)))
        };
    }
    let memory = base.join("memory");
    let system = memory.join("system");
    std::fs::create_dir_all(&system).with_context(|| format!("Cannot create {}", system.display()))?;
    for (name, content) in [template!("index.md"), template!("system/index.md"), template!("system/definition.md")] {
        match std::fs::File::create_new(memory.join(name)) {
            Ok(mut file) => file.write_all(content.as_bytes())?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("Cannot write {}", memory.join(name).display())),
        }
    }
    Ok(())
}
