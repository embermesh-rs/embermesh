//! The role interface: wake events, the per-step system handle, the `Role` and `Persist`
//! traits, and the `Driver` that turns role `Effects` into a `Step` for the platform.

use core::ops::{BitOr, BitOrAssign};

use meshcore::dispatcher::Env;
use meshcore::identity::Identity;
use meshcore::rng::CryptoRng;

use crate::board::Board;
use crate::cli::CliCaps;
use crate::datastore::PrefsLoad;
use crate::effects::{BlobKey, Effects, RebootKind, SaveMask};
use crate::ext::image_cal::{ImageCal, ImageCalStep};
use crate::extension::crash::Start;
use crate::link::{CompanionLink, Console};
use crate::prefs::{BuildDefaults, NodePrefs};
use crate::radio_ctl::RadioCtl;
use crate::storage::{Storage, StoreError};

/// Wake reasons; bit numbers follow ZephCore `mesh_events.h`. Hints only: a role services
/// everything that is due whatever the bits say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshEvent(u32);

impl MeshEvent {
    /// No event.
    pub const NONE: Self = Self(0);
    /// A frame was received by the radio.
    pub const LORA_RX: Self = Self(1 << 0);
    /// A transmission concluded.
    pub const TX_DONE: Self = Self(1 << 1);
    /// Companion frame, console bytes, link connect or disconnect.
    pub const LINK_RX: Self = Self(1 << 2);
    /// A `next_deadline` came due.
    pub const TIMER: Self = Self(1 << 3);
    /// Reserved for GPS.
    pub const GPS: Self = Self(1 << 4);
    // Bit 5 (TX_DRAIN) is folded into TIMER.
    /// The repeater's bridge transport has a packet (bit 6, unused in ZephCore since
    /// `MESH_EVENT_RTC_SAVE` was removed).
    pub const BRIDGE_RX: Self = Self(1 << 6);
    /// Number of the first role-private bit.
    pub const ROLE_BASE: u8 = 7;

    /// Role-private event `n` (bit `ROLE_BASE + n`).
    pub const fn role(n: u8) -> Self {
        Self(1 << (Self::ROLE_BASE + n))
    }

    /// Whether every bit of `o` is set.
    pub const fn contains(self, o: Self) -> bool {
        self.0 & o.0 == o.0
    }

    /// Whether no bit is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The raw bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Events from raw bits (for platforms that accumulate them in an atomic).
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }
}

impl BitOr for MeshEvent {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for MeshEvent {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Everything a role can reach for one step; rebuilt every step, never stored.
pub struct Sys<'a> {
    /// Millisecond clock, wall clock and RNG.
    pub env: Env<'a>,
    /// The companion link ([`crate::link::NullLink`] on servers).
    pub link: &'a mut dyn CompanionLink,
    /// USB or stdin bytes ([`crate::link::NullConsole`] if none).
    pub console: &'a mut dyn Console,
    /// Board facts.
    pub board: &'a mut dyn Board,
    /// Radio settings.
    pub radio: &'a mut dyn RadioCtl,
}

/// A firmware role driven by events.
pub trait Role {
    /// The role can run a find-me alert; the mesh task publishes it only when true.
    const HAS_FIND: bool = false;

    /// Whether the role was built with an extension ([`crate::extension`]): the platform then
    /// reports a failed [`SaveMask::EXT`]. The others keep the default, so their images do not
    /// carry it.
    const HAS_EXT: bool = false;

    /// Sync, never blocks. On any event, service everything due: link and console input,
    /// `mesh.poll`, `mesh.maintenance` when `ms_until_maintenance == Some(0)`, queued remote
    /// CLI, own timers. Spurious events are harmless. The returned [`Effects`] carries only
    /// `save`, `reboot`, `power_off`, `hibernate` and `factory_reset`.
    fn on_event(&mut self, ev: MeshEvent, sys: &mut Sys<'_>) -> Effects;

    /// Absolute wrapping-ms deadline: the soonest of the last `Wake::At` (`Wake::Now` is
    /// `now_ms`), `mesh.ms_until_maintenance` and the role's timers. `None` means idle.
    fn next_deadline(&self, now_ms: u32) -> Option<u32>;

    /// The platform vouches for the wall clock (`rtc_now`, UNIX seconds, at `now_ms`): it survived
    /// a warm reset in retained RAM. Server roles anchor their admin replay floor to it; others
    /// ignore it. Call it once after boot, never for a clock set by the mesh time sync.
    fn trust_clock(&mut self, _rtc_now: u32, _now_ms: u32) {}

    /// [`trust_clock`](Self::trust_clock) for a clock restored in the middle of a backward slew:
    /// it shows `shown`, which is ahead of the true time `target` by the lead left. The admin
    /// replay floor follows `target`, or an admin whose clock is right would be refused while the
    /// node's clock runs ahead; what is signed follows `shown`, which is never lowered. The
    /// default ignores `target`.
    fn trust_clock_slewing(&mut self, shown: u32, _target: u32, now_ms: u32) {
        self.trust_clock(shown, now_ms);
    }

    /// Fills `out` for the on-screen UI (`rtc_now` is the wall clock, UNIX seconds). Read only:
    /// it must not change what the role does. The default fills nothing.
    fn ui_snapshot(&mut self, _out: &mut crate::ui::UiSnap, _rtc_now: u32) {}

    /// The role's on-device chat UI side, if it has one (the companion). The default has none.
    #[cfg(any(test, feature = "ui-tap"))]
    fn ui_role(&mut self) -> Option<&mut dyn crate::ui_tap::UiRole> {
        None
    }

    /// The platform halts now, for `halt`: called right before [`Persist::flush_pending`], so a
    /// role that tells the kinds apart knows which it is, also when the platform decided on it.
    /// The default ignores it.
    fn note_halt(&mut self, _halt: Halt) {}

    /// When the find-me alert ends on the role's ms clock (bit 0 forced set); 0 = none.
    fn find_until_ms(&self) -> u32 {
        0
    }
}

/// An optional value whose "none" is the all-zero byte pattern.
///
/// `Option<T>` is not allowed in a blank role when `T` has a niche: the
/// compiler may encode `None` as a non-zero niche value (an `Option<enum>`, `Option<bool>` or an
/// `Option` of a struct holding a `&'static str` or a fieldless enum). `#[repr(u8)]` turns niche
/// layout off, and the explicit `Empty = 0` makes the zero tag mean "none", so a zeroed `Slot`
/// is `Empty`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Slot<T> {
    /// Nothing stored (the all-zero state).
    Empty = 0,
    /// A value.
    Full(T),
}

impl<T> Slot<T> {
    /// The value, if any.
    pub const fn as_ref(&self) -> Option<&T> {
        match self {
            Self::Empty => None,
            Self::Full(v) => Some(v),
        }
    }

    /// The value, mutably, if any.
    pub const fn as_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::Empty => None,
            Self::Full(v) => Some(v),
        }
    }

    /// Takes the value out, leaving `Empty`.
    pub fn take(&mut self) -> Option<T> {
        match core::mem::replace(self, Self::Empty) {
            Self::Empty => None,
            Self::Full(v) => Some(v),
        }
    }

    /// The value.
    ///
    /// # Panics
    ///
    /// If the slot is empty. A role fills its slots in `boot_in_place`; reading one earlier is a
    /// bug in the platform glue.
    pub fn get(&self) -> &T {
        self.as_ref().expect("role used before boot_in_place")
    }
}

/// Which firmware role a type implements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleKind {
    /// The app-facing companion.
    Companion,
    /// The repeater server.
    Repeater,
    /// The room server.
    RoomServer,
    /// The sensor server.
    Sensor,
    /// The KISS modem.
    KissModem,
    /// The WiFi + MQTT observer: reports every received packet and never transmits.
    Observer,
}

impl RoleKind {
    /// Whether this role may run its RX in duty-cycle mode (A1): the companion and the sensor.
    /// A repeater, room server or KISS modem always listens continuously, whatever `rx_dc` holds.
    pub const fn may_duty_cycle(self) -> bool {
        matches!(self, Self::Companion | Self::Sensor)
    }
}

/// Read access to what a platform needs from a booted role.
pub trait RoleInfo {
    /// Which role this is.
    const KIND: RoleKind;
    /// The node's public identity.
    fn identity(&self) -> &Identity;
    /// The node's prefs.
    fn prefs(&self) -> &NodePrefs;
}

/// Boots a role in place: fills an all-zero "blank" role (const-constructed in `.bss`) instead of
/// returning a large value.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait BootInPlace<S: Storage> {
    /// The first thing that runs on the volume: the platform calls it once, after it opened the
    /// storage and before it starts the radio and calls [`boot_in_place`](Self::boot_in_place). A
    /// repeater with an extension gives it its early turn here
    /// ([`RepeaterExt::early_boot`](crate::extension::RepeaterExt::early_boot)), unless the owner
    /// switched it off or this `start` goes without it
    /// ([`Start::left_out`](crate::extension::crash::Start::left_out)). It never fails: what goes wrong must not stop the node from starting.
    /// The other roles keep the default, which does nothing.
    async fn early_boot(&mut self, storage: &mut S, start: Start) {
        let _ = (storage, start);
    }

    /// Fills a blank role in place. No local larger than 1 KB; tables are loaded directly into
    /// `self`. Same semantics and errors as the role's `boot()`.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] as `boot()` does.
    async fn boot_in_place(
        &mut self,
        storage: &mut S,
        cfg: &BootCfg,
        sys: &mut Sys<'_>,
        id_rng: &mut dyn CryptoRng,
    ) -> Result<BootReport, StoreError>;
}

/// Some stores could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveFailed {
    /// Every store bit that failed.
    pub failed: SaveMask,
    /// The first error.
    pub error: StoreError,
}

/// Where a packet-log dump goes. A console may take fewer bytes than offered (its buffer is
/// small next to a 16 KiB log), so the dump writes in pieces and waits between them.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait DumpSink {
    /// Takes as much of `data` as fits now and returns how many bytes it took (0: full).
    fn write(&mut self, data: &[u8]) -> usize;

    /// Called after a write took nothing: waits a little for room. Returns false to give up
    /// (the reader is gone), which ends the dump.
    async fn wait(&mut self) -> bool;
}

/// A closure takes everything and never waits (tests, the host simulator).
impl<F: FnMut(&[u8])> DumpSink for F {
    fn write(&mut self, data: &[u8]) -> usize {
        self(data);
        data.len()
    }

    async fn wait(&mut self) -> bool {
        false
    }
}

/// Writes a role's stores.
#[allow(async_fn_in_trait)] // Single-core executors; no `Send` bound wanted (see `Storage`).
pub trait Persist<S: Storage> {
    /// Writes each store in `mask` the role owns (PREFS, CONTACTS, CHANNELS, ACL, IDENTITY =
    /// the staged identity, REGIONS) and ignores BONDS. Keeps going after a failure and
    /// reports every failed bit and the first error.
    ///
    /// # Errors
    ///
    /// [`SaveFailed`] if any store could not be written.
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed>;

    /// Writes now everything the role holds back for later (lazy writes, batched files). The
    /// platform calls it once, right before it halts (reboot, bootloader, power-off), so a halt
    /// it asked for itself (the UI's power-off, a phone's DFU request) loses nothing a halt the
    /// role asked for would not. Never after a factory reset ([`Driver::is_formatted`]).
    /// Roles that hold nothing back keep the default.
    ///
    /// # Errors
    ///
    /// [`SaveFailed`] if a store could not be written.
    async fn flush_pending(&mut self, storage: &mut S) -> Result<(), SaveFailed> {
        let _ = storage;
        Ok(())
    }

    /// Measures the free space the role's files need to be rewritten (once at boot; roles
    /// refresh it themselves after a save). Roles without a limit keep the default.
    async fn prime_storage(&mut self, storage: &mut S) {
        let _ = storage;
    }

    /// Reads the `adv_blobs` slot for `key` into the role, which completes the pending
    /// share/export on its next step. Roles without blobs keep the default.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] if the slot file could not be read.
    async fn load_blob(&mut self, key: BlobKey, storage: &mut S) -> Result<(), StoreError> {
        let _ = (key, storage);
        Ok(())
    }

    /// Streams the packet log to `out`, then the `log` reply the role held back (`Step::dump_log`).
    /// Roles without a packet log keep the default and write nothing.
    async fn dump_log<K: DumpSink + ?Sized>(&mut self, storage: &mut S, out: &mut K) {
        let _ = (storage, out);
    }
}

/// Build facts handed to a role's boot.
#[derive(Clone, Copy, Debug)]
pub struct BootCfg {
    /// Firmware version string (`ver`).
    pub firmware_version: &'static str,
    /// Build date string.
    pub build_date: &'static str,
    /// Board manufacturer string.
    pub manufacturer: &'static str,
    /// Kconfig-derived prefs defaults.
    pub build: BuildDefaults,
    /// What the CLI branches on.
    pub cli_caps: CliCaps,
    /// Build time, Unix seconds (`FIRMWARE_BUILD_EPOCH`).
    pub build_epoch: u32,
    /// Slots to create in a new `adv_blobs` file (100 on `/ext`, 20 otherwise).
    pub adv_blob_slots: u16,
}

/// Where the identity of a booted role came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentitySource {
    /// Read from the identity file.
    Loaded,
    /// The public key was recomputed from the stored private key.
    Recovered,
    /// A new identity was generated and saved.
    Generated,
    /// The stored identity was incoherent and replaced; `parked` says whether the old file was
    /// kept aside.
    ReplacedIncoherent {
        /// The old file was kept aside.
        parked: bool,
    },
}

impl IdentitySource {
    /// Plain text for the boot log line (`Debug` output is compiled out of release firmware).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Loaded => "loaded",
            Self::Recovered => "recovered (public key recomputed)",
            Self::Generated => "generated",
            Self::ReplacedIncoherent { parked: true } => "replaced (old file parked)",
            Self::ReplacedIncoherent { parked: false } => "replaced (old file not kept)",
        }
    }
}

/// What boot found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootReport {
    /// The identity's origin.
    pub identity: IdentitySource,
    /// How prefs loaded.
    pub prefs: PrefsLoad,
}

/// Delay between a reboot or power-off request and the platform acting on it, so the reply can
/// be transmitted first.
pub const REBOOT_DELAY_MS: u32 = 2000;

/// What the platform does once [`Step::halt`] is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Halt {
    /// Restart the chip.
    Reboot(RebootKind),
    /// Power the node off at the user's request (shutdown reason `U`, 0x55).
    PowerOff,
    /// Power the node off because the battery is low (shutdown reason `L`, 0x4C).
    LowBattery,
    /// Power the node off because the battery is low, after the app was told so live (the
    /// companion's v-contact notice): no shutdown reason is saved, so the next boot does not
    /// report it again (ZephCore `PowerPolicy`).
    LowBatteryNotified,
    /// Restart to wait for the battery (a server role's low-battery mode): the shutdown reason
    /// `L` tells the next boot to stay down, before its radio starts, until the resume limit.
    Hibernate,
}

impl Halt {
    /// Whether this halt powers the node off (a user power-off or a low battery), as opposed to
    /// restarting it. A power-off wins over a reboot.
    pub const fn is_power_off(self) -> bool {
        matches!(
            self,
            Self::PowerOff | Self::LowBattery | Self::LowBatteryNotified
        )
    }

    /// Whether this halt is a low-battery power-off (either kind): the platform shows its
    /// low-battery screen.
    pub const fn is_low_battery(self) -> bool {
        matches!(self, Self::LowBattery | Self::LowBatteryNotified)
    }
}

/// What the platform must do after one [`Driver::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Step {
    /// Stores to write now.
    pub save: SaveMask,
    /// Erase the volume (after the saves).
    pub factory_reset: bool,
    /// Act on this now.
    pub halt: Option<Halt>,
    /// Read this `adv_blobs` slot now (after the saves).
    pub blob_read: Option<BlobKey>,
    /// Stream the packet log to the console now (after the saves).
    pub dump_log: bool,
}

/// Wraps a [`Role`], applying the reboot delay and the factory-reset rules once for every
/// platform.
#[derive(Debug)]
pub struct Driver<Ro: Role> {
    role: Ro,
    /// The armed halt: deadline and what to do. A [`Slot`], not an `Option`, so that an all-zero
    /// driver is a valid unarmed one (`Halt` has niches).
    halt_at: Slot<(u32, Halt)>,
    formatted: bool,
    /// The radio image recalibration rule (runs only when the radio supports it).
    image_cal: ImageCal,
    /// The radio supported it at the last step, so the rule's deadline counts.
    cal_armed: bool,
}

impl<Ro: Role> Driver<Ro> {
    /// Wraps `role`.
    pub const fn new(role: Ro) -> Self {
        Self {
            role,
            halt_at: Slot::Empty,
            formatted: false,
            image_cal: ImageCal::new(),
            cal_armed: false,
        }
    }

    /// The volume was erased (a factory reset): nothing may be written to it any more.
    pub fn is_formatted(&self) -> bool {
        self.formatted
    }

    /// The role.
    pub fn role(&self) -> &Ro {
        &self.role
    }

    /// The role, mutably.
    pub fn role_mut(&mut self) -> &mut Ro {
        &mut self.role
    }

    /// Unwraps the role.
    pub fn into_role(self) -> Ro {
        self.role
    }

    /// Runs [`Role::on_event`] and debug-asserts that the role consumed its own `Effects`
    /// fields. After `factory_reset`, saves of later steps are suppressed (the volume is gone
    /// and must not be repopulated before the halt). The first reboot or power-off arms
    /// `halt_at = now + REBOOT_DELAY_MS` (power-off beats reboot, the deadline is kept);
    /// [`Step::halt`] is `Some` once that passes.
    pub fn step(&mut self, ev: MeshEvent, sys: &mut Sys<'_>) -> Step {
        let fx = self.role.on_event(ev, sys);
        debug_assert!(
            fx.advert.is_none()
                && !fx.discover_neighbors
                && fx.radio_reconfigure.is_none()
                && !fx.rearm_battery_alert
                && !fx.reset_shutdown_count,
            "role left role-consumed effects in its result: {fx:?}"
        );
        let now = sys.env.ms.millis();
        self.image_cal_step(now, sys);

        let save = if self.formatted {
            SaveMask::NONE
        } else {
            fx.save
        };
        let factory_reset = fx.factory_reset;
        if factory_reset {
            self.formatted = true;
        }

        let wanted = if fx.low_battery && fx.low_battery_quiet {
            Some(Halt::LowBatteryNotified)
        } else if fx.low_battery {
            Some(Halt::LowBattery)
        } else if fx.power_off {
            Some(Halt::PowerOff)
        } else if fx.hibernate {
            Some(Halt::Hibernate)
        } else {
            fx.reboot.map(Halt::Reboot)
        };
        if let Some(h) = wanted {
            match &mut self.halt_at {
                Slot::Empty => {
                    self.halt_at = Slot::Full((now.wrapping_add(REBOOT_DELAY_MS), h));
                }
                Slot::Full((_, cur)) => {
                    // A power-off (either kind) beats a reboot; the first power-off keeps its
                    // reason, and nothing downgrades it.
                    if h.is_power_off() && !cur.is_power_off() {
                        *cur = h;
                    }
                }
            }
        }

        let halt = match self.halt_at {
            Slot::Full((at, h)) if is_due(now, at) => Some(h),
            _ => None,
        };
        let blob_read = if self.formatted { None } else { fx.blob_read };
        Step {
            save,
            factory_reset,
            halt,
            blob_read,
            dump_log: fx.dump_log,
        }
    }

    /// Radio image recalibration: if the radio supports it and the rule is due, reads the board
    /// temperature (only then, on this task) and asks for a recalibration when the rule says so.
    fn image_cal_step(&mut self, now: u32, sys: &mut Sys<'_>) {
        self.cal_armed = sys.radio.image_cal_supported();
        if !self.cal_armed {
            return;
        }
        if !self.image_cal.due(now) {
            return;
        }
        let temp = sys.board.mcu_temperature_c();
        if let ImageCalStep::Recalibrate { from_c, to_c } = self.image_cal.on_reading(now, temp) {
            sys.radio.request_recalibrate(from_c, to_c);
        }
    }

    /// The soonest of the role's deadline, the pending halt and the image recalibration rule.
    /// When it is at or before `now_ms`, step again at once with [`MeshEvent::TIMER`].
    pub fn next_wake(&self, now_ms: u32) -> Option<u32> {
        let role = self.role.next_deadline(now_ms);
        let halt = self.halt_at.as_ref().map(|&(at, _)| at);
        let cal = self
            .cal_armed
            .then(|| now_ms.wrapping_add(self.image_cal.ms_until_due(now_ms)));
        soonest(now_ms, role, soonest(now_ms, halt, cal))
    }
}

/// The sooner of two optional deadlines on the wrapping clock.
fn soonest(now: u32, a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => {
            if (a.wrapping_sub(now) as i32) <= (b.wrapping_sub(now) as i32) {
                Some(a)
            } else {
                Some(b)
            }
        }
        (a, b) => a.or(b),
    }
}

/// Whether `deadline` is at or before `now` on the wrapping millisecond clock.
fn is_due(now: u32, deadline: u32) -> bool {
    (now.wrapping_sub(deadline) as i32) >= 0
}

/// What [`perform`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerformReport {
    /// The save outcome (`Ok` when nothing was to be saved).
    pub save: Result<(), SaveFailed>,
    /// The blob read outcome, `None` when none was asked.
    pub blob: Option<Result<(), StoreError>>,
    /// The format outcome, `None` when no factory reset was asked.
    pub format: Option<Result<(), StoreError>>,
}

// `Result` has no `Default`, so this cannot be derived.
impl Default for PerformReport {
    fn default() -> Self {
        Self {
            save: Ok(()),
            blob: None,
            format: None,
        }
    }
}

/// [`perform_with_console`] for a caller with no console: a requested packet-log dump goes
/// nowhere.
pub async fn perform<Ro: Persist<S>, S: Storage>(
    role: &mut Ro,
    step: &Step,
    storage: &mut S,
) -> PerformReport {
    perform_with_console(role, step, storage, &mut |_: &[u8]| {}).await
}

/// Saves, then reads a requested blob, then streams the packet log to `console`, then formats
/// (factory reset). The caller then performs `step.halt` (em-app: board reboot; em-host:
/// rebuild the node).
pub async fn perform_with_console<Ro: Persist<S>, S: Storage, K: DumpSink + ?Sized>(
    role: &mut Ro,
    step: &Step,
    storage: &mut S,
    console: &mut K,
) -> PerformReport {
    let mut report = PerformReport::default();
    if !step.save.is_empty() {
        report.save = role.save(step.save, storage).await;
    }
    if let Some(key) = step.blob_read {
        report.blob = Some(role.load_blob(key, storage).await);
    }
    if step.dump_log {
        role.dump_log(storage, console).await;
    }
    if step.factory_reset {
        report.format = Some(storage.format().await);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SliceSource;
    use crate::storage::ram::{RamStorage, block_on};
    use crate::testkit::Rig;

    /// A role that returns queued effects and an optional deadline.
    struct Script {
        fx: Effects,
        deadline: Option<u32>,
    }

    impl Role for Script {
        fn on_event(&mut self, _ev: MeshEvent, _sys: &mut Sys<'_>) -> Effects {
            core::mem::take(&mut self.fx)
        }
        fn next_deadline(&self, _now: u32) -> Option<u32> {
            self.deadline
        }
    }

    fn driver() -> Driver<Script> {
        Driver::new(Script {
            fx: Effects::NONE,
            deadline: None,
        })
    }

    #[test]
    fn slot_is_empty_at_tag_zero() {
        let mut s: Slot<(u32, Halt)> = Slot::Empty;
        assert_eq!(s.as_ref(), None);
        s = Slot::Full((5, Halt::PowerOff));
        assert_eq!(s.get(), &(5, Halt::PowerOff));
        if let Some((at, _)) = s.as_mut() {
            *at = 6;
        }
        assert_eq!(s.take(), Some((6, Halt::PowerOff)));
        assert_eq!(s, Slot::Empty);
        assert_eq!(s.take(), None);
    }

    #[test]
    #[should_panic(expected = "before boot_in_place")]
    fn empty_slot_get_is_a_bug() {
        let s: Slot<u8> = Slot::Empty;
        let _ = s.get();
    }

    #[test]
    fn mesh_event_ops() {
        let mut e = MeshEvent::LORA_RX | MeshEvent::TIMER;
        assert!(e.contains(MeshEvent::LORA_RX) && e.contains(MeshEvent::TIMER));
        assert!(!e.contains(MeshEvent::TX_DONE));
        e |= MeshEvent::role(2);
        assert_eq!(e.bits(), 1 | 8 | (1 << 9));
        assert!(MeshEvent::NONE.is_empty() && !e.is_empty());
        assert!(MeshEvent::default().is_empty());
    }

    #[test]
    fn image_cal_reads_the_temperature_only_when_due() {
        use crate::ext::image_cal::{IMAGE_CAL_CONFIRM_MS, IMAGE_CAL_POLL_MS};
        let mut rig = Rig::new();
        let mut d = driver();
        // Radio without the capability: never read, no deadline from the rule.
        d.step(MeshEvent::TIMER, &mut rig.sys());
        assert_eq!(rig.board.temp_reads, 0);
        assert_eq!(d.next_wake(0), None);

        rig.radio.image_cal = true;
        rig.clock.set(1000);
        d.step(MeshEvent::TIMER, &mut rig.sys());
        assert_eq!(rig.board.temp_reads, 1);
        assert_eq!(d.next_wake(1000), Some(1000 + IMAGE_CAL_POLL_MS));
        // Further steps before the hour do not read.
        rig.clock.set(1000 + IMAGE_CAL_POLL_MS - 1);
        d.step(MeshEvent::LINK_RX, &mut rig.sys());
        assert_eq!(rig.board.temp_reads, 1);

        // A big move: confirm after 15 s, then request, once.
        rig.board.temperature_c = Some(31.0);
        rig.clock.set(1000 + IMAGE_CAL_POLL_MS);
        d.step(MeshEvent::TIMER, &mut rig.sys());
        assert_eq!(rig.board.temp_reads, 2);
        assert!(rig.radio.recal_requests.is_empty());
        assert_eq!(
            d.next_wake(1000 + IMAGE_CAL_POLL_MS),
            Some(1000 + IMAGE_CAL_POLL_MS + IMAGE_CAL_CONFIRM_MS)
        );
        rig.clock
            .set(1000 + IMAGE_CAL_POLL_MS + IMAGE_CAL_CONFIRM_MS);
        d.step(MeshEvent::TIMER, &mut rig.sys());
        assert_eq!(rig.board.temp_reads, 3);
        assert_eq!(rig.radio.recal_requests.as_slice(), &[(25, 31)]);
    }

    #[test]
    fn image_cal_without_a_sensor_retries_later() {
        let mut rig = Rig::new();
        let mut d = driver();
        rig.radio.image_cal = true;
        rig.board.temperature_c = None;
        d.step(MeshEvent::TIMER, &mut rig.sys());
        assert_eq!(rig.board.temp_reads, 1);
        // Not a busy loop: the retry is seconds away.
        assert!(d.next_wake(0).unwrap() > 0);
        // And nothing is ever asked of the radio.
        for _ in 0..10 {
            let at = d.next_wake(rig.sys().env.ms.millis()).unwrap();
            rig.clock.set(at);
            d.step(MeshEvent::TIMER, &mut rig.sys());
        }
        assert_eq!(rig.board.temp_reads, 11);
        assert!(rig.radio.recal_requests.is_empty());
    }

    #[test]
    fn bridge_rx_has_a_bit_of_its_own() {
        assert_eq!(MeshEvent::BRIDGE_RX.bits(), 0x40);
        let fixed = [
            MeshEvent::LORA_RX,
            MeshEvent::TX_DONE,
            MeshEvent::LINK_RX,
            MeshEvent::TIMER,
            MeshEvent::GPS,
        ];
        let all = fixed.iter().fold(0, |a, e| a | e.bits());
        assert_eq!(all & MeshEvent::BRIDGE_RX.bits(), 0);
        assert!(MeshEvent::BRIDGE_RX.bits() < MeshEvent::role(0).bits());
    }

    #[test]
    fn reboot_halts_after_delay() {
        let mut rig = Rig::new();
        let mut d = driver();
        rig.clock.set(1000);
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        let s = d.step(MeshEvent::LINK_RX, &mut rig.sys());
        assert_eq!(s.halt, None);
        assert_eq!(d.next_wake(1000), Some(1000 + REBOOT_DELAY_MS));
        rig.clock.set(1000 + REBOOT_DELAY_MS - 1);
        assert_eq!(d.step(MeshEvent::TIMER, &mut rig.sys()).halt, None);
        rig.clock.set(1000 + REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::TIMER, &mut rig.sys()).halt,
            Some(Halt::Reboot(RebootKind::Normal))
        );
    }

    #[test]
    fn second_reboot_does_not_rearm() {
        let mut rig = Rig::new();
        let mut d = driver();
        rig.clock.set(10);
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        d.step(MeshEvent::NONE, &mut rig.sys());
        rig.clock.set(1500);
        d.role_mut().fx.reboot = Some(RebootKind::Bootloader);
        d.step(MeshEvent::NONE, &mut rig.sys());
        assert_eq!(d.next_wake(1500), Some(10 + REBOOT_DELAY_MS));
        rig.clock.set(10 + REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::NONE, &mut rig.sys()).halt,
            Some(Halt::Reboot(RebootKind::Normal))
        );
    }

    #[test]
    fn power_off_beats_reboot() {
        let mut rig = Rig::new();
        let mut d = driver();
        // Same step.
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        d.role_mut().fx.power_off = true;
        d.step(MeshEvent::NONE, &mut rig.sys());
        rig.clock.set(REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::NONE, &mut rig.sys()).halt,
            Some(Halt::PowerOff)
        );

        // Power-off arriving while a reboot is armed upgrades it, keeping the deadline.
        let mut d = driver();
        rig.clock.set(0);
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        d.step(MeshEvent::NONE, &mut rig.sys());
        rig.clock.set(500);
        d.role_mut().fx.power_off = true;
        d.step(MeshEvent::NONE, &mut rig.sys());
        assert_eq!(d.next_wake(500), Some(REBOOT_DELAY_MS));
        rig.clock.set(REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::NONE, &mut rig.sys()).halt,
            Some(Halt::PowerOff)
        );

        // A later reboot never downgrades an armed power-off.
        let mut d = driver();
        rig.clock.set(0);
        d.role_mut().fx.power_off = true;
        d.step(MeshEvent::NONE, &mut rig.sys());
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        rig.clock.set(REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::NONE, &mut rig.sys()).halt,
            Some(Halt::PowerOff)
        );
    }

    #[test]
    fn low_battery_halts_after_delay_and_beats_reboot() {
        let mut rig = Rig::new();
        let mut d = driver();
        rig.clock.set(0);
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        d.step(MeshEvent::NONE, &mut rig.sys());
        rig.clock.set(500);
        d.role_mut().fx.low_battery = true;
        d.step(MeshEvent::NONE, &mut rig.sys());
        // The deadline of the reboot is kept; the reason is the low battery.
        assert_eq!(d.next_wake(500), Some(REBOOT_DELAY_MS));
        rig.clock.set(REBOOT_DELAY_MS - 1);
        assert_eq!(d.step(MeshEvent::NONE, &mut rig.sys()).halt, None);
        rig.clock.set(REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::NONE, &mut rig.sys()).halt,
            Some(Halt::LowBattery)
        );
    }

    #[test]
    fn first_power_off_keeps_its_reason() {
        let mut rig = Rig::new();
        // A user power-off is not turned into a low battery, nor the reverse; a reboot never
        // downgrades either.
        for (first, second) in [
            (Halt::PowerOff, Halt::LowBattery),
            (Halt::LowBattery, Halt::PowerOff),
        ] {
            let mut d = driver();
            rig.clock.set(0);
            d.role_mut().fx.power_off = first == Halt::PowerOff;
            d.role_mut().fx.low_battery = first == Halt::LowBattery;
            d.step(MeshEvent::NONE, &mut rig.sys());
            d.role_mut().fx.power_off = second == Halt::PowerOff;
            d.role_mut().fx.low_battery = second == Halt::LowBattery;
            d.step(MeshEvent::NONE, &mut rig.sys());
            d.role_mut().fx.power_off = false;
            d.role_mut().fx.low_battery = false;
            d.role_mut().fx.reboot = Some(RebootKind::Normal);
            rig.clock.set(REBOOT_DELAY_MS);
            assert_eq!(d.step(MeshEvent::NONE, &mut rig.sys()).halt, Some(first));
        }
    }

    #[test]
    fn hibernate_ranks_between_reboot_and_power_off() {
        let halted = |first: Effects, second: Effects| {
            let mut rig = Rig::new();
            let mut d = driver();
            d.role_mut().fx = first;
            assert_eq!(d.step(MeshEvent::TIMER, &mut rig.sys()).halt, None);
            d.role_mut().fx = second;
            assert_eq!(d.step(MeshEvent::TIMER, &mut rig.sys()).halt, None);
            rig.clock.set(REBOOT_DELAY_MS);
            d.step(MeshEvent::TIMER, &mut rig.sys()).halt
        };
        let hibernate = Effects {
            hibernate: true,
            ..Effects::NONE
        };
        let off = Effects {
            power_off: true,
            ..Effects::NONE
        };
        let reboot = Effects {
            reboot: Some(RebootKind::Normal),
            ..Effects::NONE
        };
        assert_eq!(halted(hibernate, Effects::NONE), Some(Halt::Hibernate));
        // In one step: a power-off wins, a reboot loses.
        let both = |fx: Effects| Effects {
            hibernate: true,
            ..fx
        };
        assert_eq!(halted(both(off), Effects::NONE), Some(Halt::PowerOff));
        assert_eq!(halted(both(reboot), Effects::NONE), Some(Halt::Hibernate));
        // One after the other: only a power-off replaces an armed halt.
        assert_eq!(halted(hibernate, off), Some(Halt::PowerOff));
        assert_eq!(halted(off, hibernate), Some(Halt::PowerOff));
        assert_eq!(halted(hibernate, reboot), Some(Halt::Hibernate));
        assert_eq!(
            halted(reboot, hibernate),
            Some(Halt::Reboot(RebootKind::Normal))
        );
        assert!(!Halt::Hibernate.is_power_off() && !Halt::Hibernate.is_low_battery());
    }

    #[test]
    fn halt_power_off_kinds() {
        assert!(Halt::PowerOff.is_power_off() && Halt::LowBattery.is_power_off());
        assert!(Halt::LowBatteryNotified.is_power_off());
        assert!(!Halt::Reboot(RebootKind::Normal).is_power_off());
        assert!(Halt::LowBattery.is_low_battery() && Halt::LowBatteryNotified.is_low_battery());
        assert!(!Halt::PowerOff.is_low_battery());
    }

    #[test]
    fn quiet_low_battery_is_its_own_halt() {
        let mut rig = Rig::new();
        let mut d = driver();
        rig.clock.set(0);
        d.role_mut().fx.low_battery = true;
        d.role_mut().fx.low_battery_quiet = true;
        d.step(MeshEvent::NONE, &mut rig.sys());
        d.role_mut().fx.low_battery_quiet = false;
        rig.clock.set(REBOOT_DELAY_MS);
        assert_eq!(
            d.step(MeshEvent::NONE, &mut rig.sys()).halt,
            Some(Halt::LowBatteryNotified),
            "the first power-off keeps its kind"
        );
    }

    #[test]
    fn saves_suppressed_after_factory_reset() {
        let mut rig = Rig::new();
        let mut d = driver();
        d.role_mut().fx.save = SaveMask::PREFS;
        let s = d.step(MeshEvent::NONE, &mut rig.sys());
        assert_eq!(s.save, SaveMask::PREFS);
        assert!(!s.factory_reset);

        d.role_mut().fx.factory_reset = true;
        d.role_mut().fx.save = SaveMask::CONTACTS;
        let s = d.step(MeshEvent::NONE, &mut rig.sys());
        assert!(s.factory_reset);
        // The reset step still carries its own saves; `perform` runs them before the format.
        assert_eq!(s.save, SaveMask::CONTACTS);

        d.role_mut().fx.save = SaveMask::PREFS | SaveMask::ACL;
        let s = d.step(MeshEvent::NONE, &mut rig.sys());
        assert_eq!(s, Step::default());
    }

    #[test]
    fn next_wake_is_min_of_role_and_halt() {
        let mut rig = Rig::new();
        let mut d = driver();
        assert_eq!(d.next_wake(0), None);
        d.role_mut().deadline = Some(5000);
        assert_eq!(d.next_wake(0), Some(5000));

        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        d.step(MeshEvent::NONE, &mut rig.sys()); // halt_at = 2000
        assert_eq!(d.next_wake(0), Some(REBOOT_DELAY_MS));
        d.role_mut().deadline = Some(300);
        assert_eq!(d.next_wake(0), Some(300));
        d.role_mut().deadline = None;
        assert_eq!(d.next_wake(0), Some(REBOOT_DELAY_MS));
    }

    #[test]
    fn next_wake_compares_across_the_wrap() {
        let mut rig = Rig::new();
        let mut d = driver();
        let now = u32::MAX - 100;
        rig.clock.set(now);
        d.role_mut().fx.reboot = Some(RebootKind::Normal);
        d.step(MeshEvent::NONE, &mut rig.sys()); // halt_at wraps to 1899
        let halt_at = now.wrapping_add(REBOOT_DELAY_MS);
        assert!(halt_at < now);
        d.role_mut().deadline = Some(now + 50);
        assert_eq!(d.next_wake(now), Some(now + 50));
        d.role_mut().deadline = Some(halt_at + 10);
        assert_eq!(d.next_wake(now), Some(halt_at));
    }

    #[test]
    #[should_panic(expected = "role-consumed")]
    #[cfg(debug_assertions)]
    fn unconsumed_role_effects_are_a_bug() {
        let mut rig = Rig::new();
        let mut d = driver();
        d.role_mut().fx.discover_neighbors = true;
        d.step(MeshEvent::NONE, &mut rig.sys());
    }

    /// Persists by writing one file per store bit; records the mask it was given.
    struct Writer {
        masks: std::vec::Vec<u16>,
        fail: bool,
    }

    impl<S: Storage> Persist<S> for Writer {
        async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
            self.masks.push(mask.bits());
            if self.fail {
                return Err(SaveFailed {
                    failed: mask,
                    error: StoreError::Io,
                });
            }
            storage
                .write_atomic("/saved", &mut SliceSource::new(b"x"))
                .await
                .map_err(|error| SaveFailed {
                    failed: mask,
                    error,
                })
        }
    }

    #[test]
    fn perform_saves_then_formats() {
        let mut ram: RamStorage = RamStorage::new();
        let mut w = Writer {
            masks: std::vec::Vec::new(),
            fail: false,
        };
        let step = Step {
            save: SaveMask::PREFS,
            factory_reset: true,
            halt: None,
            blob_read: None,
            dump_log: false,
        };
        let rep = block_on(perform(&mut w, &step, &mut ram));
        assert_eq!(rep.save, Ok(()));
        assert_eq!(rep.format, Some(Ok(())));
        assert_eq!(w.masks, [SaveMask::PREFS.bits()]);
        assert_eq!(ram.formats, 1);
        // Format ran after the save: the saved file is gone.
        assert_eq!(ram.get("/saved"), None);
    }

    #[test]
    fn perform_without_work_touches_nothing() {
        let mut ram: RamStorage = RamStorage::new();
        let mut w = Writer {
            masks: std::vec::Vec::new(),
            fail: false,
        };
        let rep = block_on(perform(&mut w, &Step::default(), &mut ram));
        assert_eq!(rep, PerformReport::default());
        assert!(w.masks.is_empty());
        assert_eq!(ram.formats, 0);
    }

    #[test]
    fn perform_reports_save_failure_and_still_formats() {
        let mut ram: RamStorage = RamStorage::new();
        let mut w = Writer {
            masks: std::vec::Vec::new(),
            fail: true,
        };
        let step = Step {
            save: SaveMask::ACL,
            factory_reset: true,
            halt: None,
            blob_read: None,
            dump_log: false,
        };
        let rep = block_on(perform(&mut w, &step, &mut ram));
        assert_eq!(
            rep.save,
            Err(SaveFailed {
                failed: SaveMask::ACL,
                error: StoreError::Io
            })
        );
        assert_eq!(rep.format, Some(Ok(())));
    }

    #[test]
    fn perform_through_mut_ref_storage() {
        let mut ram: RamStorage = RamStorage::new();
        let mut w = Writer {
            masks: std::vec::Vec::new(),
            fail: false,
        };
        let step = Step {
            save: SaveMask::PREFS,
            factory_reset: false,
            halt: None,
            blob_read: None,
            dump_log: false,
        };
        let mut by_ref = &mut ram;
        let rep = block_on(perform(&mut w, &step, &mut by_ref));
        assert_eq!(rep.save, Ok(()));
        assert_eq!(rep.format, None);
        assert_eq!(ram.get("/saved"), Some(&b"x"[..]));
    }
}
