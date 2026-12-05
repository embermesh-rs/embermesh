//! Find-me core: the alert timer, the allow list and its file, command parsing, the remote reply
//! text and the finder's result with its trend. Pure: no clock, no I/O, no allocation.
//!
//! Input from the mesh (CLI lines, replies) and the `/find_acl` file is untrusted. Every parser
//! here is bounds-checked and never panics; anything malformed is refused.
//!
//! Distance claims: we report signal readings and a trend, never metres. The trend is computed
//! only when both legs are direct radio contact (zero hops), from RSSI (SNR saturates when
//! close).

use core::fmt::{self, Write};

use heapless::Vec;

/// Alert length of a bare `find me`.
pub const FIND_DEFAULT_SECS: u16 = 120;
/// Longest alert a command can ask for.
pub const FIND_MAX_SECS: u16 = 600;
/// Most contacts on the allow list.
pub const FIND_ALLOW_MAX: usize = 8;
/// Public-key bytes kept per allow-list entry.
pub const FIND_KEY_PREFIX: usize = 8;
/// First four bytes of `/find_acl`.
pub const FIND_FILE_MAGIC: [u8; 4] = *b"EMF1";
/// Largest `/find_acl`: magic, count, keys.
pub const FIND_FILE_MAX: usize = 4 + 1 + FIND_ALLOW_MAX * FIND_KEY_PREFIX;
/// How long the finder waits for a reply after sending.
pub const FIND_REPLY_WAIT_MS: u32 = 60_000;
/// RSSI change (dB) that counts as closer or farther.
pub const TREND_STEP_DB: i16 = 3;
/// Hop count that is not known.
pub const HOPS_UNKNOWN: u8 = 0xFF;
/// After the owner stops the alert on the device or with a local `find me stop`, a remote
/// start from an allow-listed contact is answered but does not sound for this long.
pub const FIND_OWNER_HOLD_MS: u32 = 300_000;
/// Shortest key prefix `deny` accepts, in bytes.
const DENY_MIN_PREFIX: usize = 4;

/// A find-me command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindCmd {
    /// Start (or extend) the alert for this many seconds.
    Start(u16),
    /// End the alert.
    Stop,
}

/// `find me <n>` with `n` outside 1-600 (or not a number).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindRangeError;

/// Parses a `find me` line. `find me` is 120 s, `find me <1-600>`, `find me stop`. `None` when
/// the line is not a find-me line at all; `Some(Err)` when it is but the argument is bad.
pub fn parse_find_me(line: &str) -> Option<Result<FindCmd, FindRangeError>> {
    let mut it = line.split_ascii_whitespace();
    if it.next()? != "find" || it.next()? != "me" {
        return None;
    }
    let arg = it.next();
    if it.next().is_some() {
        return Some(Err(FindRangeError));
    }
    Some(match arg {
        None => Ok(FindCmd::Start(FIND_DEFAULT_SECS)),
        Some("stop") => Ok(FindCmd::Stop),
        Some(n) => match parse_u16(n) {
            Some(s) if (1..=FIND_MAX_SECS).contains(&s) => Ok(FindCmd::Start(s)),
            _ => Err(FindRangeError),
        },
    })
}

/// Splits a CLI line into its `xx|` tag (echoed in front of the reply, as the CLI does) and the
/// command, after leading spaces.
pub fn split_tag(line: &str) -> (&str, &str) {
    let line = line.trim_start_matches(' ');
    if line.len() > 4 && line.as_bytes()[2] == b'|' {
        // Byte 2 is ASCII, so byte 3 starts a character.
        line.split_at(3)
    } else {
        ("", line)
    }
}

/// Digits only (no sign, no empty string), at most `u16::MAX`.
fn parse_u16(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// How one packet was heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxInfo {
    /// RSSI in dBm.
    pub rssi: i16,
    /// SNR in quarter dB.
    pub snr_q4: i8,
    /// Flood: the path hash count. Direct: this node's out-path hop count to the peer, or
    /// [`HOPS_UNKNOWN`].
    pub hops: u8,
}

/// Allow-list failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowError {
    /// The list holds [`FIND_ALLOW_MAX`] entries.
    Full,
    /// Nothing matches (or the prefix is too short).
    NotListed,
}

/// Warmer or colder since the previous reading from the same contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Trend {
    /// No earlier direct reading from this contact.
    First,
    /// Stronger by [`TREND_STEP_DB`] or more.
    Closer,
    /// Weaker by [`TREND_STEP_DB`] or more.
    Farther,
    /// Changed by less than the step.
    Steady,
    /// A leg went through a repeater (or the hop count is unknown): no trend.
    NotDirect,
}

impl Trend {
    fn as_str(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::Closer => "closer",
            Self::Farther => "farther",
            Self::Steady => "steady",
            Self::NotDirect => "n/a",
        }
    }
}

/// The finder's latest reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindResult {
    /// Key prefix of the lost node.
    pub key: [u8; FIND_KEY_PREFIX],
    /// The alert was on in the reply.
    pub on: bool,
    /// Seconds left in the alert, 0 when off.
    pub left_s: u16,
    /// The request as the lost node heard it.
    pub out: Option<RxInfo>,
    /// The reply as we heard it.
    pub back: RxInfo,
    /// When the reply arrived (the caller's ms clock).
    pub at_ms: u32,
    /// Trend against the previous reading.
    pub trend: Trend,
}

impl FindResult {
    /// All zero: the placeholder before the first reading.
    const EMPTY: Self = Self {
        key: [0; FIND_KEY_PREFIX],
        on: false,
        left_s: 0,
        out: None,
        back: RxInfo {
            rssi: 0,
            snr_q4: 0,
            hops: 0,
        },
        at_ms: 0,
        trend: Trend::First,
    };

    /// Mean RSSI of both legs, when both are direct radio contact (zero hops). A reading is
    /// `NotDirect` exactly when this is `None`.
    fn direct_mean(&self) -> Option<i16> {
        let out = self.out?;
        if out.hops != 0 || self.back.hops != 0 {
            return None;
        }
        // i32 sum cannot overflow; the mean of two i16 fits i16.
        Some(((i32::from(out.rssi) + i32::from(self.back.rssi)) / 2) as i16)
    }
}

/// Find-me state of a companion: alert, allow list, finder bookkeeping.
///
/// [`new`](Self::new) must be all zero bytes so the role holding it can sit in `.bss` (em-host's
/// `blank_zero` test checks it). So no field is an `Option` of an enum or a `bool`: its `None`
/// would be stored as a spare, non-zero value of that type. The `Option`s left wrap plain
/// integers and arrays, whose `None` is a zero tag.
#[derive(Clone, Debug)]
pub struct Find {
    until_ms: u32,
    allow: Vec<[u8; FIND_KEY_PREFIX], FIND_ALLOW_MAX>,
    dirty: bool,
    /// When the owner last stopped the alert (see [`FIND_OWNER_HOLD_MS`]).
    owner_stop: Option<u32>,
    awaiting: Option<([u8; 32], u32)>,
    /// The latest reading, valid when `has_last`.
    last: FindResult,
    has_last: bool,
}

impl Default for Find {
    fn default() -> Self {
        Self::new()
    }
}

impl Find {
    /// No alert, empty list, nothing pending.
    pub const fn new() -> Self {
        Self {
            until_ms: 0,
            allow: Vec::new(),
            dirty: false,
            owner_stop: None,
            awaiting: None,
            last: FindResult::EMPTY,
            has_last: false,
        }
    }

    /// Starts the alert for `secs` (clamped to 1-600), or extends it: the end is the later of
    /// the current one and `now_ms + secs`.
    pub fn start(&mut self, now_ms: u32, secs: u16) {
        let add = u32::from(secs.clamp(1, FIND_MAX_SECS)) * 1000;
        let new = now_ms.wrapping_add(add);
        if self.remaining_ms(now_ms) == 0 || (new.wrapping_sub(self.until_ms) as i32) > 0 {
            self.until_ms = new;
        }
        self.until_ms |= 1;
    }

    /// Ends the alert.
    pub fn stop(&mut self) {
        self.until_ms = 0;
    }

    /// The owner ended the alert (a press on the device, a local `find me stop`): for
    /// [`FIND_OWNER_HOLD_MS`] remote starts from allow-listed contacts do not sound.
    pub fn stop_by_owner(&mut self, now_ms: u32) {
        self.stop();
        self.owner_stop = Some(now_ms);
    }

    /// The owner started the alert: the hold after an earlier stop ends.
    pub fn start_by_owner(&mut self, now_ms: u32, secs: u16) {
        self.owner_stop = None;
        self.start(now_ms, secs);
    }

    /// Whether remote starts are held after an owner stop.
    pub fn owner_hold(&self, now_ms: u32) -> bool {
        self.owner_stop
            .is_some_and(|t| now_ms.wrapping_sub(t) < FIND_OWNER_HOLD_MS)
    }

    /// When the hold after an owner stop ends, if one is running.
    pub fn owner_hold_until(&self) -> Option<u32> {
        self.owner_stop.map(|t| t.wrapping_add(FIND_OWNER_HOLD_MS))
    }

    /// Clears an expired alert and an expired owner hold. Both times are only meaningful for a
    /// few minutes; call this each step so a stale value cannot come back when the u32 clock
    /// wraps (every 49.7 days).
    pub fn expire(&mut self, now_ms: u32) {
        if self.remaining_ms(now_ms) == 0 {
            self.until_ms = 0;
        }
        if !self.owner_hold(now_ms) {
            self.owner_stop = None;
        }
    }

    /// When the alert ends, on the caller's ms clock (bit 0 set); 0 when there is none.
    pub const fn until_ms(&self) -> u32 {
        self.until_ms
    }

    fn remaining_ms(&self, now_ms: u32) -> u32 {
        if self.until_ms == 0 {
            return 0;
        }
        let left = self.until_ms.wrapping_sub(now_ms);
        if left == 0 || left > u32::from(FIND_MAX_SECS) * 1000 + 1 {
            0
        } else {
            left
        }
    }

    /// Whole seconds left, rounded up; 0 when off or over.
    pub fn left_s(&self, now_ms: u32) -> u16 {
        // Bit 0 of the end time is forced set, which can add 1 ms: drop it before rounding up.
        // At most 600_000 ms, so the quotient fits u16.
        self.remaining_ms(now_ms).saturating_sub(1).div_ceil(1000) as u16
    }

    /// Is this contact on the allow list?
    pub fn is_allowed(&self, key: &[u8; 32]) -> bool {
        self.allow.iter().any(|k| k[..] == key[..FIND_KEY_PREFIX])
    }

    /// Adds a contact (already listed is `Ok`).
    pub fn allow(&mut self, key: &[u8; 32]) -> Result<(), AllowError> {
        if self.is_allowed(key) {
            return Ok(());
        }
        let mut p = [0u8; FIND_KEY_PREFIX];
        p.copy_from_slice(&key[..FIND_KEY_PREFIX]);
        self.allow.push(p).map_err(|_| AllowError::Full)?;
        self.dirty = true;
        Ok(())
    }

    /// Removes every entry that starts with `prefix` (at least 4 bytes; bytes past 8 must
    /// match nothing further and are ignored).
    pub fn deny(&mut self, prefix: &[u8]) -> Result<(), AllowError> {
        if prefix.len() < DENY_MIN_PREFIX {
            return Err(AllowError::NotListed);
        }
        let p = &prefix[..prefix.len().min(FIND_KEY_PREFIX)];
        let before = self.allow.len();
        self.allow.retain(|k| !k.starts_with(p));
        if self.allow.len() == before {
            return Err(AllowError::NotListed);
        }
        self.dirty = true;
        Ok(())
    }

    /// Empties the list.
    pub fn deny_all(&mut self) {
        if !self.allow.is_empty() {
            self.allow.clear();
            self.dirty = true;
        }
    }

    /// The listed key prefixes.
    pub fn allowed(&self) -> &[[u8; FIND_KEY_PREFIX]] {
        &self.allow
    }

    /// True once after the list changed (the caller then saves `/find_acl`).
    pub fn take_dirty(&mut self) -> bool {
        core::mem::take(&mut self.dirty)
    }

    /// Writes the `/find_acl` image; returns its length.
    pub fn encode_file(&self, out: &mut [u8; FIND_FILE_MAX]) -> usize {
        out[..4].copy_from_slice(&FIND_FILE_MAGIC);
        // At most FIND_ALLOW_MAX (8), so the cast is exact.
        out[4] = self.allow.len() as u8;
        let mut n = 5;
        for k in &self.allow {
            out[n..n + FIND_KEY_PREFIX].copy_from_slice(k);
            n += FIND_KEY_PREFIX;
        }
        n
    }

    /// Loads a `/find_acl` image. On a bad magic, count or length the list is left empty
    /// (remote finding off) and this returns false. Duplicates are dropped.
    pub fn load_file(&mut self, data: &[u8]) -> bool {
        self.allow.clear();
        self.dirty = false;
        let Some((head, rest)) = data.split_first_chunk::<4>() else {
            return false;
        };
        let Some((&count, keys)) = rest.split_first() else {
            return false;
        };
        let count = usize::from(count);
        if *head != FIND_FILE_MAGIC
            || count > FIND_ALLOW_MAX
            || keys.len() != count * FIND_KEY_PREFIX
        {
            return false;
        }
        for k in keys.as_chunks::<FIND_KEY_PREFIX>().0 {
            if !self.allow.contains(k) {
                // Cannot fail: at most `count` <= capacity entries are pushed.
                let _ = self.allow.push(*k);
            }
        }
        true
    }

    /// Lost side: applies a remote command and writes the reply text:
    /// `> on left=<s>s rssi=<dBm> snr=<x.xx> hops=<n|?>` or `> off rssi=... snr=... hops=...`.
    /// `admin` is a contact with the remote-CLI flag; any other sender's start is answered but
    /// ignored during the hold after an owner stop (see [`FIND_OWNER_HOLD_MS`]).
    pub fn remote(
        &mut self,
        now_ms: u32,
        cmd: FindCmd,
        rx: RxInfo,
        admin: bool,
        out: &mut dyn Write,
    ) {
        match cmd {
            FindCmd::Start(_) if !admin && self.owner_hold(now_ms) => {}
            FindCmd::Start(s) => self.start(now_ms, s),
            FindCmd::Stop => self.stop(),
        }
        let _ = self.write_remote_reply(now_ms, rx, out);
    }

    fn write_remote_reply(&self, now_ms: u32, rx: RxInfo, out: &mut dyn Write) -> fmt::Result {
        let left = self.left_s(now_ms);
        if left > 0 {
            write!(out, "> on left={left}s ")?;
        } else {
            out.write_str("> off ")?;
        }
        write!(out, "rssi={} snr=", rx.rssi)?;
        write_snr(out, rx.snr_q4)?;
        out.write_str(" hops=")?;
        write_hops(out, rx.hops)
    }

    /// Reply to a local `find me ...`: `> on left=<s>s` or `> off`.
    pub fn write_local_reply(&self, now_ms: u32, out: &mut dyn Write) -> fmt::Result {
        match self.left_s(now_ms) {
            0 => out.write_str("> off"),
            s => write!(out, "> on left={s}s"),
        }
    }

    /// `get find`: `> off allow=<n>` or `> on left=<s>s allow=<n>`.
    pub fn write_status(&self, now_ms: u32, out: &mut dyn Write) -> fmt::Result {
        match self.left_s(now_ms) {
            0 => write!(out, "> off allow={}", self.allow.len()),
            s => write!(out, "> on left={s}s allow={}", self.allow.len()),
        }
    }

    /// `get find.last`: `> none` or `> <name> on|off left=<s>s out=<rssi>/<snr|?>
    /// back=<rssi>/<snr> hops=<n|?>/<n|?> trend=<...> age=<s>s`. `name` is the contact's
    /// name, or its hex prefix when it is not a contact any more.
    pub fn write_last(
        &self,
        now_ms: u32,
        name: &dyn fmt::Display,
        out: &mut dyn Write,
    ) -> fmt::Result {
        let Some(r) = self.last() else {
            return out.write_str("> none");
        };
        write!(
            out,
            "> {name} {} left={}s out=",
            if r.on { "on" } else { "off" },
            r.left_s
        )?;
        match r.out {
            Some(o) => {
                write!(out, "{}/", o.rssi)?;
                write_snr(out, o.snr_q4)?;
            }
            None => out.write_str("?/?")?,
        }
        write!(out, " back={}/", r.back.rssi)?;
        write_snr(out, r.back.snr_q4)?;
        out.write_str(" hops=")?;
        match r.out {
            Some(o) => write_hops(out, o.hops)?,
            None => out.write_char('?')?,
        }
        out.write_char('/')?;
        write_hops(out, r.back.hops)?;
        let age = now_ms.wrapping_sub(r.at_ms) / 1000;
        write!(out, " trend={} age={age}s", r.trend.as_str())
    }

    /// Finder side: a `find me` command went to `target` at `now_ms`; wait for its reply.
    pub fn note_sent(&mut self, target: &[u8; 32], now_ms: u32) {
        self.awaiting = Some((*target, now_ms));
    }

    /// A CLI-data DM arrived. True if it was the awaited find reply (recorded in
    /// [`last`](Self::last)). The caller still queues the DM to the app.
    pub fn on_cli_data(
        &mut self,
        now_ms: u32,
        sender: &[u8; 32],
        text: &[u8],
        back: RxInfo,
    ) -> bool {
        let Some((target, sent)) = self.awaiting else {
            return false;
        };
        if target != *sender || now_ms.wrapping_sub(sent) > FIND_REPLY_WAIT_MS {
            return false;
        }
        let Some((on, left_s, out)) = parse_reply(text) else {
            return false;
        };
        self.awaiting = None;
        let mut key = [0u8; FIND_KEY_PREFIX];
        key.copy_from_slice(&sender[..FIND_KEY_PREFIX]);
        let mut res = FindResult {
            key,
            on,
            left_s,
            out: Some(out),
            back,
            at_ms: now_ms,
            trend: Trend::NotDirect,
        };
        if let Some(mean) = res.direct_mean() {
            res.trend = match self
                .last()
                .filter(|l| l.key == key)
                .and_then(FindResult::direct_mean)
            {
                None => Trend::First,
                Some(prev) if i32::from(mean) - i32::from(prev) >= i32::from(TREND_STEP_DB) => {
                    Trend::Closer
                }
                Some(prev) if i32::from(prev) - i32::from(mean) >= i32::from(TREND_STEP_DB) => {
                    Trend::Farther
                }
                Some(_) => Trend::Steady,
            };
        }
        self.last = res;
        self.has_last = true;
        true
    }

    /// The finder's latest reading.
    pub fn last(&self) -> Option<&FindResult> {
        self.has_last.then_some(&self.last)
    }
}

fn write_hops(out: &mut dyn Write, hops: u8) -> fmt::Result {
    if hops == HOPS_UNKNOWN {
        out.write_char('?')
    } else {
        write!(out, "{hops}")
    }
}

/// SNR as `x.xx` from quarter dB, in integers.
fn write_snr(out: &mut dyn Write, q4: i8) -> fmt::Result {
    let a = i16::from(q4).unsigned_abs();
    let sign = if q4 < 0 { "-" } else { "" };
    write!(out, "{sign}{}.{:02}", a / 4, (a % 4) * 25)
}

/// `x.xx` back to quarter dB (rounded to the nearest quarter).
fn parse_snr_q4(s: &str) -> Option<i8> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, s),
    };
    let (int, frac) = body.split_once('.')?;
    if frac.len() != 2 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let int = parse_u16(int)?;
    let frac: u32 = frac.parse().ok()?;
    let q4 = (u32::from(int) * 100 + frac + 12) / 25;
    let q4 = i16::try_from(q4).ok()?;
    i8::try_from(if neg { -q4 } else { q4 }).ok()
}

/// Parses `> on left=<s>s rssi=<n> snr=<x.xx> hops=<n|?>` or the `> off` form.
fn parse_reply(text: &[u8]) -> Option<(bool, u16, RxInfo)> {
    let text = core::str::from_utf8(text).ok()?;
    let mut it = text.trim_end_matches(['\0', '\r', '\n', ' ']).split(' ');
    if it.next()? != ">" {
        return None;
    }
    let (on, left_s) = match it.next()? {
        "on" => {
            let l = it.next()?.strip_prefix("left=")?.strip_suffix('s')?;
            (true, parse_u16(l)?)
        }
        "off" => (false, 0),
        _ => return None,
    };
    let rssi = it.next()?.strip_prefix("rssi=")?.parse::<i16>().ok()?;
    let snr_q4 = parse_snr_q4(it.next()?.strip_prefix("snr=")?)?;
    let h = it.next()?.strip_prefix("hops=")?;
    let hops = if h == "?" {
        HOPS_UNKNOWN
    } else {
        u8::try_from(parse_u16(h)?).ok()?
    };
    if it.next().is_some() {
        return None;
    }
    Some((on, left_s, RxInfo { rssi, snr_q4, hops }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use heapless::String;

    const KEY_A: [u8; 32] = [0xA1; 32];
    const KEY_B: [u8; 32] = [0xB2; 32];

    fn rx(rssi: i16, snr_q4: i8, hops: u8) -> RxInfo {
        RxInfo { rssi, snr_q4, hops }
    }

    fn reply(f: &Find, now: u32, cmd: FindCmd, r: RxInfo) -> String<96> {
        let mut f2 = f.clone();
        let mut s = String::new();
        f2.remote(now, cmd, r, false, &mut s);
        s
    }

    #[test]
    fn parse_forms() {
        use FindCmd::*;
        assert_eq!(parse_find_me("find me"), Some(Ok(Start(120))));
        assert_eq!(parse_find_me("  find   me  "), Some(Ok(Start(120))));
        assert_eq!(parse_find_me("find me 30\r\n"), Some(Ok(Start(30))));
        assert_eq!(parse_find_me("find me 1"), Some(Ok(Start(1))));
        assert_eq!(parse_find_me("find me 600"), Some(Ok(Start(600))));
        assert_eq!(parse_find_me("find me stop"), Some(Ok(Stop)));
        for bad in [
            "find me 0",
            "find me 601",
            "find me -5",
            "find me +5",
            "find me 99999999999",
            "find me x",
            "find me 5 6",
            "find me stop 5",
            "find me 1e2",
        ] {
            assert_eq!(parse_find_me(bad), Some(Err(FindRangeError)), "{bad}");
        }
        for no in [
            "",
            "find",
            "find mex",
            "find beep Bob",
            "get find",
            "FIND ME",
            "findme",
        ] {
            assert_eq!(parse_find_me(no), None, "{no}");
        }
    }

    #[test]
    fn start_extend_stop() {
        let mut f = Find::new();
        assert_eq!(f.until_ms(), 0);
        assert_eq!(f.left_s(5), 0);
        f.start(1000, 10);
        assert_eq!(f.until_ms(), 11_001);
        assert_eq!(f.left_s(1000), 10);
        assert_eq!(f.left_s(10_500), 1, "rounds up");
        assert_eq!(f.left_s(11_001), 0);
        // A shorter start does not shorten; a longer one extends.
        f.start(2000, 5);
        assert_eq!(f.until_ms(), 11_001);
        f.start(2000, 60);
        assert_eq!(f.until_ms(), 62_001);
        f.stop();
        assert_eq!(f.until_ms(), 0);
        assert_eq!(f.left_s(2000), 0);
        // Out-of-range seconds are clamped.
        f.start(0, 0);
        assert_eq!(f.left_s(0), 1);
        f.start(0, 60_000);
        assert_eq!(f.left_s(0), FIND_MAX_SECS);
    }

    #[test]
    fn start_wraps_the_clock() {
        let mut f = Find::new();
        let now = u32::MAX - 2000;
        f.start(now, 10);
        assert_eq!(f.until_ms() & 1, 1);
        assert_eq!(f.left_s(now), 10);
        assert_eq!(f.left_s(now.wrapping_add(9_000)), 1);
        assert_eq!(f.left_s(now.wrapping_add(11_000)), 0);
        f.start(now.wrapping_add(1000), 60);
        assert_eq!(f.left_s(now.wrapping_add(1000)), 60);
        // An expired value does not extend into a new alert.
        let mut g = Find::new();
        g.start(100, 5);
        g.start(1_000_000, 5);
        assert_eq!(g.left_s(1_000_000), 5);
    }

    #[test]
    fn expired_value_does_not_revive() {
        let mut f = Find::new();
        f.start(1000, 10);
        let later = 1000 + 20_000;
        f.expire(later);
        assert_eq!(f.until_ms(), 0);
        // Without expire(), a stale end time reads as off once it is more than 600 s away, but
        // it would read as on again when the clock wraps back to it: hence expire() each step.
        let mut g = Find::new();
        g.start(1000, 10);
        assert_eq!(g.left_s(1000u32.wrapping_add(1 << 31)), 0);
        // 2^32 ms later the clock reads 1000 again.
        assert_eq!(g.left_s(1000), 10, "the wrap would revive it");
    }

    #[test]
    fn allow_list() {
        let mut f = Find::new();
        assert!(!f.is_allowed(&KEY_A));
        assert_eq!(f.allow(&KEY_A), Ok(()));
        assert!(f.take_dirty());
        assert!(!f.take_dirty());
        assert_eq!(f.allow(&KEY_A), Ok(()), "duplicate");
        assert!(!f.take_dirty(), "duplicate is not a change");
        assert_eq!(f.allowed().len(), 1);
        assert!(f.is_allowed(&KEY_A));
        assert!(!f.is_allowed(&KEY_B));
        // Only the first 8 bytes count.
        let mut a2 = KEY_A;
        a2[20] = 0;
        assert!(f.is_allowed(&a2));
        a2[7] = 0;
        assert!(!f.is_allowed(&a2));

        for i in 1..FIND_ALLOW_MAX as u8 {
            assert_eq!(f.allow(&[i; 32]), Ok(()));
        }
        assert_eq!(f.allow(&[0xEE; 32]), Err(AllowError::Full));
        assert_eq!(f.allowed().len(), FIND_ALLOW_MAX);
        assert_eq!(f.allow(&KEY_A), Ok(()), "listed stays Ok when full");
    }

    #[test]
    fn deny_by_prefix() {
        let mut f = Find::new();
        f.allow(&KEY_A).unwrap();
        f.allow(&KEY_B).unwrap();
        f.take_dirty();
        assert_eq!(f.deny(&[0xA1; 3]), Err(AllowError::NotListed), "too short");
        assert_eq!(f.deny(&[]), Err(AllowError::NotListed));
        assert_eq!(f.deny(&[0xCC; 4]), Err(AllowError::NotListed));
        assert!(!f.take_dirty());
        assert_eq!(f.deny(&[0xA1; 4]), Ok(()));
        assert!(f.take_dirty());
        assert!(!f.is_allowed(&KEY_A));
        assert!(f.is_allowed(&KEY_B));
        // A full 32-byte key works too.
        assert_eq!(f.deny(&KEY_B), Ok(()));
        assert!(f.allowed().is_empty());
        f.allow(&KEY_A).unwrap();
        f.allow(&KEY_B).unwrap();
        f.take_dirty();
        f.deny_all();
        assert!(f.allowed().is_empty());
        assert!(f.take_dirty());
        f.deny_all();
        assert!(!f.take_dirty());
    }

    #[test]
    fn file_round_trip() {
        let mut f = Find::new();
        let mut buf = [0u8; FIND_FILE_MAX];
        assert_eq!(f.encode_file(&mut buf), 5);
        assert_eq!(&buf[..5], b"EMF1\0");
        f.allow(&KEY_A).unwrap();
        f.allow(&KEY_B).unwrap();
        let n = f.encode_file(&mut buf);
        assert_eq!(n, 5 + 16);
        let mut g = Find::new();
        assert!(g.load_file(&buf[..n]));
        assert_eq!(g.allowed(), f.allowed());
        assert!(!g.take_dirty());
        for i in 2..FIND_ALLOW_MAX as u8 {
            f.allow(&[i; 32]).unwrap();
        }
        assert_eq!(f.encode_file(&mut buf), FIND_FILE_MAX);
        assert!(g.load_file(&buf));
        assert_eq!(g.allowed().len(), FIND_ALLOW_MAX);
    }

    #[test]
    fn corrupt_file_fails_closed() {
        let mut f = Find::new();
        f.allow(&KEY_A).unwrap();
        let mut buf = [0u8; FIND_FILE_MAX];
        let n = f.encode_file(&mut buf);
        let good = &buf[..n];
        let mut bad_magic = good.to_vec();
        bad_magic[0] = b'X';
        let mut too_many = good.to_vec();
        too_many[4] = 9;
        let mut count_zero_with_keys = good.to_vec();
        count_zero_with_keys[4] = 0;
        let mut dup = good.to_vec();
        dup[4] = 2;
        dup.extend_from_slice(&good[5..]);
        for bad in [
            &bad_magic[..],
            &too_many,
            &count_zero_with_keys,
            &good[..n - 1],
            &good[..4],
            &good[..3],
            &[][..],
            &[0xFF; 200][..],
        ] {
            let mut g = Find::new();
            g.allow(&KEY_B).unwrap();
            assert!(!g.load_file(bad));
            assert!(g.allowed().is_empty(), "left empty");
            assert!(!g.take_dirty());
        }
        let mut g = Find::new();
        assert!(g.load_file(&dup));
        assert_eq!(g.allowed().len(), 1, "duplicates dropped");
    }

    #[test]
    fn remote_reply_text() {
        let mut f = Find::new();
        let s = reply(&f, 1000, FindCmd::Start(30), rx(-92, 22, 0));
        assert_eq!(s, "> on left=30s rssi=-92 snr=5.50 hops=0");
        assert_eq!(
            reply(&f, 1000, FindCmd::Start(5), rx(-100, -6, HOPS_UNKNOWN)),
            "> on left=5s rssi=-100 snr=-1.50 hops=?"
        );
        f.start(1000, 30);
        assert_eq!(
            reply(&f, 1000, FindCmd::Stop, rx(-60, 0, 2)),
            "> off rssi=-60 snr=0.00 hops=2"
        );
        assert_eq!(
            reply(&f, 1000, FindCmd::Stop, rx(-60, -1, 1)),
            "> off rssi=-60 snr=-0.25 hops=1"
        );
        assert_eq!(
            reply(&f, 1000, FindCmd::Stop, rx(-60, i8::MIN, 1)),
            "> off rssi=-60 snr=-32.00 hops=1"
        );
        assert_eq!(
            reply(&f, 1000, FindCmd::Stop, rx(-60, i8::MAX, 1)),
            "> off rssi=-60 snr=31.75 hops=1"
        );
        let mut g = Find::new();
        let mut out: String<96> = String::new();
        g.remote(0, FindCmd::Start(7), rx(-1, 1, 0), false, &mut out);
        assert_eq!(g.left_s(0), 7);
        out.clear();
        g.remote(0, FindCmd::Stop, rx(-1, 1, 0), false, &mut out);
        assert_eq!(g.until_ms(), 0);
    }

    #[test]
    fn status_and_local_text() {
        let mut f = Find::new();
        let mut s: String<64> = String::new();
        f.write_local_reply(0, &mut s).unwrap();
        assert_eq!(s, "> off");
        s.clear();
        f.write_status(0, &mut s).unwrap();
        assert_eq!(s, "> off allow=0");
        f.allow(&KEY_A).unwrap();
        f.start(0, 45);
        s.clear();
        f.write_status(0, &mut s).unwrap();
        assert_eq!(s, "> on left=45s allow=1");
        s.clear();
        f.write_local_reply(0, &mut s).unwrap();
        assert_eq!(s, "> on left=45s");
    }

    fn finder_with_reply(text: &str, back: RxInfo, now: u32) -> (Find, bool) {
        let mut f = Find::new();
        f.note_sent(&KEY_A, 1000);
        let ok = f.on_cli_data(now, &KEY_A, text.as_bytes(), back);
        (f, ok)
    }

    #[test]
    fn cli_data_accepts_the_reply() {
        let (f, ok) = finder_with_reply(
            "> on left=118s rssi=-92 snr=5.50 hops=0",
            rx(-88, 12, 0),
            5000,
        );
        assert!(ok);
        let r = f.last().unwrap();
        assert_eq!(r.key, [0xA1; 8]);
        assert!(r.on);
        assert_eq!(r.left_s, 118);
        assert_eq!(r.out, Some(rx(-92, 22, 0)));
        assert_eq!(r.back, rx(-88, 12, 0));
        assert_eq!(r.at_ms, 5000);
        assert_eq!(r.trend, Trend::First);
        let mut s: String<160> = String::new();
        f.write_last(8000, &"Bob", &mut s).unwrap();
        assert_eq!(
            s,
            "> Bob on left=118s out=-92/5.50 back=-88/3.00 hops=0/0 trend=first age=3s"
        );

        let (f, ok) = finder_with_reply("> off rssi=-70 snr=-1.25 hops=?\0", rx(-71, -3, 2), 2000);
        assert!(ok);
        let mut s: String<160> = String::new();
        f.write_last(2000, &"Bob", &mut s).unwrap();
        assert_eq!(
            s,
            "> Bob off left=0s out=-70/-1.25 back=-71/-0.75 hops=?/2 trend=n/a age=0s"
        );
    }

    #[test]
    fn cli_data_rejects_the_wrong_things() {
        let good = "> on left=1s rssi=-9 snr=0.00 hops=0";
        // Not waiting.
        let mut f = Find::new();
        assert!(!f.on_cli_data(0, &KEY_A, good.as_bytes(), rx(0, 0, 0)));
        assert!(f.last().is_none());
        // Wrong sender.
        let mut f = Find::new();
        f.note_sent(&KEY_A, 1000);
        assert!(!f.on_cli_data(1100, &KEY_B, good.as_bytes(), rx(0, 0, 0)));
        // Expired (and the boundary is still in time).
        assert!(!f.on_cli_data(
            1000 + FIND_REPLY_WAIT_MS + 1,
            &KEY_A,
            good.as_bytes(),
            rx(0, 0, 0)
        ));
        assert!(f.on_cli_data(
            1000 + FIND_REPLY_WAIT_MS,
            &KEY_A,
            good.as_bytes(),
            rx(0, 0, 0)
        ));
        // Accepted once only.
        assert!(!f.on_cli_data(1000, &KEY_A, good.as_bytes(), rx(0, 0, 0)));
        // Garbage leaves the wait in place.
        let mut f = Find::new();
        f.note_sent(&KEY_A, 0);
        for g in [
            &b""[..],
            b">",
            b"> on",
            b"> on left=5s",
            b"> on left=s rssi=1 snr=0.00 hops=0",
            b"> on left=5 rssi=1 snr=0.00 hops=0",
            b"> off rssi=x snr=0.00 hops=0",
            b"> off rssi=1 snr=0.0 hops=0",
            b"> off rssi=1 snr=0.00 hops=300",
            b"> off rssi=1 snr=0.00 hops=0 extra",
            b"> off rssi=99999 snr=0.00 hops=0",
            b"> off rssi=1 snr=999.00 hops=0",
            b"> maybe rssi=1 snr=0.00 hops=0",
            b"> off  rssi=1 snr=0.00 hops=0",
            b"> off rssi=1 snr=0.0a hops=0",
            &[0xFF, 0xFE, b'>'],
            b"OK",
            b"find me",
        ] {
            assert!(
                !f.on_cli_data(10, &KEY_A, g, rx(0, 0, 0)),
                "{:?}",
                String::<64>::try_from(core::str::from_utf8(g).unwrap_or("?")).ok()
            );
        }
        assert!(f.last().is_none());
        assert!(f.on_cli_data(10, &KEY_A, good.as_bytes(), rx(0, 0, 0)));
    }

    #[test]
    fn snr_text_round_trips() {
        for q in i8::MIN..=i8::MAX {
            let mut s: String<16> = String::new();
            write_snr(&mut s, q).unwrap();
            assert_eq!(parse_snr_q4(&s), Some(q), "{s}");
        }
    }

    fn feed(f: &mut Find, now: u32, out_rssi: i16, back_rssi: i16, hops: (u8, u8)) -> Trend {
        let t = alloc_text(out_rssi, hops.0);
        f.note_sent(&KEY_A, now);
        assert!(f.on_cli_data(now + 10, &KEY_A, t.as_bytes(), rx(back_rssi, 8, hops.1)));
        f.last().unwrap().trend
    }

    fn alloc_text(rssi: i16, hops: u8) -> String<64> {
        let mut s = String::new();
        write!(s, "> on left=60s rssi={rssi} snr=2.00 hops={hops}").unwrap();
        s
    }

    #[test]
    fn trend_rules() {
        let mut f = Find::new();
        assert_eq!(feed(&mut f, 0, -90, -90, (0, 0)), Trend::First);
        assert_eq!(feed(&mut f, 100, -90, -90, (0, 0)), Trend::Steady);
        // Mean moves from -90 to -87: exactly the step.
        assert_eq!(feed(&mut f, 200, -87, -87, (0, 0)), Trend::Closer);
        assert_eq!(
            feed(&mut f, 300, -86, -87, (0, 0)),
            Trend::Steady,
            "-87 -> -86 (mean)"
        );
        assert_eq!(feed(&mut f, 400, -90, -90, (0, 0)), Trend::Farther);
        // Mean of both legs, not just one.
        assert_eq!(feed(&mut f, 500, -80, -100, (0, 0)), Trend::Steady);
        // Through a repeater on either leg: n/a, and the baseline restarts.
        assert_eq!(feed(&mut f, 600, -50, -50, (1, 0)), Trend::NotDirect);
        assert_eq!(feed(&mut f, 700, -50, -50, (0, 2)), Trend::NotDirect);
        assert_eq!(
            feed(&mut f, 800, -50, -50, (HOPS_UNKNOWN, 0)),
            Trend::NotDirect
        );
        assert_eq!(
            feed(&mut f, 900, -50, -50, (0, HOPS_UNKNOWN)),
            Trend::NotDirect
        );
        assert_eq!(feed(&mut f, 1000, -50, -50, (0, 0)), Trend::First);
        assert_eq!(feed(&mut f, 1100, -60, -60, (0, 0)), Trend::Farther);
        // Extremes do not overflow.
        assert_eq!(
            feed(&mut f, 1200, i16::MAX, i16::MAX, (0, 0)),
            Trend::Closer
        );
        assert_eq!(
            feed(&mut f, 1300, i16::MIN, i16::MIN, (0, 0)),
            Trend::Farther
        );
    }

    #[test]
    fn trend_is_per_contact() {
        let mut f = Find::new();
        assert_eq!(feed(&mut f, 0, -90, -90, (0, 0)), Trend::First);
        f.note_sent(&KEY_B, 100);
        let t = alloc_text(-60, 0);
        assert!(f.on_cli_data(110, &KEY_B, t.as_bytes(), rx(-60, 0, 0)));
        assert_eq!(
            f.last().unwrap().trend,
            Trend::First,
            "new contact, no baseline"
        );
        assert_eq!(f.last().unwrap().key, [0xB2; 8]);
    }

    // Fuzz-style: random and mutated input must never panic.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn untrusted_input_never_panics() {
        const PIECES: &[&str] = &[
            "> ",
            "on",
            "off",
            " left=",
            "s",
            " rssi=",
            " snr=",
            " hops=",
            "-",
            "?",
            ".",
            "0",
            "9",
            "99999999999",
            "255",
            "find",
            " me",
            " stop",
            " ",
            "\0",
            "\r\n",
            "=",
            "é",
            "-32768",
            "32768",
            "1.25",
            "-0.00",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut f = Find::new();
        f.allow(&KEY_A).unwrap();
        f.note_sent(&KEY_A, 0);
        for _ in 0..20_000 {
            // Token soup.
            let mut text: std::string::String = std::string::String::new();
            for _ in 0..(rng.next() % 12) {
                text.push_str(PIECES[(rng.next() % PIECES.len() as u64) as usize]);
            }
            let _ = parse_find_me(&text);
            f.note_sent(&KEY_A, 0);
            let _ = f.on_cli_data(1, &KEY_A, text.as_bytes(), rx(0, 0, 0));
            // Raw bytes, including invalid UTF-8, and a mutated valid reply.
            let n = (rng.next() % 90) as usize;
            let mut raw: std::vec::Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            f.note_sent(&KEY_A, 0);
            let _ = f.on_cli_data(1, &KEY_A, &raw, rx(0, 0, 0));
            let mut v = b"> on left=60s rssi=-92 snr=5.50 hops=0".to_vec();
            let i = (rng.next() % v.len() as u64) as usize;
            v[i] = rng.next() as u8;
            v.truncate((rng.next() % (v.len() as u64 + 1)) as usize);
            f.note_sent(&KEY_A, 0);
            let _ = f.on_cli_data(1, &KEY_A, &v, rx(0, 0, 0));
            if let Ok(s) = core::str::from_utf8(&v) {
                let _ = parse_find_me(s);
            }
            // The file loader and deny take any bytes.
            let mut g = Find::new();
            if rng.next().is_multiple_of(2) && raw.len() >= 5 {
                raw[..4].copy_from_slice(&FIND_FILE_MAGIC);
                raw[4] %= 10;
            }
            let _ = g.load_file(&raw);
            assert!(g.allowed().len() <= FIND_ALLOW_MAX);
            let _ = g.deny(&raw);
            let mut buf = [0u8; FIND_FILE_MAX];
            let _ = g.encode_file(&mut buf);
        }
    }

    #[test]
    fn owner_stop_holds_remote_starts() {
        let r = rx(-70, 4, 0);
        let mut out: String<96> = String::new();
        let mut f = Find::new();
        f.start_by_owner(0, 60);
        f.stop_by_owner(1000);
        assert!(f.owner_hold(1000));
        assert_eq!(f.owner_hold_until(), Some(1000 + FIND_OWNER_HOLD_MS));
        // A listed contact's start is answered (off) but does not sound.
        f.remote(2000, FindCmd::Start(120), r, false, &mut out);
        assert_eq!(out, "> off rssi=-70 snr=1.00 hops=0");
        assert_eq!(f.until_ms(), 0);
        // An admin's start does.
        out.clear();
        f.remote(2000, FindCmd::Start(5), r, true, &mut out);
        assert_eq!(out, "> on left=5s rssi=-70 snr=1.00 hops=0");
        f.stop();
        // The hold ends after 300 s; expire() forgets it.
        let end = 1000 + FIND_OWNER_HOLD_MS;
        assert!(f.owner_hold(end - 1));
        assert!(!f.owner_hold(end));
        f.expire(end);
        assert_eq!(f.owner_hold_until(), None);
        out.clear();
        f.remote(end, FindCmd::Start(10), r, false, &mut out);
        assert_eq!(f.left_s(end), 10);
        // A local start ends the hold at once.
        f.stop_by_owner(end);
        f.start_by_owner(end + 1, 10);
        assert!(!f.owner_hold(end + 2));
        // Remote stops always work.
        f.remote(end + 3, FindCmd::Stop, r, false, &mut out);
        assert_eq!(f.until_ms(), 0);
        assert!(!f.owner_hold(end + 3), "a remote stop is not an owner stop");
        // The hold survives a clock wrap.
        let mut g = Find::new();
        g.stop_by_owner(u32::MAX - 10);
        assert!(g.owner_hold(5));
    }

    #[test]
    fn split_tag_forms() {
        assert_eq!(split_tag("ab|find me"), ("ab|", "find me"));
        assert_eq!(split_tag("  ab|get find"), ("ab|", "get find"));
        assert_eq!(split_tag("find me"), ("", "find me"));
        assert_eq!(split_tag("ab|xy"), ("ab|", "xy"));
        // As the CLI: a tag needs a command of two characters or more after it.
        assert_eq!(split_tag("ab|x"), ("", "ab|x"));
        assert_eq!(split_tag("ab|"), ("", "ab|"));
        assert_eq!(
            split_tag("\u{e9}|xx"),
            ("\u{e9}|", "xx"),
            "a two-byte character"
        );
        assert_eq!(
            split_tag("a\u{e9}|xx"),
            ("", "a\u{e9}|xx"),
            "byte 2 is not a bar"
        );
        assert_eq!(split_tag(""), ("", ""));
    }

    #[test]
    fn size_is_small() {
        std::println!("size_of::<Find>() = {}", core::mem::size_of::<Find>());
        assert!(core::mem::size_of::<Find>() <= 256);
    }
}
