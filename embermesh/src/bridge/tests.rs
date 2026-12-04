//! Bridge logic and `bridge.*` CLI tests over a recording port and a small mesh.

use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

use heapless::String;
use meshcore::consts::{PAYLOAD_TYPE_GRP_TXT, PH_TYPE_SHIFT, PH_VER_SHIFT, ROUTE_TYPE_FLOOD};
use meshcore::identity::LocalIdentity;
use meshcore::mesh::Mesh;
use meshcore::packet::Packet;

use super::*;
use crate::effects::SaveMask;
use crate::prefs::BuildDefaults;
use crate::testkit::QueueRadio;

/// A port that records what the bridge does; `ESP` picks the ESP-NOW kind. `lazy` makes
/// `apply` leave `running` alone, as a real transport that acts on a request later.
#[derive(Debug, Default)]
pub(crate) struct TestPort<const ESP: bool> {
    pub(crate) running: bool,
    pub(crate) applied: Vec<Option<BridgeLinkCfg>>,
    pub(crate) sent: Vec<Vec<u8>>,
    pub(crate) inbox: VecDeque<Vec<u8>>,
    pub(crate) refuse: bool,
    pub(crate) lazy: bool,
}

impl<const ESP: bool> BridgePort for TestPort<ESP> {
    const KIND: Option<BridgeKind> = Some(if ESP {
        BridgeKind::EspNow
    } else {
        BridgeKind::Rs232
    });
    fn apply(&mut self, cfg: Option<&BridgeLinkCfg>) {
        if !self.lazy {
            self.running = cfg.is_some();
        }
        self.applied.push(cfg.cloned());
    }
    fn running(&self) -> bool {
        self.running
    }
    fn send(&mut self, raw: &[u8]) -> bool {
        if self.refuse {
            return false;
        }
        self.sent.push(raw.to_vec());
        true
    }
    fn recv(&mut self, out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize> {
        let f = self.inbox.pop_front()?;
        out[..f.len()].copy_from_slice(&f);
        Some(f.len())
    }
}

type Rs = Bridge<TestPort<false>>;
type Esp = Bridge<TestPort<true>>;

fn prefs() -> NodePrefs {
    NodePrefs::repeater(&BuildDefaults::default())
}

/// A bridge whose link was asked to run and runs, with nothing recorded yet.
fn running<const ESP: bool>() -> Bridge<TestPort<ESP>> {
    let mut b = Bridge::new(TestPort::default());
    b.port_mut().running = true;
    b.wanted = true;
    b
}

/// A group-text flood: `tag` makes it unique, `path` stands for the hops it took.
fn packet(tag: u8, path: &[u8]) -> Packet {
    let mut p = Packet::new();
    p.header = ROUTE_TYPE_FLOOD | (PAYLOAD_TYPE_GRP_TXT << PH_TYPE_SHIFT);
    p.path_len = path.len() as u8;
    p.path[..path.len()].copy_from_slice(path);
    let payload = [tag, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99];
    p.payload[..payload.len()].copy_from_slice(&payload);
    p.payload_len = payload.len() as u8;
    p
}

fn raw(p: &Packet) -> Vec<u8> {
    let mut b = [0u8; MAX_BRIDGE_RAW];
    let n = p.write_to(&mut b);
    b[..n].to_vec()
}

fn mesh<const POOL: usize>() -> Mesh<QueueRadio<8>, POOL> {
    Mesh::new(QueueRadio::new(), LocalIdentity::from_seed(&[3; 32]), 0)
}

fn inbound<const POOL: usize>(m: &Mesh<QueueRadio<8>, POOL>) -> usize {
    m.dispatcher().inbound_len()
}

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

#[test]
fn kinds_name_and_feature_bits_are_upstreams() {
    assert_eq!(BridgeKind::Rs232.type_name(), "rs232");
    assert_eq!(BridgeKind::EspNow.type_name(), "espnow");
    assert_eq!(BridgeKind::Rs232.feature_bits(), 0x01);
    assert_eq!(BridgeKind::EspNow.feature_bits(), 0x03);
    assert_eq!(<Rs as BridgeHook>::FEATURE_BITS, 0x01);
    assert_eq!(<Esp as BridgeHook>::FEATURE_BITS, 0x03);
    assert_eq!(<NoBridge as BridgeHook>::FEATURE_BITS, 0);
    assert_eq!(<NoBridge as BridgeHook>::KIND, None);
    assert_eq!(<NoBridge as BridgePort>::KIND, None);
}

#[test]
fn no_bridge_costs_nothing_and_does_nothing() {
    assert_eq!(core::mem::size_of::<NoBridge>(), 0);
    let mut nb = NoBridge;
    let mut p = prefs();
    let mut r = String::<64>::new();
    assert_eq!(
        BridgeHook::cli(&mut nb, b"get bridge.type", &mut p, &mut r),
        None
    );
    assert!(r.is_empty());
    assert!(!BridgeHook::running(&nb));
    let mut m = mesh::<4>();
    BridgeHook::poll_inbound(&mut nb, &mut m, &p, 0);
    assert_eq!(inbound(&m), 0);
    let mut out = [0u8; MAX_BRIDGE_RAW];
    assert_eq!(BridgePort::recv(&mut nb, &mut out), None);
    assert!(!BridgePort::send(&mut nb, &[1]));
}

#[test]
fn link_cfg_takes_the_prefs_and_hides_the_secret() {
    let mut p = prefs();
    p.bridge_baud = 9600;
    p.bridge_channel = 6;
    let c = BridgeLinkCfg::from_prefs(&p);
    assert_eq!((c.baud, c.channel), (9600, 6));
    assert_eq!(c.secret(), b"LVSITANOS");
    let dbg = std::format!("{c:?}");
    assert!(!dbg.contains("LVSITANOS"), "{dbg}");
    // Cut at the first NUL, as `strlen`; an empty secret is empty.
    let mut c2 = c.clone();
    c2.secret = *b"ab\0cd\0\0\0\0\0\0\0\0\0\0\0";
    assert_eq!(c2.secret(), b"ab");
    c2.secret = [0; 16];
    assert_eq!(c2.secret(), b"");
}

#[test]
fn apply_follows_bridge_enabled() {
    let mut b: Rs = Bridge::new(TestPort::default());
    let mut p = prefs();
    b.apply(&p);
    assert!(b.port().running);
    assert_eq!(b.port().applied, vec![Some(BridgeLinkCfg::from_prefs(&p))]);
    p.bridge_enabled = 0;
    b.apply(&p);
    assert!(!b.port().running);
    assert_eq!(b.port().applied[1], None);
}

// ---------------------------------------------------------------------------------------------
// Mesh to bridge
// ---------------------------------------------------------------------------------------------

#[test]
fn source_selection() {
    let mut p = prefs();
    // logTx (0): only transmitted packets go out.
    let mut b: Rs = running();
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Rx, &p);
    assert!(b.port().sent.is_empty());
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Tx, &p);
    assert_eq!(b.port().sent, vec![raw(&packet(1, &[]))]);
    // logRx (1): only received ones.
    p.bridge_pkt_src = 1;
    let mut b: Rs = running();
    b.on_mesh_packet(&packet(2, &[]), BridgeSrc::Tx, &p);
    assert!(b.port().sent.is_empty());
    b.on_mesh_packet(&packet(2, &[]), BridgeSrc::Rx, &p);
    assert_eq!(b.port().sent.len(), 1);
    // Any other value selects neither, as upstream's `== 0` and `== 1`.
    p.bridge_pkt_src = 2;
    let mut b: Rs = running();
    b.on_mesh_packet(&packet(3, &[]), BridgeSrc::Tx, &p);
    b.on_mesh_packet(&packet(3, &[]), BridgeSrc::Rx, &p);
    assert!(b.port().sent.is_empty());
}

#[test]
fn a_stopped_bridge_sends_nothing_and_remembers_nothing() {
    let p = prefs();
    let mut b: Rs = Bridge::new(TestPort::default());
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Tx, &p);
    assert!(b.port().sent.is_empty());
    // Not marked seen while stopped: once running, the same packet goes out.
    b.port_mut().running = true;
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Tx, &p);
    assert_eq!(b.port().sent.len(), 1);
}

#[test]
fn each_packet_goes_out_once_whatever_its_path() {
    let p = prefs();
    let mut b: Rs = running();
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Tx, &p);
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Tx, &p);
    // A forwarded copy has a longer path but the same packet hash.
    b.on_mesh_packet(&packet(1, &[0xAA, 0xBB]), BridgeSrc::Tx, &p);
    b.on_mesh_packet(&packet(2, &[]), BridgeSrc::Tx, &p);
    assert_eq!(b.port().sent.len(), 2);
    assert_eq!(b.stats().sent, 2);
}

#[test]
fn a_full_port_drops_and_counts() {
    let p = prefs();
    let mut b: Rs = running();
    b.port_mut().refuse = true;
    b.on_mesh_packet(&packet(1, &[]), BridgeSrc::Tx, &p);
    assert_eq!(b.stats().send_dropped, 1);
    assert_eq!(b.stats().sent, 0);
}

// ---------------------------------------------------------------------------------------------
// Bridge to mesh
// ---------------------------------------------------------------------------------------------

#[test]
fn inbound_is_queued_deduplicated_and_never_echoed() {
    let p = prefs();
    let mut m = mesh::<8>();
    let mut b: Rs = running();
    let pk = packet(5, &[1]);
    b.port_mut().inbox.push_back(raw(&pk));
    b.port_mut().inbox.push_back(raw(&pk));
    // The same packet along another path is still a duplicate.
    b.port_mut().inbox.push_back(raw(&packet(5, &[1, 2, 3])));
    b.poll_inbound(&mut m, &p, 1000);
    assert_eq!(inbound(&m), 1);
    assert_eq!(b.stats().injected, 1);
    assert_eq!(b.stats().rx_duplicate, 2);
    // The mesh forwards it later: it is not sent back over the bridge.
    b.on_mesh_packet(&packet(5, &[1, 0x42]), BridgeSrc::Tx, &p);
    b.on_mesh_packet(&packet(5, &[1, 0x42]), BridgeSrc::Rx, &p);
    assert!(b.port().sent.is_empty());
}

#[test]
fn a_packet_sent_over_the_bridge_is_not_taken_back() {
    let p = prefs();
    let mut m = mesh::<8>();
    let mut b: Rs = running();
    let pk = packet(6, &[]);
    b.on_mesh_packet(&pk, BridgeSrc::Tx, &p);
    assert_eq!(b.port().sent.len(), 1);
    b.port_mut().inbox.push_back(raw(&pk));
    b.poll_inbound(&mut m, &p, 0);
    assert_eq!(inbound(&m), 0);
    assert_eq!(b.stats().rx_duplicate, 1);
}

#[test]
fn bad_input_is_dropped() {
    let p = prefs();
    let mut m = mesh::<8>();
    let mut b: Rs = running();
    b.port_mut().inbox.push_back(Vec::new());
    // A path length byte that claims more than the frame holds.
    b.port_mut().inbox.push_back(vec![0x15, 0x3F, 1, 2]);
    b.port_mut().inbox.push_back(raw(&packet(7, &[])));
    b.poll_inbound(&mut m, &p, 0);
    assert_eq!(b.stats().rx_invalid, 2);
    assert_eq!(inbound(&m), 1);
}

#[test]
fn a_stopped_bridge_drains_and_drops_without_remembering() {
    let p = prefs();
    let mut m = mesh::<8>();
    let mut b: Rs = Bridge::new(TestPort::default());
    b.port_mut().inbox.push_back(raw(&packet(8, &[])));
    b.poll_inbound(&mut m, &p, 0);
    assert_eq!(inbound(&m), 0);
    assert_eq!(b.stats().rx_dropped, 1);
    assert!(b.port().inbox.is_empty());
    b.port_mut().running = true;
    b.port_mut().inbox.push_back(raw(&packet(8, &[])));
    b.poll_inbound(&mut m, &p, 0);
    assert_eq!(inbound(&m), 1);
}

#[test]
fn the_pool_reserve_is_half_the_pool() {
    assert_eq!(pool_reserve(0), 2);
    assert_eq!(pool_reserve(4), 2);
    assert_eq!(pool_reserve(8), 4);
    assert_eq!(pool_reserve(32), 16);
    let p = prefs();
    let mut m = mesh::<8>();
    let mut b: Rs = running();
    for t in 0..8 {
        b.port_mut().inbox.push_back(raw(&packet(40 + t, &[])));
    }
    b.poll_inbound(&mut m, &p, 0);
    // In while at least 4 of 8 are free: at 8, 7, 6, 5 and 4 free.
    assert_eq!(inbound(&m), 5);
    assert_eq!(m.dispatcher().pool().free_count(), 3);
    assert_eq!(b.stats().rx_dropped, 3);
}

#[test]
fn injection_is_rate_limited() {
    let p = prefs();
    let mut m = mesh::<32>();
    let mut b: Rs = running();
    let mut tag = 0u8;
    let mut feed = |b: &mut Rs, n: u8| {
        for _ in 0..n {
            b.port_mut().inbox.push_back(raw(&packet(tag, &[9])));
            tag += 1;
        }
    };
    // A burst of 8 goes in at once; the rest of a flood is dropped and counted.
    feed(&mut b, 12);
    b.poll_inbound(&mut m, &p, 5_000);
    assert_eq!(b.stats().injected, INJECT_BURST);
    assert_eq!(b.stats().rx_dropped, 4);
    // One token comes back every 125 ms.
    feed(&mut b, 2);
    b.poll_inbound(&mut m, &p, 5_124);
    assert_eq!(b.stats().injected, 8);
    b.poll_inbound(&mut m, &p, 5_125);
    feed(&mut b, 2);
    b.poll_inbound(&mut m, &p, 5_125);
    assert_eq!(b.stats().injected, 9);
    // Duplicates and bad packets take no token.
    let mut m2 = mesh::<32>();
    b.port_mut().inbox.push_back(raw(&packet(0, &[9])));
    b.port_mut().inbox.push_back(vec![0x15, 0x3F, 1, 2]);
    b.poll_inbound(&mut m2, &p, 5_125);
    assert_eq!(b.stats().rx_duplicate, 1);
    // After a quiet second the bucket is full again.
    feed(&mut b, 9);
    b.poll_inbound(&mut m2, &p, 6_200);
    assert_eq!(b.stats().injected, 17);
    // A packet over the rate was not remembered: it goes in once there is a token.
    let dropped = raw(&packet(tag - 1, &[9]));
    b.port_mut().inbox.push_back(dropped);
    b.poll_inbound(&mut m2, &p, 6_400);
    assert_eq!(b.stats().injected, 18);
}

#[test]
fn injection_takes_what_lora_receive_takes() {
    let p = prefs();
    let mut m = mesh::<8>();
    let mut b: Rs = running();
    // A payload version the mesh does not speak (the radio path drops it too).
    for ver in 1..=3u8 {
        let mut pk = packet(60 + ver, &[]);
        pk.header |= ver << PH_VER_SHIFT;
        b.port_mut().inbox.push_back(raw(&pk));
    }
    // No payload byte: upstream's bridges refuse it as well (`readFrom`).
    let mut empty = packet(64, &[1]);
    empty.payload_len = 0;
    b.port_mut().inbox.push_back(raw(&empty));
    b.poll_inbound(&mut m, &p, 0);
    assert_eq!(b.stats().rx_invalid, 4);
    assert_eq!(inbound(&m), 0);
    // Version 1 (0) is taken.
    b.port_mut().inbox.push_back(raw(&packet(65, &[])));
    b.poll_inbound(&mut m, &p, 0);
    assert_eq!(inbound(&m), 1);
}

#[test]
fn state_changes_follow_the_request_not_the_ports_late_state() {
    let mut p = prefs();
    let mut b: Rs = Bridge::new(TestPort {
        lazy: true,
        ..TestPort::default()
    });
    // `on` before the transport has started: asked once, not again.
    say(&mut b, &mut p, "set bridge.enabled on");
    say(&mut b, &mut p, "set bridge.enabled on");
    assert_eq!(b.port().applied.len(), 1);
    assert!(b.wanted() && !b.port().running);
    // A setting change restarts a link that is meant to run, even if it is not up yet.
    say(&mut b, &mut p, "set bridge.delay 100");
    say(&mut b, &mut p, "set bridge.baud 57600");
    assert_eq!(b.port().applied.len(), 2);
    assert_eq!(b.port().applied[1].as_ref().map(|c| c.baud), Some(57_600));
    // `off` right after `on`, before the transport acted on either: not lost.
    say(&mut b, &mut p, "set bridge.enabled off");
    assert_eq!(b.port().applied.last(), Some(&None));
    assert!(!b.wanted());
    // The transport comes up late (it acted on an old request): `on` is still a change from the
    // last request (`off`), and `off` while it runs stops it.
    b.port_mut().running = true;
    say(&mut b, &mut p, "set bridge.enabled on");
    assert_eq!(b.port().applied.len(), 4);
    say(&mut b, &mut p, "set bridge.enabled off");
    assert_eq!(b.port().applied.len(), 5);
    // Stopped: a setting change does not start it.
    say(&mut b, &mut p, "set bridge.baud 9600");
    assert_eq!(b.port().applied.len(), 5);
}

#[test]
fn boot_warns_about_the_default_espnow_secret() {
    let mut p = prefs();
    assert!(p.bridge_enabled != 0);
    let w = boot_warning(Some(BridgeKind::EspNow), &p).expect("default secret");
    assert!(w.starts_with(b"WARNING: ") && w.ends_with(b"\r\n"));
    // Not for RS232, a build without a bridge, a stopped bridge or another secret.
    assert_eq!(boot_warning(Some(BridgeKind::Rs232), &p), None);
    assert_eq!(boot_warning(None, &p), None);
    p.bridge_enabled = 0;
    assert_eq!(boot_warning(Some(BridgeKind::EspNow), &p), None);
    p.bridge_enabled = 1;
    p.bridge_secret = *b"LVSITANOSX\0\0\0\0\0\0";
    assert_eq!(boot_warning(Some(BridgeKind::EspNow), &p), None);
}

#[test]
fn the_json_options_follow_the_hook() {
    use crate::prefs::json::ServerJsonOpts;
    const {
        assert!(<BridgeJson<Rs> as ServerJsonOpts>::OPTS.bridge);
        assert!(<BridgeJson<Esp> as ServerJsonOpts>::OPTS.bridge);
        assert!(!<BridgeJson<NoBridge> as ServerJsonOpts>::OPTS.bridge);
    }
}

#[test]
fn injection_keeps_two_pool_packets_free() {
    let p = prefs();
    let mut m = mesh::<4>();
    let mut b: Rs = running();
    for t in 0..4 {
        b.port_mut().inbox.push_back(raw(&packet(20 + t, &[])));
    }
    b.poll_inbound(&mut m, &p, 0);
    // Each packet needs 2 free before it goes in: at 4, 3 and 2 free they do; at 1 it is dropped.
    assert_eq!(inbound(&m), 3);
    assert_eq!(m.dispatcher().pool().free_count(), 1);
    assert_eq!(b.stats().rx_dropped, 1);
    // The dropped packet was not marked seen: it is taken once there is room.
    assert_eq!(b.stats().injected, 3);
    let mut m2 = mesh::<4>();
    b.port_mut().inbox.push_back(raw(&packet(23, &[])));
    b.poll_inbound(&mut m2, &p, 0);
    assert_eq!(inbound(&m2), 1);
}

// ---------------------------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------------------------

/// Runs `line` and returns the reply and whether it asked to save the prefs; panics if the bridge
/// did not take the line.
fn say<const ESP: bool>(
    b: &mut Bridge<TestPort<ESP>>,
    p: &mut NodePrefs,
    line: &str,
) -> (std::string::String, bool) {
    let mut r = String::<160>::new();
    let fx = b.cli(line.as_bytes(), p, &mut r).expect(line);
    (
        std::string::ToString::to_string(r.as_str()),
        fx.save.contains(SaveMask::PREFS),
    )
}

fn reply<const ESP: bool>(
    b: &mut Bridge<TestPort<ESP>>,
    p: &mut NodePrefs,
    line: &str,
) -> std::string::String {
    say(b, p, line).0
}

fn not_mine<const ESP: bool>(b: &mut Bridge<TestPort<ESP>>, p: &mut NodePrefs, line: &str) {
    let mut r = String::<160>::new();
    assert_eq!(b.cli(line.as_bytes(), p, &mut r), None, "{line}");
}

#[test]
fn cli_get_replies() {
    let mut p = prefs();
    let mut b: Rs = running();
    assert_eq!(reply(&mut b, &mut p, "get bridge.type"), "> rs232");
    assert_eq!(reply(&mut b, &mut p, "get bridge.enabled"), "> on");
    assert_eq!(reply(&mut b, &mut p, "get bridge.delay"), "> 500");
    assert_eq!(reply(&mut b, &mut p, "get bridge.source"), "> logTx");
    assert_eq!(reply(&mut b, &mut p, "get bridge.baud"), "> 115200");
    p.bridge_enabled = 0;
    p.bridge_pkt_src = 1;
    assert_eq!(reply(&mut b, &mut p, "get bridge.enabled"), "> off");
    assert_eq!(reply(&mut b, &mut p, "get bridge.source"), "> logRx");
    // Gets never save.
    assert!(!say(&mut b, &mut p, "get bridge.delay").1);

    let mut e: Esp = running();
    let mut p = prefs();
    assert_eq!(reply(&mut e, &mut p, "get bridge.type"), "> espnow");
    assert_eq!(reply(&mut e, &mut p, "get bridge.channel"), "> 1");
    assert_eq!(reply(&mut e, &mut p, "get bridge.secret"), "> LVSITANOS");
}

#[test]
fn cli_keys_match_by_prefix_as_memcmp() {
    let mut p = prefs();
    let mut b: Rs = running();
    assert_eq!(reply(&mut b, &mut p, "get bridge.typeX"), "> rs232");
    assert_eq!(reply(&mut b, &mut p, "get bridge.delayed"), "> 500");
    assert_eq!(reply(&mut b, &mut p, "get bridge.baudrate"), "> 115200");
    assert_eq!(reply(&mut b, &mut p, "set bridge.enabled offline"), "OK");
    assert_eq!(p.bridge_enabled, 0);
    assert_eq!(reply(&mut b, &mut p, "set bridge.enabled onward"), "OK");
    assert_eq!(p.bridge_enabled, 1);
    assert_eq!(reply(&mut b, &mut p, "set bridge.source rxtx"), "OK");
    assert_eq!(p.bridge_pkt_src, 1);
    assert_eq!(reply(&mut b, &mut p, "set bridge.source tx"), "OK");
    assert_eq!(p.bridge_pkt_src, 0);
    // A set key needs its space; the bare key, other keys and other commands are not ours.
    for line in [
        "set bridge.enabled",
        "set bridge.delay",
        "get bridge",
        "get bridge.",
        "get bridge.nope",
        "bridge.type",
        "get  bridge.type",
        "set bridge.channel 3",
        "set bridge.secret x",
        "get bridge.channel",
        "get bridge.secret",
        "",
    ] {
        not_mine(&mut b, &mut p, line);
    }
    let mut e: Esp = running();
    for line in ["set bridge.baud 9600", "get bridge.baud"] {
        not_mine(&mut e, &mut p, line);
    }
}

#[test]
fn cli_set_enabled_starts_and_stops_the_link() {
    let mut p = prefs();
    let mut b: Rs = Bridge::new(TestPort::default());
    assert_eq!(
        say(&mut b, &mut p, "set bridge.enabled on"),
        ("OK".into(), true)
    );
    assert!(b.port().running);
    assert_eq!(b.port().applied.len(), 1);
    // Already on: nothing to do (`setBridgeState`).
    say(&mut b, &mut p, "set bridge.enabled on");
    assert_eq!(b.port().applied.len(), 1);
    assert_eq!(
        say(&mut b, &mut p, "set bridge.enabled off"),
        ("OK".into(), true)
    );
    assert!(!b.port().running);
    assert_eq!(p.bridge_enabled, 0);
    // Anything but `on`, the empty value too, is off.
    say(&mut b, &mut p, "set bridge.enabled ");
    assert_eq!(p.bridge_enabled, 0);
    assert_eq!(b.port().applied.len(), 2);
}

#[test]
fn cli_set_delay() {
    let mut p = prefs();
    let mut b: Rs = running();
    assert_eq!(
        say(&mut b, &mut p, "set bridge.delay 0"),
        ("OK".into(), true)
    );
    assert_eq!(p.bridge_delay, 0);
    assert_eq!(
        say(&mut b, &mut p, "set bridge.delay 10000"),
        ("OK".into(), true)
    );
    assert_eq!(p.bridge_delay, 10_000);
    let err = "Error: delay must be between 0-10000 ms";
    assert_eq!(
        say(&mut b, &mut p, "set bridge.delay 10001"),
        (err.into(), false)
    );
    // Read as `_atoi` into an int: past 2^31 it is negative, at 2^32 it wraps to 0.
    assert_eq!(
        say(&mut b, &mut p, "set bridge.delay 3000000000"),
        (err.into(), false)
    );
    assert_eq!(p.bridge_delay, 10_000);
    assert_eq!(reply(&mut b, &mut p, "set bridge.delay 4294967296"), "OK");
    assert_eq!(p.bridge_delay, 0);
    // `_atoi` stops at the first non-digit: `-5` and `abc` are 0, `250ms` is 250.
    assert_eq!(reply(&mut b, &mut p, "set bridge.delay 250ms"), "OK");
    assert_eq!(p.bridge_delay, 250);
    assert_eq!(reply(&mut b, &mut p, "set bridge.delay -5"), "OK");
    assert_eq!(p.bridge_delay, 0);
    // The delay does not restart the link.
    assert!(b.port().applied.is_empty());
}

#[test]
fn cli_set_baud() {
    let mut p = prefs();
    let mut b: Rs = running();
    assert_eq!(
        say(&mut b, &mut p, "set bridge.baud 9600"),
        ("OK".into(), true)
    );
    assert_eq!(p.bridge_baud, 9600);
    // A running link restarts with the new rate.
    assert_eq!(
        b.port().applied.last().unwrap().as_ref().unwrap().baud,
        9600
    );
    assert_eq!(reply(&mut b, &mut p, "set bridge.baud 115200"), "OK");
    let err = "Error: baud rate must be between 9600-115200";
    for bad in ["9599", "115201", "-9600", "x", "4294967296"] {
        assert_eq!(
            say(&mut b, &mut p, &std::format!("set bridge.baud {bad}")),
            (err.into(), false),
            "{bad}"
        );
    }
    assert_eq!(p.bridge_baud, 115_200);
    // `atoi` skips leading whitespace and takes a sign.
    assert_eq!(reply(&mut b, &mut p, "set bridge.baud  +19200"), "OK");
    assert_eq!(p.bridge_baud, 19_200);
    // A stopped link stays stopped (`restartBridge`).
    let mut s: Rs = Bridge::new(TestPort::default());
    assert_eq!(reply(&mut s, &mut p, "set bridge.baud 57600"), "OK");
    assert!(s.port().applied.is_empty());
}

#[test]
fn cli_set_channel() {
    let mut p = prefs();
    let mut e: Esp = running();
    assert_eq!(
        say(&mut e, &mut p, "set bridge.channel 1"),
        ("OK".into(), true)
    );
    assert_eq!(
        say(&mut e, &mut p, "set bridge.channel 14"),
        ("OK".into(), true)
    );
    assert_eq!(p.bridge_channel, 14);
    assert_eq!(
        e.port().applied.last().unwrap().as_ref().unwrap().channel,
        14
    );
    let err = "Error: channel must be between 1-14";
    for bad in ["0", "15", "-1", "x"] {
        assert_eq!(
            say(&mut e, &mut p, &std::format!("set bridge.channel {bad}")),
            (err.into(), false),
            "{bad}"
        );
    }
    assert_eq!(p.bridge_channel, 14);
    assert_eq!(reply(&mut e, &mut p, "get bridge.channel"), "> 14");
}

#[test]
fn cli_set_secret_keeps_fifteen_characters() {
    let mut p = prefs();
    let mut e: Esp = running();
    assert_eq!(
        say(&mut e, &mut p, "set bridge.secret hello"),
        ("OK".into(), true)
    );
    assert_eq!(cstr_bytes(&p.bridge_secret), b"hello");
    assert_eq!(p.bridge_secret[5..], [0; 11]);
    assert_eq!(
        e.port().applied.last().unwrap().as_ref().unwrap().secret(),
        b"hello"
    );
    assert_eq!(reply(&mut e, &mut p, "get bridge.secret"), "> hello");
    assert_eq!(
        reply(&mut e, &mut p, "set bridge.secret 0123456789ABCDEFGHIJ"),
        "OK"
    );
    assert_eq!(cstr_bytes(&p.bridge_secret), b"0123456789ABCDE");
    assert_eq!(p.bridge_secret[15], 0);
    assert_eq!(
        reply(&mut e, &mut p, "get bridge.secret"),
        "> 0123456789ABCDE"
    );
    // Spaces are part of it; an empty one is allowed (it means no XOR).
    assert_eq!(reply(&mut e, &mut p, "set bridge.secret a b"), "OK");
    assert_eq!(cstr_bytes(&p.bridge_secret), b"a b");
    assert_eq!(reply(&mut e, &mut p, "set bridge.secret "), "OK");
    assert_eq!(reply(&mut e, &mut p, "get bridge.secret"), "> ");
    // A character cut in half by the 15-byte limit is left out of the reply.
    assert_eq!(
        reply(&mut e, &mut p, "set bridge.secret 0123456789abcd\u{e9}"),
        "OK"
    );
    assert_eq!(
        reply(&mut e, &mut p, "get bridge.secret"),
        "> 0123456789abcd"
    );
}

#[test]
fn cli_save_turns_off_unrequested_local_adverts() {
    let mut p = prefs();
    let mut b: Rs = running();
    p.advert_interval = 29;
    reply(&mut b, &mut p, "set bridge.delay 10001");
    assert_eq!(p.advert_interval, 29, "an error saves nothing");
    reply(&mut b, &mut p, "set bridge.delay 100");
    assert_eq!(p.advert_interval, 0);
    p.advert_interval = 30;
    reply(&mut b, &mut p, "set bridge.source rx");
    assert_eq!(p.advert_interval, 30);
}

#[test]
fn cli_reply_is_cut_to_the_buffer() {
    let mut p = prefs();
    let mut e: Esp = running();
    let mut r = String::<4>::new();
    assert!(e.cli(b"get bridge.secret", &mut p, &mut r).is_some());
    assert_eq!(r.as_str(), "> LV");
}

#[test]
fn command_glue_strips_tags_and_spaces_and_yields_to_region_load() {
    let mut p = prefs();
    let mut b: Rs = running();
    let mut r = String::<160>::new();
    let fx = command(&mut b, false, b"  ab|get bridge.type\0junk", &mut p, &mut r);
    assert_eq!(fx, Some(Effects::NONE));
    assert_eq!(r.as_str(), "ab|> rs232");
    let fx = command(&mut b, false, b"set bridge.delay 7", &mut p, &mut r).unwrap();
    assert_eq!(fx.save, SaveMask::PREFS);
    assert_eq!(r.as_str(), "OK");
    // Not ours: the reply is left alone for the common CLI.
    r.clear();
    for line in [&b"get name"[..], b"   ", b"", b"ab|get name"] {
        assert_eq!(command(&mut b, false, line, &mut p, &mut r), None);
        assert!(r.is_empty());
    }
    assert_eq!(
        command(&mut b, true, b"get bridge.type", &mut p, &mut r),
        None
    );
    let mut nb = NoBridge;
    assert_eq!(
        command(&mut nb, false, b"get bridge.type", &mut p, &mut r),
        None
    );
}
