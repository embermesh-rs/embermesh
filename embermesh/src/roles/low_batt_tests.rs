//! The low-battery mode in the three server roles, driven as the firmware drives them: the
//! commands, eco over the settings, and the hibernation with its saves and its halt.

use std::boxed::Box;
use std::string::{String, ToString};

use meshcore::rng::{CryptoRng, Rng};

use crate::cli::{CliCaps, Role as CliRole};
use crate::datastore::ServerStore;
use crate::effects::SaveMask;
use crate::ext::low_batt::CHECK_MS;
use crate::prefs::{BuildDefaults, NodePrefs};
use crate::role::{
    BootCfg, BootInPlace, Driver, Halt, MeshEvent, Persist, REBOOT_DELAY_MS, Role, RoleInfo,
    RoleKind, perform,
};
use crate::roles::repeater::RepeaterRole;
use crate::roles::room::RoomServerRole;
use crate::roles::sensor::SensorRole;
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{FakeGps, QueueRadio, Rig, XorShiftRng};

type Rd = QueueRadio<32>;
type Store = RamStorage<12, 6144>;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

struct Node<Ro: Role> {
    d: Box<Driver<Ro>>,
    rig: Rig,
    store: Store,
    t: u32,
    saved: SaveMask,
    halt: Option<Halt>,
}

trait Server: Role + Persist<Store> + RoleInfo + BootInPlace<Store> {}
impl<Ro: Role + Persist<Store> + RoleInfo + BootInPlace<Store>> Server for Ro {}

fn build() -> BuildDefaults {
    BuildDefaults::default()
}

impl<Ro: Server> Node<Ro> {
    fn boot(role: Ro, store: Store) -> Self {
        let mut n = Self {
            d: Box::new(Driver::new(role)),
            rig: Rig::new(),
            store,
            t: 0,
            saved: SaveMask::NONE,
            halt: None,
        };
        n.rig.board.battery_mv = Some(3900);
        let gps = FakeGps::default();
        gps.available.set(true);
        n.rig.board.gps = Some(gps);
        let mut caps = CliCaps::repeater();
        caps.role = match Ro::KIND {
            RoleKind::RoomServer => CliRole::RoomServer,
            RoleKind::Sensor => CliRole::Sensor,
            _ => CliRole::Repeater,
        };
        let cfg = BootCfg {
            firmware_version: "1.19.0.1",
            build_date: "t",
            manufacturer: "Test Board",
            build: build(),
            cli_caps: caps,
            build_epoch: 0,
            adv_blob_slots: 20,
        };
        block_on(n.d.role_mut().boot_in_place(
            &mut n.store,
            &cfg,
            &mut n.rig.sys(),
            &mut TestCrypto(XorShiftRng(9)),
        ))
        .expect("boot");
        n
    }

    /// A node on a volume that holds the prefs, so its radio counts as configured.
    fn new(role: Ro) -> Self {
        let mut s = Store::new();
        let p = match Ro::KIND {
            RoleKind::RoomServer => NodePrefs::room(&build()),
            RoleKind::Sensor => NodePrefs::sensor(&build()),
            _ => NodePrefs::repeater(&build()),
        };
        block_on(ServerStore::new(&mut s, build()).save_prefs(&p)).expect("seed prefs");
        Self::boot(role, s)
    }

    fn step(&mut self, t: u32) {
        self.t = t;
        self.rig.clock.set(t);
        let step = self.d.step(MeshEvent::TIMER, &mut self.rig.sys());
        self.saved |= step.save;
        let rep = block_on(perform(self.d.role_mut(), &step, &mut self.store));
        assert!(rep.save.is_ok());
        self.halt = self.halt.or(step.halt);
    }

    fn say(&mut self, line: &str) -> String {
        self.rig.console.output.clear();
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.step(self.t + 1);
        let out = self.rig.console.output_str();
        out.split_once('\n')
            .map_or("", |(_, r)| r)
            .trim()
            .trim_start_matches("-> ")
            .to_string()
    }

    /// `n` battery checks at `mv`.
    fn feed(&mut self, mv: u16, n: u32) {
        self.rig.board.battery_mv = Some(mv);
        for _ in 0..n {
            self.step(self.t + CHECK_MS);
        }
    }

    fn gps_on(&self) -> bool {
        self.rig.board.gps.as_ref().unwrap().enabled.get()
    }

    /// The whole life of the mode, the same on every server role.
    fn run_all(mut self, blank: impl Fn() -> Ro) {
        let defaults = "eco 3300 sleep 3200 resume 3600 mV";
        assert_eq!(
            self.say("get lowbatt"),
            std::format!("> off, {defaults}, now 3900 mV")
        );
        assert_eq!(self.say("get eco"), "> off");
        // Off: a flat battery changes nothing.
        self.feed(2500, 5);
        assert!(self.halt.is_none() && self.rig.board.leds_off.is_none());
        self.rig.board.battery_mv = Some(3900);
        assert_eq!(self.say("set lowbatt on"), "OK - lowbatt is now ON");
        assert!(self.saved.contains(SaveMask::PREFS));
        assert_eq!(self.say("gps on"), "OK");
        assert!(self.gps_on());

        // Eco: over the settings, which stay as they are.
        let before = self.d.role().prefs().clone();
        self.feed(3250, 3);
        assert_eq!(self.rig.board.leds_off, Some(true));
        assert!(!self.gps_on());
        assert_eq!(self.say("get eco"), "> on (low battery)");
        assert_eq!(
            self.say("get lowbatt"),
            std::format!("> on, {defaults}, now 3250 mV, eco")
        );
        assert_eq!(self.say("set eco off"), "OK - eco stays on: low battery");
        assert_eq!(*self.d.role().prefs(), before);
        // The GPS commands save their settings, which act when eco ends.
        for line in ["gps on", "gps off", "gps period 900"] {
            self.saved = SaveMask::NONE;
            assert_eq!(self.say(line), "OK");
            assert!(self.saved.contains(SaveMask::PREFS), "{line}");
            let on = self.d.role().prefs().gps_enabled != 0;
            assert_eq!(on, line != "gps off");
            assert!(!self.gps_on(), "{line}");
        }
        assert_eq!(self.say("gps once"), "Error, gps is off");
        assert_eq!(self.rig.board.gps.as_ref().unwrap().once.get(), 0);
        self.feed(3600, 3);
        assert_eq!(self.rig.board.leds_off, Some(false));
        assert!(self.gps_on());
        assert_eq!(self.say("get eco"), "> off");

        // By hand: at once, kept over a restart, and ended by a full battery.
        self.rig.board.battery_mv = Some(3500);
        assert_eq!(self.say("set eco on"), "OK - eco is now ON");
        assert_eq!(self.rig.board.leds_off, Some(true));
        let mut n = Self::boot(blank(), self.store);
        n.rig.board.battery_mv = Some(3500);
        assert_eq!(n.say("get eco"), "> on");
        assert_eq!(n.rig.board.leds_off, Some(true));
        n.feed(3500, 3);
        n.feed(3600, 3);
        assert_eq!(n.say("get eco"), "> off");
        assert!(n.saved.contains(SaveMask::PREFS));

        // Hibernation: the halt waits for the delay, clears eco by hand and is saved.
        n.say("set eco on");
        n.feed(3100, 3);
        assert_eq!(n.halt, None);
        n.step(n.t + REBOOT_DELAY_MS);
        assert_eq!(n.halt, Some(Halt::Hibernate));
        let n = Self::boot(blank(), n.store);
        let p = n.d.role().prefs();
        assert_eq!((p.lowbatt_on, p.eco_on), (1, 0));
    }
}

#[test]
fn the_repeater_has_the_mode() {
    let blank = || RepeaterRole::<Rd>::blank(QueueRadio::new());
    Node::new(blank()).run_all(blank);
}

#[test]
fn the_room_server_has_the_mode() {
    let blank = || RoomServerRole::<Rd>::blank(QueueRadio::new());
    Node::new(blank()).run_all(blank);
}

#[test]
fn the_sensor_has_the_mode() {
    let blank = || SensorRole::<Rd>::blank(QueueRadio::new());
    Node::new(blank()).run_all(blank);
}

/// The checks go on across the wrap of the millisecond clock.
#[test]
fn a_node_up_for_49_days_still_hibernates() {
    let mut n = Node::new(RepeaterRole::<Rd>::blank(QueueRadio::new()));
    n.say("set lowbatt on");
    n.step(u32::MAX - 40_000);
    n.rig.board.battery_mv = Some(3100);
    for _ in 0..4 {
        n.step(n.t.wrapping_add(CHECK_MS));
    }
    n.step(n.t.wrapping_add(REBOOT_DELAY_MS));
    assert_eq!(n.halt, Some(Halt::Hibernate));
}

/// A power-off asked for while the node is about to hibernate wins.
#[test]
fn a_power_off_beats_the_hibernation() {
    let mut n = Node::new(RepeaterRole::<Rd>::blank(QueueRadio::new()));
    n.say("set lowbatt on");
    n.feed(3100, 3);
    assert_eq!(n.say("poweroff"), "OK - powering off");
    n.step(n.t + REBOOT_DELAY_MS);
    assert_eq!(n.halt, Some(Halt::PowerOff));
}
