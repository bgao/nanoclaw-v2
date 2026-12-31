//! Time zones by name, and local times as `Intl` writes them.
use chrono::{FixedOffset, NaiveDateTime, Offset, TimeZone};
use chrono_tz::Tz;
use jsrt::{date, string};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Every zone name ICU knows as `name [canonical]`. A leading `+` marks the ones `Intl.supportedValuesOf` lists.
static ZONES: LazyLock<Zones> = LazyLock::new(|| {
    let mut zones = Zones { named: HashMap::new(), canonical: HashMap::new(), folded: HashMap::new() };
    for line in include_str!("zones.txt").lines() {
        let (listed, rest) = line.split_at(1);
        let (name, canonical) = rest.split_once(' ').unwrap_or((rest, rest));
        zones.canonical.insert(name, canonical);
        zones.folded.insert(name.to_ascii_lowercase(), canonical);
        if listed == "+" || ALIASES.split_whitespace().any(|alias| alias == name) || is_etc_offset(name) {
            zones.named.insert(name, ());
        }
    }
    zones
});

struct Zones {
    named: HashMap<&'static str, ()>,
    canonical: HashMap<&'static str, &'static str>,
    folded: HashMap<String, &'static str>,
}

// Linux TZ is case-sensitive. Intl accepts wrong-case input and lists only one spelling of some zones.
const ALIASES: &str = "UTC Etc/UTC GMT Etc/GMT
  US/Eastern US/Central US/Mountain US/Pacific US/Alaska US/Hawaii US/Arizona
  Canada/Eastern Canada/Central Canada/Mountain Canada/Pacific
  Europe/Kyiv Europe/Kiev Asia/Kolkata Asia/Calcutta Asia/Ho_Chi_Minh Asia/Saigon
  America/Argentina/Buenos_Aires America/Buenos_Aires America/Argentina/Cordoba America/Argentina/Jujuy
  America/Argentina/Catamarca America/Argentina/Mendoza America/Atikokan America/Nuuk
  America/Kentucky/Louisville America/Indiana/Indianapolis Africa/Asmara Atlantic/Faroe
  Asia/Kathmandu Asia/Yangon Pacific/Chuuk Pacific/Pohnpei Pacific/Kanton
  Africa/Asmera America/Catamarca America/Coral_Harbour America/Cordoba America/Godthab
  America/Indianapolis America/Jujuy America/Louisville America/Mendoza Asia/Katmandu Asia/Rangoon
  Atlantic/Faeroe Pacific/Enderbury Pacific/Ponape Pacific/Truk";

/// `Etc/GMT-14` to `Etc/GMT+12`, without zero.
fn is_etc_offset(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("Etc/GMT") else { return false };
    let hours = rest.get(1..).and_then(|h| h.parse::<u8>().ok()).unwrap_or(0);
    (rest.starts_with('-') && (1..=14).contains(&hours)) || (rest.starts_with('+') && (1..=12).contains(&hours))
}

/// ts: src/timezone.ts#timezoneLinks
/// ts: container/agent-runner/src/timezone.ts#timezoneLinks
///
/// The remaining tzdata links and their current names. Some runtimes cannot use the old spelling as a clock.
pub static TIMEZONE_LINKS: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| LINKS.split_whitespace().filter_map(|pair| pair.split_once('=')).collect());

const LINKS: &str = "Africa/Timbuktu=Africa/Bamako America/Argentina/ComodRivadavia=America/Argentina/Catamarca America/Atka=America/Adak
  America/Ensenada=America/Tijuana America/Fort_Wayne=America/Indiana/Indianapolis
  America/Knox_IN=America/Indiana/Knox America/Montreal=America/Toronto America/Nipigon=America/Toronto
  America/Pangnirtung=America/Iqaluit America/Porto_Acre=America/Rio_Branco America/Rainy_River=America/Winnipeg
  America/Rosario=America/Argentina/Cordoba America/Santa_Isabel=America/Tijuana America/Shiprock=America/Denver
  America/Thunder_Bay=America/Toronto America/Virgin=America/St_Thomas America/Yellowknife=America/Edmonton
  Antarctica/South_Pole=Antarctica/McMurdo Asia/Ashkhabad=Asia/Ashgabat Asia/Choibalsan=Asia/Ulaanbaatar
  Asia/Chongqing=Asia/Shanghai Asia/Chungking=Asia/Shanghai Asia/Dacca=Asia/Dhaka Asia/Harbin=Asia/Shanghai
  Asia/Istanbul=Europe/Istanbul Asia/Kashgar=Asia/Urumqi Asia/Macao=Asia/Macau Asia/Tel_Aviv=Asia/Jerusalem
  Asia/Thimbu=Asia/Thimphu Asia/Ujung_Pandang=Asia/Makassar Asia/Ulan_Bator=Asia/Ulaanbaatar
  Atlantic/Jan_Mayen=Arctic/Longyearbyen Australia/ACT=Australia/Sydney Australia/Canberra=Australia/Sydney
  Australia/Currie=Australia/Hobart Australia/LHI=Australia/Lord_Howe Australia/NSW=Australia/Sydney
  Australia/North=Australia/Darwin Australia/Queensland=Australia/Brisbane Australia/South=Australia/Adelaide
  Australia/Tasmania=Australia/Hobart Australia/Victoria=Australia/Melbourne Australia/West=Australia/Perth
  Australia/Yancowinna=Australia/Broken_Hill Brazil/Acre=America/Rio_Branco Brazil/DeNoronha=America/Noronha
  Brazil/East=America/Sao_Paulo Brazil/West=America/Manaus CET=Europe/Brussels CST6CDT=America/Chicago
  Canada/Atlantic=America/Halifax Canada/Newfoundland=America/St_Johns Canada/Saskatchewan=America/Regina
  Canada/Yukon=America/Whitehorse Chile/Continental=America/Santiago Chile/EasterIsland=Pacific/Easter
  Cuba=America/Havana EET=Europe/Athens EST=America/Panama EST5EDT=America/New_York Egypt=Africa/Cairo
  Eire=Europe/Dublin Etc/GMT+0=UTC Etc/GMT-0=UTC Etc/GMT0=UTC Etc/Greenwich=UTC Etc/UCT=UTC Etc/Universal=UTC
  Etc/Zulu=UTC Europe/Belfast=Europe/London Europe/Nicosia=Asia/Nicosia Europe/Tiraspol=Europe/Chisinau
  Europe/Uzhgorod=Europe/Kyiv Europe/Zaporozhye=Europe/Kyiv GB=Europe/London GB-Eire=Europe/London GMT+0=UTC GMT-0=UTC
  GMT0=UTC Greenwich=UTC HST=Pacific/Honolulu Hongkong=Asia/Hong_Kong Iceland=Atlantic/Reykjavik Iran=Asia/Tehran
  Israel=Asia/Jerusalem Jamaica=America/Jamaica Japan=Asia/Tokyo Kwajalein=Pacific/Kwajalein Libya=Africa/Tripoli
  MET=Europe/Brussels MST=America/Phoenix MST7MDT=America/Denver Mexico/BajaNorte=America/Tijuana
  Mexico/BajaSur=America/Mazatlan Mexico/General=America/Mexico_City NZ=Pacific/Auckland NZ-CHAT=Pacific/Chatham
  Navajo=America/Denver PRC=Asia/Shanghai PST8PDT=America/Los_Angeles Pacific/Johnston=Pacific/Honolulu
  Pacific/Samoa=Pacific/Pago_Pago Pacific/Yap=Pacific/Chuuk Poland=Europe/Warsaw Portugal=Europe/Lisbon
  ROC=Asia/Taipei ROK=Asia/Seoul Singapore=Asia/Singapore Turkey=Europe/Istanbul UCT=UTC US/Aleutian=America/Adak
  US/East-Indiana=America/Indiana/Indianapolis US/Indiana-Starke=America/Indiana/Knox US/Michigan=America/Detroit
  US/Samoa=Pacific/Pago_Pago Universal=UTC W-SU=Europe/Moscow WET=Europe/Lisbon Zulu=UTC";

/// ts: src/timezone.ts#isIanaTimezone
/// ts: container/agent-runner/src/timezone.ts#isIanaTimezone
pub fn is_iana_timezone(name: &str) -> bool {
    ZONES.named.contains_key(name) || TIMEZONE_LINKS.contains_key(name)
}

/// What ICU calls the zone, for any spelling it accepts, including an offset such as `+0530`.
fn icu_name(name: &str) -> Option<String> {
    if let Some(offset) = parse_offset(name) {
        let minutes = offset.abs();
        let sign = if offset < 0 { '-' } else { '+' };
        return Some(format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
    }
    ZONES.folded.get(&name.to_ascii_lowercase()).map(|name| name.to_string())
}

/// `+05`, `+0530` or `+05:30` in minutes.
fn parse_offset(name: &str) -> Option<i32> {
    let sign = match name.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &name[1..];
    let digits = match rest.len() {
        5 if rest.as_bytes()[2] == b':' => format!("{}{}", rest.get(..2)?, rest.get(3..)?),
        2 | 4 => rest.to_string(),
        _ => return None,
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok()?;
    let minutes: i32 = digits.get(2..).filter(|m| !m.is_empty()).map_or(Ok(0), str::parse).ok()?;
    (hours <= 23 && minutes <= 59).then_some(sign * (hours * 60 + minutes))
}

/// ts: src/timezone.ts#normalizeStoredTimezone
/// ts: container/agent-runner/src/timezone.ts#normalizeStoredTimezone
///
/// Replace tzdata links and keep other exact aliases. Older settings and tasks may have different casing or an offset.
pub fn normalize_stored_timezone(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    if let Some(current) = TIMEZONE_LINKS.get(name) {
        return Some(current.to_string());
    }
    if ZONES.named.contains_key(name) {
        return Some(name.to_string());
    }
    let known = icu_name(name)?;
    Some(TIMEZONE_LINKS.get(known.as_str()).map_or(known, |current| current.to_string()))
}

/// ts: src/timezone.ts#isValidTimezone
/// ts: container/agent-runner/src/timezone.ts#isValidTimezone
pub fn is_valid_timezone(name: &str) -> bool {
    is_iana_timezone(name) || normalize_stored_timezone(name).as_deref() == Some(name)
}

/// ts: src/timezone.ts#resolveTimezone
/// ts: container/agent-runner/src/timezone.ts#resolveTimezone
///
/// Return the given timezone if valid IANA, otherwise fall back to UTC.
pub fn resolve_timezone(name: &str) -> String {
    normalize_stored_timezone(name).unwrap_or_else(|| "UTC".into())
}

/// ts: src/timezone.ts#isSameTimezone
///
/// Whether two names are the same zone, e.g. US/Eastern and America/New_York.
pub fn is_same_timezone(a: &str, b: &str) -> bool {
    icu_name(&resolve_timezone(a)) == icu_name(&resolve_timezone(b))
}

enum Zone {
    Named(Tz),
    Fixed(FixedOffset),
}

fn zone(name: &str) -> Zone {
    let name = resolve_timezone(name);
    if let Some(offset) = parse_offset(&name).and_then(|minutes| FixedOffset::east_opt(minutes * 60)) {
        return Zone::Fixed(offset);
    }
    Zone::Named(name.parse().unwrap_or(Tz::UTC))
}

/// The wall clock in a zone at an instant.
pub fn local(ms: i64, timezone: &str) -> Option<NaiveDateTime> {
    let at = date::utc(ms)?.naive_utc();
    let offset = match zone(timezone) {
        Zone::Named(tz) => tz.offset_from_utc_datetime(&at).fix(),
        Zone::Fixed(offset) => offset,
    };
    at.checked_add_offset(offset)
}

const INVALID: &str = "Invalid Date";

/// ts: src/timezone.ts#formatLocalTime
/// ts: container/agent-runner/src/timezone.ts#formatLocalTime
///
/// Convert a UTC ISO timestamp to a localized display string.
/// Falls back to UTC if the timezone is invalid.
pub fn format_local_time(utc_iso: &str, timezone: &str) -> String {
    let at = date::parse(utc_iso).and_then(|ms| local(ms, timezone));
    at.map_or_else(|| INVALID.into(), |at| at.format("%b %-d, %Y, %-I:%M %p").to_string())
}

/// ts: src/timezone.ts#formatLocalStamp
/// ts: container/agent-runner/src/timezone.ts#formatLocalStamp
///
/// Compact sortable local stamp for log lines: "YYYY-MM-DD HH:mm" in `timezone`.
pub fn format_local_stamp(ms: Option<i64>, timezone: &str) -> String {
    let at = ms.and_then(|ms| local(ms, timezone));
    at.map_or_else(|| INVALID.into(), |at| at.format("%Y-%m-%d %H:%M").to_string())
}

/// ts: src/timezone.ts#hasExplicitOffset
pub fn has_explicit_offset(input: &str) -> bool {
    let input = string::trim(input);
    if input.ends_with('Z') {
        return true;
    }
    let tail = |n: usize| input.len().checked_sub(n).and_then(|at| input.get(at..)).unwrap_or("");
    let is_offset = |text: &str| text.starts_with(['+', '-']) && text.len() >= 5 && parse_shape(&text[1..]);
    is_offset(tail(6)) || is_offset(tail(5))
}

fn parse_shape(digits: &str) -> bool {
    let bytes = digits.as_bytes();
    match bytes.len() {
        4 => bytes.iter().all(u8::is_ascii_digit),
        5 => bytes[2] == b':' && [0, 1, 3, 4].iter().all(|i| bytes[*i].is_ascii_digit()),
        _ => false,
    }
}

/// ts: src/timezone.ts#parseZonedToUtc
/// ts: container/agent-runner/src/timezone.ts#parseZonedToUtc
///
/// Interpret a naive ISO-like timestamp (no trailing `Z`, no offset) as wall-clock
/// time in `tz` and return the corresponding UTC instant. Strings that already carry
/// offset info (`Z` or `+-HH:MM`) are parsed as they are. `None` is an invalid date.
///
/// Near DST boundaries this can be off by an hour for ~1h of wall-clock time per year;
/// acceptable for scheduling where the agent normally picks round-hour targets.
pub fn parse_zoned_to_utc(input: &str, timezone: &str) -> Option<i64> {
    if has_explicit_offset(input) {
        return date::parse(input);
    }
    let as_if_utc = date::parse(&format!("{input}Z"))?;
    // The formatted parts it was derived from had no milliseconds.
    let zoned = local(as_if_utc, timezone)?.and_utc().timestamp() * 1000;
    let offset = zoned - as_if_utc;
    Some(as_if_utc - offset)
}
