//! `Number` parsing and formatting.
use crate::string::trim;

/// `String(n)`
pub fn to_string(n: f64) -> String {
    ryu_js::Buffer::new().format(n).to_string()
}

/// `Number(s)`. NaN when the whole text is not a number; blank text is 0.
pub fn parse(s: &str) -> f64 {
    let s = trim(s);
    if s.is_empty() {
        return 0.0;
    }
    let radix = match s.get(..2) {
        Some("0x" | "0X") => 16,
        Some("0o" | "0O") => 8,
        Some("0b" | "0B") => 2,
        _ => 10,
    };
    if radix != 10 {
        let digits = &s[2..];
        if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
            return f64::NAN;
        }
        return whole(digits, radix);
    }
    if decimal_prefix(s) == s.len() { decimal(s) } else { f64::NAN }
}

/// Digits of a radix that is a power of two, rounded once, at the end.
fn whole(digits: &str, radix: u32) -> f64 {
    let bits = radix.trailing_zeros();
    let (mut n, mut left_out) = (0u128, 0u32);
    for digit in digits.chars().filter_map(|c| c.to_digit(radix)) {
        if n >> 120 == 0 {
            n = n << bits | u128::from(digit);
        } else {
            // Too far down to count, but for whether it is exactly half way.
            left_out += bits;
            n |= u128::from(digit != 0);
        }
    }
    n as f64 * 2f64.powi(left_out.min(2000) as i32)
}

/// `parseFloat(s)`: the longest leading number.
pub fn parse_float(s: &str) -> f64 {
    let s = trim(s);
    match decimal_prefix(s) {
        0 => f64::NAN,
        end => decimal(&s[..end]),
    }
}

/// `parseInt(s, 10)`
pub fn parse_int(s: &str) -> f64 {
    let s = trim(s);
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    if end == 0 {
        return f64::NAN;
    }
    let n: f64 = digits[..end].parse().unwrap_or(f64::NAN);
    if s.starts_with('-') { -n } else { n }
}

fn decimal(s: &str) -> f64 {
    let bare = s.strip_prefix(['+', '-']).unwrap_or(s);
    let n = if bare == "Infinity" { f64::INFINITY } else { bare.parse().unwrap_or(f64::NAN) };
    if s.starts_with('-') { -n } else { n }
}

/// Bytes at the start of `s` that form a decimal literal.
fn decimal_prefix(s: &str) -> usize {
    let b = s.as_bytes();
    let digits = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let start = usize::from(matches!(b.first(), Some(b'+' | b'-')));
    if s[start..].starts_with("Infinity") {
        return start + 8;
    }
    let whole = digits(start);
    let mut end = whole;
    let mut any = whole > start;
    if b.get(whole) == Some(&b'.') {
        let fraction = digits(whole + 1);
        if any || fraction > whole + 1 {
            any = true;
            end = fraction;
        }
    }
    if !any {
        return 0;
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let sign = end + 1 + usize::from(matches!(b.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(sign);
        if exponent > sign {
            end = exponent;
        }
    }
    end
}
