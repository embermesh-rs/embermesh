//! The mesh loop: boot a role in place, then step it forever.

use em_radio::{DamagedSlot, RadioControl};
use embassy_futures::select::{Either, select};
use embassy_futures::yield_now;
use embassy_time::Timer;
use embermesh::board::Board;
use embermesh::clock::WallClock;
use embermesh::datastore::{
    SHUTDOWN_LOW_VOLTAGE, SHUTDOWN_USER, clear_bond_erase_pending, save_shutdown_reason,
    set_bond_erase_pending,
};
use embermesh::effects::SaveMask;
use embermesh::extension::crash::{LeftOut, Start};
use embermesh::link::{CompanionLink, Console};
use embermesh::prefs::NodePrefs;
use embermesh::radio_ctl::RadioCtl;
use embermesh::role::{
    BootCfg, BootInPlace, BootReport, Driver, DumpSink, Halt, MeshEvent, PerformReport, Persist,
    Role, RoleInfo, RoleKind, Sys, perform_with_console,
};
use embermesh::storage::{Storage, StorageUsage, StoreError};
use embermesh::ui::UiSnap;
use meshcore::dispatcher::Env;
use meshcore::rng::{CryptoRng, Rng};
use meshcore::time::{MillisClock, RtcClock};

use crate::clock::RetainedSink;
use crate::signals::{EmbassyMillis, MESH, MeshSignals, publish_find};
use crate::storage::LfsStore;
use crate::storage::device::BlockDevice;

/// The longest the loop sleeps without a wake or a role deadline, in ms. The firmware's
/// watchdog feeder expects the loop heartbeat at least this often.
pub const MAX_SLEEP_MS: u32 = 10_000;

/// Everything the loop lends a role for one step.
pub struct MeshIo<'a> {
    /// The millisecond clock.
    pub ms: &'a EmbassyMillis,
    /// The wall clock, mirrored to retained RAM.
    pub wall: &'a mut WallClock<EmbassyMillis, RetainedSink>,
    /// Jitter RNG (not for keys).
    pub rng: &'a mut dyn Rng,
    /// The companion link.
    pub link: &'a mut dyn CompanionLink,
    /// The console.
    pub console: &'a mut dyn Console,
    /// Board facts.
    pub board: &'a mut dyn Board,
    /// Radio settings.
    pub radio: &'a mut dyn RadioCtl,
}

impl MeshIo<'_> {
    /// The per-step system handle for the role.
    pub fn sys(&mut self) -> Sys<'_> {
        Sys {
            env: Env {
                ms: self.ms,
                rtc: &mut *self.wall,
                rng: &mut *self.rng,
            },
            link: &mut *self.link,
            console: &mut *self.console,
            board: &mut *self.board,
            radio: &mut *self.radio,
        }
    }
}

/// Storage that must be readied before the node halts.
pub trait PrepareHalt {
    /// Called once, just before [`MeshHooks::halt`]: power down external devices. Default:
    /// nothing.
    fn prepare_for_halt(&mut self) {}
}

impl<I: BlockDevice, E: BlockDevice> PrepareHalt for LfsStore<I, E> {
    /// Powers down the external device, if any (the internal flash needs nothing).
    fn prepare_for_halt(&mut self) {
        if let Some(e) = self.ext_mut() {
            e.power_down();
        }
    }
}

/// Largest file [`MeshHooks::take_platform_file`] can hand over.
#[cfg(any(test, feature = "sd"))]
pub const PLATFORM_FILE_MAX: usize = 256;

/// Platform actions around the loop.
pub trait MeshHooks {
    /// After every step: publish a changed BLE name, beat the heartbeat, store the retained
    /// clock (the time shown, and `slew_lead_secs`, the whole seconds of a backward slew still to
    /// run, so a reset in the middle of it resumes it), cache the storage usage.
    fn after_step(&mut self, prefs: &NodePrefs, now_secs: u32, slew_lead_secs: u32);

    /// Whether the UI wants a snapshot now (the hook throttles; the default never does).
    fn ui_due(&mut self) -> bool {
        false
    }

    /// The UI snapshot the role filled after a step for which [`ui_due`](Self::ui_due) said yes,
    /// with the wall clock.
    fn on_ui(&mut self, _snap: &UiSnap, _rtc_now: u32) {}

    /// Once per iteration, after the step, with the role's on-device chat UI side (only roles
    /// that have one): the platform hands it to the UI bridge
    /// ([`UiBridge::exchange`](crate::ui_bridge::UiBridge::exchange)). Default: nothing.
    #[cfg(any(test, feature = "ui"))]
    fn ui_exchange(&mut self, _role: &mut dyn embermesh::ui_tap::UiRole, _sys: &mut Sys<'_>) {}

    /// Once at a halt, before [`announce_halt`](Self::announce_halt), with the role's on-device
    /// UI side: one last exchange, so the platform can take the final state (the T-Deck asks
    /// for a last contacts and channels snapshot here, which its storage task then writes during
    /// the hold). Default: nothing.
    #[cfg(any(test, feature = "ui"))]
    fn ui_halt_exchange(&mut self, _role: &mut dyn embermesh::ui_tap::UiRole, _sys: &mut Sys<'_>) {}

    /// After the step and the UI exchange: a small platform-owned file to write now (the
    /// T-Deck's SD rollback counters). The hook fills `buf` and returns the path and length;
    /// the loop replaces the file atomically in the node's store and reports the result with
    /// [`platform_file_written`](Self::platform_file_written). Default: none.
    #[cfg(any(test, feature = "sd"))]
    fn take_platform_file(
        &mut self,
        _buf: &mut [u8; PLATFORM_FILE_MAX],
    ) -> Option<(&'static str, usize)> {
        None
    }

    /// The outcome of the write [`take_platform_file`](Self::take_platform_file) asked for.
    #[cfg(any(test, feature = "sd"))]
    fn platform_file_written(&mut self, _ok: bool) {}

    /// At a factory reset, before the volume is formatted and with the erase-pending marker
    /// set: erase the BLE bonds (the bond region and the stack's copy). A failure must not
    /// return: abort, so the marker stays and the next boot retries.
    fn on_factory_reset(&mut self) {}

    /// After a `perform` (and a successful `Storage::usage`): the volume usage, to cache for
    /// the board's `storage_kb`.
    fn on_storage_usage(&mut self, _usage: StorageUsage) {}

    /// A halt the platform itself asks for (the on-screen UI's power-off or BLE DFU), checked
    /// after every step. It is merged with the role's halt, a power-off winning over a reboot,
    /// and goes through the same shutdown-reason and [`PrepareHalt`] path. Default: none.
    fn take_halt(&mut self) -> Option<Halt> {
        None
    }

    /// Called once with the halt that is about to run, before [`halt`](Self::halt), while the
    /// executor still runs: start whatever needs the other tasks (a low-battery screen the display
    /// task draws). Returns how long, in ms, the loop should keep running for it at most; default
    /// 0. With the card store (feature `sd`) the loop stops waiting early once
    /// `halt_hold_done` says so.
    fn announce_halt(&mut self, _h: Halt) -> u32 {
        0
    }

    /// Polled while the loop holds for [`announce_halt`](Self::announce_halt): `true` ends the
    /// hold early (the work it waited for is done). Default `false`: the full hold.
    #[cfg(any(test, feature = "sd"))]
    fn halt_hold_done(&mut self) -> bool {
        false
    }

    /// Acts on a halt (reboot, bootloader, power off); never returns.
    fn halt(&mut self, h: Halt) -> !;
}

/// Gives the radio a slot for frames whose payload CRC failed, when `Ro` is a companion (the
/// only role that recovers text from them). Call once, before the role boots.
///
/// The test on [`RoleInfo::KIND`] is a constant, so on every other role the branch and the
/// slot's static are compiled out: the radio then has no slot and never captures.
pub fn attach_damaged_slot<Ro: RoleInfo>(ctl: &RadioControl) {
    if Ro::KIND == RoleKind::Companion {
        ctl.attach_damaged(damaged_slot());
    }
}

/// The one damaged-frame slot (260 bytes of `.bss`), linked only when a companion uses it.
fn damaged_slot() -> &'static DamagedSlot {
    static SLOT: DamagedSlot = DamagedSlot::new();
    &SLOT
}

/// Gives the role's extension its early turn. The firmware calls it once, on the opened volume
/// and before it builds the radio, and says what kind of start it is. A role without an extension
/// does nothing here.
pub async fn early_boot<Ro: Role + BootInPlace<S>, S: Storage>(
    d: &mut Driver<Ro>,
    s: &mut S,
    start: Start,
) {
    if Ro::HAS_EXT {
        match start.left_out() {
            LeftOut::No => {}
            LeftOut::Crashes => {
                ::log::warn!("boot: too many unclean boots, this one runs without the extension");
            }
            LeftOut::Update => ::log::warn!("boot: OTA mode, without the extension"),
        }
    }
    d.role_mut().early_boot(s, start).await;
    #[cfg(any(test, feature = "ext-probe"))]
    if Ro::HAS_EXT {
        crate::ext_probe::crash_without_the_extension(s, start).await;
    }
}

/// Boots the role inside `d` (a blank in `.bss`) from `s`.
///
/// # Errors
///
/// The role's [`StoreError`] (device error, or no usable key from `id_rng`). On an error the
/// role is half-filled and must not be run.
pub async fn boot_role<Ro: Role + BootInPlace<S>, S: Storage>(
    d: &mut Driver<Ro>,
    s: &mut S,
    cfg: &BootCfg,
    io: &mut MeshIo<'_>,
    id_rng: &mut dyn CryptoRng,
) -> Result<BootReport, StoreError> {
    let r = d
        .role_mut()
        .boot_in_place(s, cfg, &mut io.sys(), id_rng)
        .await;
    match &r {
        Ok(rep) => ::log::info!(
            "boot: identity {}, prefs {}",
            rep.identity.label(),
            rep.prefs.source.label()
        ),
        Err(e) => ::log::error!("boot failed: {e}"),
    }
    r
}

/// Steps the role on every wake or deadline and performs its storage requests, forever.
///
/// Each pass: wait for a wake, the role's deadline or [`MAX_SLEEP_MS`]; step the role; run
/// `hooks.after_step`; perform the saves, blob read and format the step asked for (logging the
/// outcome; a failed contacts, channels or prefs save is re-armed by the companion role, any
/// other failure is not retried); then merge the role's halt with `hooks.take_halt()`. A due
/// power-off records its reason (`/shutdn`), `hooks.announce_halt` may hold the loop for a
/// moment, and `hooks.halt` acts.
pub async fn run_mesh<Ro: Role + Persist<S> + RoleInfo, S: Storage + PrepareHalt>(
    d: &mut Driver<Ro>,
    s: &mut S,
    io: &mut MeshIo<'_>,
    hooks: &mut dyn MeshHooks,
) -> ! {
    prime_caches(d, s, hooks).await;
    loop {
        if let Some(h) = mesh_iteration(d, s, io, hooks, &MESH).await {
            // A halt the platform asked for (the UI's power-off, a phone's DFU request) did not
            // go through the role's own halt path: write what the role still holds back.
            d.role_mut().note_halt(h);
            if !d.is_formatted()
                && let Err(e) = d.role_mut().flush_pending(s).await
            {
                ::log::warn!("halt: pending writes failed: {}", e.error);
            }
            record_halt_reason(s, h).await;
            #[cfg(any(test, feature = "ui"))]
            if let Some(u) = d.role_mut().ui_role() {
                hooks.ui_halt_exchange(u, &mut io.sys());
            }
            let hold = hooks.announce_halt(h);
            #[cfg(any(test, feature = "sd"))]
            hold_for(hooks, hold).await;
            #[cfg(not(any(test, feature = "sd")))]
            if hold > 0 {
                Timer::after_millis(u64::from(hold)).await;
            }
            s.prepare_for_halt();
            hooks.halt(h);
        }
        yield_now().await;
    }
}

/// How often [`hold_for`] asks whether the hold may end.
#[cfg(any(test, feature = "sd"))]
const HOLD_POLL_MS: u32 = 20;

/// Waits up to `ms` for [`MeshHooks::announce_halt`], ending early once
/// [`MeshHooks::halt_hold_done`] says so.
#[cfg(any(test, feature = "sd"))]
async fn hold_for(hooks: &mut dyn MeshHooks, ms: u32) {
    let mut left = ms;
    while left > 0 && !hooks.halt_hold_done() {
        let step = left.min(HOLD_POLL_MS);
        Timer::after_millis(u64::from(step)).await;
        left -= step;
    }
}

/// The halt that wins when the role and the platform each ask for one: a power-off (user or
/// low battery) beats a reboot, and the role's own halt comes first among equals.
fn merge_halt(role: Option<Halt>, platform: Option<Halt>) -> Option<Halt> {
    match (role, platform) {
        (Some(r), Some(p)) if !r.is_power_off() && p.is_power_off() => Some(p),
        (Some(r), _) => Some(r),
        (None, p) => p,
    }
}

/// Writes the shutdown reason before a power-off or a hibernation (`U` for the user, `L` for a low
/// battery), so the next boot can say why. Best effort: a failed write is logged and the node still
/// goes down. A reboot, and a low-battery power-off the app was already told about, record nothing.
async fn record_halt_reason<S: Storage>(s: &mut S, h: Halt) {
    let code = match h {
        Halt::PowerOff => SHUTDOWN_USER,
        // A hibernation leaves the same mark: the next boot goes by it (`hibernate_at_boot`).
        Halt::LowBattery | Halt::Hibernate => SHUTDOWN_LOW_VOLTAGE,
        // The app was told live; the next boot must not report it again (ZephCore).
        Halt::LowBatteryNotified | Halt::Reboot(_) => return,
    };
    if let Err(e) = save_shutdown_reason(s, code).await {
        ::log::warn!("shutdown reason {code:#04x} not saved: {e}");
    }
}

/// Primes the caches that otherwise wait for the first save: the volume usage the app reads
/// (`GET_BATT_AND_STORAGE`) and the room the role checks before adding a contact.
async fn prime_caches<Ro: Role + Persist<S>, S: Storage>(
    d: &mut Driver<Ro>,
    s: &mut S,
    hooks: &mut dyn MeshHooks,
) {
    d.role_mut().prime_storage(s).await;
    if let Ok(u) = s.usage().await {
        hooks.on_storage_usage(u);
    }
}

/// One pass of [`run_mesh`] on `sig`; returns the halt to act on, if one is due.
async fn mesh_iteration<Ro: Role + Persist<S> + RoleInfo, S: Storage>(
    d: &mut Driver<Ro>,
    s: &mut S,
    io: &mut MeshIo<'_>,
    hooks: &mut dyn MeshHooks,
    sig: &MeshSignals,
) -> Option<Halt> {
    let ev = wait_for_work(d, io.ms.millis(), sig).await;
    let step = d.step(ev, &mut io.sys());
    if Ro::HAS_FIND {
        publish_find(d.role().find_until_ms());
    }
    let now_secs = io.wall.now();
    hooks.after_step(
        d.role().prefs(),
        now_secs,
        io.wall.slew_remaining_ms() / 1000,
    );
    if hooks.ui_due() {
        let mut snap = UiSnap::default();
        let now = io.wall.now();
        d.role_mut().ui_snapshot(&mut snap, now);
        snap.tx_off = !io.radio.tx_gate().is_open();
        hooks.on_ui(&snap, now);
    }
    #[cfg(any(test, feature = "ui"))]
    if let Some(u) = d.role_mut().ui_role() {
        hooks.ui_exchange(u, &mut io.sys());
    }
    #[cfg(any(test, feature = "sd"))]
    write_platform_file(s, hooks).await;
    if !step.save.is_empty() || step.blob_read.is_some() || step.factory_reset || step.dump_log {
        if step.factory_reset {
            erase_bonds(s, hooks).await;
        }
        let mut sink = ConsoleSink {
            console: &mut *io.console,
            ms: io.ms,
            stalled_since: None,
            started: io.ms.millis(),
        };
        let rep = perform_with_console(d.role_mut(), &step, s, &mut sink).await;
        log_report(&rep);
        if Ro::HAS_EXT
            && let Err(e) = &rep.save
            && e.failed.contains(SaveMask::EXT)
        {
            // Apart from the other stores, so an image without an extension does not carry it. The
            // role tries an `ext off` once more before the halt.
            ::log::warn!("save failed: extension switch: {}", e.error);
        }
        if let Ok(u) = s.usage().await {
            hooks.on_storage_usage(u);
        }
    }
    merge_halt(step.halt, hooks.take_halt())
}

/// Writes the file the platform hands over, if any (see [`MeshHooks::take_platform_file`]).
#[cfg(any(test, feature = "sd"))]
async fn write_platform_file<S: Storage>(s: &mut S, hooks: &mut dyn MeshHooks) {
    let mut buf = [0u8; PLATFORM_FILE_MAX];
    let Some((path, n)) = hooks.take_platform_file(&mut buf) else {
        return;
    };
    let r = s
        .write_atomic(
            path,
            &mut embermesh::storage::SliceSource::new(&buf[..n.min(PLATFORM_FILE_MAX)]),
        )
        .await;
    if let Err(e) = &r {
        ::log::warn!("{path} not saved: {e}");
    }
    hooks.platform_file_written(r.is_ok());
}

/// How long a packet-log dump waits for the console to drain before it gives up.
const DUMP_STALL_MS: u32 = 3_000;
/// The longest a whole dump may take, so a reader that takes a few bytes at a time cannot hold
/// the mesh task for long.
const DUMP_TOTAL_MS: u32 = 60_000;
/// Pause between checks for console room while a dump waits.
const DUMP_POLL_MS: u64 = 5;

/// The packet-log dump's view of the console: takes only what the console's buffer has room
/// for, and waits (yielding to the USB task) for it to drain, up to [`DUMP_STALL_MS`] without
/// progress. A log is far larger than the buffer, and `Console::write` drops what does not fit.
struct ConsoleSink<'a> {
    console: &'a mut dyn Console,
    ms: &'a EmbassyMillis,
    /// When the sink last found the console full with no byte taken since.
    stalled_since: Option<u32>,
    /// When the dump began.
    started: u32,
}

impl ConsoleSink<'_> {
    fn out_of_time(&self) -> bool {
        self.ms.millis().wrapping_sub(self.started) >= DUMP_TOTAL_MS
    }
}

impl DumpSink for ConsoleSink<'_> {
    fn write(&mut self, data: &[u8]) -> usize {
        if self.out_of_time() {
            return 0;
        }
        let n = data.len().min(self.console.write_room());
        if n > 0 {
            self.console.write(&data[..n]);
            self.stalled_since = None;
        }
        n
    }

    async fn wait(&mut self) -> bool {
        if self.out_of_time() {
            return false;
        }
        let now = self.ms.millis();
        let since = *self.stalled_since.get_or_insert(now);
        if now.wrapping_sub(since) >= DUMP_STALL_MS {
            return false;
        }
        embassy_time::Timer::after_millis(DUMP_POLL_MS).await;
        true
    }
}

/// The bond erase of a factory reset, guarded by the persistent erase-pending marker: written
/// before the hook erases, cleared once the hook returned (a failed erase does not return, it
/// aborts, and the marker stays for the next boot, which retries; a power cut does the same).
/// It runs before `perform` formats the volume, because the format would drop the marker; the
/// format then also drops it if the clear failed. A marker that cannot be written is logged and
/// the erase goes ahead (the hook still records the volatile abort marker).
async fn erase_bonds<S: Storage>(s: &mut S, hooks: &mut dyn MeshHooks) {
    if let Err(e) = set_bond_erase_pending(s).await {
        ::log::warn!("factory reset: bond-erase marker not written: {e}");
    }
    hooks.on_factory_reset();
    if let Err(e) = clear_bond_erase_pending(s).await {
        ::log::warn!("factory reset: bond-erase marker not cleared: {e}");
    }
}

/// Sleeps until a wake, the role's deadline or [`MAX_SLEEP_MS`]; the event to step with.
async fn wait_for_work<Ro: Role>(d: &Driver<Ro>, now: u32, sig: &MeshSignals) -> MeshEvent {
    // Signed distance on the wrapping clock: at or before now means due.
    let ahead = d.next_wake(now).map(|at| at.wrapping_sub(now) as i32);
    let sleep_ms = match ahead {
        Some(delta) if delta <= 0 => return MeshEvent::TIMER | sig.take(),
        Some(delta) => delta.unsigned_abs().min(MAX_SLEEP_MS),
        None => MAX_SLEEP_MS,
    };
    match select(sig.wait(), Timer::after_millis(u64::from(sleep_ms))).await {
        Either::First(ev) => ev,
        Either::Second(()) => MeshEvent::TIMER | sig.take(),
    }
}

/// The stores a failed save is re-armed for (by the companion role). A failed `adv_blobs` write
/// keeps its records in RAM for the retry; a failed put (no room in the file) is dropped.
const RETRIED: SaveMask = SaveMask::PREFS
    .union(SaveMask::CONTACTS)
    .union(SaveMask::CHANNELS)
    .union(SaveMask::BLOBS);

/// Logs what `perform` did. Failures are warnings; nothing here depends on file content.
fn log_report(rep: &PerformReport) {
    match &rep.save {
        Ok(()) => ::log::debug!("saved"),
        Err(e) => {
            // Name each failed store and whether the role re-arms it (the companion does for
            // contacts, channels, prefs and the saved adverts; the other stores are not retried).
            for (bit, name) in [
                (SaveMask::PREFS, "prefs"),
                (SaveMask::CONTACTS, "contacts"),
                (SaveMask::CHANNELS, "channels"),
                (SaveMask::ACL, "acl"),
                (SaveMask::IDENTITY, "identity"),
                (SaveMask::REGIONS, "regions"),
                (SaveMask::BLOBS, "blobs"),
            ] {
                if e.failed.contains(bit) {
                    let retry = if RETRIED.contains(bit) {
                        "will retry"
                    } else {
                        "not retried"
                    };
                    ::log::warn!("save failed: {name}: {} ({retry})", e.error);
                }
            }
        }
    }
    match &rep.blob {
        None | Some(Ok(())) => {}
        Some(Err(e)) => ::log::warn!("blob read failed: {e}"),
    }
    match &rep.format {
        None => {}
        Some(Ok(())) => ::log::info!("factory reset: volume formatted"),
        Some(Err(e)) => ::log::warn!("factory reset: format failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::vec::Vec;

    use embassy_time::{Duration, MockDriver};
    use embermesh::effects::{BlobKey, Effects, RebootKind, SaveMask};
    use embermesh::prefs::NodePrefs;
    use embermesh::role::{IdentitySource, SaveFailed};
    use embermesh::storage::ram::{RamStorage, block_on};
    use embermesh::testkit::{BufConsole, FakeBoard, QueueLink, RecordingRadioCtl, XorShiftRng};
    use meshcore::identity::Identity;

    use super::*;
    use crate::signals::CLOCK_LOCK;

    /// A console with a small output buffer that reports its free room.
    struct Small(Vec<u8>, usize);

    impl Console for Small {
        fn read(&mut self, _buf: &mut [u8]) -> usize {
            0
        }
        fn write(&mut self, data: &[u8]) {
            self.0.extend_from_slice(data);
        }
        fn write_room(&self) -> usize {
            self.1 - self.0.len()
        }
    }

    #[test]
    fn dump_sink_takes_only_what_the_console_has_room_for() {
        let ms = EmbassyMillis;
        let mut con = Small(Vec::new(), 10);
        let mut sink = ConsoleSink {
            console: &mut con,
            ms: &ms,
            stalled_since: Some(0),
            started: ms.millis(),
        };
        assert_eq!(sink.write(b"0123456789abcdef"), 10);
        assert_eq!(sink.stalled_since, None, "progress clears the stall");
        assert_eq!(sink.write(b"abc"), 0, "full console: nothing is dropped");
        assert_eq!(sink.write(b""), 0);
        assert_eq!(con.0, b"0123456789");
    }

    #[test]
    fn dump_sink_gives_up_after_the_total_time() {
        let ms = EmbassyMillis;
        let mut con = Small(Vec::new(), 100);
        let mut sink = ConsoleSink {
            console: &mut con,
            ms: &ms,
            stalled_since: None,
            // Began a minute and a second ago.
            started: ms.millis().wrapping_sub(DUMP_TOTAL_MS + 1_000),
        };
        assert_eq!(sink.write(b"abc"), 0, "nothing is written once out of time");
        assert!(!block_on(sink.wait()));
        assert!(con.0.is_empty());
    }

    type Store = RamStorage<12, 6144>;

    impl PrepareHalt for Store {}

    #[derive(Debug, PartialEq, Eq, Clone)]
    enum Call {
        Save(SaveMask),
        Blob(BlobKey),
        Prime,
        NoteHalt(Halt),
        Flush,
    }

    /// A role that returns queued effects and records what the loop did to it.
    struct Fake {
        events: Vec<MeshEvent>,
        effects: VecDeque<Effects>,
        deadline: Option<u32>,
        echo_link: bool,
        calls: Vec<Call>,
        save_fails: bool,
        identity: Identity,
        prefs: NodePrefs,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                events: Vec::new(),
                effects: VecDeque::new(),
                deadline: None,
                echo_link: false,
                calls: Vec::new(),
                save_fails: false,
                identity: Identity::new([7; 32]),
                prefs: NodePrefs::default(),
            }
        }
    }

    impl Role for Fake {
        fn on_event(&mut self, ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
            self.events.push(ev);
            if self.echo_link {
                while let Some(f) = sys.link.try_recv() {
                    let _ = sys.link.try_send(&f);
                }
            }
            self.effects.pop_front().unwrap_or(Effects::NONE)
        }
        fn next_deadline(&self, _now: u32) -> Option<u32> {
            self.deadline
        }
        fn note_halt(&mut self, halt: Halt) {
            self.calls.push(Call::NoteHalt(halt));
        }
    }

    impl Persist<Store> for Fake {
        async fn save(&mut self, mask: SaveMask, _s: &mut Store) -> Result<(), SaveFailed> {
            self.calls.push(Call::Save(mask));
            if self.save_fails {
                Err(SaveFailed {
                    failed: mask,
                    error: StoreError::Io,
                })
            } else {
                Ok(())
            }
        }
        async fn prime_storage(&mut self, _s: &mut Store) {
            self.calls.push(Call::Prime);
        }
        async fn load_blob(&mut self, key: BlobKey, _s: &mut Store) -> Result<(), StoreError> {
            self.calls.push(Call::Blob(key));
            Ok(())
        }
        async fn flush_pending(&mut self, _s: &mut Store) -> Result<(), SaveFailed> {
            self.calls.push(Call::Flush);
            Ok(())
        }
    }

    impl RoleInfo for Fake {
        const KIND: embermesh::role::RoleKind = embermesh::role::RoleKind::Repeater;
        fn identity(&self) -> &Identity {
            &self.identity
        }
        fn prefs(&self) -> &NodePrefs {
            &self.prefs
        }
    }

    /// [`Fake`] under the companion's kind, for the damaged-slot test.
    struct FakeCompanion(Fake);

    impl RoleInfo for FakeCompanion {
        const KIND: embermesh::role::RoleKind = embermesh::role::RoleKind::Companion;
        fn identity(&self) -> &Identity {
            &self.0.identity
        }
        fn prefs(&self) -> &NodePrefs {
            &self.0.prefs
        }
    }

    #[test]
    fn only_a_companion_gets_a_damaged_slot() {
        let crate::port_radio::testchip::Rig { port, .. } = crate::port_radio::testchip::rig();
        let ctl = port.control();
        attach_damaged_slot::<Fake>(&ctl);
        assert!(!ctl.set_damaged_capture(true), "a repeater has no slot");
        let crate::port_radio::testchip::Rig { port, .. } = crate::port_radio::testchip::rig();
        let ctl = port.control();
        attach_damaged_slot::<FakeCompanion>(&ctl);
        assert!(ctl.set_damaged_capture(true), "a companion has one");
        assert!(ctl.set_damaged_capture(false));
        let _ = FakeCompanion(Fake::new()).identity();
    }

    #[derive(Default)]
    struct Hooks {
        steps: Vec<u32>,
        resets: u32,
        usage: Vec<StorageUsage>,
        /// What `take_halt` hands out next (a UI-originated halt).
        ui_halt: Option<Halt>,
        /// Makes the hook abort, as a failed bond erase does on the chip.
        abort_erase: bool,
        /// The platform file handed out next, and the write outcomes reported back.
        file: Option<(&'static str, Vec<u8>)>,
        written: Vec<bool>,
    }

    impl MeshHooks for Hooks {
        fn after_step(&mut self, _prefs: &NodePrefs, now_secs: u32, _lead: u32) {
            self.steps.push(now_secs);
        }
        fn on_factory_reset(&mut self) {
            self.resets += 1;
            if self.abort_erase {
                panic!("bond erase failed");
            }
        }
        fn on_storage_usage(&mut self, usage: StorageUsage) {
            self.usage.push(usage);
        }
        fn take_halt(&mut self) -> Option<Halt> {
            self.ui_halt.take()
        }
        fn take_platform_file(
            &mut self,
            buf: &mut [u8; PLATFORM_FILE_MAX],
        ) -> Option<(&'static str, usize)> {
            let (path, data) = self.file.take()?;
            buf[..data.len()].copy_from_slice(&data);
            Some((path, data.len()))
        }
        fn platform_file_written(&mut self, ok: bool) {
            self.written.push(ok);
        }
        fn halt(&mut self, h: Halt) -> ! {
            panic!("halt {h:?}");
        }
    }

    static STORED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    fn store_time(t: u32) {
        STORED.store(t, core::sync::atomic::Ordering::Relaxed);
    }

    /// The doubles behind a `MeshIo`.
    struct Doubles {
        ms: EmbassyMillis,
        wall: WallClock<EmbassyMillis, RetainedSink>,
        rng: XorShiftRng,
        link: QueueLink<8>,
        console: BufConsole<512>,
        board: FakeBoard,
        radio: RecordingRadioCtl,
    }

    impl Doubles {
        fn new() -> Self {
            Self {
                ms: EmbassyMillis,
                wall: WallClock::with_sink(
                    EmbassyMillis,
                    RetainedSink { store: store_time },
                    1_800_000_000,
                ),
                rng: XorShiftRng::default(),
                link: QueueLink::new(),
                console: BufConsole::new(),
                board: FakeBoard::default(),
                radio: RecordingRadioCtl::default(),
            }
        }
        fn io(&mut self) -> MeshIo<'_> {
            MeshIo {
                ms: &self.ms,
                wall: &mut self.wall,
                rng: &mut self.rng,
                link: &mut self.link,
                console: &mut self.console,
                board: &mut self.board,
                radio: &mut self.radio,
            }
        }
    }

    fn now_ms() -> u32 {
        EmbassyMillis.millis()
    }

    fn advance(ms: u64) {
        MockDriver::get().advance(Duration::from_millis(ms));
    }

    /// Polls `fut` once with a no-op waker (timers are driven by `advance`).
    fn poll_once<F: Future>(fut: &mut core::pin::Pin<&mut F>) -> Poll<F::Output> {
        fut.as_mut().poll(&mut Context::from_waker(Waker::noop()))
    }

    /// Runs one iteration to completion; panics if it would wait.
    fn run_now(
        d: &mut Driver<Fake>,
        s: &mut Store,
        io: &mut MeshIo<'_>,
        hooks: &mut Hooks,
        sig: &MeshSignals,
    ) -> Option<Halt> {
        let mut f = pin!(mesh_iteration(d, s, io, hooks, sig));
        match poll_once(&mut f) {
            Poll::Ready(h) => h,
            Poll::Pending => panic!("iteration is waiting"),
        }
    }

    struct World {
        d: Box<Driver<Fake>>,
        s: Store,
        x: Doubles,
        hooks: Hooks,
        sig: &'static MeshSignals,
        _g: std::sync::MutexGuard<'static, ()>,
    }

    fn world() -> World {
        let g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        MockDriver::get().reset();
        World {
            d: Box::new(Driver::new(Fake::new())),
            s: Store::new(),
            x: Doubles::new(),
            hooks: Hooks::default(),
            sig: Box::leak(Box::new(MeshSignals::new())),
            _g: g,
        }
    }

    /// One step of a scripted timeline over a single iteration future.
    enum Act {
        Poll,
        Advance(u64),
        Raise(MeshEvent),
    }

    impl World {
        /// Polls one iteration through `acts`; each result is `None` while the iteration
        /// waits and `Some(halt)` once it finished (the script stops there).
        fn timeline(&mut self, acts: &[Act]) -> Vec<Option<Option<Halt>>> {
            let mut io = self.x.io();
            let mut f = pin!(mesh_iteration(
                &mut self.d,
                &mut self.s,
                &mut io,
                &mut self.hooks,
                self.sig
            ));
            let mut out = Vec::new();
            for a in acts {
                match a {
                    Act::Poll => {}
                    Act::Advance(ms) => advance(*ms),
                    Act::Raise(ev) => self.sig.raise(*ev),
                }
                match poll_once(&mut f) {
                    Poll::Ready(h) => {
                        out.push(Some(h));
                        break;
                    }
                    Poll::Pending => out.push(None),
                }
            }
            out
        }

        fn pass(&mut self) -> Option<Halt> {
            let mut io = self.x.io();
            run_now(&mut self.d, &mut self.s, &mut io, &mut self.hooks, self.sig)
        }
    }

    #[test]
    fn wake_events_reach_the_role_and_the_hook_sees_the_clock() {
        let mut w = world();
        w.sig.raise(MeshEvent::LORA_RX);
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        let ev = w.d.role().events[0];
        assert!(ev.contains(MeshEvent::LORA_RX) && ev.contains(MeshEvent::LINK_RX));
        assert!(!ev.contains(MeshEvent::TIMER));
        assert_eq!(w.hooks.steps, [1_800_000_000]);
        assert!(w.d.role().calls.is_empty());
        // The wake bits were consumed.
        assert!(w.sig.take().is_empty());
    }

    #[test]
    fn link_frames_flow_through_the_io() {
        let mut w = world();
        w.d.role_mut().echo_link = true;
        w.x.link.connect();
        assert!(w.x.link.push_rx(&[1, 2, 3]));
        w.sig.raise(MeshEvent::LINK_RX);
        w.pass();
        assert_eq!(w.x.link.pop_tx().as_deref(), Some(&[1u8, 2, 3][..]));
    }

    #[test]
    fn a_due_deadline_steps_with_timer_without_waiting() {
        let mut w = world();
        advance(500);
        let now = now_ms();
        w.d.role_mut().deadline = Some(now);
        w.sig.raise(MeshEvent::GPS);
        assert_eq!(w.pass(), None);
        let ev = w.d.role().events[0];
        assert!(ev.contains(MeshEvent::TIMER) && ev.contains(MeshEvent::GPS));
        // A deadline already past, across the u32 wrap, is due too.
        w.d.role_mut().deadline = Some(now.wrapping_sub(5));
        w.pass();
        assert!(w.d.role().events[1].contains(MeshEvent::TIMER));
    }

    #[test]
    fn it_waits_for_the_deadline_then_steps_with_timer() {
        let mut w = world();
        w.d.role_mut().deadline = Some(now_ms() + 3_000);
        let out = w.timeline(&[Act::Poll, Act::Advance(2_999), Act::Advance(1)]);
        assert_eq!(out, [None, None, Some(None)]);
        assert!(w.d.role().events[0].contains(MeshEvent::TIMER));
    }

    #[test]
    fn it_wakes_early_on_a_raise() {
        let mut w = world();
        w.d.role_mut().deadline = Some(now_ms() + 5_000);
        let out = w.timeline(&[Act::Poll, Act::Raise(MeshEvent::TX_DONE)]);
        assert_eq!(out, [None, Some(None)]);
        let ev = w.d.role().events[0];
        assert!(ev.contains(MeshEvent::TX_DONE) && !ev.contains(MeshEvent::TIMER));
    }

    #[test]
    fn an_idle_role_still_steps_every_ten_seconds() {
        let mut w = world();
        w.d.role_mut().deadline = None;
        let out = w.timeline(&[
            Act::Poll,
            Act::Advance(u64::from(MAX_SLEEP_MS) - 1),
            Act::Advance(1),
        ]);
        assert_eq!(out, [None, None, Some(None)]);
        assert!(w.d.role().events[0].contains(MeshEvent::TIMER));
        assert_eq!(w.hooks.steps.len(), 1);
    }

    #[test]
    fn a_far_deadline_is_capped_at_ten_seconds() {
        let mut w = world();
        w.d.role_mut().deadline = Some(now_ms() + 600_000);
        let out = w.timeline(&[Act::Poll, Act::Advance(u64::from(MAX_SLEEP_MS))]);
        assert_eq!(out, [None, Some(None)]);
    }

    #[test]
    fn saves_blobs_and_format_run_in_order() {
        let mut w = world();
        let key = BlobKey([1, 2, 3, 4, 5, 6, 7]);
        w.d.role_mut().effects.push_back(Effects {
            save: SaveMask::PREFS | SaveMask::CONTACTS,
            blob_read: Some(key),
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        assert_eq!(
            w.d.role().calls,
            [
                Call::Save(SaveMask::PREFS | SaveMask::CONTACTS),
                Call::Blob(key)
            ]
        );
        assert_eq!(w.hooks.resets, 0);
        assert_eq!(w.s.formats, 0);
    }

    #[test]
    fn factory_reset_formats_and_calls_the_hook_once() {
        let mut w = world();
        w.d.role_mut().effects.push_back(Effects {
            save: SaveMask::PREFS,
            factory_reset: true,
            reboot: Some(RebootKind::Normal),
            ..Effects::NONE
        });
        w.d.role_mut().effects.push_back(Effects {
            save: SaveMask::PREFS,
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        assert_eq!(w.s.formats, 1);
        assert_eq!(w.hooks.resets, 1);
        assert_eq!(w.d.role().calls, [Call::Save(SaveMask::PREFS)]);
        // The volume is gone: the driver suppresses later saves and no second format runs.
        w.sig.raise(MeshEvent::LINK_RX);
        w.pass();
        assert_eq!(w.d.role().calls, [Call::Save(SaveMask::PREFS)]);
        assert_eq!(w.s.formats, 1);
        assert_eq!(w.hooks.resets, 1);
    }

    #[test]
    fn bond_erase_marker_is_set_during_the_erase_and_gone_after() {
        let mut w = world();
        w.d.role_mut().effects.push_back(Effects {
            factory_reset: true,
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        assert_eq!(w.hooks.resets, 1);
        let pending = block_on(embermesh::datastore::bond_erase_pending(&mut w.s));
        assert_eq!(pending, Ok(false));
    }

    #[test]
    fn a_failed_bond_erase_leaves_the_marker_for_the_next_boot() {
        let mut w = world();
        w.hooks.abort_erase = true;
        w.d.role_mut().effects.push_back(Effects {
            factory_reset: true,
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        let r = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| w.pass()));
        assert!(r.is_err(), "the hook aborted");
        // The volume was not formatted and the marker is still there.
        assert_eq!(w.s.formats, 0);
        let pending = block_on(embermesh::datastore::bond_erase_pending(&mut w.s));
        assert_eq!(pending, Ok(true));
    }

    #[test]
    fn usage_is_reported_at_boot_before_any_save() {
        let mut w = world();
        {
            let mut f = pin!(prime_caches(&mut w.d, &mut w.s, &mut w.hooks));
            assert!(matches!(poll_once(&mut f), Poll::Ready(())));
        }
        assert_eq!(w.hooks.usage.len(), 1);
        assert_eq!(w.hooks.usage[0].total_kb, 12 * 6);
        assert!(w.d.role().calls.contains(&Call::Prime));
    }

    #[test]
    fn a_failed_save_is_logged_not_retried_and_the_loop_goes_on() {
        let mut w = world();
        w.d.role_mut().save_fails = true;
        w.d.role_mut().effects.push_back(Effects {
            save: SaveMask::CONTACTS,
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        assert_eq!(w.d.role().calls.len(), 1);
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        // No retry without a new request.
        assert_eq!(w.d.role().calls.len(), 1);
        assert_eq!(w.hooks.steps.len(), 2);
    }

    #[test]
    fn the_halt_hold_ends_early_once_done_and_never_runs_past_its_bound() {
        struct H(Option<u32>);
        impl MeshHooks for H {
            fn after_step(&mut self, _prefs: &NodePrefs, _now_secs: u32, _lead: u32) {}
            fn halt_hold_done(&mut self) -> bool {
                self.0.is_some_and(|at| now_ms() >= at)
            }
            fn halt(&mut self, _h: Halt) -> ! {
                unreachable!()
            }
        }
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        MockDriver::get().reset();
        // Done after 100 ms of a 4 s hold.
        let mut h = H(Some(now_ms() + 100));
        let mut f = pin!(hold_for(&mut h, 4_000));
        let mut waited = 0;
        while poll_once(&mut f).is_pending() {
            advance(u64::from(HOLD_POLL_MS));
            waited += HOLD_POLL_MS;
            assert!(waited <= 4_000);
        }
        assert_eq!(waited, 100);
        // Never done: the full hold, no more.
        let mut never = H(None);
        let mut f = pin!(hold_for(&mut never, 130));
        let mut waited = 0;
        while poll_once(&mut f).is_pending() {
            advance(10);
            waited += 10;
            assert!(waited <= 1_000);
        }
        assert_eq!(waited, 130);
        // No hold at all.
        let mut h = H(None);
        let mut f = pin!(hold_for(&mut h, 0));
        assert!(poll_once(&mut f).is_ready());
    }

    #[test]
    fn reboot_halts_after_the_delay_and_power_off_wins() {
        let mut w = world();
        w.d.role_mut().effects.push_back(Effects {
            reboot: Some(RebootKind::Bootloader),
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        // Not before REBOOT_DELAY_MS.
        advance(1_999);
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        advance(1);
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), Some(Halt::Reboot(RebootKind::Bootloader)));
        // `world` holds the clock lock.
        drop(w);

        let mut w = world();
        w.d.role_mut().effects.push_back(Effects {
            reboot: Some(RebootKind::Normal),
            power_off: true,
            ..Effects::NONE
        });
        w.sig.raise(MeshEvent::LINK_RX);
        w.pass();
        // The halt deadline wakes the loop by itself.
        let out = w.timeline(&[Act::Poll, Act::Advance(2_000)]);
        assert_eq!(out, [None, Some(Some(Halt::PowerOff))]);
    }

    #[test]
    fn a_platform_halt_is_taken_after_the_step_and_merged() {
        // Alone: it is the halt, and it is taken once.
        let mut w = world();
        w.hooks.ui_halt = Some(Halt::PowerOff);
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), Some(Halt::PowerOff));
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        drop(w);

        // The step's saves are performed before the platform halt is handed on.
        let mut w = world();
        w.d.role_mut().effects.push_back(Effects {
            save: SaveMask::PREFS,
            ..Effects::NONE
        });
        w.hooks.ui_halt = Some(Halt::Reboot(RebootKind::BleOta));
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), Some(Halt::Reboot(RebootKind::BleOta)));
        assert_eq!(w.d.role().calls, [Call::Save(SaveMask::PREFS)]);
    }

    /// The role must know the kind of the halt before its last writes.
    #[test]
    fn the_role_learns_of_the_halt_before_it_flushes() {
        let mut w = world();
        w.d.role_mut().deadline = Some(now_ms());
        w.hooks.ui_halt = Some(Halt::PowerOff);
        let mut io = w.x.io();
        // The hook's `halt` never returns: here it panics.
        let end = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            let mut f = pin!(run_mesh(&mut w.d, &mut w.s, &mut io, &mut w.hooks));
            let _ = poll_once(&mut f);
        }));
        assert!(end.is_err(), "halted");
        assert_eq!(
            w.d.role().calls,
            [Call::Prime, Call::NoteHalt(Halt::PowerOff), Call::Flush]
        );
    }

    #[test]
    fn a_platform_file_is_written_once_and_reported() {
        let mut w = world();
        w.hooks.file = Some(("/sd_ctr", b"counters".to_vec()));
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        assert_eq!(w.hooks.written, [true]);
        let mut buf = [0u8; 16];
        let n = embermesh::storage::ram::block_on(w.s.read("/sd_ctr", 0, &mut buf)).unwrap();
        assert_eq!(&buf[..n], b"counters");
        // Nothing handed over: nothing written, nothing reported.
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(w.pass(), None);
        assert_eq!(w.hooks.written, [true]);
    }

    #[test]
    fn halts_merge_with_power_off_winning() {
        let reboot = Some(Halt::Reboot(RebootKind::Normal));
        let (off, low) = (Some(Halt::PowerOff), Some(Halt::LowBattery));
        assert_eq!(merge_halt(None, None), None);
        assert_eq!(merge_halt(reboot, None), reboot);
        assert_eq!(merge_halt(None, off), off);
        // A user power-off beats the role's pending reboot, and the reverse never downgrades.
        assert_eq!(merge_halt(reboot, off), off);
        assert_eq!(merge_halt(reboot, low), low);
        assert_eq!(merge_halt(off, reboot), off);
        // A hibernation is no power-off, and the role's own halt comes before a reboot.
        let hib = Some(Halt::Hibernate);
        assert_eq!(merge_halt(hib, reboot), hib);
        assert_eq!(merge_halt(hib, off), off);
        assert_eq!(merge_halt(off, hib), off);
        // Two power-offs: the role's reason stays.
        assert_eq!(merge_halt(low, off), low);
        assert_eq!(merge_halt(off, low), off);
    }

    #[test]
    fn the_shutdown_reason_follows_the_halt() {
        use embermesh::datastore::{SHUTDOWN_REASON, take_shutdown_reason};
        use embermesh::storage::Storage as _;
        use embermesh::storage::ram::block_on;
        for (h, want) in [
            (Halt::PowerOff, 0x55),
            (Halt::LowBattery, 0x4C),
            (Halt::Hibernate, 0x4C),
        ] {
            let mut s = Store::new();
            block_on(record_halt_reason(&mut s, h));
            assert_eq!(block_on(take_shutdown_reason(&mut s)), Ok(want));
        }
        // A reboot, and a low-battery power-off the app was told about, leave no marker.
        for h in [Halt::Reboot(RebootKind::Normal), Halt::LowBatteryNotified] {
            let mut s = Store::new();
            block_on(record_halt_reason(&mut s, h));
            assert_eq!(block_on(s.len(SHUTDOWN_REASON)), Err(StoreError::NotFound));
        }
        // A failing write is best effort: nothing panics and nothing is left over.
        let mut s = Store::new();
        s.fail_writes = 1;
        block_on(record_halt_reason(&mut s, Halt::LowBattery));
        assert_eq!(block_on(take_shutdown_reason(&mut s)), Ok(0));
    }

    /// The flash cannot be written: the mark in the retained RAM alone keeps a hibernating node
    /// down when its cell recovers a little without the load.
    #[test]
    fn a_failing_store_does_not_start_a_hibernating_node_early() {
        use embermesh::datastore::take_shutdown_reason;
        use embermesh::ext::low_batt::{Limits, hibernate_at_boot, was_hibernating};
        use embermesh::storage::ram::block_on;
        let mut s = Store::new();
        s.fail_writes = u32::MAX;
        block_on(record_halt_reason(&mut s, Halt::Hibernate));
        let code = block_on(take_shutdown_reason(&mut s)).unwrap_or(0);
        assert_eq!(code, 0);
        let lim = Limits::DEFAULT;
        let rebound = lim.sleep + 100;
        let down = |retained| hibernate_at_boot(rebound, &lim, was_hibernating(code, retained));
        assert!(down(true) && !down(false));
        // The mark in the flash alone does too, after a power loss.
        assert!(was_hibernating(SHUTDOWN_LOW_VOLTAGE, false));
    }

    /// A role that only boots, to see the boot call path.
    struct Booter {
        saw_key: bool,
        fail: bool,
    }

    impl Role for Booter {
        fn on_event(&mut self, _ev: MeshEvent, _sys: &mut Sys<'_>) -> Effects {
            Effects::NONE
        }
        fn next_deadline(&self, _now: u32) -> Option<u32> {
            None
        }
    }

    impl BootInPlace<Store> for Booter {
        async fn boot_in_place(
            &mut self,
            _storage: &mut Store,
            cfg: &BootCfg,
            sys: &mut Sys<'_>,
            id_rng: &mut dyn CryptoRng,
        ) -> Result<BootReport, StoreError> {
            if self.fail {
                return Err(StoreError::Corrupt);
            }
            let mut k = [0u8; 4];
            id_rng.fill_bytes(&mut k);
            self.saw_key = k != [0; 4] && cfg.adv_blob_slots == 20;
            // The role sees the same io the loop later uses.
            sys.radio.set_tx_power(9);
            Ok(BootReport {
                identity: IdentitySource::Generated,
                prefs: embermesh::datastore::PrefsLoad {
                    source: embermesh::datastore::PrefsSource::Defaults,
                    fault: None,
                    persisted: true,
                    radio_refused: false,
                },
            })
        }
    }

    struct Crypto(XorShiftRng);
    impl Rng for Crypto {
        fn fill_bytes(&mut self, d: &mut [u8]) {
            self.0.fill_bytes(d);
        }
    }
    impl CryptoRng for Crypto {}

    fn boot_cfg() -> BootCfg {
        BootCfg {
            firmware_version: "t",
            build_date: "d",
            manufacturer: "m",
            build: embermesh::prefs::BuildDefaults::default(),
            cli_caps: embermesh::cli::CliCaps::repeater(),
            build_epoch: 0,
            adv_blob_slots: 20,
        }
    }

    #[test]
    fn boot_role_fills_the_role_through_the_io() {
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut d = Driver::new(Booter {
            saw_key: false,
            fail: false,
        });
        let mut s = Store::new();
        let mut x = Doubles::new();
        let rep = embermesh::storage::ram::block_on(boot_role(
            &mut d,
            &mut s,
            &boot_cfg(),
            &mut x.io(),
            &mut Crypto(XorShiftRng::default()),
        ))
        .unwrap();
        assert_eq!(rep.identity, IdentitySource::Generated);
        assert!(d.role().saw_key);
        assert_eq!(x.radio.tx_dbm, Some(9));
    }

    #[test]
    fn boot_role_passes_the_error_on() {
        let _g = CLOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut d = Driver::new(Booter {
            saw_key: false,
            fail: true,
        });
        let mut s = Store::new();
        let mut x = Doubles::new();
        let r = embermesh::storage::ram::block_on(boot_role(
            &mut d,
            &mut s,
            &boot_cfg(),
            &mut x.io(),
            &mut Crypto(XorShiftRng::default()),
        ));
        assert_eq!(r.unwrap_err(), StoreError::Corrupt);
    }

    /// The real repeater role under the loop: boot in place, a CLI command over the console
    /// saves prefs, and `reboot` halts after the delay.
    #[test]
    fn real_repeater_role_runs_under_the_loop() {
        use embermesh::roles::repeater::RepeaterRole;
        use embermesh::testkit::QueueRadio;

        let mut w = world();
        let mut d = Box::new(Driver::new(RepeaterRole::blank(QueueRadio::<32>::new())));
        let rep = {
            let mut io = w.x.io();
            embermesh::storage::ram::block_on(boot_role(
                &mut d,
                &mut w.s,
                &boot_cfg(),
                &mut io,
                &mut Crypto(XorShiftRng::default()),
            ))
            .unwrap()
        };
        assert_eq!(rep.identity, IdentitySource::Generated);
        assert!(w.x.radio.tx_dbm.is_some(), "boot configured the radio");
        let writes = w.s.writes;

        let step = |w: &mut World, d: &mut Driver<RepeaterRole<QueueRadio<32>>>| {
            let mut io = w.x.io();
            let mut f = pin!(mesh_iteration(d, &mut w.s, &mut io, &mut w.hooks, w.sig));
            match poll_once(&mut f) {
                Poll::Ready(h) => h,
                Poll::Pending => panic!("waiting"),
            }
        };

        w.x.console.push_input(b"set name Zed\r");
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(step(&mut w, &mut d), None);
        assert!(w.s.writes > writes, "the prefs were saved");
        assert!(
            w.x.console.output_str().contains("OK"),
            "{}",
            w.x.console.output_str()
        );

        w.x.console.push_input(b"reboot\r");
        w.sig.raise(MeshEvent::LINK_RX);
        assert_eq!(step(&mut w, &mut d), None);
        advance(2_000);
        w.sig.raise(MeshEvent::TIMER);
        assert_eq!(step(&mut w, &mut d), Some(Halt::Reboot(RebootKind::Normal)));
        assert_eq!(w.hooks.steps.len(), 2 + 1);
    }

    use crate::storage::device::{FlashFault, RamBlockDevice};
    use core::sync::atomic::{AtomicU32, Ordering};

    static POWER_DOWNS: AtomicU32 = AtomicU32::new(0);

    /// A RAM device that counts `power_down` calls.
    struct Counting(RamBlockDevice<{ 4096 * 8 }>);

    impl BlockDevice for Counting {
        const BLOCK_SIZE: usize = <RamBlockDevice<{ 4096 * 8 }> as BlockDevice>::BLOCK_SIZE;
        const BLOCK_COUNT: usize = <RamBlockDevice<{ 4096 * 8 }> as BlockDevice>::BLOCK_COUNT;
        const READ_SIZE: usize = <RamBlockDevice<{ 4096 * 8 }> as BlockDevice>::READ_SIZE;
        const PROG_SIZE: usize = <RamBlockDevice<{ 4096 * 8 }> as BlockDevice>::PROG_SIZE;
        fn power_down(&mut self) {
            POWER_DOWNS.fetch_add(1, Ordering::Relaxed);
        }
        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
            self.0.read(off, buf)
        }
        fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
            self.0.write(off, data)
        }
        fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
            self.0.erase(off, len)
        }
    }

    #[test]
    fn lfs_store_powers_down_only_the_external_device() {
        let (mut with, _) = LfsStore::open(
            Counting(RamBlockDevice::new()),
            Some(Counting(RamBlockDevice::new())),
        );
        let before = POWER_DOWNS.load(Ordering::Relaxed);
        with.prepare_for_halt();
        assert_eq!(POWER_DOWNS.load(Ordering::Relaxed), before + 1);
        let (mut without, _) =
            LfsStore::<Counting, Counting>::open(Counting(RamBlockDevice::new()), None);
        without.prepare_for_halt();
        assert_eq!(POWER_DOWNS.load(Ordering::Relaxed), before + 1);
    }
}
