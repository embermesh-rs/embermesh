//! The bench extension in a real repeater role, over the shared limits a firmware goes by.

use std::boxed::Box;
use std::format;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::string::{String as StdString, ToString};

use embermesh::extension::crash::{LEAVE_OUT_AT, ROLL_BACK_AT};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::role::{BootCfg, BootInPlace, Driver, Halt, MeshEvent, REBOOT_DELAY_MS, perform};
use embermesh::role::{Persist, Role};
use embermesh::roles::repeater::RepeaterRole;
use embermesh::storage::ram::{RamStorage, block_on};
use embermesh::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
use embermesh::uplink::addon::NoUplink;
use meshcore::rng::{CryptoRng, Rng};

use super::*;
use crate::fault::should_enter_fault_console;

type Store = RamStorage<16, 6144>;
type Rep = RepeaterRole<QueueRadio<16>, NoUplink, embermesh::bridge::NoBridge, ExtProbe>;

struct Crypto(XorShiftRng);
impl Rng for Crypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for Crypto {}

struct Node {
    d: Box<Driver<Rep>>,
    rig: Rig,
    store: Box<Store>,
    t: u32,
    halted: Option<Halt>,
}

fn store() -> Box<Store> {
    let b = BuildDefaults::default();
    let mut s = Box::new(Store::new());
    let prefs = NodePrefs::repeater(&b);
    block_on(embermesh::datastore::ServerStore::new(&mut *s, b).save_prefs(&prefs)).unwrap();
    s
}

/// One start of the board that carries `unclean` failed ones, as the firmware runs it: `None` if
/// it crashed.
fn start(store: &mut Box<Store>, unclean: u8) -> Option<Node> {
    start_as(store, Start::after(unclean))
}

fn start_as(store: &mut Box<Store>, how: Start) -> Option<Node> {
    let mut d = Box::new(Driver::new(Rep::with_extension(
        QueueRadio::new(),
        ExtProbe::blank(),
    )));
    catch_unwind(AssertUnwindSafe(|| {
        block_on(crate::early_boot(&mut d, &mut **store, how));
    }))
    .ok()?;
    let mut rig = Rig::new();
    rig.rtc = ManualRtc(1_800_000_000);
    rig.board.battery_mv = Some(3900);
    let cfg = BootCfg {
        firmware_version: "t",
        build_date: "d",
        manufacturer: "m",
        build: BuildDefaults::default(),
        cli_caps: embermesh::cli::CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 0,
    };
    block_on(d.role_mut().boot_in_place(
        &mut **store,
        &cfg,
        &mut rig.sys(),
        &mut Crypto(XorShiftRng(7)),
    ))
    .unwrap();
    Some(Node {
        d,
        rig,
        store: core::mem::replace(store, Box::new(Store::new())),
        t: 0,
        halted: None,
    })
}

impl Node {
    fn step(&mut self, t: u32) {
        self.t = t;
        self.rig.clock.set(t);
        let step = self.d.step(MeshEvent::TIMER, &mut self.rig.sys());
        block_on(perform(self.d.role_mut(), &step, &mut *self.store));
        if let Some(h) = step.halt {
            self.d.role_mut().note_halt(h);
            block_on(self.d.role_mut().flush_pending(&mut *self.store)).unwrap();
            self.halted = Some(h);
        }
    }

    fn run(&mut self, steps: u32) {
        for _ in 0..steps {
            self.step(self.t + 1);
        }
    }

    fn say(&mut self, line: &str) -> StdString {
        self.rig.console.output.clear();
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.run(4);
        let shown = &self.rig.console.output_str();
        let at = shown.find("  -> ").map_or(shown.len(), |i| i + 5);
        shown[at..].trim_end().to_string()
    }

    fn sent(&mut self) -> usize {
        let radio = self.d.role_mut().mesh_mut().radio();
        core::iter::from_fn(|| radio.tx_log.pop_front()).count()
    }

    fn halt(&mut self) -> Box<Store> {
        self.step(self.t + REBOOT_DELAY_MS + 1);
        assert!(self.halted.is_some());
        core::mem::replace(&mut self.store, Box::new(Store::new()))
    }
}

/// Starts the board until it stays up, as a crash loop does. Returns the count of the last start
/// and its node, `None` for the fault console.
fn loop_of_starts(store: &mut Box<Store>) -> (u8, Option<Node>) {
    for unclean in 0..20 {
        if should_enter_fault_console(unclean, <Rep as Role>::HAS_EXT) {
            return (unclean, None);
        }
        if let Some(n) = start(store, unclean) {
            return (unclean, Some(n));
        }
    }
    panic!("the node never comes to rest");
}

#[test]
fn it_sends_nothing_until_it_is_told_to() {
    let mut n = start(&mut store(), 0).unwrap();
    // The node's own first advert goes out after about ten seconds.
    n.run(9_000);
    assert_eq!(n.sent(), 0);
    assert_eq!(n.say("probe send"), "OK - one packet, see probe");
    n.run(500);
    assert_eq!(n.sent(), 1);
    assert!(n.say("probe").ends_with("sent 1, refused 0"));
    assert_eq!(n.sent(), 0);
}

#[test]
fn a_commit_is_read_back_and_outlives_a_restart() {
    let mut n = start(&mut store(), 0).unwrap();
    assert_eq!(
        n.say("probe store"),
        "> value 0, last commit none, last halt unknown"
    );
    for value in 1..=2 {
        assert_eq!(n.say("probe commit"), "OK - see probe store");
        let got = n.say("probe store");
        assert!(got.starts_with(&format!("> value {value}, last commit ok")));
    }
    assert_eq!(n.say("probe restart"), "OK - restarting");
    let mut n = start(&mut n.halt(), 0).unwrap();
    assert_eq!(
        n.say("probe store"),
        "> value 2, last commit none, last halt asked for"
    );
    assert!(n.say("probe").starts_with("> starts 2 (failed 0), polls "));

    n.store.fail_at_op = Some(n.store.ops);
    n.say("probe commit");
    let got = n.say("probe store");
    assert!(
        got.starts_with("> value 2, last commit failed"),
        "the old value stays: {got}"
    );
}

#[test]
fn the_overlay_and_the_environment_are_tried() {
    let mut n = start(&mut store(), 0).unwrap();
    assert_eq!(n.say("probe overlay on"), "OK");
    let role = n.d.role();
    assert_eq!(
        role.extension().overlay.get(OverlayKey::AdvertInterval),
        Some(0)
    );
    assert_eq!(n.say("probe overlay off"), "OK");
    assert_eq!(n.d.role().extension().overlay, PrefsOverlay::EMPTY);
    let env = n.say("probe env");
    assert!(
        env.contains("battery 3900 mV") && env.contains("signing ok"),
        "{env}"
    );
}

#[test]
fn a_remote_admin_can_only_look() {
    let mut x = ExtProbe::blank();
    let mut ask = |line: &str| {
        let mut reply = String::new();
        let r = x.cli(line.as_bytes(), Sender::Remote, &mut reply);
        assert_ne!(r, ExtCli::NotMine);
        let idle = ExtCli::Done {
            persist: false,
            restart: None,
        };
        assert_eq!(r, idle, "{line}");
        reply
    };
    for look in ["probe", "probe store", "probe env"] {
        assert!(ask(look).starts_with("> "), "{look}");
    }
    for act in [
        "probe send",
        "probe commit",
        "probe overlay on",
        "probe restart",
        "probe crash",
        "probe crash-boot 1",
        "probe hang-boot",
        "probe hang-boot 2",
    ] {
        assert_eq!(ask(act), LOCAL_ONLY, "{act}");
    }
    assert_eq!(x.next_wake(0), None);
}

#[test]
fn other_lines_are_not_taken_and_wrong_ones_are_explained() {
    let mut x = ExtProbe::blank();
    let mut reply = String::new();
    for line in ["", "prob", "probes", "ver", "Probe"] {
        let r = x.cli(line.as_bytes(), Sender::Local, &mut reply);
        assert_eq!((r, reply.as_str()), (ExtCli::NotMine, ""), "{line}");
    }
    for line in [
        "probe x",
        "probe crash-boot",
        "probe crash-boot 0",
        "probe crash-boot 6",
        "probe crash-boot 12",
        "probe hang-boot 0",
        "probe hang-boot 6",
        "probe hang-boot2",
        "probe hang-boots",
    ] {
        reply.clear();
        x.cli(line.as_bytes(), Sender::Local, &mut reply);
        assert_eq!(reply, USAGE, "{line}");
    }
}

#[test]
fn the_longest_replies_are_whole() {
    let most = Cell::new(u32::MAX);
    let mut x = ExtProbe {
        channels: u32::MAX,
        data: u32::MAX,
        heard: u32::MAX,
        forwards: most.clone(),
        overlays: most.clone(),
        polls: u32::MAX,
        wakes: most,
        queued: u32::MAX,
        refused: u32::MAX,
        starts: u32::MAX,
        unclean: u8::MAX,
        ..ExtProbe::blank()
    };
    let mut reply = String::new();
    x.cli(b"probe", Sender::Local, &mut reply);
    assert!(reply.ends_with(&format!("refused {}", u32::MAX)), "{reply}");
}

#[test]
#[should_panic(expected = "ext-probe: crash asked for")]
fn crash_crashes() {
    let mut n = start(&mut store(), 0).unwrap();
    n.say("probe crash");
}

/// `probe crash-boot <n>` and `probe hang-boot <n>` take the node through each of the limits.
#[test]
fn a_crash_loop_reaches_every_limit_and_ends() {
    for (crashes, how) in (1..=FAULT_CONSOLE_AT).flat_map(|n| [(n, "crash"), (n, "hang")]) {
        let mut n = start(&mut store(), 0).unwrap();
        assert_eq!(
            n.say(&format!("probe {how}-boot {crashes}")),
            format!("OK - restarting, then {crashes} start(s) {how}")
        );
        let mut s = n.halt();
        let (unclean, node) = loop_of_starts(&mut s);
        assert_eq!(unclean, crashes);
        let Some(mut n) = node else {
            assert_eq!(crashes, FAULT_CONSOLE_AT);
            // `reboot` in the fault console clears the count; the crashes are used up.
            let mut n = start(&mut s, 0).unwrap();
            assert_eq!(n.say("ext"), "> on");
            continue;
        };
        if crashes < LEAVE_OUT_AT {
            assert_eq!(n.say("ext"), "> on");
            assert_eq!(n.d.role().extension().unclean, crashes);
            assert!(crashes <= ROLL_BACK_AT);
        } else {
            assert!(n.say("ext").contains("crashed too often"));
            // It is out of this run: its commands are unknown.
            assert!(!n.say("probe").starts_with("> starts"));
            assert_eq!(n.say("reboot"), "OK - rebooting");
            let mut n = start(&mut n.halt(), 0).unwrap();
            assert_eq!(n.say("ext"), "> on");
        }
    }
}

/// A node whose extension fails at each start still takes an update: that start gets through and
/// leaves the order as it is.
#[test]
fn a_start_for_an_update_does_not_fail() {
    let mut n = start(&mut store(), 0).unwrap();
    assert_eq!(
        n.say("probe hang-boot"),
        "OK - restarting, then 1 start(s) hang"
    );
    let mut s = n.halt();
    let mut n = start_as(&mut s, Start::UPDATE).unwrap();
    assert!(n.say("ext").ends_with("for the update"));
    assert_eq!(n.say("reboot"), "OK - rebooting");
    let mut s = n.halt();
    assert!(start(&mut s, 0).is_none(), "the order is still there");
    assert!(start(&mut s, 1).is_some());
}

/// A number that cannot be counted down does not crash the node, or it would never stop.
#[test]
fn a_crash_that_cannot_be_counted_does_not_happen() {
    let mut s = store();
    block_on(ExtStore::new(&mut *s).write_file(CRASH_FILE, &[3])).unwrap();
    s.fail_path = Some("/x/f-crash");
    let n = start(&mut s, 0);
    assert!(n.is_some());
}

/// Every start of an order fails the way it was asked for.
#[test]
fn a_hang_stays_a_hang_while_it_is_counted_down() {
    for (order, how) in [("probe crash-boot 3", 0), ("probe hang-boot 3", HANG)] {
        let mut n = start(&mut store(), 0).unwrap();
        n.say(order);
        let mut s = n.halt();
        let mut st = ExtStore::new(&mut *s);
        for _ in 0..3 {
            assert_eq!(block_on(take_crash(&mut st)), Some(how), "{order}");
        }
        assert_eq!(block_on(take_crash(&mut st)), None);
    }
}
