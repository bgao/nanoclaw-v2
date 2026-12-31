//! One query, and the turns it answers.
//!
//! A query stays open after an answer, because starting the provider and loading the
//! conversation again takes seconds. Messages that arrive meanwhile are pushed into it, and
//! each is a turn: its replies go to its own thread, not to that of the turn before. The host
//! kills a container that is stuck.
use super::delivery::{
    Closing, Window, append_task_log, chat_rows, deliver_streamed, dispatch_result, has_replied, newest_sequence,
    send_failure_notice,
};
use super::{Runner, log, nudges, run_scripts};
use crate::destinations::names;
use crate::formatter::{GENERIC_FAILURE_NOTICE, Routing, extract_routing, format_messages, is_runner_command};
use crate::mailbox::Mailbox;
use crate::paths::touch_heartbeat;
use crate::provider::{Event, Exchange, ExchangeStatus, Query, QueryHandle, TextDelivery, TurnResult};
use crate::session;
use crate::task_script::{Finished, has_script};
use anyhow::{Error, Result};
use jsrt::string;
use nanoclaw_core::mailbox::{InboundRecord, ProcessingStatus};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;
use tokio::task::{JoinHandle, spawn_local};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

/// How often to look for messages that no notice came for.
const FOLLOW_UP_INTERVAL: Duration = Duration::from_millis(500);
/// Failed reads of the mailbox that only a new process can recover from, before asking for one.
const MAX_MAILBOX_FAILURES: u32 = 10;
/// `EX_TEMPFAIL`. The host starts a new container.
const EXIT_RESTART: i32 = 75;

/// An input the provider has to answer.
#[derive(Clone)]
struct Turn {
    routing: Routing,
    /// For the archive: the user's words, also when the input was a nudge of ours.
    prompt: String,
    /// Each nudge is given once.
    is_wrap_nudged: bool,
    is_block_nudged: bool,
    /// For a retry, what the nudged turn sent. Its blocks are not sent again.
    nudged: Option<Window>,
}

impl Turn {
    fn new(routing: Routing, prompt: String) -> Self {
        Self { routing, prompt, is_wrap_nudged: false, is_block_nudged: false, nudged: None }
    }
}

/// What the running turn has sent.
#[derive(Default)]
struct Progress {
    /// The newest outbound sequence number when it began.
    start: i64,
    delivered: usize,
    replied: usize,
    /// A block that is not closed yet.
    tail: String,
}

struct Turns<'a, F> {
    runner: &'a Runner,
    mailbox: &'a Mailbox,
    input: Rc<dyn QueryHandle>,
    /// The turn being answered, or the last one while the provider is idle.
    turn: Turn,
    is_answering: bool,
    progress: Progress,
    /// Pushed while another turn was running. They wait, so that one keeps its destination.
    queue: VecDeque<Turn>,
    /// Marked completed at the turn's result. A follow-up pushed while a turn runs is marked
    /// at once, since a provider may fold it into that turn.
    unacknowledged: Vec<String>,
    /// Who has been told that this turn failed, in case a later notice fails.
    noticed: Vec<Routing>,
    continuation: Option<String>,
    mailbox_failures: u32,
    is_ended_for_command: bool,
    on_turn_done: F,
}

/// ts: container/agent-runner/src/poll-loop.ts#processQuery
///
/// Returns the continuation, when the query gave one. On an error, everyone who waits for an
/// answer has been told.
pub async fn process_query(
    runner: &Runner,
    query: Query,
    routing: Routing,
    ids: Vec<String>,
    prompt: String,
    resumed: Option<String>,
    on_turn_done: impl Fn(),
) -> Result<Option<String>> {
    let mut turns = Turns {
        runner,
        mailbox: &runner.mailbox,
        input: query.input.clone(),
        turn: Turn::new(routing, prompt),
        is_answering: true,
        progress: Progress { start: newest_sequence(&runner.mailbox)?, ..Progress::default() },
        queue: VecDeque::new(),
        unacknowledged: ids,
        noticed: Vec::new(),
        continuation: None,
        mailbox_failures: 0,
        is_ended_for_command: false,
        on_turn_done,
    };
    let result = turns.run(query).await;
    if let Err(error) = &result {
        turns.fail(error, resumed);
    }
    turns.complete()?;
    result.map(|()| turns.continuation)
}

/// Follow-ups whose scripts are running.
type Scripts = JoinHandle<Result<Vec<InboundRecord>>>;

/// Leave messages to the next query, with what their scripts have answered.
fn release(mailbox: &Mailbox, finished: &Finished, messages: &[InboundRecord]) -> Result<()> {
    finished.keep(messages);
    mailbox.release(messages.iter().map(|m| m.id.as_str()))
}

impl<F: Fn()> Turns<'_, F> {
    async fn run(&mut self, query: Query) -> Result<()> {
        let mut scripts = None;
        let result = self.follow(query, &mut scripts).await;
        if let Some(scripts) = scripts {
            // The query ended first. What the scripts let through goes to the next one, but not
            // before they are done, or they would run twice at the same time.
            let (mailbox, finished) = (self.runner.mailbox.clone(), self.runner.finished_scripts.clone());
            spawn_local(async move {
                let released =
                    scripts.await.map_err(Error::from).flatten().and_then(|keep| release(&mailbox, &finished, &keep));
                if let Err(error) = released {
                    log(&format!("Could not give back follow-ups: {error}"));
                }
            });
        }
        result
    }

    async fn follow(&mut self, mut query: Query, scripts: &mut Option<Scripts>) -> Result<()> {
        let mut poll = interval_at(Instant::now() + FOLLOW_UP_INTERVAL, FOLLOW_UP_INTERVAL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            // Kept until it is ready. Starting over could lose an event.
            let mut next = query.events.next();
            let event = loop {
                tokio::select! {
                    event = &mut next => break event,
                    () = async {
                        tokio::select! {
                            _ = poll.tick() => {}
                            _ = self.runner.commits.next() => {}
                        }
                    }, if scripts.is_none() && !self.is_ended_for_command => {
                        match self.claim_follow_ups() {
                            Ok(claimed) => *scripts = claimed,
                            Err(error) => self.follow_up_failed(&error),
                        }
                    }
                    done = async { scripts.as_mut().expect("polled only when set").await }, if scripts.is_some() => {
                        *scripts = None;
                        if let Err(error) = done.map_err(Error::from).flatten().and_then(|keep| self.push(&keep)) {
                            self.follow_up_failed(&error);
                        }
                    }
                }
            };
            drop(next);
            let Some(event) = event else { return Ok(()) };
            self.handle(event?)?;
        }
    }

    /// Take the messages that have arrived, unless they need a query of their own.
    fn claim_follow_ups(&mut self) -> Result<Option<Scripts>> {
        let mut pending = self.mailbox.pending_messages(self.runner.batch_limit, false)?;
        let commands = &self.runner.provider.traits().commands;
        if pending.iter().any(|m| is_runner_command(m, commands)) {
            // `/clear` changes the session, and a provider runs its own commands only as the
            // first input of a query. Stopped, not finished: `/clear` must not wait for a long task.
            log("Pending slash command — aborting active stream so outer loop can process");
            self.is_ended_for_command = true;
            self.input.abort();
            return Ok(None);
        }
        pending.retain(|m| !super::is_system(m));
        // Context alone would be answered as if someone had asked. And a closed query takes
        // nothing: unclaimed, the messages go to the next one at once.
        if !pending.iter().any(|m| m.trigger) || self.input.is_closed() {
            return Ok(None);
        }
        self.mailbox.mark(pending.iter().map(|m| &m.id), ProcessingStatus::Processing)?;
        if !pending.iter().any(has_script) {
            // At once: nothing can close the query in between.
            self.push(&pending)?;
            return Ok(None);
        }
        let (mailbox, finished) = (self.runner.mailbox.clone(), self.runner.finished_scripts.clone());
        Ok(Some(spawn_local(async move { run_scripts(&mailbox, &finished, pending, "follow-up task(s)").await })))
    }

    fn push(&mut self, messages: &[InboundRecord]) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        if self.input.is_closed() {
            log("The query closed while scripts ran — leaving their message(s) to the next one");
            return release(self.mailbox, &self.runner.finished_scripts, messages);
        }
        let prompt = format_messages(messages, self.mailbox, &self.runner.clock)?;
        log(&format!("Pushing {} follow-up message(s) into active query", messages.len()));
        self.input.push(prompt.clone())?;
        let turn = Turn::new(extract_routing(messages), prompt);
        let ids = messages.iter().map(|m| m.id.clone());
        if self.is_answering {
            self.queue.push_back(turn);
            self.mailbox.mark(ids, ProcessingStatus::Completed)
        } else {
            self.unacknowledged = ids.collect();
            self.start(turn)
        }
    }

    fn follow_up_failed(&mut self, error: &Error) {
        log(&format!("Follow-up poll error: {error}"));
        if !Mailbox::should_restart_after(error) {
            self.mailbox_failures = 0;
            return;
        }
        self.mailbox_failures += 1;
        if self.mailbox_failures >= MAX_MAILBOX_FAILURES {
            log(&format!(
                "Follow-up poll: {} consecutive '{error}' errors — mailbox driver requested a fresh runner. Exiting so the host respawns it.",
                self.mailbox_failures
            ));
            std::process::exit(EXIT_RESTART);
        }
    }

    fn start(&mut self, turn: Turn) -> Result<()> {
        self.turn = turn;
        self.is_answering = true;
        session::set_reply_route(self.mailbox, &self.turn.routing.route)
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        touch_heartbeat();
        match event {
            Event::Init { continuation } => {
                log(&format!("Session: {continuation}"));
                // Stored at once. If the container dies in this turn, the next one still
                // resumes the conversation.
                session::set_continuation(self.mailbox, self.runner.provider_name, &continuation)?;
                self.continuation = Some(continuation);
            }
            Event::Text(text) if self.streams() => {
                let Progress { start, tail, .. } = &self.progress;
                let turn = &self.turn;
                let scan = deliver_streamed(self.mailbox, &text, &turn.routing, Some(*start), tail, turn.nudged)?;
                self.progress.delivered += scan.delivered;
                self.progress.replied += scan.replied;
                self.progress.tail = scan.tail;
            }
            Event::Result(result) => {
                let text = result.text.as_deref().filter(|text| !text.is_empty());
                log(&format!("Result: {}", text.map_or("(empty)", |text| string::head(text, 200))));
                self.finish_turn(&result)?;
            }
            Event::Error { message, retryable, classification } => {
                let kind = classification.map_or_else(String::new, |kind| format!(", {kind}"));
                log(&format!("Error: {message} (retryable: {retryable}{kind})"));
            }
            Event::Progress(message) => log(&format!("Progress: {message}")),
            Event::Text(_) | Event::Activity => {}
        }
        Ok(())
    }

    fn streams(&self) -> bool {
        self.runner.provider.traits().text_delivery == TextDelivery::MidTurn
    }

    fn complete(&mut self) -> Result<()> {
        // Kept when that fails, for the next attempt.
        self.mailbox.mark(&self.unacknowledged, ProcessingStatus::Completed)?;
        self.unacknowledged.clear();
        Ok(())
    }

    fn finish_turn(&mut self, result: &TurnResult) -> Result<()> {
        // The agent may have answered with a tool, or the message may need no answer. Either
        // way the turn is done, and the host must not take the claim for a stuck one.
        self.complete()?;
        // Follow-ups that this result answers too. They stay in the queue until the end, so
        // that a failure before it tells them as well.
        let folded = result.answered.saturating_sub(1).min(self.queue.len());
        if folded > 0 {
            log(&format!("Result answered {folded} queued turn(s) folded into this one"));
            let prompts = self.queue.iter().take(folded).map(|turn| &turn.prompt);
            self.turn.prompt = prompts.fold(self.turn.prompt.clone(), |all, prompt| all + "\n\n" + prompt);
        }

        let text = result.text.as_deref().unwrap_or("");
        if !text.is_empty() || result.is_error {
            self.read_result(text, result, folded)?;
        } else if self.owes_answer() {
            self.nudge_for_answer()?;
        }

        // Rows from here on belong to the next turn, which may repeat a message on purpose. A
        // block that never closed is not carried over.
        self.progress = Progress { start: newest_sequence(self.mailbox)?, ..Progress::default() };
        self.turn.nudged = None;
        self.queue.drain(..folded);
        self.noticed.clear();
        self.is_answering = false;
        if let Some(next) = self.queue.pop_front() {
            self.start(next)?;
        }
        (self.on_turn_done)();
        Ok(())
    }

    fn read_result(&mut self, text: &str, result: &TurnResult, folded: usize) -> Result<()> {
        let is_error = result.is_error;
        let read = dispatch_result(
            self.mailbox,
            text,
            &self.turn.routing,
            Closing {
                delivered: self.progress.delivered,
                replied: self.progress.replied,
                nudged: self.turn.nudged,
                streamed_since: self.streams().then_some(self.progress.start),
            },
        )?;
        let task_run = self.turn.routing.task_run;
        // A failed turn is never tried again.
        let retry_blocks = !is_error && task_run && !read.task_blocks.is_empty() && !self.turn.is_block_nudged;
        let error = result.error.as_deref().filter(|_| is_error);
        let logged = [Some(text), error].into_iter().flatten().filter(|part| !part.is_empty());
        let logged = logged.collect::<Vec<_>>().join("\n");
        // Also when it failed: that belongs in the log, not in a chat. A retry only sends what
        // was not delivered, so its text is no second summary.
        if task_run && !self.turn.is_block_nudged {
            append_task_log(self.mailbox, &logged)?;
        }
        if is_error {
            self.notify_failed_turn(result.error.as_deref().unwrap_or(GENERIC_FAILURE_NOTICE), folded)?;
        }
        let retry_wrapping = !is_error && read.has_unwrapped && !self.turn.is_wrap_nudged;
        let ask_for_answer = !is_error && string::trim(text).is_empty() && !retry_wrapping && self.owes_answer();
        self.runner.provider.exchange_completed(&Exchange {
            prompt: self.turn.prompt.clone(),
            result: logged,
            continuation: self.continuation.clone(),
            status: match is_error {
                true => ExchangeStatus::Error,
                false if read.has_unwrapped || retry_blocks || ask_for_answer => ExchangeStatus::Undelivered,
                false => ExchangeStatus::Completed,
            },
        });
        if retry_wrapping {
            self.nudge_to_wrap(&read.undelivered)?;
        }
        if retry_blocks {
            self.turn.is_block_nudged = true;
            let names = names(&self.mailbox.destinations()?);
            self.retry(nudges::task_blocks(&read.task_blocks, &names), None)?;
        }
        if ask_for_answer {
            self.nudge_for_answer()?;
        }
        Ok(())
    }

    /// A nudge is another input, behind the follow-ups already pushed. It keeps the route, the
    /// prompt and the guards of the turn it is for.
    fn retry(&mut self, nudge: String, nudged: Option<Window>) -> Result<()> {
        self.input.push(nudge)?;
        self.queue.push_back(Turn { nudged, ..self.turn.clone() });
        Ok(())
    }

    /// Nothing was sent, and the chat would stay silent. With a follow-up in the queue a retry
    /// could not say which message it answers.
    fn owes_answer(&self) -> bool {
        self.is_answering
            && !self.input.is_closed()
            && !self.turn.routing.task_run
            && !self.turn.routing.failure_notice_wake
            && !self.turn.is_wrap_nudged
            && self.queue.is_empty()
            && self.progress.replied == 0
            && !has_replied(self.mailbox, self.progress.start, &self.turn.routing)
    }

    fn sent_this_turn(&self) -> Result<Window> {
        Ok(Window { after: self.progress.start, upto: newest_sequence(self.mailbox)? })
    }

    fn nudge_for_answer(&mut self) -> Result<()> {
        self.turn.is_wrap_nudged = true;
        log("No-answer nudge pushed: empty result and nothing was sent this turn");
        let nudge = nudges::no_answer(&names(&self.mailbox.destinations()?));
        self.retry(nudge, Some(self.sent_this_turn()?))
    }

    fn nudge_to_wrap(&mut self, undelivered: &str) -> Result<()> {
        self.turn.is_wrap_nudged = true;
        let sent = self.sent_this_turn()?;
        let rows = chat_rows(self.mailbox, sent);
        let destinations = self.mailbox.destinations()?;
        let nudge = if rows.is_empty() {
            log("Wrap-nudge pushed: nothing was sent this turn");
            nudges::wrap(&names(&destinations))
        } else {
            log(&format!("Wrap-nudge pushed: quoting {} send(s) from this turn", rows.len()));
            nudges::informed_wrap(&rows, undelivered, &destinations)
        };
        self.retry(nudge, Some(sent))
    }

    /// Also after a partial reply, and also to those whose requests were folded into the turn.
    fn notify_failed_turn(&mut self, notice: &str, folded: usize) -> Result<()> {
        if !gets_failure_notice(&self.turn.routing) {
            // It may be recorded nowhere else.
            log(&format!("Error result — notice not sent on this route: {notice}"));
        }
        let mut told = vec![self.turn.routing.clone()];
        let folded = self.queue.iter().take(folded).map(|turn| &turn.routing);
        let others: Vec<Routing> = folded
            .filter(|routing| {
                let is_new = gets_failure_notice(routing) && !told.iter().any(|told| is_same_place(told, routing));
                if is_new {
                    told.push((*routing).clone());
                }
                is_new
            })
            .cloned()
            .collect();
        let own = Some(self.turn.routing.clone()).filter(gets_failure_notice);
        for routing in own.into_iter().chain(others) {
            send_failure_notice(self.mailbox, &routing, notice)?;
            self.noticed.push(routing);
        }
        Ok(())
    }

    /// The query broke. No turn is tried again, so everyone who still waits is told, once per
    /// thread. What went wrong goes to the archive and the log, never to a chat.
    fn fail(&mut self, error: &Error, resumed: Option<String>) {
        self.runner.provider.exchange_completed(&Exchange {
            prompt: self.turn.prompt.clone(),
            result: format!("Error: {error}"),
            continuation: self.continuation.clone().or(resumed),
            status: ExchangeStatus::Error,
        });
        if self.is_ended_for_command {
            return;
        }
        let mut told = std::mem::take(&mut self.noticed);
        let running = self.is_answering.then_some(&self.turn);
        for Turn { routing, .. } in running.into_iter().chain(&self.queue) {
            if !gets_failure_notice(routing) || told.iter().any(|told| is_same_place(told, routing)) {
                continue;
            }
            told.push(routing.clone());
            if let Err(error) = send_failure_notice(self.mailbox, routing, GENERIC_FAILURE_NOTICE) {
                log(&format!("Failed to deliver query error notice: {error}"));
            }
        }
    }
}

/// A task run reports in its log. And a turn that only a failure notice woke sends none, or two
/// agents would tell each other for ever.
fn gets_failure_notice(routing: &Routing) -> bool {
    let is_set = |field: &Option<String>| field.as_ref().is_some_and(|field| !field.is_empty());
    !routing.task_run
        && !routing.failure_notice_wake
        && is_set(&routing.route.platform_id)
        && is_set(&routing.route.channel_type)
}

/// One notice per thread is enough. The host finds the session of another agent by
/// `in_reply_to`, so there that counts too.
fn is_same_place(a: &Routing, b: &Routing) -> bool {
    let (a, b) = (&a.route, &b.route);
    a.platform_id == b.platform_id
        && a.channel_type == b.channel_type
        && a.thread_id == b.thread_id
        && (b.channel_type.as_deref() != Some("agent") || a.in_reply_to == b.in_reply_to)
}
