use super::{Db, row, text_enum};
use anyhow::Result;
use rusqlite::params;

text_enum!(TargetType { Channel = "channel", Agent = "agent" });
row!(
    /// Where an agent may send, and what it calls the place.
    AgentDestination {
        agent_group_id: String,
        local_name: String,
        target_type: TargetType,
        target_id: String,
        created_at: String,
    }
);
row!(
    /// Messages from one agent to another wait for this approver.
    AgentMessagePolicy { from_agent_group_id: String, to_agent_group_id: String, approver: String, created_at: String }
);

/// ts: src/modules/agent-to-agent/db/agent-destinations.ts#normalizeName
pub fn normalize_name(name: &str) -> String {
    let dashed: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let parts: Vec<_> = dashed.split('-').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() { "unnamed".into() } else { parts.join("-") }
}

/// ts: src/modules/agent-to-agent/db/agent-destinations.ts#{createDestination,getDestinations,getDestinationByName,getDestinationByTarget,hasDestination,deleteDestination,deleteAllDestinationsTouching,getDestinationReferencers}
impl Db {
    pub fn create_destination(&self, destination: &AgentDestination) -> Result<()> {
        self.run(
            "INSERT INTO agent_destinations (agent_group_id, local_name, target_type, target_id, created_at)
             VALUES (?, ?, ?, ?, ?)",
            params![
                destination.agent_group_id,
                destination.local_name,
                destination.target_type,
                destination.target_id,
                destination.created_at
            ],
        )?;
        Ok(())
    }
    pub fn destinations(&self, agent_group_id: &str) -> Result<Vec<AgentDestination>> {
        self.all("SELECT * FROM agent_destinations WHERE agent_group_id = ?", [agent_group_id])
    }
    pub fn destination(&self, agent_group_id: &str, local_name: &str) -> Result<Option<AgentDestination>> {
        self.get(
            "SELECT * FROM agent_destinations WHERE agent_group_id = ? AND local_name = ?",
            [agent_group_id, local_name],
        )
    }
    pub fn destination_to(
        &self,
        agent_group_id: &str,
        target_type: TargetType,
        target_id: &str,
    ) -> Result<Option<AgentDestination>> {
        self.get(
            "SELECT * FROM agent_destinations WHERE agent_group_id = ? AND target_type = ? AND target_id = ?",
            params![agent_group_id, target_type, target_id],
        )
    }
    pub fn has_destination(&self, agent_group_id: &str, target_type: TargetType, target_id: &str) -> Result<bool> {
        Ok(self.destination_to(agent_group_id, target_type, target_id)?.is_some())
    }
    pub fn delete_destination(&self, agent_group_id: &str, local_name: &str) -> Result<()> {
        let destination = self.destination(agent_group_id, local_name)?;
        self.run(
            "DELETE FROM agent_destinations WHERE agent_group_id = ? AND local_name = ?",
            [agent_group_id, local_name],
        )?;
        if let Some(AgentDestination { target_type: TargetType::Agent, target_id, .. }) = destination {
            self.remove_message_policy(agent_group_id, &target_id)?;
        }
        Ok(())
    }
    pub fn delete_destinations_touching(&self, agent_group_id: &str) -> Result<()> {
        self.run(
            "DELETE FROM agent_destinations WHERE agent_group_id = ? OR (target_type = 'agent' AND target_id = ?)",
            [agent_group_id, agent_group_id],
        )?;
        self.delete_policies_touching(agent_group_id)
    }
    /// The other agents that can send to this one.
    pub fn destination_referencers(&self, agent_group_id: &str) -> Result<Vec<String>> {
        let mut statement = self.raw().prepare_cached(
            "SELECT DISTINCT agent_group_id FROM agent_destinations
              WHERE target_type = 'agent' AND target_id = ? AND agent_group_id != ?",
        )?;
        let ids = statement.query_map([agent_group_id, agent_group_id], |row| row.get(0))?;
        Ok(ids.collect::<rusqlite::Result<_>>()?)
    }
}

/// ts: src/modules/agent-to-agent/db/agent-message-policies.ts#{getMessagePolicy,setMessagePolicy,removeMessagePolicy,deletePoliciesTouching}
impl Db {
    pub fn message_policy(&self, from: &str, to: &str) -> Result<Option<AgentMessagePolicy>> {
        self.get(
            "SELECT * FROM agent_message_policies WHERE from_agent_group_id = ? AND to_agent_group_id = ?",
            [from, to],
        )
    }
    pub fn set_message_policy(&self, policy: &AgentMessagePolicy) -> Result<()> {
        self.run(
            "INSERT INTO agent_message_policies (from_agent_group_id, to_agent_group_id, approver, created_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (from_agent_group_id, to_agent_group_id) DO UPDATE SET approver = excluded.approver",
            params![policy.from_agent_group_id, policy.to_agent_group_id, policy.approver, policy.created_at],
        )?;
        Ok(())
    }
    pub fn remove_message_policy(&self, from: &str, to: &str) -> Result<bool> {
        let removed = self.run(
            "DELETE FROM agent_message_policies WHERE from_agent_group_id = ? AND to_agent_group_id = ?",
            [from, to],
        )?;
        Ok(removed > 0)
    }
    pub fn delete_policies_touching(&self, agent_group_id: &str) -> Result<()> {
        self.run(
            "DELETE FROM agent_message_policies WHERE from_agent_group_id = ? OR to_agent_group_id = ?",
            [agent_group_id, agent_group_id],
        )?;
        Ok(())
    }
}
