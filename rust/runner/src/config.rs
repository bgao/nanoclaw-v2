//! The runner's settings: `container.json`, which the host writes and mounts read-only.
use crate::mcp_config::{McpServer, McpServers};
use jsrt::json::truthy;
use jsrt::{Value, json};
use std::path::Path;

const DEFAULT_MAX_MESSAGES: usize = 10;

#[derive(Clone, Debug, PartialEq)]
pub struct RunnerConfig {
    pub provider: String,
    pub assistant_name: Option<String>,
    pub max_messages_per_prompt: usize,
    pub mcp_servers: McpServers,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// A tier the provider declares. The host has checked it.
    pub speed: Option<String>,
}

impl RunnerConfig {
    /// ts: container/agent-runner/src/config.ts#loadConfig
    pub fn load(path: &Path) -> Self {
        let raw = std::fs::read_to_string(path).ok().and_then(|text| json::parse(&text).ok());
        if raw.is_none() {
            eprintln!("[config] Failed to read {}, using defaults", path.display());
        }
        Self::from_raw(&raw.unwrap_or_default())
    }

    /// ts: container/agent-runner/src/config.ts#runnerConfigFromRaw
    ///
    /// Missing fields take their defaults.
    pub fn from_raw(raw: &Value) -> Self {
        let text = |key: &str| raw[key].as_str().filter(|text| !text.is_empty()).map(String::from);
        let servers = raw["mcpServers"].as_object();
        Self {
            provider: text("provider").unwrap_or_else(|| "claude".into()),
            assistant_name: text("assistantName"),
            max_messages_per_prompt: raw["maxMessagesPerPrompt"]
                .as_f64()
                .filter(|n| *n >= 1.0)
                .map_or(DEFAULT_MAX_MESSAGES, |n| n as usize),
            mcp_servers: servers
                .into_iter()
                .flatten()
                .map(|(name, server)| (name.clone(), McpServer::from_value(server)))
                .collect(),
            model: text("model"),
            effort: text("effort"),
            // A host from before `speed` existed wrote only `fastMode`.
            speed: text("speed")
                .or_else(|| (truthy(&raw["fastMode"]) && raw["fastMode"] == true).then(|| "fast".into())),
        }
    }
}
