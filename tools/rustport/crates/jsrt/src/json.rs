//! `JSON.parse`, `JSON.stringify` and truthiness over `serde_json::Value`.
use serde_json::{Map, Number, Value};
use std::fmt::Write;

/// Largest integer a JavaScript number holds exactly.
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

/// `JSON.parse(text)`: numbers are doubles, and integer-like keys come first in ascending order.
pub fn parse(text: &str) -> Result<Value, serde_json::Error> {
    // JSON.parse allows only these four, and rejects a byte order mark.
    match serde_json::from_str::<Value>(text) {
        Ok(value) => Ok(settle(value)),
        Err(error) => match replace_what_rust_refuses(text) {
            Some(fixed) => serde_json::from_str(&fixed).map(settle),
            None => Err(error),
        },
    }
}

/// Two things are legal in JavaScript only. `\ud83d` without its other half becomes U+FFFD here.
/// A number too large for a double is infinite there, and null here, as `JSON.stringify` writes it.
fn replace_what_rust_refuses(text: &str) -> Option<String> {
    let unit = |at: usize| -> Option<u32> {
        let hex = text.get(at..at + 6)?.strip_prefix("\\u")?;
        u32::from_str_radix(hex, 16).ok()
    };
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut at = 0;
    let mut in_string = false;
    while at < text.len() {
        let c = text.as_bytes()[at];
        if !in_string && (c == b'-' || c.is_ascii_digit()) {
            let is_part = |c: char| c.is_ascii_digit() || "+-.eE".contains(c);
            let end = text[at..].find(|c| !is_part(c)).map_or(text.len(), |n| at + n);
            let is_infinite = text[at..end].parse::<f64>().is_ok_and(f64::is_infinite);
            out.push_str(if is_infinite { "null" } else { &text[at..end] });
            changed |= is_infinite;
            at = end;
            continue;
        }
        if c == b'"' {
            in_string = !in_string;
        }
        if c != b'\\' {
            // The bytes of one character belong together.
            let next = at + text[at..].chars().next().map_or(1, char::len_utf8);
            let end =
                text[next..].find(|c: char| c == '"' || c == '\\' || !in_string && (c == '-' || c.is_ascii_digit()));
            let end = end.map_or(text.len(), |n| next + n);
            out.push_str(&text[at..end]);
            at = end;
            continue;
        }
        match unit(at) {
            Some(0xd800..=0xdbff) if matches!(unit(at + 6), Some(0xdc00..=0xdfff)) => {
                out.push_str(&text[at..at + 12]);
                at += 12;
            }
            Some(0xd800..=0xdfff) => {
                out.push('\u{fffd}');
                changed = true;
                at += 6;
            }
            _ => {
                let end = text[at + 1..].chars().next().map_or(at + 1, |c| at + 1 + c.len_utf8());
                out.push_str(&text[at..end]);
                at = end;
            }
        }
    }
    changed.then_some(out)
}

/// Bring a value to the shape JavaScript would hold it in.
pub fn settle(value: Value) -> Value {
    match value {
        Value::Number(n) => n.as_f64().map_or(Value::Null, number),
        Value::Array(items) => Value::Array(items.into_iter().map(settle).collect()),
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().map(|(k, v)| (k, settle(v))).collect();
            sort_indexes(&mut entries, |(key, _)| key);
            Value::Object(Map::from_iter(entries))
        }
        other => other,
    }
}

/// Integer-like keys come first, in ascending order.
fn sort_indexes<T>(entries: &mut [T], key: impl Fn(&T) -> &str) {
    if entries.iter().any(|entry| array_index(key(entry)).is_some()) {
        entries.sort_by_key(|entry| array_index(key(entry)).map_or(u64::MAX, u64::from));
    }
}

fn array_index(key: &str) -> Option<u32> {
    let n: u32 = key.parse().ok()?;
    (n != u32::MAX && n.to_string() == key).then_some(n)
}

/// A JavaScript number as a JSON value. NaN and the infinities become null, as in `JSON.stringify`.
pub fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE {
        Value::from(n as i64)
    } else {
        Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}

/// `JSON.stringify(value)`
pub fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write(&mut out, value, "", 0);
    out
}

/// `JSON.stringify(value, null, spaces)`
pub fn stringify_pretty(value: &Value, spaces: usize) -> String {
    let mut out = String::new();
    write(&mut out, value, &" ".repeat(spaces.min(10)), 0);
    out
}

fn write(out: &mut String, value: &Value, indent: &str, depth: usize) {
    let line = |out: &mut String, depth: usize| {
        if !indent.is_empty() {
            out.push('\n');
            out.push_str(&indent.repeat(depth));
        }
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            out.push_str(&crate::number::to_string(n.as_f64().map_or(0.0, |n| if n == 0.0 { 0.0 } else { n })))
        }
        Value::String(s) => quote_into(out, s),
        Value::Array(items) if items.is_empty() => out.push_str("[]"),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                line(out, depth + 1);
                write(out, item, indent, depth + 1);
            }
            line(out, depth);
            out.push(']');
        }
        Value::Object(map) if map.is_empty() => out.push_str("{}"),
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            sort_indexes(&mut entries, |(key, _)| key);
            for (i, (key, item)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                line(out, depth + 1);
                quote_into(out, key);
                out.push(':');
                if !indent.is_empty() {
                    out.push(' ');
                }
                write(out, item, indent, depth + 1);
            }
            line(out, depth);
            out.push('}');
        }
    }
}

/// `JSON.stringify(text)`
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    quote_into(&mut out, text);
    out
}

fn quote_into(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `Boolean(value)`
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `String(value)` for a value that came from JSON.
pub fn to_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            items.iter().map(|v| if v.is_null() { String::new() } else { to_text(v) }).collect::<Vec<_>>().join(",")
        }
        Value::Object(_) => "[object Object]".into(),
        other => stringify(other),
    }
}

/// `typeof value`, with "object" for null and arrays.
pub fn type_of(value: &Value) -> &'static str {
    match value {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        _ => "object",
    }
}
