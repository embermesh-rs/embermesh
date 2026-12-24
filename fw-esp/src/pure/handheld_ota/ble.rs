//! The Bluetooth upload's rules that need no hardware: one link's session (the header buffer, the
//! CHECK and BEGIN jobs for the writer task, the image's offsets and credit, the stall and overall
//! limits), what the link may see of the update's state (redaction), the INFO flags, and the
//! OTA-trusted bond list with its file.
//!
//! Everything a peer sends is untrusted. The rules:
//!
//! - The header is filled strictly in order (`off == filled`), so no gap can leave stale bytes,
//!   and it is complete exactly when all [`HEADER_LEN`] bytes arrived. A put at offset 0 starts
//!   over; the buffer is wiped when a session starts and when the link goes.
//! - At most one CHECK or BEGIN is outstanding per link ([`Refusal::NotNow`] otherwise). A CHECK
//!   of the header bytes and length last checked is answered from that verdict, and a link gets
//!   a new check at most every [`CHECK_EVERY_MS`] ([`Refusal::NotNow`] in between), so a peer
//!   cannot make the writer task run the signature check again and again. A BEGIN checks the
//!   signature too: it counts as a new check unless its header and length last checked good.
//! - An image chunk must be exactly the link's [`max_chunk`] long, except the image's last one,
//!   which ends exactly at its end and may be shorter. It must start exactly where the last one
//!   ended, fit the image and fit what is free in the link's credit window ([`window`] less the
//!   bytes not yet taken out). Anything else fails the session ([`Reason::Protocol`]). Chunks
//!   for no session of this link are dropped.
//! - A session fails with [`Reason::Timeout`] after [`STALL_MS`] without a chunk while the
//!   credit has room for the next one, or [`OVERALL_MS`] after it began without the whole image.
//! - Another link sees only the state and whether the device is busy ([`StateView::redacted`]).

use core::cmp::Ordering;

use heapless::Vec;

use super::controller::{PackageInfo, State};
use super::json::Reason;
use super::trust::Trust;

/// Bytes of a package header.
pub const HEADER_LEN: usize = 160;
/// The least time between two header checks a link's CHECKs start, ms.
pub const CHECK_EVERY_MS: u64 = 1000;
/// Bytes of the ring the image goes through (the credit window): a power of two.
pub const RING_LEN: usize = 8192;
/// The largest credit window INFO announces (see [`window`]).
pub const WINDOW: u32 = RING_LEN as u32;
/// Image chunks the Bluetooth stack holds for a link before the upload takes them. The client
/// writes without response, as fast as the link carries them; when the executor is held up (a
/// flash operation, a frame), the chunks wait in the stack's queue, and one that finds it full is
/// lost. The firmware sizes that queue and the packet pool above this, so a client that keeps to
/// [`window`] with chunks of [`max_chunk`] never has more in flight than fits.
pub const DATA_SLOTS: u32 = 48;
/// A session fails after this long without a chunk while the ring has room, ms.
pub const STALL_MS: u64 = 30_000;
/// A session fails when the whole image has not arrived this long after it began, ms.
pub const OVERALL_MS: u64 = 15 * 60 * 1000;
/// STATE is sent again when the bytes taken moved by this much.
pub const ACK_STEP: u32 = 2048;
/// Bonds the trust list can hold (the bond store's limit).
pub const MAX_TRUST: usize = 8;
/// Largest ATT MTU the image chunks use.
pub const CHUNK_MTU_MAX: u16 = 247;
/// ATT write command header (3) and the chunk's offset (4).
pub const CHUNK_OVERHEAD: u16 = 7;

const _: () = assert!(RING_LEN.is_power_of_two());

/// The largest chunk for an ATT MTU: `min(att_mtu, 247) - 7` (0 for a link below the minimum).
pub const fn max_chunk(att_mtu: u16) -> u16 {
    let m = if att_mtu < CHUNK_MTU_MAX {
        att_mtu
    } else {
        CHUNK_MTU_MAX
    };
    m.saturating_sub(CHUNK_OVERHEAD)
}

/// The credit window of a link whose chunks are at most `max_chunk` bytes: [`RING_LEN`], or less
/// when [`DATA_SLOTS`] chunks of that size are less (an ATT MTU below 178).
pub const fn window(max_chunk: u16) -> u32 {
    let w = DATA_SLOTS * max_chunk as u32;
    if w < WINDOW { w } else { WINDOW }
}

/// Why a control write is refused (the ATT application error the link gets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not an operation.
    UnknownOp,
    /// A length or offset outside the rules.
    BadLength,
    /// CHECK or BEGIN before the whole header arrived.
    HeaderIncomplete,
    /// CANCEL of a session this link does not own.
    NotThisSession,
    /// Not in this state (a session or job of this link, or a staged image).
    NotNow,
}

/// What the writer task is asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    /// Check the header for a package of the given length (nothing is written).
    Check,
    /// Start a session with it.
    Begin,
}

/// One job, as the writer task takes it: a copy of the header as it was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    /// The asking link.
    pub conn: u32,
    /// The asking link's bonded identity, when it had one.
    pub peer: Option<PeerKey>,
    /// What to do.
    pub kind: JobKind,
    /// The whole package's length.
    pub file_len: u32,
    /// The header buffer's generation when it was asked (whether the link changed it since).
    pub generation: u32,
    /// The header.
    pub header: [u8; HEADER_LEN],
}

/// A message waiting for one link's STATUS notifications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A CHECK's verdict.
    Check(Result<PackageInfo, Reason>),
    /// A BEGIN was refused (nothing started).
    Refused(Reason),
}

/// The running session (ownership and progress; the ring's bytes are the caller's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    /// The controller's session id.
    pub id: u32,
    /// The owning link.
    pub conn: u32,
    /// Image bytes in all.
    pub image_len: u32,
    /// Image bytes received.
    pub received: u32,
    /// Image bytes taken out of the ring by the writer (what STATE reports as acked).
    pub taken: u32,
    /// When it began, ms.
    pub began_ms: u64,
    /// When the last chunk arrived, ms.
    pub last_data_ms: u64,
    /// The credit window of the owning link ([`window`]), as its last chunk found it.
    pub window: u32,
    /// The owning link's chunk size ([`max_chunk`]), as its last chunk found it.
    pub chunk: u16,
    /// The session must end with this reason (set by a violation, the link going, a limit).
    pub abort: Option<Reason>,
}

impl Session {
    /// Bytes in the ring, not yet taken.
    pub const fn in_ring(&self) -> u32 {
        self.received - self.taken
    }

    /// Whether the credit has room for the next chunk (a full one, or the image's last), so
    /// the peer may send: only then is a silent peer stalled.
    pub fn room_for_next(&self) -> bool {
        let next = u32::from(self.chunk).min(self.image_len - self.received);
        self.in_ring() + next <= self.window
    }
}

/// How a chunk was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataOutcome {
    /// No session of this link: dropped.
    Dropped,
    /// Put in the ring.
    Accepted,
    /// Broke the rules: the session fails with [`Reason::Protocol`].
    Violation,
}

/// A peer's identity address as the trust list keeps it: the address kind, then the six
/// address bytes (little-endian, as the bond store keeps them).
pub type PeerKey = [u8; 7];

/// One Bluetooth upload port: the header buffer, the jobs, the session and the notices.
#[derive(Debug)]
pub struct Port {
    header: [u8; HEADER_LEN],
    filled: usize,
    /// The link the header buffer belongs to (none after that link went).
    header_conn: Option<u32>,
    generation: u32,
    /// Asked for and not yet taken by the writer: link, identity, kind, package length.
    pending: Option<(u32, Option<PeerKey>, JobKind, u32)>,
    /// Taken by the writer and not yet done.
    in_flight: Option<(u32, JobKind)>,
    /// The last CHECK verdict: the header, the length, the verdict.
    cached: Option<([u8; HEADER_LEN], u32, Result<PackageInfo, Reason>)>,
    /// The last check queued: the link and when, ms.
    last_check: Option<(u32, u64)>,
    session: Option<Session>,
    /// The identity of the last Bluetooth session's owner, and that session's id: the link of
    /// that identity sees its staged image and countdown after the session ended.
    owner: Option<(PeerKey, u32)>,
    notices: Vec<(u32, Notice), 2>,
}

impl Default for Port {
    fn default() -> Self {
        Self::new()
    }
}

impl Port {
    /// Nothing asked yet.
    pub const fn new() -> Self {
        Self {
            header: [0; HEADER_LEN],
            filled: 0,
            header_conn: None,
            generation: 0,
            pending: None,
            in_flight: None,
            cached: None,
            last_check: None,
            session: None,
            owner: None,
            notices: Vec::new(),
        }
    }

    fn wipe_header(&mut self) {
        self.header = [0; HEADER_LEN];
        self.filled = 0;
        self.generation = self.generation.wrapping_add(1);
    }

    fn job_of(&self, conn: u32) -> bool {
        self.pending.is_some_and(|p| p.0 == conn) || self.in_flight.is_some_and(|p| p.0 == conn)
    }

    fn session_of(&self, conn: u32) -> Option<&Session> {
        self.session.as_ref().filter(|s| s.conn == conn)
    }

    /// The running session.
    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    /// Bytes of the header received so far.
    pub const fn filled(&self) -> usize {
        self.filled
    }

    /// HEADER_PUT: `data` at `off` of the header, for link `conn`.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotNow`] while this link has a session or a job; [`Refusal::BadLength`] for an
    /// offset that is not where the header stops, or a length that does not fit.
    pub fn header_put(&mut self, conn: u32, off: u8, data: &[u8]) -> Result<(), Refusal> {
        if self.session_of(conn).is_some() || self.job_of(conn) {
            return Err(Refusal::NotNow);
        }
        let off = usize::from(off);
        if self.header_conn != Some(conn) {
            // Another link's leftovers are never continued.
            self.wipe_header();
            self.header_conn = Some(conn);
        }
        if off == 0 {
            self.wipe_header();
        }
        if off >= HEADER_LEN
            || data.is_empty()
            || data.len() > HEADER_LEN - off
            || off != self.filled
        {
            return Err(Refusal::BadLength);
        }
        self.header[off..off + data.len()].copy_from_slice(data);
        self.filled += data.len();
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    /// CHECK or BEGIN for link `conn` (bonded identity `peer`), for a package of `file_len`
    /// bytes, at `now` (ms): queued for the writer task. A CHECK of the header bytes and length
    /// last checked is answered at once from that verdict (a notice) and queues nothing; `true`
    /// when a job was queued.
    ///
    /// # Errors
    ///
    /// [`Refusal::HeaderIncomplete`]; [`Refusal::NotNow`] while this link has a job or a
    /// session, or for a CHECK, or a BEGIN whose header did not last check good, that needs a
    /// new check within [`CHECK_EVERY_MS`] of this link's last.
    pub fn request(
        &mut self,
        conn: u32,
        peer: Option<PeerKey>,
        kind: JobKind,
        file_len: u32,
        now: u64,
    ) -> Result<bool, Refusal> {
        if self.header_conn != Some(conn) || self.filled != HEADER_LEN {
            return Err(Refusal::HeaderIncomplete);
        }
        if self.job_of(conn) || self.session_of(conn).is_some() {
            return Err(Refusal::NotNow);
        }
        let cached = self
            .cached
            .as_ref()
            .filter(|(h, l, _)| *h == self.header && *l == file_len)
            .map(|c| c.2.clone());
        // A BEGIN checks the header's signature again before anything starts. One whose header
        // last checked good (the usual CHECK then BEGIN) goes at once: from there it starts a
        // session, whose failure counts toward the lock. Any other BEGIN is a new check, under
        // the same limit as a CHECK.
        let new_check = match (kind, cached) {
            (JobKind::Check, Some(v)) => {
                self.notify(conn, Notice::Check(v));
                return Ok(false);
            }
            (JobKind::Check, None) | (JobKind::Begin, None | Some(Err(_))) => true,
            (JobKind::Begin, Some(Ok(_))) => false,
        };
        if new_check {
            if self
                .last_check
                .is_some_and(|(c, at)| c == conn && now.saturating_sub(at) < CHECK_EVERY_MS)
            {
                return Err(Refusal::NotNow);
            }
            self.last_check = Some((conn, now));
        }
        self.pending = Some((conn, peer, kind, file_len));
        Ok(true)
    }

    /// The writer task takes the next job, with a copy of the header.
    pub fn take_job(&mut self) -> Option<Job> {
        let (conn, peer, kind, file_len) = self.pending.take()?;
        self.in_flight = Some((conn, kind));
        Some(Job {
            conn,
            peer,
            kind,
            file_len,
            generation: self.generation,
            header: self.header,
        })
    }

    /// The writer checked `job`'s header: the verdict is kept for those header bytes and that
    /// length, and goes to the link if it is still the one that asked, with the header unchanged.
    pub fn check_done(&mut self, job: &Job, verdict: Result<PackageInfo, Reason>) {
        self.in_flight = None;
        self.cached = Some((job.header, job.file_len, verdict.clone()));
        if job.generation == self.generation && Some(job.conn) == self.header_conn {
            self.notify(job.conn, Notice::Check(verdict));
        }
    }

    /// The writer's BEGIN for `job` was refused: the link is told (nothing started).
    pub fn begin_refused(&mut self, job: &Job, why: Reason) {
        self.in_flight = None;
        if Some(job.conn) == self.header_conn {
            self.notify(job.conn, Notice::Refused(why));
        }
    }

    /// The writer started session `id` for `job` (`image_len` image bytes) at `now`. `false`
    /// when the link went away meanwhile: the caller ends the session at once
    /// ([`Reason::LinkLost`]).
    pub fn begin_done(&mut self, job: &Job, id: u32, image_len: u32, now: u64) -> bool {
        self.in_flight = None;
        if Some(job.conn) != self.header_conn {
            return false;
        }
        // What was checked is in the session now; later puts start a new header.
        self.wipe_header();
        self.session = Some(Session {
            id,
            conn: job.conn,
            image_len,
            received: 0,
            taken: 0,
            began_ms: now,
            last_data_ms: now,
            window: WINDOW,
            chunk: 0,
            abort: None,
        });
        self.owner = job.peer.map(|p| (p, id));
        true
    }

    /// A chunk of the image at `offset` from link `conn`, at `now`, into `ring`
    /// ([`RING_LEN`] bytes). `max_chunk` is the link's ([`max_chunk`]).
    pub fn data(
        &mut self,
        conn: u32,
        offset: u32,
        payload: &[u8],
        max_chunk: u16,
        ring: &mut [u8],
        now: u64,
    ) -> DataOutcome {
        let Some(s) = self.session.as_mut().filter(|s| s.conn == conn) else {
            return DataOutcome::Dropped;
        };
        if s.abort.is_some() {
            return DataOutcome::Dropped;
        }
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        s.window = window(max_chunk);
        s.chunk = max_chunk;
        let end = offset.checked_add(len);
        // Every chunk is the link's full size but the image's last: so a window holds at most
        // DATA_SLOTS chunks, whatever the client.
        let size_ok = payload.len() == usize::from(max_chunk)
            || (payload.len() < usize::from(max_chunk) && end == Some(s.image_len));
        let fits = !payload.is_empty()
            && size_ok
            && offset == s.received
            && end.is_some_and(|end| end <= s.image_len)
            && s.in_ring().checked_add(len).is_some_and(|n| n <= s.window)
            && ring.len() == RING_LEN;
        if !fits {
            s.abort = Some(Reason::Protocol);
            return DataOutcome::Violation;
        }
        let at = s.received as usize % RING_LEN;
        let first = payload.len().min(RING_LEN - at);
        ring[at..at + first].copy_from_slice(&payload[..first]);
        ring[..payload.len() - first].copy_from_slice(&payload[first..]);
        s.received += len;
        s.last_data_ms = now;
        DataOutcome::Accepted
    }

    /// The writer takes up to `out.len()` bytes out of `ring`; how many.
    pub fn take(&mut self, ring: &[u8], out: &mut [u8]) -> usize {
        let Some(s) = self.session.as_mut() else {
            return 0;
        };
        if ring.len() != RING_LEN {
            return 0;
        }
        let n = (s.in_ring() as usize).min(out.len());
        let at = s.taken as usize % RING_LEN;
        let first = n.min(RING_LEN - at);
        out[..first].copy_from_slice(&ring[at..at + first]);
        out[first..n].copy_from_slice(&ring[..n - first]);
        // n is at most what is in the ring, a u32.
        s.taken += n as u32;
        n
    }

    /// The limits at `now`: sets and returns the reason the session must end with, if any.
    pub fn tick(&mut self, now: u64) -> Option<Reason> {
        let s = self.session.as_mut()?;
        if s.abort.is_none() && s.received < s.image_len {
            let overall = now.saturating_sub(s.began_ms) >= OVERALL_MS;
            let stalled = s.room_for_next() && now.saturating_sub(s.last_data_ms) >= STALL_MS;
            if overall || stalled {
                s.abort = Some(Reason::Timeout);
            }
        }
        s.abort
    }

    /// Ends the session with `why` (CANCEL, or the writer's own end); the first reason stays.
    pub fn abort(&mut self, why: Reason) {
        if let Some(s) = self.session.as_mut() {
            s.abort.get_or_insert(why);
        }
    }

    /// The session ended (the writer dropped or finished it).
    pub fn session_ended(&mut self) {
        self.session = None;
    }

    /// Link `conn` went: its header is wiped, its job forgotten, its session fails with
    /// [`Reason::LinkLost`], and its notices are dropped.
    pub fn link_down(&mut self, conn: u32) {
        if self.header_conn == Some(conn) {
            self.wipe_header();
            self.header_conn = None;
        }
        if self.pending.is_some_and(|p| p.0 == conn) {
            self.pending = None;
        }
        if let Some(s) = self.session.as_mut().filter(|s| s.conn == conn) {
            s.abort.get_or_insert(Reason::LinkLost);
        }
        self.notices.retain(|n| n.0 != conn);
    }

    /// CANCEL of session `id` from link `conn`: the session id when this link owns it.
    ///
    /// # Errors
    ///
    /// [`Refusal::NotThisSession`] for another link's session, another id, or none.
    pub fn cancel(&mut self, conn: u32, id: u32) -> Result<u32, Refusal> {
        match self.session.as_mut() {
            Some(s) if s.conn == conn && s.id == id => {
                s.abort.get_or_insert(Reason::Cancelled);
                Ok(s.id)
            }
            _ => Err(Refusal::NotThisSession),
        }
    }

    /// Whether the link of identity `peer` owns the running session or the last one.
    pub fn mine(&self, peer: Option<PeerKey>) -> bool {
        matches!((self.owner, peer), (Some((o, _)), Some(p)) if o == p)
    }

    /// The id of the owner's last session.
    pub fn owner_session(&self) -> Option<u32> {
        self.owner.map(|o| o.1)
    }

    fn notify(&mut self, conn: u32, n: Notice) {
        // A newer notice of the same kind replaces an older one; a full queue drops the oldest.
        self.notices.retain(|(c, old)| {
            *c != conn || core::mem::discriminant(old) != core::mem::discriminant(&n)
        });
        if self.notices.is_full() {
            self.notices.remove(0);
        }
        let _ = self.notices.push((conn, n));
    }

    /// The next notice for link `conn`, oldest first.
    pub fn take_notice(&mut self, conn: u32) -> Option<Notice> {
        let i = self.notices.iter().position(|n| n.0 == conn)?;
        Some(self.notices.remove(i).1)
    }
}

/// STATE's state codes.
pub const fn state_code(s: &State) -> u8 {
    match s {
        State::Idle | State::Checked(_) => 0,
        State::Checking => 1,
        State::Receiving { .. } => 2,
        State::Verifying => 3,
        State::AwaitDecision { .. } => 4,
        State::Activated { .. } => 5,
        State::Failed(_) => 6,
    }
}

/// STATE's source codes (0: none).
pub const fn source_code(s: Option<super::controller::Source>) -> u8 {
    use super::controller::Source;
    match s {
        None => 0,
        Some(Source::Web { .. }) => 1,
        Some(Source::Url { .. }) => 2,
        Some(Source::Ble { .. }) => 3,
    }
}

/// The wire reason codes.
pub const fn reason_code(r: Reason) -> u8 {
    match r {
        Reason::Header | Reason::NotPackage => 1,
        Reason::Board => 2,
        Reason::Role => 3,
        Reason::TooLarge => 4,
        Reason::Signature => 5,
        Reason::Hash => 6,
        Reason::Flash => 7,
        // The update page knows no code of its own for a restart that must come first.
        Reason::Busy | Reason::RestartFirst => 8,
        Reason::Cancelled => 9,
        Reason::Timeout | Reason::Stalled => 10,
        Reason::Declined => 11,
        Reason::Unconfirmed => 12,
        Reason::PinDefault => 13,
        Reason::Locked => 14,
        Reason::NotBonded => 15,
        Reason::Protocol => 16,
        Reason::LinkLost => 17,
        Reason::NoUrl
        | Reason::NoWifi
        | Reason::Network
        | Reason::Http
        | Reason::Dns
        | Reason::Tls
        | Reason::ResumeRefused
        | Reason::Changed => 18,
        Reason::NotTrusted => 19,
        Reason::PinRestart => 20,
    }
}

/// CHECK's trust codes.
pub const fn trust_code(t: Trust) -> u8 {
    match t {
        Trust::Signed => 0,
        Trust::ForeignKey => 1,
        Trust::Unsigned => 2,
    }
}

/// CHECK's version comparison codes.
pub const fn newer_code(n: Option<Ordering>) -> u8 {
    match n {
        Some(Ordering::Greater) => 1,
        Some(Ordering::Equal) => 0,
        Some(Ordering::Less) => 0xFF,
        None => 0x80,
    }
}

/// What STATE tells one link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateView {
    /// [`state_code`].
    pub state: u8,
    /// [`reason_code`] (0: none).
    pub reason: u8,
    /// This link's identity owns the session or the image.
    pub mine: bool,
    /// This link's BEGIN was refused.
    pub refused: bool,
    /// The staged image needs the typed confirmation.
    pub custom: bool,
    /// The device restarts now.
    pub restarting: bool,
    /// An update runs, or an image is staged or installed.
    pub busy: bool,
    /// The session id.
    pub session: u32,
    /// Image bytes taken from the ring.
    pub acked: u32,
    /// Image bytes in all.
    pub total: u32,
    /// Seconds left to decide (`None`: no countdown).
    pub left_s: Option<u32>,
    /// [`source_code`].
    pub source: u8,
}

impl StateView {
    /// The STATE that answers this link's refused BEGIN with `reason` ([`reason_code`]): the
    /// refusal is the link's own, so `mine`, `refused` and the reason are set. What the device
    /// shows besides stays as the link may see it: a session or image of another link or source
    /// keeps its facts redacted.
    pub fn refusal(self, reason: u8) -> Self {
        let base = if self.mine { self } else { self.redacted() };
        Self {
            mine: true,
            refused: true,
            reason,
            ..base
        }
    }

    /// What another link may see: the state and whether the device is busy, nothing else (a
    /// refusal is never redacted: it goes to the asking link only, see [`Self::refusal`]).
    pub fn redacted(self) -> Self {
        if self.mine {
            return self;
        }
        Self {
            state: self.state,
            busy: self.busy,
            ..Self::default()
        }
    }
}

/// Whether STATE `new` should be notified after `old`: anything but the bytes taken changed,
/// those moved by [`ACK_STEP`], or the periodic notification (`tick`) is due while receiving.
pub fn worth_notifying(old: &StateView, new: &StateView, tick: bool) -> bool {
    let same_but_acked = StateView {
        acked: old.acked,
        ..*new
    } == *old;
    !same_but_acked || new.acked.abs_diff(old.acked) >= ACK_STEP || (tick && new.state == 2)
}

/// The facts INFO's flags are made of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InfoFacts {
    /// The live passkey is the default.
    pub live_pin_default: bool,
    /// The saved passkey is the default.
    pub saved_pin_default: bool,
    /// The bond store holds this link's identity.
    pub stored: bool,
    /// That bond is OTA-trusted.
    pub trusted: bool,
    /// A BEGIN would be taken now.
    pub accepting: bool,
    /// The build has an OTA key.
    pub has_key: bool,
    /// The running image is on trial.
    pub unconfirmed: bool,
    /// Bluetooth uploads are locked.
    pub ble_locked: bool,
    /// An update runs, or an image is staged or installed.
    pub busy: bool,
}

/// INFO's two flag bytes.
pub const fn info_flags(f: InfoFacts) -> (u8, u8) {
    let mut b = 0u8;
    if f.live_pin_default || f.saved_pin_default {
        b |= 1;
    }
    if f.stored && f.trusted {
        b |= 1 << 1;
    }
    if f.accepting {
        b |= 1 << 2;
    }
    if f.has_key {
        b |= 1 << 3;
    }
    if f.unconfirmed {
        b |= 1 << 4;
    }
    if f.ble_locked {
        b |= 1 << 5;
    }
    if f.busy {
        b |= 1 << 6;
    }
    if f.live_pin_default && !f.saved_pin_default {
        b |= 1 << 7;
    }
    (b, f.stored as u8)
}

// --- The OTA-trusted bond list -------------------------------------------------------------------

/// Bytes of a [`KeyTag`].
pub const KEY_TAG_LEN: usize = 8;

/// A truncated hash of a bond's keys (made by the bond store): a bond replaced under the same
/// identity has another, so it never inherits the old bond's mark.
pub type KeyTag = [u8; KEY_TAG_LEN];

/// A bond as the trust list sees it: its identity and its keys' tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustEntry {
    /// The identity.
    pub id: PeerKey,
    /// Its keys' tag.
    pub tag: KeyTag,
}

/// The trust list: which stored bonds were made under a PIN of the user's own. Bond records stay
/// as they are; this is a separate list, kept in [`TRUST_PATH`]. A mark counts only while the
/// store holds a bond of that identity with those very keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustList {
    marks: Vec<TrustEntry, MAX_TRUST>,
    stored: Vec<TrustEntry, MAX_TRUST>,
    stored_known: bool,
    dirty: bool,
}

impl TrustList {
    /// Empty; nothing known of the bond store.
    pub const fn new() -> Self {
        Self {
            marks: Vec::new(),
            stored: Vec::new(),
            stored_known: false,
            dirty: false,
        }
    }

    fn set_marks(&mut self, new: Vec<TrustEntry, MAX_TRUST>) {
        if new != self.marks {
            self.marks = new;
            self.dirty = true;
        }
    }

    fn set_stored(&mut self, stored: &[TrustEntry]) {
        self.stored.clear();
        for e in stored.iter().take(MAX_TRUST) {
            if !self.stored.iter().any(|s| s.id == e.id) {
                // Within capacity: `take` and the dedup bound it.
                let _ = self.stored.push(*e);
            }
        }
        self.stored_known = true;
    }

    /// The marks the store holds (identity and keys), and `keep`s.
    fn intersect(&self, keep: impl Fn(&TrustEntry) -> bool) -> Vec<TrustEntry, MAX_TRUST> {
        self.marks
            .iter()
            .filter(|m| (!self.stored_known || self.stored.contains(m)) && keep(m))
            .copied()
            .collect()
    }

    /// Any completed pairing of `id`: its mark goes, then comes back (with the new bond's keys)
    /// only when `trusted_now`; then the list keeps only bonds the store holds (`stored`, after
    /// the pairing). `stored` is `None` when the store could not be read: the mark goes and the
    /// identity counts as not stored, the rest stays as it was.
    pub fn paired(&mut self, id: PeerKey, trusted_now: bool, stored: Option<&[TrustEntry]>) {
        let Some(stored) = stored else {
            self.stored.retain(|e| e.id != id);
            let new = self.marks.iter().filter(|m| m.id != id).copied().collect();
            self.set_marks(new);
            return;
        };
        self.set_stored(stored);
        let mut new = self.intersect(|m| m.id != id);
        if trusted_now && let Some(e) = self.stored.iter().find(|e| e.id == id) {
            // At most one entry per stored bond: it fits.
            let _ = new.push(*e);
        }
        self.set_marks(new);
    }

    /// The store's bonds after any other change (and at boot): the list keeps only those.
    pub fn stored(&mut self, stored: &[TrustEntry]) {
        self.set_stored(stored);
        let new = self.intersect(|_| true);
        self.set_marks(new);
    }

    /// A factory reset: nothing is trusted.
    pub fn factory_reset(&mut self) {
        self.stored.clear();
        self.stored_known = true;
        self.set_marks(Vec::new());
    }

    /// The list read from the file at boot (kept to what the store holds, once known). Not a
    /// change to write back unless that dropped something.
    pub fn loaded(&mut self, marks: &[TrustEntry]) {
        self.marks.clear();
        for e in marks.iter().take(MAX_TRUST) {
            if !self.marks.iter().any(|m| m.id == e.id) {
                let _ = self.marks.push(*e);
            }
        }
        let new = self.intersect(|_| true);
        self.set_marks(new);
    }

    /// The bond the store holds for `id`, once the store is known.
    fn stored_entry(&self, id: &PeerKey) -> Option<&TrustEntry> {
        self.stored
            .iter()
            .find(|e| e.id == *id)
            .filter(|_| self.stored_known)
    }

    /// Whether the stored bond of `id` is OTA-trusted: marked with its current keys (false until
    /// the store is known: fail closed).
    pub fn is_trusted(&self, id: &PeerKey) -> bool {
        self.stored_entry(id)
            .is_some_and(|e| self.marks.contains(e))
    }

    /// Whether the store holds `id` (false until the store's list is known: fail closed).
    pub fn is_stored(&self, id: &PeerKey) -> bool {
        self.stored_entry(id).is_some()
    }

    /// Whether the store holds any bond.
    pub fn any_stored(&self) -> bool {
        !self.stored.is_empty()
    }

    /// Whether any stored bond is trusted.
    pub fn any_trusted(&self) -> bool {
        self.marks.iter().any(|m| self.is_trusted(&m.id))
    }

    /// The marks.
    pub fn marks(&self) -> &[TrustEntry] {
        &self.marks
    }

    /// The file to write, when the list changed since the last take.
    pub fn take_file(&mut self, out: &mut [u8; TRUST_FILE_MAX]) -> Option<usize> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        Some(encode_trust(&self.marks, out))
    }

    /// The write of the last taken file failed: write again.
    pub fn file_failed(&mut self) {
        self.dirty = true;
    }
}

/// Where the trust list is kept.
pub const TRUST_PATH: &str = "/ble_ota_trust";
/// The file's magic.
pub const TRUST_MAGIC: [u8; 4] = *b"EMOT";
/// The file's format version (2: each entry carries its bond's [`KeyTag`]). A file of another
/// version trusts no bond.
pub const TRUST_VERSION: u8 = 2;
/// Bytes of one entry: the identity (kind and address), then the key tag.
pub const TRUST_ENTRY_LEN: usize = 7 + KEY_TAG_LEN;
/// The largest file: magic, version, count, the entries, the CRC.
pub const TRUST_FILE_MAX: usize = 4 + 1 + 1 + MAX_TRUST * TRUST_ENTRY_LEN + 4;

/// Why a trust file was refused (the list is then empty: fail closed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustFileError {
    /// Not the length its count says, or too short.
    Length,
    /// Not this file.
    Magic,
    /// Another format version.
    Version,
    /// More entries than the store holds.
    Count,
    /// The CRC does not match.
    Crc,
}

/// CRC-32 (IEEE 802.3, reflected, as zlib).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// Writes the list as the file; its length.
pub fn encode_trust(marks: &[TrustEntry], out: &mut [u8; TRUST_FILE_MAX]) -> usize {
    let marks = &marks[..marks.len().min(MAX_TRUST)];
    out[..4].copy_from_slice(&TRUST_MAGIC);
    out[4] = TRUST_VERSION;
    // At most MAX_TRUST (8) entries.
    out[5] = marks.len() as u8;
    let mut n = 6;
    for e in marks {
        out[n..n + 7].copy_from_slice(&e.id);
        out[n + 7..n + TRUST_ENTRY_LEN].copy_from_slice(&e.tag);
        n += TRUST_ENTRY_LEN;
    }
    let crc = crc32(&out[..n]);
    out[n..n + 4].copy_from_slice(&crc.to_le_bytes());
    n + 4
}

/// Reads the file.
///
/// # Errors
///
/// [`TrustFileError`]: the caller trusts no bond then.
pub fn decode_trust(f: &[u8]) -> Result<Vec<TrustEntry, MAX_TRUST>, TrustFileError> {
    if f.len() < 10 {
        return Err(TrustFileError::Length);
    }
    if f[..4] != TRUST_MAGIC {
        return Err(TrustFileError::Magic);
    }
    if f[4] != TRUST_VERSION {
        return Err(TrustFileError::Version);
    }
    let count = usize::from(f[5]);
    if count > MAX_TRUST {
        return Err(TrustFileError::Count);
    }
    let body = 6 + count * TRUST_ENTRY_LEN;
    if f.len() != body + 4 {
        return Err(TrustFileError::Length);
    }
    let crc = u32::from_le_bytes([f[body], f[body + 1], f[body + 2], f[body + 3]]);
    if crc != crc32(&f[..body]) {
        return Err(TrustFileError::Crc);
    }
    let mut out: Vec<TrustEntry, MAX_TRUST> = Vec::new();
    for e in f[6..body].chunks_exact(TRUST_ENTRY_LEN) {
        let (id, tag) = e.split_at(7);
        let mut entry = TrustEntry {
            id: [0; 7],
            tag: [0; KEY_TAG_LEN],
        };
        entry.id.copy_from_slice(id);
        entry.tag.copy_from_slice(tag);
        if !out.iter().any(|o| o.id == entry.id) {
            // `count` entries at most, checked above.
            let _ = out.push(entry);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use heapless::String;

    const A: u32 = 7;
    const B: u32 = 8;
    const PEER: PeerKey = [1, 0x2a, 0x4f, 3, 4, 5, 0xc6];
    const OTHER: PeerKey = [1, 9, 9, 9, 9, 9, 0xc9];

    fn header(p: &mut Port, conn: u32) {
        let h: [u8; HEADER_LEN] = core::array::from_fn(|i| i as u8);
        for (i, c) in h.chunks(60).enumerate() {
            p.header_put(conn, (i * 60) as u8, c).unwrap();
        }
        assert_eq!(p.filled(), HEADER_LEN);
    }

    fn info() -> PackageInfo {
        PackageInfo {
            version: String::try_from("1.19.0.9").unwrap(),
            trust: Trust::Signed,
            image_len: 100_000,
            sha256: [3; 32],
            newer: Some(Ordering::Greater),
        }
    }

    /// A port with session 5 of 20 000 bytes on link A, begun at t = 1000.
    fn running() -> (Port, std::vec::Vec<u8>) {
        let mut p = Port::new();
        header(&mut p, A);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 20_160, 0),
            Ok(true)
        );
        let job = p.take_job().unwrap();
        assert!(p.begin_done(&job, 5, 20_000, 1000));
        (p, std::vec![0u8; RING_LEN])
    }

    #[test]
    fn max_chunk_follows_the_mtu() {
        assert_eq!(max_chunk(23), 16);
        assert_eq!(max_chunk(185), 178);
        assert_eq!(max_chunk(247), 240);
        assert_eq!(max_chunk(517), 240);
        assert_eq!(max_chunk(5), 0);
    }

    #[test]
    fn the_header_fills_in_order_only() {
        let mut p = Port::new();
        // Gaps, overruns and empty puts.
        assert_eq!(p.header_put(A, 1, &[0; 4]), Err(Refusal::BadLength));
        assert_eq!(p.header_put(A, 0, &[]), Err(Refusal::BadLength));
        assert_eq!(p.header_put(A, 0, &[0; 161]), Err(Refusal::BadLength));
        assert_eq!(p.header_put(A, 160, &[0]), Err(Refusal::BadLength));
        assert_eq!(p.header_put(A, 255, &[0]), Err(Refusal::BadLength));
        p.header_put(A, 0, &[0xAA; 100]).unwrap();
        assert_eq!(
            p.header_put(A, 99, &[0; 2]),
            Err(Refusal::BadLength),
            "overlap"
        );
        assert_eq!(
            p.header_put(A, 101, &[0; 2]),
            Err(Refusal::BadLength),
            "gap"
        );
        assert_eq!(
            p.header_put(A, 100, &[0; 61]),
            Err(Refusal::BadLength),
            "past the end"
        );
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1000, 0),
            Err(Refusal::HeaderIncomplete)
        );
        p.header_put(A, 100, &[0xBB; 60]).unwrap();
        assert_eq!(p.filled(), HEADER_LEN);
        assert_eq!(p.header_put(A, 160, &[1]), Err(Refusal::BadLength));
        // Offset 0 starts over, with a wiped buffer.
        p.header_put(A, 0, &[1]).unwrap();
        assert_eq!(p.filled(), 1);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 0),
            Err(Refusal::HeaderIncomplete)
        );
        // Another link never continues this one's header.
        assert_eq!(p.header_put(B, 1, &[0; 159]), Err(Refusal::BadLength));
        assert_eq!(p.filled(), 0);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1000, 0),
            Err(Refusal::HeaderIncomplete)
        );
    }

    #[test]
    fn one_job_at_a_time_and_a_cached_check() {
        let mut p = Port::new();
        header(&mut p, A);
        assert_eq!(p.request(A, Some(PEER), JobKind::Check, 1000, 0), Ok(true));
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1000, 5000),
            Err(Refusal::NotNow)
        );
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 5000),
            Err(Refusal::NotNow)
        );
        // No put while a job waits.
        assert_eq!(p.header_put(A, 0, &[1]), Err(Refusal::NotNow));
        let job = p.take_job().unwrap();
        assert_eq!(job.kind, JobKind::Check);
        assert_eq!(job.header[159], 159);
        assert!(p.take_job().is_none());
        // Still outstanding while the writer works on it.
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1000, 5000),
            Err(Refusal::NotNow)
        );
        p.check_done(&job, Ok(info()));
        assert_eq!(p.take_notice(A), Some(Notice::Check(Ok(info()))));
        assert_eq!(p.take_notice(A), None);
        // The same header and length: answered from the cache, nothing queued, at any time.
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1000, 10),
            Ok(false)
        );
        assert!(p.take_job().is_none());
        assert_eq!(p.take_notice(A), Some(Notice::Check(Ok(info()))));
        // Another length checks again, once a second at most.
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1001, 999),
            Err(Refusal::NotNow)
        );
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1001, 1000),
            Ok(true)
        );
        let job = p.take_job().unwrap();
        p.check_done(&job, Err(Reason::Hash));
        assert_eq!(p.take_notice(A), Some(Notice::Check(Err(Reason::Hash))));
        // A BEGIN of a header and length not checked good is a new check: held to the interval.
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 1001),
            Err(Refusal::NotNow)
        );
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 2000),
            Ok(true)
        );
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::NotTrusted);
        p.take_notice(A);
        // The header put again, byte for byte (a new generation): still the cached verdict.
        header(&mut p, A);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1001, 2001),
            Ok(false)
        );
        assert_eq!(p.take_notice(A), Some(Notice::Check(Err(Reason::Hash))));
        // Changed bytes check again (after the interval).
        p.header_put(A, 0, &[0xEE; 160]).unwrap();
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1001, 2500),
            Err(Refusal::NotNow)
        );
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1001, 3000),
            Ok(true)
        );
        // A verdict for a header the link changed meanwhile is not sent (it is kept for those
        // bytes).
        let job = p.take_job().unwrap();
        p.link_down(A);
        p.check_done(&job, Ok(info()));
        assert_eq!(p.take_notice(A), None);
        p.header_put(B, 0, &[0xEE; 160]).unwrap();
        assert_eq!(
            p.request(B, Some(OTHER), JobKind::Check, 1001, 3001),
            Ok(false)
        );
        assert_eq!(p.take_notice(B), Some(Notice::Check(Ok(info()))));
        // The interval is per link.
        p.header_put(B, 0, &[0xDD; 160]).unwrap();
        assert_eq!(
            p.request(B, Some(OTHER), JobKind::Check, 1001, 3002),
            Ok(true)
        );
    }

    #[test]
    fn a_begin_runs_the_signature_check_at_most_once_a_second_unless_checked_good() {
        // CHECK then BEGIN at once: the header checked good, so the BEGIN is not held back.
        let mut p = Port::new();
        header(&mut p, A);
        assert_eq!(p.request(A, Some(PEER), JobKind::Check, 1000, 0), Ok(true));
        let job = p.take_job().unwrap();
        p.check_done(&job, Ok(info()));
        p.take_notice(A);
        assert_eq!(p.request(A, Some(PEER), JobKind::Begin, 1000, 1), Ok(true));
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::Busy);
        p.take_notice(A);
        // Again and again: each one that gets past the gate starts a session (counted).
        assert_eq!(p.request(A, Some(PEER), JobKind::Begin, 1000, 2), Ok(true));
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::Busy);
        p.take_notice(A);
        // A header checked bad: each BEGIN is a new signature check, once a second at most.
        let mut p = Port::new();
        header(&mut p, A);
        assert_eq!(p.request(A, Some(PEER), JobKind::Check, 1000, 0), Ok(true));
        let job = p.take_job().unwrap();
        p.check_done(&job, Err(Reason::Signature));
        p.take_notice(A);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 999),
            Err(Refusal::NotNow)
        );
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 1000),
            Ok(true)
        );
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::Signature);
        p.take_notice(A);
        // A header never checked: the same, BEGIN after BEGIN.
        let mut p = Port::new();
        header(&mut p, A);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 5000),
            Ok(true)
        );
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::Header);
        p.take_notice(A);
        for t in [5001, 5500, 5999] {
            assert_eq!(
                p.request(A, Some(PEER), JobKind::Begin, 1000, t),
                Err(Refusal::NotNow),
                "{t}"
            );
        }
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Begin, 1000, 6000),
            Ok(true)
        );
        // A CHECK right after a BEGIN of new bytes waits too.
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::Header);
        p.take_notice(A);
        assert_eq!(
            p.request(A, Some(PEER), JobKind::Check, 1000, 6001),
            Err(Refusal::NotNow)
        );
    }

    #[test]
    fn a_begin_wipes_the_header_and_owns_the_session() {
        let (mut p, _) = running();
        assert_eq!(p.filled(), 0);
        let s = *p.session().unwrap();
        assert_eq!((s.id, s.conn, s.image_len), (5, A, 20_000));
        assert!(p.mine(Some(PEER)));
        assert!(!p.mine(Some(OTHER)));
        assert!(!p.mine(None));
        assert_eq!(p.header_put(A, 0, &[1]), Err(Refusal::NotNow));
        // Another link may fill its own header meanwhile, and is refused only later.
        p.header_put(B, 0, &[1]).unwrap();
        // A refused BEGIN tells the link and starts nothing.
        let mut p = Port::new();
        header(&mut p, A);
        p.request(A, Some(PEER), JobKind::Begin, 1000, 0).unwrap();
        let job = p.take_job().unwrap();
        p.begin_refused(&job, Reason::NotTrusted);
        assert_eq!(p.take_notice(A), Some(Notice::Refused(Reason::NotTrusted)));
        assert!(p.session().is_none());
        // The header stays for another try after a refusal.
        assert_eq!(p.filled(), HEADER_LEN);
        // A link that went during the BEGIN gets no session: the caller ends it at once.
        p.request(A, Some(PEER), JobKind::Begin, 1000, CHECK_EVERY_MS)
            .unwrap();
        let job = p.take_job().unwrap();
        p.link_down(A);
        assert!(!p.begin_done(&job, 6, 1000, 0));
        assert!(p.session().is_none());
    }

    #[test]
    fn a_link_without_an_identity_owns_no_image() {
        let mut p = Port::new();
        header(&mut p, A);
        p.request(A, None, JobKind::Begin, 1000, 0).unwrap();
        let job = p.take_job().unwrap();
        assert_eq!(job.peer, None);
        assert!(p.begin_done(&job, 3, 840, 0));
        assert!(!p.mine(None));
        assert!(!p.mine(Some(PEER)));
        assert_eq!(p.owner_session(), None);
        // Its session is still its own to feed and cancel.
        let mut ring = std::vec![0u8; RING_LEN];
        assert_eq!(
            p.data(A, 0, &[1; 240], 240, &mut ring, 1),
            DataOutcome::Accepted
        );
        assert_eq!(p.cancel(A, 3), Ok(3));
    }

    #[test]
    fn the_window_fits_the_stack_slots() {
        // The usual links (ATT MTU 185 and up) get the whole ring.
        assert_eq!(window(max_chunk(247)), WINDOW);
        assert_eq!(window(max_chunk(517)), WINDOW);
        assert_eq!(window(max_chunk(185)), WINDOW);
        // Smaller chunks: as many as the stack holds for the link.
        assert_eq!(window(max_chunk(23)), 48 * 16);
        assert_eq!(window(max_chunk(100)), 48 * 93);
        assert_eq!(window(170), 48 * 170);
        assert_eq!(window(171), WINDOW);
        assert_eq!(window(0), 0);
        assert_eq!(window(u16::MAX), WINDOW);
        // A window never holds more chunks of the link's size than the slots.
        for mtu in 7..=600u16 {
            let c = max_chunk(mtu);
            let w = window(c);
            assert!(w <= WINDOW);
            if c > 0 {
                assert!(w.div_ceil(u32::from(c)) <= DATA_SLOTS, "mtu {mtu}");
            }
        }
    }

    #[test]
    fn a_small_mtu_link_gets_a_small_window() {
        let (mut p, mut ring) = running();
        let chunk = [0x5A; 16];
        let mut off = 0u32;
        for _ in 0..DATA_SLOTS {
            assert_eq!(
                p.data(A, off, &chunk, 16, &mut ring, 1100),
                DataOutcome::Accepted
            );
            off += 16;
        }
        assert_eq!(p.session().unwrap().window, 768);
        // Not stalled while the window is full: the client waits for credit.
        assert_eq!(p.tick(1100 + STALL_MS), None);
        // One past the window: a violation.
        assert_eq!(
            p.data(A, off, &chunk[..1], 16, &mut ring, 1100),
            DataOutcome::Violation
        );
        // With room, a silent link stalls.
        let (mut p, mut ring) = running();
        assert_eq!(
            p.data(A, 0, &chunk, 16, &mut ring, 1100),
            DataOutcome::Accepted
        );
        assert_eq!(p.tick(1100 + STALL_MS), Some(Reason::Timeout));
    }

    #[test]
    fn data_must_follow_on_fit_the_image_and_the_credit() {
        let (mut p, mut ring) = running();
        let chunk = [0x5A; 240];
        // Another link's chunks are dropped, without harm.
        assert_eq!(
            p.data(B, 0, &chunk, 240, &mut ring, 1100),
            DataOutcome::Dropped
        );
        assert_eq!(
            p.data(A, 0, &chunk, 240, &mut ring, 1100),
            DataOutcome::Accepted
        );
        assert_eq!(p.session().unwrap().received, 240);
        // Fill the window with full chunks: 34 fit in 8192.
        let mut off = 240u32;
        while (p.session().unwrap().in_ring() as usize) + 240 <= RING_LEN {
            assert_eq!(
                p.data(A, off, &chunk, 240, &mut ring, 1100),
                DataOutcome::Accepted
            );
            off += 240;
        }
        assert_eq!(p.session().unwrap().in_ring(), 34 * 240);
        // No room for the next chunk: a silent peer waits for credit, it is not stalled.
        assert_eq!(p.tick(1100 + STALL_MS), None);
        // The writer takes some: there is credit again, and the bytes come out in order.
        let mut out = [0u8; 1000];
        assert_eq!(p.take(&ring, &mut out), 1000);
        assert_eq!(p.session().unwrap().taken, 1000);
        for _ in 0..4 {
            assert_eq!(
                p.data(A, off, &chunk, 240, &mut ring, 1200),
                DataOutcome::Accepted
            );
            off += 240;
        }
        assert_eq!(p.session().unwrap().in_ring(), 38 * 240 - 1000);
        // Over the credit: the session fails.
        let mut q = p.session().copied().unwrap();
        assert_eq!(
            p.data(A, off, &chunk, 240, &mut ring, 1200),
            DataOutcome::Violation
        );
        q.abort = Some(Reason::Protocol);
        assert_eq!(p.session().copied(), Some(q));
        // After a violation, chunks are dropped.
        assert_eq!(
            p.data(A, off, &chunk[..1], 240, &mut ring, 1200),
            DataOutcome::Dropped
        );
        // Each other rule, on a fresh session.
        for (off, len, max) in [
            (1u32, 10usize, 240u16), // not where the last one ended
            (0, 0, 240),             // empty
            (0, 241, 240),           // over the link's chunk
            (0, 100, 20),            // over a small link's chunk
            (0, 239, 240),           // short, and not the image's last
            (0, 1, 240),             // the same
        ] {
            let (mut p, mut ring) = running();
            let data = std::vec![1u8; len];
            assert_eq!(
                p.data(A, off, &data, max, &mut ring, 1),
                DataOutcome::Violation,
                "{off} {len}"
            );
        }
        // Past the image's end, and an offset that would overflow.
        let (mut p, mut ring) = running();
        let mut off = 0;
        while off + 240 <= 8000 {
            p.data(A, off, &chunk, 240, &mut ring, 1);
            off += 240;
        }
        p.take(&ring, &mut std::vec![0u8; RING_LEN]);
        let mut s = *p.session().unwrap();
        s.image_len = off + 10;
        p.session = Some(s);
        let mut q = p.session;
        assert_eq!(
            p.data(A, off, &chunk[..11], 240, &mut ring, 1),
            DataOutcome::Violation
        );
        // The image's last chunk may be short when it ends exactly at the end.
        p.session = q.take();
        assert_eq!(
            p.data(A, off, &chunk[..9], 240, &mut ring, 1),
            DataOutcome::Violation,
            "short of the end"
        );
        p.session = Some(s);
        assert_eq!(
            p.data(A, off, &chunk[..10], 240, &mut ring, 1),
            DataOutcome::Accepted
        );
        let (mut p, mut ring) = running();
        let mut s = *p.session().unwrap();
        s.received = u32::MAX - 5;
        s.taken = u32::MAX - 5;
        s.image_len = u32::MAX;
        p.session = Some(s);
        assert_eq!(
            p.data(A, u32::MAX - 5, &chunk[..10], 240, &mut ring, 1),
            DataOutcome::Violation
        );
    }

    #[test]
    fn the_ring_wraps_without_losing_order() {
        let (mut p, mut ring) = running();
        let mut sent = std::vec::Vec::new();
        let mut got = std::vec::Vec::new();
        let mut off = 0u32;
        let mut out = [0u8; 700];
        let mut k = 0u8;
        while off < 20_000 {
            let n = (20_000 - off).min(233) as usize;
            let room = RING_LEN - p.session().unwrap().in_ring() as usize;
            if room >= n {
                let c: std::vec::Vec<u8> = (0..n)
                    .map(|_| {
                        k = k.wrapping_add(7);
                        k
                    })
                    .collect();
                assert_eq!(p.data(A, off, &c, 233, &mut ring, 1), DataOutcome::Accepted);
                sent.extend_from_slice(&c);
                off += n as u32;
            }
            let t = p.take(&ring, &mut out);
            got.extend_from_slice(&out[..t]);
        }
        loop {
            let t = p.take(&ring, &mut out);
            if t == 0 {
                break;
            }
            got.extend_from_slice(&out[..t]);
        }
        assert_eq!(got, sent);
        assert_eq!(p.session().unwrap().taken, 20_000);
    }

    #[test]
    fn the_next_chunk_near_the_end_is_the_rest() {
        let (mut p, _) = running();
        let mut s = *p.session().unwrap();
        s.chunk = 240;
        // 100 bytes left, and room for 100 but not for 240: the peer may send, so it stalls.
        s.received = 19_900;
        s.taken = 19_900 - (WINDOW - 100);
        p.session = Some(s);
        assert!(p.session().unwrap().room_for_next());
        assert_eq!(p.tick(1000 + STALL_MS), Some(Reason::Timeout));
        // One byte less room: waiting for credit.
        s.taken -= 1;
        assert!(!s.room_for_next());
    }

    #[test]
    fn a_stall_and_the_overall_limit_end_the_session() {
        let (mut p, mut ring) = running();
        assert_eq!(p.tick(1000 + STALL_MS - 1), None);
        assert_eq!(p.tick(1000 + STALL_MS), Some(Reason::Timeout));
        // A chunk keeps it going.
        let (mut p, _) = running();
        p.data(A, 0, &[1; 100], 100, &mut ring, 20_000);
        assert_eq!(p.tick(20_000 + STALL_MS - 1), None);
        assert_eq!(p.tick(20_000 + STALL_MS), Some(Reason::Timeout));
        // A full window is the writer's to drain, not the peer's stall.
        let (mut p, mut ring) = running();
        let mut off = 0;
        while off < window(128) {
            p.data(A, off, &[2; 128], 128, &mut ring, 2000);
            off += 128;
        }
        assert_eq!(p.session().unwrap().in_ring(), window(128));
        assert_eq!(p.tick(2000 + STALL_MS * 3), None);
        // The overall limit holds even while the peer keeps trickling.
        let (mut p, mut ring) = running();
        let mut out = [0u8; 16];
        let mut t = 1000;
        let mut off = 0;
        while t < 1000 + OVERALL_MS - 10_000 {
            t += 10_000;
            p.data(A, off, &[3], 1, &mut ring, t);
            p.take(&ring, &mut out);
            off += 1;
            assert_eq!(p.tick(t), None);
        }
        assert_eq!(p.tick(1000 + OVERALL_MS), Some(Reason::Timeout));
        // The whole image in: no limit any more (the writer finishes).
        let (mut p, mut ring) = running();
        let mut s = *p.session().unwrap();
        s.image_len = 100;
        p.session = Some(s);
        p.data(A, 0, &[1; 100], 240, &mut ring, 1000);
        assert_eq!(p.tick(1000 + OVERALL_MS * 2), None);
    }

    #[test]
    fn link_down_and_cancel_are_the_owners() {
        let (mut p, _) = running();
        // Another link cannot cancel it, nor another id.
        assert_eq!(p.cancel(B, 5), Err(Refusal::NotThisSession));
        assert_eq!(p.cancel(A, 6), Err(Refusal::NotThisSession));
        assert_eq!(p.session().unwrap().abort, None);
        assert_eq!(p.cancel(A, 5), Ok(5));
        assert_eq!(p.session().unwrap().abort, Some(Reason::Cancelled));
        // The first reason stays.
        p.link_down(A);
        assert_eq!(p.session().unwrap().abort, Some(Reason::Cancelled));
        let (mut p, _) = running();
        p.link_down(B);
        assert_eq!(p.session().unwrap().abort, None);
        p.link_down(A);
        assert_eq!(p.session().unwrap().abort, Some(Reason::LinkLost));
        p.session_ended();
        assert_eq!(p.cancel(A, 5), Err(Refusal::NotThisSession));
        // The owner's identity still sees its image after the session.
        assert!(p.mine(Some(PEER)));
        assert_eq!(p.owner_session(), Some(5));
    }

    #[test]
    fn another_link_sees_only_the_state_and_busy() {
        let v = StateView {
            state: 4,
            reason: 9,
            mine: false,
            refused: false,
            custom: true,
            restarting: true,
            busy: true,
            session: 5,
            acked: 100,
            total: 200,
            left_s: Some(30),
            source: 3,
        };
        assert_eq!(
            v.redacted(),
            StateView {
                state: 4,
                busy: true,
                ..StateView::default()
            }
        );
        let mine = StateView { mine: true, ..v };
        assert_eq!(mine.redacted(), mine);
        let refused = StateView {
            refused: true,
            reason: 19,
            ..v
        };
        // Strictly the state and busy, even for a view that says refused (a refusal is the
        // asking link's own and carries `mine`).
        assert_eq!(
            refused.redacted(),
            StateView {
                state: 4,
                busy: true,
                ..StateView::default()
            }
        );
        let r = refused.refusal(19);
        assert!(r.mine && r.refused);
        assert_eq!((r.reason, r.session, r.source), (19, 0, 0));
    }

    #[test]
    fn state_is_notified_on_change_every_2048_bytes_and_each_second_while_receiving() {
        let rx = StateView {
            state: 2,
            mine: true,
            busy: true,
            session: 5,
            acked: 4096,
            total: 100_000,
            source: 3,
            ..StateView::default()
        };
        assert!(!worth_notifying(&rx, &rx, false));
        let more = |n| StateView {
            acked: 4096 + n,
            ..rx
        };
        assert!(!worth_notifying(&rx, &more(ACK_STEP - 1), false));
        assert!(worth_notifying(&rx, &more(ACK_STEP), false));
        assert!(worth_notifying(&rx, &rx, true), "the periodic one");
        let verifying = StateView { state: 3, ..rx };
        assert!(worth_notifying(&rx, &verifying, false));
        assert!(
            !worth_notifying(&verifying, &verifying, true),
            "periodic only while receiving"
        );
        let restarting = StateView {
            restarting: true,
            ..verifying
        };
        assert!(worth_notifying(&verifying, &restarting, false));
    }

    #[test]
    fn a_refusal_is_the_links_own() {
        // Busy with another link's session: the refusal is ours, the session is not.
        let other = StateView {
            state: 2,
            busy: true,
            session: 9,
            acked: 100,
            total: 200,
            source: 3,
            ..StateView::default()
        };
        assert_eq!(
            other.refusal(8),
            StateView {
                state: 2,
                busy: true,
                mine: true,
                refused: true,
                reason: 8,
                ..StateView::default()
            }
        );
        // The link's own staged image stays visible with the refusal.
        let own = StateView {
            state: 4,
            mine: true,
            busy: true,
            session: 5,
            total: 200,
            acked: 200,
            left_s: Some(40),
            source: 3,
            ..StateView::default()
        };
        assert_eq!(
            own.refusal(8),
            StateView {
                refused: true,
                reason: 8,
                ..own
            }
        );
        // An idle device refusing for the gate.
        let idle = StateView::default().refusal(19);
        assert!(idle.mine && idle.refused);
        assert_eq!((idle.reason, idle.session, idle.state), (19, 0, 0));
    }

    #[test]
    fn info_flags_are_the_documented_bits() {
        assert_eq!(info_flags(InfoFacts::default()), (0, 0));
        let f = |x: fn(&mut InfoFacts)| {
            let mut i = InfoFacts::default();
            x(&mut i);
            info_flags(i)
        };
        assert_eq!(f(|i| i.saved_pin_default = true), (1, 0));
        assert_eq!(f(|i| i.live_pin_default = true), (0x81, 0), "pin_restart");
        assert_eq!(
            f(|i| {
                i.live_pin_default = true;
                i.saved_pin_default = true;
            }),
            (1, 0)
        );
        assert_eq!(f(|i| i.stored = true), (0, 1), "stored, not trusted");
        assert_eq!(f(|i| i.trusted = true), (0, 0), "trusted needs stored");
        assert_eq!(
            f(|i| {
                i.stored = true;
                i.trusted = true;
            }),
            (2, 1)
        );
        assert_eq!(f(|i| i.accepting = true), (4, 0));
        assert_eq!(f(|i| i.has_key = true), (8, 0));
        assert_eq!(f(|i| i.unconfirmed = true), (0x10, 0));
        assert_eq!(f(|i| i.ble_locked = true), (0x20, 0));
        assert_eq!(f(|i| i.busy = true), (0x40, 0));
    }

    #[test]
    fn reason_codes_are_the_wire_table() {
        for (r, c) in [
            (Reason::Header, 1),
            (Reason::Board, 2),
            (Reason::Role, 3),
            (Reason::TooLarge, 4),
            (Reason::Signature, 5),
            (Reason::Hash, 6),
            (Reason::Flash, 7),
            (Reason::Busy, 8),
            (Reason::RestartFirst, 8),
            (Reason::Cancelled, 9),
            (Reason::Timeout, 10),
            (Reason::Declined, 11),
            (Reason::Unconfirmed, 12),
            (Reason::PinDefault, 13),
            (Reason::Locked, 14),
            (Reason::NotBonded, 15),
            (Reason::Protocol, 16),
            (Reason::LinkLost, 17),
            (Reason::Network, 18),
            (Reason::NotTrusted, 19),
            (Reason::PinRestart, 20),
        ] {
            assert_eq!(reason_code(r), c, "{r:?}");
        }
        assert_eq!(newer_code(None), 0x80);
        assert_eq!(newer_code(Some(Ordering::Less)), 0xFF);
        assert_eq!(trust_code(Trust::Unsigned), 2);
    }

    /// `id`'s bond with keys `k`.
    const fn e(id: PeerKey, k: u8) -> TrustEntry {
        TrustEntry {
            id,
            tag: [k; KEY_TAG_LEN],
        }
    }

    #[test]
    fn a_pairing_clears_the_mark_before_it_sets_it() {
        let (p, o) = (e(PEER, 1), e(OTHER, 2));
        let mut t = TrustList::new();
        // Nothing is stored or trusted before the store is known.
        assert!(!t.is_stored(&PEER) && !t.is_trusted(&PEER));
        t.stored(&[p, o]);
        t.paired(PEER, true, Some(&[p, o]));
        assert!(t.is_trusted(&PEER));
        assert!(!t.is_trusted(&OTHER));
        // Anyone re-pairing with that identity under conditions that do not trust it loses it.
        t.paired(PEER, false, Some(&[p, o]));
        assert!(!t.is_trusted(&PEER));
        assert!(t.is_stored(&PEER));
        // Trusted only when the store holds it after the pairing (a stub or a failed save).
        t.paired(OTHER, true, Some(&[p]));
        assert!(!t.is_trusted(&OTHER));
        assert!(!t.is_stored(&OTHER));
        // Eviction drops the mark.
        t.paired(PEER, true, Some(&[p, o]));
        t.paired(OTHER, true, Some(&[p, o]));
        assert!(t.any_trusted());
        t.stored(&[o]);
        assert!(!t.is_trusted(&PEER) && t.is_trusted(&OTHER));
        // A pairing that evicted another bond drops that one's mark.
        t.paired(PEER, true, Some(&[p]));
        assert_eq!(t.marks(), &[p]);
        // Factory reset.
        t.factory_reset();
        assert!(!t.any_trusted() && !t.any_stored());
        assert!(t.marks().is_empty());
    }

    #[test]
    fn a_replaced_bond_never_inherits_the_mark() {
        let (old, new) = (e(PEER, 1), e(PEER, 9));
        // Marked, then the bond is replaced under the same identity and the device restarts
        // before the cleared list reached the file: the stale file still marks the old keys.
        let mut t = TrustList::new();
        t.stored(&[old]);
        t.paired(PEER, true, Some(&[old]));
        let mut f = [0u8; TRUST_FILE_MAX];
        let n = t.take_file(&mut f).unwrap();
        let mut t = TrustList::new();
        t.loaded(&decode_trust(&f[..n]).unwrap());
        t.stored(&[new]);
        assert!(t.is_stored(&PEER));
        assert!(!t.is_trusted(&PEER), "other keys: not trusted");
        assert!(!t.any_trusted());
        // The other order at boot: the store first.
        let mut t = TrustList::new();
        t.stored(&[new]);
        t.loaded(&[old]);
        assert!(!t.is_trusted(&PEER));
        // While running: the store's bond changes keys, the mark no longer counts.
        let mut t = TrustList::new();
        t.paired(PEER, true, Some(&[old]));
        assert!(t.is_trusted(&PEER));
        t.stored(&[new]);
        assert!(!t.is_trusted(&PEER));
    }

    #[test]
    fn an_unreadable_store_drops_only_the_paired_mark() {
        let (p, o) = (e(PEER, 1), e(OTHER, 2));
        let mut t = TrustList::new();
        t.paired(PEER, true, Some(&[p, o]));
        t.paired(OTHER, true, Some(&[p, o]));
        let mut f = [0u8; TRUST_FILE_MAX];
        t.take_file(&mut f);
        // A pairing whose store read failed: that identity is neither stored nor trusted, the
        // other bond keeps its mark.
        t.paired(PEER, true, None);
        assert!(!t.is_stored(&PEER) && !t.is_trusted(&PEER));
        assert!(t.is_trusted(&OTHER));
        assert_eq!(t.marks(), &[o]);
        assert!(t.take_file(&mut f).is_some(), "the dropped mark is written");
    }

    #[test]
    fn the_file_list_is_kept_to_the_store() {
        let (p, o) = (e(PEER, 1), e(OTHER, 2));
        let mut t = TrustList::new();
        // Loaded before the store is known: intersected when it is.
        t.loaded(&[p, o, e(PEER, 3)]);
        assert_eq!(t.marks(), &[p, o]);
        assert!(!t.is_trusted(&PEER), "the store is not known yet");
        let mut f = [0u8; TRUST_FILE_MAX];
        assert_eq!(t.take_file(&mut f), None, "not a change");
        t.stored(&[o]);
        assert_eq!(t.marks(), &[o]);
        let n = t.take_file(&mut f).expect("dropped a mark: write");
        assert_eq!(decode_trust(&f[..n]).unwrap().as_slice(), &[o]);
        assert_eq!(t.take_file(&mut f), None);
        // A failed write is tried again.
        t.file_failed();
        assert!(t.take_file(&mut f).is_some());
        // Loaded after the store is known.
        let mut t = TrustList::new();
        t.stored(&[p]);
        t.loaded(&[p, o]);
        assert_eq!(t.marks(), &[p]);
    }

    #[test]
    fn the_trust_file_round_trips_and_refuses_damage() {
        let mut f = [0u8; TRUST_FILE_MAX];
        let n = encode_trust(&[], &mut f);
        assert_eq!(n, 10);
        assert!(decode_trust(&f[..n]).unwrap().is_empty());
        let marks: std::vec::Vec<TrustEntry> = (0..8u8)
            .map(|i| TrustEntry {
                id: [1, i, 2, 3, 4, 5, 0xc0],
                tag: [i, 1, 2, 3, 4, 5, 6, 7],
            })
            .collect();
        let n = encode_trust(&marks, &mut f);
        assert_eq!(n, TRUST_FILE_MAX);
        assert_eq!(TRUST_FILE_MAX, 130);
        assert_eq!(decode_trust(&f[..n]).unwrap().as_slice(), marks.as_slice());
        // The layout: the identity, then the tag.
        assert_eq!(&f[6..13], &[1, 0, 2, 3, 4, 5, 0xc0]);
        assert_eq!(&f[13..21], &[0, 1, 2, 3, 4, 5, 6, 7]);
        // The CRC is zlib's.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        // Any flipped bit, a cut or an added byte.
        for i in 0..n {
            for bit in 0..8 {
                let mut g = f;
                g[i] ^= 1 << bit;
                assert!(decode_trust(&g[..n]).is_err(), "byte {i} bit {bit}");
            }
        }
        for len in 0..n {
            assert!(decode_trust(&f[..len]).is_err(), "cut at {len}");
        }
        let mut long = f.to_vec();
        long.push(0);
        assert_eq!(decode_trust(&long), Err(TrustFileError::Length));
        // A count above the store's, even with a good CRC.
        let mut g = [0u8; 160];
        g[..4].copy_from_slice(&TRUST_MAGIC);
        g[4] = TRUST_VERSION;
        g[5] = 9;
        let body = 6 + 9 * TRUST_ENTRY_LEN;
        let c = crc32(&g[..body]);
        g[body..body + 4].copy_from_slice(&c.to_le_bytes());
        assert_eq!(decode_trust(&g[..body + 4]), Err(TrustFileError::Count));
        // Another version with a good CRC: the first format (no key tags) trusts nothing.
        let n = encode_trust(&[e(PEER, 1)], &mut f);
        f[4] = 1;
        let c = crc32(&f[..n - 4]);
        f[n - 4..n].copy_from_slice(&c.to_le_bytes());
        assert_eq!(decode_trust(&f[..n]), Err(TrustFileError::Version));
        // A version-1 file as written before (seven-byte entries).
        let mut v1 = std::vec![b'E', b'M', b'O', b'T', 1, 1];
        v1.extend_from_slice(&PEER);
        let c = crc32(&v1);
        v1.extend_from_slice(&c.to_le_bytes());
        assert_eq!(decode_trust(&v1), Err(TrustFileError::Version));
    }
}
