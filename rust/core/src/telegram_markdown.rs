//! Sanitize outbound text for Telegram's legacy `Markdown` parse mode.
//!
//! WORKAROUND: The @chat-adapter/telegram adapter hardcodes parse_mode=Markdown
//! (legacy) but its converter emits CommonMark. Messages with `**bold**`, odd
//! delimiter counts, or malformed links are rejected by Telegram and dropped
//! after retries.
use jsrt::regex::{Regex, literal, replace_all};
use std::sync::LazyLock;

static CODE: LazyLock<Regex> = LazyLock::new(|| literal(r"```[\s\S]*?```|`[^`\n]*`", ""));
static BULLET: LazyLock<Regex> = LazyLock::new(|| literal(r"^(\s*)[-+]\s+", "m"));
static RULE: LazyLock<Regex> = LazyLock::new(|| literal(r"^[ \t]*[-_*]{3,}[ \t]*$", "m"));
static BOLD: LazyLock<Regex> = LazyLock::new(|| literal(r"\*\*([^*\n]+?)\*\*", ""));
static UNDERLINE: LazyLock<Regex> = LazyLock::new(|| literal(r"__([^_\n]+?)__", ""));
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| literal(r"\x00CODE(\d+)\x00", ""));

/// ts: src/channels/telegram-markdown-sanitize.ts#sanitizeTelegramLegacyMarkdown
pub fn sanitize_telegram_legacy_markdown(input: &str) -> String {
    let mut code: Vec<String> = Vec::new();
    let mut text = replace_all(&CODE, input, |found| {
        code.push(found[0].to_string());
        format!("\0CODE{}\0", code.len() - 1)
    });

    // The adapter re-parses and re-stringifies markdown before sending, which
    // rewrites `- item` list bullets into `* item`, injecting unbalanced
    // asterisks that Telegram's legacy Markdown parser then rejects. Replace
    // list bullets with a plain Unicode bullet so the adapter treats the line as prose.
    text = replace_all(&BULLET, &text, |found| format!("{}• ", &found[1]));

    // Flatten Markdown horizontal rules (bare --- / *** / ___ lines) to a plain
    // Unicode divider. The parser doesn't understand HR syntax and the `*` / `_`
    // characters would otherwise unbalance the delimiter counts below.
    text = replace_all(&RULE, &text, |_| "⎯⎯⎯".into());
    text = replace_all(&BOLD, &text, |found| format!("*{}*", &found[1]));
    text = replace_all(&UNDERLINE, &text, |found| format!("_{}_", &found[1]));

    let odd = |c: char| text.matches(c).count() % 2 != 0;
    if odd('*') || odd('_') {
        text.retain(|c| c != '*' && c != '_');
    }
    if text.matches('[').count() != text.matches(']').count() {
        text.retain(|c| c != '[' && c != ']');
    }
    // A placeholder typed by the sender with no segment behind it prints as JavaScript would.
    replace_all(&PLACEHOLDER, &text, |found| {
        found[1].parse().ok().and_then(|at: usize| code.get(at).cloned()).unwrap_or_else(|| "undefined".into())
    })
}
