//! Wire format shared between the socket transport (host caller) and the DB
//! transport (container agent caller).
//!
//! Same JSON whether it goes over a socket as a line or sits in a session DB.
//! Caller identity is NOT carried in the frame: it's filled in by whichever
//! server-side adapter received the bytes (see `CallerContext`).
use jsrt::{Map, Value};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestFrame {
    /// Correlation key set by the client.
    pub id: String,
    /// Registry name, e.g. "groups-list".
    pub command: String,
    /// Command-specific. Each command's parser validates.
    pub args: Map<String, Value>,
}

/// `human` is an optional server-rendered presentational string. It lets every
/// transport print one canonical rendering. `data` stays the machine contract;
/// --json callers ignore `human`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ResponseFrame {
    Ok {
        id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        human: Option<String>,
    },
    Err {
        id: String,
        ok: bool,
        error: FrameError,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameError {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    UnknownCommand,
    InvalidArgs,
    Forbidden,
    ApprovalPending,
    HandlerError,
    TransportError,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::UnknownCommand => "unknown-command",
            ErrorCode::InvalidArgs => "invalid-args",
            ErrorCode::Forbidden => "forbidden",
            ErrorCode::ApprovalPending => "approval-pending",
            ErrorCode::HandlerError => "handler-error",
            ErrorCode::TransportError => "transport-error",
        }
    }
}

impl ResponseFrame {
    pub fn is_ok(&self) -> bool {
        matches!(self, ResponseFrame::Ok { .. })
    }
}

/// Filled in by the transport adapter on the server side. Handlers read
/// caller identity from here, never from the frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallerContext {
    Host,
    Agent {
        session_id: String,
        agent_group_id: String,
        messaging_group_id: String,
        /// Thread of the message being answered, verified by the host.
        thread_id: Option<String>,
    },
}
