//! Shared ask_question payload schema + normalization.
//!
//! Producers (host-side approvals, container-side ask_user_question MCP tool)
//! emit an `ask_question` payload. Options may be bare strings for ergonomics,
//! but are normalized here into a consistent shape before delivery, persistence,
//! and rendering.
use jsrt::{Value, string};
use serde::{Deserialize, Serialize};

/// Chat SDK button styles. Slack maps primary to green and danger to red; platforms
/// without button colors (Telegram) ignore it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OptionStyle {
    Primary,
    Danger,
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedOption {
    pub label: String,
    pub selected_label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<OptionStyle>,
}

/// ts: src/channels/ask-question.ts#normalizeOption
pub fn normalize_option(raw: &Value) -> NormalizedOption {
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(String::from);
    let label = raw.as_str().map(String::from).or_else(|| text("label")).unwrap_or_default();
    NormalizedOption {
        selected_label: text("selectedLabel").unwrap_or_else(|| label.clone()),
        value: text("value").unwrap_or_else(|| label.clone()),
        style: match raw.get("style").and_then(Value::as_str) {
            Some("primary") => Some(OptionStyle::Primary),
            Some("danger") => Some(OptionStyle::Danger),
            Some("default") => Some(OptionStyle::Default),
            _ => None,
        },
        label,
    }
}

/// ts: src/channels/ask-question.ts#normalizeOptions
pub fn normalize_options(raw: &[Value]) -> Vec<NormalizedOption> {
    raw.iter().map(normalize_option).collect()
}

/// ts: src/channels/ask-question.ts#MAX_CARD_QUESTION_LENGTH
///
/// Longest title plus question an approval request may carry, so it shows in
/// full even where a platform caps a whole card's text, with room for markup
/// escaping to double it. A channel with a lower cap declares its own.
pub const MAX_CARD_QUESTION_LENGTH: usize = 2000;

/// ts: src/channels/ask-question.ts#CardTooLongError
///
/// A card refused because the platform can't show it in full; the message says why.
#[derive(Debug, PartialEq, Eq)]
pub struct CardTooLong(pub String);

impl std::fmt::Display for CardTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CardTooLong {}

/// ts: src/channels/ask-question.ts#cardQuestionTooLong
///
/// Why a card with this title and question can't be sent, or `None` when it fits.
pub fn card_question_too_long(title: &str, question: &str, max: usize) -> Option<String> {
    let length = string::len(title) + string::len(question);
    (length > max)
        .then(|| format!("the request is too long to show in full on a card ({length} characters, limit {max})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/channels/ask-question.ts#CardTooLongError
    #[test]
    fn the_refusal_carries_its_reason() {
        let reason = card_question_too_long("ab", "c", 2).unwrap();
        let error = anyhow::Error::new(CardTooLong(reason.clone()));
        assert_eq!(error.to_string(), reason);
        assert!(error.downcast_ref::<CardTooLong>().is_some());
    }
}
