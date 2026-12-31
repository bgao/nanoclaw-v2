//! Delivery: takes what agents wrote from their outboxes to the chats it is for.
use crate::agents::messages::AgentMessage;
use crate::channels::{Outgoing, Route, ThreadGone};
use crate::db::agent_groups::AgentGroup;
use crate::db::destinations::TargetType;
use crate::db::messaging_groups::MessagingGroup;
use crate::db::pending::PendingQuestion;
use crate::db::sessions::{Session, TASKS_SYSTEM_THREAD_ID, is_task_thread};
use crate::host::Host;
use anyhow::{Context, Result, anyhow, bail};
use jsrt::{Value, date, json};
use nanoclaw_core::ask_question::normalize_options;
use nanoclaw_core::log;
use nanoclaw_core::mailbox::paths::Side;
use nanoclaw_core::mailbox::{Commits, OutboundDelivery};
use nanoclaw_core::task_content::parse_task_content;
use rusqlite::params;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, spawn_local};
use tokio::time::{sleep, timeout};

const MAX_ATTEMPTS: i64 = 3;
const CONCURRENCY: usize = 8;
/// Past this, a message is set aside and the next ones wait no longer.
const DEADLINE: Duration = Duration::from_secs(60);
/// Past this, one session's messages no longer hold up the others'.
const TICK_WAIT: Duration = Duration::from_secs(5);
/// A pause between two notices, so that an agent that writes without end cannot keep the host busy.
const NOTICE_PAUSE: Duration = Duration::from_millis(10);
const GIVE_UP: Duration = Duration::from_secs(60 * 60);
const MAX_PARKED: usize = 3;
const THREAD_GONE_NOTE: &str = "_(Posted here because the original thread was deleted.)_";

#[derive(Default)]
pub struct Deliveries {
    /// Tells when a container has written to its outbox. Empty until deliveries start.
    commits: OnceCell<Commits>,
    /// Sessions whose outbox is being emptied now.
    busy: RefCell<HashMap<String, Pass>>,
    /// Messages that could not be sent and are due for another try.
    failed: RefCell<HashSet<String>>,
    /// Messages of each session that passed their deadline and may still arrive.
    parked: RefCell<HashMap<String, HashSet<String>>>,
    /// How many sessions are still being emptied after their turn.
    late: Cell<usize>,
    is_stopped: Cell<bool>,
}
impl Deliveries {
    pub fn stop(&self) {
        self.is_stopped.set(true);
    }
    fn unpark(&self, session_id: &str, message_id: &str) {
        let mut parked = self.parked.borrow_mut();
        if let Some(messages) = parked.get_mut(session_id) {
            messages.remove(message_id);
            if messages.is_empty() {
                parked.remove(session_id);
            }
        }
    }
}

/// Why an outbox is looked at.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Cause {
    /// It is time to. Only then is a message that failed tried again, or its few attempts would
    /// all be over in a moment.
    Timer,
    /// The container has written something.
    Notice,
}

/// One time that an outbox is emptied, and why it has to be again.
struct Pass {
    cause: Cause,
    next: Option<Cause>,
}

type Sending = JoinHandle<Result<Option<String>>>;
fn sent(done: Result<Result<Option<String>>, tokio::task::JoinError>) -> Result<Option<String>> {
    done.map_err(|error| anyhow!(error))?
}

/// ts: src/delivery.ts#withPlatformMessageId
///
/// Agents know a message by an id with their own at the end. The platform does not.
pub fn with_platform_message_id(content: &Value, agent_group_id: &str) -> Value {
    let mut content = content.clone();
    let id = content["messageId"].as_str().and_then(|id| id.strip_suffix(agent_group_id)?.strip_suffix(':'));
    if let Some(id) = id.filter(|_| jsrt::json::truthy(&content["operation"])).map(String::from) {
        content["messageId"] = json!(id);
    }
    content
}

/// Say why the message is not in its thread.
fn with_thread_gone_note(mut content: Value) -> Value {
    let is_question = content["type"] == "ask_question";
    let key = match () {
        () if is_question => "question",
        () if jsrt::json::truthy(&content["markdown"]) => "markdown",
        () => "text",
    };
    if !is_question && !jsrt::json::truthy(&content[key]) {
        return content;
    }
    content[key] = json!(match content[key].as_str().filter(|text| !text.is_empty()) {
        Some(text) => format!("{THREAD_GONE_NOTE}\n\n{text}"),
        None => THREAD_GONE_NOTE.into(),
    });
    content
}

impl Host {
    /// ts: src/delivery.ts#{startActiveDeliveryPoll,startSweepDeliveryPoll}
    ///
    /// Look at an outbox as soon as its container has written to it. Also look every second at the
    /// sessions with a container, every minute at all of them: for what is due later, what failed,
    /// and where there is no notice.
    pub fn start_deliveries(self: &Rc<Self>) {
        spawn_local(self.clone().deliver_at_notice());
        spawn_local(self.clone().poll_outboxes("Active", Duration::from_secs(1)));
        spawn_local(self.clone().poll_outboxes("Sweep", Duration::from_secs(60)));
    }

    /// Watch the outbox of a container that is about to start. It may answer before the next look
    /// at all of them.
    pub(crate) fn watch_outbox(&self, session: &Session) {
        if let Some(commits) = self.deliveries.commits.get() {
            commits.watch(session.id.clone(), &self.session_dir(&session.agent_group_id, &session.id));
        }
    }

    async fn deliver_at_notice(self: Rc<Self>) {
        let commits = self.deliveries.commits.get_or_init(|| Commits::new(Side::Outbound));
        loop {
            let written = commits.next().await;
            if self.deliveries.is_stopped.get() {
                return;
            }
            let sessions = written.iter().filter_map(|id| self.db.session(id).ok().flatten()).collect();
            let host = self.clone();
            // Not awaited: a slow chat must not hold up the others.
            spawn_local(async move { host.deliver_to_sessions(sessions, Cause::Notice).await });
            sleep(NOTICE_PAUSE).await;
        }
    }

    async fn poll_outboxes(self: Rc<Self>, name: &'static str, interval: Duration) {
        while !self.deliveries.is_stopped.get() {
            let started = Instant::now();
            let sessions = if name == "Active" { self.db.running_sessions() } else { self.db.active_sessions() };
            match sessions {
                Ok(sessions) => {
                    // Before looking, so that nothing is written unseen in between.
                    if let Some(commits) = self.deliveries.commits.get().filter(|_| name == "Active") {
                        let folder = |s: &Session| (s.id.clone(), self.session_dir(&s.agent_group_id, &s.id));
                        commits.watch_only(sessions.iter().map(folder));
                    }
                    self.deliver_to_sessions(sessions, Cause::Timer).await;
                }
                Err(error) => log::error(&format!("{name} delivery poll error"), json!({"err": log::err(&error)})),
            }
            sleep(interval.saturating_sub(started.elapsed()).max(interval / 10)).await;
        }
    }

    /// ts: src/delivery.ts#deliverToSessions
    pub(crate) async fn deliver_to_sessions(self: &Rc<Self>, sessions: Vec<Session>, cause: Cause) {
        let turns = Rc::new(Semaphore::new(CONCURRENCY));
        let mut tasks = Vec::new();
        for session in sessions {
            let (host, turns) = (self.clone(), turns.clone());
            tasks.push(spawn_local(async move {
                let _turn = turns.acquire().await;
                let drain = host.clone();
                let mut drain = spawn_local(async move { drain.deliver_messages(&session, cause).await });
                if timeout(TICK_WAIT, &mut drain).await.is_ok() {
                    return;
                }
                let late = &host.deliveries.late;
                if late.get() >= CONCURRENCY {
                    let _ = drain.await;
                    return;
                }
                late.set(late.get() + 1);
                let host = host.clone();
                spawn_local(async move {
                    let _ = drain.await;
                    host.deliveries.late.set(host.deliveries.late.get() - 1);
                });
            }));
        }
        for task in tasks {
            let _ = task.await;
        }
    }

    /// ts: src/delivery.ts#deliverSessionMessages
    ///
    /// Empty a session's outbox. If that is happening already, a notice makes it look once more.
    /// So does the timer, but not when the timer started it: a slow send would then use up its
    /// attempts one right after the other.
    pub(crate) async fn deliver_messages(self: &Rc<Self>, session: &Session, mut cause: Cause) {
        if let Some(pass) = self.deliveries.busy.borrow_mut().get_mut(&session.id) {
            match cause {
                Cause::Notice => pass.next = pass.next.or(Some(Cause::Notice)),
                Cause::Timer if pass.cause == Cause::Notice => pass.next = Some(Cause::Timer),
                Cause::Timer => {}
            }
            return;
        }
        loop {
            self.deliveries.busy.borrow_mut().insert(session.id.clone(), Pass { cause, next: None });
            if let Err(error) = self.empty_outbox(session, cause).await {
                let fields = json!({"agentGroupId": session.agent_group_id, "sessionId": session.id,
                    "err": log::err(&error)});
                log::error("Session mailbox delivery failed", fields);
            }
            let next = self.deliveries.busy.borrow_mut().remove(&session.id).and_then(|pass| pass.next);
            match next {
                Some(next) if !self.deliveries.is_stopped.get() => cause = next,
                _ => return,
            }
        }
    }

    async fn empty_outbox(self: &Rc<Self>, session: &Session, cause: Cause) -> Result<()> {
        let Some(agent) = self.db.agent_group(&session.agent_group_id)? else { return Ok(()) };
        let mut skipped = self.deliveries.parked.borrow().get(&session.id).cloned().unwrap_or_default();
        if skipped.len() >= MAX_PARKED {
            return Ok(());
        }
        if cause == Cause::Notice {
            skipped.extend(self.deliveries.failed.borrow().iter().cloned());
        }
        let pending = {
            let Some(mailbox) = self.existing_mailbox(&agent.id, &session.id)? else { return Ok(()) };
            skipped.extend(mailbox.delivered_ids()?);
            mailbox.due_messages(&skipped)?
        };
        for message in pending {
            let (host, owned, to_send) = (self.clone(), session.clone(), message.clone());
            let mut sending = spawn_local(async move { host.deliver_message(to_send, &owned).await });
            match timeout(DEADLINE, &mut sending).await {
                Ok(done) => self.settle_delivery(&message, session, &agent, sent(done)),
                Err(_) => {
                    self.park(message, session, agent, sending);
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Record how a delivery went.
    fn settle_delivery(
        self: &Rc<Self>,
        message: &OutboundDelivery,
        session: &Session,
        agent: &AgentGroup,
        done: Result<Option<String>>,
    ) {
        let done = done.and_then(|platform_id| {
            if let Some(mailbox) = self.existing_mailbox(&agent.id, &session.id)? {
                mailbox.mark_delivered(&message.id, platform_id.as_deref())?;
            }
            Ok(platform_id)
        });
        match done {
            Err(error) => self.fail_delivery(message, session, agent, &error),
            Ok(platform_id) => {
                self.clear_attempts(&message.id);
                if message.kind == "system" || message.channel_type.as_deref() == Some("agent") {
                    return;
                }
                self.pause_typing(&session.id);
                if message.kind != "task_log" {
                    self.echo_outbound(message, platform_id.as_deref(), session, agent);
                }
            }
        }
    }

    fn clear_attempts(&self, message_id: &str) {
        self.deliveries.failed.borrow_mut().remove(message_id);
        if let Err(error) = self.db.clear_delivery_attempt(message_id) {
            let fields = json!({"messageId": message_id, "err": log::err(&error)});
            log::warn("Failed to clear delivery attempt row", fields);
        }
    }

    fn fail_delivery(&self, message: &OutboundDelivery, session: &Session, agent: &AgentGroup, error: &anyhow::Error) {
        let why = error.to_string();
        let counted = self.db.record_delivery_attempt(&message.id, &session.id, &date::now_iso(), None, Some(&why));
        let mut fields = json!({"messageId": message.id, "sessionId": session.id});
        if let Err(error) = &counted {
            fields["err"] = log::err(error);
            log::error("Failed to record delivery attempt — retrying next poll without a count", fields.clone());
        }
        let attempts = counted.ok();
        fields["err"] = log::err(error);
        if attempts.is_some_and(|attempts| attempts >= MAX_ATTEMPTS) {
            fields["attempts"] = json!(attempts);
            log::error("Message delivery failed permanently, giving up", fields);
            self.mark_failed(&message.id, session, agent);
        } else {
            self.deliveries.failed.borrow_mut().insert(message.id.clone());
            fields["attempt"] = json!(attempts);
            fields["maxAttempts"] = json!(MAX_ATTEMPTS);
            log::warn("Message delivery failed, will retry", fields);
        }
    }

    fn mark_failed(&self, message_id: &str, session: &Session, agent: &AgentGroup) {
        let mark = || match self.existing_mailbox(&agent.id, &session.id)? {
            Some(mailbox) => mailbox.mark_delivery_failed(message_id),
            None => Ok(()),
        };
        match mark() {
            Ok(()) => self.clear_attempts(message_id),
            Err(error) => {
                let fields = json!({"messageId": message_id, "sessionId": session.id, "err": log::err(&error)});
                log::error("Failed to record permanent delivery failure", fields);
            }
        }
    }

    ///
    /// Set a slow message aside. It counts as sent once it arrives, and is not sent twice.
    fn park(self: &Rc<Self>, message: OutboundDelivery, session: &Session, agent: AgentGroup, mut sending: Sending) {
        self.deliveries.parked.borrow_mut().entry(session.id.clone()).or_default().insert(message.id.clone());
        let fields = json!({"messageId": message.id, "sessionId": session.id, "channelType": message.channel_type,
            "deadlineMs": DEADLINE.as_millis() as u64});
        if message.kind == "system" {
            log::info("System action still running past the delivery deadline, parked until it settles", fields);
        } else {
            log::warn("Message delivery passed its deadline, parked until the send settles", fields);
        }
        let (host, session) = (self.clone(), session.clone());
        spawn_local(async move {
            let mut fields = json!({"messageId": message.id, "sessionId": session.id});
            if let Ok(done) = timeout(GIVE_UP, &mut sending).await {
                let done = sent(done);
                let has_landed = done.is_ok();
                host.settle_delivery(&message, &session, &agent, done);
                if has_landed {
                    log::info("Overdue message delivery landed", fields);
                }
                host.deliveries.unpark(&session.id, &message.id);
                return;
            }
            fields["giveUpMs"] = json!(GIVE_UP.as_millis() as u64);
            log::error("Parked delivery never settled, marking it failed", fields);
            host.mark_failed(&message.id, &session, &agent);
            host.deliveries.unpark(&session.id, &message.id);
            if let Ok(Ok(platform_id)) = sending.await {
                let fields = json!({"messageId": message.id, "sessionId": session.id, "platformMsgId": platform_id});
                log::warn("Parked send landed after the give-up, the row stays marked failed", fields);
            }
        });
    }

    ///
    /// The platform's id for the message, when it gives one.
    async fn deliver_message(
        self: &Rc<Self>,
        mut message: OutboundDelivery,
        session: &Session,
    ) -> Result<Option<String>> {
        let content: Value = serde_json::from_str(&message.content)?;
        if message.kind == "system" {
            return self.run_system_action(content, session).await.map(|()| None);
        }
        if message.kind == "task_log" {
            self.log_task_run(&message.id, &content, session);
            return Ok(None);
        }
        if message.channel_type.as_deref() == Some("agent") {
            let to_agent = AgentMessage {
                id: message.id,
                to: message.platform_id,
                content: message.content,
                in_reply_to: message.in_reply_to,
            };
            return self.route_agent_message(to_agent, session, None).await.map(|()| None);
        }
        let set = |text: Option<String>| text.filter(|text| !text.is_empty());
        let address = set(message.channel_type.clone()).zip(set(message.platform_id.clone()));
        let mut chat = None;
        let mut is_origin_thread = false;
        if let Some((channel_type, platform_id)) = &address {
            let found = self.allowed_chat(session, channel_type, platform_id, &message.id)?;
            if message.thread_id.is_none() {
                message.thread_id = self.task_origin_thread(session, &found.id)?;
                is_origin_thread = message.thread_id.is_some();
            }
            chat = Some(found);
        }
        let is_question = content["type"] == "ask_question";
        let question_id = content["questionId"].as_str().filter(|id| is_question && !id.is_empty());
        if let Some(question_id) = question_id {
            self.remember_question(question_id, &content, &message, session)?;
        }
        let (Some((channel_type, platform_id)), Some(chat)) = (address, chat) else {
            log::warn("Message missing routing fields", json!({"id": message.id}));
            return Ok(None);
        };
        let names: Vec<&str> = content["files"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let files = self.read_outbox_files(&session.agent_group_id, &session.id, &message.id, &names);
        let mut shown = content.clone();
        if is_question {
            shown["fromAgent"] = json!(true);
        } else {
            shown = with_platform_message_id(&content, &session.agent_group_id);
        }
        let mut outgoing = Outgoing::new(&message.kind, shown);
        outgoing.delivery_id = Some(format!("{}:{}", session.id, message.id));
        let file_count = (!names.is_empty()).then_some(files.len());
        outgoing.files = files;
        let to = |thread_id| Route {
            channel_type: &channel_type,
            instance: Some(&chat.instance),
            platform_id: &platform_id,
            thread_id,
        };
        let first = self.channels.deliver(to(message.thread_id.as_deref()), outgoing.clone()).await;
        let platform_message_id = match first {
            Err(error) if is_origin_thread && error.is::<ThreadGone>() && content.get("operation").is_none() => {
                let fields = json!({"id": message.id, "threadId": message.thread_id});
                log::warn("Origin thread deleted; falling back to top-level channel", fields);
                outgoing.content = with_thread_gone_note(outgoing.content);
                let id = self.channels.deliver(to(None), outgoing).await?;
                if let Some(question_id) = question_id {
                    self.db.run(
                        "UPDATE pending_questions SET thread_id = NULL
                         WHERE question_id = ? AND session_id = ? AND message_out_id = ?",
                        params![question_id, session.id, message.id],
                    )?;
                }
                id
            }
            sent => sent?,
        };
        log::info(
            "Message delivered",
            json!({"id": message.id, "channelType": channel_type, "platformId": platform_id,
                "platformMsgId": platform_message_id, "fileCount": file_count}),
        );
        self.clear_outbox(&session.agent_group_id, &session.id, &message.id);
        Ok(platform_message_id)
    }

    /// The chat with this address, if the session's agent may send there.
    fn allowed_chat(
        &self,
        session: &Session,
        channel_type: &str,
        platform_id: &str,
        message_id: &str,
    ) -> Result<MessagingGroup> {
        let agent = &session.agent_group_id;
        let origin = session.messaging_group_id.as_deref().map(|id| self.db.messaging_group(id)).transpose()?.flatten();
        let origin = origin.filter(|chat| chat.channel_type == channel_type && chat.platform_id == platform_id);
        let chat = match origin {
            Some(chat) => Some(chat),
            None => match self.db.messaging_group_for_destination(agent, channel_type, platform_id)? {
                Some(chat) => Some(chat),
                None => self.db.messaging_group_at(channel_type, platform_id, None)?,
            },
        };
        let chat = chat.with_context(|| {
            format!("unknown messaging group for {channel_type}/{platform_id} (message {message_id})")
        })?;
        let shown = format!("{}/{}", chat.channel_type, chat.platform_id);
        if let Some(at) = chat.detached_at.as_deref().filter(|at| !at.is_empty()) {
            bail!("messaging group {} is detached (bot removed from {shown} at {at})", chat.id);
        }
        let is_origin = session.messaging_group_id.as_ref() == Some(&chat.id);
        if !is_origin && !self.db.has_destination(agent, TargetType::Channel, &chat.id)? {
            bail!("unauthorized channel destination: {agent} cannot send to {shown}");
        }
        Ok(chat)
    }

    ///
    /// The thread that a scheduled task was asked for in, if it was in this chat.
    fn task_origin_thread(&self, session: &Session, messaging_group_id: &str) -> Result<Option<String>> {
        let Some(series) = task_series(session) else { return Ok(None) };
        let Some(mailbox) = self.existing_mailbox(&session.agent_group_id, &session.id)? else { return Ok(None) };
        let Some(row) = mailbox.get_task(series)? else { return Ok(None) };
        let task = parse_task_content(&row.content);
        let Some(thread) = task.origin_thread_id.filter(|thread| !thread.is_empty()) else { return Ok(None) };
        let chat = match (task.origin_messaging_group_id, task.origin_session_id) {
            (Some(chat), _) => Some(chat),
            (None, Some(origin)) => self.db.session(&origin)?.and_then(|origin| origin.messaging_group_id),
            (None, None) => None,
        };
        Ok(chat.filter(|chat| chat == messaging_group_id).map(|_| thread))
    }

    fn log_task_run(&self, message_id: &str, content: &Value, session: &Session) {
        let mut fields = json!({"id": message_id, "sessionId": session.id});
        let Some(series) = task_series(session).filter(|_| session.messaging_group_id.is_none()) else {
            log::warn("task_log row outside a task session — ignoring", fields);
            return;
        };
        let text = content["text"].as_str().unwrap_or_default();
        if let Err(error) = self.append_run_log(&session.agent_group_id, series, text) {
            fields["err"] = log::err(&error);
            log::warn("Failed to append task run log", fields);
        }
    }

    fn remember_question(
        &self,
        question_id: &str,
        content: &Value,
        message: &OutboundDelivery,
        session: &Session,
    ) -> Result<()> {
        let title = content["title"].as_str().filter(|title| !title.is_empty());
        let (Some(title), Some(options)) = (title, content["options"].as_array()) else {
            let fields = json!({"questionId": question_id});
            log::error("ask_question missing required title/options — not persisting", fields);
            return Ok(());
        };
        let is_new = self.db.create_pending_question(&PendingQuestion {
            question_id: question_id.into(),
            session_id: session.id.clone(),
            message_out_id: message.id.clone(),
            platform_id: message.platform_id.clone(),
            channel_type: message.channel_type.clone(),
            thread_id: message.thread_id.clone(),
            title: title.into(),
            question: content["question"].as_str().unwrap_or_default().into(),
            options: normalize_options(options),
            created_at: date::now_iso(),
        })?;
        if is_new {
            log::info("Pending question created", json!({"questionId": question_id, "sessionId": session.id}));
        }
        Ok(())
    }
}

/// The series whose session this is, if it is a scheduled task's.
fn task_series(session: &Session) -> Option<&str> {
    let thread = session.thread_id.as_deref().filter(|thread| is_task_thread(Some(thread)))?;
    thread.strip_prefix(TASKS_SYSTEM_THREAD_ID)?.strip_prefix(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanoclaw_core::mailbox::DirectOutboundWrite;

    // verifies: src/delivery.ts#withPlatformMessageId
    #[test]
    fn a_platform_sees_its_own_message_id() {
        let edit = json!({"operation": "edit", "messageId": "5:ag-1"});
        assert_eq!(with_platform_message_id(&edit, "ag-1")["messageId"], "5");
        assert_eq!(with_platform_message_id(&edit, "ag-2"), edit);
        let plain = json!({"messageId": "5:ag-1"});
        assert_eq!(with_platform_message_id(&plain, "ag-1"), plain);
        let noted = with_thread_gone_note(json!({"markdown": "Hi"}));
        assert_eq!(noted["markdown"], format!("{THREAD_GONE_NOTE}\n\nHi"));
    }

    /// A session whose agent writes to a chat that nobody knows, which fails.
    fn session_with_bad_message(host: &Rc<Host>, agent: &AgentGroup) -> Session {
        let (session, _) = host.resolve_session(&agent.id, None, None, "agent-shared").unwrap();
        write_bad_message(host, &session, "m-1");
        session
    }
    fn write_bad_message(host: &Host, session: &Session, id: &str) {
        let message = DirectOutboundWrite {
            id: id.into(),
            kind: "chat".into(),
            platform_id: Some("nobody".into()),
            channel_type: Some("nowhere".into()),
            thread_id: None,
            content: r#"{"text":"Hi"}"#.into(),
        };
        host.write_outbound(&session.agent_group_id, &session.id, &message).unwrap();
    }
    fn attempts(host: &Host, id: &str) -> i64 {
        host.db.delivery_attempt(id).unwrap().map_or(0, |attempt| attempt.attempts)
    }

    #[tokio::test]
    async fn only_the_timer_tries_a_failed_message_again() {
        let host = crate::host::testing::host();
        let agent = host.create_test_group("ag-1");
        let check = async {
            let session = session_with_bad_message(&host, &agent);
            for (cause, expected) in [(Cause::Notice, 1), (Cause::Notice, 1), (Cause::Timer, 2), (Cause::Notice, 2)] {
                host.deliver_messages(&session, cause).await;
                assert_eq!(attempts(&host, "m-1"), expected);
            }
            // The third failure is the last.
            host.deliver_messages(&session, Cause::Timer).await;
            assert!(host.deliveries.failed.borrow().is_empty());
            let mailbox = host.existing_mailbox(&agent.id, &session.id).unwrap().unwrap();
            assert!(mailbox.delivered_ids().unwrap().contains("m-1"));
        };
        tokio::task::LocalSet::new().run_until(check).await;
    }

    #[tokio::test]
    async fn a_notice_while_busy_makes_it_look_once_more() {
        let host = crate::host::testing::host();
        let agent = host.create_test_group("ag-1");
        let check = async {
            let session = session_with_bad_message(&host, &agent);
            let first = host.deliver_messages(&session, Cause::Timer);
            let second = async {
                assert!(host.deliveries.busy.borrow().contains_key(&session.id));
                write_bad_message(&host, &session, "m-2");
                host.deliver_messages(&session, Cause::Notice).await;
                assert_eq!(attempts(&host, "m-2"), 0);
            };
            tokio::join!(biased; first, second);
            assert_eq!((attempts(&host, "m-1"), attempts(&host, "m-2")), (1, 1));
            assert!(host.deliveries.busy.borrow().is_empty());
        };
        tokio::task::LocalSet::new().run_until(check).await;
    }

    #[tokio::test]
    async fn a_timer_during_a_notice_still_tries_again_once() {
        let host = crate::host::testing::host();
        let agent = host.create_test_group("ag-1");
        let check = async {
            let session = session_with_bad_message(&host, &agent);
            host.deliver_messages(&session, Cause::Notice).await;
            let mut tried = vec![attempts(&host, "m-1")];
            for during in [Cause::Notice, Cause::Timer] {
                let pass = host.deliver_messages(&session, during);
                let meanwhile = async {
                    assert!(host.deliveries.busy.borrow().contains_key(&session.id));
                    host.deliver_messages(&session, Cause::Timer).await;
                    host.deliver_messages(&session, Cause::Notice).await;
                };
                // Something to send, so that the pass takes a while.
                write_bad_message(&host, &session, &format!("m-{}", tried.len() + 1));
                tokio::join!(biased; pass, meanwhile);
                tried.push(attempts(&host, "m-1"));
            }
            // The third failure is the last, and its count is cleared.
            assert_eq!(tried, [1, 2, 0]);
            assert_eq!(attempts(&host, "m-3"), 1);
        };
        tokio::task::LocalSet::new().run_until(check).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_message_is_sent_long_before_the_next_timer() {
        let host = crate::host::testing::host();
        let agent = host.create_test_group("ag-1");
        let check = async {
            let session = session_with_bad_message(&host, &agent);
            host.db.set_session_container(&session.id, "running").unwrap();
            host.start_deliveries();
            while attempts(&host, "m-1") == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            let began = Instant::now();
            write_bad_message(&host, &session, "m-2");
            while attempts(&host, "m-2") == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            assert!(began.elapsed() < Duration::from_millis(500), "it waited for the timer");

            // A container that started after the last look at all of them.
            let (late, _) = host.resolve_task_session(&agent.id, "daily-1").unwrap();
            host.db.set_session_container(&late.id, "running").unwrap();
            host.watch_outbox(&late);
            write_bad_message(&host, &late, "m-3");
            while attempts(&host, "m-3") == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            assert!(began.elapsed() < Duration::from_millis(900), "it waited for the timer");
            host.deliveries.stop();
        };
        tokio::task::LocalSet::new().run_until(check).await;
    }
}
