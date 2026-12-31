//! Claude, by way of the Claude Code command line.
mod cli;
pub mod config;
pub mod history;
pub mod refusal;
mod settings;

use super::{
    Commands, Event, Events, LocalFuture, Options, Provider, Query, QueryHandle, QueryInput, TextDelivery, Traits,
    TurnResult,
};
use crate::clock::Clock;
use crate::mailbox::Mailbox;
use crate::memory::MemoryHook;
use crate::number::grouped;
use crate::paths;
use anyhow::{Error, Result};
use cli::{Input, Launch, Session};
use jsrt::json::truthy;
use jsrt::regex::{Regex, literal, test};
use jsrt::{Value, date, string};
use refusal::{PendingRefusal, Resume};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

pub use settings::write_memory_hook;

pub(super) fn log(message: &str) {
    eprintln!("[claude-provider] {message}");
}

/// ts: container/agent-runner/src/provider-contracts/claude.ts#claudeRuntimeContract
///
/// An alias is listed with its command, as the host lists them.
pub const TRAITS: Traits = Traits {
    text_delivery: TextDelivery::MidTurn,
    commands: Commands {
        native: true,
        native_admin: &[
            "/remote-control",
            "/rc",
            "/compact",
            "/context",
            "/cost",
            "/usage",
            "/stats",
            "/files",
            "/reset",
            "/new",
        ],
        native_filtered: &["/help", "/login", "/logout", "/doctor", "/checkup", "/config", "/settings", "/start"],
    },
    memory_budget: None,
};

/// Claude Code compacts a conversation when it reaches this many tokens. The operator can set
/// another number in the host's environment, for a model with a larger window.
const AUTO_COMPACT_WINDOW: &str = "165000";

/// At most one [`Event::Activity`] per this many milliseconds of streamed deltas.
const STREAM_ACTIVITY_INTERVAL_MS: i64 = 1000;

/// Claude Code's own notices speak to someone at a terminal. A chat user can't act on them and
/// must never be invited to paste a key.
const OWNER_FIX_HINT: &str =
    "Whoever runs this NanoClaw needs to fix this outside the chat. Please don't send keys or passwords here.";

/// The notices that are safe to show in a channel, word for word, and what goes with them.
fn notice_hint(notice: &str) -> Option<&'static str> {
    match notice {
        "Not logged in · Please run /login"
        | "Invalid API key · Fix external API key"
        | "Invalid auth token · Fix external auth token"
        | "Credit balance is too low" => Some(OWNER_FIX_HINT),
        "Prompt is too long" => Some("This conversation got too long. An admin can send /clear to start a new one."),
        _ => None,
    }
}

/// ts: container/agent-runner/src/providers/claude.ts#ClaudeProvider
pub struct Claude {
    options: Options,
    mailbox: Rc<Mailbox>,
    /// Set when the safeguard ended a turn. The next query acts on it (#4625).
    pending: Rc<RefCell<Option<PendingRefusal>>>,
}

impl Claude {
    pub fn new(options: Options, mailbox: Rc<Mailbox>) -> Self {
        Self { options, mailbox, pending: Rc::default() }
    }

    /// Resume just before a refused turn, or start fresh: resuming after one would fail for ever.
    fn apply_recovery(&self, launch: &mut Launch, config_dir: &Path) -> Option<PendingRefusal> {
        let session = launch.resume.clone()?;
        // In memory, or saved by a container that has since restarted.
        let pending = self.pending.borrow().clone().or_else(|| refusal::load(config_dir, &session));
        let mut applied = pending.filter(|pending| pending.session_id == session)?;
        match refusal::plan_resume(&applied, history::find_transcript(&session).as_deref()) {
            Resume::Rewind { at, drops } => {
                // Counted and saved before the query starts, so a rewind that never gets as far
                // as a session is given up after a few tries, however it fails.
                applied.rewind_attempts += 1;
                *self.pending.borrow_mut() = Some(applied.clone());
                refusal::save(config_dir, &applied);
                log(&format!("Safeguard refusal recovery: resuming {session} at {at}, before the refused turn"));
                launch.resume_at = Some(at);
                launch.resume_drops = Some(drops);
            }
            Resume::Fresh { reason } => {
                log(&format!("Safeguard refusal recovery: starting a fresh session ({reason})"));
                launch.resume = None;
            }
        }
        Some(applied)
    }
}

impl Provider for Claude {
    fn traits(&self) -> &Traits {
        &TRAITS
    }

    fn register_memory_hook(&self, hook: &MemoryHook) {
        write_memory_hook(&history::config_dir().join("settings.json"), hook);
    }

    fn is_session_invalid(&self, error: &Error) -> bool {
        static STALE: LazyLock<Regex> =
            LazyLock::new(|| literal(r"no conversation found|ENOENT.*\.jsonl|session.*not found", "i"));
        test(&STALE, &error.to_string())
    }

    fn rotate(&self, continuation: &str) -> Option<String> {
        history::rotate(continuation, self.options.assistant_name.as_deref(), date::now(), &Clock::from_env())
    }

    fn trace(&self) -> Option<PathBuf> {
        history::newest_transcript()
    }

    fn query(&self, query: QueryInput) -> Query {
        let config_dir = history::config_dir();
        let (mcp_servers, allowed_tools) = config::mcp_servers(self.options.mcp_servers.clone());
        let window = std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW").ok().filter(|window| !window.is_empty());
        let mut launch = Launch {
            program: paths::claude(),
            cwd: query.cwd,
            additional_directories: self.options.additional_directories.clone(),
            env: vec![
                ("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), window.unwrap_or_else(|| AUTO_COMPACT_WINDOW.into())),
                // The agent's memory is NanoClaw's. Two of them would drift apart.
                ("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()),
            ],
            resume: query.continuation,
            model: self.options.model.clone(),
            effort: self.options.effort.clone(),
            allowed_tools,
            disallowed_tools: config::DISALLOWED_TOOLS.map(String::from).into(),
            settings: config::settings(self.options.speed.as_deref()),
            mcp_servers,
            instructions: query.instructions.filter(|text| !text.is_empty()),
            ..Launch::default()
        };
        let applied = self.apply_recovery(&mut launch, &config_dir);

        let input = Rc::new(Input::default());
        let unanswered = Rc::new(RefCell::new(Vec::new()));
        unanswered.borrow_mut().extend(input.push(query.prompt));
        let hooks = Hooks { mailbox: self.mailbox.clone(), assistant_name: self.options.assistant_name.clone() };
        let session = Session::start(&launch, input.clone(), Rc::new(move |name, input| hooks.run(name, input)));
        let handle = Handle { input: input.clone(), unanswered: unanswered.clone() };
        let events = Translator {
            session,
            queue: VecDeque::new(),
            input,
            unanswered,
            config_dir,
            pending: self.pending.clone(),
            model: launch.model,
            session_id: launch.resume.clone(),
            resumed: launch.resume,
            is_rewind: launch.resume_drops.is_some(),
            applied,
            initialized: false,
            answered: false,
            refusal: None,
            messages: 0,
            last_stream_activity: None,
        };
        Query { input: Rc::new(handle), events: Box::new(events) }
    }
}

/// What Claude Code asks this side about while it works.
struct Hooks {
    mailbox: Rc<Mailbox>,
    assistant_name: Option<String>,
}

impl Hooks {
    fn run(&self, name: &str, input: &Value) -> Value {
        match name {
            "PreToolUse" => return self.before_tool(input),
            "PreCompact" => {
                let transcript = input["transcript_path"].as_str().filter(|path| !path.is_empty()).map(Path::new);
                let archive = history::Archive {
                    transcript,
                    session_id: input["session_id"].as_str(),
                    assistant_name: self.assistant_name.as_deref(),
                };
                history::archive(&archive, date::now(), &Clock::from_env());
                return jsrt::json!({});
            }
            _ => {
                if let Err(error) = self.mailbox.clear_tool_in_flight() {
                    log(&format!("PostToolUse: failed to clear container_state: {error}"));
                }
            }
        }
        jsrt::json!({ "continue": true })
    }

    /// Note which tool runs and for how long it may, so the host does not take a long script
    /// for a stuck agent.
    fn before_tool(&self, input: &Value) -> Value {
        let tool = input["tool_name"].as_str().unwrap_or("");
        // Claude Code was told not to offer these. An agent that called one would hang.
        if config::DISALLOWED_TOOLS.contains(&tool) {
            return jsrt::json!({
                "decision": "block",
                "stopReason": format!(
                    "Tool '{tool}' is not available in this environment — use the nanoclaw equivalent."
                ),
            });
        }
        let timeout = if tool == "Bash" { input["tool_input"]["timeout"].as_i64() } else { None };
        if let Err(error) = self.mailbox.set_tool_in_flight(tool, timeout) {
            log(&format!("PreToolUse: failed to record container_state: {error}"));
        }
        jsrt::json!({ "continue": true })
    }
}

struct Handle {
    input: Rc<Input>,
    /// Inputs no result has answered yet, oldest first.
    unanswered: Rc<RefCell<Vec<String>>>,
}

impl QueryHandle for Handle {
    fn push(&self, message: String) -> Result<()> {
        let id = self.input.push(message)?;
        self.unanswered.borrow_mut().push(id);
        Ok(())
    }
    fn is_closed(&self) -> bool {
        self.input.is_closed()
    }
    fn abort(&self) {
        self.input.abort();
    }
}

/// A refusal seen in the turn that is running.
struct Refused {
    message: Option<String>,
    category: Option<String>,
    fell_back: bool,
}

/// Turns Claude Code's messages into events.
struct Translator {
    session: Session,
    queue: VecDeque<Event>,
    input: Rc<Input>,
    unanswered: Rc<RefCell<Vec<String>>>,
    config_dir: PathBuf,
    pending: Rc<RefCell<Option<PendingRefusal>>>,
    model: Option<String>,
    session_id: Option<String>,
    resumed: Option<String>,
    is_rewind: bool,
    /// The recovery this query started with, until the session has started.
    applied: Option<PendingRefusal>,
    initialized: bool,
    /// A turn of this query got an answer.
    answered: bool,
    refusal: Option<Refused>,
    messages: usize,
    last_stream_activity: Option<i64>,
}

impl Events for Translator {
    fn next(&mut self) -> LocalFuture<'_, Option<Result<Event>>> {
        Box::pin(async move {
            loop {
                if let Some(event) = self.queue.pop_front() {
                    return Some(Ok(event));
                }
                // Claude Code has acted on the recovery, and by now the caller has stored the new
                // session. Until this point a restart does the recovery again.
                if self.initialized
                    && let Some(applied) = self.applied.take()
                {
                    self.pending.borrow_mut().take_if(|pending| *pending == applied);
                    refusal::clear(&self.config_dir, &applied.session_id);
                }
                match self.session.next().await {
                    Ok(Some(message)) => self.translate(&message),
                    Ok(None) => {
                        if self.messages > 0 {
                            log(&format!("Query completed after {} SDK messages", std::mem::take(&mut self.messages)));
                        }
                        return None;
                    }
                    Err(error) => return Some(Err(error)),
                }
            }
        })
    }
}

impl Translator {
    fn translate(&mut self, message: &Value) {
        let kind = message["type"].as_str().unwrap_or("");
        if kind == "stream_event" {
            // Deltas come for every token and hold nothing for us.
            let now = date::now();
            if self.last_stream_activity.is_none_or(|last| now - last >= STREAM_ACTIVITY_INTERVAL_MS) {
                self.last_stream_activity = Some(now);
                self.queue.push_back(Event::Activity);
            }
            return;
        }
        self.messages += 1;
        self.queue.push_back(Event::Activity);
        match (kind, message["subtype"].as_str().unwrap_or("")) {
            ("system", "init") => {
                let session = message["session_id"].as_str().unwrap_or("").to_string();
                self.session_id = Some(session.clone());
                self.initialized = true;
                self.queue.push_back(Event::Init { continuation: session });
            }
            ("system", subtype @ ("model_refusal_fallback" | "model_refusal_no_fallback")) => {
                self.see_refusal(message, subtype == "model_refusal_fallback");
            }
            ("system", "api_retry") => {
                self.queue.push_back(Event::Error {
                    message: "API retry".into(),
                    retryable: true,
                    classification: None,
                });
            }
            ("system", "compact_boundary") => {
                // Not a result: that would count as the agent's answer, and make the runner ask
                // it to send the last one again.
                let tokens = message["compact_metadata"]["pre_tokens"].as_u64().filter(|n| *n > 0);
                let detail =
                    tokens.map_or_else(String::new, |n| format!(" ({} tokens compacted)", grouped(n as usize)));
                log(&format!("Context compacted{detail}."));
                self.queue.push_back(Event::Activity);
            }
            ("system", "task_notification") => {
                let summary = message["summary"].as_str().filter(|text| !text.is_empty());
                self.queue.push_back(Event::Progress(summary.unwrap_or("Task notification").into()));
            }
            ("assistant", _) => self.assistant_text(message),
            ("result", subtype) => self.result(message, subtype),
            ("rate_limit_event", _) => self.rate_limit(&message["rate_limit_info"]),
            _ => {}
        }
    }

    /// The result carries only the LAST assistant text, so a `<message>` block written between
    /// two tool calls would be lost without this. One event per assistant message, with its
    /// text blocks joined: a block that spans two of them must not look unfinished.
    fn assistant_text(&mut self, message: &Value) {
        let blocks = message["message"]["content"].as_array().map(Vec::as_slice).unwrap_or_default();
        let text: String = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
        if !text.is_empty() {
            self.queue.push_back(Event::Text(text));
        }
    }

    fn see_refusal(&mut self, message: &Value, fell_back: bool) {
        // A subagent fell back; the session's own model is what it was.
        if message["scope"] == "local" {
            return;
        }
        let text = |key: &str| message[key].as_str().map(String::from);
        let category = text("api_refusal_category");
        let then = match fell_back {
            true => format!("retrying on {}", message["fallback_model"].as_str().unwrap_or("undefined")),
            false => "no fallback".into(),
        };
        log(&format!("Safeguard refusal ({}), {then}", category.as_deref().unwrap_or("uncategorized")));
        self.refusal = Some(Refused { message: text("refused_user_message_uuid"), category, fell_back });
    }

    /// Takes the inputs a result answers off the list, and counts them. Claude Code folds a
    /// prompt that arrives mid-turn into the running turn, and then names every one it answered.
    fn answered_inputs(&self, message: &Value) -> usize {
        let mut unanswered = self.unanswered.borrow_mut();
        let named: Vec<&str> = match message["user_message_uuids"].as_array() {
            Some(ids) => ids.iter().filter_map(Value::as_str).collect(),
            None => message["user_message_uuid"].as_str().filter(|id| !id.is_empty()).into_iter().collect(),
        };
        if named.is_empty() {
            // Older versions name none. They answer the oldest.
            if !unanswered.is_empty() {
                unanswered.remove(0);
            }
            return 1;
        }
        let before = unanswered.len();
        for id in named {
            if let Some(at) = unanswered.iter().position(|waiting| waiting == id) {
                unanswered.remove(at);
            }
        }
        (before - unanswered.len()).max(1)
    }

    fn result(&mut self, message: &Value, subtype: &str) {
        let text = message["result"].as_str();
        let is_error = message["is_error"] == true;
        let errors: Vec<&str> = message["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let says = |check: fn(&str) -> bool| text.is_some_and(check) || errors.iter().any(|error| check(error));
        let answered = self.answered_inputs(message);
        let fail = |text: Option<&str>, notice: &str| {
            Event::Result(TurnResult {
                text: text.map(String::from),
                is_error: true,
                error: Some(notice.into()),
                answered,
            })
        };

        if self.is_rewind && subtype == "error_during_execution" && says(refusal::is_resume_rejected) {
            // The session took in more than the refused turn. That will not change.
            log("Safeguard refusal recovery: rewind refused by Claude Code; the next query starts a fresh session");
            if let Some(session_id) = self.resumed.clone() {
                self.remember(PendingRefusal { session_id, ..PendingRefusal::default() }, true);
            }
            self.input.end();
            self.queue.push_back(fail(None, refusal::RESUME_REJECTED_NOTICE));
            return;
        }
        // Failed in a shape not known above. A follow-up sent into this query would go nowhere,
        // and only a new query counts the failed try.
        if self.is_rewind && !self.initialized && is_error {
            log("Safeguard refusal recovery: the rewind failed before the session started; closing the query");
            self.input.end();
        }

        let refused = self.refusal.as_ref();
        let fell_back = refused.is_some_and(|refused| refused.fell_back);
        // With no fallback the refusal ended the turn, even if the result is not called an error.
        if is_error && (refused.is_some() || says(refusal::is_refusal_text)) || refused.is_some() && !fell_back {
            let event = self.end_on_refusal();
            self.queue.push_back(fail(text, event));
            return;
        }

        if !is_error {
            self.answered = true;
            if self.refusal.take().is_some() {
                // Claude Code stays on the fallback model from here on.
                let model = self.model.as_deref();
                log(&format!(
                    "Fallback model answered the refused turn; restoring {}",
                    model.unwrap_or("the default model")
                ));
                self.session.set_model(model);
            }
        }
        // Some failures, such as an invalid key, put Claude Code's own notice in `result`. Other
        // text there can repeat what a server sent, so only notices known word for word are used.
        let notice = if is_error && errors.is_empty() { text.map(string::trim) } else { None };
        // The notice comes first and the hint on a line of its own: setup shows the first line.
        let notice = notice.and_then(|notice| Some(format!("{notice}\n{}", notice_hint(notice)?)));
        self.queue.push_back(Event::Result(TurnResult {
            text: if notice.is_some() { None } else { text.map(String::from) },
            is_error,
            error: if errors.is_empty() { notice } else { Some(errors.join("\n")) },
            answered,
        }));
    }

    /// The refused exchange stays in the transcript and fails every later turn, so nothing more
    /// may go into this query. The next one resumes before it. Returns the notice.
    fn end_on_refusal(&mut self) -> &'static str {
        let refused = self.refusal.take();
        let category = refused.as_ref().and_then(|refused| refused.category.clone());
        log(&format!(
            "WARNING: turn ended on a safeguard refusal ({}); closing the query so the next one starts before the refused turn",
            category.as_deref().unwrap_or("uncategorized")
        ));
        // Refused again in the first turn after a rewind: what was kept is refused too.
        let history_refused = self.is_rewind && !self.answered;
        if history_refused {
            log("Safeguard refusal recovery: refused again right after the rewind; the next query starts fresh");
        }
        if let Some(session_id) = self.session_id.clone() {
            let refused_message = refused.and_then(|refused| refused.message);
            let pending = PendingRefusal { session_id, refused_message, category, history_refused, rewind_attempts: 0 };
            self.remember(pending, history_refused);
        }
        self.input.end();
        if history_refused { refusal::HISTORY_REFUSED_NOTICE } else { refusal::REFUSAL_NOTICE }
    }

    /// Keeps the first refusal of a session. A later one sits after it, and rewinding there
    /// would keep the first refused exchange.
    fn remember(&self, refusal: PendingRefusal, replace: bool) {
        let mut pending = self.pending.borrow_mut();
        if !replace && pending.as_ref().is_some_and(|known| known.session_id == refusal.session_id) {
            return;
        }
        refusal::save(&self.config_dir, &refusal);
        *pending = Some(refusal);
    }

    fn rate_limit(&mut self, info: &Value) {
        if let Some((message, classification)) = classify_rate_limit(info) {
            self.queue.push_back(Event::Error { message, retryable: false, classification: Some(classification) });
        } else if info["status"] == "allowed_warning" {
            let used = info["utilization"].as_f64().map(|used| format!("{}%", (used * 100.0).round()));
            log(&format!(
                "rate-limit warning: {} at {} utilization",
                info["rateLimitType"].as_str().unwrap_or("window"),
                used.as_deref().unwrap_or("high")
            ));
        }
    }
}

/// ts: container/agent-runner/src/providers/claude.ts#classifyRateLimitEvent
///
/// Claude Code sends one whenever the limits CHANGE, mostly to say how much is left. Only
/// `rejected` is a block (#3016), and it says why: out of credits, or a window that resets.
pub fn classify_rate_limit(info: &Value) -> Option<(String, &'static str)> {
    if info["status"] != "rejected" {
        return None;
    }
    let out_of_credits = info["errorCode"] == "credits_required" || info["overageDisabledReason"] == "out_of_credits";
    let window = match &info["rateLimitType"] {
        kind if truthy(kind) => format!(" [{}]", jsrt::json::to_text(kind)),
        _ => String::new(),
    };
    let resets = info["resetsAt"].as_f64().map(|at| if at < 1e12 { at * 1000.0 } else { at });
    let resets = resets.and_then(|at| date::to_iso(at as i64)).map_or_else(String::new, |at| format!(" (resets {at})"));
    Some(match out_of_credits {
        true => (format!("Out of credits{window}{resets}"), "quota"),
        false => (format!("Rate limit{window}{resets}"), "rate_limit"),
    })
}
