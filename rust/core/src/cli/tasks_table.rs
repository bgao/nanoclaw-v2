//! Compact aligned-table renderer for `ncl tasks list` (human mode only).
//!
//! A task series is a recurring job; each fire is a run. This surfaces the run history
//! the raw row hides (run count, last/next fire, schedule) as an aligned table.
use jsrt::regex::{Regex, literal, test};
use jsrt::{Value, date, string};
use std::sync::LazyLock;

const COLS: [&str; 9] = ["SERIES", "SCHEDULE", "RUNS", "FAILED", "LAST RUN", "NEXT RUN", "STATUS", "AGE", "PROMPT"];

static HAS_ZONE: LazyLock<Regex> = LazyLock::new(|| literal(r"[Z+]|[+-]\d\d:\d\d$", ""));

fn parse_ms(iso: &str) -> Option<i64> {
    if test(&HAS_ZONE, iso) { date::parse(iso) } else { date::parse(&format!("{iso}Z")) }
}

/// "1m ago" / "in 30s": coarse, human relative time.
fn duration(ms: i64) -> String {
    let s = ms.unsigned_abs() as f64 / 1000.0;
    // Math.round takes halves up, as `round` does for positive numbers.
    let (n, unit) = match s {
        s if s < 60.0 => (s, 's'),
        s if s < 3600.0 => (s / 60.0, 'm'),
        s if s < 86400.0 => (s / 3600.0, 'h'),
        s => (s / 86400.0, 'd'),
    };
    format!("{}{unit}", n.round())
}

fn last_run(iso: Option<&str>, now: i64) -> String {
    let Some(iso) = iso else { return "-".into() };
    parse_ms(iso).map_or_else(|| iso.into(), |at| format!("{} ago", duration(now - at)))
}

fn next_run(iso: Option<&str>, now: i64) -> String {
    let Some(iso) = iso else { return "-".into() };
    match parse_ms(iso) {
        None => iso.into(),
        Some(at) if at <= now => "due".into(),
        Some(at) => format!("in {}", duration(at - now)),
    }
}

/// How long since the series was created.
fn age(iso: Option<&str>, now: i64) -> String {
    iso.and_then(parse_ms).map_or_else(|| "-".into(), |at| duration(now - at))
}

fn clip(text: &str, max: usize) -> String {
    let words: Vec<&str> = string::split_space(string::trim(text));
    let line = words.join(" ");
    if string::len(&line) > max { string::slice(&line, 0, Some(max as i64 - 1)) + "…" } else { line }
}

/// ts: src/cli/format-tasks.ts#formatTasksTable
pub fn format_tasks_table(rows: &[Value], now: i64) -> String {
    if rows.is_empty() {
        return "No tasks.".into();
    }
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let text = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
            let count = |key: &str| row.get(key).filter(|v| !v.is_null()).map_or("0".into(), jsrt::json::to_text);
            let next = next_run(text("next_run"), now);
            vec![
                text("series_id").unwrap_or_default().into(), // full id, copy-pasteable into `ncl tasks get --id <…>`
                text("schedule").unwrap_or("once").into(),
                count("runs"),
                count("failed_runs"),
                last_run(text("last_run"), now),
                match (text("next_run_local"), text("timezone")) {
                    (Some(local), Some(zone)) => format!("{local} {zone} ({next})"),
                    _ => next,
                },
                row.get("status").and_then(Value::as_str).unwrap_or("-").into(),
                age(text("created_at"), now),
                clip(text("prompt").unwrap_or_default(), 40),
            ]
        })
        .collect();
    let widths: Vec<usize> =
        (0..COLS.len()).map(|i| body.iter().map(|row| string::len(&row[i])).fold(COLS[i].len(), usize::max)).collect();
    let line = |cells: &[String]| {
        let padded: Vec<String> = cells.iter().zip(&widths).map(|(c, w)| string::pad_end(c, *w, ' ')).collect();
        string::trim_end(&padded.join("  ")).to_string()
    };
    let head = line(&COLS.map(String::from));
    std::iter::once(head).chain(body.iter().map(|row| line(row))).collect::<Vec<_>>().join("\n")
}
