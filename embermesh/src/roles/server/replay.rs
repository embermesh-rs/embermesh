//! Replay protection shared by the server roles: the lazy flush of the ACL timestamp sidecar and
//! the admin clock floor.

use meshcore::acl::{ClientAcl, ClientInfo, PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_ROLE_MASK};
use meshcore::identity::LocalIdentity;

use super::{is_due, read_u32};
use crate::uplink::NET_STEP_TRUST_SECS;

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

/// Network time answers in a row that may leave the floor open before the node stops asking for
/// another (see [`ClockAnchor::set_by_network`]).
const NET_ANSWERS_MAX: u8 = 8;

/// The wall clock as only a trusted source has set it: a manual or admin `time`, a companion
/// `clock sync`, GPS, or a retained clock that survived a warm reset
/// ([`set_restored`](Self::set_restored)); network time under the rule of
/// [`set_by_network`](Self::set_by_network). The mesh time sync never moves it, so a neighbour
/// cannot drag the floor forward and lock the admins out. All zero is "no anchor", so a role
/// holding it can live in `.bss`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClockAnchor {
    set: bool,
    /// One network answer, or the clock kept over a reset, made this anchor and nothing has
    /// confirmed it.
    unconfirmed: bool,
    /// Network answers in a row that left the anchor open.
    answers: u8,
    /// The last network answer far from a confirmed anchor, less the time since the anchor, so it
    /// runs on with it; 0 for none.
    pending: u32,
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
            unconfirmed: false,
            answers: 0,
            pending: 0,
            secs: 0,
            since_ms: 0,
            last_ms: 0,
        }
    }

    /// Anchors to `rtc_now` (UNIX seconds) at `now_ms`. What network answers left open is over.
    pub(crate) fn set(&mut self, rtc_now: u32, now_ms: u32) {
        *self = Self {
            set: true,
            secs: rtc_now,
            last_ms: now_ms,
            ..Self::new()
        };
    }

    /// Anchors to `rtc_now`, the time a retained clock kept over a reset, until network time says
    /// otherwise.
    pub(crate) fn set_restored(&mut self, rtc_now: u32, now_ms: u32) {
        self.set(rtc_now, now_ms);
        // The clock did not run while the node was off, after a `poweroff` perhaps for days. A
        // confirmed floor never goes up by more than a day on network answers alone, so it would
        // stay that far behind; unconfirmed, the first answer replaces it. This opens nothing:
        // without network time the floor stays at the time kept, as it always did, and with it
        // the node is no worse off than after a power cut, which leaves no floor at all. The
        // clients' own marks do not move.
        self.unconfirmed = true;
    }

    /// Anchors to `secs`, which a clock command set. `sender_ts` is the remote admin's own
    /// timestamp, or 0 for the local console, whose time is taken as it is.
    pub(crate) fn set_by_command(&mut self, secs: u32, sender_ts: u32, now_ms: u32) {
        // A mistyped `time` must not lock its author and every other admin out, so a remote one
        // raises the floor no further than the sender's own clock. The replay check has already
        // accepted that timestamp, so a sender with a slow clock lowers the floor by at most the
        // hour that check allows, and the clients' own marks do not move.
        let secs = match sender_ts {
            0 => secs,
            ts => secs.min(ts),
        };
        self.set(secs, now_ms);
    }

    /// Takes the network time answer `t` for the admin floor; `agreed`: the mesh time sync's
    /// consensus vouches for it. Returns whether to ask the time server again soon.
    ///
    /// The asking always settles: at the second of two answers in a row within a day of each
    /// other, and at the latest at answer [`NET_ANSWERS_MAX`] (about 36 minutes after a new address
    /// lease if every query is answered). The next lease's answer goes on from there.
    pub(crate) fn set_by_network(&mut self, t: u32, now_ms: u32, agreed: bool) -> bool {
        let floor = self.projected(now_ms);
        let near = |at: u32| at.abs_diff(t) <= NET_STEP_TRUST_SECS;
        if agreed || floor.is_some_and(near) {
            // Safe: the mesh vouches for it, or it moves the floor by a day at most.
            self.set(t, now_ms);
            return false;
        }
        let answers = (self.answers + 1) % NET_ANSWERS_MAX;
        match floor {
            Some(floor) if !self.unconfirmed => {
                let up = floor - self.secs;
                let again = self.pending != 0 && near(self.pending.saturating_add(up));
                if again && t < floor {
                    // Safe: one wrong answer cannot lower the floor and let recorded admin logins
                    // in, and a floor that is too high still comes down. The clients' own marks do
                    // not move here.
                    self.set(t, now_ms);
                    return false;
                }
                // Safe: the floor stays. However often it is repeated, an answer far ahead does
                // not raise it, or a wrong server could lock every admin out; the mesh or an
                // admin's `time` does that.
                self.pending = t.saturating_sub(up);
                self.answers = if again { 0 } else { answers };
            }
            // No floor, or one with only a kept clock or a single answer behind it.
            _ => {
                // Safe: with no floor a client whose marks are gone has no protection at all, so
                // any answer is better than none. It proves nothing yet, so the next one replaces
                // it, up or down: neither a lockout nor a floor that is too low lasts.
                self.set(t, now_ms);
                self.unconfirmed = true;
                self.answers = answers;
            }
        }
        self.answers != 0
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

/// `setperm` on a server role: [`ClientAcl::apply_permissions`], but removing a client (role
/// guest) also lowers its replay marks, or a client that once signed in with its clock far ahead
/// would stay locked out until that date. `sender_ts` is the remote admin's timestamp (0: the
/// local console) and `trusted` the time a trusted source vouches for, if there is one.
pub(crate) fn set_permissions(
    acl: &mut ClientAcl,
    me: &LocalIdentity,
    pubkey: &[u8],
    perms: u8,
    sender_ts: u32,
    trusted: Option<u32>,
) -> bool {
    // Only here does a client's login mark go back, and no further than the time a trusted source
    // vouches for, so what was recorded of the client before that time stays refused. The accepted
    // price (docs/differences.md): frames recorded while its clock was ahead can be replayed until
    // their date. Nobody can make new ones without the client's key.
    let limit = match (sender_ts, trusted) {
        // Without a trusted time only forgetting the marks ends the lockout. The console may: its
        // user holds the node.
        (0, t) => Some(t.unwrap_or(0)),
        // The trusted time can be too low, and must not reopen old recordings then: no lower than
        // the admin's own time, which the replay check has accepted.
        (ts, Some(t)) => Some(t.max(ts)),
        (_, None) => None,
    };
    let mut kept = None;
    if perms & PERM_ACL_ROLE_MASK == PERM_ACL_GUEST
        && let Some(limit) = limit
        && let Some(c) = acl.get_client_mut(pubkey)
    {
        let (id, lowered) = (c.id, lower_marks(c, limit));
        if lowered && acl.forgotten_timestamp(&id.pub_key) != 0 {
            kept = Some((id, limit));
        }
    }
    if !acl.apply_permissions(me, pubkey, perms) {
        return false;
    }
    // A guest that once had a higher role has marks in the list of forgotten clients too, and the
    // removal kept the later ones. An entry for the key takes them out, and its removal puts them
    // back into the same slot: no other client's marks are pushed out.
    if let Some((id, limit)) = kept
        && let Some(c) = acl.put_client(&id, PERM_ACL_ADMIN)
    {
        lower_marks(c, limit);
        acl.apply_permissions(me, &id.pub_key, PERM_ACL_GUEST);
    }
    true
}

/// Lowers the replay marks of `c` that lie past `limit` to it; whether there was one.
fn lower_marks(c: &mut ClientInfo, limit: u32) -> bool {
    let mut lowered = false;
    for mark in [
        &mut c.last_timestamp,
        &mut c.last_req_timestamp,
        &mut c.last_blank_timestamp,
    ] {
        lowered |= *mark > limit;
        *mark = limit.min(*mark);
    }
    lowered
}

/// Fills the list of forgotten clients with other clients' marks, each a login at `ts`; their keys.
#[cfg(test)]
pub(crate) fn fill_forgotten_marks(acl: &mut ClientAcl, ts: u32) -> std::vec::Vec<[u8; 32]> {
    use meshcore::acl::{FORGOTTEN_MARKS, PERM_ACL_READ_ONLY};
    (100..)
        .take(FORGOTTEN_MARKS)
        .map(|seed| {
            let id = *LocalIdentity::from_seed(&[seed; 32]).identity();
            let c = acl.put_shared_client(&id, PERM_ACL_READ_ONLY);
            c.expect("room in the table").last_timestamp = ts;
            acl.remove_shared(PERM_ACL_READ_ONLY);
            id.pub_key
        })
        .collect()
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
    fn removing_a_client_puts_every_mark_right() {
        use meshcore::acl::{MAX_CLIENTS, PERM_ACL_READ_ONLY};
        let me = LocalIdentity::from_seed(&[7; 32]);
        let id = |n: u8| *LocalIdentity::from_seed(&[n; 32]).identity();
        let (key, now) = (id(1).pub_key, 1_000);
        let marks = |acl: &ClientAcl| {
            acl.get_client(&key).map(|c| {
                (
                    c.last_timestamp,
                    c.last_req_timestamp,
                    c.last_blank_timestamp,
                )
            })
        };
        // A read-only login a long way ahead left its marks behind; the key is back as a guest,
        // with marks of its own.
        let start = || {
            let mut acl: ClientAcl = ClientAcl::new();
            let c = acl.put_shared_client(&id(1), PERM_ACL_READ_ONLY).unwrap();
            (c.last_timestamp, c.last_blank_timestamp) = (9_000, 400);
            acl.remove_shared(PERM_ACL_READ_ONLY);
            acl.put_guest_client(&id(1)).unwrap().last_req_timestamp = 9_100;
            for n in 2..=MAX_CLIENTS as u8 {
                acl.put_client(&id(n), PERM_ACL_ADMIN).unwrap();
            }
            acl
        };
        for (sender_ts, trusted, want) in [
            (0, Some(now), (now, now, 400)),
            (0, None, (0, 0, 0)),
            (900, Some(now), (now, now, 400)),
            (1_100, Some(now), (1_100, 1_100, 400)),
            (900, None, (9_000, 9_100, 400)),
        ] {
            let mut acl = start();
            assert!(set_permissions(&mut acl, &me, &key, 0, sender_ts, trusted));
            assert_eq!(acl.len(), MAX_CLIENTS - 1, "it alone is gone");
            // An unknown key is refused as before, and nothing changes.
            assert!(!set_permissions(&mut acl, &me, &key, 0, sender_ts, trusted));
            // Another role does not touch the marks, and starts from the ones kept.
            assert!(set_permissions(&mut acl, &me, &key, 3, 0, trusted));
            assert_eq!(marks(&acl), Some(want), "{sender_ts} {trusted:?}");
        }
    }

    #[test]
    fn removing_a_client_pushes_no_other_marks_out() {
        use meshcore::acl::PERM_ACL_READ_ONLY;
        let me = LocalIdentity::from_seed(&[7; 32]);
        let id = *LocalIdentity::from_seed(&[1; 32]).identity();
        // The guest is new to a full list, or one of its slots holds marks of the key.
        for earlier in [false, true] {
            let mut acl: ClientAcl = ClientAcl::new();
            let mut others = fill_forgotten_marks(&mut acl, 9_000);
            if earlier {
                let c = acl.put_shared_client(&id, PERM_ACL_READ_ONLY).unwrap();
                c.last_timestamp = 9_000;
                acl.remove_shared(PERM_ACL_READ_ONLY);
                others.remove(0); // the oldest made room
            }
            acl.put_guest_client(&id).unwrap().last_timestamp = 9_100;
            assert!(set_permissions(&mut acl, &me, &id.pub_key, 0, 0, Some(500)));
            assert!(others.iter().all(|k| acl.forgotten_timestamp(k) == 9_000));
            let left = if earlier { 500 } else { 0 };
            assert_eq!(acl.forgotten_timestamp(&id.pub_key), left);
        }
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

    /// A day, and a moment in time to count from.
    const DAY: u32 = NET_STEP_TRUST_SECS;
    const T: u32 = 1_800_000_000;

    #[test]
    fn a_first_network_answer_is_replaced_until_one_confirms_it() {
        let mut a = ClockAnchor::new();
        for t in [T + 400 * DAY, T - 100 * DAY, T] {
            assert!(a.set_by_network(t, 0, false), "asked again");
            assert_eq!(a.projected(0), Some(t));
        }
        // A day from the floor confirms it, as it has moved on since: here to T + 100.
        assert!(!a.set_by_network(T + 100 + DAY, 100_000, false));
        assert_eq!(a.projected(100_000), Some(T + 100 + DAY));
        // Now one far answer moves nothing.
        assert!(a.set_by_network(T, 100_000, false));
        assert_eq!(a.projected(100_000), Some(T + 100 + DAY));
    }

    #[test]
    fn a_kept_clock_is_the_floor_until_the_first_network_answer() {
        for t in [T + 9 * DAY, T - 9 * DAY] {
            let mut a = ClockAnchor::new();
            a.set_restored(T, 0);
            // Without an answer the floor is the one a trusted source would have set.
            assert_eq!(a.floor(T + 9 * DAY, 10_000), T + 10 + 600 - 3_600);
            assert!(a.set_by_network(t, 10_000, false), "asked again");
            assert_eq!(a.projected(10_000), Some(t));
        }
        // One within a day of it confirms it: the next far one moves nothing.
        let mut a = ClockAnchor::new();
        a.set_restored(T, 0);
        assert!(!a.set_by_network(T + DAY, 0, false));
        assert!(a.set_by_network(T + 9 * DAY, 0, false));
        assert_eq!(a.projected(0), Some(T + DAY));
    }

    #[test]
    fn a_confirmed_floor_comes_down_after_two_answers_and_never_goes_up() {
        let hour = 3_600_000;
        // The second answer an hour later, a day further than the time since: they agree.
        for (first, second, floor) in [
            (T - 9 * DAY, T - 8 * DAY + 3_600, T - 8 * DAY + 3_600),
            (T + 9 * DAY, T + 10 * DAY + 3_600, T + 3_600),
        ] {
            let mut a = ClockAnchor::new();
            a.set(T, 0);
            assert!(a.set_by_network(first, 0, false));
            assert_eq!(a.projected(0), Some(T));
            assert!(!a.set_by_network(second, hour, false));
            assert_eq!(a.projected(hour), Some(floor));
            // A second further: the later one is the first of two again.
            let mut a = ClockAnchor::new();
            a.set(T, 0);
            assert!(a.set_by_network(first, 0, false));
            assert!(a.set_by_network(second + 1, hour, false));
            assert_eq!(a.projected(hour), Some(T + 3_600));
            assert!(!a.set_by_network(second + 1, hour, false));
        }
        // One the mesh agrees with is taken at once, either way.
        for t in [T - 9 * DAY, T + 9 * DAY] {
            let mut a = ClockAnchor::new();
            a.set(T, 0);
            assert!(!a.set_by_network(t, 0, true));
            assert_eq!(a.projected(0), Some(t));
        }
    }

    #[test]
    fn answers_that_never_agree_stop_the_asking() {
        for floor in [None, Some(T)] {
            let mut a = ClockAnchor::new();
            if let Some(t) = floor {
                a.set(t, 0);
            }
            for i in 1..=u32::from(NET_ANSWERS_MAX) {
                let ask = a.set_by_network(T + i * 9 * DAY, 0, false);
                assert_eq!(ask, i < u32::from(NET_ANSWERS_MAX));
            }
            // The next lease's answer starts a new round.
            assert!(a.set_by_network(T - 9 * DAY, 0, false));
        }
    }

    #[test]
    fn a_time_set_by_a_command_ends_what_the_answers_left_open() {
        // From the console, and from a remote admin.
        for sender_ts in [0, T] {
            // An unconfirmed floor: the next far answer does not replace it any more.
            let mut a = ClockAnchor::new();
            assert!(a.set_by_network(T + 9 * DAY, 0, false));
            a.set_by_command(T, sender_ts, 0);
            assert!(a.set_by_network(T - 9 * DAY, 0, false));
            assert_eq!(a.projected(0), Some(T));
            // An answer held: the next one like it is the first again.
            a.set_by_command(T, sender_ts, 0);
            assert!(a.set_by_network(T - 9 * DAY, 0, false));
            assert_eq!(a.projected(0), Some(T));
        }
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
