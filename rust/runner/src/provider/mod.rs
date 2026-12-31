//! Agent providers: what turns a prompt into an answer.
//!
//! The runner knows a provider through these traits. Claude is the one built in. To add
//! another, implement [`Provider`] and name it in [`create`].
pub mod archive;
pub mod claude;

use crate::mailbox::Mailbox;
use crate::mcp_config::McpServers;
use crate::memory::MemoryHook;
use anyhow::{Error, Result, bail};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;

pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// The slash commands a provider has of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Commands {
    /// Whether the provider runs a command it is sent as it was typed.
    pub native: bool,
    pub native_admin: &'static [&'static str],
    pub native_filtered: &'static [&'static str],
}

/// When the text of an answer is final.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextDelivery {
    /// Complete messages arrive while the turn runs, and are delivered then. The result
    /// repeats some of them, so it never delivers any.
    MidTurn,
    /// Only the result delivers.
    Result,
}

/// ts: container/agent-runner/src/provider-contracts/registry.ts#ProviderRuntimeContract
#[derive(Clone, Debug, PartialEq)]
pub struct Traits {
    pub text_delivery: TextDelivery,
    pub commands: Commands,
    /// How much startup memory the provider's command line takes, when it is not the default.
    pub memory_budget: Option<usize>,
}

pub trait Provider {
    fn traits(&self) -> &Traits;

    /// Have the provider show the agent its memory whenever a context window starts.
    fn register_memory_hook(&self, _hook: &MemoryHook) {}

    fn query(&self, input: QueryInput) -> Query;

    /// Whether the stored continuation can no longer be used.
    fn is_session_invalid(&self, _error: &Error) -> bool {
        false
    }

    /// Before a resume: why the conversation should start afresh instead, if it should. A
    /// session that lives for days grows until loading it takes longer than the host waits.
    fn rotate(&self, _continuation: &str) -> Option<String> {
        None
    }

    /// For providers that keep no transcript of their own.
    fn exchange_completed(&self, _exchange: &Exchange) {}

    /// The newest trace, for `/upload-trace`.
    fn trace(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QueryInput {
    pub prompt: String,
    /// What an earlier query gave to resume it. Only the provider knows what it means.
    pub continuation: Option<String>,
    pub cwd: PathBuf,
    /// Goes into the system prompt.
    pub instructions: Option<String>,
}

pub struct Query {
    pub input: Rc<dyn QueryHandle>,
    pub events: Box<dyn Events>,
}

pub trait QueryHandle {
    /// Send a follow-up. Fails when the query takes no more input.
    fn push(&self, message: String) -> Result<()>;
    fn is_closed(&self) -> bool;
    /// Stop at once, without finishing the turn.
    fn abort(&self);
}

pub trait Events {
    fn next(&mut self) -> LocalFuture<'_, Option<Result<Event>>>;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Init {
        continuation: String,
    },
    /// A turn is done.
    Result(TurnResult),
    /// What the assistant said while the turn runs, such as between two tool calls.
    Text(String),
    Error {
        message: String,
        retryable: bool,
        classification: Option<&'static str>,
    },
    Progress(String),
    /// Something happened. Sent on everything the provider sees, so the host knows it is alive.
    Activity,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TurnResult {
    /// What the model said.
    pub text: Option<String>,
    pub is_error: bool,
    /// An error made for the user, such as a billing notice. Without one a failure gets a
    /// generic notice; model output and raw diagnostics are never shown instead.
    pub error: Option<String>,
    /// How many inputs, oldest first, this result answers. A provider may fold follow-ups
    /// into the turn that is running.
    pub answered: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeStatus {
    Completed,
    Undelivered,
    Error,
}

impl ExchangeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Undelivered => "undelivered",
            Self::Error => "error",
        }
    }
}

/// One prompt and its result.
#[derive(Clone, Debug, PartialEq)]
pub struct Exchange {
    /// The user's prompt, never a nudge of the runner's own.
    pub prompt: String,
    pub result: String,
    pub continuation: Option<String>,
    pub status: ExchangeStatus,
}

pub struct Options {
    pub assistant_name: Option<String>,
    pub mcp_servers: McpServers,
    pub additional_directories: Vec<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub speed: Option<String>,
}

const NAMES: [&str; 1] = ["claude"];

/// ts: container/agent-runner/src/providers/provider-registry.ts#requireProviderName
pub fn require_name(name: &str) -> Result<&'static str> {
    let name = name.to_lowercase();
    match NAMES.iter().find(|known| **known == name) {
        Some(known) => Ok(known),
        None => bail!("Unknown provider: {name}. Registered: {}", NAMES.join(", ")),
    }
}

/// ts: container/agent-runner/src/providers/factory.ts#createProvider
pub fn create(name: &'static str, options: Options, mailbox: Rc<Mailbox>) -> Result<Rc<dyn Provider>> {
    match name {
        "claude" => Ok(Rc::new(claude::Claude::new(options, mailbox))),
        name => bail!("Unknown provider: {name}"),
    }
}

/// The text of an `anyhow` error with everything that caused it left out, as `error.message`.
pub fn message(error: &Error) -> String {
    error.to_string()
}

/// `name` as it goes into a file name.
pub(crate) fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        match c {
            'a'..='z' | '0'..='9' => out.push(c),
            _ if out.ends_with('-') => {}
            _ => out.push('-'),
        }
    }
    out.trim_matches('-').into()
}

pub(crate) fn clipped(text: &str) -> String {
    const MAX: usize = 2000;
    if jsrt::string::len(text) > MAX { format!("{}...", jsrt::string::head(text, MAX)) } else { text.into() }
}
