//! What the repeater keeps for its extension ([`crate::extension`]): the owner's switch, the
//! outstanding store, and when the extension is served next.
//!
//! The state sits in the role, not in the extension, so the rules hold whatever the extension
//! does. [`NoHost`] is the build without an extension: no byte, and every use of it compiles out.
//!
//! The steps that use the storage are methods of [`HostSlot`], not branches on
//! [`RepeaterExt::PRESENT`]: the compiler keeps the code of a future even behind a constant
//! `false`, so only a type whose methods are empty leaves it out of the image.

use core::cell::RefCell;
use core::fmt;

use heapless::{String, Vec};
use meshcore::consts::{PAYLOAD_TYPE_GRP_DATA, PH_TYPE_SHIFT};
use meshcore::identity::LocalIdentity;
use meshcore::mesh::MeshCtx;
use meshcore::packet::Packet;
use meshcore::radio::Radio;
use meshcore::transport_key::TransportKey;

use super::handler::Job;
use crate::ext::MAINTENANCE_IDLE;
use crate::ext::contention::packet_hash32;
use crate::extension::{ExtEnv, ExtStore, FwdCounters, HaltCause, Outgoing, RepeaterExt, Route};
use crate::role::{Slot, Sys};
use crate::roles::server::scope::send_flood_scoped;
use crate::storage::{Storage, StoreError};

/// Whether a remote admin may use `ext on` and `ext off`. If false only the local console may;
/// a remote admin can still read the state with `ext`.
pub(super) const REMOTE_MAY_SWITCH: bool = true;
/// Packets taken from the extension in one step of the role.
pub(super) const SENDS_PER_STEP: usize = 2;
/// Packet slots the extension leaves free, for the frame being received and the node's own
/// replies: an extension that sends too much must not stop the repeater.
const KEEP_FREE: usize = 4;
/// Longest [`Outgoing::delay_ms`]. A packet holds one of the few slots while it waits, and a
/// delay near half the range of the clock would count as already over.
const MAX_DELAY_MS: u32 = 60 * 60 * 1000;
/// The role wakes itself for the extension no sooner than this after no packet buffer was free,
/// or after two polls in a row asked for a store. Other events still serve it.
pub(super) const RETRY_MS: u32 = 1000;
/// The same after a poll that got nothing done.
pub(super) const IDLE_STEP_MS: u32 = 20;
/// Slots of the packet pool, so the most packets of the extension that can be queued.
const POOL: usize = 32;

/// Where the role keeps its own state about an extension: [`ExtHost`], or [`NoHost`] without
/// one. The role alone calls the methods.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait HostSlot: fmt::Debug + sealed::Sealed {
    /// The blank, all bytes zero.
    const BLANK: Self;
    /// Whether there is a state.
    const PRESENT: bool;
    /// The state.
    fn get(&self) -> Option<&ExtHost>;
    /// The state, mutably.
    fn get_mut(&mut self) -> Option<&mut ExtHost>;
    /// Reads the owner's switch and gives the extension its turn before the radio starts.
    async fn early_boot<X: RepeaterExt, S: Storage>(&mut self, ext: &mut X, storage: &mut S);
    /// Boots the extension: its state and its overlay.
    async fn boot<X: RepeaterExt, R: Radio, S: Storage>(
        &mut self,
        ext: &mut X,
        id: &LocalIdentity,
        radio: &R,
        storage: &mut S,
        sys: &mut Sys<'_>,
    );
    /// Stores the owner's switch, then what the extension staged. The extension handles its own
    /// errors.
    ///
    /// # Errors
    ///
    /// The switch could not be stored.
    async fn save<X: RepeaterExt, S: Storage>(
        &mut self,
        ext: &mut X,
        storage: &mut S,
    ) -> Result<(), StoreError>;
    /// The extension's last turn, after an outstanding store.
    async fn before_halt<X: RepeaterExt, S: Storage>(&mut self, ext: &mut X, storage: &mut S);
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::NoHost {}
    impl Sealed for super::ExtHost {}
}

/// No extension, no state.
#[derive(Clone, Copy, Debug)]
pub struct NoHost;

impl HostSlot for NoHost {
    const BLANK: Self = Self;
    const PRESENT: bool = false;
    fn get(&self) -> Option<&ExtHost> {
        None
    }
    fn get_mut(&mut self) -> Option<&mut ExtHost> {
        None
    }
    async fn early_boot<X: RepeaterExt, S: Storage>(&mut self, _: &mut X, _: &mut S) {}
    async fn boot<X: RepeaterExt, R: Radio, S: Storage>(
        &mut self,
        _: &mut X,
        _: &LocalIdentity,
        _: &R,
        _: &mut S,
        _: &mut Sys<'_>,
    ) {
    }
    async fn save<X: RepeaterExt, S: Storage>(
        &mut self,
        _: &mut X,
        _: &mut S,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    async fn before_halt<X: RepeaterExt, S: Storage>(&mut self, _: &mut X, _: &mut S) {}
}

/// The role's state about its extension. All bytes are zero when blank.
#[derive(Debug)]
pub struct ExtHost {
    /// The owner's switch was read, or set, since the node started.
    switch_known: bool,
    /// The owner switched the extension off: none of its hooks runs until the restart.
    pub(super) off: bool,
    /// What the volume says, for the next start.
    pub(super) off_stored: bool,
    /// A factory reset was asked for: no hook runs any more, nothing is written.
    pub(super) wiped: bool,
    /// The extension asked for its `persist`, which has not run yet.
    pub(super) persisting: bool,
    /// Its `persist` ran since the last poll.
    pub(super) stored: bool,
    /// The last poll asked for a `persist`.
    persisted_last: bool,
    /// Somebody asked for the restart that is due.
    pub(super) restart_asked: bool,
    /// The node powers off, which counts for more than a restart.
    pub(super) power_off: bool,
    /// The advert intervals the timers were last armed with, in the units of the CLI.
    pub(super) armed_flood_h: u16,
    pub(super) armed_local_min: u16,
    /// The earliest the role wakes itself for the extension.
    not_before: Option<u32>,
    /// An `ext on` or `ext off` that waits for its write.
    pub(super) switch: Slot<SwitchCmd>,
    /// [`packet_hash32`] of the extension's packets that may still be queued.
    sent: Vec<u32, POOL>,
}

impl HostSlot for ExtHost {
    const BLANK: Self = Self {
        switch_known: false,
        off: false,
        off_stored: false,
        wiped: false,
        persisting: false,
        stored: false,
        persisted_last: false,
        restart_asked: false,
        power_off: false,
        armed_flood_h: 0,
        armed_local_min: 0,
        not_before: None,
        switch: Slot::Empty,
        sent: Vec::new(),
    };
    const PRESENT: bool = true;
    fn get(&self) -> Option<&ExtHost> {
        Some(self)
    }
    fn get_mut(&mut self) -> Option<&mut ExtHost> {
        Some(self)
    }

    async fn early_boot<X: RepeaterExt, S: Storage>(&mut self, ext: &mut X, storage: &mut S) {
        self.read_switch(storage).await;
        if self.active() {
            ext.early_boot(&mut ExtStore::new(storage)).await;
        }
    }

    async fn boot<X: RepeaterExt, R: Radio, S: Storage>(
        &mut self,
        ext: &mut X,
        id: &LocalIdentity,
        radio: &R,
        storage: &mut S,
        sys: &mut Sys<'_>,
    ) {
        // For a platform that did not call `early_boot`.
        self.read_switch(storage).await;
        if !self.active() {
            return;
        }
        let mut env = ExtEnv {
            now_ms: sys.env.ms.millis(),
            uptime_secs: 0,
            // The platform vouches for a retained clock only after the boot.
            clock: (sys.env.rtc.now(), false),
            rng: &mut *sys.env.rng,
            identity: id,
            board: RefCell::new(&mut *sys.board),
            counters: FwdCounters::default(),
            airtime: &|len| radio.est_airtime_ms(len),
        };
        ext.boot(&mut ExtStore::new(storage), &mut env).await;
    }

    async fn save<X: RepeaterExt, S: Storage>(
        &mut self,
        ext: &mut X,
        storage: &mut S,
    ) -> Result<(), StoreError> {
        let mut r = Ok(());
        if let Some(off) = self.switch.as_ref().map(|c| c.off) {
            r = ExtStore::new(&mut *storage).write_off(off).await;
            if let Some(c) = self.switch.as_mut() {
                c.stored = Some(r.is_ok());
            }
            if r.is_ok() {
                self.off_stored = off;
            }
        }
        self.persist(ext, storage).await;
        r
    }

    async fn before_halt<X: RepeaterExt, S: Storage>(&mut self, ext: &mut X, storage: &mut S) {
        // A halt the platform decided on can come before the save of the last step.
        self.persist(ext, storage).await;
        if self.active() {
            ext.before_halt(&mut ExtStore::new(storage), self.halt_cause())
                .await;
        }
    }
}

impl ExtHost {
    /// Whether the hooks of the extension run.
    pub(super) const fn active(&self) -> bool {
        !self.off && !self.wiped
    }

    /// Reads the owner's switch, once per start. If it cannot be read the extension stays off: it
    /// must not run against the owner's order, and the repeater works without it.
    async fn read_switch<S: Storage>(&mut self, storage: &mut S) {
        if self.switch_known {
            return;
        }
        let read = ExtStore::new(storage).read_off().await;
        self.switch_known = true;
        self.off = read.unwrap_or(true);
        self.off_stored = read.unwrap_or(false);
    }

    /// Runs the extension's `persist` if it is outstanding.
    async fn persist<X: RepeaterExt, S: Storage>(&mut self, ext: &mut X, storage: &mut S) {
        if self.active() && self.persisting {
            ext.persist(&mut ExtStore::new(storage)).await;
            self.persisting = false;
            self.stored = true;
        }
    }

    /// Why the node halts now.
    const fn halt_cause(&self) -> HaltCause {
        if self.restart_asked && !self.power_off {
            HaltCause::OnRequest
        } else {
            HaltCause::Other
        }
    }

    /// Plans the role's own wake-ups after a poll and its sends, so an extension that always
    /// wants more cannot keep the node, or its flash, busy.
    pub(super) fn pace(&mut self, now: u32, persist: bool, sends: Sends) {
        let again = persist && self.persisted_last;
        self.persisted_last = persist;
        let wait = if sends.no_buffer || again {
            RETRY_MS
        } else if persist || sends.queued {
            0
        } else {
            IDLE_STEP_MS
        };
        self.not_before = (wait > 0).then(|| now.wrapping_add(wait));
    }

    /// When the role must step for the extension, whose own wish is `next_wake` (ms from now).
    pub(super) fn deadline(&self, now: u32, next_wake: Option<u32>) -> Option<u32> {
        if self.switch.as_ref().is_some() {
            return Some(now); // the reply is due
        }
        if !self.active() {
            return None;
        }
        let ms = if self.stored {
            0
        } else if self.persisting {
            RETRY_MS // the platform did not store; ask again, without a rush
        } else {
            next_wake?.min(MAINTENANCE_IDLE)
        };
        let at = now.wrapping_add(ms);
        Some(match self.not_before {
            Some(t) if (t.wrapping_sub(at) as i32) > 0 => t,
            _ => at,
        })
    }

    /// Queues `out` as a packet of this node; false if no buffer is free.
    pub(super) fn queue(&mut self, ctx: &mut MeshCtx<'_>, out: &OwnPacket) -> bool {
        if ctx.free_slots() <= KEEP_FREE {
            return false;
        }
        let Some(h) = ctx.obtain_new_packet() else {
            return false;
        };
        ctx.packet_mut(&h).clone_from(&out.packet);
        if self.sent.is_full() {
            // At most 31 of them can still be queued: this one holds a slot too.
            self.sent.retain(|&x| queued_at(ctx, |y| x == y).is_some());
        }
        let _ = self.sent.push(packet_hash32(&out.packet));
        // Each of these marks the packet as seen, so the node does not repeat it.
        match out.to {
            To::ZeroHop => ctx.send_zero_hop(h, None, out.delay_ms),
            To::Direct => {
                ctx.send_direct(h, &out.packet.path, out.packet.path_len, out.delay_ms);
            }
            To::Flood { scope, hash_size } => {
                send_flood_scoped(ctx, &scope, h, out.delay_ms, hash_size);
            }
        }
        true
    }

    /// Takes the extension's packets that still wait off the transmit queue.
    pub(super) fn drop_queued(&mut self, ctx: &mut MeshCtx<'_>) {
        while let Some(i) = queued_at(ctx, |h| self.sent.contains(&h)) {
            if !ctx.remove_outbound(i) {
                break;
            }
        }
        self.sent.clear();
    }
}

/// The first queued group datagram whose hash `pick` takes.
fn queued_at(ctx: &MeshCtx<'_>, pick: impl Fn(u32) -> bool) -> Option<usize> {
    (0..ctx.outbound_total()).find(|&i| {
        ctx.outbound_packet(i)
            .is_some_and(|p| p.payload_type() == PAYLOAD_TYPE_GRP_DATA && pick(packet_hash32(p)))
    })
}

/// What became of the packets of one step.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Sends {
    /// At least one was queued.
    pub(super) queued: bool,
    /// One found no buffer.
    pub(super) no_buffer: bool,
}

/// A checked copy of an [`Outgoing`], which borrows the extension and so cannot be held while
/// the mesh is used.
pub(super) struct OwnPacket {
    packet: Packet,
    to: To,
    delay_ms: u32,
}

enum To {
    ZeroHop,
    /// Along the path in the packet.
    Direct,
    /// The null key is an unscoped flood.
    Flood {
        scope: TransportKey,
        hash_size: u8,
    },
}

impl OwnPacket {
    /// `None` if the payload, the route or the delay is not valid.
    pub(super) fn new(out: &Outgoing<'_>) -> Option<Self> {
        let mut packet = Packet::new();
        packet.header = PAYLOAD_TYPE_GRP_DATA << PH_TYPE_SHIFT;
        if out.payload.is_empty() || out.delay_ms > MAX_DELAY_MS {
            return None;
        }
        packet
            .payload
            .get_mut(..out.payload.len())?
            .copy_from_slice(out.payload);
        packet.payload_len = u8::try_from(out.payload.len()).ok()?;
        let to = match out.route {
            Route::ZeroHop => To::ZeroHop,
            Route::Direct { path, path_len } => {
                if !Packet::is_valid_path_len(path_len) {
                    return None;
                }
                packet.path_len = path_len;
                let n = packet.path_byte_len();
                packet.path.get_mut(..n)?.copy_from_slice(path.get(..n)?);
                To::Direct
            }
            Route::Flood { scope, hash_size } => {
                // The mesh takes the null key for "no scope": a scoped packet must not leave
                // its region because its key is missing.
                if !(1..=3).contains(&hash_size) || scope.is_some_and(|k| k.is_null()) {
                    return None;
                }
                To::Flood {
                    scope: scope.unwrap_or_default(),
                    hash_size,
                }
            }
        };
        Some(Self {
            packet,
            to,
            delay_ms: out.delay_ms,
        })
    }
}

/// An `ext on` or `ext off` whose reply waits for the write.
#[derive(Debug)]
pub(crate) struct SwitchCmd {
    /// What to store.
    pub(super) off: bool,
    /// Whether it was stored; `None` until the write was tried.
    pub(super) stored: Option<bool>,
    /// The request tag, reflected in the reply.
    pub(super) tag: String<3>,
    /// The remote admin's command; `None` for the local console.
    pub(super) job: Option<Job>,
}

impl SwitchCmd {
    /// The reply, once the write was tried; `off_now`: the extension is off at present.
    pub(super) fn reply(&self, off_now: bool) -> &'static str {
        match (self.off, self.stored == Some(true)) {
            (true, true) => "OK",
            (true, false) => "Error: not saved, off only until the restart",
            (false, true) if off_now => "OK - on after the restart",
            (false, true) => "OK",
            (false, false) => "Error: not saved, try again",
        }
    }
}
