//! `Date`: a clock that tests can freeze, ISO output, and the parsing rules of V8 that code relies on.
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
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
    parse_iso(text).or_else(|| parse_loose(text)).filter(|ms| ms.abs() <= MAX_TIME)
}

struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn eat(&mut self, c: u8) -> bool {
        let found = self.0.first() == Some(&c);
        if found {
            self.0 = &self.0[1..];
        }
        found
    }
    fn digits(&mut self, count: usize) -> Option<i64> {
        let part = self.0.get(..count)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        self.0 = &self.0[count..];
        std::str::from_utf8(part).ok()?.parse().ok()
    }
    fn run(&mut self) -> &[u8] {
        let end = self.0.iter().position(|c| !c.is_ascii_digit()).unwrap_or(self.0.len());
        let (run, rest) = self.0.split_at(end);
        self.0 = rest;
        run
    }
}

fn parse_iso(text: &str) -> Option<i64> {
    let mut c = Cursor(text.as_bytes());
    let year = match c.0.first()? {
        b'+' | b'-' => {
            let negative = c.0[0] == b'-';
            c.0 = &c.0[1..];
            let year = c.digits(6)?;
            if negative && year == 0 {
                return None;
            }
            if negative { -year } else { year }
        }
        _ => c.digits(4)?,
    };
    let month = if c.eat(b'-') { c.digits(2)? } else { 1 };
    let day = if c.0.first() == Some(&b'-') && c.eat(b'-') { c.digits(2)? } else { 1 };
    if c.0.is_empty() {
        return join(year, month, day, 0, 0, 0, 0).map(|d| d.and_utc().timestamp_millis());
    }
    if !(c.eat(b'T') || c.eat(b't')) {
        return None;
    }
    let hour = c.digits(2)?;
    if !c.eat(b':') {
        return None;
    }
    let minute = c.digits(2)?;
    let mut second = 0;
    let mut milli = 0;
    if c.eat(b':') {
        second = c.digits(2)?;
        if c.eat(b'.') {
            let run = c.run();
            if run.is_empty() {
                return None;
            }
            milli = (0..3).fold(0, |n, i| n * 10 + run.get(i).map_or(0, |d| i64::from(d - b'0')));
        }
    }
    let local = join(year, month, day, hour, minute, second, milli)?;
    if c.0.is_empty() {
        return local_to_utc(local);
    }
    if c.eat(b'Z') || c.eat(b'z') {
        return c.0.is_empty().then(|| local.and_utc().timestamp_millis());
    }
    let sign = if c.eat(b'+') {
        1
    } else if c.eat(b'-') {
        -1
    } else {
        return None;
    };
    let hours = c.digits(2)?;
    c.eat(b':');
    let minutes = c.digits(2)?;
    if !c.0.is_empty() || hours > 23 || minutes > 59 {
        return None;
    }
    Some(local.and_utc().timestamp_millis() - sign * (hours * 60 + minutes) * 60_000)
}

/// Midnight may be written as 24:00:00.
fn join(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64, milli: i64) -> Option<NaiveDateTime> {
    // V8 accepts any day up to 31 and lets it roll over, so 2026-02-30 is 2 March.
    if !(1..=31).contains(&day)
        || minute > 59
        || second > 59
        || hour > 24
        || (hour == 24 && (minute, second, milli) != (0, 0, 0))
    {
        return None;
    }
    let first = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, u32::try_from(month).ok()?, 1)?;
    let ms = ((((day - 1) * 24 + hour) * 60 + minute) * 60 + second) * 1000 + milli;
    first.and_hms_opt(0, 0, 0)?.checked_add_signed(chrono::Duration::milliseconds(ms))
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

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

/// The older formats people type and mail headers use: "Jan 5, 2026 14:30", "5 Jan 2026 14:30 +0200", "2026-01-05 14:30".
fn parse_loose(text: &str) -> Option<i64> {
    let (mut year, mut month, mut day) = (None, None, None);
    let mut time: Option<(i64, i64, i64, i64)> = None;
    let mut offset: Option<i64> = None;
    let mut numbers: Vec<i64> = Vec::new();
    let cleaned = text.replace(',', " ");
    for word in cleaned.split_ascii_whitespace() {
        let lower = word.to_ascii_lowercase();
        if word.contains(':') && time.is_none() {
            let (clock, rest) = split_clock(&lower);
            let mut parts = clock.split(':');
            let mut part = || parts.next().map(|p| p.parse::<f64>());
            let hour = part()?.ok()? as i64;
            let minute = part()?.ok()? as i64;
            let second = part().transpose().ok()?.unwrap_or(0.0);
            time = Some((hour, minute, second as i64, ((second.fract() * 1000.0).round()) as i64));
            match rest {
                "" => {}
                "z" => offset = Some(0),
                "am" | "pm" => time = meridiem(time?, rest),
                _ => offset = Some(parse_offset(rest)?),
            }
        } else if lower == "am" || lower == "pm" {
            time = meridiem(time?, &lower);
        } else if matches!(lower.as_str(), "z" | "gmt" | "utc" | "ut") {
            offset = Some(0);
        } else if let Some(rest) = lower.strip_prefix("gmt").or_else(|| lower.strip_prefix("utc")) {
            offset = Some(parse_offset(rest)?);
        } else if lower.starts_with(['+', '-']) && time.is_some() {
            offset = Some(parse_offset(&lower)?);
        } else if lower.starts_with(|c: char| c.is_ascii_alphabetic()) {
            let name = lower.get(..3)?;
            match MONTHS.iter().position(|m| *m == name) {
                Some(at) => month = Some(at as i64 + 1),
                None if ["sun", "mon", "tue", "wed", "thu", "fri", "sat"].contains(&name) => {}
                None => return None,
            }
        } else {
            for part in lower.split(['/', '-']) {
                numbers.push(part.parse().ok()?);
            }
        }
    }
    match (month, numbers.as_slice()) {
        (Some(_), [d, y]) if *d <= 31 => (day, year) = (Some(*d), Some(*y)),
        (Some(_), [y, d]) => (day, year) = (Some(*d), Some(*y)),
        (None, [y, m, d]) if *y > 31 => (year, month, day) = (Some(*y), Some(*m), Some(*d)),
        (None, [m, d, y]) => (year, month, day) = (Some(*y), Some(*m), Some(*d)),
        _ => {}
    }
    let year = match year? {
        y @ 0..=49 => y + 2000,
        y @ 50..=99 => y + 1900,
        y => y,
    };
    let (hour, minute, second, milli) = time.unwrap_or_default();
    let local = join(year, month?, day?, hour, minute, second, milli)?;
    match offset {
        Some(minutes) => Some(local.and_utc().timestamp_millis() - minutes * 60_000),
        None => local_to_utc(local),
    }
}

fn split_clock(word: &str) -> (&str, &str) {
    let end = word.find(|c: char| !c.is_ascii_digit() && c != ':' && c != '.').unwrap_or(word.len());
    word.split_at(end)
}

fn meridiem((hour, minute, second, milli): (i64, i64, i64, i64), half: &str) -> Option<(i64, i64, i64, i64)> {
    if !(1..=12).contains(&hour) {
        return None;
    }
    Some((hour % 12 + if half == "pm" { 12 } else { 0 }, minute, second, milli))
}

fn parse_offset(text: &str) -> Option<i64> {
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = text[1..].chars().filter(|c| *c != ':').collect();
    let n: i64 = digits.parse().ok()?;
    Some(sign * if digits.len() <= 2 { n * 60 } else { n / 100 * 60 + n % 100 })
}
