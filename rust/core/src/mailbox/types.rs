use super::model::{ContainerRecord, names};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MailboxSessionKey {
    pub agent_group_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageRetry {
    pub id: String,
    pub tries: i64,
    pub process_after: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundRoute {
    pub channel_type: Option<String>,
    pub platform_id: Option<String>,
    pub thread_id: Option<String>,
}

/// A due trigger message, with the later of its timestamp and process_after.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DueMessage {
    pub message_id: String,
    pub due_since: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessingClaim {
    pub message_id: String,
    pub status_changed: String,
}

/// The tool a container is running, if any.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerState {
    pub current_tool: Option<String>,
    pub tool_declared_timeout_ms: Option<i64>,
    pub tool_started_at: Option<String>,
}

impl From<ContainerRecord> for ContainerState {
    fn from(record: ContainerRecord) -> Self {
        Self {
            current_tool: record.current_tool,
            tool_declared_timeout_ms: record.tool_declared_timeout_ms,
            tool_started_at: record.tool_started_at,
        }
    }
}

/// `None` leaves a field alone; `Some(None)` clears it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskUpdate {
    pub prompt: Option<String>,
    pub script: Option<Option<String>>,
    pub schedule_timezone: Option<String>,
    pub recurrence: Option<Option<String>>,
    pub process_after: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStats {
    pub runs: i64,
    pub last_run: Option<String>,
    pub failed_runs: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecurringMessage {
    pub id: String,
    pub content: String,
    pub recurrence: String,
    pub series_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxHistoryMessage {
    pub timestamp: String,
    pub kind: String,
    pub content: String,
    /// Outbound only: the platform's id for the delivered message, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_message_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxTimelineMessage {
    pub timestamp: String,
    pub content: String,
    /// The platform's id for the message, when known. Lets a read of the platform's history skip it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_message_id: Option<String>,
}

names!(
    /// Whether anything woke a session, or it holds only silent chat.
    WakeEvidence { Woken = "woken", Chatter = "chatter", None = "none" }
);
