use super::{Db, row};
use anyhow::Result;
use rusqlite::params;

row!(
    /// A person on one platform, as `<channel>:<handle>`.
    User { id: String, kind: String, display_name: Option<String>, created_at: String }
);
row!(
    /// Which chat reaches a user directly on a channel.
    UserDm { user_id: String, channel_type: String, messaging_group_id: String, resolved_at: String }
);

/// ts: src/modules/permissions/db/users.ts#{createUser,upsertUser,getUser,getAllUsers,updateDisplayName}
impl Db {
    /// A user who is there already keeps their name unless there is a new one.
    pub fn upsert_user(&self, user: &User) -> Result<()> {
        self.run(
            "INSERT INTO users (id, kind, display_name, created_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET display_name = COALESCE(excluded.display_name, users.display_name)",
            params![user.id, user.kind, user.display_name, user.created_at],
        )?;
        Ok(())
    }
    pub fn user(&self, id: &str) -> Result<Option<User>> {
        self.get("SELECT * FROM users WHERE id = ?", [id])
    }
    pub fn users(&self) -> Result<Vec<User>> {
        self.all("SELECT * FROM users ORDER BY created_at", [])
    }
}

/// ts: src/modules/permissions/db/user-dms.ts#{upsertUserDm,getUserDm,getUserDmsForUser}
impl Db {
    pub fn upsert_user_dm(&self, dm: &UserDm) -> Result<()> {
        self.run(
            "INSERT INTO user_dms (user_id, channel_type, messaging_group_id, resolved_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(user_id, channel_type) DO UPDATE SET
               messaging_group_id = excluded.messaging_group_id,
               resolved_at = excluded.resolved_at",
            params![dm.user_id, dm.channel_type, dm.messaging_group_id, dm.resolved_at],
        )?;
        Ok(())
    }
    pub fn user_dm(&self, user_id: &str, channel_type: &str) -> Result<Option<UserDm>> {
        self.get("SELECT * FROM user_dms WHERE user_id = ? AND channel_type = ?", [user_id, channel_type])
    }
    pub fn user_dms(&self, user_id: &str) -> Result<Vec<UserDm>> {
        self.all("SELECT * FROM user_dms WHERE user_id = ?", [user_id])
    }
}
