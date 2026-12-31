use super::{Db, Number, row, text_enum};
use anyhow::Result;
use jsrt::{Value, date, json};
use rusqlite::{ToSql, params};

row!(
    /// How a group's containers run. The original keeps lists and maps as JSON text.
    ContainerConfigRow {
        agent_group_id: String,
        provider: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        image_tag: Option<String>,
        assistant_name: Option<String>,
        max_messages_per_prompt: Option<Number>,
        /// `"all"`, or a list of names.
        skills: String,
        mcp_servers: String,
        packages_apt: String,
        packages_npm: String,
        additional_mounts: String,
        /// `disabled`, `group` or `global`: what the agent may do with `ncl`.
        cli_scope: String,
        env_vars: String,
        /// `None` follows the installation.
        timezone: Option<String>,
        speed: Option<String>,
        updated_at: String,
    }
);

text_enum!(ScalarColumn {
    Provider = "provider",
    Model = "model",
    Effort = "effort",
    ImageTag = "image_tag",
    AssistantName = "assistant_name",
    MaxMessagesPerPrompt = "max_messages_per_prompt",
    CliScope = "cli_scope",
    Timezone = "timezone",
    Speed = "speed",
});
text_enum!(JsonColumn {
    Skills = "skills",
    McpServers = "mcp_servers",
    PackagesApt = "packages_apt",
    PackagesNpm = "packages_npm",
    AdditionalMounts = "additional_mounts",
    EnvVars = "env_vars",
});

/// ts: src/db/container-configs.ts#{getContainerConfig,getAllContainerConfigs,createContainerConfig,ensureContainerConfig,updateContainerConfigScalars,updateContainerConfigJson,deleteContainerConfig}
impl Db {
    pub fn container_config(&self, agent_group_id: &str) -> Result<Option<ContainerConfigRow>> {
        self.get("SELECT * FROM container_configs WHERE agent_group_id = ?", [agent_group_id])
    }
    /// The isolation a group asks for, in a deployment that added the column.
    pub fn runtime_tier(&self, agent_group_id: &str) -> Result<Option<String>> {
        if !self.exists("SELECT 1 FROM pragma_table_info('container_configs') WHERE name = 'runtime_tier'", [])? {
            return Ok(None);
        }
        let sql = "SELECT runtime_tier FROM container_configs WHERE agent_group_id = ?";
        Ok(self.value::<Option<String>>(sql, [agent_group_id])?.flatten())
    }
    pub fn container_configs(&self) -> Result<Vec<ContainerConfigRow>> {
        self.all("SELECT * FROM container_configs", [])
    }
    pub fn create_container_config(&self, config: &ContainerConfigRow) -> Result<()> {
        self.run(
            "INSERT INTO container_configs (
               agent_group_id, provider, model, effort, image_tag, assistant_name,
               max_messages_per_prompt, skills, mcp_servers, packages_apt, packages_npm,
               additional_mounts, cli_scope, timezone, speed, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                config.agent_group_id,
                config.provider,
                config.model,
                config.effort,
                config.image_tag,
                config.assistant_name,
                config.max_messages_per_prompt,
                config.skills,
                config.mcp_servers,
                config.packages_apt,
                config.packages_npm,
                config.additional_mounts,
                config.cli_scope,
                config.timezone,
                config.speed,
                config.updated_at
            ],
        )?;
        Ok(())
    }
    /// A row with the defaults, unless there is one. `claude` is what no provider means.
    pub fn ensure_container_config(&self, agent_group_id: &str, provider: &str) -> Result<()> {
        let provider = Some(provider.to_lowercase()).filter(|name| !name.is_empty() && name != "claude");
        self.run(
            "INSERT INTO container_configs (agent_group_id, provider, updated_at) VALUES (?, ?, ?)
             ON CONFLICT (agent_group_id) DO NOTHING",
            params![agent_group_id, provider, date::now_iso()],
        )?;
        Ok(())
    }
    pub fn set_container_config(&self, agent_group_id: &str, values: &[(ScalarColumn, &dyn ToSql)]) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let now = date::now_iso();
        let mut values: Vec<_> = values.iter().map(|(column, value)| (column.as_str(), *value)).collect();
        values.push(("updated_at", &now));
        self.update("container_configs", ("agent_group_id", agent_group_id), &values)
    }
    pub fn set_container_config_json(&self, agent_group_id: &str, column: JsonColumn, value: &Value) -> Result<()> {
        let values: [(&str, &dyn ToSql); 2] =
            [(column.as_str(), &json::stringify(value)), ("updated_at", &date::now_iso())];
        self.update("container_configs", ("agent_group_id", agent_group_id), &values)
    }
    pub fn delete_container_config(&self, agent_group_id: &str) -> Result<()> {
        self.run("DELETE FROM container_configs WHERE agent_group_id = ?", [agent_group_id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::db::Number;

    // verifies: src/db/container-configs.ts#updateContainerConfigScalars
    #[test]
    fn a_fraction_does_not_make_the_row_unreadable() {
        let host = crate::host::testing::host();
        host.create_test_group("g");
        host.db.ensure_container_config("g", "claude").unwrap();
        for (given, shown) in [(1.5, "1.5"), (20.0, "20")] {
            host.db.set_container_config("g", &[(super::ScalarColumn::MaxMessagesPerPrompt, &given)]).unwrap();
            let count = host.db.container_config("g").unwrap().unwrap().max_messages_per_prompt;
            assert_eq!(count, Some(Number(given)));
            assert_eq!(serde_json::to_string(&count).unwrap(), shown);
        }
    }
}
