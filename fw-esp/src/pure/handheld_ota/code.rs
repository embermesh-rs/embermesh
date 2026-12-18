//! The web upload window's code: eight characters of Crockford base32 (40 bits from the
//! hardware random generator), short enough to type from the screen.
//!
//! The device shows it as two groups of four joined by a hyphen (`K7QM-2XPA`) and keeps it in
//! [`Code`] form: the eight upper-case symbols, no hyphen. A code the browser sends is read the
//! way Crockford base32 reads it ([`parse`]): any case, hyphens ignored, `O` read as `0` and `I`
//! and `L` as `1`. `U` is not a symbol, so it is refused.
//!
//! Forty bits are guessable given enough tries, so an address is refused after
//! [`super::web::MAX_WRONG_CODES`] wrong ones, and the window closes after
//! [`super::web::MAX_TOTAL_WRONG_CODES`] from all addresses (see [`super::web::Lockout`]).

use heapless::String;

/// Symbols of a code.
pub const CODE_LEN: usize = 8;
/// Random bytes behind a code (`CODE_LEN` symbols of 5 bits).
pub const CODE_BYTES: usize = 5;
/// The code as shown: two groups of four and a hyphen.
pub const SHOWN_LEN: usize = CODE_LEN + 1;
/// Longest text [`parse`] looks at: a code with a hyphen between every symbol. Anything longer
/// is refused before it is read.
pub const SENT_MAX: usize = 2 * CODE_LEN;

/// Crockford's base32 alphabet: the digits and the letters but `I`, `L`, `O` and `U`.
pub const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A code in its canonical form: eight symbols of [`ALPHABET`].
pub type Code = [u8; CODE_LEN];

/// The code of `raw`, 40 random bits, high bits first.
pub fn from_bytes(raw: &[u8; CODE_BYTES]) -> Code {
    let n = raw.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
    let mut out = [0u8; CODE_LEN];
    for (i, c) in out.iter_mut().enumerate() {
        let shift = 5 * (CODE_LEN - 1 - i);
        // A 5-bit index always lands in the 32-symbol alphabet.
        *c = ALPHABET[((n >> shift) & 31) as usize];
    }
    out
}

/// `code` as shown on the device and in the page's address: `K7QM-2XPA`.
pub fn shown(code: &Code) -> String<SHOWN_LEN> {
    let mut s = String::new();
    for (i, &c) in code.iter().enumerate() {
        if i == CODE_LEN / 2 {
            // Nine characters fit the capacity exactly.
            let _ = s.push('-');
        }
        let _ = s.push(char::from(c));
    }
    s
}

/// The canonical symbol for the typed character `b`, or `None` when it is not one.
const fn symbol(b: u8) -> Option<u8> {
    let up = b.to_ascii_uppercase();
    match up {
        b'O' => Some(b'0'),
        b'I' | b'L' => Some(b'1'),
        b'U' => None,
        b'0'..=b'9' | b'A'..=b'Z' => Some(up),
        _ => None,
    }
}

/// Reads a code as a browser sent it: any case, hyphens anywhere ignored, Crockford's aliases.
/// `None` when it is not eight symbols (or longer than [`SENT_MAX`]).
pub fn parse(sent: &[u8]) -> Option<Code> {
    if sent.len() > SENT_MAX {
        return None;
    }
    let mut out = [0u8; CODE_LEN];
    let mut n = 0;
    for &b in sent {
        if b == b'-' {
            continue;
        }
        let slot = out.get_mut(n)?;
        *slot = symbol(b)?;
        n += 1;
    }
    (n == CODE_LEN).then_some(out)
}

/// Whether `sent` reads as `expected` (a canonical code; an empty or malformed one matches
/// nothing). The symbols are compared in constant time.
pub fn matches(sent: &[u8], expected: &[u8]) -> bool {
    let Ok(expected) = <&Code>::try_from(expected) else {
        return false;
    };
    let Some(got) = parse(sent) else {
        return false;
    };
    super::gate::ct_eq(&got, expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alphabet_is_crockfords() {
        assert_eq!(ALPHABET.len(), 32);
        for b in b"ILOU" {
            assert!(!ALPHABET.contains(b), "{}", char::from(*b));
        }
        let mut sorted = *ALPHABET;
        sorted.sort_unstable();
        assert_eq!(&sorted, ALPHABET, "ordered, no repeats");
        assert!(
            ALPHABET
                .iter()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
        );
    }

    #[test]
    fn codes_use_all_forty_bits() {
        assert_eq!(from_bytes(&[0; 5]), *b"00000000");
        assert_eq!(from_bytes(&[0xff; 5]), *b"ZZZZZZZZ");
        // 0x0123456789 in 5-bit groups: 00000 00100 10001 10100 01010 11001 11100 01001.
        assert_eq!(from_bytes(&[0x01, 0x23, 0x45, 0x67, 0x89]), *b"04HMASW9");
        // Each bit moves exactly one symbol.
        let base = from_bytes(&[0; 5]);
        for bit in 0..40 {
            let mut raw = [0u8; 5];
            raw[bit / 8] = 0x80 >> (bit % 8);
            let c = from_bytes(&raw);
            let moved = c.iter().zip(&base).filter(|(a, b)| a != b).count();
            assert_eq!(moved, 1, "bit {bit}");
            assert!(c.iter().all(|b| ALPHABET.contains(b)));
        }
    }

    #[test]
    fn a_code_is_shown_in_two_groups() {
        assert_eq!(shown(b"K7QM2XPA").as_str(), "K7QM-2XPA");
        assert_eq!(shown(&from_bytes(&[0; 5])).as_str(), "0000-0000");
    }

    #[test]
    fn parsing_takes_case_hyphens_and_aliases() {
        let want = Some(*b"K7QM2XPA");
        for s in [
            "K7QM-2XPA",
            "K7QM2XPA",
            "k7qm-2xpa",
            "k7Qm2xPa",
            "-K7QM-2XPA-",
            "K-7-Q-M-2-X-P-A",
        ] {
            assert_eq!(parse(s.as_bytes()), want, "{s}");
        }
        assert_eq!(parse(b"oOiIlL01"), Some(*b"00111101"));
        assert_eq!(parse(b"o0O0-iIlL"), Some(*b"00001111"));
    }

    #[test]
    fn parsing_refuses_anything_else() {
        for s in [
            &b""[..],
            b"-",
            b"K7QM-2XP",
            b"K7QM2XP",
            b"K7QM-2XPAA",
            b"K7QM 2XPA",
            b"K7QM_2XPA",
            b"K7QM-2XPU",
            b"u7QM2XPA",
            b"K7QM-2XP\xc3\xa4",
            b"K7QM-2XP\0",
            b"K7QM+2XPA",
            // Longer than any code with hyphens between its symbols.
            b"K-7-Q-M-2-X-P-A--",
            b"00112233445566778899aabbccddeeff",
        ] {
            assert_eq!(parse(s), None, "{s:?}");
        }
    }

    #[test]
    fn matching_needs_the_same_symbols() {
        let code = *b"K7QM2XPA";
        assert!(matches(b"k7qm-2xpa", &code));
        assert!(matches(b"K7QM2XPA", &code));
        assert!(!matches(b"K7QM-2XPB", &code));
        assert!(!matches(b"", &code));
        assert!(!matches(b"K7QM-2XP", &code));
        // An alias reads as its symbol, on either side of the comparison.
        assert!(matches(b"0000-1111", b"00001111"));
        assert!(matches(b"oooo-ilIL", b"00001111"));
        // No window (an empty code) or a malformed one matches nothing.
        assert!(!matches(b"K7QM2XPA", b""));
        assert!(!matches(b"", b""));
        assert!(!matches(b"K7QM2XPA", b"K7QM2XP"));
    }
}
