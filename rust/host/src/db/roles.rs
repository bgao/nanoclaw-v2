use super::{Db, row, text_enum};
use anyhow::{Result, bail};
use rusqlite::params;

text_enum!(Role { Owner = "owner", Admin = "admin" });
row!(
    /// `agent_group_id` is `None` for a role that holds everywhere.
    UserRole {
        user_id: String,
        role: Role,
        agent_group_id: Option<String>,
        granted_by: Option<String>,
        granted_at: String,
    }
);

/// ts: src/modules/permissions/db/user-roles.ts#{grantRole,revokeRole,getUserRoles,isOwner,isGlobalAdmin,isAdminOfAgentGroup,hasAdminPrivilege,getOwners,hasAnyOwner,getGlobalAdmins,getAdminsOfAgentGroup}
impl Db {
    pub fn grant_role(&self, role: &UserRole) -> Result<()> {
        if role.role == Role::Owner && role.agent_group_id.is_some() {
            bail!("owner role must be global (agent_group_id = null)");
        }
        self.run(
            "INSERT INTO user_roles (user_id, role, agent_group_id, granted_by, granted_at) VALUES (?, ?, ?, ?, ?)",
            params![role.user_id, role.role, role.agent_group_id, role.granted_by, role.granted_at],
        )?;
        Ok(())
    }
    pub fn revoke_role(&self, user_id: &str, role: Role, agent_group_id: Option<&str>) -> Result<()> {
        self.run(
            "DELETE FROM user_roles WHERE user_id = ? AND role = ? AND agent_group_id IS ?",
            params![user_id, role, agent_group_id],
        )?;
        Ok(())
    }
    pub fn user_roles(&self, user_id: &str) -> Result<Vec<UserRole>> {
        self.all("SELECT * FROM user_roles WHERE user_id = ?", [user_id])
    }
    fn has_role(&self, user_id: &str, role: Role, agent_group_id: Option<&str>) -> Result<bool> {
        self.exists(
            "SELECT 1 FROM user_roles WHERE user_id = ? AND role = ? AND agent_group_id IS ?",
            params![user_id, role, agent_group_id],
        )
    }
    pub fn is_owner(&self, user_id: &str) -> Result<bool> {
        self.has_role(user_id, Role::Owner, None)
    }
    pub fn is_global_admin(&self, user_id: &str) -> Result<bool> {
        self.has_role(user_id, Role::Admin, None)
    }
    pub fn is_admin_of(&self, user_id: &str, agent_group_id: &str) -> Result<bool> {
        self.has_role(user_id, Role::Admin, Some(agent_group_id))
    }
    pub fn has_admin_privilege(&self, user_id: &str, agent_group_id: &str) -> Result<bool> {
        Ok(self.is_owner(user_id)? || self.is_global_admin(user_id)? || self.is_admin_of(user_id, agent_group_id)?)
    }
    fn holders(&self, role: Role, agent_group_id: Option<&str>) -> Result<Vec<UserRole>> {
        self.all(
            "SELECT * FROM user_roles WHERE role = ? AND agent_group_id IS ? ORDER BY granted_at",
            params![role, agent_group_id],
        )
    }
    pub fn owners(&self) -> Result<Vec<UserRole>> {
        self.holders(Role::Owner, None)
    }
    pub fn global_admins(&self) -> Result<Vec<UserRole>> {
        self.holders(Role::Admin, None)
    }
    pub fn admins_of(&self, agent_group_id: &str) -> Result<Vec<UserRole>> {
        self.holders(Role::Admin, Some(agent_group_id))
    }
    pub fn has_any_owner(&self) -> Result<bool> {
        Ok(!self.owners()?.is_empty())
    }
}
