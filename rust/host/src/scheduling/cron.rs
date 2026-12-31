//! Cron schedules, read as the `cron-parser` package reads them.
//!
//! A schedule runs once at a time that the clock shows twice, unless it runs every hour. A time
//! that the clock skips runs in the hour after.
use anyhow::{Result, anyhow, bail};
use chrono::{Datelike, Days, NaiveDate, NaiveDateTime, TimeDelta, Timelike};
use jsrt::regex::{self, Regex};
use nanoclaw_core::{id, timezone};
use std::collections::BTreeSet;
use std::sync::LazyLock;

const MAX_LENGTH: usize = 1024;
const MAX_VALUES: usize = 256;
/// Long enough for any day that ever comes, such as a fifth Friday on 29 February.
const MAX_DAYS: u64 = 366 * 60;
const MINUTE: i64 = 60_000;

struct Spec {
    name: &'static str,
    min: u32,
    max: u32,
    aliases: &'static [&'static str],
    /// What the first alias stands for.
    first_alias: u32,
    allows_last: bool,
}

const DAY_OF_MONTH: usize = 3;
const DAY_OF_WEEK: usize = 5;
const MONTHS: &[&str] = &["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const DAYS: &[&str] = &["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const FIELDS: [Spec; 6] = [
    Spec { name: "Second", min: 0, max: 59, aliases: &[], first_alias: 0, allows_last: false },
    Spec { name: "Minute", min: 0, max: 59, aliases: &[], first_alias: 0, allows_last: false },
    Spec { name: "Hour", min: 0, max: 23, aliases: &[], first_alias: 0, allows_last: false },
    Spec { name: "DayOfMonth", min: 1, max: 31, aliases: &[], first_alias: 0, allows_last: true },
    Spec { name: "Month", min: 1, max: 12, aliases: MONTHS, first_alias: 1, allows_last: false },
    Spec { name: "DayOfWeek", min: 0, max: 7, aliases: DAYS, first_alias: 0, allows_last: true },
];

#[derive(Clone, Debug, Default, PartialEq)]
struct Field {
    values: BTreeSet<u32>,
    is_any: bool,
    /// The last day of the month, or the last of these weekdays in it.
    is_last: bool,
    last_weekdays: BTreeSet<u32>,
    /// Only the weekday's nth in the month.
    nth: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cron([Field; 6]);

fn number(text: &str) -> Option<u32> {
    text.parse().ok().filter(|_| text.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Names of months and days as numbers. A name has to stand alone: `SUN6` is no day.
fn without_aliases(text: &str, spec: &Spec) -> Result<String> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| regex::literal("[a-z]{3}", "i"));
    let mut out = String::new();
    let mut end = 0;
    for found in NAME.find_iter(text).flatten() {
        let name = found.as_str().to_lowercase();
        let Some(at) = spec.aliases.iter().position(|alias| *alias == name) else {
            bail!("Validation error, cannot resolve alias \"{name}\"");
        };
        let rest = &text[found.end()..];
        let word = |c: char| c.is_ascii_alphanumeric();
        let is_followed = match rest.strip_prefix(['L', 'l']) {
            Some(after) => after.starts_with(word),
            None => rest.starts_with(word),
        };
        if is_followed || text[..found.start()].ends_with(|c: char| word(c) || c == '/') {
            bail!("Invalid alias, got value: {text}");
        }
        out += &text[end..found.start()];
        out += &(spec.first_alias + at as u32).to_string();
        end = found.end();
    }
    Ok(out + &text[end..])
}

/// `H` is any value, chosen once.
fn without_hashes(text: &str, spec: &Spec, max: u32) -> Result<String> {
    static HASH: LazyLock<Regex> = LazyLock::new(|| regex::literal(r"H(?:\((\d+)-(\d+)\))?(?:\/(\d+))?", ""));
    let random = f64::from(u32::from_be_bytes(id::random_bytes())) / (f64::from(u32::MAX) + 1.0);
    let mut out = String::new();
    let mut end = 0;
    for found in HASH.captures_iter(text).flatten() {
        let group = |at: usize| found.get(at).and_then(|group| number(group.as_str()));
        let (from, to) = match (group(1), group(2)) {
            (Some(from), Some(to)) if from > to => bail!("Invalid range: {from}-{to}, min > max"),
            (Some(from), Some(to)) => (from.max(spec.min), to.min(spec.max)),
            _ => (spec.min, if group(3).is_some() { spec.max } else { max }),
        };
        if from > to {
            bail!("Invalid range, no usable value in the {} field", spec.name);
        }
        let any = from + (random * f64::from(to - from + 1)) as u32;
        let values: Vec<String> = match group(3) {
            Some(0) => bail!("Invalid step: 0, must be positive"),
            Some(step) => {
                let start = u64::from(from / step * step) + (random * f64::from(step)) as u64;
                let values = (start..=u64::from(to)).step_by(step as usize).filter(|value| *value >= u64::from(from));
                values.map(|value| value.to_string()).collect()
            }
            None => vec![],
        };
        let Some(whole) = found.get(0) else { continue };
        out += &text[end..whole.start()];
        out += &if values.is_empty() { any.to_string() } else { values.join(",") };
        end = whole.end();
    }
    Ok(out + &text[end..])
}

/// `is_lenient` also takes what older versions of the package took: a value twice, and `/5`,
/// which it read as a plain 0. That stays, so that a stored schedule never changes how often it runs.
fn parse_field(raw: &str, spec: &Spec, max_hashed: u32, is_lenient: bool) -> Result<Field> {
    let mut field = Field { is_any: raw == "*" || raw == "?", ..Field::default() };
    let is_weekday = spec.name == FIELDS[DAY_OF_WEEK].name;
    let mut text = raw;
    if is_weekday && let Some((day, nth)) = raw.rsplit_once('#') {
        if let Some(odd) = raw.chars().find(|c| ",-/L".contains(*c)) {
            bail!("Constraint error, invalid dayOfWeek `#` and `{odd}` special characters are incompatible");
        }
        let nth = number(nth).filter(|nth| (1..=5).contains(nth) && !day.contains('#'));
        field.nth = Some(nth.ok_or_else(|| anyhow!("Constraint error, invalid dayOfWeek occurrence number (#)"))?);
        text = day;
    }
    let text = if spec.aliases.is_empty() { text.to_string() } else { without_aliases(text, spec)? };
    let is_allowed = |c: char| c.is_ascii_digit() || "?,*H/-()".contains(c) || spec.allows_last && c == 'L';
    if text.is_empty() || !text.chars().all(is_allowed) {
        bail!("Invalid characters, got value: {text}");
    }
    let text = without_hashes(&text, spec, max_hashed)?;
    let mut count = 0;
    for item in text.split(',') {
        if item.is_empty() {
            bail!("Invalid list value format");
        }
        if spec.allows_last
            && let Some(day) = item.strip_suffix('L')
        {
            count += 1;
            if count > MAX_VALUES {
                bail!("Constraint error, too many values in {} field, expected at most {MAX_VALUES}", spec.name);
            }
            match number(day).filter(|day| is_weekday && *day <= 7) {
                Some(day) => drop(field.last_weekdays.insert(day % 7)),
                None if !is_weekday && day.is_empty() => field.is_last = true,
                None => bail!("CronField Validation error, got value {item}"),
            }
            continue;
        }
        let (range, step) = match item.split_once('/') {
            Some((_, step)) if step.contains('/') => bail!("Invalid repeat: {item}"),
            Some((range, step)) => (range, Some(step)),
            None => (item, None),
        };
        let is_bare = range.is_empty() && step.and_then(number).is_some_and(|step| step > 0);
        let (range, step) = if is_bare && is_lenient && spec.min == 0 { ("0", None) } else { (range, step) };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" || range == "?" => (Some(spec.min), Some(spec.max)),
            Some((from, to)) => (number(from), number(to)),
            None if step.is_some() => (number(range), Some(spec.max)),
            None => (number(range), number(range)),
        };
        let Spec { min, max, name, .. } = spec;
        let (Some(from), Some(to)) = (from, to) else {
            bail!("Constraint error, got range {range} expected range {min}-{max}");
        };
        if from < *min || to > *max {
            let got = if from == to { format!("value {from}") } else { format!("range {from}-{to}") };
            bail!("Constraint error, got {got} expected range {min}-{max}");
        }
        if from > to {
            bail!("Invalid range: {from}-{to}, min({from}) > max({to})");
        }
        let step = step.map_or(Some(1), number).filter(|step| *step > 0);
        let step = step.ok_or_else(|| anyhow!("Constraint error, cannot repeat at every {item} time."))?;
        let mut seen = BTreeSet::new();
        for value in (from..=to).step_by(step as usize) {
            let value = if is_weekday { value % 7 } else { value };
            count += 1;
            if count > MAX_VALUES {
                bail!("Constraint error, too many values in {name} field, expected at most {MAX_VALUES}");
            }
            // Sunday is both 0 and 7, so a range may hold it twice.
            if seen.insert(value) && !field.values.insert(value) && !is_lenient {
                bail!("Cron{name} Validation error, duplicate values found: {value}");
            }
        }
    }
    Ok(field)
}

impl Cron {
    fn read(expression: &str, is_lenient: bool) -> Result<Self> {
        let expression = match expression {
            "@yearly" | "@annually" => "0 0 0 1 1 *",
            "@monthly" => "0 0 0 1 * *",
            "@weekly" => "0 0 0 * * 0",
            "@daily" => "0 0 0 * * *",
            "@hourly" => "0 0 * * * *",
            "@minutely" => "0 * * * * *",
            "@secondly" => "* * * * * *",
            "@weekdays" => "0 0 0 * * 1-5",
            "@weekends" => "0 0 0 * * 0,6",
            "" => "0 * * * * *",
            other => other,
        };
        if expression.len() > MAX_LENGTH {
            bail!("Invalid cron expression, too long, expected at most {MAX_LENGTH} characters");
        }
        let given: Vec<&str> = expression.split_whitespace().collect();
        if given.len() > FIELDS.len() {
            bail!("Invalid cron expression, too many fields");
        }
        let mut raw = ["0", "*", "*", "*", "*", "*"];
        let from = raw.len() - given.len();
        raw[from..].copy_from_slice(&given);
        let mut fields: [Field; 6] = Default::default();
        // The month first: which days there are depends on it.
        for at in [0, 1, 2, 4, 3, 5] {
            let max_hashed = if at == DAY_OF_MONTH { 28 } else { FIELDS[at].max };
            fields[at] = parse_field(raw[at], &FIELDS[at], max_hashed, is_lenient)?;
        }
        let longest =
            fields[4].values.iter().map(|month| [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][*month as usize - 1]);
        let longest = longest.max().unwrap_or(31);
        let days = &fields[DAY_OF_MONTH];
        if !days.is_last && days.values.first().is_some_and(|day| *day > longest) {
            bail!("Invalid explicit day of month definition");
        }
        Ok(Self(fields))
    }

    /// Only what the package takes today.
    pub fn parse(expression: &str) -> Result<Self> {
        Self::read(expression, false)
    }

    /// ts: src/modules/scheduling/cron.ts#parseCronExpression
    ///
    /// Also what it took before, for the schedules that are stored already.
    pub fn parse_stored(expression: &str) -> Result<Self> {
        Self::read(expression, false).or_else(|error| Self::read(expression, true).map_err(|_| error))
    }

    fn has_day(&self, day: NaiveDate) -> bool {
        let [_, _, _, dates, months, weekdays] = &self.0;
        if !months.values.contains(&day.month()) {
            return false;
        }
        let weekday = day.weekday().num_days_from_sunday();
        let is_nth = weekdays.nth.is_none_or(|nth| day.day().div_ceil(7) == nth);
        let in_last_week = day.checked_add_days(Days::new(7)).is_some_and(|next| next.month() != day.month());
        let is_last_day = day.succ_opt().is_some_and(|next| next.month() != day.month());
        let by_date = dates.values.contains(&day.day()) || dates.is_last && is_last_day;
        let by_weekday =
            weekdays.values.contains(&weekday) && is_nth || in_last_week && weekdays.last_weekdays.contains(&weekday);
        match (dates.is_any, weekdays.is_any) {
            (false, false) => by_date || by_weekday,
            (true, false) => by_weekday,
            (_, true) => by_date,
        }
    }

    /// The instants of a day, in ms since 1970.
    fn runs_on(&self, day: NaiveDate, timezone: &str) -> Vec<i64> {
        let [seconds, minutes, hours, ..] = &self.0;
        let midnight = day.and_time(chrono::NaiveTime::MIN);
        let as_if_utc = midnight.and_utc().timestamp_millis();
        let mut runs = Vec::new();
        let mut before: Option<NaiveDateTime> = None;
        let mut latest: Option<NaiveDateTime> = None;
        let mut skipped: Vec<u32> = Vec::new();
        // A day further than the day itself, both ways: a stored offset may be up to 23:59.
        for at in (as_if_utc - 24 * 60 * MINUTE..as_if_utc + 48 * 60 * MINUTE).step_by(MINUTE as usize) {
            let Some(now) = timezone::local(at, timezone) else { continue };
            let expected = before.replace(now).and_then(|before| before.checked_add_signed(TimeDelta::minutes(1)));
            if now.date() != day {
                continue;
            }
            if let Some(expected) = expected.filter(|expected| *expected < now) {
                let gone = (now - expected).num_minutes().unsigned_abs().div_ceil(60) as u32;
                skipped = (0..gone).map(|more| (expected.hour() + more) % 24).filter(|h| *h != now.hour()).collect();
                skipped.push(now.hour());
            } else if skipped.last().is_some_and(|landing| *landing != now.hour()) {
                skipped.clear();
            }
            let is_repeated = latest.is_some_and(|latest| now <= latest);
            latest = latest.max(Some(now));
            let is_due = hours.values.contains(&now.hour()) || skipped.iter().any(|hour| hours.values.contains(hour));
            if is_due && minutes.values.contains(&now.minute()) && (!is_repeated || hours.values.len() == 24) {
                runs.extend(seconds.values.iter().map(|second| at + i64::from(*second) * 1000));
            }
        }
        runs
    }

    /// The runs after `from`, soonest first.
    pub fn runs_after(&self, from: i64, timezone: &str) -> impl Iterator<Item = i64> {
        let first = timezone::local(from, timezone).map(|now| now.date());
        let days = first.into_iter().flat_map(|first| first.iter_days()).take(MAX_DAYS as usize);
        days.filter(|day| self.has_day(*day))
            .flat_map(move |day| self.runs_on(day, timezone))
            .filter(move |run| *run > from)
    }

    pub fn next(&self, from: i64, timezone: &str) -> Result<i64> {
        self.runs_after(from, timezone).next().ok_or_else(|| anyhow!("Invalid expression, loop limit exceeded"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsrt::date;

    fn runs(expression: &str, from: &str, timezone: &str, count: usize) -> Vec<String> {
        let cron = Cron::parse_stored(expression).unwrap();
        let from = date::parse(from).unwrap();
        cron.runs_after(from, timezone).take(count).filter_map(date::to_iso).collect()
    }

    // verifies: src/modules/scheduling/cron.ts#parseCronExpression
    #[test]
    fn clock_changes() {
        // New York skips 02:00 to 03:00 on 9 March 2025, and has 01:00 to 02:00 twice on 2 November.
        let zone = "America/New_York";
        assert_eq!(
            runs("30 2 * * *", "2025-03-09T00:00:00Z", zone, 2),
            ["2025-03-09T07:30:00.000Z", "2025-03-10T06:30:00.000Z"]
        );
        assert_eq!(
            runs("30 1 * * *", "2025-11-02T00:00:00Z", zone, 2),
            ["2025-11-02T05:30:00.000Z", "2025-11-03T06:30:00.000Z"]
        );
        assert_eq!(
            runs("30 * * * *", "2025-11-02T05:00:00Z", zone, 3),
            ["2025-11-02T05:30:00.000Z", "2025-11-02T06:30:00.000Z", "2025-11-02T07:30:00.000Z"]
        );
    }

    // verifies: src/modules/scheduling/cron.ts#parseCronExpression
    #[test]
    fn far_offsets_have_whole_days() {
        assert_eq!(runs("0 0 * * *", "2025-01-15T00:00:00Z", "+16:00", 1), ["2025-01-15T08:00:00.000Z"]);
        assert_eq!(runs("0 23 * * *", "2025-01-15T00:00:00Z", "-16:00", 1), ["2025-01-15T15:00:00.000Z"]);
    }

    // verifies: src/modules/scheduling/cron.ts#parseCronExpression
    #[test]
    fn days() {
        let first = |expression: &str| runs(expression, "2025-01-15T12:00:00Z", "UTC", 1).remove(0);
        assert_eq!(first("0 9 L * *"), "2025-01-31T09:00:00.000Z");
        assert_eq!(first("0 9 * * 5L"), "2025-01-31T09:00:00.000Z");
        assert_eq!(first("0 9 * * MON#1"), "2025-02-03T09:00:00.000Z");
        assert_eq!(first("0 9 1 * fri"), "2025-01-17T09:00:00.000Z");
        assert_eq!(first("0 0 29 2 *"), "2028-02-29T00:00:00.000Z");
        assert_eq!(first("*/20 0 12 * * *"), "2025-01-15T12:00:20.000Z");
    }

    // verifies: src/modules/scheduling/cron.ts#parseCronExpression
    #[test]
    fn old_forms_are_read_when_they_are_stored() {
        assert!(Cron::parse("/5 * * * *").is_err() && Cron::parse_stored("/5 * * * *").is_ok());
        // Once an hour, as it always was, and not every 5 minutes.
        assert_eq!(
            runs("/5 * * * *", "2025-01-15T12:10:00Z", "UTC", 2),
            ["2025-01-15T13:00:00.000Z", "2025-01-15T14:00:00.000Z"]
        );
        assert!(Cron::parse_stored(&format!("0 0 {} * *", vec!["L"; 301].join(","))).is_err());
        assert!(Cron::parse("1,1 * * * *").is_err() && Cron::parse_stored("1,1 * * * *").is_ok());
        for bad in
            ["60 * * * *", "* * * * * * *", "x", "0 0 30 2 *", "0 0 * * L", "5-1 * * * *", "*/0 * * * *", "1, * * * *"]
        {
            assert!(Cron::parse_stored(bad).is_err(), "{bad}");
        }
    }
}
