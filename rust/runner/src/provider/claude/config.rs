//! What Claude Code may do, and how it is started.
use crate::mcp_config::{McpServer, McpServers};
use jsrt::{Map, Value};

/// ts: container/agent-runner/src/providers/claude-config.ts#SDK_DISALLOWED_TOOLS
///
/// Tools of Claude Code's own that go around NanoClaw's or hang in a container:
///
/// - Cron*, ScheduleWakeup: scheduling that lasts is `ncl tasks`.
/// - AskUserQuestion: returns a placeholder; ours waits for the real answer.
/// - SendMessage: addresses Claude Code's own subagents, but its name draws an agent that
///   wants to message another agent. That is `mcp__nanoclaw__send_message`.
/// - The rest is made for Claude Code's interactive screen.
pub const DISALLOWED_TOOLS: [&str; 12] = [
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
    "AskUserQuestion",
    "SendMessage",
    "EnterPlanMode",
    "ExitPlanMode",
    "EnterWorktree",
    "ExitWorktree",
    "DesignSync",
    "ReportFindings",
];

/// ts: container/agent-runner/src/providers/claude-config.ts#TOOL_ALLOWLIST
pub const ALLOWED_TOOLS: [&str; 16] = [
    "Bash",
    "Read",
    "Write",
    "Edit",
    "Glob",
    "Grep",
    "WebSearch",
    "WebFetch",
    "Task",
    "TaskStop",
    "TeamCreate",
    "TeamDelete",
    "TodoWrite",
    "ToolSearch",
    "Skill",
    "NotebookEdit",
];

/// ts: container/agent-runner/src/providers/claude-config.ts#mcpAllowPattern
///
/// Claude Code turns any other character in a server's name into `_` when it names its tools.
pub fn mcp_allow_pattern(server: &str) -> String {
    let safe = |c: char| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' };
    // A character outside the basic plane is two units in JavaScript, so two underscores.
    let name: String = server.chars().flat_map(|c| std::iter::repeat_n(safe(c), c.len_utf16())).collect();
    format!("mcp__{name}__*")
}

/// ts: container/agent-runner/src/providers/claude-config.ts#resolveClaudeMcpServers
///
/// The servers as Claude Code takes them, and the tools the agent may use. Without a pattern
/// for each server, none of its tools would reach the agent.
pub fn mcp_servers(servers: McpServers) -> (Map<String, Value>, Vec<String>) {
    let servers: Map<String, Value> =
        servers.into_iter().map(|(name, server)| (name, McpServer::without_cwd(server).to_value())).collect();
    let allowed = ALLOWED_TOOLS.map(String::from).into_iter().chain(servers.keys().map(|name| mcp_allow_pattern(name)));
    let allowed = allowed.collect();
    (servers, allowed)
}

/// ts: container/agent-runner/src/providers/claude-config.ts#{resolveClaudeInference,resolveClaudeExecutionPolicy}
///
/// Settings that outrank the group's own files, so they hold for every group. Claude Code
/// copies the skills and plugins of the signed-in claude.ai account into a session; an agent
/// gets the ones NanoClaw mounts, not the operator's.
pub fn settings(speed: Option<&str>) -> Map<String, Value> {
    let mut settings = Map::new();
    if speed == Some("fast") {
        settings.insert("fastMode".into(), true.into());
    }
    settings.insert("syncClaudeAiSkills".into(), false.into());
    settings.insert("syncClaudeAiPlugins".into(), false.into());
    settings
}
