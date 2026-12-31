//! How a group's containers run: the database's row, made into the file that the runner reads.
use crate::db::Number;
use crate::db::agent_groups::AgentGroup;
use crate::db::container_configs::ContainerConfigRow;
use crate::host::Host;
use anyhow::{Context, Result, bail};
use jsrt::{Map, Value, date, json};
use nanoclaw_core::timezone::normalize_stored_timezone;
use nanoclaw_core::{log, mcp_server};

/// ts: src/container-config.ts#CONTAINER_PLUGINS_DIR
pub const CONTAINER_PLUGINS_DIR: &str = "/workspace/agent/plugins";

/// ts: src/container-config.ts#sanitizeStoredMcpServers
///
/// The stored servers that are valid. One that is not is left out, so that it does not take the
/// others with it.
pub fn valid_mcp_servers(raw: &Value, group_name: &str) -> Map<String, Value> {
    let Some(raw) = raw.as_object() else {
        log::warn("Stored mcp_servers is not an object; ignoring all entries", json!({"group": group_name}));
        return Map::new();
    };
    let mut servers = Map::new();
    for (name, entry) in raw {
        let parsed = entry.as_object().context("not an object").and_then(|entry| {
            mcp_server::validate_name(name)?;
            let mut server = mcp_server::parse(entry)?;
            let is_program = server.get("type").is_none_or(|kind| kind != "http");
            let plugin_root = entry.get("pluginRoot").and_then(Value::as_str);
            let inside = |root: &&str| root.strip_prefix(CONTAINER_PLUGINS_DIR).is_some_and(|r| r.starts_with('/'));
            if let Some(root) = plugin_root.filter(|root| is_program && inside(root)) {
                server.insert("pluginRoot".into(), json!(root));
            } else if is_program && server.shift_remove("cwd").is_some() {
                let fields = json!({"group": group_name, "server": name});
                log::warn("Stripping cwd from stored MCP server without plugin provenance", fields);
            }
            Ok(server)
        });
        match parsed {
            Ok(server) => {
                servers.insert(name.clone(), Value::Object(server));
            }
            Err(error) => {
                let fields = json!({"group": group_name, "server": name, "reason": error.to_string()});
                log::warn("Dropping invalid stored MCP server", fields);
            }
        }
    }
    servers
}

/// ts: src/container-config.ts#parseSkillSelection
///
/// `None` is every skill.
pub fn selected_skills(raw: Option<&str>, group_name: &str) -> Option<Vec<String>> {
    let parsed: Value = serde_json::from_str(raw?).unwrap_or_default();
    if parsed == "all" {
        return None;
    }
    let names = serde_json::from_value(parsed).ok();
    if names.is_none() {
        let fields = json!({"group": group_name});
        log::warn("Stored skill selection is not \"all\" or a string list; inlining every skill", fields);
    }
    names
}

/// ts: src/container-config.ts#ContainerConfig
///
/// A group's container config, as in `container.json`.
#[derive(Clone, Debug)]
pub struct ContainerConfig(pub Value);

impl ContainerConfig {
    /// ts: src/container-config.ts#configFromDb
    pub fn from_row(
        row: &ContainerConfigRow,
        group: &AgentGroup,
        default_model: &str,
        fast_mode: bool,
    ) -> Result<Self> {
        let parsed = |text: &str| serde_json::from_str::<Value>(text);
        let mut config = json!({
            "mcpServers": valid_mcp_servers(&parsed(&row.mcp_servers)?, &group.name),
            "packages": {"apt": parsed(&row.packages_apt)?, "npm": parsed(&row.packages_npm)?},
            "imageTag": row.image_tag,
            "additionalMounts": parsed(&row.additional_mounts)?,
            "skills": selected_skills(Some(&row.skills), &group.name).map_or(json!("all"), |names| json!(names)),
            "provider": row.provider,
            "groupName": group.name,
            "assistantName": row.assistant_name.as_ref().unwrap_or(&group.name),
            "agentGroupId": group.id,
            "maxMessagesPerPrompt": row.max_messages_per_prompt,
            "model": row.model.clone().or_else(|| Some(default_model.to_string()).filter(|model| !model.is_empty())),
            "effort": row.effort,
            "envVars": parsed(&row.env_vars)?,
        });
        let speed = row.speed.as_deref().filter(|speed| !speed.is_empty()).or(fast_mode.then_some("fast"));
        if speed == Some("fast") {
            config["fastMode"] = json!(true);
        }
        config["speed"] = json!(speed);
        config["timezone"] = json!(row.timezone.as_deref().and_then(normalize_stored_timezone));
        if let Some(fields) = config.as_object_mut() {
            fields.retain(|_, value| !value.is_null());
        }
        Ok(Self(config))
    }

    pub fn text(&self, key: &str) -> Option<&str> {
        self.0[key].as_str().filter(|text| !text.is_empty())
    }
    pub fn packages(&self, manager: &str) -> Vec<&str> {
        self.0["packages"][manager].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    }
    /// `None` is every skill.
    pub fn skills(&self) -> Option<Vec<String>> {
        serde_json::from_value(self.0["skills"].clone()).ok()
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct LegacyConfig {
    mcp_servers: Option<Value>,
    packages: Option<LegacyPackages>,
    image_tag: Option<String>,
    additional_mounts: Option<Value>,
    skills: Option<Value>,
    provider: Option<String>,
    assistant_name: Option<String>,
    max_messages_per_prompt: Option<f64>,
}
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct LegacyPackages {
    apt: Option<Value>,
    npm: Option<Value>,
}

impl Host {
    /// ts: src/container-config.ts#resolveGroupTimezone
    pub fn group_timezone(&self, agent_group_id: &str) -> Result<String> {
        let own = self.db.container_config(agent_group_id)?.and_then(|config| config.timezone);
        Ok(own.and_then(|own| normalize_stored_timezone(&own)).unwrap_or_else(|| self.config.timezone()))
    }

    /// ts: src/container-config.ts#materializeContainerJson
    pub fn write_container_config(&self, agent_group_id: &str) -> Result<ContainerConfig> {
        let missing = |what: &str| format!("{what}: {agent_group_id}");
        let group = self.db.agent_group(agent_group_id)?.with_context(|| missing("Agent group not found"))?;
        let row = self.db.container_config(agent_group_id)?;
        let row = row.with_context(|| missing("Container config not found for agent group"))?;
        if let Some(tier) = self.db.runtime_tier(agent_group_id)?.filter(|tier| tier != "container") {
            // It asks for a stronger wall than this host can build.
            bail!(
                "agent group \"{}\" has runtime_tier \"{tier}\", and the Rust host only runs \"container\"",
                group.name
            );
        }
        let default_model = self.config.default_model();
        let config = ContainerConfig::from_row(&row, &group, &default_model, self.config.fast_mode())?;
        let folder = self.config.groups_dir().join(&group.folder);
        std::fs::create_dir_all(&folder)?;
        std::fs::write(folder.join("container.json"), jsrt::json::stringify_pretty(&config.0, 2) + "\n")?;
        Ok(config)
    }

    /// ts: src/backfill-container-configs.ts#backfillContainerConfigs
    ///
    /// Older versions kept the config only in `container.json`.
    pub fn backfill_container_configs(&self) -> Result<()> {
        let mut count = 0;
        for group in self.db.agent_groups()? {
            if self.db.container_config(&group.id)?.is_some() {
                continue;
            }
            let file = self.config.groups_dir().join(&group.folder).join("container.json");
            let mut legacy = LegacyConfig::default();
            if file.exists() {
                let read = || anyhow::Ok(serde_json::from_slice(&std::fs::read(&file)?)?);
                match read() {
                    Ok(found) => legacy = found,
                    Err(error) => {
                        let fields = json!({"folder": group.folder, "err": error.to_string()});
                        log::warn("Backfill: failed to parse container.json, using defaults", fields);
                    }
                }
            }
            let packages = legacy.packages.unwrap_or_default();
            let text = |value: Option<Value>, default: Value| value.unwrap_or(default).to_string();
            let provider = group.agent_provider.filter(|provider| !provider.is_empty()).or(legacy.provider);
            self.db.create_container_config(&ContainerConfigRow {
                agent_group_id: group.id,
                provider: provider.filter(|provider| !provider.is_empty()),
                model: None,
                effort: None,
                image_tag: legacy.image_tag,
                assistant_name: legacy.assistant_name,
                max_messages_per_prompt: legacy.max_messages_per_prompt.map(Number),
                skills: text(legacy.skills, json!("all")),
                mcp_servers: text(legacy.mcp_servers, json!({})),
                packages_apt: text(packages.apt, json!([])),
                packages_npm: text(packages.npm, json!([])),
                additional_mounts: text(legacy.additional_mounts, json!([])),
                cli_scope: "group".into(),
                env_vars: "{}".into(),
                timezone: None,
                speed: None,
                updated_at: date::now_iso(),
            })?;
            count += 1;
        }
        if count > 0 {
            log::info("Backfilled container_configs from disk", json!({"count": count}));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_group_that_asks_for_a_stronger_wall_is_refused() {
        let host = crate::host::testing::host();
        host.create_test_group("g");
        host.db.ensure_container_config("g", "claude").unwrap();
        host.write_container_config("g").unwrap();
        host.db.exec("ALTER TABLE container_configs ADD COLUMN runtime_tier TEXT").unwrap();
        host.write_container_config("g").unwrap();
        host.db.exec("UPDATE container_configs SET runtime_tier = 'vm'").unwrap();
        assert!(host.write_container_config("g").unwrap_err().to_string().contains("runtime_tier"));
    }

    // verifies: src/backfill-container-configs.ts#backfillContainerConfigs
    #[test]
    fn empty_packages_do_not_lose_the_rest_of_an_old_file() {
        let host = crate::host::testing::host();
        host.create_test_group("g");
        let folder = host.config.groups_dir().join(host.db.agent_group("g").unwrap().unwrap().folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("container.json"), r#"{"packages": null, "imageTag": "mine"}"#).unwrap();
        host.db.delete_container_config("g").unwrap();
        host.backfill_container_configs().unwrap();
        let config = host.db.container_config("g").unwrap().unwrap();
        assert_eq!((config.image_tag.as_deref(), config.packages_apt.as_str()), (Some("mine"), "[]"));
    }
}
