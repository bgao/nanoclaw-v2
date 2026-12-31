use crate::timezone::normalize_stored_timezone;
use jsrt::Value;
use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskContent {
    pub prompt: String,
    pub script: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_timezone: Option<String>,
    pub origin_session_id: Option<String>,
    /// The thread the task was asked from; its replies to that chat go back there.
    pub origin_thread_id: Option<String>,
    /// The chat the task was asked from, kept so the thread still applies after that session is gone.
    pub origin_messaging_group_id: Option<String>,
}

/// ts: src/modules/scheduling/task-content.ts#parseTaskContent
///
/// Decode the storage-neutral task content envelope. Content that predates the JSON
/// envelope is a plain prompt.
pub fn parse_task_content(raw: &str) -> TaskContent {
    // Reading a property of null throws in the original, so null takes the plain-prompt path too.
    let parsed = match jsrt::json::parse(raw) {
        Ok(parsed) if !parsed.is_null() => parsed,
        _ => return TaskContent { prompt: raw.to_string(), ..TaskContent::default() },
    };
    let text = |key: &str| parsed.get(key).and_then(Value::as_str).map(String::from);
    TaskContent {
        prompt: text("prompt").unwrap_or_default(),
        script: text("script"),
        schedule_timezone: text("scheduleTimezone").and_then(|tz| normalize_stored_timezone(&tz)),
        origin_session_id: text("originSessionId"),
        origin_thread_id: text("originThreadId"),
        origin_messaging_group_id: text("originMessagingGroupId"),
    }
}
