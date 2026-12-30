//! C-library behaviour the CLI depends on: `strtol`/`strtof`/`atoi`/`atof` prefix parsing,
//! `printf("%.Nf")`, `snprintf` truncation, `gmtime`, `parseTextParts`, `fromHex`.
//!
//! ZephCore's CLI is written against these, and its replies and its handling of odd input
//! (`set tx 5abc`, `set lat foo`) follow from them, so they are reproduced rather than replaced
//! by Rust's stricter parsers. `long` is 32 bits on the ARM target, as in ZephCore's firmware.

use core::fmt::{self, Write};

use heapless::String;

/// Longest reply the CLI builds internally: 255 text bytes for a local caller plus the reflected
/// `xx|` request tag.
pub(crate) const REP_CAP: usize = 264;

/// The reply under construction. Writes past `limit` are dropped (`snprintf` truncation, on a
/// character boundary), so no handler can overrun the caller's buffer. The buffer is wiped on
/// drop: a reply can carry the private key (`get prv.key`) or a password.
pub(crate) struct Rep {
    buf: [u8; REP_CAP],
    len: usize,
    limit: usize,
}

impl Drop for Rep {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.buf[..]);
    }
}

impl Rep {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            buf: [0; REP_CAP],
            len: 0,
            limit: limit.min(REP_CAP),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        // Only whole characters are ever appended, so this cannot fail.
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or_default()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Changes the byte limit (never above the internal capacity).
    pub(crate) fn set_limit(&mut self, limit: usize) {
        self.limit = limit.min(REP_CAP);
    }

    /// Cuts the reply to `len` bytes (a no-op if it is shorter or `len` splits a character).
    pub(crate) fn truncate(&mut self, len: usize) {
        if len < self.len && self.buf[len] & 0xC0 != 0x80 {
            self.buf[len..self.len].fill(0);
            self.len = len;
        }
    }

    /// Appends as much of `text` as fits.
    pub(crate) fn push_str(&mut self, text: &str) {
        let room = self.limit.saturating_sub(self.len);
        let mut n = text.len().min(room);
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        self.buf[self.len..self.len + n].copy_from_slice(&text.as_bytes()[..n]);
        self.len += n;
    }

    /// Appends the valid UTF-8 prefix of `bytes` (up to its first NUL).
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) {
        self.push_str(utf8_prefix(c_str(bytes)));
    }

    /// Replaces everything from `base` on with the formatted text.
    pub(crate) fn set(&mut self, base: usize, args: fmt::Arguments<'_>) {
        self.truncate(base);
        let _ = self.write_fmt(args);
    }

    /// Replaces everything from `base` on with `text`.
    pub(crate) fn set_str(&mut self, base: usize, text: &str) {
        self.truncate(base);
        self.push_str(text);
    }
}

impl Write for Rep {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push_str(s);
        Ok(())
    }
}

/// A fixed-size `snprintf` target for helper text.
pub(crate) struct Buf<const N: usize> {
    s: String<N>,
    limit: usize,
}

impl<const N: usize> Buf<N> {
    /// A buffer that keeps at most `limit` bytes (`limit <= N`).
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            s: String::new(),
            limit: limit.min(N),
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        self.s.as_str()
    }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.limit.saturating_sub(self.s.len());
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        let _ = self.s.push_str(&s[..n]);
        Ok(())
    }
}

/// A writer that keeps at most `room` more bytes and drops the rest, for host formatters.
pub(crate) struct Capped<'a> {
    pub(crate) inner: &'a mut Rep,
    pub(crate) end: usize,
}

impl Write for Capped<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.end.saturating_sub(self.inner.len());
        let mut n = s.len().min(room);
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        self.inner.push_str(&s[..n]);
        Ok(())
    }
}

/// The part before the first NUL.
pub(crate) fn c_str(b: &[u8]) -> &[u8] {
    meshcore::txt::c_str(b)
}

/// The longest valid UTF-8 prefix.
pub(crate) fn utf8_prefix(b: &[u8]) -> &str {
    match core::str::from_utf8(b) {
        Ok(s) => s,
        Err(e) => core::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or(""),
    }
}

/// `cliSkipSpace`: leading spaces only.
pub(crate) fn skip_space(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&b| b == b' ').count();
    &s[n..]
}

/// C `isspace`.
const fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

/// `cliIsDefault`: the literal `default`, spaces around it allowed.
pub(crate) fn is_default(arg: &[u8]) -> bool {
    let s = skip_space(arg);
    s.starts_with(b"default") && skip_space(&s[7..]).is_empty()
}

/// `strtol(s, &end, 10)` with a 32-bit `long`: value saturated to the `i32` range and the
/// number of bytes consumed (0 when there is no number).
pub(crate) fn strtol(s: &[u8]) -> (i64, usize) {
    let mut i = s.iter().take_while(|&&b| is_c_space(b)).count();
    let mut neg = false;
    match s.get(i) {
        Some(b'-') => {
            neg = true;
            i += 1;
        }
        Some(b'+') => i += 1,
        _ => {}
    }
    let start = i;
    let mut v: i64 = 0;
    while let Some(&d) = s.get(i).filter(|d| d.is_ascii_digit()) {
        v = (v * 10 + i64::from(d - b'0')).min(i64::from(i32::MAX) + 1);
        i += 1;
    }
    if i == start {
        return (0, 0);
    }
    let v = if neg { -v } else { v };
    (v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)), i)
}

/// `atoi`: the leading integer, 0 when there is none.
pub(crate) fn atoi(s: &[u8]) -> i32 {
    // The value is clamped to the i32 range by `strtol`.
    strtol(c_str(s)).0 as i32
}

/// `_atoi`: leading decimal digits only, wrapping at 32 bits.
pub(crate) fn atoi_u32(s: &[u8]) -> u32 {
    let mut n = 0u32;
    for &b in s.iter().take_while(|b| b.is_ascii_digit()) {
        n = n.wrapping_mul(10).wrapping_add(u32::from(b - b'0'));
    }
    n
}

/// `cliNum`: an integer or `default`; `None` for anything else, trailing garbage included.
pub(crate) fn cli_num(arg: &[u8], def: i64) -> Option<i64> {
    let s = skip_space(arg);
    if is_default(s) {
        return Some(def);
    }
    let (v, used) = strtol(s);
    if used == 0 || !skip_space(&s[used..]).is_empty() {
        return None;
    }
    Some(v)
}

/// Length of the longest prefix of `s` (after whitespace and a sign) that `strtod` reads as a
/// decimal number, `inf`, `infinity` or `nan`; the whole prefix including whitespace and sign.
/// C99 hexadecimal floats (`0x1p3`) are recognised too.
fn float_prefix(s: &[u8]) -> usize {
    let mut i = s.iter().take_while(|&&b| is_c_space(b)).count();
    if matches!(s.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    let rest = &s[i..];
    let lower = |n: usize| -> bool {
        rest.len() >= n
            && rest[..n]
                .iter()
                .zip(b"infinity".iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
    };
    if lower(8) {
        return i + 8;
    }
    if lower(3) {
        return i + 3;
    }
    if rest.len() >= 3 && rest[..3].eq_ignore_ascii_case(b"nan") {
        return i + 3;
    }
    let hex = meshcore::decfloat::hex_len(rest);
    if hex > 0 {
        return i + hex;
    }
    let digits = |from: usize| s[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let int_digits = digits(i);
    let mut j = i + int_digits;
    let mut frac_digits = 0;
    if s.get(j) == Some(&b'.') {
        frac_digits = digits(j + 1);
        if int_digits + frac_digits > 0 {
            j += 1 + frac_digits;
        }
    }
    if int_digits + frac_digits == 0 {
        return 0;
    }
    if matches!(s.get(j), Some(b'e' | b'E')) {
        let mut k = j + 1;
        if matches!(s.get(k), Some(b'+' | b'-')) {
            k += 1;
        }
        let e = digits(k);
        if e > 0 {
            j = k + e;
        }
    }
    j
}

/// `s` without leading C-locale whitespace (the same set `float_prefix` skips).
fn skip_c_space(s: &[u8]) -> &[u8] {
    let n = s.iter().take_while(|&&b| is_c_space(b)).count();
    &s[n..]
}

/// `strtof`: the value and the bytes consumed (0 = no conversion).
pub(crate) fn strtof(s: &[u8]) -> (f32, usize) {
    let n = float_prefix(s);
    if n == 0 {
        return (0.0, 0);
    }
    // Not `str::parse`: that links core's 19 KiB dec2flt tables into the firmware.
    let text = skip_c_space(&s[..n]);
    let v = meshcore::decfloat::parse_hex_f32(text).or_else(|| meshcore::decfloat::parse_f32(text));
    (v.unwrap_or(0.0), n)
}

/// `strtod`: as [`strtof`] for `double`.
pub(crate) fn strtod(s: &[u8]) -> (f64, usize) {
    let n = float_prefix(s);
    if n == 0 {
        return (0.0, 0);
    }
    let text = skip_c_space(&s[..n]);
    let v = meshcore::decfloat::parse_hex_f64(text).or_else(|| meshcore::decfloat::parse_f64(text));
    (v.unwrap_or(0.0), n)
}

/// `atof`.
pub(crate) fn atof(s: &[u8]) -> f64 {
    strtod(c_str(s)).0
}

/// `cliFloat`: a number or `default`; NaN and trailing garbage are refused.
pub(crate) fn cli_float(arg: &[u8], def: f32) -> Option<f32> {
    let s = skip_space(arg);
    if is_default(s) {
        return Some(def);
    }
    let (v, used) = strtof(s);
    if used == 0 || !skip_space(&s[used..]).is_empty() || v.is_nan() {
        return None;
    }
    Some(v)
}

/// `cliDouble`: [`cli_float`] in double precision.
pub(crate) fn cli_double(arg: &[u8], def: f64) -> Option<f64> {
    let s = skip_space(c_str(arg));
    if is_default(s) {
        return Some(def);
    }
    let (v, used) = strtod(s);
    if used == 0 || !skip_space(&s[used..]).is_empty() || v.is_nan() {
        return None;
    }
    Some(v)
}

/// What a WiFi network name ZephCore refuses is answered with, after the role's error word.
pub(crate) const WIFI_SSID_RANGE: &str = "SSID must be 1-32 characters";
/// The same for a password.
pub(crate) const WIFI_PSK_RANGE: &str = "password must be 8-63 characters";

/// Whether a WiFi network name fits 802.11's 32 bytes. An empty one passes: it clears the field.
pub(crate) fn wifi_ssid_ok(ssid: &[u8]) -> bool {
    c_str(ssid).len() <= 32
}

/// Whether a WiFi password can work (`zc_wifi_psk_valid`): empty (an open network), or 8 to 63
/// bytes.
pub(crate) fn wifi_psk_ok(psk: &[u8]) -> bool {
    matches!(c_str(psk).len(), 0 | 8..=63)
}

/// `cliOnOff`: on/1 gives 1, off/0 gives 0, `default` gives `def`, anything else -1.
pub(crate) fn cli_on_off(arg: &[u8], def: i32) -> i32 {
    let s = skip_space(arg);
    if is_default(s) {
        return def;
    }
    match s {
        b"on" | b"1" => 1,
        b"off" | b"0" => 0,
        _ => -1,
    }
}

/// `Utils::parseTextParts`: up to `N` fields split at `sep`, as byte ranges. Consecutive
/// separators give empty fields; text after the last field is ignored.
pub(crate) fn parse_text_parts<const N: usize>(text: &[u8], sep: u8) -> ([&[u8]; N], usize) {
    let mut parts: [&[u8]; N] = [&[]; N];
    let mut num = 0;
    let mut sp = 0;
    while sp < text.len() && num < N {
        let start = sp;
        while sp < text.len() && text[sp] != sep {
            sp += 1;
        }
        parts[num] = &text[start..sp];
        num += 1;
        if sp < text.len() {
            sp += 1;
        }
    }
    (parts, num)
}

fn hex_val(c: u8) -> u8 {
    match c {
        b'A'..=b'F' => c - b'A' + 10,
        b'a'..=b'f' => c - b'a' + 10,
        b'0'..=b'9' => c - b'0',
        _ => 0,
    }
}

/// `Utils::fromHex`: exactly `2 * dest.len()` characters; a non-hex character reads as 0.
pub(crate) fn from_hex(dest: &mut [u8], src: &[u8]) -> bool {
    if src.len() != dest.len() * 2 {
        return false;
    }
    for (d, p) in dest.iter_mut().zip(src.as_chunks::<2>().0) {
        *d = (hex_val(p[0]) << 4) | hex_val(p[1]);
    }
    true
}

/// Uppercase hex of `bytes` (`Utils::toHex`).
pub(crate) fn write_hex(w: &mut dyn Write, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in bytes {
        let _ = w.write_char(char::from(HEX[usize::from(b >> 4)]));
        let _ = w.write_char(char::from(HEX[usize::from(b & 15)]));
    }
}

/// `printf("%.<prec>f", v)` with glibc/newlib results: exact decimal expansion, round half to
/// even on exact ties, `-0.000` for negative zero. NaN prints as `nan`, infinities as `inf`.
pub(crate) fn write_fixed(w: &mut dyn Write, v: f64, prec: u32) -> fmt::Result {
    if v.is_nan() {
        return w.write_str("nan");
    }
    if v.is_sign_negative() {
        w.write_char('-')?;
    }
    if v.is_infinite() {
        return w.write_str("inf");
    }
    let bits = v.to_bits();
    let exp_bits = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1u64 << 52) - 1);
    let (mant, exp) = if exp_bits == 0 {
        (frac, -1074)
    } else {
        (frac | (1u64 << 52), exp_bits - 1075)
    };
    let prec = prec.min(9);
    let scale = 10u128.pow(prec);
    if exp >= 0 {
        write_big_int(w, mant, exp as u32)?;
        if prec > 0 {
            w.write_char('.')?;
            for _ in 0..prec {
                w.write_char('0')?;
            }
        }
        return Ok(());
    }
    let shift = exp.unsigned_abs();
    let num = u128::from(mant) * scale;
    let q = if shift >= 128 {
        0
    } else {
        let mut q = num >> shift;
        let rem = num & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        if rem > half || (rem == half && q & 1 == 1) {
            q += 1;
        }
        q
    };
    let int_part = q / scale;
    let frac_part = q % scale;
    write!(w, "{int_part}")?;
    if prec > 0 {
        write!(w, ".{frac_part:0width$}", width = prec as usize)?;
    }
    Ok(())
}

/// Writes `mant * 2^shift` exactly, in decimal.
fn write_big_int(w: &mut dyn Write, mant: u64, shift: u32) -> fmt::Result {
    // Base 1e9 limbs, least significant first; 2^1023 * 2^53 needs 309 digits, so 35 limbs.
    let mut limbs = [0u32; 36];
    let mut n = 0;
    let mut m = mant;
    while m > 0 {
        limbs[n] = (m % 1_000_000_000) as u32;
        m /= 1_000_000_000;
        n += 1;
    }
    let mut left = shift;
    while left > 0 {
        let k = left.min(29);
        left -= k;
        let mut carry = 0u64;
        for limb in limbs.iter_mut().take(n) {
            let t = (u64::from(*limb) << k) + carry;
            *limb = (t % 1_000_000_000) as u32;
            carry = t / 1_000_000_000;
        }
        while carry > 0 && n < limbs.len() {
            limbs[n] = (carry % 1_000_000_000) as u32;
            carry /= 1_000_000_000;
            n += 1;
        }
    }
    if n == 0 {
        return w.write_char('0');
    }
    write!(w, "{}", limbs[n - 1])?;
    for limb in limbs[..n - 1].iter().rev() {
        write!(w, "{limb:09}")?;
    }
    Ok(())
}

/// Civil date and time of a UNIX time, as `gmtime` returns them.
pub(crate) struct Utc {
    pub(crate) hour: u32,
    pub(crate) min: u32,
    pub(crate) sec: u32,
    pub(crate) day: u32,
    pub(crate) month: u32,
    pub(crate) year: i64,
}

/// `gmtime` for a 32-bit UNIX time.
pub(crate) fn gmtime(t: u32) -> Utc {
    let days = i64::from(t / 86_400);
    let rem = t % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    Utc {
        hour: rem / 3600,
        min: (rem % 3600) / 60,
        sec: rem % 60,
        day,
        month,
        year,
    }
}

/// `"%02d:%02d - %d/%d/%d UTC"`.
pub(crate) fn write_utc(w: &mut dyn Write, t: u32) {
    let u = gmtime(t);
    let _ = write!(
        w,
        "{:02}:{:02} - {}/{}/{} UTC",
        u.hour, u.min, u.day, u.month, u.year
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtod_hex_and_case() {
        assert_eq!(strtod(b" 0x1p3 x"), (8.0, 6));
        assert_eq!(strtod(b"-0X1.8P1"), (-3.0, 8));
        assert_eq!(strtod(b"0xg"), (0.0, 1));
        assert_eq!(strtod(b"1E5"), (100000.0, 3));
        assert_eq!(strtof(b"0x1p-1").0, 0.5);
        assert_eq!(strtod(b"1e-55").0, 1e-55);
    }

    fn fixed(v: f64, p: u32) -> std::string::String {
        let mut s = std::string::String::new();
        write_fixed(&mut s, v, p).unwrap();
        s
    }

    /// `printf("%.<p>f")` vectors produced with Python's `'%.*f' %`, which converts exactly as glibc.
    const PRINTF_VECTORS: &[(u64, u32, &str)] = &[
        (0x4085561200000000, 3, "682.759"),
        (0x40A2D6C960000000, 3, "2411.393"),
        (0x407BEE0AC0000000, 3, "446.878"),
        (0x409C394780000000, 3, "1806.320"),
        (0x4075E2F760000000, 3, "350.185"),
        (0x4086DBE400000000, 3, "731.486"),
        (0x40A383E780000000, 3, "2497.952"),
        (0x408410ACE0000000, 3, "642.084"),
        (0x4099E99040000000, 3, "1658.391"),
        (0x409333DB80000000, 3, "1228.964"),
        (0x4092FB71E0000000, 3, "1214.861"),
        (0x409484D660000000, 3, "1313.209"),
        (0x4082CDF0A0000000, 3, "601.742"),
        (0x40A06B7340000000, 3, "2101.725"),
        (0x407687AAE0000000, 3, "360.479"),
        (0x4085E2A3C0000000, 3, "700.330"),
        (0x40689F58A0000000, 3, "196.980"),
        (0x4088473A60000000, 3, "776.904"),
        (0x4091500A60000000, 3, "1108.010"),
        (0x40A1BBB3C0000000, 3, "2269.851"),
        (0x4090434F20000000, 3, "1040.827"),
        (0x407A144860000000, 3, "417.268"),
        (0x4087A91B20000000, 3, "757.138"),
        (0x40A3608800000000, 3, "2480.266"),
        (0x4072A42260000000, 3, "298.258"),
        (0x40991D9420000000, 3, "1607.395"),
        (0x409031BA60000000, 3, "1036.432"),
        (0x409A9BED00000000, 3, "1702.981"),
        (0x408D8AA540000000, 3, "945.331"),
        (0x409BBA39C0000000, 3, "1774.556"),
        (0x40949D41C0000000, 3, "1319.314"),
        (0x409A336180000000, 3, "1676.845"),
        (0x40A1B87660000000, 3, "2268.231"),
        (0x4097B27180000000, 3, "1516.611"),
        (0x407E406360000000, 3, "484.024"),
        (0x4072D47180000000, 3, "301.278"),
        (0x40A28A7120000000, 3, "2373.221"),
        (0x40944977E0000000, 3, "1298.367"),
        (0x4082EC7480000000, 3, "605.557"),
        (0x40A28A6880000000, 3, "2373.204"),
        (0x40172891A0000000, 2, "5.79"),
        (0x401D285C40000000, 2, "7.29"),
        (0x40219E8380000000, 2, "8.81"),
        (0x4006DA2DA0000000, 2, "2.86"),
        (0x400C892640000000, 2, "3.57"),
        (0x40218FC060000000, 2, "8.78"),
        (0x3FF5989B20000000, 2, "1.35"),
        (0x401E926240000000, 2, "7.64"),
        (0x3FEF3CBE20000000, 2, "0.98"),
        (0x401B9B74C0000000, 2, "6.90"),
        (0x401C15F820000000, 2, "7.02"),
        (0x4022FFFFA0000000, 2, "9.50"),
        (0x4020DEAF20000000, 2, "8.43"),
        (0x4014251540000000, 2, "5.04"),
        (0x3FFF9FAB20000000, 2, "1.98"),
        (0x3FF8068C60000000, 2, "1.50"),
        (0x4015261840000000, 2, "5.29"),
        (0x4014644200000000, 2, "5.10"),
        (0x3FE6DACB60000000, 2, "0.71"),
        (0x4022107D60000000, 2, "9.03"),
        (0x40055C9380B41040, 6, "2.670203"),
        (0x40521DD4E6E16A54, 6, "72.466119"),
        (0xC059343C7220B26F, 6, "-100.816189"),
        (0xC0570CDC2A493C66, 6, "-92.200938"),
        (0xC065F6B9C3162EB1, 6, "-175.710176"),
        (0xC04C37E71A0E0088, 6, "-56.436740"),
        (0xC054FBF414DF13E5, 6, "-83.936773"),
        (0xC03B9348ED890460, 6, "-27.575332"),
        (0xC046273F5E497C6C, 6, "-44.306621"),
        (0x405E16A5392F8A40, 6, "120.353834"),
        (0x40619DB545385D3C, 6, "140.928378"),
        (0xC05D3A379A5A921B, 6, "-116.909644"),
        (0xC042AC2852625464, 6, "-37.344981"),
        (0xC05E0B2CB9C24616, 6, "-120.174605"),
        (0x404D5EF071AC25A8, 6, "58.741713"),
        (0x40655E387224E97A, 6, "170.944390"),
        (0xC05AD65674CD8C00, 6, "-107.349027"),
        (0x4057FB93F84EBED0, 6, "95.930906"),
        (0xC051FEF808708758, 6, "-71.983889"),
        (0xC065E7BBA2252882, 6, "-175.241654"),
        (0x402FB73D60000000, 2, "15.86"),
        (0xC022FB6A20000000, 2, "-9.49"),
        (0xC033CA6360000000, 2, "-19.79"),
        (0xC00EE89340000000, 2, "-3.86"),
        (0xC03018CAC0000000, 2, "-16.10"),
        (0xC015936560000000, 2, "-5.39"),
        (0xC009E4F660000000, 2, "-3.24"),
        (0xC013B07140000000, 2, "-4.92"),
        (0x40153DF9C0000000, 2, "5.31"),
        (0xC02959C680000000, 2, "-12.68"),
        (0x400E6F8D60000000, 1, "3.8"),
        (0x400B482940000000, 1, "3.4"),
        (0x40110B32E0000000, 1, "4.3"),
        (0x4034D678E0000000, 1, "20.8"),
        (0x402CD02800000000, 1, "14.4"),
        (0x4040276C40000000, 1, "32.3"),
        (0x4034326A20000000, 1, "20.2"),
        (0x403C53BC60000000, 1, "28.3"),
        (0x404399F760000000, 1, "39.2"),
        (0x400426D280000000, 1, "2.5"),
        (0x3FE0000000000000, 3, "0.500"),
        (0x3F589374BC6A7EFA, 3, "0.002"),
        (0x4004000000000000, 3, "2.500"),
        (0x3FB0000000000000, 3, "0.062"),
        (0x3E7AD7F29ABCAF48, 3, "0.000"),
        (0x43B0000000000000, 3, "1152921504606846976.000"),
        (0x432FF973CAFA8000, 3, "4500000000000000.000"),
        (0x3FF8000000000000, 3, "1.500"),
        (0xBF400E6AFCCE1C58, 3, "-0.000"),
        (0x3FD8000000000000, 3, "0.375"),
    ];

    #[test]
    fn printf_vectors() {
        for &(bits, prec, want) in PRINTF_VECTORS {
            assert_eq!(
                fixed(f64::from_bits(bits), prec),
                want,
                "{bits:#x} %.{prec}f"
            );
        }
    }

    #[test]
    fn fixed_matches_printf() {
        assert_eq!(fixed(869.618_f32 as f64, 3), "869.618");
        assert_eq!(fixed(62.5, 3), "62.500");
        assert_eq!(fixed(0.5, 0), "0");
        assert_eq!(fixed(1.5, 0), "2");
        assert_eq!(fixed(2.5, 0), "2");
        assert_eq!(fixed(0.125, 2), "0.12");
        assert_eq!(fixed(0.375, 2), "0.38");
        assert_eq!(fixed(-0.0, 3), "-0.000");
        assert_eq!(fixed(-0.0004, 3), "-0.000");
        assert_eq!(fixed(9.0, 2), "9.00");
        assert_eq!(fixed(47.123456789, 6), "47.123457");
        assert_eq!(fixed(1e22, 1), "10000000000000000000000.0");
        assert_eq!(fixed(f64::MAX, 0).len(), 309);
        assert_eq!(fixed(5e-324, 6), "0.000000");
        assert_eq!(fixed(f64::INFINITY, 2), "inf");
        assert_eq!(fixed(f64::NEG_INFINITY, 2), "-inf");
        assert_eq!(fixed(f64::NAN, 2), "nan");
        assert_eq!(fixed(0.1, 9), "0.100000000");
        assert_eq!(fixed(999.9996, 3), "1000.000");
    }

    #[test]
    fn strtol_like_c() {
        assert_eq!(strtol(b"12abc"), (12, 2));
        assert_eq!(strtol(b"  -7"), (-7, 4));
        assert_eq!(strtol(b"+"), (0, 0));
        assert_eq!(strtol(b"abc"), (0, 0));
        assert_eq!(strtol(b"99999999999999999999"), (i64::from(i32::MAX), 20));
        assert_eq!(strtol(b"-99999999999").0, i64::from(i32::MIN));
        assert_eq!(atoi(b"263"), 263);
        assert_eq!(atoi_u32(b"4294967297x"), 1);
    }

    #[test]
    fn cli_parsers() {
        assert_eq!(cli_num(b" 5 ", 1), Some(5));
        assert_eq!(cli_num(b"5x", 1), None);
        assert_eq!(cli_num(b"default", 9), Some(9));
        assert_eq!(cli_num(b"  default  ", 9), Some(9));
        assert_eq!(cli_num(b"defaults", 9), None);
        assert_eq!(cli_num(b"", 9), None);
        assert_eq!(cli_float(b"33.3", 0.0), Some(33.3));
        assert_eq!(cli_float(b"nan", 0.0), None);
        assert_eq!(cli_float(b"1e", 0.0), None);
        assert_eq!(cli_float(b".5", 0.0), Some(0.5));
        assert_eq!(cli_float(b"5.", 0.0), Some(5.0));
        assert_eq!(cli_float(b"inf", 0.0), Some(f32::INFINITY));
        assert_eq!(cli_float(b"-", 0.0), None);
        assert_eq!(cli_on_off(b"on", 0), 1);
        assert_eq!(cli_on_off(b"off", 1), 0);
        assert_eq!(cli_on_off(b"yes", 1), -1);
        assert_eq!(cli_on_off(b"default", 1), 1);
        assert_eq!(atof(b"12.5abc"), 12.5);
        assert_eq!(atof(b"abc"), 0.0);
    }

    #[test]
    fn text_parts() {
        let (p, n) = parse_text_parts::<4>(b"a b  c d e", b' ');
        assert_eq!(n, 4);
        assert_eq!(p, [&b"a"[..], b"b", b"", b"c"]);
        let (_, n) = parse_text_parts::<4>(b"", b' ');
        assert_eq!(n, 0);
        let (p, n) = parse_text_parts::<4>(b"a b ", b' ');
        assert_eq!((n, p[1]), (2, &b"b"[..]));
    }

    #[test]
    fn hex_quirks() {
        let mut d = [0u8; 2];
        assert!(from_hex(&mut d, b"0aFz"));
        assert_eq!(d, [0x0A, 0xF0]);
        assert!(!from_hex(&mut d, b"0aF"));
    }

    #[test]
    fn gmtime_dates() {
        let u = gmtime(1_715_770_351);
        assert_eq!(
            (u.year, u.month, u.day, u.hour, u.min),
            (2024, 5, 15, 10, 52)
        );
        let u = gmtime(0);
        assert_eq!((u.year, u.month, u.day), (1970, 1, 1));
        let u = gmtime(951_782_400); // 2000-02-29
        assert_eq!((u.year, u.month, u.day), (2000, 2, 29));
        let u = gmtime(u32::MAX);
        assert_eq!((u.year, u.month, u.day, u.hour, u.min), (2106, 2, 7, 6, 28));
    }

    #[test]
    fn rep_truncates_on_char_boundary() {
        let mut r = Rep::new(4);
        r.push_str("ab");
        r.push_str("é€");
        assert_eq!(r.as_str(), "abé");
        r.push_str("zz");
        assert_eq!(r.as_str(), "abé");
    }
}
