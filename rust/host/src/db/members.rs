use super::{Db, row};
use anyhow::Result;
use rusqlite::params;

row!(AgentGroupMember { user_id: String, agent_group_id: String, added_by: Option<String>, added_at: String });

/// Whether a user may talk to an agent, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Owner,
    GlobalAdmin,
    AdminOfGroup,
    Member,
    UnknownUser,
    NotMember,
}

impl Access {
    pub fn is_allowed(self) -> bool {
        !matches!(self, Self::UnknownUser | Self::NotMember)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::GlobalAdmin => "global_admin",
            Self::AdminOfGroup => "admin_of_group",
            Self::Member => "member",
            Self::UnknownUser => "unknown_user",
            Self::NotMember => "not_member",
        }
    }
}

/// ts: src/modules/permissions/db/agent-group-members.ts#{addMember,removeMember,getMembers,isMember,hasMembershipRow}
impl Db {
    pub fn add_member(&self, member: &AgentGroupMember) -> Result<()> {
        self.run(
            "INSERT INTO agent_group_members (user_id, agent_group_id, added_by, added_at) VALUES (?, ?, ?, ?)
             ON CONFLICT (user_id, agent_group_id) DO NOTHING",
            params![member.user_id, member.agent_group_id, member.added_by, member.added_at],
        )?;
        Ok(())
    }
    pub fn remove_member(&self, user_id: &str, agent_group_id: &str) -> Result<()> {
        self.run(
            "DELETE FROM agent_group_members WHERE user_id = ? AND agent_group_id = ?",
            [user_id, agent_group_id],
        )?;
        Ok(())
    }
    pub fn members(&self, agent_group_id: &str) -> Result<Vec<AgentGroupMember>> {
        self.all("SELECT * FROM agent_group_members WHERE agent_group_id = ? ORDER BY added_at", [agent_group_id])
    }
    /// Added as a member. Owners and admins may use the agent without that.
    pub fn has_membership_row(&self, user_id: &str, agent_group_id: &str) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM agent_group_members WHERE user_id = ? AND agent_group_id = ?",
            [user_id, agent_group_id],
        )
    }
    pub fn is_member(&self, user_id: &str, agent_group_id: &str) -> Result<bool> {
        Ok(self.has_admin_privilege(user_id, agent_group_id)? || self.has_membership_row(user_id, agent_group_id)?)
    }

    /// ts: src/modules/permissions/access.ts#canAccessAgentGroup
    pub fn access(&self, user_id: &str, agent_group_id: &str) -> Result<Access> {
        Ok(if self.user(user_id)?.is_none() {
            Access::UnknownUser
        } else if self.is_owner(user_id)? {
            Access::Owner
        } else if self.is_global_admin(user_id)? {
            Access::GlobalAdmin
        } else if self.is_admin_of(user_id, agent_group_id)? {
            Access::AdminOfGroup
        } else if self.has_membership_row(user_id, agent_group_id)? {
            Access::Member
        } else {
            Access::NotMember
        })
    }
}
