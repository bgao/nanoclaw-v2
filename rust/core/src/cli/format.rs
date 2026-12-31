//! Output formatting for the `ncl` binary. Two modes:
//!   - human (default): a small auto-table for arrays of flat records,
//!     JSON for everything else, plain "error: ..." line for !ok.
//!   - json: the response frame, pretty-printed.
use crate::timezone::format_local_stamp;
use jsrt::regex::{Regex, literal, test};
use jsrt::{Map, Value, date, json, string};
use std::sync::LazyLock;

/// A string is treated as a display timestamp only when the WHOLE value is a
/// UTC ISO instant; embedded occurrences inside longer strings may be machine
/// payloads and stay raw.
static ISO_UTC: LazyLock<Regex> = LazyLock::new(|| literal(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(:\d{2}(\.\d+)?)?Z$", ""));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatMode {
    Human,
    Json,
}

/// ts: src/cli/format.ts#localizeIsoTimestamps
///
/// Human display shows local time; --json keeps the ISO machine contract.
/// The "YYYY-MM-DD HH:mm" stamp shape round-trips: a naive string is read as
/// local wall-clock time, so a value copied from `ncl tasks get` output into
/// `--process-after` means what it shows.
pub fn localize_iso_timestamps(value: &Value, timezone: &str) -> Value {
    match value {
        Value::String(text) if test(&ISO_UTC, text) => json!(format_local_stamp(date::parse(text), timezone)),
        Value::Array(items) => items.iter().map(|item| localize_iso_timestamps(item, timezone)).collect(),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), localize_iso_timestamps(v, timezone))).collect())
        }
        other => other.clone(),
    }
}

/// ts: src/cli/format.ts#formatResponse
///
/// Takes the frame as received, so `--json` prints fields this version does not know.
pub fn format_response(response: &Value, mode: FormatMode, timezone: &str) -> String {
    if mode == FormatMode::Json {
        return jsrt::json::stringify_pretty(response, 2) + "\n";
    }
    if jsrt::json::truthy(&response["ok"]) {
        return format_human(&response["data"], timezone) + "\n";
    }
    let part = |key: &str| response["error"].get(key).map_or_else(|| "undefined".into(), jsrt::json::to_text);
    format!("error ({}): {}\n", part("code"), part("message"))
}

fn format_human(data: &Value, timezone: &str) -> String {
    match localize_iso_timestamps(data, timezone) {
        Value::Null => String::new(),
        Value::String(text) => text,
        Value::Array(rows) if rows.iter().all(is_flat_record) => {
            render_table(&rows.iter().filter_map(Value::as_object).collect::<Vec<_>>())
        }
        data => jsrt::json::stringify_pretty(&data, 2),
    }
}

fn is_flat_record(value: &Value) -> bool {
    value.as_object().is_some_and(|record| !record.values().any(|v| v.is_object() || v.is_array()))
}

fn render_table(rows: &[&Map<String, Value>]) -> String {
    let Some(first) = rows.first() else { return "(no rows)".into() };
    let cols: Vec<&str> = first.keys().map(String::as_str).collect();
    let cell = |row: &Map<String, Value>, col: &str| {
        row.get(col).filter(|v| !v.is_null()).map_or_else(String::new, jsrt::json::to_text)
    };
    let body: Vec<Vec<String>> = rows.iter().map(|row| cols.iter().map(|col| cell(row, col)).collect()).collect();
    let widths: Vec<usize> = (0..cols.len())
        .map(|i| body.iter().map(|row| string::len(&row[i])).fold(string::len(cols[i]), usize::max))
        .collect();
    let line = |cells: Vec<String>| {
        let padded: Vec<String> = cells.iter().zip(&widths).map(|(c, w)| string::pad_end(c, *w, ' ')).collect();
        padded.join("  ")
    };
    let mut lines =
        vec![line(cols.iter().map(|c| c.to_string()).collect()), line(widths.iter().map(|w| "─".repeat(*w)).collect())];
    lines.extend(body.into_iter().map(line));
    lines.join("\n")
}
