//! The firmware's tested generator as an extension gets it, through the role and the board, and
//! what the probe shows of it. Also its other small hooks: how a packet came, and `ext off`.

use std::boxed::Box;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::string::String as StdString;

use embermesh::board::Board;
use embermesh::prefs::BuildDefaults;
use embermesh::role::{BootCfg, BootInPlace, Sys};
use embermesh::roles::repeater::RepeaterRole;
use embermesh::storage::ram::{RamStorage, block_on};
use embermesh::testkit::{QueueRadio, Rig, XorShiftRng};
use meshcore::rng::{CryptoRng, Rng};

use super::*;
use crate::{EntropySource, RngCell, TestedRng};

/// Gives counting bytes, or the same byte for ever.
struct Source {
    next: u8,
    stuck: bool,
}

impl EntropySource for Source {
    fn fill(&mut self, dest: &mut [u8]) {
        for b in dest {
            *b = self.next;
            self.next = self.next.wrapping_add(u8::from(!self.stuck));
        }
    }
}

/// A board that lends the generator as those of the firmware do.
struct Lender(TestedRng<Source>);

impl Board for Lender {
    fn tested_rng(&mut self) -> Option<&mut dyn Rng> {
        Some(&mut self.0)
    }
    fn manufacturer(&self) -> &'static str {
        "m"
    }
    fn battery_mv(&mut self) -> Option<u16> {
        None
    }
    fn mcu_temperature_c(&mut self) -> Option<f32> {
        None
    }
    fn external_powered(&mut self) -> Option<bool> {
        None
    }
}

struct Key;
impl Rng for Key {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        XorShiftRng(7).fill_bytes(d);
    }
}
impl CryptoRng for Key {}

/// Boots a repeater with the probe; the reply to `probe env`, or the panic.
fn boot(source: Option<Source>) -> Result<StdString, StdString> {
    let cell: &'static RngCell<Source> = Box::leak(Box::new(RngCell::new()));
    if let Some(s) = source {
        cell.install(s);
        // The block before, as one drawn by another part of the firmware.
        cell.fill_tested(&mut [0; 16]);
    }
    let mut board = Lender(cell.tested_rng());
    let mut rig = Rig::new();
    let mut store = Box::new(RamStorage::<16, 6144>::new());
    let mut role = Box::new(RepeaterRole::with_extension(
        QueueRadio::<16>::new(),
        ExtProbe::blank(),
    ));
    let cfg = BootCfg {
        firmware_version: "t",
        build_date: "d",
        manufacturer: "m",
        build: BuildDefaults::default(),
        cli_caps: embermesh::cli::CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 0,
    };
    let r = catch_unwind(AssertUnwindSafe(|| {
        let sys = rig.sys();
        let mut sys = Sys {
            board: &mut board,
            ..sys
        };
        block_on(role.boot_in_place(&mut *store, &cfg, &mut sys, &mut Key)).unwrap();
    }));
    match r {
        Ok(()) => Ok(env(role.extension_mut())),
        Err(e) => Err(e.downcast_ref::<StdString>().unwrap().clone()),
    }
}

#[test]
fn a_faulty_source_ends_the_run_and_gives_no_bytes() {
    let good = Source {
        next: 0,
        stuck: false,
    };
    let reply = boot(Some(good)).unwrap();
    assert!(reply.contains("random ok"), "{reply}");
    let stuck = Source {
        next: 9,
        stuck: true,
    };
    assert!(boot(Some(stuck)).unwrap_err().contains("continuous test"));
    assert!(boot(None).unwrap_err().contains("not installed"));
}

fn env(x: &mut ExtProbe) -> StdString {
    let mut reply = String::new();
    x.cli(b"probe env", Sender::Local, &mut reply);
    reply.as_str().into()
}

#[test]
fn the_probe_shows_a_missing_generator_and_the_last_path() {
    let mut x = ExtProbe::blank();
    let reply = env(&mut x);
    assert!(reply.contains("random none"), "{reply}");
    assert!(reply.ends_with(", last path none"), "{reply}");
    let id = Identity::new([7; 32]);
    for (route, path_len, shared, want) in [
        (RouteType::Flood, 0x43, false, "0x43 (flood, 3 hops)"),
        (RouteType::Direct, 0x40, true, "0x40 (direct, shared)"),
    ] {
        let hop = HopInfo { route, path_len };
        x.on_advert(&id, &AdvertRx { ts: 1, hop, shared });
        assert!(env(&mut x).ends_with(want), "{}", env(&mut x));
    }
    assert_eq!(x.heard, 2);

    // The longest reply fits.
    x.uptime_secs = u32::MAX;
    x.clock = (u32::MAX, false);
    x.battery_mv = u16::MAX;
    x.airtime_ms = u32::MAX;
    x.received = u32::MAX;
    x.last_rx.hop = HopInfo {
        route: RouteType::Flood,
        path_len: 0xFF,
    };
    assert!(env(&mut x).ends_with("0xff (flood, 63 hops, shared)"));
}

#[test]
fn ext_off_wipes_the_payload_of_the_probe() {
    let mut x = ExtProbe::blank();
    x.want_send = true;
    assert!(x.next_send().is_some());
    assert_ne!(x.payload, [0; PAYLOAD_LEN]);
    x.on_switched_off();
    assert_eq!(x.payload, [0; PAYLOAD_LEN]);
}
