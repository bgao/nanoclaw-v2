//! Canonical slash-command parse, shared by the host command gate and the
//! runner that executes commands. Both must name a message's command the same
//! way, or the gate can let through a command the runner then executes.
use jsrt::{Value, regex, string};
use std::sync::LazyLock;

/// ts: src/slash-command.ts#commandText
///
/// The text a command is read from: the trimmed `text` field of JSON content,
/// or the whole trimmed content when it is not JSON.
pub fn command_text(content: &str) -> String {
    match jsrt::json::parse(content) {
        Err(_) => string::trim(content).to_string(),
        Ok(parsed) => parsed.get("text").and_then(Value::as_str).map(string::trim).unwrap_or("").to_string(),
    }
}

// `/name@botname`: Telegram appends the bot's username to commands sent in
// group chats. A token with another `/` or `@` (a path, an npm scope) is left whole.
static BOT_SUFFIXED_COMMAND: LazyLock<regex::Regex> = LazyLock::new(|| regex::literal(r"^(\/[^\s/@]+)@\w+$", ""));

/// The first whitespace-delimited token.
fn first_token(text: &str) -> &str {
    text.split(string::is_space).next().unwrap_or("")
}

/// The first token without a `@botname` suffix.
fn command_token(text: &str) -> String {
    let token = first_token(text);
    match BOT_SUFFIXED_COMMAND.captures(token) {
        Ok(Some(found)) => found.get(1).map_or("", |m| m.as_str()).to_string(),
        _ => token.to_string(),
    }
}

/// ts: src/slash-command.ts#slashCommandName
///
/// The command `text` names, or `None` when it is not a slash command: the first
/// whitespace-delimited token, lowercased, without a `@botname` suffix.
pub fn slash_command_name(text: &str) -> Option<String> {
    text.starts_with('/').then(|| command_token(text).to_lowercase())
}

/// ts: src/slash-command.ts#withoutBotSuffix
///
/// `text` with the `@botname` dropped from its command token (case and
/// arguments kept), so a provider that dispatches the raw text runs the
/// command the gate checked.
pub fn without_bot_suffix(text: &str) -> String {
    if !text.starts_with('/') {
        return text.to_string();
    }
    command_token(text) + &text[first_token(text).len()..]
}
