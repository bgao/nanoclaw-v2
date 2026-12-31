//! Reading SQLite columns the way the original's driver does.
use jsrt::date;
use jsrt::regex::{Regex, literal, test};
use rusqlite::Row;
use rusqlite::types::ValueRef;
use std::sync::LazyLock;

/// Text as stored, with invalid UTF-8 replaced. Numbers are written out, null is `None`.
pub fn column_text(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(column)? {
        ValueRef::Null => None,
        ValueRef::Integer(n) => Some(n.to_string()),
        ValueRef::Real(n) => Some(jsrt::number::to_string(n)),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
    })
}

/// A column the schema says is never null.
pub(super) fn required(row: &Row<'_>, column: &str) -> rusqlite::Result<String> {
    column_text(row, column).map(Option::unwrap_or_default)
}

static SQLITE_TIMESTAMP: LazyLock<Regex> =
    LazyLock::new(|| literal(r"^\d{4}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(?:\.\d+)?$", ""));

/// SQLite's own `YYYY-MM-DD HH:MM:SS` is UTC without saying so. Anything unreadable is left as it is.
pub fn sqlite_timestamp(value: String) -> String {
    let source = if test(&SQLITE_TIMESTAMP, &value) { value.replacen(' ', "T", 1) + "Z" } else { value.clone() };
    date::parse(&source).and_then(date::to_iso).unwrap_or(value)
}
