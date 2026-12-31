use super::{Db, row};
use anyhow::Result;
use jsrt::date;
use rusqlite::params;

row!(UnregisteredSender {
    channel_type: String,
    platform_id: String,
    user_id: Option<String>,
    sender_name: Option<String>,
    reason: String,
    messaging_group_id: Option<String>,
    agent_group_id: Option<String>,
    message_count: i64,
    first_seen: String,
    last_seen: String,
});

#[derive(Clone, Debug, Default)]
pub struct DroppedMessage<'a> {
    pub channel_type: &'a str,
    pub platform_id: &'a str,
    pub user_id: Option<&'a str>,
    pub sender_name: Option<&'a str>,
    pub reason: &'a str,
    pub messaging_group_id: Option<&'a str>,
    pub agent_group_id: Option<&'a str>,
}

/// ts: src/db/dropped-messages.ts#{recordDroppedMessage,getUnregisteredSenders}
impl Db {
    /// One row for each chat, with a count.
    pub fn record_dropped_message(&self, message: &DroppedMessage) -> Result<()> {
        let now = date::now_iso();
        self.run(
            "INSERT INTO unregistered_senders (channel_type, platform_id, user_id, sender_name, reason,
                                               messaging_group_id, agent_group_id, message_count, first_seen, last_seen)
             VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)
             ON CONFLICT (channel_type, platform_id) DO UPDATE SET
               user_id = COALESCE(excluded.user_id, unregistered_senders.user_id),
               sender_name = COALESCE(excluded.sender_name, unregistered_senders.sender_name),
               reason = excluded.reason,
               message_count = unregistered_senders.message_count + 1,
               last_seen = excluded.last_seen",
            params![
                message.channel_type,
                message.platform_id,
                message.user_id,
                message.sender_name,
                message.reason,
                message.messaging_group_id,
                message.agent_group_id,
                now,
                now
            ],
        )?;
        Ok(())
    }
    pub fn unregistered_senders(&self, limit: i64) -> Result<Vec<UnregisteredSender>> {
        self.all("SELECT * FROM unregistered_senders ORDER BY last_seen DESC LIMIT ?", [limit])
    }
}
