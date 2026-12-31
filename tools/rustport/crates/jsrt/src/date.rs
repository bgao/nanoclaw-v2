//! `Date`: a clock that tests can freeze, ISO output and parsing.
use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone, Utc};
use std::cell::Cell;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_TIME: i64 = 8_640_000_000_000_000;

thread_local! {
    static FROZEN: Cell<Option<i64>> = const { Cell::new(None) };
}

/// `Date.now()`
pub fn now() -> i64 {
    FROZEN.get().unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64))
}

/// Freeze this thread's clock, or release it with `None`.
pub fn freeze(at: Option<i64>) {
    FROZEN.set(at);
}

pub fn utc(ms: i64) -> Option<DateTime<Utc>> {
    if ms.abs() > MAX_TIME { None } else { Utc.timestamp_millis_opt(ms).single() }
}

/// `new Date(ms).toISOString()`. `None` where JavaScript throws `Invalid time value`.
pub fn to_iso(ms: i64) -> Option<String> {
    let date = utc(ms)?;
    let time = date.format("%m-%dT%H:%M:%S%.3fZ");
    Some(match date.year() {
        year @ 0..=9999 => format!("{year:04}-{time}"),
        year => format!("{}{:06}-{time}", if year < 0 { '-' } else { '+' }, year.abs()),
    })
}

/// `new Date().toISOString()`
pub fn now_iso() -> String {
    to_iso(now()).unwrap_or_default()
}

/// `Date.parse(text)`, with `None` for NaN. Text without an offset is local time, except a bare ISO date.
pub fn parse(text: &str) -> Option<i64> {
    let (local, offset_minutes) = crate::date_parse::parse(text)?;
    let ms = match offset_minutes {
        Some(minutes) => local.and_utc().timestamp_millis() - minutes * 60_000,
        None => local_to_utc(local)?,
    };
    (ms.abs() <= MAX_TIME).then_some(ms)
}

fn local_to_utc(local: NaiveDateTime) -> Option<i64> {
    // `TZ` decides, as it does for Node. A skipped hour takes the offset before the change.
    if let Some(zone) = std::env::var("TZ").ok().and_then(|tz| tz.parse::<chrono_tz::Tz>().ok()) {
        return resolve(&zone, local);
    }
    resolve(&Local, local)
}

/// Wall-clock time in a zone as UTC milliseconds.
pub fn resolve<Z: TimeZone>(zone: &Z, local: NaiveDateTime) -> Option<i64> {
    match zone.from_local_datetime(&local).earliest() {
        Some(date) => Some(date.timestamp_millis()),
        None => {
            let before = zone.from_local_datetime(&(local - chrono::Duration::hours(3))).earliest()?;
            Some(before.timestamp_millis() + 3 * 3_600_000)
        }
    }
}
