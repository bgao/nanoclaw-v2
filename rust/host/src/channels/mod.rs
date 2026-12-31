//! Chat platforms. The terminal channel is built in; the others run in a Node program beside this
//! one, because the libraries that speak to those platforms exist only for it.
pub mod cli;
pub mod defaults;
pub mod sidecar;

use crate::host::Host;
use anyhow::{Result, anyhow, bail};
use defaults::ChannelDefaults;
use indexmap::IndexMap;
use jsrt::{Value, json};
use nanoclaw_core::log;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

/// A place on a platform that a message can go to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Address {
    pub channel_type: String,
    pub platform_id: String,
    pub thread_id: Option<String>,
}

/// A message from a platform.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundEvent {
    pub channel_type: String,
    /// Which adapter of that kind it came through. The default one when absent.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub instance: Option<String>,
    pub platform_id: String,
    pub thread_id: Option<String>,
    pub message: InboundMessage,
    /// Where the answer goes, when that is not where the message came from.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reply_to: Option<Address>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundMessage {
    pub id: String,
    /// `chat` or `chat-sdk`.
    pub kind: String,
    /// JSON.
    pub content: String,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub is_mention: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub is_group: Option<bool>,
}

impl InboundEvent {
    /// The adapter that serves the chat.
    pub fn channel_key(&self) -> &str {
        self.instance.as_deref().unwrap_or(&self.channel_type)
    }
    /// The message's content, or its raw text as `{text}` when it is not JSON.
    pub fn content(&self) -> Value {
        serde_json::from_str(&self.message.content).unwrap_or_else(|_| json!({"text": self.message.content}))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutboundFile {
    pub filename: String,
    pub data: Vec<u8>,
}

/// A message for a platform.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub kind: String,
    pub content: Value,
    pub files: Vec<OutboundFile>,
    /// The same for every attempt to send one message.
    pub delivery_id: Option<String>,
}

impl Outgoing {
    pub fn new(kind: &str, content: Value) -> Self {
        Self { kind: kind.into(), content, files: vec![], delivery_id: None }
    }
    pub fn text(text: &str) -> Self {
        Self::new("chat", json!({"text": text}))
    }
}

/// Where a message goes and through which adapter.
#[derive(Clone, Copy, Debug)]
pub struct Route<'a> {
    pub channel_type: &'a str,
    pub instance: Option<&'a str>,
    pub platform_id: &'a str,
    pub thread_id: Option<&'a str>,
}

/// What a platform says about a chat.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Conversation {
    /// `direct`, `group_dm` or `channel`.
    #[serde(rename = "type")]
    pub kind: String,
    pub name: Option<String>,
    pub participant_names: Vec<String>,
    pub participant_ids: Vec<String>,
}

/// ts: src/channels/adapter.ts#{ThreadNotFoundError,markThreadNotFound,isThreadNotFoundError}
///
/// The platform no longer has the thread the message was for.
#[derive(Debug)]
pub struct ThreadGone(pub String);
impl fmt::Display for ThreadGone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ThreadGone {}

/// ts: src/channels/channel-registry.ts#MissingChannelAdapterError
#[derive(Debug)]
pub struct MissingAdapter(pub String);
impl fmt::Display for MissingAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "No adapter registered for '{}' — message enters the delivery retry path. \
             Check the startup log for why this channel's adapter did not start.",
            self.0
        )
    }
}
impl std::error::Error for MissingAdapter {}

/// What only some adapters can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ability {
    SetTyping,
    OpenDm,
    Subscribe,
    ResolveConversation,
    ResolveChannelName,
}

impl Ability {
    /// The method's name on an adapter of the original.
    pub fn method(self) -> &'static str {
        match self {
            Self::SetTyping => "setTyping",
            Self::OpenDm => "openDM",
            Self::Subscribe => "subscribe",
            Self::ResolveConversation => "resolveConversation",
            Self::ResolveChannelName => "resolveChannelName",
        }
    }
}

enum Link {
    Terminal(Rc<cli::Terminal>),
    Sidecar(Rc<sidecar::Sidecar>),
}

/// An adapter that has started.
pub struct Channel {
    pub channel_type: String,
    /// The adapter's name: the channel's, unless there are several of a kind.
    pub key: String,
    pub supports_threads: bool,
    pub defaults: Option<ChannelDefaults>,
    abilities: Vec<String>,
    link: Link,
}

impl Channel {
    pub fn is_connected(&self) -> bool {
        match &self.link {
            Link::Terminal(terminal) => terminal.is_connected(),
            Link::Sidecar(sidecar) => sidecar.is_connected(&self.key),
        }
    }

    pub fn can(&self, ability: Ability) -> bool {
        self.abilities.iter().any(|name| name == ability.method())
    }

    /// The platform's id for the message, when it gives one.
    pub async fn deliver(
        &self,
        platform_id: &str,
        thread_id: Option<&str>,
        message: Outgoing,
    ) -> Result<Option<String>> {
        match &self.link {
            Link::Terminal(terminal) => {
                terminal.deliver(platform_id, &message);
                Ok(None)
            }
            Link::Sidecar(sidecar) => sidecar.deliver(&self.key, platform_id, thread_id, message).await,
        }
    }

    async fn call(&self, ability: Ability, args: Value) -> Result<Value> {
        match &self.link {
            Link::Sidecar(sidecar) if self.can(ability) => sidecar.call(&self.key, ability.method(), args).await,
            _ => bail!("channel '{}' has no {}", self.key, ability.method()),
        }
    }
    pub async fn set_typing(&self, platform_id: &str, thread_id: Option<&str>) -> Result<()> {
        if self.can(Ability::SetTyping) {
            self.call(Ability::SetTyping, json!([platform_id, thread_id])).await?;
        }
        Ok(())
    }
    /// The platform id of the direct chat with a user.
    pub async fn open_dm(&self, handle: &str) -> Result<String> {
        let opened = self.call(Ability::OpenDm, json!([handle])).await?;
        opened.as_str().map(String::from).ok_or_else(|| anyhow!("openDM returned no chat"))
    }
    /// Have the platform send every message of a thread.
    pub async fn subscribe(&self, platform_id: &str, thread_id: &str) -> Result<()> {
        self.call(Ability::Subscribe, json!([platform_id, thread_id])).await.map(drop)
    }
    pub async fn resolve_conversation(&self, platform_id: &str) -> Result<Option<Conversation>> {
        Ok(serde_json::from_value(self.call(Ability::ResolveConversation, json!([platform_id])).await?)?)
    }
    pub async fn resolve_channel_name(&self, platform_id: &str) -> Result<Option<String>> {
        Ok(self.call(Ability::ResolveChannelName, json!([platform_id])).await?.as_str().map(String::from))
    }
}

/// The adapters of this installation.
#[derive(Default)]
pub struct Channels {
    active: RefCell<IndexMap<String, Rc<Channel>>>,
    /// What each known channel declares, also when it did not start.
    declared: RefCell<IndexMap<String, Option<ChannelDefaults>>>,
    /// Where platforms call this host, if they do.
    webhook: RefCell<Value>,
}

/// ts: src/channels/channel-registry.ts#{registerChannelAdapter,getChannelAdapterExact,getChannelAdapter,getChannelDefaults,hasDeclaredChannelDefaults,getActiveAdapters,getRegisteredChannelNames}
impl Channels {
    pub fn declare(&self, name: &str, defaults: Option<ChannelDefaults>) {
        self.declared.borrow_mut().insert(name.into(), defaults);
    }

    pub fn webhook(&self) -> Value {
        self.webhook.borrow().clone()
    }
    pub(crate) fn set_webhook(&self, webhook: Value) {
        self.webhook.replace(webhook);
    }

    pub(crate) fn add(&self, channel: Channel) {
        let mut active = self.active.borrow_mut();
        if active.contains_key(&channel.key) {
            let fields = json!({"key": channel.key, "channel": channel.key});
            log::warn("Duplicate adapter instance key — overwriting previous adapter", fields);
        }
        active.insert(channel.key.clone(), Rc::new(channel));
    }

    pub fn active(&self) -> Vec<Rc<Channel>> {
        self.active.borrow().values().cloned().collect()
    }

    pub fn exact(&self, key: &str) -> Option<Rc<Channel>> {
        self.active.borrow().get(key).cloned()
    }

    /// The adapter with this name, or else any for this kind of channel.
    pub fn find(&self, key: &str) -> Option<Rc<Channel>> {
        if let Some(channel) = self.exact(key) {
            return Some(channel);
        }
        let active = self.active.borrow();
        let other = active.values().find(|channel| channel.channel_type == key)?;
        log::warn(
            "Channel adapter fallback: requested key resolved through a differently-keyed instance",
            json!({"requested": key, "resolvedKey": other.key}),
        );
        Some(other.clone())
    }

    /// The running adapter for the key, and what it or its kind declares.
    fn lookup(&self, key: &str, channel_type: Option<&str>) -> (Option<Rc<Channel>>, Option<ChannelDefaults>) {
        let active = self.active.borrow();
        let live = active.get(key).or_else(|| active.values().find(|channel| channel.channel_type == key)).cloned();
        if let Some(defaults) = live.as_ref().and_then(|channel| channel.defaults.clone()) {
            return (live, Some(defaults));
        }
        let declared = self.declared.borrow();
        let kind = live.as_ref().map(|channel| channel.channel_type.as_str()).or(channel_type);
        let of = |name: &str| declared.get(name).cloned().flatten();
        let found = of(key).or_else(|| of(kind?));
        (live, found)
    }
    pub fn defaults(&self, key: &str, channel_type: Option<&str>) -> ChannelDefaults {
        let (live, declared) = self.lookup(key, channel_type);
        declared.unwrap_or_else(|| ChannelDefaults::fallback(live.is_some_and(|channel| channel.supports_threads)))
    }
    pub fn has_declared_defaults(&self, key: &str, channel_type: Option<&str>) -> bool {
        self.lookup(key, channel_type).1.is_some()
    }

    /// ts: src/channels/channel-registry.ts#createChannelDeliveryAdapter
    pub async fn deliver(&self, route: Route<'_>, message: Outgoing) -> Result<Option<String>> {
        let key = route.instance.unwrap_or(route.channel_type);
        let channel = self.exact(key).ok_or_else(|| MissingAdapter(key.into()))?;
        channel.deliver(route.platform_id, route.thread_id, message).await
    }

    /// ts: src/channels/channel-registry.ts#teardownChannelAdapters
    pub async fn stop(&self) {
        let active = std::mem::take(&mut *self.active.borrow_mut());
        let mut sidecar = None;
        for channel in active.values() {
            match &channel.link {
                Link::Terminal(terminal) => terminal.stop(),
                Link::Sidecar(link) => sidecar = Some(link.clone()),
            }
        }
        if let Some(sidecar) = sidecar {
            sidecar.stop().await;
        }
        for name in active.keys() {
            log::info("Channel adapter stopped", json!({"channel": name}));
        }
    }
}

/// ts: src/channels/channel-registry.ts#initChannelAdapters
impl Host {
    pub async fn start_channels(self: &Rc<Self>) {
        let failed = |channel: &str, error: &anyhow::Error| {
            log::error("Failed to start channel adapter", json!({"channel": channel, "err": log::err(error)}));
        };
        self.channels.declare(cli::NAME, Some(cli::defaults()));
        match cli::Terminal::start(self) {
            Ok(terminal) => {
                self.channels.add(Channel {
                    channel_type: cli::NAME.into(),
                    key: cli::NAME.into(),
                    supports_threads: false,
                    defaults: Some(cli::defaults()),
                    abilities: vec![],
                    link: Link::Terminal(terminal),
                });
                let fields = json!({"channel": cli::NAME, "type": cli::NAME, "instance": cli::NAME});
                log::info("Channel adapter started", fields);
            }
            Err(error) => failed(cli::NAME, &error),
        }
        if let Err(error) = sidecar::start(self).await {
            failed("sidecar", &error);
        }
    }

    /// Route a message once the host is ready for it.
    pub fn receive(self: &Rc<Self>, source: &str, event: InboundEvent) {
        let (host, source) = (self.clone(), source.to_string());
        tokio::task::spawn_local(async move {
            host.ready_for_messages().await;
            let target = event.channel_type.clone();
            if let Err(error) = host.route_inbound(event).await {
                let fields = json!({"sourceAdapter": source, "targetChannelType": target, "err": log::err(&error)});
                log::error("Failed to route inbound event", fields);
            }
        });
    }
}
