//! The panic marker kept in the 8-bit `GPREGRET2` retention register across a soft reset
//! (pure; from spike S1/S4): bits 7..5 = the tag, bits 4..2 = source, bits 1..0 = the low bits of
//! the count of consecutive panics.
//!
//! The tag is `0b101` for a count of 1 to 3 and `0b110` for 4 to 7, where the count saturates: an
//! image with an extension acts on counts up to 5 (`embermesh::extension::crash`). Images from
//! before the second tag read it as no marker, so a node that goes back to one starts its count
//! again.

/// Where a panic or fault came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanicSource {
    /// A CPU fault (HardFault, MemManage from the stack guard).
    Fault,
    /// `nrf-mpsl` assert handler (`"MultiprotocolServiceLayer: file:line"`).
    MpslAssert,
    /// `nrf-sdc` fault handler (`"SoftdeviceController: file:line"`).
    SdcFault,
    /// The entropy source is missing or failed its continuous test (message starts `entropy`).
    Rng,
    /// A factory reset could not erase the bond region (message starts `bond erase`); the next
    /// boot retries the erase.
    BondErase,
    /// Any other panic.
    Other,
    /// Not a panic: written at every boot and cleared once the run proves healthy, so a reset
    /// that leaves no marker of its own (watchdog, lockup, a hang at boot) is still counted.
    Unclean,
}

/// `embermesh_fault_hook` kind of the MPSL assert handler (vendored nrf-mpsl).
pub const HOOK_MPSL: u8 = 0;
/// `embermesh_fault_hook` kind of the SDC fault handler (vendored nrf-sdc).
pub const HOOK_SDC: u8 = 1;

impl PanicSource {
    /// Classifies a panic message by its prefix.
    pub fn classify(message: &[u8]) -> Self {
        if message.starts_with(b"MultiprotocolServiceLayer") {
            Self::MpslAssert
        } else if message.starts_with(b"SoftdeviceController") {
            Self::SdcFault
        } else if message.starts_with(b"bond erase") {
            Self::BondErase
        } else if message.starts_with(b"entropy") {
            Self::Rng
        } else {
            Self::Other
        }
    }

    /// The source a vendored stack crate reports through `embermesh_fault_hook(kind)`: 0 is the
    /// MPSL assert handler, 1 the SDC fault handler. Anything else is a plain [`Self::Fault`].
    pub const fn from_hook_kind(kind: u8) -> Self {
        match kind {
            HOOK_MPSL => Self::MpslAssert,
            HOOK_SDC => Self::SdcFault,
            _ => Self::Fault,
        }
    }

    /// The text of the source for the reset reason (`"panic: <source>"`).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fault => "fault",
            Self::MpslAssert => "mpsl assert",
            Self::SdcFault => "sdc fault",
            Self::Rng => "rng fault",
            Self::BondErase => "bond erase",
            Self::Other => "panic",
            Self::Unclean => "unclean reset",
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::Fault => 0,
            Self::MpslAssert => 1,
            Self::SdcFault => 2,
            Self::Rng => 4,
            Self::BondErase => 5,
            Self::Other => 3,
            Self::Unclean => 6,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code & 0x7 {
            0 => Self::Fault,
            1 => Self::MpslAssert,
            2 => Self::SdcFault,
            4 => Self::Rng,
            5 => Self::BondErase,
            6 => Self::Unclean,
            _ => Self::Other,
        }
    }
}

/// How a chip's RESETREAS bits count for the unclean-boot run ([`PanicMark::carried_from`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResetClasses {
    /// Bits that mean a person, a debugger, a wake source or the supply, not a fault: a stale
    /// marker is not carried across them.
    pub deliberate: u32,
    /// Bits that mean the firmware wedged (watchdog, lockup): with no marker they still count as
    /// one unclean event.
    pub unclean: u32,
    /// Bits that are deliberate when the previous run's marker is still the plain
    /// [`PanicSource::Unclean`] boot marker and no `unclean` bit is set. Our own resets clear the
    /// marker (reboot, power off) or replace it with a panic source (panic, fault, hooks), so a
    /// reset of this kind over an Unclean marker came from outside: on the nRF54L a probe's
    /// `SYSRESETREQ` (SREQ), which would otherwise count each reflash as an unclean boot.
    pub deliberate_over_unclean: u32,
}

/// The nRF52840 classes. Deliberate: pin reset, System OFF wake (`OFF`), `LPCOMP`, debugger
/// (`DIF`), `NFC`, `VBUS` (a pin reset, as after a UF2 flash, keeps `GPREGRET2`). Unclean:
/// watchdog (`DOG`) and `LOCKUP`. A power-on or brown-out reset sets no bit at all and clears
/// `GPREGRET2`, which [`PanicMark::carried_from`] handles for both nRF chips.
pub const NRF52_CLASSES: ResetClasses = ResetClasses {
    deliberate: 1 | (1 << 16) | (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20),
    unclean: (1 << 1) | (1 << 3),
    // A debugger shows as DIF on the nRF52, which is already deliberate.
    deliberate_over_unclean: 0,
};

/// A decoded marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanicMark {
    /// Source of the most recent panic.
    pub source: PanicSource,
    /// Panics in a row without a clean boot in between (1..=[`MAX_COUNT`], saturating).
    pub consecutive: u8,
}

/// The tag for a count of 1 to 3.
const TAG: u8 = 0xA0;
/// The tag for a count of 4 to 7.
const TAG_HIGH: u8 = 0xC0;
/// The bits of the byte that hold the tag (the source's top bit, bit 4, is not one of them).
const TAG_MASK: u8 = 0xE0;
/// The highest count a marker holds.
pub const MAX_COUNT: u8 = 7;

impl PanicMark {
    /// The marker for a new panic, given the count carried by this boot.
    pub fn next(source: PanicSource, previous_consecutive: u8) -> Self {
        Self {
            source,
            consecutive: previous_consecutive.saturating_add(1).min(MAX_COUNT),
        }
    }

    /// Whether the marker records a real panic or fault (not an [`PanicSource::Unclean`] boot).
    pub fn is_panic(self) -> bool {
        self.source != PanicSource::Unclean
    }

    /// [`Self::carried_for`] with the nRF52840's classes.
    pub fn carried(reason: u32, previous: Option<Self>) -> u8 {
        Self::carried_for(NRF52_CLASSES, reason, previous)
    }

    /// [`Self::carried_from`] for a marker found in RAM only (the ESP32-S3 has no marker register).
    pub fn carried_for(classes: ResetClasses, reason: u32, previous: Option<Self>) -> u8 {
        Self::carried_from(classes, reason, None, previous)
    }

    /// Unclean boots in a row carried into a boot, from the raw RESETREAS (its bits classified by
    /// `classes`: the chips lay them out differently) and the marker the previous run left, in the
    /// chip's marker register (`register`) and in the copy in the retained RAM (`ram`, used if the
    /// register holds none): 0 after a power loss or brown-out, after a deliberate reset (pin,
    /// wake, debugger), after a clean run (no marker: our own `reboot`/DFU/power-off clear it) or
    /// on a first boot.
    pub fn carried_from(
        classes: ResetClasses,
        reason: u32,
        register: Option<Self>,
        ram: Option<Self>,
    ) -> u8 {
        // No reset source flagged, and no marker in the register: a power-on or brown-out reset,
        // which clears both on the nRF52840 and the nRF54L15 (the reset tables of their
        // datasheets), but not always the RAM: after a short dip the marker's copy there can still
        // be intact. A dip is not a failed boot, so it neither counts nor carries a run on (a node
        // on a weak battery would end up in the fault console, off the air).
        // A marker that is still in the register rules a power loss out: something else, such as a
        // bootloader, cleared RESETREAS before us. It counts, so a node that panics at every boot
        // reaches the fault console behind such a bootloader too.
        if reason == 0 && register.is_none() {
            return 0;
        }
        let previous = register.or(ram);
        if reason & classes.deliberate != 0 {
            return 0;
        }
        if reason & classes.deliberate_over_unclean != 0
            && reason & classes.unclean == 0
            && previous.is_some_and(|m| m.source == PanicSource::Unclean)
        {
            return 0;
        }
        match previous {
            Some(m) => m.consecutive,
            // No marker, but the chip was reset by the watchdog or a lockup: a run that had
            // turned healthy (`mark_healthy` cleared the marker) then wedged. That reset is the
            // first unclean event, so it counts 1; a second one right after reaches the threshold.
            None if reason & classes.unclean != 0 => 1,
            None => 0,
        }
    }

    /// The marker a boot that carries `carried` unclean boots writes at once; the healthy-run
    /// check clears it.
    pub fn boot(carried: u8) -> Self {
        Self::next(PanicSource::Unclean, carried)
    }

    /// Encodes the marker for `GPREGRET2`.
    pub fn encode(self) -> u8 {
        let count = self.consecutive.min(MAX_COUNT);
        let tag = if count > 3 { TAG_HIGH } else { TAG };
        tag | (self.source.code() << 2) | (count & 3)
    }

    /// Decodes `GPREGRET2`; `None` if it holds no marker (wrong tag or a zero count).
    pub fn decode(raw: u8) -> Option<Self> {
        let consecutive = match raw & TAG_MASK {
            TAG => raw & 3,
            TAG_HIGH => (raw & 3) + 4,
            _ => return None,
        };
        (consecutive > 0).then_some(Self {
            source: PanicSource::from_code(raw >> 2),
            consecutive,
        })
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_prefix() {
        assert_eq!(
            PanicSource::classify(b"MultiprotocolServiceLayer: x.c:12"),
            PanicSource::MpslAssert
        );
        assert_eq!(
            PanicSource::classify(b"SoftdeviceController: y.c:3"),
            PanicSource::SdcFault
        );
        assert_eq!(
            PanicSource::classify(b"index out of bounds"),
            PanicSource::Other
        );
        assert_eq!(PanicSource::classify(b""), PanicSource::Other);
        assert_eq!(
            PanicSource::classify(b"entropy source not installed"),
            PanicSource::Rng
        );
        assert_eq!(
            PanicSource::classify(b"bond erase failed"),
            PanicSource::BondErase
        );
        assert_eq!(PanicSource::Rng.label(), "rng fault");
    }

    #[test]
    fn hook_kinds_map_to_their_source() {
        assert_eq!(
            PanicSource::from_hook_kind(HOOK_MPSL),
            PanicSource::MpslAssert
        );
        assert_eq!(PanicSource::from_hook_kind(HOOK_SDC), PanicSource::SdcFault);
        // An unknown kind is not lost: it is recorded as a fault.
        assert_eq!(PanicSource::from_hook_kind(2), PanicSource::Fault);
        assert_eq!(PanicSource::from_hook_kind(u8::MAX), PanicSource::Fault);
    }

    #[test]
    fn aborts_and_hooked_faults_count_toward_the_boot_loop_threshold() {
        // Under immediate-abort a plain panic is a HardFault (`Fault`); the four known sources
        // record their own label. Every one of them counts in the run of consecutive resets.
        for source in [
            PanicSource::Fault,
            PanicSource::MpslAssert,
            PanicSource::SdcFault,
            PanicSource::BondErase,
            PanicSource::Rng,
        ] {
            let mut raw = 0;
            for expected in 1..=3u8 {
                // The boot carries what the last abort left, then the abort writes its marker.
                let (carried, _) = boot(SREQ, raw);
                assert_eq!(carried, expected - 1, "{source:?}");
                raw = PanicMark::next(source, carried).encode();
                let m = PanicMark::decode(raw).unwrap();
                assert_eq!((m.source, m.consecutive), (source, expected));
                assert!(m.is_panic());
            }
            // Two aborts carried into a boot: the threshold for the fault console is reached.
            assert_eq!(boot(SREQ, raw).0, 3, "{source:?}");
        }
    }

    #[test]
    fn round_trips_every_source_and_count() {
        for source in [
            PanicSource::Fault,
            PanicSource::MpslAssert,
            PanicSource::SdcFault,
            PanicSource::Rng,
            PanicSource::BondErase,
            PanicSource::Other,
            PanicSource::Unclean,
        ] {
            for consecutive in 1..=MAX_COUNT {
                let m = PanicMark {
                    source,
                    consecutive,
                };
                assert_eq!(PanicMark::decode(m.encode()), Some(m));
            }
        }
    }

    #[test]
    fn count_increments_and_saturates() {
        assert_eq!(PanicMark::next(PanicSource::Other, 0).consecutive, 1);
        assert_eq!(PanicMark::next(PanicSource::Other, 2).consecutive, 3);
        assert_eq!(PanicMark::next(PanicSource::Other, 3).consecutive, 4);
        for full in [MAX_COUNT, u8::MAX] {
            assert_eq!(
                PanicMark::next(PanicSource::Other, full).consecutive,
                MAX_COUNT
            );
        }
    }

    /// Markers up to 3 are what every earlier image wrote: an update must read them the same.
    #[test]
    fn low_counts_keep_their_encoding() {
        assert_eq!(PanicMark::next(PanicSource::Fault, 0).encode(), 0xA1);
        assert_eq!(PanicMark::next(PanicSource::Other, 2).encode(), 0xAF);
        assert_eq!(PanicMark::boot(1).encode(), 0xBA);
        assert_eq!(PanicMark::boot(3).encode(), 0xD8);
    }

    #[test]
    fn non_markers_decode_to_none() {
        assert_eq!(PanicMark::decode(0x00), None);
        assert_eq!(PanicMark::decode(0xFF), None);
        assert_eq!(PanicMark::decode(0x57), None);
        assert_eq!(PanicMark::decode(0xA8), None);
        assert_eq!(PanicMark::decode(0x80), None);
        assert_eq!(PanicMark::decode(0xE1), None);
        // Tag present, count 0.
        assert_eq!(PanicMark::decode(0xA4), None);
        assert_eq!(PanicMark::decode(0xA0), None);
    }

    const DOG: u32 = 1 << 1;
    const SREQ: u32 = 1 << 2;
    const LOCKUP: u32 = 1 << 3;
    const PIN: u32 = 1;

    /// One simulated boot: what it carries and what it leaves in `GPREGRET2`.
    fn boot(reason: u32, raw: u8) -> (u8, u8) {
        let carried = PanicMark::carried_from(NRF52_CLASSES, reason, PanicMark::decode(raw), None);
        (carried, PanicMark::boot(carried).encode())
    }

    #[test]
    fn a_boot_loop_of_markerless_resets_reaches_the_threshold() {
        // Boot 1 (power on): nothing carried. The watchdog then resets twice without a marker.
        let (c1, m1) = boot(0, 0);
        assert_eq!(c1, 0);
        let (c2, m2) = boot(DOG, m1);
        assert_eq!(c2, 1);
        let (c3, m3) = boot(LOCKUP, m2);
        assert_eq!(c3, 2, "two unclean boots in a row: the fault console");
        assert_eq!(PanicMark::decode(m3).map(|m| m.consecutive), Some(3));
        // An image with an extension goes on, to the limits of its own.
        let mut raw = m3;
        for expected in 3..=MAX_COUNT {
            let (c, m) = boot(DOG, raw);
            assert_eq!(c, expected);
            raw = m;
        }
        // Saturates, never wraps to 0.
        assert_eq!(boot(DOG, raw).0, MAX_COUNT);
    }

    #[test]
    fn a_hang_after_a_healthy_run_counts_as_one_event() {
        // mark_healthy left no marker; the watchdog then reset the chip.
        assert_eq!(boot(DOG, 0).0, 1);
        assert_eq!(boot(LOCKUP, 0).0, 1);
        // Hang again before the next healthy mark: the second event reaches the threshold.
        let (_, m) = boot(DOG, 0);
        assert_eq!(boot(DOG, m).0, 2);
        // Plain soft resets, pin resets and first boots with no marker still carry nothing.
        assert_eq!(boot(SREQ, 0).0, 0);
        assert_eq!(boot(0, 0).0, 0);
        assert_eq!(boot(PIN | DOG, 0).0, 0);
    }

    #[test]
    fn a_healthy_run_clears_the_count() {
        let (_, m1) = boot(DOG, PanicMark::boot(1).encode());
        assert!(PanicMark::decode(m1).is_some());
        // mark_healthy writes 0; a panic weeks later carries 0 and so counts 1, not 2.
        let (c, _) = boot(SREQ, 0);
        assert_eq!(c, 0);
        assert_eq!(PanicMark::next(PanicSource::Other, c).consecutive, 1);
    }

    #[test]
    fn a_panic_overwrites_the_boot_marker_without_double_counting() {
        let (carried, _) = boot(DOG, PanicMark::boot(0).encode());
        assert_eq!(carried, 1);
        // The handler writes next(source, carried): the same count the boot marker held.
        assert_eq!(
            PanicMark::next(PanicSource::Other, carried).consecutive,
            PanicMark::boot(carried).consecutive
        );
    }

    #[test]
    fn deliberate_resets_do_not_carry_a_stale_marker() {
        let stale = PanicMark::boot(1).encode();
        assert_eq!(boot(PIN, stale).0, 0);
        assert_eq!(boot(PIN | SREQ, stale).0, 0);
        assert_eq!(boot(1 << 16, stale).0, 0);
        assert_eq!(boot(SREQ, stale).0, 2);
    }

    /// The marker register and its copy in the retained RAM, as `chip::boot` keeps them.
    #[derive(Default)]
    struct Copies {
        gp: u8,
        ram: u8,
    }

    impl Copies {
        /// `take_reset_info`: reads the marker (the RAM copy if the register holds none), writes
        /// this boot's, and returns what it carries.
        fn boot(&mut self, reason: u32) -> u8 {
            let (gp, ram) = (PanicMark::decode(self.gp), PanicMark::decode(self.ram));
            let carried = PanicMark::carried_from(NRF52_CLASSES, reason, gp, ram);
            self.write(PanicMark::boot(carried));
            carried
        }

        /// A short supply dip: the brown-out reset clears the register and leaves the RAM.
        fn dip(&mut self) -> u8 {
            self.gp = 0;
            self.boot(0)
        }

        /// A watchdog reset: it clears the register too (measured), and sets its bit.
        fn watchdog(&mut self) -> u8 {
            self.gp = 0;
            self.boot(DOG)
        }

        /// A panic in a run that carried `carried`: its marker, then a software reset, which the
        /// next boot sees as `reason`.
        fn panic(&mut self, carried: u8, reason: u32) -> u8 {
            self.write(PanicMark::next(PanicSource::Fault, carried));
            self.boot(reason)
        }

        fn write(&mut self, m: PanicMark) {
            self.gp = m.encode();
            self.ram = self.gp;
        }
    }

    #[test]
    fn power_dips_never_reach_the_fault_console() {
        // A node that ran healthy for weeks (no marker), then a weak battery at dawn.
        let mut c = Copies::default();
        for dip in 1..=5 {
            assert_eq!(c.dip(), 0, "dip {dip}");
        }
        // Nor does a dip carry on a run of real failures, whatever marker the RAM kept.
        for source in [PanicSource::Unclean, PanicSource::Fault, PanicSource::Rng] {
            for consecutive in 1..=3 {
                let stale = PanicMark {
                    source,
                    consecutive,
                };
                assert_eq!(PanicMark::carried(0, Some(stale)), 0, "{stale:?}");
            }
        }
    }

    #[test]
    fn failures_after_a_power_dip_still_reach_the_fault_console() {
        let mut c = Copies::default();
        c.dip();
        assert_eq!((c.watchdog(), c.watchdog()), (1, 2), "watchdog");
        let mut c = Copies::default();
        c.dip();
        assert_eq!((c.boot(LOCKUP), c.boot(LOCKUP)), (1, 2), "lockup");
        let mut c = Copies::default();
        let mut carried = c.dip();
        for expected in 1..=2 {
            carried = c.panic(carried, SREQ);
            assert_eq!(carried, expected, "panic");
        }
        // The dip ends the run: the count starts again after it.
        assert_eq!((c.dip(), c.watchdog(), c.watchdog()), (0, 1, 2));
    }

    #[test]
    fn panics_behind_a_bootloader_that_clears_the_reason_reach_the_fault_console() {
        // The node panics at every boot, and the bootloader clears RESETREAS before each one.
        let mut c = Copies::default();
        let mut carried = c.boot(0);
        assert_eq!(carried, 0, "power on");
        for expected in 1..=3 {
            carried = c.panic(carried, 0);
            assert_eq!(carried, expected);
        }
        // A power dip clears the register: it ends the run here too.
        assert_eq!(c.dip(), 0);
    }

    #[test]
    fn unclean_marker_is_not_a_panic() {
        assert!(!PanicMark::boot(0).is_panic());
        assert!(PanicMark::next(PanicSource::Fault, 0).is_panic());
    }
}
