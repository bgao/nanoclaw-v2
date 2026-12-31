use super::{AgentDestination, Db, Number, TargetType, is_unique_violation, normalize_name, row, text_enum};
use anyhow::Result;
use jsrt::string;
use rusqlite::{ToSql, params};

text_enum!(
    /// ts: src/types.ts#UNKNOWN_SENDER_POLICIES
    ///
    /// What happens when someone the agent does not know writes to a chat.
    UnknownSenderPolicy {
        Strict = "strict",
        RequestApproval = "request_approval",
        DeclineNotify = "decline_notify",
        Public = "public",
    }
);
row!(
    /// One chat or channel on one platform.
    MessagingGroup {
        id: String,
        channel_type: String,
        platform_id: String,
        /// The adapter that serves it: the channel's name, unless there are several of a kind.
        instance: String,
        name: Option<String>,
        is_group: bool = false,
        /// Text, because a database can hold a policy this version does not know.
        unknown_sender_policy: String,
        denied_at: Option<String>,
        detached_at: Option<String>,
        created_at: String,
    }
);
row!(
    /// A chat's connection to an agent.
    Wiring {
        id: String,
        messaging_group_id: String,
        agent_group_id: String,
        /// `pattern`, `mention` or `mention-sticky`. Text for the same reason as above.
        engage_mode: String,
        engage_pattern: Option<String>,
        /// `all` or `known`.
        sender_scope: String,
        /// `drop` or `accumulate`.
        ignored_message_policy: String,
        /// `shared`, `per-thread` or `agent-shared`.
        session_mode: String,
        priority: Number,
        /// Overrides the channel's own thread policy.
        threads: Option<bool>,
        created_at: String,
    }
);

/// What an unnamed chat is called.
pub(super) fn fallback_name(channel_type: &str, messaging_group_id: &str) -> String {
    format!("{channel_type}-{}", string::head(messaging_group_id, 8))
}

/// `name`, `name-2`, `name-3` and so on.
pub(super) fn numbered(name: &str) -> impl Iterator<Item = String> {
    std::iter::once(name.to_string()).chain((2..).map(move |n| format!("{name}-{n}")))
}

/// ts: src/db/messaging-groups.ts#{createMessagingGroup,createMessagingGroupIfAbsent,getMessagingGroup,getMessagingGroupByPlatform,getMessagingGroupForOwnDestination,getMessagingGroupWithAgentCount,getAllMessagingGroups,getMessagingGroupsByChannel,updateMessagingGroup,deleteMessagingGroup,setMessagingGroupDeniedAt,setMessagingGroupDetachedAt,isMessagingGroupDetached,getMessagingGroupsByAgentGroup}
impl Db {
    pub fn create_messaging_group(&self, group: &MessagingGroup) -> Result<()> {
        self.insert_messaging_group(group, "")?;
        Ok(())
    }
    /// False when the chat was there already.
    pub fn create_messaging_group_if_absent(&self, group: &MessagingGroup) -> Result<bool> {
        self.insert_messaging_group(group, "ON CONFLICT (channel_type, platform_id, instance) DO NOTHING")
    }
    fn insert_messaging_group(&self, group: &MessagingGroup, conflict: &str) -> Result<bool> {
        let sql = format!(
            "INSERT INTO messaging_groups
               (id, channel_type, platform_id, instance, name, is_group, unknown_sender_policy, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) {conflict}"
        );
        let params = params![
            group.id,
            group.channel_type,
            group.platform_id,
            group.instance,
            group.name,
            group.is_group,
            group.unknown_sender_policy,
            group.created_at
        ];
        Ok(self.run(&sql, params)? > 0)
    }
    pub fn messaging_group(&self, id: &str) -> Result<Option<MessagingGroup>> {
        self.get("SELECT * FROM messaging_groups WHERE id = ?", [id])
    }
    /// Without an instance: the default one's chat, or else the first by name.
    pub fn messaging_group_at(
        &self,
        channel_type: &str,
        platform_id: &str,
        instance: Option<&str>,
    ) -> Result<Option<MessagingGroup>> {
        if let Some(instance) = instance {
            return self.get(
                "SELECT * FROM messaging_groups WHERE channel_type = ? AND platform_id = ? AND instance = ?",
                [channel_type, platform_id, instance],
            );
        }
        self.get(
            "SELECT * FROM messaging_groups
              WHERE channel_type = ? AND platform_id = ?
           ORDER BY (instance = channel_type) DESC, instance ASC
              LIMIT 1",
            [channel_type, platform_id],
        )
    }
    /// The chat at this address that the agent has as a destination. The same address can
    /// belong to several instances.
    pub fn messaging_group_for_destination(
        &self,
        agent_group_id: &str,
        channel_type: &str,
        platform_id: &str,
    ) -> Result<Option<MessagingGroup>> {
        self.get(
            "SELECT mg.* FROM agent_destinations ad
               JOIN messaging_groups mg ON mg.id = ad.target_id
              WHERE ad.agent_group_id = ? AND ad.target_type = 'channel'
                AND mg.channel_type = ? AND mg.platform_id = ?
           ORDER BY ad.created_at ASC
              LIMIT 1",
            [agent_group_id, channel_type, platform_id],
        )
    }
    pub fn messaging_groups(&self) -> Result<Vec<MessagingGroup>> {
        self.all("SELECT * FROM messaging_groups ORDER BY name", [])
    }
    pub fn messaging_groups_by_channel(&self, channel_type: &str) -> Result<Vec<MessagingGroup>> {
        self.all("SELECT * FROM messaging_groups WHERE channel_type = ?", [channel_type])
    }
    pub fn messaging_groups_of(&self, agent_group_id: &str) -> Result<Vec<MessagingGroup>> {
        self.all(
            "SELECT mg.* FROM messaging_groups mg
               JOIN messaging_group_agents mga ON mga.messaging_group_id = mg.id
              WHERE mga.agent_group_id = ?",
            [agent_group_id],
        )
    }
    /// Columns out of `name`, `is_group` and `unknown_sender_policy`.
    pub fn update_messaging_group(&self, id: &str, values: &[(&str, &dyn ToSql)]) -> Result<()> {
        self.update("messaging_groups", ("id", id), values)
    }
    pub fn delete_messaging_group(&self, id: &str) -> Result<()> {
        self.run("DELETE FROM messaging_groups WHERE id = ?", [id])?;
        Ok(())
    }
    pub fn set_messaging_group_denied(&self, id: &str, at: Option<&str>) -> Result<()> {
        self.update("messaging_groups", ("id", id), &[("denied_at", &at)])
    }
    pub fn set_messaging_group_detached(&self, id: &str, at: Option<&str>) -> Result<()> {
        self.update("messaging_groups", ("id", id), &[("detached_at", &at)])
    }
    pub fn is_messaging_group_detached(&self, id: &str) -> Result<bool> {
        self.exists("SELECT 1 FROM messaging_groups WHERE id = ? AND detached_at <> ''", [id])
    }
}

/// ts: src/db/messaging-groups.ts#{createMessagingGroupAgent,ensureAgentDestinationForWiring,getMessagingGroupAgents,getMessagingGroupAgentByPair,getMessagingGroupAgent,updateMessagingGroupAgent,deleteMessagingGroupAgent}
impl Db {
    /// Also makes the chat a destination of the agent.
    pub fn create_wiring(&self, wiring: &Wiring) -> Result<()> {
        self.run(
            "INSERT INTO messaging_group_agents (
               id, messaging_group_id, agent_group_id, engage_mode, engage_pattern, sender_scope,
               ignored_message_policy, session_mode, priority, threads, created_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                wiring.id,
                wiring.messaging_group_id,
                wiring.agent_group_id,
                wiring.engage_mode,
                wiring.engage_pattern,
                wiring.sender_scope,
                wiring.ignored_message_policy,
                wiring.session_mode,
                wiring.priority,
                wiring.threads,
                wiring.created_at
            ],
        )?;
        self.ensure_destination_for(&wiring.agent_group_id, &wiring.messaging_group_id, &wiring.created_at)
    }
    /// Nothing happens when there is one, whatever its name.
    pub fn ensure_destination_for(&self, agent_group_id: &str, messaging_group_id: &str, now: &str) -> Result<()> {
        let Some(group) = self.messaging_group(messaging_group_id)? else { return Ok(()) };
        let name = match group.name.filter(|name| !name.is_empty()) {
            Some(name) => name,
            None => fallback_name(&group.channel_type, messaging_group_id),
        };
        for local_name in numbered(&normalize_name(&name)) {
            if self.has_destination(agent_group_id, TargetType::Channel, messaging_group_id)? {
                break;
            }
            let destination = AgentDestination {
                agent_group_id: agent_group_id.into(),
                local_name,
                target_type: TargetType::Channel,
                target_id: messaging_group_id.into(),
                created_at: now.into(),
            };
            match self.create_destination(&destination) {
                Err(error) if is_unique_violation(&error) => {}
                done => return done,
            }
        }
        Ok(())
    }
    pub fn wirings_of(&self, messaging_group_id: &str) -> Result<Vec<Wiring>> {
        self.all(
            "SELECT * FROM messaging_group_agents WHERE messaging_group_id = ? ORDER BY priority DESC, id",
            [messaging_group_id],
        )
    }
    pub fn wiring_between(&self, messaging_group_id: &str, agent_group_id: &str) -> Result<Option<Wiring>> {
        self.get(
            "SELECT * FROM messaging_group_agents WHERE messaging_group_id = ? AND agent_group_id = ?",
            [messaging_group_id, agent_group_id],
        )
    }
    pub fn wiring(&self, id: &str) -> Result<Option<Wiring>> {
        self.get("SELECT * FROM messaging_group_agents WHERE id = ?", [id])
    }
    pub fn update_wiring(&self, id: &str, values: &[(&str, &dyn ToSql)]) -> Result<()> {
        self.update("messaging_group_agents", ("id", id), values)
    }
    pub fn delete_wiring(&self, id: &str) -> Result<()> {
        self.run("DELETE FROM messaging_group_agents WHERE id = ?", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::db::Number;

    // verifies: src/db/messaging-groups.ts#getMessagingGroupAgents
    #[test]
    fn a_priority_may_have_a_fraction() {
        let host = crate::host::testing::host();
        host.db
            .exec(
                "INSERT INTO messaging_groups (id, channel_type, platform_id, instance, created_at)
                 VALUES ('chat', 'cli', 'local', 'cli', '2026-01-01T00:00:00.000Z')",
            )
            .unwrap();
        for (agent, priority) in [("a", 1.0), ("b", 1.5), ("c", 0.0)] {
            host.create_test_group(agent);
            let sql = "INSERT INTO messaging_group_agents
                       (id, messaging_group_id, agent_group_id, engage_mode, sender_scope,
                        ignored_message_policy, session_mode, priority, created_at)
                       VALUES (?1, 'chat', ?1, 'mention', 'all', 'drop', 'shared', ?2, '2026-01-01T00:00:00.000Z')";
            host.db.run(sql, (agent, priority)).unwrap();
        }
        let wirings = host.db.wirings_of("chat").unwrap();
        let found = wirings.iter().map(|wiring| (wiring.id.as_str(), wiring.priority)).collect::<Vec<_>>();
        assert_eq!(found, [("b", Number(1.5)), ("a", Number(1.0)), ("c", Number(0.0))]);
    }
}
