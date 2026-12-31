use super::{Db, row};
use anyhow::Result;
use rusqlite::params;

row!(AgentGroup {
    id: String,
    name: String,
    folder: String,
    agent_provider: Option<String>,
    created_at: String,
});

/// ts: src/db/agent-groups.ts#{createAgentGroup,getAgentGroup,getAgentGroupByFolder,getAllAgentGroups,updateAgentGroup,deleteAgentGroup}
impl Db {
    pub fn create_agent_group(&self, group: &AgentGroup) -> Result<()> {
        self.run(
            "INSERT INTO agent_groups (id, name, folder, agent_provider, created_at) VALUES (?, ?, ?, ?, ?)",
            params![group.id, group.name, group.folder, group.agent_provider, group.created_at],
        )?;
        Ok(())
    }
    pub fn agent_group(&self, id: &str) -> Result<Option<AgentGroup>> {
        self.get("SELECT * FROM agent_groups WHERE id = ?", [id])
    }
    pub fn agent_group_by_folder(&self, folder: &str) -> Result<Option<AgentGroup>> {
        self.get("SELECT * FROM agent_groups WHERE folder = ?", [folder])
    }
    pub fn agent_groups(&self) -> Result<Vec<AgentGroup>> {
        self.all("SELECT * FROM agent_groups ORDER BY name", [])
    }
    pub fn rename_agent_group(&self, id: &str, name: &str) -> Result<()> {
        self.update("agent_groups", ("id", id), &[("name", &name)])
    }
    pub fn delete_agent_group(&self, id: &str) -> Result<()> {
        self.run("DELETE FROM agent_groups WHERE id = ?", [id])?;
        Ok(())
    }
}
