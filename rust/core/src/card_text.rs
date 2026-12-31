//! Card-text helpers for untrusted values in host-built approval cards. They
//! depend on no channel: each channel escapes its own markup separately.
use jsrt::regex::{Regex, literal, replace_all, test};
use jsrt::string;
use std::sync::LazyLock;

static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| literal(r"[\p{Cc}\p{Cf}\p{Co}\u2028\u2029`]", "u"));
// An assigned emoji (plus an optional variation selector or skin tone) on each
// side of a joiner; Extended_Pictographic alone also covers reserved code points.
static EMOJI_BEFORE: LazyLock<Regex> =
    LazyLock::new(|| literal(r"(?=\p{Emoji})\p{Extended_Pictographic}(?:\u{FE0F}|\p{Emoji_Modifier})?$", "u"));
static EMOJI_AFTER: LazyLock<Regex> = LazyLock::new(|| literal(r"^(?=\p{Emoji})\p{Extended_Pictographic}", "u"));
static HTML_ENTITY: LazyLock<Regex> = LazyLock::new(|| literal(r"&(?=#?[0-9A-Za-z]+;)", ""));
static CUT_ESCAPE: LazyLock<Regex> = LazyLock::new(|| literal(r"\\(?:u(?:\{[0-9a-f]*|[0-9a-f]{0,3})?)?$", ""));

/// The last two characters before `at`: enough for an emoji and its modifier.
fn tail(text: &str, at: usize) -> &str {
    text[..at].char_indices().rev().nth(1).map_or(&text[..at], |(from, _)| &text[from..at])
}

/// ts: src/card-text.ts#escapeInvisibles
///
/// Render every control/format/invisible/bidi character, and backtick so a payload can
/// never close a card's code fence, as a visible \uXXXX escape. Applied to JSON-encoded
/// payload fields: JSON already escapes chars below 0x20, this covers the rest. A
/// zero-width joiner between two emoji is kept so joined emoji still render.
pub fn escape_invisibles(text: &str) -> String {
    replace_all(&INVISIBLE, text, |found| {
        let (Some(whole), Some(c)) = (found.get(0), found[0].chars().next()) else { return String::new() };
        if c == '\u{200d}' && test(&EMOJI_BEFORE, tail(text, whole.start())) && test(&EMOJI_AFTER, &text[whole.end()..])
        {
            return c.to_string();
        }
        let code = c as u32;
        if code > 0xffff { format!("\\u{{{code:x}}}") } else { format!("\\u{code:04x}") }
    })
}

/// ts: src/card-text.ts#quoteForCard
///
/// Quote an untrusted name or value for card text: one line, no fence or hidden
/// characters. Markdown renderers would decode `&#10;` into a line break and
/// turn `](` into a link that swallows host text, so both are shown escaped.
pub fn quote_for_card(value: &str) -> String {
    let escaped = escape_invisibles(&jsrt::json::quote(value));
    replace_all(&HTML_ENTITY, &escaped, |_| "\\u0026".into()).replace("](", "]\\u0028")
}

/// ts: src/card-text.ts#TRUNCATED_MARK
///
/// Appended by `fence_for_card` when it cuts text to its cap.
pub const TRUNCATED_MARK: &str = "… (truncated)";

/// ts: src/card-text.ts#fenceForCard
///
/// Fence untrusted multi-line text for card text: lines kept, nothing inside can
/// close the fence. `max_length` caps the escaped text (truncation mark
/// included), cut never inside an escape or a surrogate pair, since escaping
/// can grow text several times.
pub fn fence_for_card(text: &str, max_length: Option<usize>) -> String {
    let escape = |text: &str| text.split('\n').map(escape_invisibles).collect::<Vec<_>>().join("\n");
    let mut body;
    match max_length {
        None => body = escape(text),
        Some(max) => {
            // Escaping never shortens text, so a raw prefix one past the cap is enough.
            body = if string::len(text) > max { escape(string::head(text, max + 1)) } else { escape(text) };
            if string::len(&body) > max || string::len(text) > max {
                let cut = string::head(&body, max.saturating_sub(string::len(TRUNCATED_MARK)));
                body = replace_all(&CUT_ESCAPE, cut, |_| String::new()) + TRUNCATED_MARK;
            }
        }
    }
    format!("```\n{body}\n```")
}
