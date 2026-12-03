//! Bench builds only: numbers given at build time through environment variables (read with
//! `option_env!`, which cargo tracks, so a change rebuilds). Pure.
//!
//! [`env_num`] runs in a `const`, so a value that is not a number, or is out of range, stops
//! the build instead of falling back silently.

/// The decimal number in `v`, or `default` when `v` is `None` or empty. Panics (a compile error
/// in a `const`) on anything but ASCII digits, on overflow, and on a value outside
/// `min..=max`.
pub const fn env_num(v: Option<&str>, default: u32, min: u32, max: u32) -> u32 {
    let n = match v {
        None => default,
        Some(s) if s.is_empty() => default,
        Some(s) => {
            let b = s.as_bytes();
            let mut n: u32 = 0;
            let mut i = 0;
            while i < b.len() {
                let d = b[i];
                assert!(d.is_ascii_digit(), "build number: not a decimal number");
                n = match n.checked_mul(10) {
                    Some(m) => match m.checked_add((d - b'0') as u32) {
                        Some(m) => m,
                        None => panic!("build number: too large"),
                    },
                    None => panic!("build number: too large"),
                };
                i += 1;
            }
            n
        }
    };
    assert!(n >= min && n <= max, "build number: out of range");
    n
}

#[cfg(test)]
mod tests {
    use super::env_num;

    #[test]
    fn defaults_and_values() {
        assert_eq!(env_num(None, 16, 4, 64), 16);
        assert_eq!(env_num(Some(""), 16, 4, 64), 16);
        assert_eq!(env_num(Some("4"), 16, 4, 64), 4);
        assert_eq!(env_num(Some("64"), 16, 4, 64), 64);
        assert_eq!(env_num(Some("032"), 16, 4, 64), 32);
        assert_eq!(env_num(Some("0"), 0, 0, 1), 0);
        assert_eq!(env_num(Some("4294967295"), 0, 0, u32::MAX), 4_294_967_295);
    }

    #[test]
    #[should_panic(expected = "out of range")]
    fn below_the_range() {
        env_num(Some("3"), 16, 4, 64);
    }

    #[test]
    #[should_panic(expected = "out of range")]
    fn above_the_range() {
        env_num(Some("65"), 16, 4, 64);
    }

    #[test]
    #[should_panic(expected = "out of range")]
    fn a_default_outside_the_range() {
        env_num(None, 2, 4, 64);
    }

    #[test]
    #[should_panic(expected = "not a decimal number")]
    fn not_a_number() {
        env_num(Some("16k"), 16, 4, 64);
    }

    #[test]
    #[should_panic(expected = "not a decimal number")]
    fn a_sign() {
        env_num(Some("-1"), 16, 0, 64);
    }

    #[test]
    #[should_panic(expected = "too large")]
    fn overflow() {
        env_num(Some("4294967296"), 0, 0, u32::MAX);
    }
}
