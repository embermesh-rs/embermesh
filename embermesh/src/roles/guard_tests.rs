//! The transmit guard in every role: unconfigured, configured, pending change, the upgrade path,
//! factory reset, and the refused-frame accounting. One generic harness boots a role on a RAM
//! volume and drives its console.

use std::boxed::Box;
use std::string::{String, ToString};

use meshcore::rng::{CryptoRng, Rng};

use crate::cli::CliCaps;
use crate::datastore::{CompanionStore, ServerStore};
use crate::effects::{ModemConfig, SaveMask};
use crate::prefs::{BuildDefaults, NodePrefs};
use crate::radio_ctl::RadioCtl;
use crate::role::{BootCfg, BootInPlace, Driver, MeshEvent, Persist, Role, RoleInfo, perform};
use crate::roles::companion::CompanionRole;
use crate::roles::repeater::RepeaterRole;
use crate::roles::room::RoomServerRole;
use crate::roles::sensor::SensorRole;
use crate::storage::Storage;
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
use crate::tx_guard::TxGate;

type Rd = QueueRadio<32>;
type Store = RamStorage<12, 6144>;

const T0_RTC: u32 = 1_700_000_000;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

fn cfg() -> BootCfg {
    BootCfg {
        firmware_version: "t",
        build_date: "t",
        manufacturer: "t",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 20,
    }
}

const SAVED: ModemConfig = ModemConfig {
    freq_mhz: 910.525,
    bw_khz: 62.5,
    sf: 7,
    cr: 5,
};

/// Which role, and how to build it and the prefs a volume holds after an in-place upgrade.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Repeater,
    Room,
    Sensor,
    Companion,
}

const SERVER_AND_COMPANION: [Kind; 4] = [Kind::Repeater, Kind::Room, Kind::Sensor, Kind::Companion];

impl Kind {
    fn marker(self) -> &'static str {
        match self {
            Kind::Companion => "/radio_unset",
            _ => "/repeater/radio_unset",
        }
    }

    /// A volume that already holds the role's prefs: ZephCore's, or an EmberMesh volume from
    /// before the guard.
    fn upgraded_store(self) -> Store {
        let b = BuildDefaults::default();
        let mut s = Store::new();
        match self {
            Kind::Companion => {
                block_on(CompanionStore::new(&mut s, b).save_prefs(&NodePrefs::companion(&b)))
                    .expect("seed prefs");
            }
            k => {
                let p = match k {
                    Kind::Room => NodePrefs::room(&b),
                    Kind::Sensor => NodePrefs::sensor(&b),
                    _ => NodePrefs::repeater(&b),
                };
                block_on(ServerStore::new(&mut s, b).save_prefs(&p)).expect("seed prefs");
            }
        }
        s
    }
}

/// A booted role of any kind.
struct Booted<Ro: Role + Persist<Store> + RoleInfo> {
    d: Box<Driver<Ro>>,
    rig: Rig,
    store: Store,
    t: u32,
    /// Every store the steps asked to save since [`Booted::take_saved`].
    saved: SaveMask,
    /// A save failed since this was last cleared.
    save_failed: bool,
}

impl<Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>> Booted<Ro> {
    fn boot(role: Ro, store: Store) -> Self {
        Self::boot_with(role, store, |_| {})
    }

    /// Boots after `pre` set up the radio control double.
    fn boot_with(
        role: Ro,
        store: Store,
        pre: impl FnOnce(&mut crate::testkit::RecordingRadioCtl),
    ) -> Self {
        Self::boot_cfg(role, store, &cfg(), pre)
    }

    /// [`boot_with`](Self::boot_with) for a build other than the default.
    fn boot_cfg(
        role: Ro,
        mut store: Store,
        cfg: &BootCfg,
        pre: impl FnOnce(&mut crate::testkit::RecordingRadioCtl),
    ) -> Self {
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(7);
        pre(&mut rig.radio);
        let mut d = Box::new(Driver::new(role));
        {
            let mut sys = rig.sys();
            block_on(d.role_mut().boot_in_place(
                &mut store,
                cfg,
                &mut sys,
                &mut TestCrypto(XorShiftRng(9)),
            ))
            .expect("boot");
        }
        Self {
            d,
            rig,
            store,
            t: 0,
            saved: SaveMask::NONE,
            save_failed: false,
        }
    }

    /// The stores saved since the last call.
    fn take_saved(&mut self) -> SaveMask {
        core::mem::replace(&mut self.saved, SaveMask::NONE)
    }

    /// One step at `t`, then the saves it asked for.
    fn step(&mut self, t: u32) {
        self.t = t;
        self.rig.clock.set(t);
        let step = {
            let mut sys = self.rig.sys();
            self.d.step(MeshEvent::TIMER, &mut sys)
        };
        self.saved |= step.save;
        if !step.save.is_empty() {
            let rep = block_on(perform(self.d.role_mut(), &step, &mut self.store));
            // Saves only fail where a test makes a write fail.
            assert!(rep.save.is_ok() || self.store.fail_path.is_some());
            self.save_failed |= rep.save.is_err();
        }
    }

    /// A console line and its reply text.
    fn say(&mut self, line: &str) -> String {
        let before = self.rig.console.output.len();
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.step(self.t + 1);
        let out = self.rig.console.output_str();
        let tail = String::from(&out[before..]);
        tail.split_once('\n').map_or(tail.clone(), |(_, r)| {
            r.trim().trim_start_matches("-> ").to_string()
        })
    }

    fn gate(&self) -> TxGate {
        self.rig.radio.tx_gate()
    }

    fn file(&mut self, path: &str) -> bool {
        block_on(self.store.len(path)).is_ok()
    }

    fn warned(&self) -> bool {
        self.rig.console.output_str().contains(
            "radio not configured: transmit disabled until a preset is set (set radio ...)",
        )
    }

    /// Reboot on the same volume.
    fn reboot(self, role: Ro) -> Self {
        Self::boot(role, self.store)
    }
}

type Rep = Booted<RepeaterRole<Rd>>;
type Room = Booted<RoomServerRole<Rd>>;
type Sens = Booted<SensorRole<Rd>>;
type Comp = Booted<CompanionRole<Rd, 24, 4>>;

/// The shared scenario, run per role through closures that build a fresh role.
fn scenario<Ro>(kind: Kind, make: impl Fn() -> Ro)
where
    Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
{
    // A fresh volume: unconfigured, warned, marker written, transmit off.
    let mut n = Booted::boot(make(), Store::new());
    assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?}");
    assert!(n.warned(), "{kind:?}");
    assert!(n.file(kind.marker()), "{kind:?}");
    n.step(5);
    assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?}");
    assert_eq!(n.say("advert"), "Err - radio not configured", "{kind:?}");
    assert_eq!(
        n.say("advert.zerohop"),
        "Err - radio not configured",
        "{kind:?}"
    );
    // `get radio` is the saved preset, as in ZephCore.
    assert_eq!(n.say("get radio"), "> 869.618,62.5,7,5", "{kind:?}");
    let active = n.say("get radio.active");
    assert!(
        active.contains("tx_enabled=0 (not configured)"),
        "{kind:?}: {active}"
    );

    // `set radio` saves the preset (the marker goes), the radio keeps running the old one: a
    // change is pending.
    assert!(
        n.say("set radio 910.525,62.5,7,5").starts_with("OK"),
        "{kind:?}"
    );
    assert_eq!(n.say("get radio"), "> 910.525,62.5,7,5", "{kind:?}");
    assert_eq!(n.gate(), TxGate::PendingReboot, "{kind:?}");
    assert!(
        !n.file(kind.marker()),
        "{kind:?}: marker removed with the save"
    );
    assert_eq!(
        n.say("advert"),
        "Err - radio change pending, reboot to apply",
        "{kind:?}"
    );
    let active = n.say("get radio.active");
    assert!(active.contains("> 869.618,62.5,7,5"), "{kind:?}: {active}");
    assert!(
        active.contains("tx_enabled=0 (pending reboot)"),
        "{kind:?}: {active}"
    );

    // Reboot: the preset runs, the gate opens, adverts are accepted.
    let mut n = n.reboot(make());
    assert_eq!(n.rig.radio.modem_cfg, Some(SAVED), "{kind:?}");
    assert_eq!(n.gate(), TxGate::Open, "{kind:?}");
    assert!(!n.warned(), "{kind:?}");
    assert!(n.say("advert").starts_with("OK"), "{kind:?}");
    assert!(n.say("get radio.active").contains("tx_enabled=1 (open)"));

    // Setting the same preset again changes nothing pending.
    assert!(n.say("set radio 910.525,62.5,7,5").starts_with("OK"));
    assert_eq!(n.gate(), TxGate::Open, "{kind:?}");

    // A factory reset formats the volume: the next boot is unconfigured again.
    block_on(n.store.format()).expect("format");
    let n = n.reboot(make());
    assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?}");
    assert!(n.warned(), "{kind:?}");
}

#[test]
fn repeater_follows_the_guard() {
    scenario(Kind::Repeater, || RepeaterRole::blank(Rd::new()));
}

#[test]
fn room_server_follows_the_guard() {
    scenario(Kind::Room, || RoomServerRole::blank(Rd::new()));
}

#[test]
fn sensor_follows_the_guard() {
    scenario(Kind::Sensor, || SensorRole::blank(Rd::new()));
}

#[test]
fn companion_follows_the_guard() {
    scenario(Kind::Companion, || {
        CompanionRole::<Rd, 24, 4>::blank(Rd::new())
    });
}

#[test]
fn a_volume_with_prefs_and_no_marker_is_configured_in_every_role() {
    // The in-place upgrade from ZephCore (or an earlier EmberMesh): nothing was ever "set", but
    // the prefs file is there, so transmit stays on.
    for kind in SERVER_AND_COMPANION {
        let store = kind.upgraded_store();
        match kind {
            Kind::Repeater => {
                let n: Rep = Booted::boot(RepeaterRole::blank(Rd::new()), store);
                assert_eq!(n.gate(), TxGate::Open);
                assert!(!n.warned());
            }
            Kind::Room => {
                let n: Room = Booted::boot(RoomServerRole::blank(Rd::new()), store);
                assert_eq!(n.gate(), TxGate::Open);
            }
            Kind::Sensor => {
                let n: Sens = Booted::boot(SensorRole::blank(Rd::new()), store);
                assert_eq!(n.gate(), TxGate::Open);
            }
            Kind::Companion => {
                let n: Comp = Booted::boot(CompanionRole::<Rd, 24, 4>::blank(Rd::new()), store);
                assert_eq!(n.gate(), TxGate::Open);
            }
        }
    }
}

#[test]
fn a_second_boot_of_a_never_configured_volume_stays_unconfigured() {
    // Boot 1 writes the default prefs; boot 2 sees a prefs file but also the marker.
    let mut n: Rep = Booted::boot(RepeaterRole::blank(Rd::new()), Store::new());
    assert!(n.file("/repeater/prefs.json"));
    let n = n.reboot(RepeaterRole::blank(Rd::new()));
    assert_eq!(n.gate(), TxGate::Unconfigured);
    assert!(n.warned());
}

#[test]
fn tempradio_transmits_on_the_temporary_preset_then_closes_again_when_unconfigured() {
    let mut n: Rep = Booted::boot(RepeaterRole::blank(Rd::new()), Store::new());
    assert!(n.say("tempradio 910.525,62.5,7,5,1").starts_with("OK"));
    assert_eq!(
        n.gate(),
        TxGate::Unconfigured,
        "not applied yet (2 s delay)"
    );
    n.step(n.t + 2_100);
    assert_eq!(n.rig.radio.modem_cfg, Some(SAVED));
    assert_eq!(n.gate(), TxGate::Open, "the preset asked for runs");
    n.step(n.t + 61_000);
    assert_eq!(
        n.gate(),
        TxGate::Unconfigured,
        "reverted to the unset default"
    );
}

#[test]
fn a_configured_node_with_a_pending_set_returns_to_open_when_the_radio_catches_up() {
    // The preset on flash and the one the radio runs agree again (here: the radio is retuned to
    // the saved preset, as a tempradio revert does).
    let mut n: Rep = Booted::boot(
        RepeaterRole::blank(Rd::new()),
        Kind::Repeater.upgraded_store(),
    );
    n.say("set radio 910.525,62.5,7,5");
    assert_eq!(n.gate(), TxGate::PendingReboot);
    {
        let sys = n.rig.sys();
        sys.radio.set_modem(SAVED);
    }
    n.step(n.t + 1);
    assert_eq!(n.gate(), TxGate::Open);
}

/// A refused frame is dropped and counted, never queued for later: the dispatcher frees it, and
/// the zero-hop boot advert does not reappear when the gate opens.
#[test]
fn a_refused_frame_is_dropped_not_requeued() {
    let mut n: Rep = Booted::boot(
        RepeaterRole::blank(Rd::new()),
        Kind::Repeater.upgraded_store(),
    );
    n.d.role_mut().mesh_mut().radio().blocked = true;
    n.step(11_000); // the boot advert is due at 10 s, sent 500 ms later
    n.step(12_000);
    let blocked = n.d.role_mut().mesh_mut().radio().blocked_count;
    assert!(blocked >= 1, "the boot advert was refused");
    assert!(n.d.role_mut().mesh_mut().radio().tx_log.is_empty());
    // The frame is gone: opening the radio does not send it, and nothing retried while closed.
    n.d.role_mut().mesh_mut().radio().blocked = false;
    for t in (13_000..40_000).step_by(1_000) {
        n.step(t);
    }
    assert!(n.d.role_mut().mesh_mut().radio().tx_log.is_empty());
    assert_eq!(n.d.role_mut().mesh_mut().radio().blocked_count, blocked);
}

#[test]
fn companion_set_radio_params_enables_transmit_at_once() {
    let mut n: Comp = Booted::boot(CompanionRole::<Rd, 24, 4>::blank(Rd::new()), Store::new());
    assert_eq!(n.gate(), TxGate::Unconfigured);
    n.rig.link.connect();
    n.step(1);
    // CMD_SET_RADIO_PARAMS: kHz, Hz, sf, cr.
    let mut f = std::vec![11u8];
    f.extend_from_slice(&910_525u32.to_le_bytes());
    f.extend_from_slice(&62_500u32.to_le_bytes());
    f.extend_from_slice(&[7, 5]);
    assert!(n.rig.link.push_rx(&f));
    n.step(2);
    assert_eq!(n.rig.radio.modem_cfg, Some(SAVED), "applied live");
    assert_eq!(n.gate(), TxGate::Open);
    assert!(
        !n.file("/radio_unset"),
        "the marker went with the prefs save"
    );
}

#[test]
fn a_bad_companion_preset_leaves_transmit_off() {
    let mut n: Comp = Booted::boot(CompanionRole::<Rd, 24, 4>::blank(Rd::new()), Store::new());
    n.rig.link.connect();
    n.step(1);
    let mut f = std::vec![11u8];
    f.extend_from_slice(&1_000u32.to_le_bytes()); // 1 MHz: out of range
    f.extend_from_slice(&62_500u32.to_le_bytes());
    f.extend_from_slice(&[7, 5]);
    assert!(n.rig.link.push_rx(&f));
    n.step(2);
    assert_eq!(n.gate(), TxGate::Unconfigured);
}

/// KISS prefs are RAM-only and the radio runs the build default at every boot, so a boot always
/// closes the gate until the host sends SET_RADIO (tested in `kiss/tests.rs`); the console
/// carries the KISS byte stream, so no warning text is written to it.
#[test]
fn kiss_boot_closes_the_gate_without_console_text() {
    use crate::roles::kiss::KissRole;
    let mut rig = Rig::new();
    rig.rng = XorShiftRng(7);
    rig.radio.gate = TxGate::Open;
    let mut store = Store::new();
    let mut d = Box::new(Driver::new(KissRole::blank(Rd::new())));
    {
        let mut sys = rig.sys();
        block_on(d.role_mut().boot_in_place(
            &mut store,
            &cfg(),
            &mut sys,
            &mut TestCrypto(XorShiftRng(9)),
        ))
        .expect("boot");
    }
    assert_eq!(rig.radio.tx_gate(), TxGate::Unconfigured);
    assert_eq!(rig.console.output_str(), "");
}

/// Adaptive CAD and RX duty cycle in every role.
mod cad_duty {
    use super::*;
    use crate::radio_ctl::{CadPrefs, CadVisit};

    fn default_prefs(kind: Kind) -> NodePrefs {
        let b = BuildDefaults::default();
        match kind {
            Kind::Companion => NodePrefs::companion(&b),
            Kind::Room => NodePrefs::room(&b),
            Kind::Sensor => NodePrefs::sensor(&b),
            Kind::Repeater => NodePrefs::repeater(&b),
        }
    }

    fn prefs_of<Ro: Role + Persist<Store> + RoleInfo>(n: &Booted<Ro>) -> NodePrefs {
        n.d.role().prefs().clone()
    }

    /// One `#[test]` per role for a generic scenario `$f(kind, make)`.
    macro_rules! per_role {
        ($name:ident, $f:ident) => {
            mod $name {
                use super::*;
                #[test]
                fn repeater() {
                    $f(Kind::Repeater, || RepeaterRole::blank(Rd::new()));
                }
                #[test]
                fn room() {
                    $f(Kind::Room, || RoomServerRole::blank(Rd::new()));
                }
                #[test]
                fn sensor() {
                    $f(Kind::Sensor, || SensorRole::blank(Rd::new()));
                }
                #[test]
                fn companion() {
                    $f(Kind::Companion, || {
                        CompanionRole::<Rd, 24, 4>::blank(Rd::new())
                    });
                }
            }
        };
    }

    // ---- boot: apply_cad_prefs ----

    fn boot_applies_cad_prefs<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot_with(make(), kind.upgraded_store(), |r| {
            r.cad_apply_result = Some((-2, 21));
        });
        let want = CadPrefs::from(&default_prefs(kind));
        assert_eq!(n.rig.radio.cad_applied.as_slice(), [want], "{kind:?}");
        let p = prefs_of(&n);
        assert_eq!((p.cad_offset, p.cad_base), (-2, 21), "{kind:?}: read back");
        // The boot read-back is not saved: the volume still holds the old values, which a plain
        // reboot (the double echoes the prefs) shows.
        n.step(5);
        assert!(!n.take_saved().contains(SaveMask::PREFS), "{kind:?}");
        let n = n.reboot(make());
        let p = prefs_of(&n);
        assert_eq!(
            (p.cad_offset, p.cad_base),
            (0, 0),
            "{kind:?}: not persisted"
        );
    }
    per_role!(boot_cad, boot_applies_cad_prefs);

    // ---- boot and CLI: the FEM's RX gain (`radio.fem.rxgain`) ----

    fn fem_rx_gain_follows_the_pref<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        use meshcore::kiss::HW_FEM_RX_GAIN as RX;
        let fem = |r: &mut crate::testkit::RecordingRadioCtl| r.fem_caps = RX;
        // Boot applies the pref (default on), as ZephCore's `apply_radio_prefs`.
        let mut n = Booted::boot_with(make(), kind.upgraded_store(), fem);
        assert_eq!(n.rig.radio.fem_sets.as_slice(), [(RX, true)], "{kind:?}");
        assert_eq!(n.say("get radio.fem.rxgain"), "> on", "{kind:?}");
        // Live and saved.
        assert_eq!(
            n.say("set radio.fem.rxgain off"),
            "OK - radio.fem.rxgain=0",
            "{kind:?}"
        );
        assert_eq!(n.rig.radio.fem_values & RX, 0, "{kind:?}");
        n.step(5);
        assert!(n.take_saved().contains(SaveMask::PREFS), "{kind:?}");
        // The next boot applies the saved pref.
        let mut n = Booted::boot_with(make(), n.store, fem);
        assert_eq!(n.rig.radio.fem_sets.as_slice(), [(RX, false)], "{kind:?}");
        assert_eq!(n.say("get radio.fem.rxgain"), "> off", "{kind:?}");
        // A board without a switchable FEM: unsupported, the pref saved all the same.
        let mut n = Booted::boot(make(), n.store);
        assert!(n.rig.radio.fem_sets.is_empty(), "{kind:?}");
        assert_eq!(
            n.say("set radio.fem.rxgain on"),
            "Error: unsupported",
            "{kind:?}"
        );
        assert_eq!(n.say("get radio.fem.rxgain"), "> on", "{kind:?}");
        assert_eq!(prefs_of(&n).fem_rxgain, 1, "{kind:?}");
    }
    per_role!(fem_rx_gain, fem_rx_gain_follows_the_pref);

    // ---- CLI host methods ----

    fn cli_reaches_the_radio<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot(make(), kind.upgraded_store());
        n.rig.radio.dc_restarts = 7;
        assert_eq!(n.say("get dc.restarts"), "> 7", "{kind:?}");
        let before = n.rig.radio.cad_applied.len();
        assert!(n.say("set cad.offset 3").starts_with("OK"), "{kind:?}");
        assert_eq!(n.rig.radio.cad_applied.len(), before + 1, "{kind:?}");
        assert_eq!(n.rig.radio.cad_applied.last().unwrap().offset, 3);
        assert_eq!(n.rig.radio.cad_resets, 0);
        assert!(n.say("set cad.reset").starts_with("OK"), "{kind:?}");
        assert_eq!(n.rig.radio.cad_resets, 1, "{kind:?}");
        assert_eq!(n.rig.radio.cad_applied.len(), before + 2, "{kind:?}");
        assert_eq!(n.rig.radio.cad_applied.last().unwrap().offset, 0);
    }
    per_role!(cli_cad, cli_reaches_the_radio);

    // ---- `get radio.active` while the radio is off its settings ----

    fn active_is_truthful<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot(make(), kind.upgraded_store());
        let sound = n.say("get radio.active");
        assert!(sound.contains(" tx_enabled=1 (open) "), "{kind:?}: {sound}");
        // Off the air, being retried.
        n.rig.radio.off_settings = Some(None);
        assert_eq!(
            n.say("get radio.active"),
            "> unknown tx_enabled=0 (settings not applied) tx_blocked=0 pkt_status_retries=0 \
             rssi_zero=0 dc:off",
            "{kind:?}"
        );
        // Receiving on older settings (the radio refused the ones asked for).
        let run = ModemConfig {
            freq_mhz: 869.618,
            bw_khz: 62.5,
            sf: 8,
            cr: 5,
        };
        n.rig.radio.off_settings = Some(Some((run, 14)));
        assert_eq!(
            n.say("get radio.active"),
            "> 869.618,62.5,8,5 tx=14 tx_enabled=0 (settings not applied) tx_blocked=0 \
             pkt_status_retries=0 rssi_zero=0 dc:off",
            "{kind:?}"
        );
        // The chip was restarted: said at the end, and the flag for a radio that did not receive is
        // set once.
        n.rig.radio.off_settings = Some(None);
        n.rig.radio.restarts = Some((3, "no answer"));
        assert_eq!(
            n.say("get radio.active"),
            "> unknown tx_enabled=0 (settings not applied) tx_blocked=0 pkt_status_retries=0 \
             rssi_zero=0 dc:off restarts=3 (no answer)",
            "{kind:?}"
        );
        n.step(5);
        assert!(n.say("stats-core").contains("\"errors\":4"), "{kind:?}");
        n.rig.radio.restarts = None;
        // The settings in force again: the reply is what it was.
        n.rig.radio.off_settings = None;
        assert_eq!(n.say("get radio.active"), sound, "{kind:?}");
    }
    per_role!(radio_active_truthful, active_is_truthful);

    // ---- RX duty cycle policy (A1) and `get radio.active` ----

    fn duty_cycle_policy<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let honoured = matches!(kind, Kind::Companion | Kind::Sensor);
        let mut n = Booted::boot(make(), kind.upgraded_store());
        assert_eq!(n.rig.radio.dc_wanted, Some(false), "{kind:?}: default off");
        assert!(n.say("get radio.active").ends_with(" dc:off"), "{kind:?}");
        // The pref is stored whatever the role does with it.
        assert_eq!(n.say("set rxduty on"), "OK - rxduty=1 (reboot to apply)");
        assert_eq!(n.say("get rxduty"), "> 1");
        assert_eq!(n.rig.radio.dc_wanted, Some(false), "applied at boot only");

        let mut n = n.reboot(make());
        assert_eq!(n.rig.radio.dc_wanted, Some(honoured), "{kind:?}");
        let active = n.say("get radio.active");
        let want = if honoured {
            " dc:off"
        } else {
            " dc:forced-off"
        };
        assert!(active.ends_with(want), "{kind:?}: {active}");
        // What the chip really does wins.
        n.rig.radio.dc_active = true;
        assert!(n.say("get radio.active").ends_with(" dc:on"), "{kind:?}");
        // Wanted but not viable at this modem setting: reported apart from "off" where honoured.
        n.rig.radio.dc_active = false;
        n.rig.radio.dc_fallback = true;
        let active = n.say("get radio.active");
        let want = if honoured {
            " dc:fallback"
        } else {
            " dc:forced-off"
        };
        assert!(active.ends_with(want), "{kind:?}: {active}");
        n.rig.radio.dc_fallback = false;

        // Back off: continuous RX again, nothing forced.
        n.rig.radio.dc_active = false;
        assert_eq!(n.say("set rxduty off"), "OK - rxduty=0 (reboot to apply)");
        let mut n = n.reboot(make());
        assert_eq!(n.rig.radio.dc_wanted, Some(false), "{kind:?}");
        assert!(n.say("get radio.active").ends_with(" dc:off"), "{kind:?}");
    }
    per_role!(duty_cycle, duty_cycle_policy);

    // ---- offset persistence (Dispatcher::maintenance parity) ----

    fn offset_changes_are_saved<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot(make(), kind.upgraded_store());
        n.step(10);
        n.take_saved();
        // No base yet: nothing to observe.
        n.step(20);
        assert!(n.take_saved().is_empty(), "{kind:?}");
        // The first observation is the shadow; when it differs from the prefs (the boot read-back
        // ran before the chip was configured) it is also written back and saved, as ZephCore does
        // at boot.
        n.rig.radio.cad_ob = Some((3, 21));
        n.step(30);
        assert!(
            n.take_saved().contains(SaveMask::PREFS),
            "{kind:?}: boot write-back"
        );
        let p = prefs_of(&n);
        assert_eq!(
            (p.cad_offset, p.cad_base),
            (3, 21),
            "{kind:?}: live in pref"
        );
        n.step(40);
        assert!(
            !n.take_saved().contains(SaveMask::PREFS),
            "{kind:?}: steady"
        );
        // A new offset is saved at once, with the base.
        n.rig.radio.cad_ob = Some((2, 21));
        n.step(50);
        assert!(n.take_saved().contains(SaveMask::PREFS), "{kind:?}: offset");
        let p = prefs_of(&n);
        assert_eq!((p.cad_offset, p.cad_base), (2, 21), "{kind:?}");
        n.step(60);
        assert!(!n.take_saved().contains(SaveMask::PREFS), "{kind:?}: once");
        // A base change alone (a new preset) is saved too.
        n.rig.radio.cad_ob = Some((2, 24));
        n.step(70);
        assert!(n.take_saved().contains(SaveMask::PREFS), "{kind:?}: base");
        // It is on the volume: the next boot reads it back.
        let n = n.reboot(make());
        let p = prefs_of(&n);
        assert_eq!((p.cad_offset, p.cad_base), (2, 24), "{kind:?}: persisted");
    }
    per_role!(offset, offset_changes_are_saved);

    // ---- listen-before-talk outcomes ----

    fn lbt_stats_and_ceiling<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot(make(), kind.upgraded_store());
        n.rig.radio.lbt_text = " clr:3 busy:1(25%) rx:0 err:0 gate:0 slot:12ms cad:4s";
        assert_eq!(
            n.say("get lbt.stats"),
            "> streak:0ms max:0ms ref:0 ceil:0 clr:3 busy:1(25%) rx:0 err:0 gate:0 slot:12ms cad:4s",
            "{kind:?}"
        );
        assert_eq!(n.rig.radio.lbt_resets, 0, "{kind:?}");
        assert_eq!(n.say("clear stats"), "(OK - stats reset)", "{kind:?}");
        assert_eq!(n.rig.radio.lbt_resets, 1, "{kind:?}");

        let slots = if matches!(kind, Kind::Companion) {
            "> slots (est=-1.0 win=0)"
        } else {
            "> slots (est=0.0 win=10)"
        };
        assert_eq!(n.say("get txdelay"), slots, "{kind:?}");

        n.take_saved();
        assert_eq!(n.say("set cad.ceiling 20"), "OK", "{kind:?}");
        n.step(n.t + 10);
        assert!(n.take_saved().contains(SaveMask::PREFS), "{kind:?}");
        let mut n = n.reboot(make());
        assert_eq!(n.say("get cad.ceiling"), "> 20", "{kind:?}");
    }
    per_role!(lbt_cli, lbt_stats_and_ceiling);

    // ---- starvation relax ----

    /// Steps every 100 ms up to `until`, returning the first time `cad_relaxes` moved.
    fn run_until<Ro>(n: &mut Booted<Ro>, until: u32) -> Option<u32>
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut t = n.t;
        while t < until {
            t += 100;
            n.step(t);
            if n.rig.radio.cad_relaxes > 0 {
                return Some(t);
            }
        }
        None
    }

    macro_rules! server_starvation {
        ($name:ident, $ty:ident, $kind:expr) => {
            mod $name {
                use super::*;

                fn node() -> Booted<$ty<Rd>> {
                    let mut n = Booted::boot($ty::blank(Rd::new()), $kind.upgraded_store());
                    n.rig.radio.cad_ob = Some((0, 21));
                    n.step(10);
                    assert!(n.say("advert").starts_with("OK"));
                    n.take_saved();
                    n
                }

                #[test]
                fn lbt_refusals_relax_cad_after_the_starvation_window_and_persist() {
                    let mut n = node();
                    n.d.role_mut().mesh_mut().radio().lbt_refuse = u32::MAX;
                    // `cad.ceiling` sends each advert after 15 s; a new one every 5 s keeps the
                    // queue from emptying, which would end the streak.
                    let t = (5_000..200_000)
                        .step_by(5_000)
                        .find_map(|t| {
                            let at = run_until(&mut n, t);
                            assert!(n.say("advert").starts_with("OK"));
                            at
                        })
                        .expect("relaxed");
                    assert!(n.d.role_mut().mesh_mut().radio().no_lbt_sends > 0);
                    // The dispatcher's 60 s window, from the first refusal.
                    assert!((60_000..70_000).contains(&t), "relaxed at {t}");
                    assert_eq!(n.rig.radio.cad_relaxes, 1);
                    // The step that relaxed also saved the new offset.
                    assert!(n.take_saved().contains(SaveMask::PREFS));
                    assert_eq!(prefs_of(&n).cad_offset, 1);
                    let n = n.reboot($ty::blank(Rd::new()));
                    assert_eq!(prefs_of(&n).cad_offset, 1);
                }

                #[test]
                fn gate_refusals_never_start_a_streak() {
                    let mut n = node();
                    n.d.role_mut().mesh_mut().radio().blocked = true;
                    assert_eq!(run_until(&mut n, 200_000), None);
                    assert_eq!(n.rig.radio.cad_relaxes, 0);
                    assert!(n.d.role_mut().mesh_mut().radio().blocked_count > 0);
                    assert!(!n.take_saved().contains(SaveMask::PREFS));
                }

                #[test]
                fn a_sent_frame_ends_the_streak() {
                    let mut n = node();
                    n.d.role_mut().mesh_mut().radio().lbt_refuse = 100;
                    // Refused for a while, then it goes out: nothing relaxes.
                    assert_eq!(run_until(&mut n, 100_000), None);
                    assert_eq!(n.rig.radio.cad_relaxes, 0);
                }
            }
        };
    }
    server_starvation!(repeater_starvation, RepeaterRole, Kind::Repeater);
    server_starvation!(room_starvation, RoomServerRole, Kind::Room);
    server_starvation!(sensor_starvation, SensorRole, Kind::Sensor);

    // ---- tempradio visit ----

    fn tempradio_visits<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot(make(), kind.upgraded_store());
        // A different preset: the visit starts at that preset's base.
        assert!(n.say("tempradio 910.525,62.5,7,5,1").starts_with("OK"));
        assert!(n.rig.radio.cad_visits.is_empty(), "{kind:?}: 2 s delay");
        n.step(n.t + 2_100);
        assert_eq!(
            n.rig.radio.cad_visits.as_slice(),
            [CadVisit::Begin { new_preset: true }],
            "{kind:?}"
        );
        n.step(n.t + 61_000);
        assert_eq!(
            n.rig.radio.cad_visits.as_slice(),
            [CadVisit::Begin { new_preset: true }, CadVisit::End],
            "{kind:?}"
        );
        // The preset already running: the visit keeps the learned offset.
        let p = prefs_of(&n);
        let same = std::format!("tempradio {},{},{},{},1", p.freq, p.bw, p.sf, p.cr);
        assert!(n.say(&same).starts_with("OK"), "{kind:?}");
        n.step(n.t + 2_100);
        assert_eq!(
            n.rig.radio.cad_visits.last(),
            Some(&CadVisit::Begin { new_preset: false }),
            "{kind:?}"
        );
    }
    macro_rules! tempradio_role {
        ($name:ident, $kind:expr, $make:expr) => {
            #[test]
            fn $name() {
                tempradio_visits($kind, $make);
            }
        };
    }
    tempradio_role!(tempradio_repeater, Kind::Repeater, || RepeaterRole::blank(
        Rd::new()
    ));
    tempradio_role!(tempradio_room, Kind::Room, || RoomServerRole::blank(
        Rd::new()
    ));
    tempradio_role!(tempradio_sensor, Kind::Sensor, || SensorRole::blank(
        Rd::new()
    ));
}

#[test]
fn an_unmountable_volume_is_warned_about_in_every_role() {
    use crate::storage::UNMOUNTABLE_WARNING;
    let unmountable = || {
        let mut s = Store::new();
        s.unmountable = true;
        s
    };
    let outputs = [
        Rep::boot(RepeaterRole::blank(Rd::new()), unmountable())
            .rig
            .console
            .output_str()
            .to_string(),
        Room::boot(RoomServerRole::blank(Rd::new()), unmountable())
            .rig
            .console
            .output_str()
            .to_string(),
        Sens::boot(SensorRole::blank(Rd::new()), unmountable())
            .rig
            .console
            .output_str()
            .to_string(),
        Comp::boot(CompanionRole::<Rd, 24, 4>::blank(Rd::new()), unmountable())
            .rig
            .console
            .output_str()
            .to_string(),
    ];
    for out in outputs {
        assert!(out.contains(UNMOUNTABLE_WARNING), "{out:?}");
        // One line, in the style of the other boot warnings.
        assert_eq!(UNMOUNTABLE_WARNING.matches('\n').count(), 1);
        assert!(UNMOUNTABLE_WARNING.ends_with("\r\n"));
    }
}

#[test]
fn a_mountable_volume_prints_no_storage_warning() {
    let n: Rep = Booted::boot(RepeaterRole::blank(Rd::new()), Store::new());
    assert!(!n.rig.console.output_str().contains("storage cannot"));
    let n: Comp = Booted::boot(CompanionRole::<Rd, 24, 4>::blank(Rd::new()), Store::new());
    assert!(!n.rig.console.output_str().contains("storage cannot"));
}

/// A power cut at any point of the first boot, on a fresh volume or over a damaged
/// `prefs.json`, must not leave a volume that transmits after the next boot.
mod power_cut {
    use super::*;
    use crate::datastore::paths;

    fn every_cut_stays_closed<Ro>(json: &str, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        for damaged in [false, true] {
            let seed = || {
                let mut s = Store::new();
                if damaged {
                    s.put(json, b"not json").expect("seed");
                }
                s
            };
            let ops = Booted::boot(make(), seed()).store.ops;
            for cut in 0..=ops {
                let mut store = seed();
                store.cut_at_op = Some(cut);
                // A boot that fails outright leaves the volume as the cut did.
                let mut rig = Rig::new();
                let mut d = Box::new(Driver::new(make()));
                let _ = block_on(d.role_mut().boot_in_place(
                    &mut store,
                    &cfg(),
                    &mut rig.sys(),
                    &mut TestCrypto(XorShiftRng(9)),
                ));
                store.cut_at_op = None;
                let n = Booted::boot(make(), store);
                assert_eq!(n.gate(), TxGate::Unconfigured, "{json} {damaged} {cut}");
            }
        }
    }

    #[test]
    fn a_cut_during_the_first_boot_leaves_transmit_off() {
        every_cut_stays_closed(paths::SERVER_PREFS_JSON, || RepeaterRole::blank(Rd::new()));
        every_cut_stays_closed(
            paths::SERVER_PREFS_JSON,
            || RoomServerRole::blank(Rd::new()),
        );
        every_cut_stays_closed(paths::SERVER_PREFS_JSON, || SensorRole::blank(Rd::new()));
        every_cut_stays_closed(paths::COMPANION_PREFS_JSON, || {
            CompanionRole::<Rd, 24, 4>::blank(Rd::new())
        });
    }
}

/// A saved preset the radio cannot use: the default one runs, and nothing is transmitted on it
/// until a preset is set.
mod refused_preset {
    use super::*;
    use crate::datastore::paths;
    use crate::prefs::RadioKind;
    use crate::storage::SliceSource;

    fn lr1110_build() -> BuildDefaults {
        BuildDefaults {
            radio_kind: RadioKind::Lr1110,
            ..BuildDefaults::default()
        }
    }

    fn lr2021_cfg() -> BootCfg {
        let mut c = cfg();
        c.build.radio_kind = RadioKind::Lr2021;
        c.cli_caps.build.radio_kind = RadioKind::Lr2021;
        c
    }

    fn lr1110_cfg() -> BootCfg {
        let mut c = cfg();
        c.build = lr1110_build();
        c.cli_caps.build = lr1110_build();
        c
    }

    fn boot<Ro>(role: Ro, store: Store) -> Booted<Ro>
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        Booted::boot_cfg(role, store, &lr1110_cfg(), |_| {})
    }

    /// A saved preset: (frequency MHz, spreading factor, bandwidth kHz, coding rate).
    type Preset = (f32, u8, f32, u8);

    /// Invalid on every radio.
    const BAD: [Preset; 7] = [
        (0.0, 8, 62.5, 5),
        (5000.0, 8, 62.5, 5),
        (f32::NAN, 8, 62.5, 5),
        (f32::INFINITY, 8, 62.5, 5),
        (915.0, 0, 62.5, 5),
        (915.0, 13, 62.5, 5),
        (915.0, 8, 100.0, 5),
    ];
    /// Real on an LR2021, not on an SX126x or an LR1110.
    const HIGH: [Preset; 2] = [(1000.0, 8, 62.5, 5), (2400.0, 8, 62.5, 5)];
    /// Real on an SX126x, not on an LR1110.
    const SLOW: Preset = (915.0, 8, 7.8, 5);

    fn saved(kind: Kind, (freq, sf, bw, cr): Preset) -> NodePrefs {
        let b = BuildDefaults::default();
        let mut p = match kind {
            Kind::Companion => NodePrefs::companion(&b),
            Kind::Room => NodePrefs::room(&b),
            Kind::Sensor => NodePrefs::sensor(&b),
            Kind::Repeater => NodePrefs::repeater(&b),
        };
        (p.freq, p.sf, p.bw, p.cr) = (freq, sf, bw, cr);
        p
    }

    /// A volume that already holds a `prefs.json` with the preset and no marker.
    fn json_store(kind: Kind, preset: Preset) -> Store {
        let b = BuildDefaults::default();
        let mut s = Store::new();
        let p = saved(kind, preset);
        if kind == Kind::Companion {
            block_on(CompanionStore::new(&mut s, b).save_prefs(&p)).expect("seed prefs");
        } else {
            block_on(ServerStore::new(&mut s, b).save_prefs(&p)).expect("seed prefs");
        }
        s
    }

    /// A volume that holds only the binary prefs file of older firmware, with the preset.
    fn legacy_store(kind: Kind, (f, s_f, b_w, cr): Preset) -> Store {
        // Offsets of freq, sf, cr and bw, and the path, per file format.
        let (path, freq, sf, bw) = if kind == Kind::Companion {
            (paths::COMPANION_PREFS_LEGACY, 56, 60, 64)
        } else {
            (paths::SERVER_PREFS_LEGACY, 72, 112, 116)
        };
        let mut bin = [0u8; 200];
        // The node name follows the 4-byte airtime factor in both formats.
        bin[4..10].copy_from_slice(b"Legacy");
        bin[freq..freq + 4].copy_from_slice(&f.to_le_bytes());
        bin[sf..sf + 2].copy_from_slice(&[s_f, cr]);
        bin[bw..bw + 4].copy_from_slice(&b_w.to_le_bytes());
        let mut s = Store::new();
        block_on(s.write_atomic(path, &mut SliceSource::new(&bin))).expect("seed legacy");
        s
    }

    fn stays_closed<Ro>(kind: Kind, make: impl Fn() -> Ro, cfg: &BootCfg, store: Store, what: &str)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let boot = |store| Booted::boot_cfg(make(), store, cfg, |_| {});
        // The default preset runs, and nothing is transmitted on it.
        let mut n = boot(store);
        assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?} {what}");
        assert!(n.warned(), "{kind:?} {what}");
        assert!(n.file(kind.marker()), "{kind:?} {what}");
        assert_eq!(n.say("get radio"), "> 869.618,62.5,7,5", "{kind:?} {what}");
        assert_eq!(
            n.say("advert"),
            "Err - radio not configured",
            "{kind:?} {what}"
        );

        // Another boot, and a setting saved in between, change nothing.
        let mut n = boot(n.store);
        assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?} {what}");
        n.say("set name Other");
        let mut n = boot(n.store);
        assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?} {what}");

        // Invalid values are refused, a good preset opens transmit after the reboot.
        for bad in [
            "set radio 0,62.5,7,5",
            "set radio nan,62.5,7,5",
            "set radio 915,62.5,13,5",
            "set radio 915,62.5,264,5",
            "set radio 915,62.5,7,261",
            "set radio 915,100,7,5",
            "set radio 1000,62.5,7,5",
            "set freq 1000",
            "tempradio 915,62.5,264,5,1",
        ] {
            // The recording console is small: keep it from filling up.
            n.rig.console.output.clear();
            assert!(n.say(bad).starts_with("Error"), "{kind:?} {bad}");
        }
        assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?} {what}");
        assert!(n.file(kind.marker()), "{kind:?} {what}");
        assert!(
            n.say("set radio 910.525,62.5,7,5").starts_with("OK"),
            "{kind:?} {what}"
        );
        let n = boot(n.store);
        assert_eq!(n.rig.radio.modem_cfg, Some(SAVED), "{kind:?} {what}");
        assert_eq!(n.gate(), TxGate::Open, "{kind:?} {what}");
    }

    /// [`stays_closed`] for every role, both file formats and each preset.
    fn every_role_stays_closed(cfg: &BootCfg, presets: &[Preset]) {
        for &preset in presets {
            for (format, store) in [
                ("json", json_store as fn(Kind, Preset) -> Store),
                ("legacy", legacy_store),
            ] {
                let what = std::format!("{format} {preset:?}");
                let store = |k| store(k, preset);
                stays_closed(
                    Kind::Repeater,
                    || RepeaterRole::blank(Rd::new()),
                    cfg,
                    store(Kind::Repeater),
                    &what,
                );
                stays_closed(
                    Kind::Room,
                    || RoomServerRole::blank(Rd::new()),
                    cfg,
                    store(Kind::Room),
                    &what,
                );
                stays_closed(
                    Kind::Sensor,
                    || SensorRole::blank(Rd::new()),
                    cfg,
                    store(Kind::Sensor),
                    &what,
                );
                stays_closed(
                    Kind::Companion,
                    || CompanionRole::<Rd, 24, 4>::blank(Rd::new()),
                    cfg,
                    store(Kind::Companion),
                    &what,
                );
            }
        }
    }

    #[test]
    fn an_invalid_saved_preset_keeps_transmit_off_on_an_sx126x() {
        every_role_stays_closed(&cfg(), &BAD);
    }

    #[test]
    fn an_invalid_saved_preset_keeps_transmit_off_on_an_lr1110() {
        every_role_stays_closed(&lr1110_cfg(), &BAD);
        every_role_stays_closed(&lr1110_cfg(), &[SLOW]);
    }

    #[test]
    fn a_saved_frequency_the_radio_lacks_keeps_transmit_off() {
        every_role_stays_closed(&cfg(), &HIGH);
        every_role_stays_closed(&lr1110_cfg(), &HIGH);
        every_role_stays_closed(&lr2021_cfg(), &HIGH[..1]);
    }

    #[test]
    fn an_lr2021_runs_a_saved_2400() {
        for store in [json_store, legacy_store] {
            let n = Booted::boot_cfg(
                RepeaterRole::blank(Rd::new()),
                store(Kind::Repeater, HIGH[1]),
                &lr2021_cfg(),
                |_| {},
            );
            assert_eq!(n.gate(), TxGate::Open);
            assert_eq!(n.rig.radio.modem_cfg.map(|m| m.freq_mhz), Some(2400.0));
        }
    }

    #[test]
    fn an_lr1110_refuses_7k8_from_the_console() {
        let mut n = boot(RepeaterRole::blank(Rd::new()), Store::new());
        assert_eq!(
            n.say("set radio 915,7.8,8,5"),
            "Error: freq 150-2500, bw 10-500 (a LoRa bandwidth), sf 5-12, cr 5-8, or default"
        );
        assert_eq!(n.gate(), TxGate::Unconfigured);
    }

    /// The rest of an older server file survives, and no `prefs.json` with the default preset is
    /// written at the boot that refuses the preset. A companion file is rejected as a whole,
    /// except for a preset that is only wrong for this radio.
    #[test]
    fn a_refused_legacy_preset_writes_no_prefs_json() {
        for preset in [SLOW, HIGH[0], BAD[0]] {
            let mut n = boot(
                CompanionRole::<Rd, 24, 4>::blank(Rd::new()),
                legacy_store(Kind::Companion, preset),
            );
            // Presets that are only wrong for this radio keep the file's other settings.
            assert_eq!(n.say("get name") == "> Legacy", preset != BAD[0]);
            assert!(!n.file(paths::COMPANION_PREFS_JSON));
            assert!(n.file(Kind::Companion.marker()));
            let mut n = boot(
                RepeaterRole::blank(Rd::new()),
                legacy_store(Kind::Repeater, preset),
            );
            assert_eq!(n.say("get name"), "> Legacy");
            assert!(!n.file(paths::SERVER_PREFS_JSON));
            assert!(n.file(Kind::Repeater.marker()));
        }
    }

    /// The coding rate is clamped to 5-8 on load, as ZephCore does: the preset still counts.
    #[test]
    fn a_saved_coding_rate_out_of_range_is_clamped() {
        for (cr, want) in [(0, 5), (99, 8)] {
            for store in [json_store, legacy_store] {
                let n: Rep = Booted::boot(
                    RepeaterRole::blank(Rd::new()),
                    store(Kind::Repeater, (915.0, 8, 62.5, cr)),
                );
                assert_eq!(n.gate(), TxGate::Open);
                assert_eq!(n.rig.radio.modem_cfg.map(|m| m.cr), Some(want));
            }
        }
    }

    #[test]
    fn a_valid_saved_preset_runs_and_transmits() {
        for preset in [SLOW, (915.0, 8, 62.5, 5)] {
            for store in [json_store, legacy_store] {
                let want = (preset.0, preset.2);
                let n: Rep = Booted::boot(
                    RepeaterRole::blank(Rd::new()),
                    store(Kind::Repeater, preset),
                );
                assert_eq!(n.gate(), TxGate::Open);
                let m = n.rig.radio.modem_cfg.expect("applied");
                assert_eq!((m.freq_mhz, m.bw_khz), want);
                let n: Comp = Booted::boot(
                    CompanionRole::<Rd, 24, 4>::blank(Rd::new()),
                    store(Kind::Companion, preset),
                );
                assert_eq!(n.gate(), TxGate::Open);
                let m = n.rig.radio.modem_cfg.expect("applied");
                assert_eq!((m.freq_mhz, m.bw_khz), want);
            }
        }
    }
}

/// The marker could not be written at boot: nothing may put a `prefs.json` on flash without it,
/// or the next boot would count the default preset as configured.
mod marker_write_fails {
    use super::*;
    use crate::datastore::paths;

    fn json_path(kind: Kind) -> &'static str {
        match kind {
            Kind::Companion => paths::COMPANION_PREFS_JSON,
            _ => paths::SERVER_PREFS_JSON,
        }
    }

    fn broken(kind: Kind) -> Store {
        let mut s = Store::new();
        s.fail_path = Some(kind.marker());
        s
    }

    /// Two parts, so that each keeps fewer large volumes on the test's stack.
    fn check<Ro>(kind: Kind, make: impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        saves_wait_for_the_marker(kind, &make);
        an_unreadable_marker_closes_one_boot(kind, &make);
        a_preset_saves_without_it(kind, &make);
    }

    fn saves_wait_for_the_marker<Ro>(kind: Kind, make: &impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        // A save is refused while the marker cannot be written.
        let mut n = Booted::boot(make(), broken(kind));
        assert!(
            !n.file(kind.marker()) && !n.file(json_path(kind)),
            "{kind:?}"
        );
        n.say("set name Other");
        assert!(n.save_failed, "{kind:?}");
        assert!(!n.file(json_path(kind)), "{kind:?}");
        // Once it can, the save works, marker first, and the reboot stays off.
        n.store.fail_path = None;
        n.save_failed = false;
        n.say("set name Third");
        assert!(!n.save_failed, "{kind:?}");
        assert!(n.file(kind.marker()) && n.file(json_path(kind)), "{kind:?}");
        // With the marker on flash a save writes the prefs only.
        let writes = n.store.writes;
        n.say("set name Fourth");
        assert_eq!(n.store.writes, writes + 1, "{kind:?}");
        let mut n = n.reboot(make());
        assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?}");
        assert_eq!(n.say("get name"), "> Fourth", "{kind:?}");
    }

    /// A configured node whose marker cannot be looked up is off for that boot only: a save in
    /// between must not write the marker.
    fn an_unreadable_marker_closes_one_boot<Ro>(kind: Kind, make: &impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        // A volume from ZephCore: prefs with a preset, no marker.
        let b = BuildDefaults::default();
        let mut s = Store::new();
        if kind == Kind::Companion {
            block_on(CompanionStore::new(&mut s, b).save_prefs(&NodePrefs::companion(&b))).unwrap();
        } else {
            block_on(ServerStore::new(&mut s, b).save_prefs(&NodePrefs::repeater(&b))).unwrap();
        }
        s.fail_len = Some(kind.marker());
        let mut n = Booted::boot(make(), s);
        assert_eq!(n.gate(), TxGate::Unconfigured, "{kind:?}");
        n.say("set name Other");
        assert!(!n.save_failed && !n.file(kind.marker()), "{kind:?}");
        n.store.fail_len = None;
        let mut n = n.reboot(make());
        assert_eq!(n.gate(), TxGate::Open, "{kind:?}");
        assert_eq!(n.say("get name"), "> Other", "{kind:?}");
    }

    /// Setting a preset saves normally even if the marker never could be written.
    fn a_preset_saves_without_it<Ro>(kind: Kind, make: &impl Fn() -> Ro)
    where
        Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>,
    {
        let mut n = Booted::boot(make(), broken(kind));
        assert!(n.say("set radio 910.525,62.5,7,5").starts_with("OK"));
        assert!(!n.save_failed, "{kind:?}");
        assert!(n.file(json_path(kind)), "{kind:?}");
        let n = n.reboot(make());
        assert_eq!(n.gate(), TxGate::Open, "{kind:?}");
        assert_eq!(n.rig.radio.modem_cfg, Some(SAVED), "{kind:?}");
    }

    #[test]
    fn repeater() {
        check(Kind::Repeater, || RepeaterRole::blank(Rd::new()));
    }

    #[test]
    fn room() {
        check(Kind::Room, || RoomServerRole::blank(Rd::new()));
    }

    #[test]
    fn sensor() {
        check(Kind::Sensor, || SensorRole::blank(Rd::new()));
    }

    #[test]
    fn companion() {
        check(Kind::Companion, || {
            CompanionRole::<Rd, 24, 4>::blank(Rd::new())
        });
    }
}

/// A companion in off-grid mode whose preset was refused keeps its off-grid frequency (to receive
/// on), its repeat flag and its home frequency.
mod refused_offgrid {
    use super::*;
    use crate::cli::offgrid::offgrid_active;

    /// An off-grid node with home 915 MHz whose saved spreading factor is invalid.
    fn store() -> Store {
        let b = BuildDefaults::default();
        let mut p = NodePrefs::companion(&b);
        (p.freq, p.sf) = (869.495, 0);
        (p.client_repeat, p.offgrid_home_freq) = (1, 915.0);
        let mut s = Store::new();
        block_on(CompanionStore::new(&mut s, b).save_prefs(&p)).expect("seed prefs");
        s
    }

    fn role() -> CompanionRole<Rd, 24, 4> {
        CompanionRole::blank(Rd::new())
    }

    fn state(n: &Comp) -> (u8, f32, f32) {
        let p = n.d.role().prefs();
        (p.client_repeat, p.offgrid_home_freq, p.freq)
    }

    /// Boots, saves a setting, boots again.
    fn twice_booted() -> Comp {
        let mut n: Comp = Booted::boot(role(), store());
        assert_eq!(state(&n), (1, 915.0, 869.495));
        assert!(offgrid_active(n.d.role().prefs()));
        n.say("set name Other");
        let n = n.reboot(role());
        assert_eq!(state(&n), (1, 915.0, 869.495));
        assert_eq!(n.gate(), TxGate::Unconfigured);
        n
    }

    #[test]
    fn off_returns_to_the_home_frequency() {
        let mut n = twice_booted();
        assert!(n.say("set repeat off").starts_with("OK"));
        assert_eq!(state(&n), (0, 0.0, 915.0));
        assert_eq!(n.gate(), TxGate::Unconfigured);
    }

    #[test]
    fn on_then_off_returns_to_the_home_frequency() {
        let mut n = twice_booted();
        assert!(n.say("set repeat on").starts_with("OK"));
        assert_eq!(state(&n), (1, 915.0, 869.495));
        assert_eq!(n.gate(), TxGate::Unconfigured);
        assert!(n.say("set repeat off").starts_with("OK"));
        assert_eq!(state(&n), (0, 0.0, 915.0));
    }

    /// Setting a frequency follows its usual rules: the home frequency goes, and the flag stays
    /// only on an off-grid frequency.
    #[test]
    fn a_new_preset_settles_the_flag() {
        for (freq, repeat) in [("910.525", 0), ("869.495", 1)] {
            let mut n = twice_booted();
            let cmd = std::format!("set radio {freq},62.5,7,5");
            assert!(n.say(&cmd).starts_with("OK"));
            let n = n.reboot(role());
            assert_eq!((state(&n).0, state(&n).1), (repeat, 0.0), "{freq}");
            assert_eq!(n.gate(), TxGate::Open);
        }
    }
}
