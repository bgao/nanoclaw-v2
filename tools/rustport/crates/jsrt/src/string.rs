//! `String.prototype` with UTF-16 lengths and offsets.

/// White space and line terminators, as `trim()` and `\s` see them.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

pub fn trim_start(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

pub fn trim_end(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// `s.length`
pub fn len(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.encode_utf16().count() }
}

fn units(s: &str, from: usize, to: usize) -> String {
    if from >= to {
        return String::new();
    }
    if s.is_ascii() {
        return s[from.min(s.len())..to.min(s.len())].to_string();
    }
    let cut: Vec<u16> = s.encode_utf16().skip(from).take(to - from).collect();
    String::from_utf16_lossy(&cut)
}

/// `s.slice(start, end)`. Negative offsets count from the end.
pub fn slice(s: &str, start: i64, end: Option<i64>) -> String {
    let length = len(s) as i64;
    let clamp = |at: i64| (if at < 0 { (length + at).max(0) } else { at.min(length) }) as usize;
    units(s, clamp(start), clamp(end.unwrap_or(length)))
}

/// `s.indexOf(needle)` in UTF-16 units.
pub fn index_of(s: &str, needle: &str) -> Option<usize> {
    s.find(needle).map(|at| len(&s[..at]))
}

/// `s.split(/\s+/)`, which keeps an empty piece at either end.
pub fn split_space(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if !is_space(c) {
            continue;
        }
        out.push(&s[from..at]);
        let mut end = at + c.len_utf8();
        while let Some(&(next, c)) = chars.peek() {
            if !is_space(c) {
                break;
            }
            end = next + c.len_utf8();
            chars.next();
        }
        from = end;
    }
    out.push(&s[from..]);
    out
}

/// `s.padStart(width, fill)` for a one-unit fill.
pub fn pad_start(s: &str, width: usize, fill: char) -> String {
    let missing = width.saturating_sub(len(s));
    std::iter::repeat_n(fill, missing).chain(s.chars()).collect()
}

/// `s.padEnd(width, fill)` for a one-unit fill.
pub fn pad_end(s: &str, width: usize, fill: char) -> String {
    let missing = width.saturating_sub(len(s));
    s.chars().chain(std::iter::repeat_n(fill, missing)).collect()
}

/// The order `sort()` and `<` use: by UTF-16 unit, which differs from Rust's above U+FFFF.
pub fn compare(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The first `units` UTF-16 units, without the half a cut through a surrogate pair would leave.
pub fn head(s: &str, units: usize) -> &str {
    if s.len() <= units {
        return s;
    }
    let mut left = units;
    for (at, c) in s.char_indices() {
        match left.checked_sub(c.len_utf16()) {
            Some(rest) => left = rest,
            None => return &s[..at],
        }
    }
    s
}
