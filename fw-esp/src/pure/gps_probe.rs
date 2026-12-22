//! The T-Deck GPS module's start-up probe and its bench log (feature `tdeck-ui`): pure parts.
//!
//! The T-Deck's receiver is a plain NMEA module on UART1 whose speed and make are not known in
//! advance (a hand-fitted module: an L76K, a u-blox M10 or similar). `tdeck::gps` listens at each
//! of [`BAUDS`] in turn until a line with a good checksum comes in, then sends the version queries
//! of [`QUERIES`] and [`UBX_MON_VER`] once and names the module from what comes back
//! ([`identify`], [`UbxVersion`]). [`SkyTally`] condenses the stream for the bench builds' log:
//! satellites in view per constellation and the fix quality, never a position.

use core::fmt;

/// The speeds tried, in order: upstream MeshCore's T-Deck speed first, then 115200 (a u-blox
/// M10 as fitted to the bench T-Deck, a Quectel LC86/LC76), then 9600 (an L76K, older u-blox).
pub const BAUDS: [u32; 3] = [38_400, 115_200, 9_600];

/// Probes of [`BAUDS`] at boot (each about 4.5 s with no module).
pub const BOOT_PROBES: u8 = 2;

/// What the speed probe found this boot: the speed once known, or how many probes were in
/// vain. The GPS task probes at boot, at most [`BOOT_PROBES`] times, and once more at each
/// switch-on while the speed is not known: a module may answer late, or be fitted later. Without
/// a module, em-app hears no sentence after the first switch-on and counts the receiver as absent
/// until the next restart, so the probes end there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Detection {
    baud: Option<u32>,
    misses: u8,
}

impl Detection {
    /// Nothing probed yet.
    pub const fn new() -> Self {
        Self {
            baud: None,
            misses: 0,
        }
    }

    /// Whether to probe (again) at boot: no speed known and fewer than [`BOOT_PROBES`] probes
    /// missed.
    pub fn probe_at_boot(&self) -> bool {
        self.probe_at_switch_on() && self.misses < BOOT_PROBES
    }

    /// Whether to probe at a switch-on: no speed known.
    pub fn probe_at_switch_on(&self) -> bool {
        self.baud.is_none()
    }

    /// Records a probe's result. True when this miss was the last probe at boot (log the "not
    /// found" once, then).
    pub fn record(&mut self, found: Option<u32>) -> bool {
        match found {
            Some(b) => {
                self.baud = Some(b);
                false
            }
            None => {
                self.misses = self.misses.saturating_add(1);
                self.misses == BOOT_PROBES
            }
        }
    }

    /// The speed found, if any.
    pub fn found(&self) -> Option<u32> {
        self.baud
    }

    /// The speed to listen at: the one found, else [`BAUDS`]`[0]`.
    pub fn baud(&self) -> u32 {
        self.baud.unwrap_or(BAUDS[0])
    }
}

/// The longest line kept, as `embermesh::gps::nmea::MAX_LINE` (NMEA allows 82 bytes).
pub const MAX_LINE: usize = 96;

/// Version queries in NMEA form, each answered by one family and ignored by the others: MediaTek
/// (`PMTK605` -> `$PMTK705`), CASIC, the L76K's chip (`PCAS06,0` -> `$GPTXT,...SW=...`), Quectel
/// LC76G/LC86 (`PQTMVERNO` -> `$PQTMVERNO`). None changes a setting.
pub const QUERIES: [&str; 3] = ["PMTK605", "PCAS06,0", "PQTMVERNO"];

/// The u-blox version poll (`UBX-MON-VER` with an empty payload, checksum included).
pub const UBX_MON_VER: [u8; 8] = [0xB5, 0x62, 0x0A, 0x04, 0x00, 0x00, 0x0E, 0x34];

/// `$<body>*HH\r\n` for `body` into `out`. False (and `out` cut short) if it does not fit.
pub fn nmea_command<const N: usize>(body: &str, out: &mut heapless::Vec<u8, N>) -> bool {
    let sum = body.bytes().fold(0u8, |a, c| a ^ c);
    let hex = |n: u8| b"0123456789ABCDEF"[usize::from(n & 0xF)];
    out.clear();
    out.push(b'$').is_ok()
        && out.extend_from_slice(body.as_bytes()).is_ok()
        && out
            .extend_from_slice(&[b'*', hex(sum >> 4), hex(sum), b'\r', b'\n'])
            .is_ok()
}

/// Splits a byte stream into NMEA lines of any type: the text after `$`, up to the line end.
#[derive(Clone, Debug)]
pub struct Lines {
    buf: [u8; MAX_LINE],
    len: usize,
    collecting: bool,
}

impl Default for Lines {
    fn default() -> Self {
        Self::new()
    }
}

impl Lines {
    /// An empty splitter.
    pub const fn new() -> Self {
        Self {
            buf: [0; MAX_LINE],
            len: 0,
            collecting: false,
        }
    }

    /// Feeds one byte; a complete line (without `$` and the line end) when one ends.
    pub fn feed(&mut self, b: u8) -> Option<&[u8]> {
        match b {
            b'$' => {
                self.len = 0;
                self.collecting = true;
            }
            b'\r' | b'\n' => {
                let done = self.collecting && self.len > 0;
                self.collecting = false;
                if done {
                    return Some(&self.buf[..self.len]);
                }
            }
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
}

/// The body of `line` (the text after `$`) when its `*HH` checksum is right.
pub fn checked_body(line: &[u8]) -> Option<&[u8]> {
    let star = line.iter().rposition(|&c| c == b'*')?;
    let (body, sum) = (&line[..star], &line[star + 1..]);
    let want = match *sum {
        [h, l] => hex(h).zip(hex(l)).map(|(h, l)| h << 4 | l),
        _ => None,
    }?;
    (body.iter().fold(0u8, |a, &c| a ^ c) == want).then_some(body)
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// The module family a checked line points to, if it names one.
pub fn identify(body: &[u8]) -> Option<&'static str> {
    let has = |needle: &[u8]| {
        body.windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    };
    if body.starts_with(b"PMTK") {
        Some("MediaTek (PMTK)")
    } else if body.starts_with(b"PQTM") {
        Some("Quectel (PQTM)")
    } else if body.starts_with(b"PAIR") {
        Some("Airoha (PAIR)")
    } else if body.starts_with(b"PCAS") || has(b"URANUS") || has(b"CASIC") {
        Some("CASIC (L76K / AT6558 class)")
    } else if has(b"u-blox") || has(b"PROTVER") || has(b"ROM CORE") {
        Some("u-blox")
    } else {
        None
    }
}

/// Proprietary sentences that identify the module (version and acknowledgement replies, none of
/// which carries a position), logged in full: MediaTek `PMTK705` (version) and `PMTK001` (command
/// acknowledgement), Quectel `PQTMVERNO`, Airoha `PAIR021` (version). Every `PCAS...` sentence
/// is a CASIC command echo or reply (configuration only) and is logged in full too. The u-blox
/// `MON-VER` reply is binary and logged by [`UbxVersion`].
const BANNER_IDS: [&[u8]; 4] = [b"PMTK705", b"PMTK001", b"PQTMVERNO", b"PAIR021"];

/// The longest sentence id [`Banner::Id`] shows.
const ID_MAX: usize = 12;

/// How a checked line may be logged ([`banner`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Banner<'a> {
    /// An identification sentence (`xxTXT`, or an id of the allow-list): the whole body.
    Full(&'a [u8]),
    /// Any other proprietary (`$P...`) sentence: only its id (the letters and digits before the
    /// first `,`). Such sentences can carry a position (`PUBX,00`, `PQTMPVT`, `PSTI`), so their
    /// fields never reach the log.
    Id(&'a [u8]),
}

// Debug as Display: a derived Debug of `Full` would print the bytes as numbers.
impl fmt::Debug for Banner<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Banner<'_> {
    /// `$GPTXT,01,01,02,ANTENNA OK`, or `$PUBX,... (fields not logged)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Banner::Full(b) => write!(f, "${}", core::str::from_utf8(b).unwrap_or("?")),
            Banner::Id(id) => write!(
                f,
                "${},... (fields not logged)",
                core::str::from_utf8(id).unwrap_or("?")
            ),
        }
    }
}

impl Banner<'_> {
    /// The bytes [`fmt::Display`] shows of the sentence (for a change check).
    pub fn shown(&self) -> &[u8] {
        match *self {
            Banner::Full(b) | Banner::Id(b) => b,
        }
    }
}

/// How the checked line `body` may be logged: `TXT` sentences and the identification replies of
/// [`BANNER_IDS`] and `PCAS` in full, other proprietary (`$P...`) sentences by their id only, and
/// nothing else (`None`: the standard sentences, which carry positions).
pub fn banner(body: &[u8]) -> Option<Banner<'_>> {
    let id_len = body.iter().position(|&c| c == b',').unwrap_or(body.len());
    let id = &body[..id_len];
    let txt = id.len() == 5 && &id[2..] == b"TXT";
    if txt || id.starts_with(b"PCAS") || BANNER_IDS.contains(&id) {
        return Some(Banner::Full(body));
    }
    if body.first() != Some(&b'P') {
        return None;
    }
    // Only the leading letters and digits, at most `ID_MAX` of them: a sentence without a comma
    // must not get its fields through as an "id".
    let n = body
        .iter()
        .take(ID_MAX)
        .take_while(|c| c.is_ascii_alphanumeric())
        .count();
    Some(Banner::Id(&body[..n]))
}

/// Finds a `UBX-MON-VER` reply in a byte stream and keeps its software version (30 bytes).
#[derive(Clone, Debug, Default)]
pub struct UbxVersion {
    /// Bytes of `B5 62 0A 04` matched so far, then 4 + the payload bytes taken.
    at: usize,
    sw: [u8; 30],
    done: bool,
}

impl UbxVersion {
    /// Feeds one byte.
    pub fn feed(&mut self, b: u8) {
        const HEAD: [u8; 4] = [0xB5, 0x62, 0x0A, 0x04];
        if self.done {
            return;
        }
        match self.at {
            0..=3 => {
                if b == HEAD[self.at] {
                    self.at += 1;
                } else {
                    self.at = usize::from(b == HEAD[0]);
                }
            }
            // The two length bytes.
            4 | 5 => self.at += 1,
            n => {
                self.sw[n - 6] = b;
                self.at += 1;
                if self.at == 6 + self.sw.len() {
                    self.done = true;
                }
            }
        }
    }

    /// The software version once the reply was seen, up to its first NUL.
    pub fn version(&self) -> Option<&[u8]> {
        if !self.done {
            return None;
        }
        let end = self
            .sw
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.sw.len());
        Some(&self.sw[..end])
    }
}

/// Constellations [`SkyTally`] counts, by NMEA talker.
const TALKERS: [&[u8; 2]; 6] = [b"GP", b"GL", b"GA", b"BD", b"GB", b"GQ"];

/// A summary of the stream for the bench log: satellites in view per constellation (from `GSV`),
/// the last `GGA` fix quality and satellites used, the last `RMC` status. No position.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkyTally {
    in_view: [Option<u8>; TALKERS.len()],
    /// Last `GGA`: fix quality and satellites used.
    pub gga: Option<(u8, u8)>,
    /// Last `RMC` status letter (`A` valid, `V` not).
    pub rmc: Option<u8>,
    /// Checked lines seen.
    pub lines: u32,
}

impl SkyTally {
    /// Takes one checked line body.
    pub fn take(&mut self, body: &[u8]) {
        self.lines = self.lines.saturating_add(1);
        let Some(kind) = body.get(2..5) else {
            return;
        };
        let mut f = body.split(|&c| c == b',').skip(1);
        match kind {
            b"GSV" => {
                let (Some(_), Some(_), Some(n)) = (f.next(), f.next(), f.next()) else {
                    return;
                };
                if let Some(i) = TALKERS.iter().position(|t| body[..2] == t[..]) {
                    self.in_view[i] = number(n);
                }
            }
            b"GGA" => {
                let q = f.nth(5).and_then(number);
                let sats = f.next().and_then(number);
                if let Some(q) = q {
                    self.gga = Some((q, sats.unwrap_or(0)));
                }
            }
            b"RMC" => self.rmc = f.nth(1).and_then(|s| s.first().copied()),
            _ => {}
        }
    }

    /// Satellites in view, all constellations together.
    pub fn in_view(&self) -> u32 {
        self.in_view.iter().flatten().map(|&n| u32::from(n)).sum()
    }
}

impl fmt::Display for SkyTally {
    /// `in view 11 (GP 7, BD 4), GGA q0 sats 0, RMC V, 42 lines`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "in view {} (", self.in_view())?;
        let mut first = true;
        for (t, n) in TALKERS.iter().zip(self.in_view) {
            if let Some(n) = n {
                let t = core::str::from_utf8(&t[..]).unwrap_or("??");
                write!(f, "{}{t} {n}", if first { "" } else { ", " })?;
                first = false;
            }
        }
        f.write_str(")")?;
        match self.gga {
            Some((q, s)) => write!(f, ", GGA q{q} sats {s}")?,
            None => f.write_str(", no GGA")?,
        }
        match self.rmc {
            Some(c) => write!(f, ", RMC {}", char::from(c))?,
            None => f.write_str(", no RMC")?,
        }
        write!(f, ", {} lines", self.lines)
    }
}

/// A small decimal field (`"07"` is 7); `None` if empty, not a number or over 255.
fn number(s: &[u8]) -> Option<u8> {
    if s.is_empty() || s.len() > 3 || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let v = s.iter().fold(0u16, |a, &c| a * 10 + u16::from(c - b'0'));
    u8::try_from(v).ok()
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;

    fn line(body: &str) -> Vec<u8> {
        let mut v: heapless::Vec<u8, 128> = heapless::Vec::new();
        assert!(nmea_command(body, &mut v));
        v.to_vec()
    }

    fn bodies(stream: &[u8]) -> Vec<String> {
        let mut l = Lines::new();
        let mut out = Vec::new();
        for &b in stream {
            if let Some(s) = l.feed(b) {
                out.push(String::from_utf8(s.to_vec()).expect("ascii"));
            }
        }
        out
    }

    #[test]
    fn commands_carry_the_right_checksums() {
        // Checksums as published for these commands.
        assert_eq!(line("PMTK605"), b"$PMTK605*31\r\n");
        assert_eq!(line("PCAS06,0"), b"$PCAS06,0*1B\r\n");
        assert_eq!(line("PQTMVERNO"), b"$PQTMVERNO*58\r\n");
        for q in QUERIES {
            let l = line(q);
            let s = bodies(&l);
            assert_eq!(s.len(), 1);
            assert_eq!(checked_body(s[0].as_bytes()), Some(q.as_bytes()));
        }
        // Too small a buffer is refused, not overrun.
        let mut tiny: heapless::Vec<u8, 6> = heapless::Vec::new();
        assert!(!nmea_command("PMTK605", &mut tiny));
        // The u-blox poll's Fletcher checksum covers class, id and length.
        let (mut a, mut b) = (0u8, 0u8);
        for &c in &UBX_MON_VER[2..6] {
            a = a.wrapping_add(c);
            b = b.wrapping_add(a);
        }
        assert_eq!([a, b], UBX_MON_VER[6..]);
    }

    #[test]
    fn lines_survive_noise_and_checksums_are_checked() {
        // Boot noise, a line cut by a new `$`, binary bytes, a good line, a bad checksum.
        let mut s = b"\x00\xffgarbage$GPGGA,12$".to_vec();
        s.extend(line("GPTXT,01,01,02,ANTENNA OPEN"));
        s.extend(b"$GPRMC,1\x80,A*00\r\n");
        s.extend(b"$GNGSV,1,1,04*FF\r\n");
        let got = bodies(&s);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            checked_body(got[0].as_bytes()),
            Some(&b"GPTXT,01,01,02,ANTENNA OPEN"[..])
        );
        assert_eq!(checked_body(got[1].as_bytes()), None);
        // Malformed checksums.
        for bad in [
            &b"GPGGA"[..],
            b"GPGGA*",
            b"GPGGA*1",
            b"GPGGA*1G",
            b"GPGGA*123",
            b"",
        ] {
            assert_eq!(checked_body(bad), None, "{bad:?}");
        }
        // Lower-case hex is accepted ("GPZDA,9" sums to 0x5D).
        assert_eq!(checked_body(b"GPZDA,9*5d"), Some(&b"GPZDA,9"[..]));
        assert_eq!(checked_body(b"GPZDA,9*5D"), Some(&b"GPZDA,9"[..]));
        assert_eq!(checked_body(b"GPZDA,9*5E"), None);
        // An over-long line is dropped, and the next one still comes through.
        let mut s = b"$".to_vec();
        s.extend(core::iter::repeat_n(b'A', MAX_LINE + 5));
        s.extend(line("GPTXT,ok"));
        assert_eq!(bodies(&s), bodies(&line("GPTXT,ok")));
        assert_eq!(bodies(&s).len(), 1);
    }

    #[test]
    fn modules_are_named_from_their_replies() {
        let id = |s: &str| identify(s.as_bytes());
        assert_eq!(
            id("PMTK705,AXN_5.1.6_3333_18040300,0010,MTK,1.0"),
            Some("MediaTek (PMTK)")
        );
        assert_eq!(
            id("GPTXT,01,01,02,SW=URANUS5,V5.3.0.0"),
            Some("CASIC (L76K / AT6558 class)")
        );
        assert_eq!(id("PCAS06,..."), Some("CASIC (L76K / AT6558 class)"));
        assert_eq!(
            id("GNTXT,01,01,02,u-blox AG - www.u-blox.com"),
            Some("u-blox")
        );
        assert_eq!(id("GNTXT,01,01,02,PROTVER=34.10"), Some("u-blox"));
        assert_eq!(
            id("PQTMVERNO,LC86LIANR01A04S,2022/03/30,12:00:00"),
            Some("Quectel (PQTM)")
        );
        assert_eq!(id("PAIR021,AG3335"), Some("Airoha (PAIR)"));
        assert_eq!(id("GPTXT,01,01,01,ANTENNA OPEN"), None);
        assert_eq!(id("GNGGA,,,,,,0,00,,,M,,M,,"), None);
        assert_eq!(id(""), None);
    }

    #[test]
    fn the_probe_runs_at_boot_then_at_switch_ons_until_it_knows_the_speed() {
        assert_eq!(BAUDS[0], 38_400, "upstream MeshCore's speed first");
        assert_eq!(BAUDS, [38_400, 115_200, 9_600]);
        // No module: two probes at boot, the second miss is the one to log.
        let mut d = Detection::new();
        assert_eq!(d, Detection::default());
        assert!(d.probe_at_boot());
        assert!(!d.record(None), "the first miss is not the last");
        assert!(d.probe_at_boot());
        assert!(d.record(None), "the last miss logs");
        assert!(!d.probe_at_boot());
        assert_eq!((d.found(), d.baud()), (None, BAUDS[0]));
        // Every switch-on tries again; a miss there neither logs again nor overflows.
        for _ in 0..300 {
            assert!(d.probe_at_switch_on() && !d.probe_at_boot());
            assert!(!d.record(None));
        }
        // A late module is found at a switch-on: kept, no more probes.
        assert!(!d.record(Some(9_600)));
        assert!(!d.probe_at_switch_on() && !d.probe_at_boot());
        assert_eq!(d.baud(), 9_600);
        // Found at the second probe of the boot.
        let mut d = Detection::new();
        assert!(!d.record(None));
        assert!(!d.record(Some(115_200)));
        assert!(!d.probe_at_boot() && !d.probe_at_switch_on());
        assert_eq!((d.found(), d.baud()), (Some(115_200), 115_200));
        // Found at once.
        let mut d = Detection::new();
        d.record(Some(9_600));
        assert!(!d.probe_at_boot() && !d.probe_at_switch_on());
        assert_eq!(d.baud(), 9_600);
    }

    fn shown(body: &str) -> Option<String> {
        banner(body.as_bytes()).map(|b| b.to_string())
    }

    #[test]
    fn identification_sentences_are_logged_in_full() {
        for full in [
            "GPTXT,01,01,01,ANTENNA OK",
            "GNTXT,01,01,02,u-blox AG - www.u-blox.com",
            "PMTK705,AXN_5.1.6_3333_18040300,0010,MTK,1.0",
            "PMTK001,605,3",
            "PCAS06,0",
            "PQTMVERNO,LC86LIANR01A04S,2022/03/30,12:00:00",
            "PAIR021,AG3335,1",
        ] {
            assert_eq!(banner(full.as_bytes()), Some(Banner::Full(full.as_bytes())));
            assert_eq!(shown(full), Some(std::format!("${full}")));
        }
        // Standard sentences are not logged at all.
        for none in [
            "GNGGA,120005.00,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,",
            "GNRMC,1",
            "GP",
            "GPTXTX,1",
            "",
        ] {
            assert_eq!(banner(none.as_bytes()), None, "{none}");
        }
    }

    #[test]
    fn other_proprietary_sentences_show_only_their_id() {
        // Each carries a position (4807.038 N, 01131.000 E) that must never reach the log.
        for (body, id) in [
            (
                "PUBX,00,120005.00,4807.03800,N,01131.00000,E,545.4,G3,2.1,2.0,0.0,0.0,0.0,,1.0,1.0,0.8,8,0,0",
                "PUBX",
            ),
            (
                "PQTMPVT,1,120005.000,251126,3,08,48.1173,11.5167,545.4,46.9,0.0,0.0,0.0",
                "PQTMPVT",
            ),
            (
                "PSTI,030,120005.000,A,4807.038,N,01131.000,E,545.4,0.0,0.0,0.0,251126,A,,",
                "PSTI",
            ),
            ("PMTK705X,4807.038", "PMTK705X"),
            ("PQTMVERNO2,4807", "PQTMVERNO2"),
            // No comma: the id stops at the first other character, and at `ID_MAX`.
            ("PSTI.4807.038.N", "PSTI"),
            ("PABCDEFGHIJKLMNOP4807038", "PABCDEFGHIJK"),
        ] {
            let b = banner(body.as_bytes()).expect("a proprietary sentence");
            assert_eq!(b, Banner::Id(id.as_bytes()), "{body}");
            let s = b.to_string();
            assert_eq!(s, std::format!("${id},... (fields not logged)"));
            assert!(
                !s.contains("4807") && !s.contains("48.1") && !s.contains("01131"),
                "{s}"
            );
            assert_eq!(b.shown(), id.as_bytes());
            assert_eq!(std::format!("{b:?}"), s);
        }
    }

    #[test]
    fn the_ubx_version_reply_is_found_in_a_stream() {
        let mut u = UbxVersion::default();
        let mut s = b"$GNTXT,junk\r\n\xB5\xB5\x62\x0A".to_vec();
        // The real header after a false start, then the length (100 bytes) and the payload.
        s.extend([0xB5, 0x62, 0x0A, 0x04, 100, 0]);
        let mut sw = [0u8; 30];
        sw[..14].copy_from_slice(b"ROM SPG 5.10 (");
        s.extend(sw);
        s.extend([0u8; 10]);
        for &b in &s[..s.len() - 20] {
            u.feed(b);
            assert_eq!(u.version(), None);
        }
        for &b in &s[s.len() - 20..] {
            u.feed(b);
        }
        assert_eq!(u.version(), Some(&b"ROM SPG 5.10 ("[..]));
        // Nothing found in plain NMEA.
        let mut u = UbxVersion::default();
        for b in line("GNGGA,1") {
            u.feed(b);
        }
        assert_eq!(u.version(), None);
    }

    #[test]
    fn the_tally_counts_the_sky_without_a_position() {
        let mut t = SkyTally::default();
        assert_eq!(t.to_string(), "in view 0 (), no GGA, no RMC, 0 lines");
        for b in [
            "GPGSV,2,1,07,01,40,083,46,02,17,308,41,12,07,344,39,14,22,228,45",
            "GPGSV,2,2,07,15,10,010,,17,55,120,30,19,05,300,",
            "BDGSV,1,1,04,01,40,083,,02,17,308,,03,07,344,,04,22,228,",
            "GNGGA,120005.00,4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,",
            "GNRMC,120005.00,A,4807.038,N,01131.000,E,0,0,251126,,,A",
            "GNGSV,1,1,xx",
            "XX",
        ] {
            t.take(b.as_bytes());
        }
        assert_eq!(t.in_view(), 11);
        let s = t.to_string();
        assert_eq!(s, "in view 11 (GP 7, BD 4), GGA q1 sats 8, RMC A, 7 lines");
        assert!(!s.contains("4807") && !s.contains("0113"), "{s}");
        // No fix yet.
        let mut t = SkyTally::default();
        t.take(b"GPGGA,,,,,,0,00,99.99,,,,,,");
        t.take(b"GPRMC,,V,,,,,,,,,,N");
        assert_eq!(t.gga, Some((0, 0)));
        assert_eq!(t.rmc, Some(b'V'));
        assert_eq!(number(b"256"), None);
        assert_eq!(number(b"1234"), None);
        assert_eq!(number(b""), None);
        assert_eq!(number(b"07"), Some(7));
    }
}
