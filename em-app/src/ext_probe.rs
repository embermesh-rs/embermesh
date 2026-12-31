//! The extension of the `ext-probe` bench images: it uses every hook of a repeater extension in a
//! harmless way, and crashes on command, to test on a board what the host tests cannot show. Never
//! in a shipped image (feature `ext-probe`).
//!
//! It sends nothing on its own: one packet to the nodes in range for each `probe send` typed on
//! the local console. Its commands are in `docs/extensions.md`.

use core::cell::Cell;
use core::fmt::Write as _;

use embermesh::cli::LOCAL_REPLY_MAX;
use embermesh::extension::crash::{FAULT_CONSOLE_AT, LeftOut, Start};
use embermesh::extension::heapless::{String, Vec};
use embermesh::extension::{
    AdvertRx, CommitError, ExtCli, ExtEnv, ExtHost, ExtPoll, ExtStore, GroupRx, GuardRead,
    HaltCause, HopInfo, Outgoing, OverlayKey, PrefsOverlay, RepeaterExt, Route, RouteType, Section,
    SectionSource, SendResult, Sender,
};
use embermesh::sign_guard::RESERVED_SIGN_PREFIX;
use embermesh::storage::{Storage, StoreError};
use meshcore::crypto::encrypt_then_mac;
use meshcore::identity::{GroupChannel, Identity};
use meshcore::mesh::MAX_HASH_MATCHES;
use meshcore::packet::Packet;

/// The channel of `probe send`. A test key that everybody can read here: nothing on it is secret.
const CHANNEL: GroupChannel = GroupChannel {
    hash: [0x7B],
    secret: *b"ext-probe bench channel, no key!",
};
/// What `probe send` sends.
const TEXT: &[u8; 16] = b"ext-probe bench\0";
/// The channel hash, the MAC and one block.
const PAYLOAD_LEN: usize = 1 + 2 + TEXT.len();
/// The section group of the counter `probe commit` raises, and of the cause of the last halt.
const VALUE_GROUP: u8 = 0;
const HALT_GROUP: u8 = 1;
/// The stored cause of a halt.
const HALT_ASKED: u8 = 1;
const HALT_OTHER: u8 = 2;
/// The length of the guard record ([`Guard`]).
const GUARD_LEN: usize = 5;
/// Added to the number of an order: the starts hang, they do not crash.
const HANG: u8 = 0x80;

const USAGE: &str = "Error: probe [store|env|commit|overlay on|overlay off|send|restart|crash|\
                     crash-boot <1-5>|hang-boot [1-5]|secret <text>]";
const LOCAL_ONLY: &str = "Error: only on the local console";

// The usage text and the parser take one digit.
const _: () = assert!(FAULT_CONSOLE_AT == 5);

/// What became of the last `probe commit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Commit {
    /// None since the start. The all-zero value.
    None = 0,
    /// Stored, and read back the same.
    Good,
    /// Stored, but something else was read back.
    Differs,
    /// Not stored, or the flash cannot tell. With the reason.
    Failed(CommitError),
}

impl core::fmt::Display for Commit {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::None => f.write_str("none"),
            Self::Good => f.write_str("ok"),
            Self::Differs => f.write_str("read back wrong"),
            Self::Failed(CommitError::Unchanged(e)) => write!(f, "failed: {e}"),
            Self::Failed(CommitError::Unknown(e)) => write!(f, "failed, old or new: {e}"),
            Self::Failed(CommitError::IndexLost) => f.write_str("failed: index lost"),
        }
    }
}

/// The counter as it is stored, given out byte by byte.
struct Value([u8; 4]);

impl SectionSource for Value {
    fn len(&self, _id: u8) -> Option<usize> {
        Some(self.0.len())
    }

    fn read(&mut self, _id: u8, at: usize, out: &mut [u8]) -> usize {
        match (self.0.get(at), out.first_mut()) {
            (Some(b), Some(to)) => {
                *to = *b;
                1
            }
            _ => 0,
        }
    }
}

/// The extension. All bytes are zero when blank, as a role static needs.
#[derive(Debug)]
pub struct ExtProbe {
    /// How often each hook ran.
    channels: u32,
    data: u32,
    heard: u32,
    forwards: Cell<u32>,
    overlays: Cell<u32>,
    lines: u32,
    polls: u32,
    wakes: Cell<u32>,
    queued: u32,
    refused: u32,
    /// Starts since the guard record was first written.
    starts: u32,
    /// The unclean starts before this one.
    unclean: u8,
    /// The stored counter.
    value: u32,
    commit: Commit,
    /// Free blocks and all blocks of the volume, at the last look; no blocks: not known.
    space: (u32, u32),
    /// Why the last run halted ([`HALT_ASKED`], [`HALT_OTHER`]); 0 when not known.
    last_halt: u8,
    overlay: PrefsOverlay,
    overlay_changed: bool,
    want_commit: bool,
    want_send: bool,
    want_restart: bool,
    /// `probe crash-boot`, `probe hang-boot`: the order to store ([`Guard::order`]); 0 for none.
    want_crashes: u8,
    payload: [u8; PAYLOAD_LEN],
    /// What the node lent at the start and at the last poll.
    battery_mv: u16,
    airtime_ms: u32,
    signs: bool,
    random: bool,
    /// How the last advert or datagram came, and whether there was one.
    last_rx: AdvertRx,
    received_one: bool,
    uptime_secs: u32,
    clock: (u32, bool),
    received: u32,
}

impl ExtProbe {
    /// The blank for `firmware!`.
    pub const fn blank() -> Self {
        Self {
            channels: 0,
            data: 0,
            heard: 0,
            forwards: Cell::new(0),
            overlays: Cell::new(0),
            lines: 0,
            polls: 0,
            wakes: Cell::new(0),
            queued: 0,
            refused: 0,
            starts: 0,
            unclean: 0,
            value: 0,
            commit: Commit::None,
            space: (0, 0),
            last_halt: 0,
            overlay: PrefsOverlay::EMPTY,
            overlay_changed: false,
            want_commit: false,
            want_send: false,
            want_restart: false,
            want_crashes: 0,
            payload: [0; PAYLOAD_LEN],
            battery_mv: 0,
            airtime_ms: 0,
            signs: false,
            random: false,
            last_rx: AdvertRx {
                ts: 0,
                hop: HopInfo {
                    route: RouteType::Flood,
                    path_len: 0,
                },
                shared: false,
            },
            received_one: false,
            uptime_secs: 0,
            clock: (0, false),
            received: 0,
        }
    }

    /// Looks how full the volume is, for `probe store`.
    async fn look<S: Storage>(&mut self, st: &mut ExtStore<'_, S>) {
        self.space = match st.space().await {
            Ok(Some(s)) => (s.free, s.total),
            _ => (0, 0),
        };
    }

    /// Raises the stored counter, and reads it back.
    async fn store_value<S: Storage>(&mut self, st: &mut ExtStore<'_, S>) {
        let new = self.value.wrapping_add(1).to_le_bytes();
        self.commit = match st.commit_from(VALUE_GROUP, &[0], &mut Value(new)).await {
            Ok(()) => {
                let (mut same, mut part) = (true, [0; 3]);
                let read = st.read_section_parts(VALUE_GROUP, 0, &mut part, |at, part| {
                    same &= new.get(at..at + part.len()) == Some(part);
                });
                if read.await == Ok(new.len()) && same {
                    self.value = u32::from_le_bytes(new);
                    Commit::Good
                } else {
                    Commit::Differs
                }
            }
            Err(e) => {
                // Only the next start can tell which state is stored.
                self.want_restart |= matches!(e, CommitError::Unknown(_));
                Commit::Failed(e)
            }
        };
        self.look(st).await;
    }

    /// Adds how the last advert or datagram came.
    fn last_path(&self, reply: &mut String<LOCAL_REPLY_MAX>) -> core::fmt::Result {
        let AdvertRx { hop, shared, .. } = self.last_rx;
        if !self.received_one {
            return reply.write_str(", last path none");
        }
        write!(reply, ", last path {:#04x} ", hop.path_len)?;
        match hop.flood_hops() {
            Some(n) => write!(reply, "(flood, {n} hops"),
            None => reply.write_str("(direct"),
        }?;
        reply.write_str(if shared { ", shared)" } else { ")" })
    }

    /// Runs one command, the line without `probe`; the reply is written.
    fn command(&mut self, cmd: &[u8], from: Sender, reply: &mut String<LOCAL_REPLY_MAX>) -> ExtCli {
        let (mut persist, mut restart) = (false, None);
        // Each reply fits the buffer (a test fills every number); a longer one would be cut.
        let _ = match cmd {
            b"" => write!(
                reply,
                "> starts {} (failed {}), polls {}, wakes {}, lines {}, overlay {}, heard {}, \
                 channels {}, data {}, forwards {}, sent {}, refused {}",
                self.starts,
                self.unclean,
                self.polls,
                self.wakes.get(),
                self.lines,
                self.overlays.get(),
                self.heard,
                self.channels,
                self.data,
                self.forwards.get(),
                self.queued,
                self.refused,
            ),
            b"store" => {
                let (free, total) = self.space;
                let r = write!(
                    reply,
                    "> value {}, last commit {}, last halt {}",
                    self.value,
                    self.commit,
                    match self.last_halt {
                        HALT_ASKED => "asked for",
                        HALT_OTHER => "other",
                        _ => "unknown",
                    },
                );
                if total > 0 {
                    r.and_then(|()| write!(reply, ", free {free} of {total}"))
                } else {
                    r
                }
            }
            b"env" => {
                let _ = write!(
                    reply,
                    "> up {} s, clock {} ({}), battery {} mV, airtime {} ms, signing {}, \
                 random {}, received {}",
                    self.uptime_secs,
                    self.clock.0,
                    if self.clock.1 {
                        "trusted"
                    } else {
                        "not trusted"
                    },
                    self.battery_mv,
                    self.airtime_ms,
                    if self.signs { "ok" } else { "failed" },
                    if self.random { "ok" } else { "none" },
                    self.received,
                );
                self.last_path(reply)
            }
            _ if from != Sender::Local => reply.write_str(LOCAL_ONLY),
            b"commit" => {
                // The next poll asks for the store.
                self.want_commit = true;
                // Nothing is stored yet, so this promises nothing.
                reply.write_str("Trying, the result is in probe store")
            }
            b"overlay on" => {
                // Without its own local adverts the node only sends less.
                let set = self.overlay.set(OverlayKey::AdvertInterval, 0);
                self.overlay_changed = true;
                reply.write_str(if set.is_ok() { "OK" } else { "Error: refused" })
            }
            b"overlay off" => {
                self.overlay = PrefsOverlay::EMPTY;
                self.overlay_changed = true;
                reply.write_str("OK")
            }
            b"send" => {
                self.want_send = true;
                reply.write_str("OK - one packet, see probe")
            }
            b"restart" => {
                restart = Some(HaltCause::OnRequest);
                reply.write_str("OK - restarting")
            }
            b"crash" => panic!("ext-probe: crash asked for"),
            // It came whole although the console showed stars. Never the text itself.
            [b's', b'e', b'c', b'r', b'e', b't', b' ', text @ ..] => {
                write!(reply, "> {} characters", text.len())
            }
            _ => match failing_starts(cmd) {
                Some((n, how)) => {
                    self.want_crashes = n | how;
                    persist = true;
                    restart = Some(HaltCause::OnRequest);
                    let what = if how == HANG { "hang" } else { "crash" };
                    // The order is stored only after this reply, so it promises nothing.
                    write!(
                        reply,
                        "Restarting, then {n} start(s) {what} if the order can be stored"
                    )
                }
                None => reply.write_str(USAGE),
            },
        };
        ExtCli::Done { persist, restart }
    }
}

/// How many starts `crash-boot <n>` or `hang-boot [n]` asks for, and [`HANG`] or 0.
fn failing_starts(cmd: &[u8]) -> Option<(u8, u8)> {
    let (n, how) = match cmd.strip_prefix(b"crash-boot") {
        Some(n) => (n, 0),
        None => (cmd.strip_prefix(b"hang-boot")?, HANG),
    };
    match n {
        [] if how == HANG => Some((1, how)),
        [b' ', n @ b'1'..=b'5'] => Some((n - b'0', how)),
        _ => None,
    }
}

/// The guard record: the count of the starts, little-endian, and the order of `probe crash-boot`
/// or `probe hang-boot`. Both are here because replacing this record takes no block, so it works
/// on a full volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Guard {
    starts: u32,
    /// How many starts are still to fail, with [`HANG`] if they are to hang; 0 for no order.
    order: u8,
}

impl Guard {
    /// The stored record, or an empty one if there was never one. A record of the count alone,
    /// as an earlier probe image wrote it, has no order. `None` if the record cannot be read: the
    /// old count is lost, so nothing may be written over it.
    async fn read<S: Storage>(st: &mut ExtStore<'_, S>) -> Option<Self> {
        match st.read_guard::<GUARD_LEN>().await {
            GuardRead::Bytes([a, b, c, d, order]) => Some(Self {
                starts: u32::from_le_bytes([a, b, c, d]),
                order,
            }),
            GuardRead::NeverWritten => Some(Self {
                starts: 0,
                order: 0,
            }),
            GuardRead::Unreadable => match st.read_guard::<4>().await {
                GuardRead::Bytes(b) => Some(Self {
                    starts: u32::from_le_bytes(b),
                    order: 0,
                }),
                _ => None,
            },
        }
    }

    async fn write<S: Storage>(self, st: &mut ExtStore<'_, S>) -> Result<(), StoreError> {
        let [a, b, c, d] = self.starts.to_le_bytes();
        st.write_guard(&[a, b, c, d, self.order]).await
    }

    /// Counts one failing start off the order: [`HANG`] or 0 if this start is to fail.
    fn count_down(&mut self) -> Option<u8> {
        let n = (self.order & !HANG).checked_sub(1)?;
        let how = self.order & HANG;
        self.order = if n == 0 { 0 } else { n | how };
        Some(how)
    }

    /// Writes the record, then fails this start if `how` says so: only once the lower number is
    /// stored, so the node cannot fail for ever.
    async fn write_then_fail<S: Storage>(self, st: &mut ExtStore<'_, S>, how: Option<u8>) {
        if let Err(e) = self.write(st).await {
            ::log::warn!("ext-probe: guard record not written: {e}");
            return;
        }
        match how {
            Some(HANG) => hang(),
            Some(_) => panic!("ext-probe: crash of this start asked for"),
            None => {}
        }
    }
}

/// Stops for good, for the watchdog to end. Interrupts still run, as in a real endless loop.
fn hang() -> ! {
    #[cfg(test)]
    panic!("ext-probe: hang of this start asked for");
    #[cfg(not(test))]
    loop {
        core::hint::spin_loop();
    }
}

/// Fails a start without the extension, if `probe crash-boot` or `probe hang-boot` asked for that
/// many: the only way
/// from there to the fault console, which a node with a sound role never reaches.
/// [`early_boot`](crate::early_boot) calls it after the extension's turn.
///
/// # Panics
///
/// On purpose, see above.
pub async fn crash_without_the_extension<S: Storage>(storage: &mut S, start: Start) {
    // Not a start for an update: that one must get through.
    if start.left_out() != LeftOut::Crashes {
        return;
    }
    let mut st = ExtStore::new(storage);
    // The extension has not run, so the count of its starts stays as it is.
    if let Some(mut guard) = Guard::read(&mut st).await
        && let Some(how) = guard.count_down()
    {
        guard.write_then_fail(&mut st, Some(how)).await;
    }
}

/// Adds one to a counter of a hook that only reads.
fn count(c: &Cell<u32>) {
    c.set(c.get().wrapping_add(1));
}

impl RepeaterExt for ExtProbe {
    type Host = ExtHost;

    const SECRET_LINES: &'static [&'static [u8]] = &[b"probe secret "];

    async fn early_boot<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, unclean: u8) {
        self.unclean = unclean;
        let Some(mut guard) = Guard::read(st).await else {
            ::log::warn!("ext-probe: guard record not readable");
            return;
        };
        guard.starts = guard.starts.wrapping_add(1);
        self.starts = guard.starts;
        let how = guard.count_down();
        guard.write_then_fail(st, how).await;
    }

    async fn boot<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, env: &mut ExtEnv<'_>) {
        if let Err(e) = st.clean_up().await {
            ::log::warn!("ext-probe: not cleaned up: {e}");
        }
        let mut value = [0; 4];
        match st.read_section(VALUE_GROUP, 0, &mut value).await {
            Ok(4) => self.value = u32::from_le_bytes(value),
            Err(StoreError::NotFound) => {}
            other => ::log::warn!("ext-probe: value not read: {other:?}"),
        }
        let mut halt = [0; 1];
        if st.read_section(HALT_GROUP, 0, &mut halt).await == Ok(1) {
            self.last_halt = halt[0];
        }
        // The extension keeps no plain files: this removes what an earlier probe image left.
        if let Err(e) = st.remove_files(|_| false).await {
            ::log::warn!("ext-probe: old files not removed: {e}");
        }
        self.look(st).await;
        self.battery_mv = env.battery_mv();
        let sig = env.sign_reserved(RESERVED_SIGN_PREFIX);
        self.signs = sig.is_ok_and(|s| env.identity().verify(&s, RESERVED_SIGN_PREFIX));
        let mut block = [0; 16];
        if let Some(rng) = env.tested_rng() {
            rng.fill_bytes(&mut block);
        }
        self.random = block != [0; 16];
    }

    fn channels(&mut self, hash: u8, out: &mut Vec<GroupChannel, MAX_HASH_MATCHES>) {
        self.channels = self.channels.wrapping_add(1);
        if hash == CHANNEL.hash[0] {
            // A full list has no room for one more channel: the packet is then not for us.
            let _ = out.push(CHANNEL);
        }
    }

    fn on_group_data(&mut self, rx: &GroupRx<'_>, _data: &[u8]) {
        self.data = self.data.wrapping_add(1);
        self.last_rx = AdvertRx {
            ts: 0,
            hop: rx.hop_info(),
            shared: false,
        };
        self.received_one = true;
    }

    fn on_advert(&mut self, _id: &Identity, rx: &AdvertRx) {
        self.heard = self.heard.wrapping_add(1);
        self.last_rx = *rx;
        self.received_one = true;
    }

    fn allow_forward(&self, _p: &Packet) -> bool {
        count(&self.forwards);
        true
    }

    fn overlay(&self) -> &PrefsOverlay {
        count(&self.overlays);
        &self.overlay
    }

    fn cli(&mut self, line: &[u8], from: Sender, reply: &mut String<LOCAL_REPLY_MAX>) -> ExtCli {
        self.lines = self.lines.wrapping_add(1);
        match line.strip_prefix(b"probe") {
            Some(b"") => self.command(b"", from, reply),
            Some([b' ', cmd @ ..]) => self.command(cmd, from, reply),
            _ => ExtCli::NotMine,
        }
    }

    fn poll(&mut self, env: &mut ExtEnv<'_>) -> ExtPoll {
        self.polls = self.polls.wrapping_add(1);
        self.uptime_secs = env.uptime_secs();
        self.clock = env.clock();
        self.airtime_ms = env.airtime_ms(100);
        self.received = env.counters().packets.recv;
        ExtPoll {
            persist: self.want_commit,
            overlay_changed: core::mem::take(&mut self.overlay_changed),
            restart: core::mem::take(&mut self.want_restart).then_some(HaltCause::Other),
        }
    }

    fn next_wake(&self, _now_ms: u32) -> Option<u32> {
        count(&self.wakes);
        let work = self.want_commit || self.want_send || self.want_restart || self.overlay_changed;
        work.then_some(0)
    }

    fn next_send(&mut self) -> Option<Outgoing<'_>> {
        if !core::mem::take(&mut self.want_send) {
            return None;
        }
        self.payload[0] = CHANNEL.hash[0];
        encrypt_then_mac(&CHANNEL.secret, &mut self.payload[1..], TEXT);
        Some(Outgoing {
            payload: &self.payload,
            route: Route::ZeroHop,
            delay_ms: 0,
        })
    }

    fn on_sent(&mut self, r: SendResult) {
        let n = if r == SendResult::Queued {
            &mut self.queued
        } else {
            &mut self.refused
        };
        *n = n.wrapping_add(1);
    }

    async fn persist<S: Storage>(&mut self, st: &mut ExtStore<'_, S>) {
        if core::mem::take(&mut self.want_commit) {
            self.store_value(st).await;
        }
        let order = core::mem::take(&mut self.want_crashes);
        if order > 0 {
            match Guard::read(st).await {
                Some(guard) => {
                    match (Guard { order, ..guard }).write(st).await {
                        Ok(()) => {}
                        // Refused before anything was written.
                        Err(e @ StoreError::NoSpace) => {
                            ::log::warn!("ext-probe: crashes not stored: {e}");
                        }
                        // The record holds the old bytes or the new ones.
                        Err(e) => ::log::warn!("ext-probe: crashes may not be stored: {e}"),
                    }
                }
                None => ::log::warn!("ext-probe: crashes not stored: guard record not readable"),
            }
        }
    }

    async fn before_halt<S: Storage>(&mut self, st: &mut ExtStore<'_, S>, cause: HaltCause) {
        let code = match cause {
            HaltCause::OnRequest => HALT_ASKED,
            HaltCause::Other => HALT_OTHER,
        };
        let dirty = [Section {
            id: 0,
            data: &[code],
        }];
        if st.commit(HALT_GROUP, &dirty).await.is_err() {
            ::log::warn!("ext-probe: cause of the halt not stored");
        }
    }

    fn on_switched_off(&mut self) {
        ::log::warn!("ext-probe: switched off");
        self.payload.fill(0);
    }
}

#[cfg(test)]
mod rng_tests;
#[cfg(test)]
mod tests;
