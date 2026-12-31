//! Random identifiers.

/// `<prefix>-<ms>-<6 random letters and digits>`
pub fn stamped(prefix: &str) -> String {
    let digit = |byte: &u8| char::from_digit(u32::from(*byte) % 36, 36).unwrap_or('0');
    let random: String = random_bytes::<6>().iter().map(digit).collect();
    format!("{prefix}-{}-{random}", jsrt::date::now())
}

/// `N` random bytes from the operating system.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system has no random source");
    bytes
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A version 4 UUID, as `crypto.randomUUID()`.
pub fn random_uuid() -> String {
    let mut bytes = random_bytes::<16>();
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex = hex(&bytes);
    [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-")
}

#[cfg(test)]
mod tests {
    #[test]
    fn uuids_have_the_version_4_shape() {
        let shape = regex_shape(&super::random_uuid());
        assert_eq!(shape, "xxxxxxxx-xxxx-4xxx-vxxx-xxxxxxxxxxxx");
        assert_ne!(super::random_uuid(), super::random_uuid());
    }

    fn regex_shape(uuid: &str) -> String {
        let keep = |(at, c): (usize, char)| match (at, c) {
            (_, '-') => '-',
            (14, c) => c,
            (19, '8' | '9' | 'a' | 'b') => 'v',
            (_, '0'..='9' | 'a'..='f') => 'x',
            _ => '?',
        };
        uuid.chars().enumerate().map(keep).collect()
    }
}
