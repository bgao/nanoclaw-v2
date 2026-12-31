//! A chat that no agent serves mentioned the bot: ask an admin which agent should.
use crate::channels::{Ability, Conversation, InboundEvent, Outgoing, Route};
use crate::db::Number;
use crate::db::agent_groups::AgentGroup;
use crate::db::destinations::normalize_name;
use crate::db::members::AgentGroupMember;
use crate::db::messaging_groups::{MessagingGroup, Wiring};
use crate::db::pending::PendingChannelApproval;
use crate::host::Host;
use crate::responses::{Card, Outcome, Response};
use anyhow::Result;
use jsrt::{Value, date, json, string};
use nanoclaw_core::ask_question::{NormalizedOption, normalize_options};
use nanoclaw_core::card_text::{escape_invisibles, quote_for_card};
use nanoclaw_core::group_folder::new_group_folder;
use nanoclaw_core::{id, log};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// ts: src/modules/permissions/channel-approval.ts#CONNECT_PREFIX
pub const CONNECT_PREFIX: &str = "connect:";
/// ts: src/modules/permissions/channel-approval.ts#NEW_AGENT_VALUE
pub const NEW_AGENT: &str = "new_agent";
/// ts: src/modules/permissions/channel-approval.ts#CHOOSE_EXISTING_VALUE
pub const CHOOSE_EXISTING: &str = "choose_existing";
/// ts: src/modules/permissions/channel-approval.ts#REJECT_VALUE
pub const REJECT: &str = "reject";
/// ts: src/modules/permissions/channel-approval.ts#AGENT_ACCESS_SCOPE_WARNING
pub const ACCESS_WARNING: &str = "Anyone approved here can interact with the agent and potentially access anything \
                                  the agent can access, including other conversations' context, its workspace files \
                                  and memory, and any connected tools.";

/// The cards that asked about one chat. A second card, to choose an agent, replaces the first,
/// whose buttons must do nothing from then on.
#[derive(Default)]
struct Cards {
    /// When the question was asked, and the card that stands for it.
    current: Option<(String, Option<String>)>,
    retired: HashSet<String>,
    /// The second card is on its way.
    is_sending: bool,
    /// The question whose second card went out, but neither it nor the first can be told apart.
    blocked: Option<String>,
}

/// The chat where an approver was asked for the name of a new agent.
#[derive(Clone, PartialEq)]
struct NamePrompt {
    messaging_group_id: String,
    channel_type: String,
    platform_id: String,
    instance: String,
}

impl NamePrompt {
    fn is_from(&self, event: &InboundEvent) -> bool {
        event.channel_type == self.channel_type
            && event.platform_id == self.platform_id
            && event.channel_key() == self.instance
    }
}

/// What of this lives only in memory.
#[derive(Default)]
pub struct Registrations {
    cards: RefCell<HashMap<String, Cards>>,
    /// By approver.
    names: RefCell<HashMap<String, Rc<NamePrompt>>>,
}

impl Registrations {
    /// Forget this question, but not one that was asked after it.
    fn forget_name_prompt(&self, user: &str, prompt: &Rc<NamePrompt>) {
        let mut names = self.names.borrow_mut();
        if names.get(user).is_some_and(|current| Rc::ptr_eq(current, prompt)) {
            names.remove(user);
        }
    }
}

fn list_of_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [one, other] => format!("{one} and {other}"),
        [most @ .., last] => format!("{}, and {last}", most.join(", ")),
    }
}

/// What the card asks. `rule` says when the agent would answer.
fn question(
    conversation: &Conversation,
    chat: &MessagingGroup,
    sender: (Option<&str>, Option<&str>),
    rule: Option<String>,
) -> String {
    let (sender_name, sender_id) = sender;
    let channel = &chat.channel_type;
    let who = sender_name.map_or_else(|| "Someone".into(), quote_for_card);
    let note = rule.map(|rule| format!(" If connected, the agent {rule}.")).unwrap_or_default();
    let (event, thing) = match conversation.kind.as_str() {
        "channel" => {
            let place = match &chat.name {
                Some(name) => format!("{} on {channel}", quote_for_card(name)),
                None => format!("a {channel} channel"),
            };
            (format!("mentioned your bot in {place}"), "this channel")
        }
        "group_dm" => {
            let names = &conversation.participant_names;
            let ids = Some(&conversation.participant_ids).filter(|ids| ids.len() == names.len());
            let is_sender = |(at, name): &(usize, &String)| match (sender_id, ids) {
                (Some(id), Some(ids)) => ids[*at] == id,
                _ => Some(name.to_lowercase()) == sender_name.map(str::to_lowercase),
            };
            let others = names.iter().enumerate().filter(|other| !is_sender(other));
            let others = list_of_names(&others.map(|(_, name)| quote_for_card(name)).collect::<Vec<_>>());
            let with = if others.is_empty() { others } else { format!(" with {others}") };
            (format!("mentioned your bot in a group chat{with} on {channel}"), "this group chat")
        }
        _ => (format!("sent your bot a DM on {channel}"), "it"),
    };
    format!("{who} {event}.{note} {ACCESS_WARNING} How would you like to handle {thing}?")
}

/// Works on the cards that are open.
type WithCards<'a> = &'a dyn Fn(&dyn Fn(&mut Cards));

impl Host {
    /// Those of the agents that this approver administers.
    fn agents_of(&self, approver: &str) -> Result<Vec<AgentGroup>> {
        let mut agents = self.db.agent_groups()?;
        let mut problem = None;
        agents.retain(|agent| {
            self.db.has_admin_privilege(approver, &agent.id).unwrap_or_else(|error| {
                problem = Some(error);
                false
            })
        });
        problem.map_or(Ok(agents), Err)
    }

    /// ts: src/modules/permissions/channel-approval.ts#describeResolvedRule
    fn engagement_rule(&self, chat: &MessagingGroup, is_group: bool, agent_name: &str) -> Option<String> {
        let channel = Some(chat.channel_type.as_str());
        let defaults = self.channels.wiring_defaults(&chat.instance, channel, is_group, agent_name).ok()?;
        Some(match defaults.engage_pattern.as_deref() {
            None if is_group => "will respond to @-mentions in this group".into(),
            None => "will respond to @-mentions".into(),
            Some(".") => "will respond to all messages".into(),
            Some(pattern) => format!("will respond to messages matching `{}`", escape_invisibles(pattern)),
        })
    }

    /// The platform's own word for what the chat is. A chat without a name gets its name from it.
    async fn look_up_conversation(&self, chat: &mut MessagingGroup) -> Result<Option<Conversation>> {
        let Some(channel) = self.channels.find(&chat.instance) else { return Ok(None) };
        let mut found = None;
        if channel.can(Ability::ResolveConversation) {
            found = channel.resolve_conversation(&chat.platform_id).await.ok().flatten();
        }
        if chat.name.is_some() {
            return Ok(found);
        }
        let mut name = found.as_ref().and_then(|found| found.name.clone()).filter(|name| !name.is_empty());
        if name.is_none() && channel.can(Ability::ResolveChannelName) {
            name = channel.resolve_channel_name(&chat.platform_id).await.ok().flatten();
        }
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            self.db.update_messaging_group(&chat.id, &[("name", &name)])?;
            chat.name = Some(name);
        }
        Ok(found)
    }

    /// ts: src/modules/permissions/channel-approval.ts#requestChannelApproval
    pub(crate) async fn request_registration(self: &Rc<Self>, chat_id: &str, event: &InboundEvent) -> Result<()> {
        let mut fields = json!({"messagingGroupId": chat_id});
        if self.db.channel_approval(chat_id)?.is_some() {
            log::debug("Channel registration already in flight — dropping retry", fields);
            return Ok(());
        }
        let Some(mut chat) = self.db.messaging_group(chat_id)? else { return Ok(()) };
        let agents = self.db.agent_groups()?;
        let Some(first) = agents.first() else {
            log::warn("Channel registration skipped — no agent groups configured. Run /init-first-agent.", fields);
            return Ok(());
        };
        let approvers = self.approvers(Some(&first.id))?;
        if approvers.is_empty() {
            fields["targetAgentGroupId"] = json!(first.id);
            log::warn("Channel registration skipped — no owner or admin configured", fields);
            return Ok(());
        }
        let found = self.look_up_conversation(&mut chat).await?;
        let origin = Some((chat.channel_type.as_str(), chat.instance.as_str()));
        let Some((approver, target)) = self.reach_approver(&approvers, origin).await? else {
            fields["targetAgentGroupId"] = json!(first.id);
            log::warn("Channel registration skipped — no DM channel for any approver", fields);
            return Ok(());
        };
        let is_group = event.message.is_group.unwrap_or(chat.is_group);
        let fallback = if is_group { "channel" } else { "direct" };
        let conversation = found.unwrap_or_else(|| Conversation { kind: fallback.into(), ..Default::default() });
        let title = match conversation.kind.as_str() {
            "channel" => "📣 Bot mentioned in new channel",
            "group_dm" => "👥 Bot mentioned in new group chat",
            _ => "💬 New direct message",
        };
        let content: Value = serde_json::from_str(&event.message.content).unwrap_or_default();
        let sender_name = content["senderName"].as_str().or(content["sender"].as_str()).filter(|name| !name.is_empty());
        let rule = self.engagement_rule(&chat, is_group, &first.name);
        let question = question(&conversation, &chat, (sender_name, content["senderId"].as_str()), rule);
        let options = normalize_options(&self.registration_options(&approver)?);
        let created_at = date::now_iso();
        self.db.create_channel_approval(&PendingChannelApproval {
            messaging_group_id: chat_id.into(),
            agent_group_id: first.id.clone(),
            original_message: serde_json::to_string(event)?,
            approver_user_id: approver.clone(),
            created_at: created_at.clone(),
            title: title.into(),
            question: question.clone(),
            options_json: serde_json::to_string(&options)?,
        })?;
        let card = json!({"type": "ask_question", "questionId": chat_id, "title": title, "question": question,
            "options": options});
        match self.send_to(&target, None, card).await {
            Ok(message_id) => {
                self.registrations.cards.borrow_mut().entry(chat_id.into()).or_default().current =
                    Some((created_at, message_id));
                fields["agentGroupCount"] = json!(agents.len());
                fields["approver"] = json!(approver);
                log::info("Channel registration card delivered", fields);
            }
            Err(error) => {
                fields["err"] = log::err(&error);
                log::error("Channel registration card delivery failed", fields);
            }
        }
        Ok(())
    }

    fn registration_options(&self, approver: &str) -> Result<Vec<Value>> {
        let agents = self.agents_of(approver)?;
        let mut options = vec![
            json!({"label": "Connect new agent", "selectedLabel": "🆕 Connecting new agent…", "value": NEW_AGENT}),
            json!({"label": "Reject", "selectedLabel": "🙅 Rejected", "value": REJECT, "style": "danger"}),
        ];
        if let [agent] = &agents[..] {
            options.insert(
                0,
                json!({"label": format!("Connect to {}", agent.name),
                    "selectedLabel": format!("✅ Connected to {}", quote_for_card(&agent.name)),
                    "value": format!("{CONNECT_PREFIX}{}", agent.id), "style": "primary"}),
            );
        } else if !agents.is_empty() {
            let choose =
                json!({"label": "Choose existing agent", "selectedLabel": "📋 Choosing…", "value": CHOOSE_EXISTING});
            options.insert(0, choose);
        }
        Ok(options)
    }

    /// ts: src/modules/permissions/channel-approval.ts#buildAgentSelectionOptions
    fn agent_options(&self, approver: &str) -> Result<Vec<NormalizedOption>> {
        let connect = |agent: AgentGroup| {
            json!({"label": agent.name, "selectedLabel": format!("✅ Connected to {}", quote_for_card(&agent.name)),
                "value": format!("{CONNECT_PREFIX}{}", agent.id)})
        };
        let mut options: Vec<Value> = self.agents_of(approver)?.into_iter().map(connect).collect();
        options.push(json!({"label": "Cancel", "selectedLabel": "🙅 Cancelled", "value": REJECT}));
        Ok(normalize_options(&options))
    }

    /// A click on one of the cards.
    ///
    /// ts: src/modules/permissions/guard.ts#channelsRegister
    pub(crate) async fn answer_channel_approval(
        self: &Rc<Self>,
        row: PendingChannelApproval,
        response: &Response,
        card: &mut Card,
    ) -> Result<Outcome> {
        let chat_id = row.messaging_group_id.as_str();
        let mut fields = json!({"messagingGroupId": chat_id});
        let clicker = response.user();
        let may_answer = match &clicker {
            Some(user) => *user == row.approver_user_id || self.db.has_admin_privilege(user, &row.agent_group_id)?,
            None => false,
        };
        let Some(approver) = clicker.clone().filter(|_| may_answer) else {
            fields["clickerId"] = json!(clicker);
            fields["expectedApprover"] = json!(row.approver_user_id);
            log::warn("Channel registration click rejected — unauthorized clicker", fields);
            return Ok(Outcome::Refused);
        };
        if self.is_old_card(&row, response.message_id.as_deref()) {
            return Ok(Outcome::Ignored);
        }
        match response.value.as_str() {
            REJECT => {
                let is_first = self.db.transaction(|| {
                    let is_first = self.db.delete_channel_approval(chat_id)?;
                    if is_first {
                        self.db.set_messaging_group_denied(chat_id, Some(&date::now_iso()))?;
                    }
                    Ok(is_first)
                })?;
                if !is_first {
                    return Ok(Outcome::Ignored);
                }
                fields["approverId"] = json!(approver);
                log::info("Channel registration denied", fields);
                Ok(Outcome::Accepted)
            }
            CHOOSE_EXISTING => self.offer_agents(&row, response, &approver).await,
            NEW_AGENT => self.ask_for_name(&row, response).await,
            value => {
                let Some(agent_id) = value.strip_prefix(CONNECT_PREFIX) else {
                    fields["value"] = json!(value);
                    log::warn("Channel registration: unknown response value", fields);
                    return Ok(Outcome::Ignored);
                };
                fields["targetAgentGroupId"] = json!(agent_id);
                if self.db.agent_group(agent_id)?.is_none() {
                    log::error("Channel registration: target agent group no longer exists", fields);
                    let is_first = self.db.delete_channel_approval(chat_id)?;
                    return Ok(if is_first { Outcome::Closed } else { Outcome::Ignored });
                }
                if !self.db.has_admin_privilege(&approver, agent_id)? {
                    fields["approverId"] = json!(approver);
                    let what = "Channel registration: target agent group rejected for unauthorized approver";
                    log::warn(what, fields);
                    return Ok(Outcome::Refused);
                }
                self.connect_channel(&row, agent_id, &approver, card).await
            }
        }
    }

    fn is_old_card(&self, row: &PendingChannelApproval, message_id: Option<&str>) -> bool {
        let cards = self.registrations.cards.borrow();
        let Some(cards) = cards.get(&row.messaging_group_id) else { return false };
        if let Some(blocked) = &cards.blocked {
            let is_current = message_id.is_some_and(
                |id| matches!(&cards.current, Some((at, Some(card))) if *at == row.created_at && card == id),
            );
            if *blocked == row.created_at || !is_current {
                return true;
            }
        }
        message_id.is_some_and(|id| cards.is_sending || cards.retired.contains(id))
    }

    /// Where the approver gets what follows their click.
    async fn approver_chat(&self, row: &PendingChannelApproval, response: &Response) -> Result<Option<MessagingGroup>> {
        let origin = self.db.messaging_group(&row.messaging_group_id)?;
        let instance = origin.filter(|chat| chat.channel_type == response.channel_type).map(|chat| chat.instance);
        let chat = self.direct_chat(&row.approver_user_id, instance.as_deref()).await?;
        if chat.is_none() {
            let fields = json!({"messagingGroupId": row.messaging_group_id, "approverUserId": row.approver_user_id});
            log::error("Channel registration: no DM channel for approver", fields);
        }
        Ok(chat)
    }

    /// Replace the card with one that lists the agents.
    async fn offer_agents(
        self: &Rc<Self>,
        row: &PendingChannelApproval,
        response: &Response,
        approver: &str,
    ) -> Result<Outcome> {
        let chat_id = &row.messaging_group_id;
        let with_cards = |change: &dyn Fn(&mut Cards)| {
            change(self.registrations.cards.borrow_mut().entry(chat_id.clone()).or_default());
        };
        if self.registrations.cards.borrow().get(chat_id).is_some_and(|cards| cards.is_sending) {
            return Ok(Outcome::Ignored);
        }
        with_cards(&|cards| cards.is_sending = true);
        let outcome = self.send_agent_card(row, response, approver, &with_cards).await;
        with_cards(&|cards| cards.is_sending = false);
        outcome
    }

    async fn send_agent_card(
        self: &Rc<Self>,
        row: &PendingChannelApproval,
        response: &Response,
        approver: &str,
        with_cards: WithCards<'_>,
    ) -> Result<Outcome> {
        let chat_id = &row.messaging_group_id;
        let fields = |error| json!({"messagingGroupId": chat_id, "err": log::err(error)});
        let Some(target) = self.approver_chat(row, response).await? else { return Ok(Outcome::Ignored) };
        let options = self.agent_options(approver)?;
        let title = "📋 Choose an agent";
        let question = format!("Which agent should handle this channel? {ACCESS_WARNING}");
        let card = json!({"type": "ask_question", "questionId": chat_id, "title": title, "question": question,
            "options": options});
        let new_card = match self.send_to(&target, None, card).await {
            Ok(id) => id,
            Err(error) => {
                // The first card keeps its buttons for another try.
                let what = "Channel registration: agent-selection card delivery failed";
                log::error(what, fields(&error));
                return Ok(Outcome::Ignored);
            }
        };
        let old_card = response.message_id.clone();
        with_cards(&|cards| cards.retired.extend(old_card.clone()));
        let stored = self.db.update_channel_approval_card(row, title, &question, &json!(options));
        let first_still_counts = match stored {
            Ok(true) => {
                with_cards(&|cards| cards.current = Some((row.created_at.clone(), new_card.clone())));
                return Ok(Outcome::Accepted);
            }
            Ok(false) => false,
            Err(error) => {
                log::error("Channel registration: agent-selection card options not stored", fields(&error));
                let current = self.db.channel_approval(chat_id).ok().flatten();
                current.is_some_and(|now| now.created_at == row.created_at && now.options_json == row.options_json)
            }
        };
        with_cards(&|cards| match &new_card {
            None => cards.blocked = Some(row.created_at.clone()),
            Some(id) => {
                cards.retired.insert(id.clone());
                if first_still_counts && let Some(old) = &old_card {
                    cards.retired.remove(old);
                }
            }
        });
        Ok(Outcome::Ignored)
    }

    async fn ask_for_name(self: &Rc<Self>, row: &PendingChannelApproval, response: &Response) -> Result<Outcome> {
        let Some(target) = self.approver_chat(row, response).await? else { return Ok(Outcome::Ignored) };
        let prompt = Rc::new(NamePrompt {
            messaging_group_id: row.messaging_group_id.clone(),
            channel_type: target.channel_type.clone(),
            platform_id: target.platform_id.clone(),
            instance: target.instance.clone(),
        });
        self.registrations.names.borrow_mut().insert(row.approver_user_id.clone(), prompt.clone());
        let text = "Reply with the name for your new agent:";
        if let Err(error) = self.send_to(&target, None, json!({"text": text})).await {
            let fields = json!({"messagingGroupId": row.messaging_group_id, "err": log::err(&error)});
            log::error("Channel registration: name prompt delivery failed", fields);
            self.registrations.forget_name_prompt(&row.approver_user_id, &prompt);
            return Ok(Outcome::Ignored);
        }
        Ok(Outcome::Accepted)
    }

    /// Whether the message was a name for a new agent, and not one for an agent.
    pub(crate) async fn take_agent_name(self: &Rc<Self>, event: &InboundEvent) -> Result<bool> {
        if !self.registrations.names.borrow().values().any(|prompt| prompt.is_from(event)) {
            return Ok(false);
        }
        let Some(user) = self.sender_of(event)? else { return Ok(false) };
        let prompt = self.registrations.names.borrow().get(&user).filter(|prompt| prompt.is_from(event)).cloned();
        let Some(prompt) = prompt else { return Ok(false) };
        self.registrations.names.borrow_mut().remove(&user);
        let content: Value = serde_json::from_str(&event.message.content).unwrap_or_default();
        let name = string::trim(content["text"].as_str().unwrap_or_default());
        if name.is_empty() {
            log::warn("Channel registration: empty name reply, ignoring", json!({"userId": user}));
            return Ok(true);
        }
        let Some(row) = self.db.channel_approval(&prompt.messaging_group_id)? else { return Ok(true) };
        let reply = async |text: String| {
            let route = Route {
                channel_type: &event.channel_type,
                instance: event.instance.as_deref(),
                platform_id: &event.platform_id,
                thread_id: None,
            };
            self.channels.deliver(route, Outgoing::new("chat-sdk", json!({"text": text}))).await
        };
        let agent = match self.create_agent_called(name)? {
            Ok(agent) => agent,
            Err(why) => {
                self.registrations.names.borrow_mut().insert(user.clone(), prompt.clone());
                let text =
                    format!("⚠️ Cannot create agent \"{name}\": {why}. Nothing was created. Reply with another name:");
                if let Err(error) = reply(text).await {
                    let fields = json!({"messagingGroupId": row.messaging_group_id, "err": log::err(&error)});
                    log::error("Channel registration: name re-prompt delivery failed", fields);
                    self.registrations.forget_name_prompt(&user, &prompt);
                }
                return Ok(true);
            }
        };
        log::info(
            "Channel registration: new agent group created",
            json!({"messagingGroupId": row.messaging_group_id, "agentGroupId": agent.id, "agentName": agent.name,
                "folder": agent.folder}),
        );
        let outcome = self.connect_channel(&row, &agent.id, &user, &mut Card::none()).await?;
        let _ = reply(if outcome == Outcome::Accepted {
            format!("✅ Agent \"{}\" created and connected.", agent.name)
        } else {
            format!(
                "⚠️ Agent \"{}\" was created but the channel couldn't be connected — check the host logs.",
                agent.name
            )
        })
        .await;
        Ok(true)
    }

    /// ts: src/modules/permissions/channel-approval.ts#createNewAgentGroup
    ///
    /// The inner error is for the person: the name can't be used.
    fn create_agent_called(&self, name: &str) -> Result<Result<AgentGroup, String>> {
        let is_taken = |folder: &str| Ok(self.db.agent_group_by_folder(folder)?.is_some());
        let folder = match new_group_folder(&self.config.groups_dir(), &normalize_name(name), is_taken) {
            Ok(folder) => folder,
            Err(error) => {
                let fields = json!({"name": name, "why": error.to_string()});
                log::warn("Channel registration: new agent refused, invalid folder", fields);
                return Ok(Err(error.to_string()));
            }
        };
        let agent = AgentGroup {
            id: id::stamped("ag"),
            name: name.into(),
            folder,
            agent_provider: None,
            created_at: date::now_iso(),
        };
        self.db.create_agent_group(&agent)?;
        self.init_group_files(&agent, None, None)?;
        Ok(Ok(agent))
    }

    /// Wire the chat to the agent, let the sender in, and route the message that started it.
    async fn connect_channel(
        self: &Rc<Self>,
        row: &PendingChannelApproval,
        agent_group_id: &str,
        approver: &str,
        card: &mut Card,
    ) -> Result<Outcome> {
        let chat_id = &row.messaging_group_id;
        let chat = self.db.messaging_group(chat_id)?;
        let agent_name = self.db.agent_group(agent_group_id)?.map(|agent| agent.name).unwrap_or_default();
        let prepared =
            serde_json::from_str::<InboundEvent>(&row.original_message).map_err(Into::into).and_then(|event| {
                let channel_type = chat.as_ref().map_or(&event.channel_type, |chat| &chat.channel_type);
                let key = chat.as_ref().map_or(channel_type, |chat| &chat.instance);
                let is_group = event.message.is_group.unwrap_or(chat.as_ref().is_some_and(|chat| chat.is_group));
                let defaults = self.channels.wiring_defaults(key, Some(channel_type), is_group, &agent_name)?;
                Ok((event, defaults))
            });
        let (event, defaults) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let fields = json!({"messagingGroupId": chat_id, "err": log::err(&error)});
                log::error("Channel registration: stored event or channel defaults unusable", fields);
                self.db.delete_channel_approval(chat_id)?;
                return Ok(Outcome::Closed);
            }
        };
        let wiring_id = id::stamped("mga");
        let is_first = self.db.transaction(|| {
            if !self.db.delete_channel_approval(chat_id)? {
                return Ok(false);
            }
            self.db.create_wiring(&Wiring {
                id: wiring_id.clone(),
                messaging_group_id: chat_id.clone(),
                agent_group_id: agent_group_id.into(),
                engage_mode: defaults.engage_mode.clone(),
                engage_pattern: defaults.engage_pattern.clone(),
                sender_scope: "known".into(),
                ignored_message_policy: "accumulate".into(),
                session_mode: "shared".into(),
                priority: Number::default(),
                threads: None,
                created_at: date::now_iso(),
            })?;
            if let Some(sender) = self.sender_of(&event)? {
                self.db.add_member(&AgentGroupMember {
                    user_id: sender,
                    agent_group_id: agent_group_id.into(),
                    added_by: Some(approver.into()),
                    added_at: date::now_iso(),
                })?;
            }
            Ok(true)
        })?;
        if !is_first {
            return Ok(Outcome::Ignored);
        }
        card.accept();
        log::info(
            "Channel registration approved — wiring created",
            json!({"messagingGroupId": chat_id, "agentGroupId": agent_group_id, "mgaId": wiring_id,
                "engageMode": defaults.engage_mode, "approverId": approver}),
        );
        self.replay(&row.original_message, chat_id).await;
        Ok(Outcome::Accepted)
    }
}
