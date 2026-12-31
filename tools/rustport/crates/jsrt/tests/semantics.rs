use jsrt::{date, json, number, regex, string};

#[test]
fn strings_count_utf16_units() {
    assert_eq!(string::len("a😀é"), 4);
    assert_eq!(string::slice("a😀b", 0, Some(3)), "a😀");
    assert_eq!(string::slice("a😀b", 0, Some(2)), "a\u{fffd}");
    assert_eq!(string::slice("hello", -3, None), "llo");
    assert_eq!(string::slice("hello", 3, Some(1)), "");
    assert_eq!(string::trim("\u{feff} x\u{a0}"), "x");
    assert_eq!(string::split_space(" a  b "), ["", "a", "b", ""]);
    assert_eq!(string::split_space(""), [""]);
    assert_eq!(string::compare("\u{ff5e}", "😀"), std::cmp::Ordering::Greater);
}

#[test]
fn numbers_follow_javascript() {
    assert_eq!(number::to_string(1e21), "1e+21");
    assert_eq!(number::to_string(5.0), "5");
    assert_eq!(number::parse("  "), 0.0);
    assert_eq!(number::parse("0x1F"), 31.0);
    assert!(number::parse("12px").is_nan());
    assert!(number::parse("inf").is_nan());
    assert_eq!(number::parse_int("12px"), 12.0);
    assert_eq!(number::parse_float("1.5e3x"), 1500.0);
    assert_eq!(number::parse(".5"), 0.5);
}

#[test]
fn json_follows_javascript() {
    let value = json::parse(r#"{"b":1.0,"2":"x","1":1e21,"a":"\u2028\u0001\ud83d"}"#).unwrap();
    assert_eq!(json::stringify(&value), "{\"1\":1e+21,\"2\":\"x\",\"b\":1,\"a\":\"\u{2028}\\u0001\u{fffd}\"}");
    assert_eq!(
        json::stringify_pretty(&jsrt::json!({"a": [1], "b": {}, "c": []}), 2),
        "{\n  \"a\": [\n    1\n  ],\n  \"b\": {},\n  \"c\": []\n}"
    );
    assert_eq!(json::parse("\"\\ud83d\\ude00\"").unwrap(), "😀");
    assert_eq!(json::parse("\"\\\\ud83d\"").unwrap(), "\\ud83d");
}

#[test]
fn dates_follow_v8() {
    let iso = |text: &str| date::parse(text).and_then(date::to_iso);
    // SAFETY: no other test in this file reads the environment.
    unsafe { std::env::set_var("TZ", "America/New_York") };
    assert_eq!(iso("2026-01-05").unwrap(), "2026-01-05T00:00:00.000Z");
    assert_eq!(iso("2026-01-05T10:00").unwrap(), "2026-01-05T15:00:00.000Z");
    assert_eq!(iso("2026-01-05 10:00").unwrap(), "2026-01-05T15:00:00.000Z");
    assert_eq!(iso("2026-02-30T00:00:00Z").unwrap(), "2026-03-02T00:00:00.000Z");
    assert_eq!(iso("Mon, 05 Jan 2026 10:00:00 +0200").unwrap(), "2026-01-05T08:00:00.000Z");
    assert_eq!(iso("Jan 5, 2026 3:30 PM").unwrap(), "2026-01-05T20:30:00.000Z");
    assert_eq!(iso("2026-01-05T10:00:00.1239Z").unwrap(), "2026-01-05T10:00:00.123Z");
    assert_eq!(iso("2026-13-01"), None);
    assert_eq!(iso("tomorrow"), None);
    assert_eq!(date::to_iso(-62_198_755_200_000).unwrap(), "-000001-01-01T00:00:00.000Z");
}

#[test]
fn regexes_follow_javascript() {
    let hit = |p: &str, f: &str, s: &str| regex::test(&regex::literal(p, f), s);
    assert!(hit(r"^\s$", "", "\u{feff}"));
    assert!(!hit(r"^\w$", "", "é"));
    assert!(!hit(r"^\d$", "", "٣"));
    assert!(!hit("a$", "", "a\n"));
    assert!(hit("^b$", "m", "a\r\nb"));
    assert!(!hit("^.$", "", "\u{2028}"));
    assert!(hit("^[^]$", "", "\n"));
    assert!(hit(r"^\{x}$", "", "{x}"));
    assert!(hit("^a{x}$", "", "a{x}"));
    assert!(hit("^a{2}$", "", "aa"));
    assert!(hit(r"[\w-]+\/[&&]", "", "a-b/&"));
    assert!(hit(r"^\u00e9\x41$", "", "éA"));
    assert!(hit(r"(a)\1(?!b)", "i", "aAc"));
    assert!(hit(r"^\p{Lu}[\p{Emoji}]\p{Emoji_Modifier}?$", "u", "É😀"));
    assert!(regex::compile("(", "").is_err());
}
