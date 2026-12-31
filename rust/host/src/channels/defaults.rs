//! What a channel says about itself, and what a new connection to it starts with.
use super::Channels;
use crate::db::messaging_groups::MessagingGroup;
use anyhow::{Result, bail};
use jsrt::{Value, json, regex};
use nanoclaw_core::log;
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextDefaults {
    /// `pattern`, `mention` or `mention-sticky`.
    pub engage_mode: String,
    #[serde(default)]
    pub engage_pattern: Option<String>,
    /// Whether a thread is a conversation of its own.
    pub threads: bool,
    /// `shared` or `per-thread`.
    #[serde(default)]
    pub session_mode: Option<String>,
    pub unknown_sender_policy: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ChannelDefaults {
    pub dm: ContextDefaults,
    pub group: ContextDefaults,
    /// `platform`, `dm-only` or `never`: when the channel can tell that the agent was mentioned.
    pub mentions: String,
}

impl ChannelDefaults {
    pub fn context(&self, is_group: bool) -> &ContextDefaults {
        if is_group { &self.group } else { &self.dm }
    }

    /// ts: src/channels/channel-registry.ts#fallbackChannelDefaults
    pub fn fallback(supports_threads: bool) -> Self {
        let context = |mode: &str, pattern: Option<&str>| ContextDefaults {
            engage_mode: mode.into(),
            engage_pattern: pattern.map(String::from),
            threads: supports_threads,
            session_mode: None,
            unknown_sender_policy: "request_approval".into(),
        };
        Self { dm: context("pattern", Some(".")), group: context("mention-sticky", None), mentions: "platform".into() }
    }

    /// ts: src/channels/channel-defaults.ts#resolveThreadPolicy
    ///
    /// Whether threads count for a wiring. Its own setting wins over the channel's.
    pub fn honors_threads(&self, wiring: Option<bool>, is_group: bool, supports_threads: bool) -> bool {
        wiring.unwrap_or(self.context(is_group).threads) && supports_threads
    }
}

/// A pattern for one agent: its name goes in as plain text, and a word boundary beside it stays
/// only where the name has a letter or digit.
fn with_name(pattern: &str, name: &str) -> String {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let mut pattern = pattern.to_string();
    if !word(name.chars().next()) {
        pattern = pattern.replace(r"\b{name}", "{name}");
    }
    if !word(name.chars().last()) {
        pattern = pattern.replace(r"{name}\b", "{name}");
    }
    let literal: String = name
        .chars()
        .flat_map(|c| {
            let special = r".*+?^${}()|[]\".contains(c);
            special.then_some('\\').into_iter().chain([c])
        })
        .collect();
    pattern.replace("{name}", &literal)
}

/// How a new wiring starts.
#[derive(Clone, Debug, PartialEq)]
pub struct WiringDefaults {
    pub engage_mode: String,
    pub engage_pattern: Option<String>,
    pub session_mode: String,
    pub threads: Option<bool>,
}

impl Channels {
    /// ts: src/channels/channel-defaults.ts#resolveWiringDefaults
    pub fn wiring_defaults(
        &self,
        key: &str,
        channel_type: Option<&str>,
        is_group: bool,
        agent_name: &str,
    ) -> Result<WiringDefaults> {
        let declared = self.defaults(key, channel_type);
        let context = declared.context(is_group);
        let threads = (context.session_mode.as_deref() == Some("per-thread")).then_some(true);
        let mut engage_mode = context.engage_mode.as_str();
        if engage_mode == "mention-sticky" && !threads.unwrap_or(context.threads) {
            engage_mode = "mention";
        }
        let engage_pattern = match context.engage_pattern.as_deref().filter(|pattern| !pattern.is_empty()) {
            _ if engage_mode != "pattern" => None,
            Some(pattern) => Some(with_name(pattern, agent_name)),
            None => bail!(
                "Channel '{key}' declares engageMode 'pattern' without an engagePattern ({} context)",
                if is_group { "group" } else { "dm" }
            ),
        };
        Ok(WiringDefaults {
            engage_mode: engage_mode.into(),
            engage_pattern,
            session_mode: context.session_mode.clone().unwrap_or_else(|| "shared".into()),
            threads,
        })
    }

    /// ts: src/channels/channel-defaults.ts#resolveUnknownSenderPolicy
    pub fn unknown_sender_policy(&self, key: &str, channel_type: Option<&str>, is_group: bool) -> String {
        self.defaults(key, channel_type).context(is_group).unknown_sender_policy.clone()
    }

    /// ts: src/channels/channel-defaults.ts#validateEngageAgainstChannel
    ///
    /// Refuse values that can never work on the chat's channel. `mention-sticky` without threads
    /// becomes `mention`.
    pub fn check_engagement(&self, wiring: &mut jsrt::Map<String, Value>, chat: &MessagingGroup) -> Result<()> {
        let set = |key: &str| wiring.get(key).filter(|value| !value.is_null());
        let mode = set("engage_mode").and_then(Value::as_str).unwrap_or_default().to_string();
        if mode == "pattern" && set("engage_pattern").is_none_or(|pattern| pattern == "") {
            bail!("engage_mode 'pattern' requires --engage-pattern (use \".\" to match every message)");
        }
        let (key, kind) = (chat.instance.as_str(), Some(chat.channel_type.as_str()));
        let explicit = set("threads").map(|threads| *threads != json!(0) && *threads != json!(false));
        let declared = self.has_declared_defaults(key, kind).then(|| self.defaults(key, kind));
        let inherited = declared.as_ref().map(|declared| declared.context(chat.is_group).threads);
        if set("session_mode").is_some_and(|mode| mode == "per-thread") && !explicit.or(inherited).unwrap_or(true) {
            let why = match explicit {
                Some(_) => "(explicit threads=false)".to_string(),
                None => format!(
                    "(threads is NULL and channel '{key}' declares threads: false for its {} context)",
                    if chat.is_group { "group" } else { "dm" }
                ),
            };
            bail!(
                "session_mode 'per-thread' requires honored thread ids, but this wiring's thread policy resolves off \
                 {why} — set --threads true, or keep session_mode 'shared'"
            );
        }
        let Some(declared) = declared.filter(|_| mode == "mention" || mode == "mention-sticky") else { return Ok(()) };
        if declared.mentions == "never" {
            bail!(
                "engage_mode '{mode}' can never engage on channel '{key}' — its adapter declares mentions: 'never' \
                 (no mention signal is emitted; use --engage-mode pattern)"
            );
        }
        if mode == "mention-sticky" && !explicit.or(inherited).unwrap_or(false) {
            let fields = json!({"channel": key, "messagingGroupId": chat.id});
            log::warn("mention-sticky requires thread ids — coerced to mention", fields);
            wiring.insert("engage_mode".into(), json!("mention"));
        }
        Ok(())
    }
}

/// Whether a wiring's pattern matches a text. `.` matches also what has no text, and a pattern that
/// cannot be read matches everything, so that its owner notices.
pub fn pattern_matches(pattern: Option<&str>, text: &str) -> bool {
    let pattern = pattern.unwrap_or(".");
    pattern == "." || regex::compile(pattern, "").map_or(true, |regex| regex::test(&regex, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    // verifies: src/channels/channel-defaults.ts#resolveWiringDefaults
    #[test]
    fn the_agents_name_is_plain_text_in_a_pattern() {
        assert_eq!(with_name(r"\b{name}\b", "Andy"), r"\bAndy\b");
        assert_eq!(with_name(r"\b{name}\b", "C++"), r"\bC\+\+");
        assert_eq!(with_name(r"\b{name}\b", "(x)"), r"\(x\)");
    }

    #[test]
    fn unreadable_patterns_match_everything() {
        assert!(pattern_matches(Some("("), "hello"));
        assert!(pattern_matches(None, ""));
        assert!(pattern_matches(Some("^he(?=l)"), "hello"));
        assert!(!pattern_matches(Some("^x"), "hello"));
    }
}
