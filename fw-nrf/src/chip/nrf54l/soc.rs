//! The register-level boot code of the nRF54L15, called by the shared `chip::boot` and `lib.rs`
//! (the facade's `soc`; the settings were verified on hardware).
//!
//! - [`pre_init`] runs before `embassy_nrf::init`: GRTC quieted, the one-time re-reset
//!   after a debugger or software reset (which otherwise leaves SWD locked), and the nrfx `SystemInit` and
//!   Zephyr `soc.c` steps embassy-nrf 0.11 lacks: erratum 37, the ES-PDK word, the RESETREAS pin
//!   rule, RRAMC low-power mode, the instruction cache, and the crystal load capacitors from FICR.
//! - [`post_init`] runs after it: the nrfx TAMPC sequence that opens the debug signals.
//! - `POWER.GPREGRET[1]` holds the unclean-boot marker; `GPREGRET[0]` marks the re-reset (there
//!   is no bootloader to ask for anything, so the boot requests are no-ops).
//!
//! UICR is never read or written here. Every register is reached through the PAC except three
//! words that have no PAC name (erratum 37, ES-PDK, the FICR variant word), each a minimal
//! `unsafe` volatile access at the address nrfx uses.

use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_nrf::gpio::Level;
use embassy_nrf::pac;
use embassy_nrf::pac::gpio::vals::{Dir, Input, Pull, Sense};
use embassy_nrf::pac::reset::regs::Resetreas;
use embassy_nrf::pac::rramc::vals::Mode as RramMode;
use embermesh::cli::DfuSupport;

use crate::board::{BoardSpec, WakePin};
use crate::chip::BootRequest;
use crate::pure::xtal::{hfxo_intcap, lfxo_intcap, needs_rereset};

/// What `start dfu` does: nothing; there is no DFU bootloader (ZephCore: "flash over SWD").
pub const DFU: DfuSupport = DfuSupport::None;
/// Whether `start ota` reboots into a BLE OTA mode (`NrfBoard::ota_start`): there is none on
/// this chip, so `start ota` answers "no OTA in this build".
pub const OTA_REBOOT: bool = false;
/// The UF2 bootloader version: there is no bootloader on this chip.
pub fn bootloader_version() -> Option<&'static str> {
    None
}
/// The GDFU bootloader: there is no bootloader on this chip.
pub fn gdfu_bootloader() -> embermesh::bootloader::GdfuBootloader {
    embermesh::bootloader::GdfuBootloader::None
}
/// The GDFU target ID: unused, `start ota` is unavailable here (`OTA_REBOOT`).
pub fn gdfu_target_id() -> u32 {
    0
}
/// Whether `get pwrmgt.*` is supported (ZephCore: nRF52 only; the nRF54L answers unsupported).
pub const PWRMGT: bool = false;
/// The RESETREAS bit table of this chip, for `pure::reset::reset_reason_text`.
pub const RESET_LABELS: &[(&str, u32)] = crate::pure::reset::NRF54L_LABELS;
/// The reset reason text for this chip's RESETREAS.
pub fn reset_text(
    reason: u32,
    panic: Option<crate::pure::panic_mark::PanicMark>,
) -> heapless::String<{ crate::pure::reset::REASON_LEN }> {
    crate::pure::reset::reset_reason_text_por::<false>(RESET_LABELS, reason, panic)
}
/// The RESETREAS classes of this chip, for `PanicMark::carried_from`.
pub const RESET_CLASSES: crate::pure::panic_mark::ResetClasses = crate::pure::reset::NRF54L_CLASSES;

/// RESETREAS as [`pre_init`] found it (before any write), for [`take_resetreas`].
static BOOT_REASON: AtomicU32 = AtomicU32::new(0);

// --- the re-reset ------------------------------------------------------------------------

/// About 3 s at the 64 MHz the chip boots with (before `embassy_nrf::init` sets the PLL): long
/// enough for the probe-rs session that reset the chip to be gone (measured: 1.5 to 3 s).
const REREST_DELAY_CYCLES: u32 = 200_000_000;
/// `GPREGRET[0]` while the re-reset is in flight.
const REREST_GPREGRET: u8 = 0x5E;
/// First word of the RAM record while the re-reset is in flight.
const REREST_MAGIC: u32 = 0x5E5E_7001;

/// The re-reset record: `[magic, RESETREAS of the boot that re-reset, !RESETREAS]`. In the
/// retained block below the stack (`memory_x.rs`: `.em_retained.*`), which the startup code never
/// writes; the nRF54 spike showed RAM survives the `SYSRESETREQ` that ends the first boot. `GPREGRET[0]` is a
/// second copy of the "in flight" flag, so a lost RAM record cannot cause a reset loop.
#[unsafe(link_section = ".em_retained.rereset")]
static mut REREST: MaybeUninit<[u32; 3]> = MaybeUninit::uninit();

/// Reads word `i` of [`REREST`] and, if `new` is given, replaces it.
fn rereset_word(i: usize, new: Option<u32>) -> u32 {
    assert!(i < 3, "re-reset word index out of range");
    let base = (&raw mut REREST).cast::<MaybeUninit<u32>>();
    // SAFETY: `base` points at the 12-byte, 4-aligned static `REREST`, only ever accessed through
    // this function's volatile reads and writes (no reference to it exists), and `i < 3`. It runs
    // in `pre_init` only, before the executor or any interrupt is started. The word is read as a
    // `MaybeUninit<u32>` and then taken as a `u32`: powered RAM always holds some bit pattern,
    // which `take_rereset` validates with a magic and a check word.
    unsafe {
        let old = base.add(i).read_volatile().assume_init();
        if let Some(w) = new {
            base.add(i).write_volatile(MaybeUninit::new(w));
        }
        old
    }
}

/// Reads and clears the re-reset flags: `(in flight, the reason saved by the boot that re-reset)`.
fn take_rereset() -> (bool, Option<u32>) {
    let (magic, reason, check) = (
        rereset_word(0, None),
        rereset_word(1, None),
        rereset_word(2, None),
    );
    let saved = (magic == REREST_MAGIC && check == !reason).then_some(reason);
    let flagged = pac::POWER.gpregret(0).read().gpregret() == REREST_GPREGRET;
    rereset_word(0, Some(0));
    pac::POWER.gpregret(0).write(|w| w.set_gpregret(0));
    (flagged || saved.is_some(), saved)
}

/// Records that the next boot is the re-reset of a boot whose RESETREAS was `reason`.
fn arm_rereset(reason: u32) {
    rereset_word(1, Some(reason));
    rereset_word(2, Some(!reason));
    rereset_word(0, Some(REREST_MAGIC));
    pac::POWER
        .gpregret(0)
        .write(|w| w.set_gpregret(REREST_GPREGRET));
}

// --- registers without a PAC name ---------------------------------------------------------------

/// FICR word nrfx reads as "var1" for the errata checks (0x1C on every nRF54L15).
const FICR_VAR1: usize = 0x00FF_C340;
/// The ES-PDK device configuration word (nrfx `SystemInit`), in the OSCILLATORS/REGULATORS block.
const ESPDK: usize = 0x5012_0440;
/// Offset of the erratum 37 word in TAD.
const TAD_ERRATA37: usize = 0x40C;

/// Erratum 37 (nrfx applies it on every revision of var1 0x1C): `TAD + 0x40C = 1`.
fn erratum_37() {
    // SAFETY: a volatile read of a FICR word (read-only, always mapped, no side effect).
    let var1 = unsafe { core::ptr::read_volatile(FICR_VAR1 as *const u32) };
    if var1 == 0x1C {
        let reg = pac::TAD
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(TAD_ERRATA37)
            .cast::<u32>();
        // SAFETY: the 4-aligned TAD register nrfx writes for erratum 37 (`NRF_TAD + 0x40C`); a
        // single volatile store at boot, before anything else uses TAD.
        unsafe { core::ptr::write_volatile(reg, 1) };
    }
}

/// nrfx "Device configuration for ES PDK": `0x50120440 = 0xC8` if it reads 0.
fn es_pdk() {
    let reg = ESPDK as *mut u32;
    // SAFETY: the 4-aligned secure OSCILLATORS/REGULATORS word nrfx's `SystemInit` reads and
    // writes on every nRF54L15; volatile accesses at boot, before the clocks are configured.
    unsafe {
        if core::ptr::read_volatile(reg) == 0 {
            core::ptr::write_volatile(reg, 0xC8);
        }
    }
}

// --- boot ----------------------------------------------------------------------------------------

/// Clears every GRTC domain's interrupt enables and compare events: a GRTC left armed by
/// the previous run (it survives a soft reset) must not fire into a handler nobody installed, and
/// none may be armed as a wake source in System OFF.
fn quiet_grtc() {
    let r = pac::GRTC;
    for domain in 0..4 {
        r.intenclr(domain).write(|w| w.0 = 0xFFFF);
    }
    for ch in 0..12 {
        r.events_compare(ch).write_value(0);
    }
}

/// Before `embassy_nrf::init` (the settings verified on hardware). After a debugger or software reset it first
/// resets once more, about 3 s later, unless this boot is already that re-reset: booting right
/// after the debugger's reset leaves SWD unreachable in idle until a power cycle. The reason of
/// the original boot is carried across, so the reset reason reads as before.
pub fn pre_init(spec: &BoardSpec) {
    quiet_grtc();
    let reset = pac::RESET;
    let now = reset.resetreas().read().0;
    let (marked, saved) = take_rereset();
    if needs_rereset(now, marked) {
        reset.resetreas().write_value(Resetreas(u32::MAX));
        // A watchdog left running by the previous run (30 s) must not fire during the wait.
        crate::chip::wdt::kick();
        cortex_m::asm::delay(REREST_DELAY_CYCLES);
        crate::chip::wdt::kick();
        arm_rereset(now);
        cortex_m::peripheral::SCB::sys_reset();
    }
    // The reason for the log, taken before the pin rule below clears bits.
    BOOT_REASON.store(saved.unwrap_or(now), Ordering::Relaxed);

    erratum_37();
    es_pdk();
    // nrfx: on a pin reset, the other reason bits are stale; clear them (W1C).
    if reset.resetreas().read().resetpin() {
        reset.resetreas().write_value(Resetreas(!1));
    }
    // nrfx: RRAMC powers off in System ON idle (9 us extra RRAM ready time).
    pac::RRAMC
        .power()
        .lowpowerconfig()
        .modify(|w| w.set_mode(RramMode::PowerOff));
    // Zephyr soc.c: the instruction cache on.
    pac::ICACHE.enable().write(|w| w.set_enable(true));
    cortex_m::asm::dsb();
    cortex_m::asm::isb();
    // Zephyr soc.c: the crystals' internal load capacitors from the FICR trims, before
    // `embassy_nrf::init` starts the LFXO.
    if let Some(caps) = spec.xtal {
        let osc = pac::OSCILLATORS;
        if let Some(cap) = caps
            .lfxo_ff
            .and_then(|ff| lfxo_intcap(pac::FICR.xosc32ktrim().read().0, ff))
        {
            osc.xosc32ki().intcap().write(|w| w.set_val(cap));
        }
        if let Some(cap) = caps
            .hfxo_ff
            .and_then(|ff| hfxo_intcap(pac::FICR.xosc32mtrim().read().0, ff))
        {
            osc.xosc32m().config().intcap().write(|w| w.set_val(cap));
        }
    }
}

/// TAMPC `CTRL`: the write key.
const TAMPC_KEY: u32 = 0x50FA << 16;
/// TAMPC `CTRL`: clear the write protection.
const TAMPC_CLEAR_WP: u32 = TAMPC_KEY | (0xF << 4);
/// TAMPC `CTRL`: VALUE High, LOCK Disabled.
const TAMPC_OPEN: u32 = TAMPC_KEY | 1;
/// TAMPC `CTRL`: LOCK is set (a previous session or the hardware locked the signal).
const TAMPC_LOCKED: u32 = 1 << 1;

/// Opens one TAMPC debug signal unless it is locked (nrfx `nrf54l_handle_approtect_signal`
/// without `ENABLE_APPROTECT`).
macro_rules! tampc_open {
    ($reg:expr) => {{
        let r = $reg;
        if r.read().0 & TAMPC_LOCKED == 0 {
            r.write(|w| w.0 = TAMPC_CLEAR_WP);
            r.write(|w| w.0 = TAMPC_OPEN);
        }
    }};
}

/// After `embassy_nrf::init`: the nrfx TAMPC sequence (DOMAIN\[0\] DBGEN, NIDEN, SPIDEN,
/// SPNIDEN and AP\[0\] DBGEN; embassy-nrf never opens AP\[0\]). ERASEPROTECT is never touched.
pub fn post_init(_spec: &BoardSpec) {
    let p = pac::TAMPC.protect();
    let d = p.domain(0);
    tampc_open!(d.dbgen().ctrl());
    tampc_open!(d.niden().ctrl());
    tampc_open!(d.spiden().ctrl());
    tampc_open!(d.spniden().ctrl());
    tampc_open!(p.ap(0).dbgen().ctrl());
}

/// The RESETREAS [`pre_init`] found (or, after the re-reset, the one of the boot before it), and
/// clears the register (W1C).
pub fn take_resetreas() -> u32 {
    pac::RESET.resetreas().write_value(Resetreas(u32::MAX));
    BOOT_REASON.load(Ordering::Relaxed)
}

/// The unclean-boot marker byte (`POWER.GPREGRET[1]`). Of all resets only a power-on, a brown-out
/// and a glitch detector's clear it (datasheet, "Reset behavior").
pub fn marker_read() -> u8 {
    pac::POWER.gpregret(1).read().gpregret()
}

/// Writes the marker byte to `POWER.GPREGRET[1]`.
pub fn marker_write(v: u8) {
    pac::POWER.gpregret(1).write(|w| w.set_gpregret(v));
}

/// No bootloader: nothing to clear.
pub fn clear_boot_request() {}

/// No bootloader: a bootloader request is a plain reboot (ZephCore `rebootToBootloader` is
/// `sys_reboot`).
pub fn arm_boot_request(_r: BootRequest) {}

/// The GPIO port `port` (0, 1, or 2 for anything else).
fn gpio(port: u8) -> pac::gpio::Gpio {
    match port {
        0 => pac::P0,
        1 => pac::P1,
        _ => pac::P2,
    }
}

/// Enters System OFF in Zephyr's nRF54L order (`soc/nordic/common/poweroff.c`); only a reset or
/// the `wake` pin going active (low, or high with `WakePin::active_high`) gets out (the chip then resets). Interrupts are already off.
///
/// GRTC quieted (no GRTC wake), the wake pin armed and its latch cleared, RAM retention off for
/// every block, the VPR RAM retention off (the FLPR stays in reset on wake), RESETREAS cleared
/// with all ones, then `REGULATORS.SYSTEMOFF`.
pub fn system_off(wake: Option<WakePin>) -> ! {
    quiet_grtc();
    if let Some(w) = wake {
        let port = gpio(w.port);
        port.pin_cnf(usize::from(w.pin)).write(|c| {
            c.set_dir(Dir::Input);
            c.set_input(Input::Connect);
            if w.active_high {
                c.set_pull(Pull::Disabled);
                c.set_sense(Sense::High);
            } else {
                c.set_pull(Pull::Pullup);
                c.set_sense(Sense::Low);
            }
        });
        // A latch left by an earlier press must not count as a wake.
        port.latch().write(|l| l.0 = 1 << w.pin);
    }
    let memconf = pac::MEMCONF;
    memconf.power(0).ret().write(|r| r.0 = 0);
    memconf.power(0).ret2().write(|r| r.0 = 0);
    memconf.power(1).ret().modify(|r| r.set_mem0(false));
    pac::RESET.resetreas().write_value(Resetreas(u32::MAX));
    pac::REGULATORS.systemoff().write(|w| w.set_systemoff(true));
    loop {
        cortex_m::asm::wfe();
    }
}

/// Whether the pin reads low.
pub fn pin_is_low(port: u8, pin: u8) -> bool {
    (gpio(port).in_().read().0 >> pin) & 1 == 0
}

/// Drives a pin to `level` through the registers (board parking that needs no `Peri`).
pub fn drive_raw(port: u8, pin: u8, level: Level) {
    let p = gpio(port);
    p.pin_cnf(usize::from(pin)).write(|c| {
        c.set_dir(Dir::Output);
        c.set_input(Input::Disconnect);
    });
    match level {
        Level::High => p.outset().write(|w| w.0 = 1 << pin),
        Level::Low => p.outclr().write(|w| w.0 = 1 << pin),
    }
}

/// No VBUS detect on this chip: never externally powered (ZephCore `isExternalPowered` is false
/// off the nRF52, so the low-battery shutdown is never inhibited).
pub fn external_power() -> Option<bool> {
    Some(false)
}
