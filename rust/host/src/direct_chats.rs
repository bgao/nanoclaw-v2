//! Reaching a person directly, also one who never wrote.
use crate::channels::Ability;
use crate::db::messaging_groups::MessagingGroup;
use crate::db::users::{User, UserDm};
use crate::host::Host;
use anyhow::Result;
use jsrt::{date, json};
use nanoclaw_core::{id, log};

impl Host {
    /// ts: src/modules/permissions/user-dm.ts#ensureUserDm
    ///
    /// The direct chat with a user, opened if there is none. `None` when the user can't be reached.
    pub async fn direct_chat(&self, user_id: &str, instance: Option<&str>) -> Result<Option<MessagingGroup>> {
        let Some(user) = self.db.user(user_id)? else {
            log::warn("ensureUserDm: user not found", json!({"userId": user_id}));
            return Ok(None);
        };
        let Some((channel_type, handle)) = self.channel_and_handle(&user) else {
            log::warn("ensureUserDm: user id not namespaced", json!({"userId": user_id}));
            return Ok(None);
        };
        // The cache has one chat for a channel, so only the default adapter's.
        let is_cacheable = instance.is_none_or(|instance| instance == channel_type);
        if is_cacheable && let Some(cached) = self.db.user_dm(user_id, channel_type)? {
            match self.db.messaging_group(&cached.messaging_group_id)? {
                Some(chat) if instance.is_none_or(|instance| chat.instance == instance) => return Ok(Some(chat)),
                Some(_) => log::debug(
                    "ensureUserDm: cached row belongs to a different instance, re-resolving",
                    json!({"channelType": channel_type, "instance": instance}),
                ),
                None => log::warn(
                    "ensureUserDm: cached row references missing messaging_group, re-resolving",
                    json!({"userId": user_id, "messagingGroupId": cached.messaging_group_id}),
                ),
            }
        }
        let Some(platform_id) = self.open_dm(channel_type, handle, instance).await else { return Ok(None) };
        let now = date::now_iso();
        let chat = match self.db.messaging_group_at(channel_type, &platform_id, instance)? {
            Some(chat) => chat,
            None => {
                let chat = MessagingGroup {
                    id: id::stamped("mg"),
                    channel_type: channel_type.into(),
                    platform_id,
                    instance: instance.unwrap_or(channel_type).into(),
                    name: user.display_name.clone(),
                    is_group: false,
                    unknown_sender_policy: "strict".into(),
                    denied_at: None,
                    detached_at: None,
                    created_at: now.clone(),
                };
                self.db.create_messaging_group(&chat)?;
                let fields = json!({"userId": user_id, "channelType": channel_type, "messagingGroupId": chat.id});
                log::info("ensureUserDm: created DM messaging_group", fields);
                chat
            }
        };
        if is_cacheable {
            self.db.upsert_user_dm(&UserDm {
                user_id: user_id.into(),
                channel_type: channel_type.into(),
                messaging_group_id: chat.id.clone(),
                resolved_at: now,
            })?;
        }
        Ok(Some(chat))
    }

    async fn open_dm(&self, channel_type: &str, handle: &str, instance: Option<&str>) -> Option<String> {
        let channel = match instance {
            Some(instance) => self.channels.exact(instance),
            None => self.channels.find(channel_type),
        };
        let Some(channel) = channel else {
            let fields = json!({"channelType": channel_type, "instance": instance});
            log::warn("ensureUserDm: no adapter for channel", fields);
            return None;
        };
        if !channel.can(Ability::OpenDm) {
            // On such a channel the handle is the chat.
            return Some(handle.into());
        }
        let opened = channel.open_dm(handle).await;
        let report = |error: &anyhow::Error| {
            let fields = json!({"channelType": channel_type, "handle": handle, "err": log::err(error)});
            log::error("ensureUserDm: adapter.openDM failed", fields);
        };
        opened.inspect_err(report).ok()
    }

    /// The channel is the id's prefix, unless the id itself has a colon, as an email address in a
    /// Teams id does. Then it is the user's kind, and the handle is the whole id.
    fn channel_and_handle<'a>(&self, user: &'a User) -> Option<(&'a str, &'a str)> {
        let (prefix, handle) = user.id.split_once(':').filter(|(a, b)| !a.is_empty() && !b.is_empty())?;
        let is_running = |key: &str| self.channels.find(key).is_some();
        if !is_running(prefix) && !user.kind.is_empty() && is_running(&user.kind) {
            return Some((&user.kind, &user.id));
        }
        Some((prefix, handle))
    }
}
