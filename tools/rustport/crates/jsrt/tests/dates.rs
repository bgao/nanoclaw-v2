//! In a file of its own, because it sets `TZ` for the whole process.
use jsrt::date;

/// Answers from Node 22 with `TZ=UTC`.
#[test]
fn dates_parse_as_in_v8() {
    let cases: &[(&str, Option<i64>)] = &[
        ("2026-01-05T14:30:00.123Z", Some(1767623400123)),
        ("2026-01-05", Some(1767571200000)),
        ("2026-01-05 14:30", Some(1767623400000)),
        ("Jan 5, 2026 2:30 pm", Some(1767623400000)),
        ("5 January 2026 14:30:05 +0200", Some(1767616205000)),
        ("Mon, 05 Jan 2026 09:00:00 GMT", Some(1767603600000)),
        ("1/5/26", Some(1767571200000)),
        ("2026-1-5 9:00Z", Some(1767603600000)),
        ("Jan 2026", Some(1767225600000)),
        ("2026-02-30", Some(1772409600000)),
        ("2026-06-01T24:00:00Z", Some(1780358400000)),
        ("00Z", Some(946684800000)),
        ("noon 5 jan 2026", Some(1767571200000)),
        ("2026-01-05T9:00", None),
        ("5 jan foo", None),
        ("tomorrow", None),
        ("2026-13-01", None),
        ("(note) 10:00:00.5 5 mar 2020 PST", Some(1583431200500)),
        ("2026-01-05T00:00:00Z\0garbage", Some(1767571200000)),
        ("", None),
    ];
    // SAFETY: this is the only test in the process.
    unsafe { std::env::set_var("TZ", "UTC") };
    for (text, expected) in cases {
        assert_eq!(date::parse(text), *expected, "{text}");
    }
}
