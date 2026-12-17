//! Replay protection shared by the server roles: the lazy flush of the ACL timestamp sidecar and
//! the admin clock floor.

use meshcore::acl::ClientInfo;

use super::{is_due, read_u32};

/// The longest a changed client timestamp waits before the sidecar is written (10 minutes), to
/// keep flash wear low.
pub(crate) const TS_FLUSH_MS: u32 = 10 * 60 * 1000;

/// Whether client timestamps changed since the sidecar was last written, and when to write it.
/// All zero is "clean", so a role holding it can live in `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TsFlush {
    dirty: bool,
    due: Option<u32>,
}

impl TsFlush {
    /// Clean.
    pub(crate) const fn new() -> Self {
        Self {
            dirty: false,
            due: None,
        }
    }

    /// A client timestamp advanced at `now_ms`: dirty, and due [`TS_FLUSH_MS`] after the first
    /// change since the last write.
    pub(crate) fn note(&mut self, now_ms: u32) {
        self.dirty = true;
        self.due.get_or_insert(now_ms.wrapping_add(TS_FLUSH_MS));
    }

    /// Whether a write is wanted before a deliberate reboot or halt.
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether the flush is due now; the deadline is consumed (the next change re-arms it).
    pub(crate) fn take_due(&mut self, now_ms: u32) -> bool {
        if self.dirty && self.due.is_some_and(|t| is_due(now_ms, t)) {
            self.due = None;
            return true;
        }
        false
    }

    /// The flush deadline, for the role's wake-up.
    pub(crate) fn deadline(&self) -> Option<u32> {
        if self.dirty { self.due } else { None }
    }

    /// The sidecar was written.
    pub(crate) fn clear(&mut self) {
        *self = Self::new();
    }
}

/// How far ahead of the anchor plus uptime the clock may run before the floor stops following it
/// (crystal drift and rounding, in seconds).
const ANCHOR_SLACK_SECS: u32 = 600;

/// The wall clock as only a trusted source has set it: a manual or admin `time`, a companion
/// `clock sync`, GPS, or a retained clock that survived a warm reset. The mesh time sync never
/// moves it, so a neighbour cannot drag the floor forward and lock the admins out. All zero is
/// "no anchor", so a role holding it can live in `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClockAnchor {
    set: bool,
    secs: u32,
    /// Milliseconds since the anchor, counted past the wrap of the 32-bit clock.
    since_ms: u64,
    last_ms: u32,
}

impl ClockAnchor {
    /// No anchor.
    pub(crate) const fn new() -> Self {
        Self {
            set: false,
            secs: 0,
            since_ms: 0,
            last_ms: 0,
        }
    }

    /// Anchors to `rtc_now` (UNIX seconds) at `now_ms`.
    pub(crate) fn set(&mut self, rtc_now: u32, now_ms: u32) {
        *self = Self {
            set: true,
            secs: rtc_now,
            since_ms: 0,
            last_ms: now_ms,
        };
    }

    /// Anchors to `rtc_now` like [`set`](Self::set), unless `slewed`: the clock was set to an
    /// earlier time than it showed, so it slews back and never repeats a second. The anchor then
    /// does not move below the time it already projects, or the time the uplink signs with
    /// (the wall clock capped at this anchor plus the time since) would fall behind a timestamp
    /// already sent, and the nodes that heard it would refuse the next one as a replay.
    pub(crate) fn set_slewed(&mut self, rtc_now: u32, now_ms: u32, slewed: bool) {
        let keep = if slewed { self.projected(now_ms) } else { None };
        self.set(keep.map_or(rtc_now, |p| p.max(rtc_now)), now_ms);
    }

    /// Counts the time since the last call (call at least once per 49 days).
    pub(crate) fn tick(&mut self, now_ms: u32) {
        if self.set {
            self.since_ms += u64::from(now_ms.wrapping_sub(self.last_ms));
            self.last_ms = now_ms;
        }
    }

    /// The time now as a trusted source vouches for it: the wall clock, but no later than the
    /// anchor plus the time since. `None` with no anchor. What the uplink may sign with. A clock
    /// behind the projection re-anchors it (so call this on the signing anchor only; the admin
    /// replay floor's anchor is read with [`trusted_peek`](Self::trusted_peek)).
    pub(crate) fn trusted_now(&mut self, rtc_now: u32, now_ms: u32) -> Option<u32> {
        if !self.set {
            return None;
        }
        self.tick(now_ms);
        let up = u32::try_from(self.since_ms / 1000).unwrap_or(u32::MAX);
        let projected = self.secs.saturating_add(up);
        if rtc_now < projected {
            // The clock is behind the anchor (it slewed back to the true time, or was set
            // there): anchor to it, so the slack the anchor kept ahead of it shrinks to nothing
            // instead of standing as headroom for a clock pushed ahead later. The clock never
            // goes back, so the time returned never does either.
            let now = self.last_ms;
            self.set(rtc_now, now);
            return Some(rtc_now);
        }
        Some(projected)
    }

    /// Like [`trusted_now`](Self::trusted_now), but leaves the anchor where it is: the wall clock
    /// capped at the anchor plus the time since, for a caller whose anchor is the admin replay
    /// floor, which only a trusted source may move (a read must not lower or raise it).
    pub(crate) fn trusted_peek(&mut self, rtc_now: u32, now_ms: u32) -> Option<u32> {
        let projected = self.projected(now_ms)?;
        Some(rtc_now.min(projected))
    }

    /// The anchor plus the time since: where the anchored clock is now, whatever the wall
    /// clock says. `None` with no anchor.
    pub(crate) fn projected(&mut self, now_ms: u32) -> Option<u32> {
        if !self.set {
            return None;
        }
        self.tick(now_ms);
        let up = u32::try_from(self.since_ms / 1000).unwrap_or(u32::MAX);
        Some(self.secs.saturating_add(up))
    }

    /// The oldest admin timestamp accepted: `min(rtc_now, anchor + uptime + 600) - 3600`, or 0
    /// with no anchor (only the sidecar then protects against a replay).
    pub(crate) fn floor(&mut self, rtc_now: u32, now_ms: u32) -> u32 {
        if !self.set {
            return 0;
        }
        self.tick(now_ms);
        let up = u32::try_from(self.since_ms / 1000).unwrap_or(u32::MAX);
        let trusted = self
            .secs
            .saturating_add(up)
            .saturating_add(ANCHOR_SLACK_SECS);
        rtc_now
            .min(trusted)
            .saturating_sub(meshcore::acl::REPLAY_WINDOW_SECS)
    }
}

/// The last [`ReplyEchoGuard::SLOTS`] CLI replies a server sent, as a hash of each reply's
/// plaintext (timestamp, flags, text), so the same bytes coming back as a command are refused
/// (ZephCore `ReplyEchoGuard`). A reply is encrypted with the client's shared secret, which is
/// the same in both directions: someone on air can swap the two hash bytes and send it back, and
/// `password now: X` would run as a command. All zero is empty, so a role holding it can live in
/// `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReplyEchoGuard {
    hash: [u32; Self::SLOTS],
    next: u8,
}

impl ReplyEchoGuard {
    /// Replies remembered.
    pub(crate) const SLOTS: usize = 16;
    /// Size of [`to_bytes`](Self::to_bytes): the hashes, then the next slot.
    pub(crate) const BYTES: usize = Self::SLOTS * 4 + 1;

    /// Empty.
    pub(crate) const fn new() -> Self {
        Self {
            hash: [0; Self::SLOTS],
            next: 0,
        }
    }

    /// Remembers a reply's plaintext.
    pub(crate) fn note(&mut self, plain: &[u8]) {
        self.hash[usize::from(self.next)] = Self::fnv(plain);
        self.next = (self.next + 1) % Self::SLOTS as u8;
    }

    /// Whether `plain` hashes as one of the remembered replies.
    #[cfg(test)]
    pub(crate) fn matches(&self, plain: &[u8]) -> bool {
        self.contains_hash(Self::fnv(plain))
    }

    /// Whether `hash` (from [`hash_of`](Self::hash_of)) is one of the remembered replies.
    pub(crate) fn contains_hash(&self, hash: u32) -> bool {
        self.hash.contains(&hash)
    }

    /// The hash a reply is remembered by (never 0, which marks "none").
    pub(crate) fn hash_of(plain: &[u8]) -> u32 {
        Self::fnv(plain)
    }

    /// The state as it is saved with the ACL, so a reboot does not forget the replies.
    pub(crate) fn to_bytes(self) -> [u8; Self::BYTES] {
        let mut b = [0u8; Self::BYTES];
        for (d, h) in b.as_chunks_mut::<4>().0.iter_mut().zip(self.hash) {
            d.copy_from_slice(&h.to_le_bytes());
        }
        b[Self::BYTES - 1] = self.next;
        b
    }

    /// The state [`to_bytes`](Self::to_bytes) wrote; `None` for anything else.
    pub(crate) fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() != Self::BYTES || usize::from(b[Self::BYTES - 1]) >= Self::SLOTS {
            return None;
        }
        let mut g = Self::new();
        for (h, c) in g.hash.iter_mut().zip(b.as_chunks::<4>().0) {
            *h = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        }
        g.next = b[Self::BYTES - 1];
        Some(g)
    }

    /// FNV-1a, never zero (zero marks an empty slot).
    fn fnv(p: &[u8]) -> u32 {
        let h = p.iter().fold(0x811C_9DC5u32, |h, &b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
        h.max(1)
    }
}

/// The plaintext a reply echo is compared on: timestamp, flags byte and text up to its NUL
/// (`data` is at least 5 bytes).
pub(crate) fn echo_plain(data: &[u8]) -> &[u8] {
    let n = data.len().min(5);
    let text = data.get(5..).map_or(0, |t| meshcore::txt::c_str(t).len());
    &data[..n + text]
}

/// Whether `data` (a decrypted CLI text or request: timestamp, flags or request type, then
/// text) is one of this node's own CLI replies sent back: one the node-wide guard remembers, or
/// one of `client`'s reply marks (timestamp and hash both match, so a real command that happens
/// to carry a reply's timestamp still runs). `data` shorter than 5 bytes never matches.
pub(crate) fn is_own_reply(guard: &ReplyEchoGuard, client: &ClientInfo, data: &[u8]) -> bool {
    if data.len() < 5 {
        return false;
    }
    let hash = ReplyEchoGuard::hash_of(echo_plain(data));
    guard.contains_hash(hash) || client.is_reply(read_u32(data), hash)
}

/// Remembers a CLI reply sent to `client` at `ts` (`plain`: its timestamp, flags and text, as
/// sent): in the node-wide guard, and as one of the client's reply marks (saved with the ACL),
/// so it is refused when it comes back as a command or request even once the guard has moved
/// on.
///
/// The mark is flagged as a command when the reply reads as a state-changing command
/// ([`reply_reads_as_command`]), when a `region load` is running on the node (`region_load`:
/// every line then goes to the load before the parser, so any reply sent back would become
/// region data), or when it starts with a space (a load started later would take it as a
/// region row). A flagged mark outlasts ordinary ones in the ring (see
/// [`ClientInfo::note_reply`]). Returns the flag: the marks should go to flash now rather than at
/// the lazy flush.
pub(crate) fn note_reply(
    guard: &mut ReplyEchoGuard,
    client: Option<&mut ClientInfo>,
    ts: u32,
    plain: &[u8],
    region_load: bool,
) -> bool {
    let hash = ReplyEchoGuard::hash_of(plain);
    guard.note(plain);
    let text = plain.get(5..).unwrap_or_default();
    let command = region_load || reply_reads_as_command(text) || reads_as_region_row(text);
    if let Some(c) = client {
        c.note_reply(ts, hash, command);
    }
    command
}

/// Whether a reply would be taken as a region row if it came back while a `region load` runs
/// (started now or later): the load reads every indented line as a row before the parser sees
/// it. Some `region` replies start with a space (` home is now ...`).
pub(crate) fn reads_as_region_row(text: &[u8]) -> bool {
    text.first() == Some(&b' ')
}

/// The commands that change state on a server role, as the CLI parser matches them (prefix
/// tests on the line after its leading spaces and request tag). A reply whose text reads as one
/// of these would run it if it came back as a command; [`reply_reads_as_command`] uses this
/// list, and a test runs every reply the server roles produce through the parser to check
/// that every reply which changes state when run starts with one of these.
const STATE_COMMANDS: &[&[u8]] = &[
    b"password ",
    b"reboot",
    b"clkreboot",
    b"poweroff",
    b"shutdown",
    b"start ",
    b"stop ota",
    b"advert",
    b"discover.neighbors",
    b"clock sync",
    b"time ",
    b"region",
    b"neighbor.remove ",
    b"tempradio ",
    b"clear stats",
    b"set",
    b"sensor set ",
    b"gps",
    b"powersaving",
    b"erase",
    b"log",
    b"room.post",
];

/// Whether a CLI reply's text would change state if it came back as a command: it reads, after
/// leading spaces and a request tag (as the parser strips them), as one of the state-changing
/// commands. In practice `password now: <pw>` (the reply to `password`, also behind a tag);
/// region names an admin chose can begin a `region list` reply too. Such a reply's mark is
/// written to flash at once, not at the lazy flush, so a power loss cannot forget it.
pub(crate) fn reply_reads_as_command(text: &[u8]) -> bool {
    let mut line = text;
    while let [b' ', rest @ ..] = line {
        line = rest;
    }
    // The parser's request tag: two bytes and `|`, on a line longer than four bytes.
    if line.len() > 4 && line[2] == b'|' {
        line = &line[3..];
    }
    STATE_COMMANDS.iter().any(|c| line.starts_with(c))
}

/// The newest timestamp an admin message must beat: the client's last one, or the clock floor.
pub(crate) fn admin_last(last_ts: u32, floor: u32) -> u32 {
    last_ts.max(floor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flush_waits_ten_minutes_from_the_first_change() {
        let mut f = TsFlush::new();
        assert!(!f.take_due(u32::MAX) && f.deadline().is_none() && !f.is_dirty());
        f.note(1_000);
        f.note(500_000); // does not push the deadline
        assert!(f.is_dirty());
        assert_eq!(f.deadline(), Some(1_000 + TS_FLUSH_MS));
        assert!(!f.take_due(TS_FLUSH_MS));
        assert!(f.take_due(1_000 + TS_FLUSH_MS));
        assert!(f.deadline().is_none()); // consumed; still dirty until written
        assert!(f.is_dirty() && !f.take_due(u32::MAX));
        f.note(2_000_000);
        assert_eq!(f.deadline(), Some(2_000_000 + TS_FLUSH_MS));
        f.clear();
        assert!(!f.is_dirty() && f.deadline().is_none());
    }

    #[test]
    fn flush_deadline_survives_clock_wrap() {
        let mut f = TsFlush::new();
        f.note(u32::MAX - 10);
        assert!(f.take_due(TS_FLUSH_MS - 11));
    }

    #[test]
    fn reply_echo_guard_remembers_the_last_sixteen() {
        let mut g = ReplyEchoGuard::new();
        assert!(!g.matches(b""), "an empty guard matches nothing");
        assert!(!g.matches(b"\x01\x02\x03\x04\x04password now: x"));
        g.note(b"\x01\x02\x03\x04\x04password now: x");
        assert!(g.matches(b"\x01\x02\x03\x04\x04password now: x"));
        // Another timestamp is another reply.
        assert!(!g.matches(b"\x01\x02\x03\x05\x04password now: x"));
        for n in 0..ReplyEchoGuard::SLOTS as u8 {
            g.note(&[n; 9]);
        }
        assert!(
            !g.matches(b"\x01\x02\x03\x04\x04password now: x"),
            "overwritten"
        );
        assert!(g.matches(&[0; 9]) && g.matches(&[15; 9]));
        // Saved and restored whole; anything else is refused.
        let back = ReplyEchoGuard::from_bytes(&g.to_bytes()).expect("round trip");
        assert!(back.matches(&[3; 9]) && !back.matches(&[16; 9]));
        assert!(ReplyEchoGuard::from_bytes(&[0; 3]).is_none());
        let mut bad = g.to_bytes();
        bad[ReplyEchoGuard::BYTES - 1] = 16;
        assert!(ReplyEchoGuard::from_bytes(&bad).is_none());
    }

    #[test]
    fn replies_that_read_as_commands() {
        for r in [
            &b"password now: x"[..],
            b"ab|password now: x",
            b"  password now: x",
            b"reboot,west",
            b"advert",
        ] {
            assert!(reply_reads_as_command(r), "{r:?}");
        }
        for r in [
            &b""[..],
            b"OK",
            b"> reboot",
            b"Error: empty admin password",
            b"OK - rebooting",
            b"ab|OK",
            b"ab|x", // too short to carry a tag: read as is
            b"Unknown command",
        ] {
            assert!(!reply_reads_as_command(r), "{r:?}");
        }
    }

    #[test]
    fn own_replies_match_the_guard_or_the_client_marks() {
        let mut g = ReplyEchoGuard::new();
        let mut c = ClientInfo::default();
        let mut plain = 500u32.to_le_bytes().to_vec();
        plain.push(4);
        plain.extend_from_slice(b"password now: x");
        // Noted in both; a state-changing text asks for an immediate write.
        assert!(note_reply(&mut g, Some(&mut c), 500, &plain, false));
        assert!(c.replies[0].is_command());
        let ok = b"\xF6\x01\x00\x00\x04OK";
        assert!(!note_reply(&mut g, Some(&mut c), 502, ok, false));
        assert!(!c.replies[1].is_command());
        // While a region load runs, any reply is a command.
        assert!(note_reply(&mut g, Some(&mut c), 503, ok, true));
        assert!(c.replies[2].is_command());
        // A reply that a load would read as a region row.
        assert!(note_reply(
            &mut g,
            Some(&mut c),
            504,
            b"\xF8\x01\x00\x00\x04 home is now west",
            false
        ));
        let mut padded = plain.clone();
        padded.extend_from_slice(&[0; 7]);
        assert!(is_own_reply(&g, &c, &padded), "padding is not compared");
        // Forgotten by the guard: the client's mark still knows it.
        let g2 = ReplyEchoGuard::new();
        assert!(is_own_reply(&g2, &c, &plain));
        // Not another client's, and not with another timestamp.
        assert!(!is_own_reply(&g2, &ClientInfo::default(), &plain));
        let mut other = plain.clone();
        other[0] = 0xF5;
        assert!(!is_own_reply(&g2, &c, &other));
        // Too short to carry a timestamp and flags.
        assert!(!is_own_reply(&g, &c, &plain[..4]));
    }

    #[test]
    fn admin_last_takes_the_larger() {
        assert_eq!(admin_last(5, 100), 100);
        assert_eq!(admin_last(500, 100), 500);
    }

    #[test]
    fn anchor_floor_follows_trusted_time_only() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.floor(1_000_000, 0), 0, "no anchor, no floor");
        a.set(1_000_000, 5_000);
        assert_eq!(a.floor(1_000_000, 5_000), 1_000_000 - 3_600);
        // Uptime moves it, one second per second.
        assert_eq!(a.floor(1_000_100, 105_000), 1_000_100 - 3_600);
        // A clock pushed a year ahead (the mesh time sync) does not drag the floor along.
        let year = 365 * 86_400;
        assert_eq!(a.floor(1_000_100 + year, 105_000), 1_000_100 + 600 - 3_600);
        // A clock behind the anchor only lowers the floor.
        assert_eq!(a.floor(900_000, 105_000), 900_000 - 3_600);
        // Re-anchoring (a manual set) moves it.
        a.set(1_000_100 + year, 105_000);
        assert_eq!(a.floor(1_000_100 + year, 105_000), 1_000_100 + year - 3_600);
    }

    #[test]
    fn a_slewed_set_never_moves_the_anchor_back() {
        let mut a = ClockAnchor::new();
        // With no anchor yet it anchors as `set` does.
        a.set_slewed(1_000_000, 0, true);
        assert_eq!(a.projected(0), Some(1_000_000));
        // Not slewed: the anchor takes the earlier time (a plain set).
        a.set_slewed(999_000, 10_000, false);
        assert_eq!(a.projected(10_000), Some(999_000));
        // Slewed: a time earlier than the one projected keeps the projection (10 s on)...
        a.set_slewed(500_000, 20_000, true);
        assert_eq!(a.projected(20_000), Some(999_010));
        assert_eq!(a.trusted_now(1_000_000, 30_000), Some(999_020));
        // ...and a later one is taken.
        a.set_slewed(1_500_000, 30_000, true);
        assert_eq!(a.projected(30_000), Some(1_500_000));
    }

    #[test]
    fn trusted_now_is_capped_at_the_anchor_plus_uptime() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.trusted_now(1_000_000, 0), None, "no anchor");
        a.set(1_000_000, 5_000);
        assert_eq!(a.trusted_now(1_000_000, 5_000), Some(1_000_000));
        assert_eq!(a.trusted_now(1_000_010, 15_000), Some(1_000_010));
        // A clock pushed ahead (the mesh time sync) is not trusted past the anchor.
        assert_eq!(a.trusted_now(2_000_000, 25_000), Some(1_000_020));
        // A clock behind the anchor is taken as it is, and the anchor follows it down: a clock
        // pushed ahead afterwards is capped at that time plus the uptime since.
        assert_eq!(a.trusted_now(900_000, 25_000), Some(900_000));
        assert_eq!(a.trusted_now(2_000_000, 35_000), Some(900_010));
        assert_eq!(a.trusted_now(900_020, 45_000), Some(900_020));
    }

    #[test]
    fn trusted_peek_reads_without_moving_the_anchor() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.trusted_peek(1_000_000, 0), None);
        a.set(1_000_000, 0);
        assert_eq!(a.trusted_peek(2_000_000, 10_000), Some(1_000_010));
        // A clock behind the anchor is read as it is, and the anchor stays put.
        assert_eq!(a.trusted_peek(900_000, 20_000), Some(900_000));
        assert_eq!(a.projected(30_000), Some(1_000_030));
    }

    #[test]
    fn projected_follows_the_anchor_not_the_wall_clock() {
        let mut a = ClockAnchor::new();
        assert_eq!(a.projected(0), None);
        a.set(1_000_000, 5_000);
        assert_eq!(a.projected(5_000), Some(1_000_000));
        assert_eq!(a.projected(65_000), Some(1_000_060));
    }

    #[test]
    fn anchor_counts_across_the_millisecond_wrap() {
        let mut a = ClockAnchor::new();
        a.set(2_000_000, u32::MAX - 1_000);
        a.tick(u32::MAX - 500);
        a.tick(4_000); // wrapped: 5 s since the anchor
        assert_eq!(a.floor(2_000_005, 4_000), 2_000_005 - 3_600);
        assert_eq!(a.floor(u32::MAX, 4_000), 2_000_000 + 5 + 600 - 3_600);
    }
}
