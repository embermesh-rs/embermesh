//! A small NMEA 0183 reader: `GGA` and `RMC` only, which is all a position, a satellite count and
//! the UTC date and time need.
//!
//! No allocation, no floating point: coordinates are integers in nano-degrees, the altitude is in
//! centimetres. A sentence is accepted only with a correct `*HH` checksum; anything else (partial
//! lines, binary noise, over-long lines, other sentence types) is dropped without a trace.
//!
//! [`Nmea`] splits a byte stream into sentences; [`Solver`] pairs the `GGA` and `RMC` of one epoch
//! (same UTC time of day) into one [`Solution`].

/// The longest line kept. NMEA 0183 allows 82 bytes; a longer line cannot be GGA or RMC.
pub const MAX_LINE: usize = 96;

/// A parsed `GGA` (fix data).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gga {
    /// UTC time of day in seconds, if the field was valid.
    pub tod: Option<u32>,
    /// The quality field says a satellite solution (1 GPS, 2 DGPS); 0 and 6 (estimated) are not.
    pub fix: bool,
    /// Satellites used in the solution.
    pub sats: u8,
    /// Horizontal dilution of precision in tenths, truncated (as Zephyr's `hdop / 100`) and
    /// capped at 254; `None` if the field was empty, not a number, or one Zephyr refuses (below
    /// zero or above 2^32 - 1 in thousandths: Zephyr then drops the whole sentence).
    pub hdop10: Option<u8>,
    /// Latitude and longitude in nano-degrees, if both parsed.
    pub pos: Option<(i64, i64)>,
    /// Altitude above mean sea level in centimetres.
    pub alt_cm: Option<i32>,
}

/// A parsed `RMC` (recommended minimum).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rmc {
    /// UTC time of day in seconds, if the field was valid.
    pub tod: Option<u32>,
    /// Status `A` and a mode that is not estimated or not valid.
    pub valid: bool,
    /// Latitude and longitude in nano-degrees, if both parsed.
    pub pos: Option<(i64, i64)>,
    /// UNIX seconds of the date and time, if both parsed.
    pub utc: Option<u32>,
}

/// A sentence this reader understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sentence {
    /// `$xxGGA`.
    Gga(Gga),
    /// `$xxRMC`.
    Rmc(Rmc),
}

/// Splits a byte stream into checked sentences.
#[derive(Clone, Debug)]
pub struct Nmea {
    buf: [u8; MAX_LINE],
    len: usize,
    collecting: bool,
    ok: u32,
    bad: u32,
}

impl Default for Nmea {
    fn default() -> Self {
        Self::new()
    }
}

impl Nmea {
    /// An empty reader.
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_LINE],
            len: 0,
            collecting: false,
            ok: 0,
            bad: 0,
        }
    }

    /// GGA and RMC sentences accepted so far (checksum good and fields parsed).
    pub const fn accepted(&self) -> u32 {
        self.ok
    }

    /// Lines of any type that ended with a wrong or malformed checksum.
    pub const fn bad_checksums(&self) -> u32 {
        self.bad
    }

    /// Forgets a partly received line (the module was power cycled).
    pub fn reset_line(&mut self) {
        self.len = 0;
        self.collecting = false;
    }

    /// Feeds one byte; a sentence is returned when its line ends.
    pub fn feed(&mut self, b: u8) -> Option<Sentence> {
        match b {
            b'$' => {
                self.len = 0;
                self.collecting = true;
            }
            b'\r' | b'\n' => {
                if self.collecting && self.len > 0 {
                    self.collecting = false;
                    let n = self.len;
                    return self.finish(n);
                }
                self.collecting = false;
            }
            // NMEA is printable ASCII: anything else means this is not a line.
            0x20..=0x7e if self.collecting => {
                if self.len < MAX_LINE {
                    self.buf[self.len] = b;
                    self.len += 1;
                } else {
                    self.collecting = false;
                }
            }
            _ => self.collecting = false,
        }
        None
    }

    /// Feeds `bytes`, calling `f` for each sentence.
    pub fn push(&mut self, bytes: &[u8], mut f: impl FnMut(Sentence)) {
        for &b in bytes {
            if let Some(s) = self.feed(b) {
                f(s);
            }
        }
    }

    fn finish(&mut self, n: usize) -> Option<Sentence> {
        let line = &self.buf[..n];
        let Some(star) = line.iter().position(|&c| c == b'*') else {
            self.bad += 1;
            return None;
        };
        let body = &line[..star];
        let sum = &line[star + 1..];
        let want = match *sum {
            [h, l] => hex(h).zip(hex(l)).map(|(h, l)| h << 4 | l),
            _ => None,
        };
        if want != Some(body.iter().fold(0u8, |a, &c| a ^ c)) {
            self.bad += 1;
            return None;
        }
        let s = parse(body)?;
        self.ok += 1;
        Some(s)
    }
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// `body` is the text between `$` and `*`.
fn parse(body: &[u8]) -> Option<Sentence> {
    // Two talker letters, the three-letter type, then a comma. (Proprietary `$P...` fails here.)
    let (head, rest) = body.split_at_checked(6)?;
    if head[5] != b',' || !head[..2].iter().all(u8::is_ascii_uppercase) {
        return None;
    }
    let mut f = rest.split(|&c| c == b',');
    match &head[2..5] {
        b"GGA" => {
            let tod = f.next().and_then(time);
            let (lat, ns) = (f.next(), f.next());
            let (lon, ew) = (f.next(), f.next());
            let quality = f.next()?;
            let sats = f.next().and_then(|s| fixed(s, 0)).unwrap_or(0);
            // Zephyr reads thousandths (truncated, so -0.0001 is 0 but -0.01 is refused), and
            // ZephCore takes `hdop / 100`.
            let hdop10 = f
                .next()
                .and_then(|s| fixed(s, 3))
                .filter(|&v| (0..=i64::from(u32::MAX)).contains(&v))
                .map(|v| (v / 100).min(254) as u8);
            let alt_cm = f
                .next()
                .and_then(|s| fixed(s, 2))
                .and_then(|v| i32::try_from(v).ok());
            Some(Sentence::Gga(Gga {
                tod,
                fix: matches!(quality, b"1" | b"2"),
                sats: sats.clamp(0, 255) as u8,
                hdop10,
                pos: position(lat, ns, lon, ew),
                alt_cm,
            }))
        }
        b"RMC" => {
            let tod = f.next().and_then(time);
            let status = f.next()?;
            let (lat, ns) = (f.next(), f.next());
            let (lon, ew) = (f.next(), f.next());
            // Speed, course, date, magnetic variation (two fields), then the mode.
            let date = f.nth(2).and_then(date);
            let mode = f.nth(2);
            // Mode: A autonomous, D differential (also F, R, P); E estimated, N not valid,
            // M manual and S simulator are not a solution from satellites.
            let mode_ok = !matches!(mode, Some([b'E' | b'N' | b'M' | b'S', ..]));
            let valid = status == b"A" && mode_ok;
            Some(Sentence::Rmc(Rmc {
                tod,
                valid,
                pos: position(lat, ns, lon, ew),
                utc: tod.zip(date).map(|(t, d)| d + t),
            }))
        }
        _ => None,
    }
}

/// `hhmmss` with an optional `.fff`: seconds of the day.
fn time(s: &[u8]) -> Option<u32> {
    let (whole, frac) = split_dot(s);
    if whole.len() != 6 || !all_digits(whole) || !all_digits(frac) {
        return None;
    }
    let (h, m, sec) = (d2(whole, 0), d2(whole, 2), d2(whole, 4));
    (h < 24 && m < 60 && sec < 60).then_some(h * 3600 + m * 60 + sec)
}

/// `ddmmyy`: UNIX seconds at 00:00 of the date, years 2000 to 2099.
fn date(s: &[u8]) -> Option<u32> {
    if s.len() != 6 || !all_digits(s) {
        return None;
    }
    let (d, m, y) = (d2(s, 0), d2(s, 2), 2000 + d2(s, 4));
    let leap = y % 4 == 0; // 2000 to 2099: no century exception but 2000, which is a leap year
    let dim = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => return None,
    };
    if d == 0 || d > dim {
        return None;
    }
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil; the year starts in March).
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let (era, yoe) = (y / 400, y % 400);
    let doy = (153 * m + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400)
}

/// `ddmm.mmmm` (latitude, `deg_digits` 2) or `dddmm.mmmm` (longitude, 3) and its hemisphere:
/// nano-degrees, south and west negative.
fn coord(
    v: &[u8],
    hemi: &[u8],
    deg_digits: usize,
    max_deg: u64,
    plus: u8,
    minus: u8,
) -> Option<i64> {
    let (whole, frac) = split_dot(v);
    if whole.len() != deg_digits + 2 || !all_digits(whole) || !all_digits(frac) {
        return None;
    }
    let (deg, min) = whole.split_at(deg_digits);
    let deg = deg.iter().fold(0u64, |a, &c| a * 10 + u64::from(c - b'0'));
    let min = min.iter().fold(0u64, |a, &c| a * 10 + u64::from(c - b'0'));
    if min >= 60 || deg > max_deg {
        return None;
    }
    // Minutes in millionths; digits beyond the sixth (under 2 cm) are dropped.
    let mut micro = min * 1_000_000;
    let mut scale = 100_000;
    for &c in frac.iter().take(6) {
        micro += u64::from(c - b'0') * scale;
        scale /= 10;
    }
    // micro-minutes to nano-degrees: x 1e3 / 60, rounded.
    let nano = deg * 1_000_000_000 + (micro * 50 + 1) / 3;
    if nano > max_deg * 1_000_000_000 {
        return None;
    }
    let nano = nano as i64;
    match hemi {
        [h] if *h == plus => Some(nano),
        [h] if *h == minus => Some(-nano),
        _ => None,
    }
}

fn position(
    lat: Option<&[u8]>,
    ns: Option<&[u8]>,
    lon: Option<&[u8]>,
    ew: Option<&[u8]>,
) -> Option<(i64, i64)> {
    let lat = coord(lat?, ns?, 2, 90, b'N', b'S')?;
    let lon = coord(lon?, ew?, 3, 180, b'E', b'W')?;
    Some((lat, lon))
}

/// An optionally signed decimal as an integer with `places` decimals (the rest is truncated).
fn fixed(s: &[u8], places: u32) -> Option<i64> {
    let (neg, s) = match s.split_first()? {
        (b'-', r) => (true, r),
        _ => (false, s),
    };
    let (whole, frac) = split_dot(s);
    if whole.is_empty() || whole.len() > 9 || !all_digits(whole) || !all_digits(frac) {
        return None;
    }
    let mut v = whole
        .iter()
        .fold(0i64, |a, &c| a * 10 + i64::from(c - b'0'));
    let mut it = frac.iter();
    for _ in 0..places {
        v = v * 10 + it.next().map_or(0, |&c| i64::from(c - b'0'));
    }
    Some(if neg { -v } else { v })
}

fn split_dot(s: &[u8]) -> (&[u8], &[u8]) {
    match s.iter().position(|&c| c == b'.') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, &[]),
    }
}

fn all_digits(s: &[u8]) -> bool {
    s.iter().all(u8::is_ascii_digit)
}

/// The two digits at `i` (the caller checked they are digits).
fn d2(s: &[u8], i: usize) -> u32 {
    u32::from(s[i] - b'0') * 10 + u32::from(s[i + 1] - b'0')
}

/// What one epoch of the receiver says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Solution {
    /// A satellite solution with a position.
    pub fix: bool,
    /// Satellites used (from GGA; 0 when only an RMC arrived).
    pub sats: u8,
    /// HDOP in tenths from GGA; [`HDOP_UNKNOWN`](super::guard::HDOP_UNKNOWN) without one.
    pub hdop10: u8,
    /// UTC time of day in seconds, from either sentence, if one carried it.
    pub tod: Option<u32>,
    /// Latitude in nano-degrees (0 without a fix).
    pub lat_ndeg: i64,
    /// Longitude in nano-degrees (0 without a fix).
    pub lon_ndeg: i64,
    /// Altitude in centimetres (0 when unknown).
    pub alt_cm: i32,
    /// UNIX seconds of the epoch, only from a valid RMC that carries both date and time.
    pub utc: Option<u32>,
    /// The `GGA` and the `RMC` of one second, paired; false for a half reported alone.
    pub paired: bool,
}

/// Pairs the `GGA` and `RMC` of one epoch.
///
/// Receivers send both every second, in either order, so a half is held until its partner with the
/// same time of day arrives or the next epoch starts; a half whose partner never comes is
/// reported alone. This keeps a position from one second away from the date of another.
#[derive(Clone, Copy, Debug, Default)]
pub struct Solver {
    gga: Option<Gga>,
    rmc: Option<Rmc>,
}

impl Solver {
    /// Nothing held.
    pub const fn new() -> Self {
        Self {
            gga: None,
            rmc: None,
        }
    }

    /// Forgets anything held.
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    /// Adds a sentence; the epoch that it closes, if any.
    pub fn push(&mut self, s: Sentence) -> Option<Solution> {
        match s {
            Sentence::Gga(g) => {
                if let Some(r) = self.rmc.filter(|r| r.tod.is_some() && r.tod == g.tod) {
                    self.clear();
                    return Some(merge(Some(g), Some(r)));
                }
                let out = self.take();
                self.gga = Some(g);
                out
            }
            Sentence::Rmc(r) => {
                if let Some(g) = self.gga.filter(|g| g.tod.is_some() && g.tod == r.tod) {
                    self.clear();
                    return Some(merge(Some(g), Some(r)));
                }
                let out = self.take();
                self.rmc = Some(r);
                out
            }
        }
    }

    fn take(&mut self) -> Option<Solution> {
        let (g, r) = (self.gga.take(), self.rmc.take());
        (g.is_some() || r.is_some()).then(|| merge(g, r))
    }
}

fn merge(g: Option<Gga>, r: Option<Rmc>) -> Solution {
    let fix = match (g, r) {
        (Some(g), Some(r)) => g.fix && r.valid,
        (Some(g), None) => g.fix,
        (None, Some(r)) => r.valid,
        (None, None) => false,
    };
    let pos = g
        .filter(|g| g.fix)
        .and_then(|g| g.pos)
        .or_else(|| r.filter(|r| r.valid).and_then(|r| r.pos));
    let (fix, (lat_ndeg, lon_ndeg)) = match pos {
        Some(p) if fix => (true, p),
        _ => (false, (0, 0)),
    };
    Solution {
        fix,
        sats: g.map_or(0, |g| g.sats),
        hdop10: g
            .and_then(|g| g.hdop10)
            .unwrap_or(super::guard::HDOP_UNKNOWN),
        tod: g.and_then(|g| g.tod).or_else(|| r.and_then(|r| r.tod)),
        lat_ndeg,
        lon_ndeg,
        alt_cm: if fix {
            g.and_then(|g| g.alt_cm).unwrap_or(0)
        } else {
            0
        },
        utc: r.filter(|r| r.valid && fix).and_then(|r| r.utc),
        paired: g.is_some() && r.is_some(),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    use super::*;

    /// `$body*HH\r\n`.
    fn line(body: &str) -> Vec<u8> {
        let cs = body.bytes().fold(0u8, |a, c| a ^ c);
        std::format!("${body}*{cs:02X}\r\n").into_bytes()
    }

    fn feed_all(n: &mut Nmea, bytes: &[u8]) -> Vec<Sentence> {
        let mut v = Vec::new();
        n.push(bytes, |s| v.push(s));
        v
    }

    const GGA: &str = "GNGGA,123519.00,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,";
    const RMC: &str = "GNRMC,123519.00,A,4807.038,N,01131.000,E,022.4,084.4,230394,003.1,W,A,V";

    #[test]
    fn gga_fields() {
        let mut n = Nmea::new();
        let s = feed_all(&mut n, &line(GGA));
        let [Sentence::Gga(g)] = s[..] else {
            panic!("{s:?}")
        };
        assert!(g.fix);
        assert_eq!(g.sats, 8);
        assert_eq!(g.tod, Some(12 * 3600 + 35 * 60 + 19));
        // 48 deg 07.038 min = 48.1173 deg; 11 deg 31.000 min = 11.516666667 deg.
        assert_eq!(g.pos, Some((48_117_300_000, 11_516_666_667)));
        assert_eq!(g.alt_cm, Some(54_540));
        assert_eq!(n.accepted(), 1);
    }

    #[test]
    fn gga_hdop_in_tenths_for_the_guard() {
        let hdop = |field: &str| {
            let mut n = Nmea::new();
            let body =
                std::format!("GNGGA,123519.00,4807.038,N,01131.000,E,1,08,{field},545.4,M,,M,,");
            match feed_all(&mut n, &line(&body))[..] {
                [Sentence::Gga(g)] => g.hdop10,
                ref s => panic!("{s:?}"),
            }
        };
        // Truncated to tenths, as Zephyr's `hdop / 100`; capped at 254; none when not a number.
        assert_eq!(hdop("0.9"), Some(9));
        assert_eq!(hdop("4.09"), Some(40));
        assert_eq!(hdop("4"), Some(40));
        assert_eq!(hdop("25.4"), Some(254));
        assert_eq!(hdop("99.9"), Some(254));
        assert_eq!(hdop(""), None);
        assert_eq!(hdop("x"), None);
        assert_eq!(hdop("-1.0"), None);
        // Zephyr's limits, in thousandths: below zero is refused, even a hundredth below
        // (truncated to tenths it would read as a perfect 0); less than a thousandth below is
        // 0; above 2^32 - 1 is refused.
        assert_eq!(hdop("-0.01"), None);
        assert_eq!(hdop("-0.001"), None);
        assert_eq!(hdop("-0.0001"), Some(0));
        assert_eq!(hdop("-0"), Some(0));
        assert_eq!(hdop("4294967.295"), Some(254));
        assert_eq!(hdop("4294967.296"), None);
        // In a solution: the GGA's, or unknown (255) without one; the time of day from either.
        let mut sv = Solver::new();
        let mut n = Nmea::new();
        let mut out = Vec::new();
        for s in feed_all(&mut n, &[line(GGA), line(RMC)].concat()) {
            out.extend(sv.push(s));
        }
        assert_eq!(
            (out[0].hdop10, out[0].tod),
            (9, Some(12 * 3600 + 35 * 60 + 19))
        );
        let mut sv = Solver::new();
        let rmc_only: Vec<_> = feed_all(&mut n, &line(RMC));
        sv.push(rmc_only[0]);
        let sol = sv.push(rmc_only[0]).expect("the first RMC alone");
        assert_eq!((sol.hdop10, sol.tod), (255, Some(12 * 3600 + 35 * 60 + 19)));
    }

    #[test]
    fn rmc_fields_and_unix_time() {
        let mut n = Nmea::new();
        let s = feed_all(&mut n, &line(RMC));
        let [Sentence::Rmc(r)] = s[..] else {
            panic!("{s:?}")
        };
        assert!(r.valid);
        // The two-digit year is read as 20yy.
        assert!(r.utc.is_some());
        let s = feed_all(
            &mut n,
            &line("GNRMC,123456.00,A,3351.2800,S,15112.5580,E,0.0,0.0,010324,,,A"),
        );
        let [Sentence::Rmc(r)] = s[..] else {
            panic!("{s:?}")
        };
        assert_eq!(r.utc, Some(1_709_296_496));
        // Southern latitude is negative: 33 deg 51.28 min.
        assert_eq!(r.pos, Some((-33_854_666_667, 151_209_300_000)));
    }

    #[test]
    fn dates_to_unix() {
        let d = |s: &str| date(s.as_bytes());
        assert_eq!(d("010100"), Some(946_684_800)); // 2000-01-01
        assert_eq!(d("290200"), Some(951_782_400)); // 2000 is a leap year
        assert_eq!(d("010325"), Some(1_740_787_200));
        assert_eq!(d("010125"), Some(1_735_689_600));
        assert_eq!(d("251126"), Some(1_795_564_800)); // 2026-11-25
        assert_eq!(d("311299"), Some(4_102_358_400));
        assert_eq!(d("290224"), Some(1_709_164_800));
        assert_eq!(d("290225"), None);
        assert_eq!(d("300224"), None);
        assert_eq!(d("310424"), None);
        assert_eq!(d("000124"), None);
        assert_eq!(d("011324"), None);
        assert_eq!(d("01012"), None);
        assert_eq!(d("0101a4"), None);
    }

    #[test]
    fn every_day_matches_a_reference_counter() {
        // Walk 2000-01-01 to 2099-12-31 day by day and compare with a plain calendar count.
        let mut secs = 946_684_800u32;
        for y in 0..100u32 {
            let leap = y % 4 == 0;
            for (m, dim) in [
                31,
                if leap { 29 } else { 28 },
                31,
                30,
                31,
                30,
                31,
                31,
                30,
                31,
                30,
                31,
            ]
            .into_iter()
            .enumerate()
            {
                for d in 1..=dim {
                    let s = std::format!("{d:02}{:02}{y:02}", m + 1);
                    assert_eq!(date(s.as_bytes()), Some(secs), "{s}");
                    secs += 86_400;
                }
            }
        }
    }

    #[test]
    fn time_field() {
        assert_eq!(time(b"000000"), Some(0));
        assert_eq!(time(b"235959.999"), Some(86_399));
        assert_eq!(time(b"240000"), None);
        assert_eq!(time(b"126000"), None);
        assert_eq!(time(b"120060"), None);
        assert_eq!(time(b"1200"), None);
        assert_eq!(time(b""), None);
        assert_eq!(time(b"12x000"), None);
        assert_eq!(time(b"120000.x"), None);
    }

    #[test]
    fn coordinates() {
        let c = |v: &str, h: &str, d, m, p, q| coord(v.as_bytes(), h.as_bytes(), d, m, p, q);
        assert_eq!(c("0000.0000", "N", 2, 90, b'N', b'S'), Some(0));
        assert_eq!(
            c("9000.0000", "S", 2, 90, b'N', b'S'),
            Some(-90_000_000_000)
        );
        assert_eq!(c("9000.0001", "N", 2, 90, b'N', b'S'), None);
        assert_eq!(c("9100.0000", "N", 2, 90, b'N', b'S'), None);
        assert_eq!(
            c("4160.0000", "N", 2, 90, b'N', b'S'),
            None,
            "minutes must be under 60"
        );
        assert_eq!(
            c("18000.0000", "W", 3, 180, b'E', b'W'),
            Some(-180_000_000_000)
        );
        assert_eq!(c("18000.0001", "W", 3, 180, b'E', b'W'), None);
        assert_eq!(c("4807.038", "X", 2, 90, b'N', b'S'), None);
        assert_eq!(c("4807.038", "", 2, 90, b'N', b'S'), None);
        assert_eq!(c("4807.038", "NN", 2, 90, b'N', b'S'), None);
        assert_eq!(c("807.038", "N", 2, 90, b'N', b'S'), None);
        assert_eq!(c("4807", "N", 2, 90, b'N', b'S'), Some(48_116_666_667));
        // Eight decimals (UC6580): the extra digits are dropped.
        assert_eq!(
            c("4807.03812345", "N", 2, 90, b'N', b'S'),
            Some(48_117_302_050)
        );
        assert_eq!(c("4807.-38", "N", 2, 90, b'N', b'S'), None);
    }

    #[test]
    fn fixed_point() {
        assert_eq!(fixed(b"545.4", 2), Some(54_540));
        assert_eq!(fixed(b"-12.345", 2), Some(-1_234));
        assert_eq!(fixed(b"7", 2), Some(700));
        assert_eq!(fixed(b"8", 0), Some(8));
        assert_eq!(fixed(b"", 2), None);
        assert_eq!(fixed(b"-", 2), None);
        assert_eq!(fixed(b".5", 2), None);
        assert_eq!(fixed(b"1e5", 2), None);
        assert_eq!(fixed(b"1234567890", 2), None);
    }

    #[test]
    fn no_fix_variants() {
        let mut n = Nmea::new();
        // Quality 0 and 6 are not a fix; no position fields at all.
        for q in ["0", "6", "3", ""] {
            let s = feed_all(
                &mut n,
                &line(&std::format!("GPGGA,123519,,,,,{q},00,,,M,,M,,")),
            );
            let [Sentence::Gga(g)] = s[..] else {
                panic!("{s:?}")
            };
            assert!(!g.fix && g.pos.is_none(), "quality {q:?}");
        }
        let s = feed_all(&mut n, &line("GPRMC,123519,V,,,,,,,230324,,,N"));
        let [Sentence::Rmc(r)] = s[..] else {
            panic!("{s:?}")
        };
        assert!(!r.valid);
        // Status A with mode E or N is not a solution from satellites.
        for m in ["E", "N", "M", "S"] {
            let s = feed_all(
                &mut n,
                &line(&std::format!(
                    "GNRMC,123519,A,4807.038,N,01131.000,E,0,0,230324,,,{m}"
                )),
            );
            let [Sentence::Rmc(r)] = s[..] else {
                panic!("{s:?}")
            };
            assert!(!r.valid, "mode {m}");
        }
        // No mode field (NMEA 2.1): status alone decides.
        let s = feed_all(
            &mut n,
            &line("GPRMC,123519,A,4807.038,N,01131.000,E,0,0,230324,,"),
        );
        let [Sentence::Rmc(r)] = s[..] else {
            panic!("{s:?}")
        };
        assert!(r.valid);
    }

    #[test]
    fn any_talker_and_lowercase_checksum() {
        let mut n = Nmea::new();
        for t in ["GP", "GN", "GL", "GA", "BD", "GB", "GQ"] {
            let body =
                std::format!("{t}GGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,");
            assert_eq!(feed_all(&mut n, &line(&body)).len(), 1, "{t}");
        }
        let body = "GNGGA,123519,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,";
        let cs = body.bytes().fold(0u8, |a, c| a ^ c);
        let l = std::format!("${body}*{cs:02x}\r\n");
        assert_eq!(feed_all(&mut n, l.as_bytes()).len(), 1);
    }

    #[test]
    fn rejects_bad_framing() {
        let mut n = Nmea::new();
        let good = line(GGA);
        // One flipped byte in the body.
        let mut b = good.clone();
        b[10] ^= 1;
        assert!(feed_all(&mut n, &b).is_empty());
        assert_eq!(n.bad_checksums(), 1);
        // Wrong checksum digits, missing checksum, short checksum, long checksum, non-hex.
        let body = GGA;
        for tail in ["*00", "", "*4", "*4A5", "*ZZ", "*"] {
            let l = std::format!("${body}{tail}\r\n");
            assert!(feed_all(&mut n, l.as_bytes()).is_empty(), "tail {tail:?}");
        }
        // The same body with its real checksum still parses afterwards.
        assert_eq!(feed_all(&mut n, &good).len(), 1);
        // Proprietary, unknown type, too short, no comma after the type.
        for body in [
            "PMTK001,314,3",
            "GNGSV,1,1,00",
            "GN",
            "GNGGA",
            "GNGGAx,1",
            "gnGGA,1",
        ] {
            assert!(feed_all(&mut n, &line(body)).is_empty(), "{body}");
        }
        assert!(feed_all(&mut n, b"\r\n\r\n$\r\n$*00\r\n").is_empty());
    }

    #[test]
    fn partial_and_joined_lines() {
        let mut n = Nmea::new();
        let mut two = line(RMC.replace("230394", "230324").as_str());
        two.extend_from_slice(&line(GGA));
        // One byte at a time.
        let mut got = 0;
        for &b in &two {
            got += usize::from(n.feed(b).is_some());
        }
        assert_eq!(got, 2);
        // A line cut off by a new `$` is dropped and the new one parses.
        let l = line(GGA);
        let mut b = l[..30].to_vec();
        b.extend_from_slice(&l);
        assert_eq!(feed_all(&mut n, &b).len(), 1);
        // LF only, CR only and no terminator before EOF.
        let l = line(GGA);
        let lf: Vec<u8> = l.iter().copied().filter(|&c| c != b'\r').collect();
        assert_eq!(feed_all(&mut n, &lf).len(), 1);
        let cr: Vec<u8> = l.iter().copied().filter(|&c| c != b'\n').collect();
        assert_eq!(feed_all(&mut n, &cr).len(), 1);
        assert!(feed_all(&mut n, &l[..l.len() - 2]).is_empty());
        n.reset_line();
        assert!(feed_all(&mut n, &l[l.len() - 2..]).is_empty());
    }

    #[test]
    fn overlong_and_binary_lines() {
        let mut n = Nmea::new();
        // Exactly MAX_LINE bytes between `$` and the line end (body and `*HH`) is the longest
        // accepted line; one more is dropped although its checksum is right.
        let k = MAX_LINE - 3 - GGA.len();
        let body = std::format!("{GGA}{}", "0".repeat(k));
        assert_eq!(feed_all(&mut n, &line(&body)).len(), 1);
        let body = std::format!("{GGA}{}", "0".repeat(k + 1));
        assert!(feed_all(&mut n, &line(&body)).is_empty());
        // A control or high byte inside a line kills it.
        let mut l = line(GGA);
        l[8] = 0x01;
        assert!(feed_all(&mut n, &l).is_empty());
        let mut l = line(GGA);
        l[8] = 0xC3;
        assert!(feed_all(&mut n, &l).is_empty());
        // A good line right after garbage.
        let mut b = std::vec![0xFFu8; 300];
        b.extend_from_slice(&line(GGA));
        assert_eq!(feed_all(&mut n, &b).len(), 1);
    }

    fn rmc(tod: &str, status: &str, date: &str) -> Sentence {
        let mut n = Nmea::new();
        let l = line(&std::format!(
            "GNRMC,{tod},{status},4807.038,N,01131.000,E,0,0,{date},,,A"
        ));
        n.feed_slice(&l)
    }

    fn gga(tod: &str, q: &str, sats: u8) -> Sentence {
        let mut n = Nmea::new();
        let l = line(&std::format!(
            "GNGGA,{tod},4807.038,N,01131.000,E,{q},{sats:02},0.9,545.4,M,46.9,M,,"
        ));
        n.feed_slice(&l)
    }

    impl Nmea {
        fn feed_slice(&mut self, l: &[u8]) -> Sentence {
            feed_all(self, l).pop().expect("a sentence")
        }
    }

    #[test]
    fn solver_pairs_either_order() {
        for rmc_first in [false, true] {
            let mut s = Solver::new();
            let (a, b) = (rmc("123519.00", "A", "010324"), gga("123519.00", "1", 9));
            let (a, b) = if rmc_first { (a, b) } else { (b, a) };
            assert_eq!(s.push(a), None);
            let sol = s.push(b).expect("epoch");
            assert!(sol.fix);
            assert_eq!(sol.sats, 9);
            assert_eq!(
                (sol.lat_ndeg, sol.lon_ndeg),
                (48_117_300_000, 11_516_666_667)
            );
            assert_eq!(sol.alt_cm, 54_540);
            assert_eq!(sol.utc, Some(1_709_296_519)); // 2024-03-01 12:35:19
            // Nothing is left over.
            assert_eq!(s.take(), None);
        }
    }

    #[test]
    fn solver_does_not_mix_epochs() {
        let mut s = Solver::new();
        assert_eq!(s.push(rmc("123519", "A", "010324")), None);
        // GGA of the next second: the RMC goes out alone (no sats), the GGA waits.
        let a = s.push(gga("123520", "1", 9)).expect("rmc epoch");
        assert!(a.fix && a.sats == 0 && a.utc.is_some());
        let b = s.push(rmc("123520", "A", "010324")).expect("paired");
        assert!(b.fix && b.sats == 9 && b.utc == a.utc.map(|u| u + 1));
        // A GGA alone, then another GGA: the first is reported without a date.
        assert_eq!(s.push(gga("123521", "1", 7)), None);
        let c = s.push(gga("123522", "1", 8)).expect("lone gga");
        assert!(c.fix && c.sats == 7 && c.utc.is_none());
    }

    #[test]
    fn solver_disagreement_is_no_fix_and_no_time() {
        let mut s = Solver::new();
        s.push(gga("123519", "1", 9));
        let sol = s.push(rmc("123519", "V", "010324")).expect("epoch");
        assert!(!sol.fix && sol.utc.is_none());
        assert_eq!((sol.lat_ndeg, sol.lon_ndeg, sol.alt_cm), (0, 0, 0));
        // GGA without a fix: no time even though RMC claims one.
        s.push(gga("123520", "0", 0));
        let sol = s.push(rmc("123520", "A", "010324")).expect("epoch");
        assert!(!sol.fix && sol.utc.is_none());
        // Without a time of day nothing pairs; each is reported alone.
        s.push(gga("", "1", 5));
        let sol = s.push(rmc("", "A", "010324")).expect("alone");
        assert_eq!(sol.sats, 5);
        let sol = s.push(gga("123521", "1", 5)).expect("alone");
        assert_eq!(sol.sats, 0);
    }

    // ---- fuzzing: no panics, and nothing out of range gets through ---------------------------

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn check(s: Sentence) {
        let ok_pos = |p: Option<(i64, i64)>| {
            if let Some((la, lo)) = p {
                assert!(la.abs() <= 90_000_000_000 && lo.abs() <= 180_000_000_000);
            }
        };
        match s {
            Sentence::Gga(g) => {
                ok_pos(g.pos);
                assert!(g.tod.is_none_or(|t| t < 86_400));
            }
            Sentence::Rmc(r) => {
                ok_pos(r.pos);
                assert!(r.tod.is_none_or(|t| t < 86_400));
                assert!(
                    r.utc
                        .is_none_or(|u| (946_684_800..4_102_444_800).contains(&u))
                );
            }
        }
    }

    #[test]
    fn fuzz_random_bytes() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut n = Nmea::new();
        let mut s = Solver::new();
        for _ in 0..400_000 {
            // Biased towards the characters NMEA is made of, so lines get far.
            let b = match rng.below(8) {
                0 => b'$',
                1 => b',',
                2 => b'*',
                3 => b'.',
                4 => b"\r\n"[rng.below(2)],
                5 => b"0123456789ABCDEF"[rng.below(16)],
                6 => b"NSEWAVMGRC"[rng.below(10)],
                _ => rng.next() as u8,
            };
            if let Some(x) = n.feed(b) {
                check(x);
                s.push(x);
            }
        }
    }

    #[test]
    fn fuzz_mutated_valid_lines() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let seeds: Vec<String> = std::vec![
            GGA.into(),
            RMC.replace("230394", "230324"),
            "GPGGA,000000.000,0000.0000,N,00000.0000,E,1,12,0.5,0.0,M,0.0,M,,".into(),
            "GPRMC,235959.99,A,8959.9999,S,17959.9999,W,999.9,359.9,311299,,,D".into(),
        ];
        let mut n = Nmea::new();
        let mut accepted = 0u32;
        for i in 0..60_000 {
            let mut body: Vec<u8> = seeds[i % seeds.len()].clone().into_bytes();
            for _ in 0..rng.below(4) {
                if body.is_empty() {
                    break;
                }
                let at = rng.below(body.len());
                match rng.below(4) {
                    0 => body[at] = b" ,.*$0123456789NSEWAMV-"[rng.below(23)],
                    1 => {
                        body.remove(at);
                    }
                    2 => body.insert(at, (rng.next() % 95) as u8 + 32),
                    _ => body.truncate(at),
                }
            }
            // Mostly a correct checksum, so the field parsers see the mutation.
            let body = String::from_utf8_lossy(&body).into_owned();
            let l = if rng.below(8) == 0 {
                std::format!("${body}\r\n").into_bytes()
            } else {
                line(&body)
            };
            // Cut at a random place half the time.
            let end = if rng.below(2) == 0 {
                l.len()
            } else {
                rng.below(l.len()) + 1
            };
            n.push(&l[..end], |x| {
                accepted += 1;
                check(x);
            });
        }
        assert!(
            accepted > 1_000,
            "the mutations should leave some lines valid ({accepted})"
        );
    }
}
