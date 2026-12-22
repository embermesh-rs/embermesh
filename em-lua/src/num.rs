//! Lua's numbers to text and back: the `printf` conversions and the `strtod` the Lua core uses,
//! over `core` only. The C library's own allocate and keep per-thread state, which an app's thread
//! that can be deleted at any instruction must not have.

use core::fmt::Write;

/// One conversion: `%` left out, length modifiers taken out, the conversion letter last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Spec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: usize,
    precision: Option<usize>,
    letter: u8,
}

impl Spec {
    fn parse(s: &[u8]) -> Self {
        let mut o = Spec::default();
        let mut in_precision = false;
        for &b in s {
            match b {
                b'0'..=b'9' if in_precision => {
                    let p = o.precision.unwrap_or(0);
                    o.precision = Some((p * 10 + usize::from(b - b'0')).min(99));
                }
                b'0' if o.width == 0 => o.zero = true,
                b'0'..=b'9' => o.width = (o.width * 10 + usize::from(b - b'0')).min(99),
                b'.' => {
                    in_precision = true;
                    o.precision = Some(0);
                }
                b'-' => o.left = true,
                b'+' => o.plus = true,
                b' ' => o.space = true,
                b'#' => o.alt = true,
                _ => o.letter = b,
            }
        }
        o
    }

    fn sign(&self, negative: bool) -> &'static str {
        match (negative, self.plus, self.space) {
            (true, ..) => "-",
            (_, true, _) => "+",
            (_, _, true) => " ",
            _ => "",
        }
    }
}

/// Text into a buffer; what does not fit is dropped.
struct Out<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl<'a> Out<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, len: 0 }
    }

    fn put(&mut self, bytes: &[u8]) {
        let room = &mut self.buf[self.len..];
        let n = bytes.len().min(room.len());
        room[..n].copy_from_slice(&bytes[..n]);
        self.len += n;
    }

    /// Puts `n` copies of `fill` in at `at`. Nothing past the end, where text was cut off.
    fn insert(&mut self, at: usize, n: usize, fill: u8) {
        if at > self.len {
            return;
        }
        let n = n.min(self.buf.len() - self.len);
        self.buf.copy_within(at..self.len, at + n);
        self.buf[at..at + n].fill(fill);
        self.len += n;
    }

    /// Pads to the width; `head` is what stays in front of padding zeros (sign and `0x`).
    fn pad(&mut self, spec: &Spec, head: usize, zeros: bool) {
        let missing = spec.width.saturating_sub(self.len);
        if spec.left {
            self.insert(self.len, missing, b' ');
        } else if zeros {
            self.insert(head, missing, b'0');
        } else {
            self.insert(0, missing, b' ');
        }
    }

    fn drop_trailing_zeros(&mut self, from: usize) {
        if self.buf[from..self.len].contains(&b'.') {
            while self.len > from && self.buf[self.len - 1] == b'0' {
                self.len -= 1;
            }
            if self.len > from && self.buf[self.len - 1] == b'.' {
                self.len -= 1;
            }
        }
    }
}

impl Write for Out<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.put(s.as_bytes());
        Ok(())
    }
}

/// Formats `v` by the conversions `d i u o x X c` into `buf`; the number of bytes written.
pub fn int(buf: &mut [u8], spec: &[u8], v: i64) -> usize {
    let spec = Spec::parse(spec);
    let mut out = Out::new(buf);
    if spec.letter == b'c' {
        out.put(&[v as u8]);
        out.pad(&spec, 0, false);
        return out.len;
    }
    let signed = matches!(spec.letter, b'd' | b'i');
    if signed {
        out.put(spec.sign(v < 0).as_bytes());
    }
    let hex = matches!(spec.letter, b'x' | b'X');
    if spec.alt && hex && v != 0 {
        out.put(&[b'0', spec.letter]);
    }
    let head = out.len;
    // Writing into `Out` cannot fail.
    let _ = match spec.letter {
        _ if v == 0 && spec.precision == Some(0) => Ok(()),
        b'x' => write!(out, "{v:x}"),
        b'X' => write!(out, "{v:X}"),
        b'o' => write!(out, "{v:o}"),
        b'u' => write!(out, "{}", v as u64),
        _ => write!(out, "{}", v.unsigned_abs()),
    };
    let digits = out.len - head;
    out.insert(
        head,
        spec.precision.unwrap_or(0).saturating_sub(digits),
        b'0',
    );
    if spec.alt && spec.letter == b'o' && out.buf.get(head) != Some(&b'0') {
        out.insert(head, 1, b'0');
    }
    out.pad(&spec, head, spec.zero && spec.precision.is_none());
    out.len
}

/// Writes `v` (finite, not negative) as `d.ddde+XX` with `precision` decimals.
fn exponent(out: &mut Out<'_>, v: f64, precision: usize) {
    let from = out.len;
    let _ = write!(out, "{v:.precision$e}");
    // `1.5e-7` to `1.5e-07`.
    if let Some(e) = out.buf[from..out.len].iter().position(|&b| b == b'e') {
        let at = from + e + 1;
        if out.buf.get(at) != Some(&b'-') {
            out.insert(at, 1, b'+');
        }
        let digits = out.len.saturating_sub(at + 1);
        out.insert(at + 1, 2usize.saturating_sub(digits), b'0');
    }
}

/// The decimal exponent of `v` rounded to `precision` decimals in the exponent form.
fn rounded_exponent(v: f64, precision: usize) -> i32 {
    // One digit, a point, 98 decimals, `e-324`.
    let mut buf = [0u8; 112];
    let mut out = Out::new(&mut buf);
    let _ = write!(out, "{v:.precision$e}");
    let text = &out.buf[..out.len];
    text.iter()
        .position(|&b| b == b'e')
        .and_then(|e| core::str::from_utf8(&text[e + 1..]).ok())
        .and_then(|e| e.parse().ok())
        .unwrap_or(0)
}

/// Formats `v` by the conversions `e E f F g G` into `buf`; the number of bytes written.
pub fn num(buf: &mut [u8], spec: &[u8], v: f64) -> usize {
    let spec = Spec::parse(spec);
    let mut out = Out::new(buf);
    out.put(spec.sign(v.is_sign_negative()).as_bytes());
    let head = out.len;
    let a = v.abs();
    let mut precision = spec.precision.unwrap_or(6);
    if a.is_nan() {
        out.put(b"nan");
    } else if a.is_infinite() {
        out.put(b"inf");
    } else {
        match spec.letter.to_ascii_lowercase() {
            b'e' => exponent(&mut out, a, precision),
            b'f' => {
                let _ = write!(out, "{a:.precision$}");
            }
            _ => {
                precision = precision.max(1);
                let e = rounded_exponent(a, precision - 1);
                if e < -4 || e >= precision as i32 {
                    exponent(&mut out, a, precision - 1);
                    if !spec.alt
                        && let Some(at) = out.buf[head..out.len].iter().position(|&b| b == b'e')
                    {
                        // Drop the zeros between the last digit and the exponent.
                        let (at, end) = (head + at, out.len);
                        out.len = at;
                        out.drop_trailing_zeros(head);
                        let to = out.len;
                        out.buf.copy_within(at..end, to);
                        out.len = to + (end - at);
                    }
                } else {
                    let decimals = (precision as i32 - 1 - e).max(0) as usize;
                    let _ = write!(out, "{a:.decimals$}");
                    if !spec.alt {
                        out.drop_trailing_zeros(head);
                    }
                }
            }
        }
    }
    if spec.letter.is_ascii_uppercase() {
        let len = out.len;
        out.buf[head..len].make_ascii_uppercase();
    }
    out.pad(&spec, head, spec.zero && a.is_finite());
    out.len
}

/// Formats a string by `s` into `buf`; the number of bytes written.
pub fn text(buf: &mut [u8], spec: &[u8], s: &[u8]) -> usize {
    let spec = Spec::parse(spec);
    let mut out = Out::new(buf);
    out.put(&s[..s.len().min(spec.precision.unwrap_or(usize::MAX))]);
    out.pad(&spec, 0, false);
    out.len
}

/// The decimal number `s` starts with, after white space, and how many bytes it takes (0: there
/// is none), as `strtod` reads it. No hexadecimal, `inf` or `nan`: Lua reads the first itself
/// and refuses the others.
pub fn read(s: &[u8]) -> (f64, usize) {
    let digits = |from: usize| s[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let start = s
        .iter()
        .take_while(|b| b.is_ascii_whitespace() || **b == 0x0B)
        .count();
    let mut at = start;
    if matches!(s.get(at), Some(b'+' | b'-')) {
        at += 1;
    }
    let whole = digits(at);
    at += whole;
    if s.get(at) == Some(&b'.') {
        let part = digits(at + 1);
        if whole + part == 0 {
            return (0.0, 0);
        }
        at += 1 + part;
    } else if whole == 0 {
        return (0.0, 0);
    }
    if matches!(s.get(at), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(s.get(at + 1), Some(b'+' | b'-')));
        let exp = digits(at + 1 + sign);
        if exp > 0 {
            at += 1 + sign + exp;
        }
    }
    // Only digits, a sign, a point and an exponent are left, which `parse` takes.
    core::str::from_utf8(&s[start..at])
        .ok()
        .and_then(|t| t.parse().ok())
        .map_or((0.0, 0), |v| (v, at))
}

#[cfg(test)]
mod tests {
    use std::format;
    use std::string::{String, ToString};

    use super::*;

    fn i(spec: &str, v: i64) -> String {
        let mut b = [0; 128];
        let n = int(&mut b, spec.as_bytes(), v);
        String::from_utf8_lossy(&b[..n]).to_string()
    }

    fn f(spec: &str, v: f64) -> String {
        let mut b = [0; 420];
        let n = num(&mut b, spec.as_bytes(), v);
        String::from_utf8_lossy(&b[..n]).to_string()
    }

    // The expected texts are glibc's.
    #[test]
    fn integers_as_printf() {
        for (spec, v, want) in [
            ("d", 0, "0"),
            ("d", i64::MIN, "-9223372036854775808"),
            ("5d", -42, "  -42"),
            ("-5d", 42, "42   "),
            ("05d", -42, "-0042"),
            ("+d", 7, "+7"),
            (" d", 7, " 7"),
            (".3d", 7, "007"),
            ("08.3d", 7, "     007"),
            (".0d", 0, ""),
            ("x", -1, "ffffffffffffffff"),
            ("#X", 255, "0XFF"),
            ("#06x", 255, "0x00ff"),
            ("#o", 8, "010"),
            ("u", -1, "18446744073709551615"),
            ("3c", 65, "  A"),
        ] {
            assert_eq!(i(spec, v), want, "%{spec} of {v}");
        }
    }

    #[test]
    fn floats_as_printf() {
        for (spec, v, want) in [
            (".14g", 0.1, "0.1"),
            (".14g", 1e15, "1e+15"),
            (".14g", 123_456_789_012_345.0, "1.2345678901234e+14"),
            (".14g", 99_999_999_999_999.9, "1e+14"),
            (".14g", 1e100, "1e+100"),
            (".14g", 1e-5, "1e-05"),
            (".14g", 0.0001, "0.0001"),
            (".14g", -0.0, "-0"),
            (".14g", 5e-324, "4.9406564584125e-324"),
            (".14g", core::f64::consts::PI, "3.1415926535898"),
            ("g", 100_000.0, "100000"),
            ("g", 1_000_000.0, "1e+06"),
            ("#g", 1.0, "1.00000"),
            (".0g", 25.0, "2e+01"),
            ("f", 2.5, "2.500000"),
            (".0f", 2.5, "2"),
            ("08.2f", -4.14159, "-0004.14"),
            ("-8.1f", 2.25, "2.2     "),
            ("+.1e", 12345.0, "+1.2e+04"),
            ("E", 0.0, "0.000000E+00"),
            ("G", 1e-10, "1E-10"),
            ("05g", f64::INFINITY, "  inf"),
            ("g", f64::NEG_INFINITY, "-inf"),
            ("G", f64::INFINITY, "INF"),
            (".7g", f64::from(0.1f32), "0.1"),
        ] {
            assert_eq!(f(spec, v), want, "%{spec} of {v}");
        }
        assert_eq!(f(".99f", 1e308).len(), 309 + 100);
        assert!(f("g", f64::NAN).ends_with("nan"));
    }

    #[test]
    fn a_short_buffer_is_never_overrun() {
        for n in 0..12 {
            let mut b = [0u8; 12];
            assert!(num(&mut b[..n], b"+012.3e", 1234.5) <= n);
            assert!(int(&mut b[..n], b"#012x", 77) <= n);
            assert!(int(&mut b[..n], b"#o", 8) <= n);
            assert!(num(&mut b[..n], b".14g", 1.5e-9) <= n);
            assert!(text(&mut b[..n], b"20s", b"hello") <= n);
        }
    }

    #[test]
    fn strings_as_printf() {
        let mut b = [0; 32];
        for (spec, want) in [
            ("s", "hello"),
            (".2s", "he"),
            ("7s", "  hello"),
            ("-7.1s", "h      "),
        ] {
            let n = text(&mut b, spec.as_bytes(), b"hello");
            assert_eq!(&b[..n], want.as_bytes(), "%{spec}");
        }
    }

    #[test]
    fn reads_as_strtod() {
        for (s, v, n) in [
            ("12", 12.0, 2),
            ("  -1.5e3x", -1500.0, 8),
            (".5", 0.5, 2),
            ("5.", 5.0, 2),
            ("1e", 1.0, 1),
            ("1e+", 1.0, 1),
            ("+7", 7.0, 2),
            ("1e999", f64::INFINITY, 5),
            ("", 0.0, 0),
            (".", 0.0, 0),
            ("-", 0.0, 0),
            ("e5", 0.0, 0),
            ("inf", 0.0, 0),
            ("0x10", 0.0, 1),
        ] {
            assert_eq!(read(s.as_bytes()), (v, n), "{s:?}");
        }
    }

    #[test]
    fn seventeen_digits_come_back_exactly() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..5_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let v = f64::from_bits(x);
            if v.is_finite() {
                let t = f(".17g", v);
                assert_eq!(read(t.as_bytes()), (v, t.len()), "{t}");
                assert_eq!(f(".16e", v).to_lowercase(), format_c(v), "{t}");
            }
        }
    }

    /// `%.16e` built the long way, to check the exponent's form.
    fn format_c(v: f64) -> String {
        let t = format!("{v:.16e}");
        let (m, e) = t.split_once('e').expect("has an exponent");
        let e: i32 = e.parse().expect("a number");
        format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
    }
}
