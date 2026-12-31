//! From a message on a platform to the agents that should see it.
use crate::channels::defaults::pattern_matches;
use crate::channels::{Ability, Address, Channel, InboundEvent, Outgoing, Route};
use crate::db::agent_groups::AgentGroup;
use crate::db::dropped_messages::DroppedMessage;
use crate::db::messaging_groups::{MessagingGroup, Wiring};
use crate::host::Host;
use crate::sessions::NewMessage;
use anyhow::{Context, Result};
use jsrt::{date, json};
use nanoclaw_core::mailbox::{InboundKind, WakeEvidence};
use nanoclaw_core::slash_command::{command_text, slash_command_name};
use nanoclaw_core::{id, log};
use std::rc::Rc;
use tokio::task::spawn_local;

/// Commands of Claude Code that make no sense in a chat.
const FILTERED: &[&str] =
    &["/start", "/help", "/login", "/logout", "/doctor", "/checkup", "/config", "/settings", "/remote-control", "/rc"];
/// Commands only an admin may give.
const ADMIN: &[&str] =
    &["/clear", "/upload-trace", "/compact", "/context", "/cost", "/usage", "/stats", "/files", "/reset", "/new"];

/// ts: src/command-gate.ts#GateResult
#[derive(Debug, PartialEq)]
pub enum Gate {
    Pass,
    Filter,
    Deny(String),
}

/// One agent's view of a message.
struct Delivery<'a> {
    wiring: &'a Wiring,
    agent: AgentGroup,
    chat: &'a MessagingGroup,
    event: &'a InboundEvent,
    user: Option<&'a str>,
    /// Whether threads of the chat are conversations of their own.
    has_threads: bool,
    thread_id: Option<&'a str>,
}

/// ts: src/router.ts#routeInbound
impl Host {
    /// Hand a message to every agent that should see it.
    pub async fn route_inbound(self: &Rc<Self>, mut event: InboundEvent) -> Result<()> {
        if self.take_reason(&event).await? || self.take_agent_name(&event).await? {
            return Ok(());
        }
        let channel = self.channels.find(event.channel_key());
        let supports_threads = channel.as_ref().is_some_and(|channel| channel.supports_threads);
        if channel.is_some() && !supports_threads {
            event.thread_id = None;
        }
        let is_mention = event.message.is_mention == Some(true);
        let Some(chat) = self.chat_of(&event, is_mention)? else { return Ok(()) };
        let wirings = self.db.wirings_of(&chat.id)?;
        let content = event.content();
        let dropped = DroppedMessage {
            channel_type: &event.channel_type,
            platform_id: &event.platform_id,
            sender_name: content["sender"].as_str(),
            messaging_group_id: Some(&chat.id),
            ..Default::default()
        };
        if wirings.is_empty() {
            if !is_mention {
                return Ok(());
            }
            if let Some(denied_at) = &chat.denied_at {
                let fields = json!({"messagingGroupId": chat.id, "deniedAt": denied_at});
                log::debug("Message dropped — channel was denied by owner", fields);
                return Ok(());
            }
            self.db.record_dropped_message(&DroppedMessage { reason: "no_agent_wired", ..dropped })?;
            let (host, chat_id, event) = (self.clone(), chat.id.clone(), event.clone());
            spawn_local(async move {
                if let Err(error) = host.request_registration(&chat_id, &event).await {
                    let fields = json!({"messagingGroupId": chat_id, "err": log::err(&error)});
                    log::error("Channel-request gate threw", fields);
                }
            });
            return Ok(());
        }
        let user = self.sender_of(&event)?;
        let user = user.as_deref();
        let text = content["text"].as_str().unwrap_or_default();
        let defaults = self.channels.defaults(&chat.instance, Some(&chat.channel_type));
        let (mut has_seen, mut is_subscribed) = (false, false);
        for wiring in &wirings {
            let Some(agent) = self.db.agent_group(&wiring.agent_group_id)? else { continue };
            let has_threads = defaults.honors_threads(wiring.threads, chat.is_group, supports_threads);
            let thread_id = event.thread_id.as_deref().filter(|_| has_threads);
            let engages = self.engages(wiring, text, is_mention, &chat, thread_id)?;
            let is_admitted = engages && self.admit_sender(&event, user, &chat, &agent.id)?;
            let is_in_scope = engages && self.is_in_scope(user, wiring)?;
            let wakes = is_admitted && is_in_scope;
            if !wakes && (engages || wiring.ignored_message_policy != "accumulate") {
                log::debug(
                    "Message not engaged for agent (drop policy)",
                    json!({"agentGroupId": agent.id, "engage_mode": wiring.engage_mode, "engages": engages,
                        "accessOk": is_admitted, "scopeOk": is_in_scope}),
                );
                continue;
            }
            has_seen = true;
            let (chat, event) = (&chat, &event);
            self.deliver_to_agent(Delivery { wiring, agent, chat, event, user, has_threads, thread_id }, wakes).await?;
            if wakes
                && !is_subscribed
                && wiring.engage_mode == "mention-sticky"
                && chat.is_group
                && let (Some(channel), Some(thread_id)) = (&channel, thread_id)
                && channel.can(Ability::Subscribe)
            {
                is_subscribed = true;
                subscribe(channel.clone(), event.platform_id.clone(), thread_id.into());
            }
        }
        if !has_seen {
            let dropped = DroppedMessage { reason: "no_agent_engaged", user_id: user, ..dropped };
            self.db.record_dropped_message(&dropped)?;
        }
        Ok(())
    }

    /// The chat a message came from. One that is new becomes known when it mentions the bot.
    fn chat_of(&self, event: &InboundEvent, is_mention: bool) -> Result<Option<MessagingGroup>> {
        let (channel_type, instance) = (event.channel_type.as_str(), event.channel_key());
        let find = || self.db.messaging_group_at(channel_type, &event.platform_id, Some(instance));
        let known = find()?;
        if known.is_some() || !is_mention {
            return Ok(known);
        }
        let is_group = event.message.is_group == Some(true);
        let chat = MessagingGroup {
            id: id::stamped("mg"),
            channel_type: channel_type.into(),
            platform_id: event.platform_id.clone(),
            instance: instance.into(),
            name: None,
            is_group,
            unknown_sender_policy: self.channels.unknown_sender_policy(instance, Some(channel_type), is_group),
            denied_at: None,
            detached_at: None,
            created_at: date::now_iso(),
        };
        if self.db.create_messaging_group_if_absent(&chat)? {
            let fields = json!({"id": chat.id, "channelType": channel_type, "platformId": event.platform_id});
            log::info("Auto-created messaging group", fields);
        }
        find()?.map(Some).context("Messaging group disappeared after first-message insert")
    }

    /// Whether the wiring's rule takes the message.
    fn engages(
        &self,
        wiring: &Wiring,
        text: &str,
        is_mention: bool,
        chat: &MessagingGroup,
        thread_id: Option<&str>,
    ) -> Result<bool> {
        match wiring.engage_mode.as_str() {
            "pattern" => Ok(pattern_matches(wiring.engage_pattern.as_deref(), text)),
            "mention" => Ok(is_mention),
            // After a mention, the rest of the thread too.
            "mention-sticky" if is_mention => Ok(true),
            "mention-sticky" if chat.is_group => {
                let session = self.db.session_for_chat(&wiring.agent_group_id, &chat.id, thread_id)?;
                Ok(session.is_some_and(|session| !self.has_only_chatter(&session.agent_group_id, &session.id)))
            }
            "mention-sticky" => Ok(false),
            unknown => {
                let fields = json!({"engage_mode": unknown, "wiring_id": wiring.id});
                log::warn("Unknown engage_mode — treating as no-engage. Check wiring configuration.", fields);
                Ok(false)
            }
        }
    }

    /// A session can exist only because messages were kept for later. Nobody mentioned the agent there.
    fn has_only_chatter(&self, agent_group_id: &str, session_id: &str) -> bool {
        let read = || self.existing_mailbox(agent_group_id, session_id)?.map(|mail| mail.wake_evidence()).transpose();
        match read() {
            Ok(evidence) => evidence == Some(WakeEvidence::Chatter),
            Err(error) => {
                let fields = json!({"sessionId": session_id, "err": log::err(&error)});
                log::warn("mention-sticky: could not read session inbox, treating thread as active", fields);
                false
            }
        }
    }

    /// ts: src/command-gate.ts#gateCommand
    pub fn gate_command(&self, content: &str, user: Option<&str>, agent_group_id: &str) -> Result<Gate> {
        let Some(command) = slash_command_name(&command_text(content)) else { return Ok(Gate::Pass) };
        if FILTERED.contains(&command.as_str()) {
            return Ok(Gate::Filter);
        }
        let is_admin = || user.map_or(Ok(false), |user| self.db.has_admin_privilege(user, agent_group_id));
        Ok(if ADMIN.contains(&command.as_str()) && !is_admin()? { Gate::Deny(command) } else { Gate::Pass })
    }

    /// Put the message in the agent's session. `wakes` is false when it only waits there.
    async fn deliver_to_agent(self: &Rc<Self>, delivery: Delivery<'_>, wakes: bool) -> Result<()> {
        let Delivery { wiring, agent, chat, event, user, has_threads, thread_id } = delivery;
        let reply_to = event.reply_to.clone().unwrap_or_else(|| Address {
            channel_type: event.channel_type.clone(),
            platform_id: event.platform_id.clone(),
            thread_id: thread_id.map(String::from),
        });
        match self.gate_command(&event.message.content, user, &agent.id)? {
            Gate::Pass => {}
            Gate::Filter => {
                log::debug("Filtered command dropped by gate", json!({"agentGroupId": agent.id}));
                return Ok(());
            }
            Gate::Deny(command) => {
                if wakes {
                    let instance = Some(chat.instance.as_str()).filter(|_| event.reply_to.is_none());
                    self.refuse_command(&command, &reply_to, instance, user, &agent.id).await;
                }
                return Ok(());
            }
        }
        let is_threaded = has_threads && wiring.session_mode != "agent-shared" && chat.is_group;
        let mode = if is_threaded { "per-thread" } else { &wiring.session_mode };
        let (session, created) = self.resolve_session(&agent.id, Some(&chat.id), thread_id, mode)?;
        let base_id = Some(event.message.id.clone()).filter(|id| !id.is_empty());
        // One message can reach several agents, each with a copy of its own.
        let message_id = format!("{}:{}", base_id.unwrap_or_else(|| id::stamped("msg")), agent.id);
        if wakes {
            self.backfill_session(&agent, &session, chat, created);
        }
        let kind = InboundKind::from_name(&event.message.kind).context("unknown kind of message")?;
        let message = NewMessage {
            timestamp: event.message.timestamp.clone(),
            platform_id: Some(reply_to.platform_id.clone()),
            channel_type: Some(reply_to.channel_type.clone()),
            thread_id: reply_to.thread_id.clone(),
            trigger: wakes,
            ..NewMessage::new(message_id.clone(), kind, event.message.content.clone())
        };
        self.write_session_message(&agent.id, &session.id, message)?;
        log::info(
            "Message routed",
            json!({"sessionId": session.id, "agentGroup": agent.id, "engage_mode": wiring.engage_mode,
                "kind": event.message.kind, "userId": user, "wake": wakes, "created": created,
                "agentGroupName": agent.name}),
        );
        if !wakes {
            return Ok(());
        }
        let route = Route {
            channel_type: &event.channel_type,
            instance: Some(&chat.instance),
            platform_id: &event.platform_id,
            thread_id,
        };
        self.show_typing(&session, route);
        if let Some(fresh) = self.db.session(&session.id)?
            && !self.wake(&fresh).await
        {
            self.stop_typing(&fresh.id);
        }
        self.echo_inbound(&session, chat, &message_id, &reply_to.channel_type, event);
        Ok(())
    }

    async fn refuse_command(
        &self,
        command: &str,
        to: &Address,
        instance: Option<&str>,
        user: Option<&str>,
        agent_group_id: &str,
    ) {
        let fields = json!({"command": command, "userId": user, "agentGroupId": agent_group_id});
        log::info("Admin command denied by gate", fields);
        let route = Route {
            channel_type: &to.channel_type,
            instance,
            platform_id: &to.platform_id,
            thread_id: to.thread_id.as_deref(),
        };
        let refusal = Outgoing::text(&format!("Permission denied: {command} requires admin access."));
        if let Err(error) = self.channels.deliver(route, refusal).await {
            let fields = json!({"command": command, "err": log::err(&error)});
            log::error("Failed to deliver permission-denied reply", fields);
        }
    }
}

fn subscribe(channel: Rc<Channel>, platform_id: String, thread_id: String) {
    spawn_local(async move {
        if let Err(error) = channel.subscribe(&platform_id, &thread_id).await {
            let fields = json!({"channelType": channel.channel_type, "threadId": thread_id, "err": log::err(&error)});
            log::warn("adapter.subscribe failed", fields);
        }
    });
}
