//! Compile a JavaScript regular expression with JavaScript's meaning of `\s`, `\w`, `\d`, `\b`, `.` and `$`.
pub use fancy_regex::Regex;

pub type Captures<'t> = fancy_regex::Captures<'t, str>;

const SPACE: &str = r"\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
const BREAKS: &str = r"\n\r\u{2028}\u{2029}";

/// Compile `/pattern/flags`. Of the flags, `i`, `m` and `s` change the result; `g` and `y` belong to the caller.
///
/// Always matches whole characters, as with `u`. Without `u`, JavaScript sees two units in an emoji:
/// `/^.$/` does not match one there, and does here.
pub fn compile(pattern: &str, flags: &str) -> Result<Regex, String> {
    let translated = translate(pattern, flags)?;
    Regex::new(&translated).map_err(|error| format!("Invalid regular expression: /{pattern}/{flags}: {error}"))
}

/// For patterns written in the program. Panics on a bad one, like a regex literal that does not parse.
pub fn literal(pattern: &str, flags: &str) -> Regex {
    compile(pattern, flags).unwrap_or_else(|error| panic!("{error}"))
}

/// `re.test(text)`. A match that gives up for taking too long counts as no match.
pub fn test(re: &Regex, text: &str) -> bool {
    re.is_match(text).unwrap_or(false)
}

/// `text.replace(re, fn)` for a global expression.
pub fn replace_all(re: &Regex, text: &str, mut with: impl FnMut(&Captures) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for found in re.captures_iter(text) {
        let Ok(found) = found else { break };
        let Some(whole) = found.get(0) else { break };
        out.push_str(&text[last..whole.start()]);
        out.push_str(&with(&found));
        last = whole.end();
    }
    out.push_str(&text[last..]);
    out
}

fn translate(pattern: &str, flags: &str) -> Result<String, String> {
    let (multi, dot_all) = (flags.contains('m'), flags.contains('s'));
    let mut out = String::from(if flags.contains('i') { "(?i)" } else { "" });
    let chars: Vec<char> = pattern.chars().collect();
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '\\' => {
                let next = *chars
                    .get(i)
                    .ok_or_else(|| format!("Invalid regular expression: /{pattern}/{flags}: \\ at end of pattern"))?;
                i += 1;
                escape(&mut out, &chars, &mut i, next, in_class);
            }
            '[' if in_class => out.push_str(r"\["),
            '[' if chars.get(i) == Some(&'^') && chars.get(i + 1) == Some(&']') => {
                out.push_str(r"(?s:.)");
                i += 2;
            }
            '[' if chars.get(i) == Some(&']') => {
                out.push_str(r"(?!)");
                i += 1;
            }
            '[' => {
                in_class = true;
                out.push('[');
                if chars.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            // These pairs are set operations in Rust and plain characters in JavaScript.
            '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '-' if in_class && chars.get(i) == Some(&'-') => out.push_str(r"\-"),
            '.' if !in_class && !dot_all => {
                out.push_str("[^");
                out.push_str(BREAKS);
                out.push(']');
            }
            '.' if !in_class => out.push_str("(?s:.)"),
            '^' if !in_class && multi => out.push_str(&format!("(?:\\A|(?<=[{BREAKS}]))")),
            '$' if !in_class && multi => out.push_str(&format!("(?=[{BREAKS}]|\\z)")),
            '^' if !in_class => out.push_str(r"\A"),
            '$' if !in_class => out.push_str(r"\z"),
            // A brace that does not start a count is a plain character without the `u` flag.
            '{' if !in_class && !is_count(&chars[i..]) => out.push_str(r"\{"),
            '}' if !in_class && !closes_count(&chars[..i - 1]) => out.push_str(r"\}"),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// `2}`, `2,}` or `2,3}`, and anything after it.
fn is_count(rest: &[char]) -> bool {
    rest.iter().position(|c| *c == '}').is_some_and(|end| is_range(&rest[..end]))
}
fn is_range(text: &[char]) -> bool {
    let mut parts = text.split(|c| *c == ',');
    let is_number = |part: &[char]| part.iter().all(char::is_ascii_digit);
    let from = parts.next().is_some_and(|from| !from.is_empty() && is_number(from));
    from && parts.next().is_none_or(is_number) && parts.next().is_none()
}

fn closes_count(before: &[char]) -> bool {
    before.iter().rposition(|c| *c == '{').is_some_and(|at| is_range(&before[at + 1..]))
}

fn escape(out: &mut String, chars: &[char], i: &mut usize, next: char, in_class: bool) {
    let hex = |from: usize, count: usize| -> Option<u32> {
        let digits: String = chars.get(from..from + count)?.iter().collect();
        u32::from_str_radix(&digits, 16).ok()
    };
    let mut push_code = |code: u32| match char::from_u32(code) {
        Some(c) => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
        None => out.push_str(r"\u{fffd}"),
    };
    match next {
        's' if in_class => out.push_str(SPACE),
        's' => out.push_str(&format!("[{SPACE}]")),
        'S' => out.push_str(&format!("[^{SPACE}]")),
        'd' if in_class => out.push_str("0-9"),
        'd' => out.push_str("[0-9]"),
        'D' => out.push_str("[^0-9]"),
        'w' if in_class => out.push_str("A-Za-z0-9_"),
        'w' => out.push_str("[A-Za-z0-9_]"),
        'W' => out.push_str("[^A-Za-z0-9_]"),
        'b' if in_class => out.push_str(r"\x08"),
        // Spelled out because fancy-regex has no ASCII-only word boundary.
        'b' => out.push_str("(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))"),
        'B' => out.push_str("(?:(?<=[A-Za-z0-9_])(?=[A-Za-z0-9_])|(?<![A-Za-z0-9_])(?![A-Za-z0-9_]))"),
        'v' => out.push_str(r"\x0B"),
        '0' if !chars.get(*i).is_some_and(char::is_ascii_digit) => out.push_str(r"\x00"),
        'x' => match hex(*i, 2) {
            Some(code) => {
                push_code(code);
                *i += 2;
            }
            None => out.push('x'),
        },
        'u' if chars.get(*i) == Some(&'{') => {
            let end = chars[*i..].iter().position(|c| *c == '}').map_or(chars.len(), |n| *i + n);
            push_code(hex(*i + 1, end - *i - 1).unwrap_or(0xfffd));
            *i = (end + 1).min(chars.len());
        }
        'u' => {
            let follows = chars.get(*i + 4) == Some(&'\\') && chars.get(*i + 5) == Some(&'u');
            match (hex(*i, 4), follows.then(|| hex(*i + 6, 4)).flatten()) {
                (Some(high @ 0xd800..=0xdbff), Some(low @ 0xdc00..=0xdfff)) => {
                    push_code(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00));
                    *i += 10;
                }
                (Some(code), _) => {
                    push_code(code);
                    *i += 4;
                }
                (None, _) => out.push('u'),
            }
        }
        'p' | 'P' if chars.get(*i) == Some(&'{') => {
            let end = chars[*i..].iter().position(|c| *c == '}').map_or(chars.len(), |n| *i + n + 1);
            out.push('\\');
            out.push(next);
            out.extend(&chars[*i..end]);
            *i = end;
        }
        'n' | 'r' | 't' | 'f' | 'k' => {
            out.push('\\');
            out.push(next);
        }
        c if c.is_ascii_digit() => {
            out.push('\\');
            out.push(c);
        }
        // An escaped letter with no meaning of its own is that letter.
        c if c.is_ascii_alphanumeric() || !c.is_ascii() || c == '/' => out.push(c),
        c => {
            out.push('\\');
            out.push(c);
        }
    }
}
