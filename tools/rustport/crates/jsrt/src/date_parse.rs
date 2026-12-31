//! V8's date parser: ISO strings first, then the forgiving older formats people type,
//! such as "Jan 5, 2026 2:30 pm" and "2026-1-5 14:30 +0200".
use chrono::{Duration, NaiveDate, NaiveDateTime};

/// Wall-clock time and its offset in minutes. No offset means local time.
pub(crate) fn parse(text: &str) -> Option<(NaiveDateTime, Option<i64>)> {
    let mut parser =
        Parser { scan: Scanner::new(text), day: Day::default(), time: Time::default(), zone: Zone::default() };
    parser.run()?;
    let (year, month, day) = parser.day.finish()?;
    let ms = parser.time.finish()?;
    // A day past the end of its month rolls over, so 2026-02-30 is 2 March.
    let first = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, u32::try_from(month).ok()?, 1)?;
    let local = first.and_hms_opt(0, 0, 0)?.checked_add_signed(Duration::milliseconds((day - 1) * 86_400_000 + ms))?;
    Some((local, parser.zone.finish()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token {
    Number { value: i64, length: usize },
    Symbol(char),
    Word(Word),
    Space,
    Unknown,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Word {
    Month(i64),
    /// Hours that an "am" or "pm" adds.
    Half(i64),
    /// Hours from UTC.
    Zone(i64),
    T,
    Other,
}

const WORDS: [(&str, Word); 27] = [
    ("jan", Word::Month(1)),
    ("feb", Word::Month(2)),
    ("mar", Word::Month(3)),
    ("apr", Word::Month(4)),
    ("may", Word::Month(5)),
    ("jun", Word::Month(6)),
    ("jul", Word::Month(7)),
    ("aug", Word::Month(8)),
    ("sep", Word::Month(9)),
    ("oct", Word::Month(10)),
    ("nov", Word::Month(11)),
    ("dec", Word::Month(12)),
    ("am", Word::Half(0)),
    ("pm", Word::Half(12)),
    ("ut", Word::Zone(0)),
    ("utc", Word::Zone(0)),
    ("z", Word::Zone(0)),
    ("gmt", Word::Zone(0)),
    ("cdt", Word::Zone(-5)),
    ("cst", Word::Zone(-6)),
    ("edt", Word::Zone(-4)),
    ("est", Word::Zone(-5)),
    ("mdt", Word::Zone(-6)),
    ("mst", Word::Zone(-7)),
    ("pdt", Word::Zone(-7)),
    ("pst", Word::Zone(-8)),
    ("t", Word::T),
];

/// Only month names may go on after their third letter.
fn word(text: &str) -> Word {
    // V8 folds case by setting one bit, which changes characters outside A to Z too.
    let folded: String = text.chars().map(|c| char::from_u32(c as u32 | 0x20).unwrap_or(c)).collect();
    let found = WORDS
        .iter()
        .find(|(name, word)| folded == *name || (matches!(word, Word::Month(_)) && folded.starts_with(name)));
    found.map_or(Word::Other, |(_, word)| *word)
}

struct Scanner<'a> {
    rest: &'a str,
    next: Token,
    /// Length of the word in `next`.
    word_length: usize,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        // V8 takes NUL for the end.
        let text = text.split('\0').next().unwrap_or(text);
        let mut scanner = Self { rest: text, next: Token::End, word_length: 0 };
        scanner.next = scanner.scan();
        scanner
    }
    fn take(&mut self) -> Token {
        let token = self.next;
        self.next = self.scan();
        token
    }
    fn skip(&mut self, symbol: char) -> bool {
        let found = self.next == Token::Symbol(symbol);
        if found {
            self.take();
        }
        found
    }
    /// The number, if it is next and has this many digits.
    fn fixed(&self, digits: usize) -> Option<i64> {
        match self.next {
            Token::Number { value, length } if length == digits => Some(value),
            _ => None,
        }
    }
    fn advance(&mut self, bytes: usize) -> &'a str {
        let (head, rest) = self.rest.split_at(bytes);
        self.rest = rest;
        head
    }
    fn scan(&mut self) -> Token {
        let Some(c) = self.rest.chars().next() else { return Token::End };
        let run = |is: fn(char) -> bool| self.rest.find(|c| !is(c)).unwrap_or(self.rest.len());
        if c.is_ascii_digit() {
            let digits = self.advance(run(|c| c.is_ascii_digit()));
            // Digits after the ninth significant one are dropped.
            let significant = digits.trim_start_matches('0').bytes().take(9);
            let value = significant.fold(0, |n, d| n * 10 + i64::from(d - b'0'));
            return Token::Number { value, length: digits.len() };
        }
        if matches!(c, ':' | '-' | '+' | '.' | ')') {
            self.advance(1);
            return Token::Symbol(c);
        }
        if c >= 'A' && !crate::string::is_space(c) {
            let text = self.advance(run(|c| c >= 'A' && !crate::string::is_space(c)));
            self.word_length = text.len();
            return Token::Word(word(text));
        }
        if c == '(' {
            self.skip_parentheses();
            return Token::Unknown;
        }
        self.advance(c.len_utf8());
        if crate::string::is_space(c) { Token::Space } else { Token::Unknown }
    }
    fn skip_parentheses(&mut self) {
        let mut depth = 0;
        let end = self.rest.char_indices().find(|(_, c)| {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        self.advance(end.map_or(self.rest.len(), |(at, _)| at + 1));
    }
}

#[derive(Default)]
struct Day {
    parts: Vec<i64>,
    month: Option<i64>,
    iso: bool,
}

impl Day {
    fn add(&mut self, n: i64) -> Option<()> {
        (self.parts.len() < 3).then(|| self.parts.push(n))
    }
    fn finish(&self) -> Option<(i64, i64, i64)> {
        if self.parts.is_empty() {
            return None;
        }
        let part = |at: usize| self.parts.get(at).copied().unwrap_or(1);
        let is_day = |n: i64| (1..=31).contains(&n);
        let (year, month, day) = match self.month {
            None if self.iso || !is_day(part(0)) => (part(0), part(1), part(2)),
            None => (part(2), part(0), part(1)),
            Some(month) if !is_day(part(0)) => (part(0), month, part(1)),
            Some(month) => (part(1), month, part(0)),
        };
        let year = match year {
            _ if self.iso => year,
            0..=49 => year + 2000,
            50..=99 => year + 1900,
            _ => year,
        };
        ((1..=12).contains(&month) && is_day(day)).then_some((year, month, day))
    }
}

#[derive(Default)]
struct Time {
    parts: Vec<i64>,
    half: Option<i64>,
}

impl Time {
    fn expects(&self, n: i64) -> bool {
        match self.parts.len() {
            1 | 2 => (0..60).contains(&n),
            3 => (0..1000).contains(&n),
            _ => false,
        }
    }
    fn add(&mut self, n: i64) -> Option<()> {
        (self.parts.len() < 4).then(|| self.parts.push(n))
    }
    fn add_final(&mut self, n: i64) {
        self.parts.push(n);
        self.parts.resize(4, 0);
    }
    /// Milliseconds into the day. Midnight may be written as 24:00.
    fn finish(&self) -> Option<i64> {
        let part = |at: usize| self.parts.get(at).copied().unwrap_or(0);
        let (mut hour, minute, second, milli) = (part(0), part(1), part(2), part(3));
        if let Some(half) = self.half {
            if !(0..=12).contains(&hour) {
                return None;
            }
            hour = hour % 12 + half;
        }
        let ordinary = hour < 24 && minute < 60 && second < 60 && milli < 1000;
        let midnight = (hour, minute, second, milli) == (24, 0, 0, 0);
        (ordinary || midnight).then_some(((hour * 60 + minute) * 60 + second) * 1000 + milli)
    }
}

#[derive(Default)]
struct Zone {
    sign: Option<i64>,
    hour: Option<i64>,
    minute: Option<i64>,
}

impl Zone {
    fn set_hours(&mut self, hours: i64) {
        *self = Self { sign: Some(if hours < 0 { -1 } else { 1 }), hour: Some(hours.abs()), minute: Some(0) };
    }
    fn is_utc(&self) -> bool {
        (self.hour, self.minute) == (Some(0), Some(0))
    }
    fn expects(&self, n: i64) -> bool {
        self.hour.is_some() && self.minute.is_none() && (0..60).contains(&n)
    }
    fn finish(&self) -> Option<i64> {
        self.sign.map(|sign| sign * (self.hour.unwrap_or(0) * 60 + self.minute.unwrap_or(0)))
    }
}

struct Parser<'a> {
    scan: Scanner<'a>,
    day: Day,
    time: Time,
    zone: Zone,
}

/// Digits after a decimal point as thousandths, dropping any after the third.
fn milliseconds(value: i64, length: usize) -> i64 {
    match length {
        1 => value * 100,
        2 => value * 10,
        3 => value,
        length => value / 10_i64.pow(length.min(9) as u32 - 3),
    }
}

impl Parser<'_> {
    fn run(&mut self) -> Option<()> {
        // Whatever the ISO form cannot use goes on to the older rules, with the parts read so far kept.
        let mut token = self.iso()?;
        let mut seen_number = !self.day.parts.is_empty();
        while token != Token::End {
            self.loose(token, &mut seen_number)?;
            token = self.scan.take();
        }
        Some(())
    }

    /// `None` when the text is no date at all, `End` when it was a complete ISO date,
    /// and otherwise the first token that did not fit.
    fn iso(&mut self) -> Option<Token> {
        if let Token::Symbol(sign @ ('+' | '-')) = self.scan.next {
            let token = self.scan.take();
            let Some(year) = self.scan.fixed(6) else { return Some(token) };
            self.scan.take();
            if sign == '-' && year == 0 {
                return Some(token);
            }
            self.day.add(if sign == '-' { -year } else { year });
        } else if let Some(year) = self.scan.fixed(4) {
            self.scan.take();
            self.day.add(year);
        } else {
            return Some(self.scan.take());
        }
        for limit in [12, 31] {
            if !self.scan.skip('-') {
                break;
            }
            let Some(n) = self.scan.fixed(2).filter(|n| (1..=limit).contains(n)) else {
                return Some(self.scan.take());
            };
            self.day.add(n);
            self.scan.take();
        }
        if self.scan.next == Token::Word(Word::T) {
            self.scan.take();
            self.iso_time()?;
        } else if self.scan.next != Token::End {
            return Some(self.scan.take());
        }
        // A date alone is UTC. A date with a time but no offset is local.
        if self.zone.hour.is_none() && self.time.parts.is_empty() {
            self.zone.set_hours(0);
        }
        self.day.iso = true;
        Some(Token::End)
    }

    fn two_digits(&mut self, limit: i64) -> Option<i64> {
        let n = self.scan.fixed(2).filter(|n| *n < limit)?;
        self.scan.take();
        Some(n)
    }

    fn iso_time(&mut self) -> Option<()> {
        let hour = self.two_digits(25)?;
        let limit = if hour == 24 { 1 } else { 60 };
        self.time.add(hour);
        if !self.scan.skip(':') {
            return None;
        }
        let minute = self.two_digits(limit)?;
        self.time.add(minute);
        if self.scan.skip(':') {
            let second = self.two_digits(limit)?;
            self.time.add(second);
            if self.scan.skip('.') {
                let Token::Number { value, length } = self.scan.take() else { return None };
                if hour == 24 && value > 0 {
                    return None;
                }
                self.time.add(milliseconds(value, length));
            }
        }
        if self.scan.next == Token::Word(Word::Zone(0)) && self.is_z() {
            self.scan.take();
            self.zone.set_hours(0);
        } else if let Token::Symbol(sign @ ('+' | '-')) = self.scan.next {
            self.scan.take();
            self.zone.sign = Some(if sign == '+' { 1 } else { -1 });
            if let Some(both) = self.scan.fixed(4) {
                if both / 100 > 23 || both % 100 > 59 {
                    return None;
                }
                self.scan.take();
                (self.zone.hour, self.zone.minute) = (Some(both / 100), Some(both % 100));
            } else {
                self.zone.hour = Some(self.two_digits(24)?);
                if !self.scan.skip(':') {
                    return None;
                }
                self.zone.minute = Some(self.two_digits(60)?);
            }
        }
        (self.scan.next == Token::End).then_some(())
    }

    /// V8 asks only whether the zone word is one letter long, so "Z" and not "UTC".
    fn is_z(&self) -> bool {
        self.scan.word_length == 1
    }

    fn loose(&mut self, token: Token, seen_number: &mut bool) -> Option<()> {
        match token {
            Token::Number { value, .. } => {
                *seen_number = true;
                self.loose_number(value)
            }
            Token::Word(Word::Half(hours)) if !self.time.parts.is_empty() => {
                self.time.half = Some(hours);
                Some(())
            }
            Token::Word(Word::Month(month)) => {
                self.day.month = Some(month);
                self.scan.skip('-');
                Some(())
            }
            Token::Word(Word::Zone(hours)) if *seen_number => {
                self.zone.set_hours(hours);
                Some(())
            }
            // Other words may only come before the first number, and not right against it.
            Token::Word(_) => (!*seen_number && !matches!(self.scan.next, Token::Number { .. })).then_some(()),
            Token::Symbol(sign @ ('+' | '-')) if self.zone.is_utc() || !self.time.parts.is_empty() => {
                *seen_number = true;
                self.loose_offset(if sign == '+' { 1 } else { -1 })
            }
            Token::Symbol('+' | '-' | ')') if *seen_number => None,
            _ => Some(()),
        }
    }

    fn loose_number(&mut self, n: i64) -> Option<()> {
        if self.scan.skip(':') {
            if self.scan.skip(':') {
                if !self.time.parts.is_empty() {
                    return None;
                }
                self.time.add(n);
                return self.time.add(0);
            }
            self.time.add(n)?;
            self.scan.skip('.');
        } else if self.scan.next == Token::Symbol('.') && self.time.expects(n) {
            self.scan.take();
            self.time.add(n);
            let Token::Number { value, length } = self.scan.take() else { return None };
            self.time.add_final(milliseconds(value, length));
        } else {
            // A point is passed over even when no time goes before it.
            self.scan.skip('.');
            if self.zone.expects(n) {
                self.zone.minute = Some(n);
            } else if self.time.expects(n) {
                self.time.add_final(n);
                let next = self.scan.next;
                let ends = matches!(next, Token::End | Token::Space | Token::Symbol('+' | '-'));
                return (ends || (next == Token::Word(Word::Zone(0)) && self.is_z())).then_some(());
            } else {
                self.day.add(n)?;
                self.scan.skip('-');
            }
        }
        Some(())
    }

    fn loose_offset(&mut self, sign: i64) -> Option<()> {
        self.zone.sign = Some(sign);
        let (mut n, mut digits) = (0, 0);
        if let Token::Number { value, length } = self.scan.next {
            self.scan.take();
            (n, digits) = (value, length);
        }
        (self.zone.hour, self.zone.minute) = if self.scan.next == Token::Symbol(':') {
            (Some(n), None)
        } else {
            match digits {
                1 | 2 => (Some(n), Some(0)),
                3 | 4 => (Some(n / 100), Some(n % 100)),
                _ => return None,
            }
        };
        Some(())
    }
}
