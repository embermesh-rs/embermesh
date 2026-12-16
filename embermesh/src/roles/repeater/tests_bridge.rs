//! The repeater with a bridge: the `bridge.*` CLI through the console, `prefs.json`, the features
//! byte, start at boot, delayed injection, and two repeaters joined by a bridge pipe.

use core::cell::RefCell;
use core::fmt::Debug;
use std::collections::VecDeque;
use std::rc::Rc;

use super::*;
use crate::bridge::{Bridge, BridgeHook, BridgeKind, BridgeLinkCfg, BridgePort, MAX_BRIDGE_RAW};
use crate::datastore::paths::SERVER_PREFS_JSON;
use crate::uplink::addon::NoUplink;

/// One direction of a bridge cable.
#[derive(Clone, Debug, Default)]
struct Wire(Rc<RefCell<VecDeque<Vec<u8>>>>);

impl Wire {
    fn len(&self) -> usize {
        self.0.borrow().len()
    }
    fn push(&self, f: Vec<u8>) {
        self.0.borrow_mut().push_back(f);
    }
}

/// An RS232 port over two wires; it starts when the bridge applies a configuration.
#[derive(Debug, Default)]
struct PipePort {
    out: Wire,
    inp: Wire,
    running: bool,
    applies: Vec<Option<BridgeLinkCfg>>,
    /// Every packet this side sent, for the test to count.
    sent: usize,
}

impl BridgePort for PipePort {
    const KIND: Option<BridgeKind> = Some(BridgeKind::Rs232);
    fn apply(&mut self, cfg: Option<&BridgeLinkCfg>) {
        self.running = cfg.is_some();
        self.applies.push(cfg.cloned());
    }
    fn running(&self) -> bool {
        self.running
    }
    fn send(&mut self, raw: &[u8]) -> bool {
        self.sent += 1;
        self.out.push(raw.to_vec());
        true
    }
    fn recv(&mut self, out: &mut [u8; MAX_BRIDGE_RAW]) -> Option<usize> {
        let f = self.inp.0.borrow_mut().pop_front()?;
        out[..f.len()].copy_from_slice(&f);
        Some(f.len())
    }
}

type Bridged = Bridge<PipePort>;

/// A booted repeater with bridge hook `B`.
struct BNode<B: BridgeHook + Debug> {
    role: Box<RepeaterRole<Rd, NoUplink, B>>,
    rig: Rig,
    store: Store,
}

impl<B: BridgeHook + Debug> BNode<B> {
    fn boot(seed: u64, bridge: B, mut store: Store) -> Box<Self> {
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(seed);
        let mut role = Box::new(RepeaterRole::with_bridge(QueueRadio::new(), bridge));
        {
            let mut sys = rig.sys();
            block_on(role.boot_in_place(
                &mut store,
                &cfg(),
                &mut sys,
                &mut TestCrypto(XorShiftRng(seed)),
            ))
            .expect("boot");
        }
        Box::new(Self { role, rig, store })
    }

    fn step(&mut self, t: u32) -> Effects {
        self.rig.clock.set(t);
        let mut sys = self.rig.sys();
        let fx = self.role.on_event(MeshEvent::TIMER, &mut sys);
        if !fx.save.is_empty() {
            block_on(self.role.save(fx.save, &mut self.store)).expect("save");
        }
        fx
    }

    /// One console line at `t`: its reply, without the console's arrow.
    fn say(&mut self, t: u32, line: &str) -> std::string::String {
        let before = self.rig.console.output.len();
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.step(t);
        let out = &self.rig.console.output_str()[before..];
        let at = out.find("  -> ").map_or(out.len(), |i| i + 5);
        std::string::ToString::to_string(out[at..].trim_end())
    }

    fn radio(&mut self) -> &mut Rd {
        self.role.mesh_mut().radio()
    }

    fn prefs_json(&self) -> std::string::String {
        let f = self.store.get(SERVER_PREFS_JSON).expect("prefs.json");
        std::string::String::from_utf8(f.to_vec()).expect("text")
    }
}

impl BNode<Bridged> {
    fn port(&self) -> &PipePort {
        self.role.bridge().port()
    }
}

/// Two bridged repeaters, the cable between them crossed.
fn pair() -> (Box<BNode<Bridged>>, Box<BNode<Bridged>>) {
    let (ab, ba) = (Wire::default(), Wire::default());
    let pa = PipePort {
        out: ab.clone(),
        inp: ba.clone(),
        ..PipePort::default()
    };
    let pb = PipePort {
        out: ba,
        inp: ab,
        ..PipePort::default()
    };
    let (mut a, mut b) = (
        BNode::boot(1, Bridge::new(pa), configured_store()),
        BNode::boot(2, Bridge::new(pb), configured_store()),
    );
    // No adverts of their own, so every frame counted is one the test sent.
    for n in [&mut a, &mut b] {
        let h = n.role.zc.inner_mut();
        h.initial_advert_at = None;
        h.next_local_advert = None;
        h.next_flood_advert = None;
    }
    (a, b)
}

/// A group-text flood from somewhere else on the mesh.
fn grp_flood(tag: u8) -> Vec<u8> {
    build(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_TXT,
        None,
        &[0x31],
        &[
            tag, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA,
        ],
    )
}

fn drain_tx(n: &mut BNode<Bridged>) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    while let Some(f) = n.radio().tx_log.pop_front() {
        v.push(f.to_vec());
    }
    v
}

// ---------------------------------------------------------------------------------------------
// CLI and prefs
// ---------------------------------------------------------------------------------------------

#[test]
fn bridge_cli_through_the_console_and_prefs_json_round_trip() {
    let (mut a, _b) = pair();
    assert_eq!(a.say(1, "get bridge.type"), "> rs232");
    assert_eq!(a.say(2, "get bridge.enabled"), "> on");
    assert_eq!(a.say(3, "get bridge.delay"), "> 500");
    assert_eq!(a.say(4, "get bridge.source"), "> logTx");
    assert_eq!(a.say(5, "get bridge.baud"), "> 115200");
    // A request tag is reflected, as for every other command.
    assert_eq!(a.say(6, "xy|get bridge.type"), "xy|> rs232");
    // Keys this build has not got fall through to the common CLI.
    assert_eq!(a.say(7, "get bridge.channel"), "??: bridge.channel");
    assert_eq!(
        a.say(8, "set bridge.secret x"),
        "unknown config: bridge.secret x"
    );
    assert_eq!(a.say(9, "set bridge.delay 250"), "OK");
    assert_eq!(a.say(10, "set bridge.source rx"), "OK");
    assert_eq!(a.say(11, "set bridge.baud 38400"), "OK");
    assert_eq!(
        a.say(12, "set bridge.baud 300"),
        "Error: baud rate must be between 9600-115200"
    );
    // The running link restarted with the new rate.
    assert_eq!(
        a.port().applies.last().unwrap().as_ref().unwrap().baud,
        38_400
    );
    // Saved with the bridge object after radio.
    let json = a.prefs_json();
    assert!(
        json.contains("},bridge:{en:1,delay:250,src:1,baud:38400,ch:1,secret:\"LVSITANOS\"},gps:"),
        "{json}"
    );
    // A reboot reads it back.
    let store = core::mem::take(&mut a.store);
    let mut a2 = BNode::boot(1, Bridge::new(PipePort::default()), store);
    assert_eq!(a2.say(1, "get bridge.delay"), "> 250");
    assert_eq!(a2.say(2, "get bridge.source"), "> logRx");
    assert_eq!(a2.say(3, "get bridge.baud"), "> 38400");
    assert!(a2.role.bridge_keeps_awake());
    // `set bridge.enabled off` stops the link and is kept.
    assert_eq!(a2.say(4, "set bridge.enabled off"), "OK");
    assert!(!a2.role.bridge_keeps_awake());
    assert!(a2.prefs_json().contains("bridge:{en:0,"));
    let store = core::mem::take(&mut a2.store);
    let a3 = BNode::boot(1, Bridge::new(PipePort::default()), store);
    assert_eq!(
        a3.port().applies,
        vec![None],
        "a disabled bridge does not start"
    );
    assert!(!a3.role.bridge_keeps_awake());

    // A repeater without a bridge reads the file and drops the object on its next save.
    let store = a3.store;
    let mut plain = BNode::boot(1, NoBridge, store);
    assert_eq!(plain.role.prefs().bridge_delay, 250);
    assert_eq!(plain.say(1, "set name plain"), "OK");
    assert!(!plain.prefs_json().contains("bridge"));
}

#[test]
fn without_a_bridge_the_replies_are_zephcores() {
    let mut n = BNode::boot(3, NoBridge, configured_store());
    assert_eq!(n.say(1, "get bridge.type"), "??: bridge.type");
    assert_eq!(n.say(2, "get bridge.enabled"), "??: bridge.enabled");
    assert_eq!(
        n.say(3, "set bridge.delay 5"),
        "unknown config: bridge.delay 5"
    );
    assert_eq!(
        n.say(4, "set bridge.enabled on"),
        "unknown config: bridge.enabled on"
    );
    assert!(!n.role.bridge_keeps_awake());
    assert_eq!(n.say(5, "set name x"), "OK");
    assert!(!n.prefs_json().contains("bridge"));
}

#[test]
fn bridge_starts_at_boot_when_enabled() {
    let (a, _b) = pair();
    assert_eq!(a.port().applies.len(), 1);
    let cfg = a.port().applies[0].as_ref().expect("started");
    assert_eq!(cfg.baud, 115_200);
    assert!(a.role.bridge_keeps_awake());
}

// ---------------------------------------------------------------------------------------------
// Features byte
// ---------------------------------------------------------------------------------------------

/// The features byte of the repeater's answer to a basic anonymous request.
fn features<B: BridgeHook + Debug>(n: &mut BNode<B>, ts: u32) -> u8 {
    let c = Client::new(70);
    let rep = *n.role.identity();
    // Past the anonymous-request rate limit of the call before.
    n.rig.rtc.0 += 3_600;
    let mut plain = ts.to_le_bytes().to_vec();
    plain.extend_from_slice(&[0x03, 0x00]);
    let mut payload = vec![rep.pub_key[0]];
    payload.extend_from_slice(&c.pubk());
    let mut ct = [0u8; 200];
    let len = encrypt_then_mac(&c.secret(&rep), &mut ct, &plain);
    payload.extend_from_slice(&ct[..len]);
    let frame = build(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_ANON_REQ,
        None,
        &[],
        &payload,
    );
    n.role.mesh_mut().radio().tx_log.clear();
    assert!(n.role.mesh_mut().radio().push_rx(&frame, 32, -70));
    for t in 10..1_000 {
        n.step(t);
    }
    let mut found = None;
    while let Some(f) = n.role.mesh_mut().radio().tx_log.pop_front() {
        if let Some(d) = c.open(&rep, &f) {
            found = Some(d[8]);
        }
    }
    found.expect("a reply")
}

#[test]
fn features_byte_carries_the_bridge_type() {
    let mut plain = BNode::boot(4, NoBridge, configured_store());
    assert_eq!(features(&mut plain, 5), 0x00);
    let (mut a, _b) = pair();
    assert_eq!(features(&mut a, 5), 0x01);
    a.role.zc.inner_mut().prefs.disable_fwd = 1;
    assert_eq!(features(&mut a, 6), 0x81);
}

// ---------------------------------------------------------------------------------------------
// Data path
// ---------------------------------------------------------------------------------------------

#[test]
fn injected_packet_waits_the_bridge_delay_and_is_forwarded_once() {
    let (_a, mut b) = pair();
    b.role.zc.inner_mut().prefs.bridge_delay = 300;
    b.step(1);
    let f = grp_flood(1);
    b.port().inp.push(f.clone());
    b.step(100);
    assert_eq!(b.role.mesh().dispatcher().inbound_len(), 1);
    // Nothing goes out before 100 + 300 ms (the forward adds its own jitter after that).
    for t in 101..400 {
        b.step(t);
    }
    assert!(drain_tx(&mut b).is_empty());
    for t in 400..1_500 {
        b.step(t);
    }
    let tx = drain_tx(&mut b);
    assert_eq!(tx.len(), 1, "forwarded once");
    let p = parse(&tx[0]);
    assert_eq!(p.payload_type(), PAYLOAD_TYPE_GRP_TXT);
    // Not sent back over the bridge it came from.
    assert_eq!(b.port().sent, 0);
    // The same packet over the bridge again is a duplicate.
    b.port().inp.push(f);
    b.step(1_600);
    assert_eq!(b.role.mesh().dispatcher().inbound_len(), 0);
    assert_eq!(b.role.bridge().stats().rx_duplicate, 1);
}

#[test]
fn a_disabled_bridge_neither_sends_nor_injects() {
    let (mut a, _b) = pair();
    assert_eq!(a.say(1, "set bridge.enabled off"), "OK");
    a.radio().push_rx(&grp_flood(2), 32, -70);
    a.port().inp.push(grp_flood(3));
    for t in 2..1_500 {
        a.step(t);
    }
    // Forwarded over LoRa, not over the bridge; the bridge's packet is dropped.
    assert_eq!(drain_tx(&mut a).len(), 1);
    assert_eq!(a.port().sent, 0);
    assert_eq!(a.role.bridge().stats().rx_dropped, 1);
}

/// Runs both nodes from `from` to `to` ms: every bridge packet crosses at once, LoRa frames
/// cross only if `radio_link`. Returns the LoRa frames each sent.
fn run_pair(
    a: &mut BNode<Bridged>,
    b: &mut BNode<Bridged>,
    from: u32,
    to: u32,
    radio_link: bool,
) -> (usize, usize) {
    let (mut na, mut nb) = (0, 0);
    for t in from..to {
        a.step(t);
        b.step(t);
        let (fa, fb) = (drain_tx(a), drain_tx(b));
        na += fa.len();
        nb += fb.len();
        if radio_link {
            for f in fa {
                b.radio().push_rx(&f, 32, -70);
            }
            for f in fb {
                a.radio().push_rx(&f, 32, -70);
            }
        }
    }
    (na, nb)
}

#[test]
fn two_repeaters_joined_by_a_bridge_do_not_loop() {
    for src in ["tx", "rx"] {
        for radio_link in [false, true] {
            let (mut a, mut b) = pair();
            assert_eq!(a.say(1, &std::format!("set bridge.source {src}")), "OK");
            assert_eq!(b.say(1, &std::format!("set bridge.source {src}")), "OK");
            // A flood heard by A only.
            assert!(a.radio().push_rx(&grp_flood(9), 32, -70));
            let (na, nb) = run_pair(&mut a, &mut b, 2, 5_000, radio_link);
            let ctx = std::format!("source {src}, radio link {radio_link}");
            // Each side puts it on its own LoRa mesh once, and it crosses the bridge once, A to B.
            assert_eq!((na, nb), (1, 1), "{ctx}");
            assert_eq!((a.port().sent, b.port().sent), (1, 0), "{ctx}");
            assert_eq!(b.role.bridge().stats().injected, 1, "{ctx}");
            assert_eq!(a.role.bridge().stats().injected, 0, "{ctx}");
            assert_eq!((a.port().inp.len(), b.port().inp.len()), (0, 0), "{ctx}");
            // Long after, nothing more moves anywhere.
            let later = run_pair(&mut a, &mut b, 5_000, 20_000, radio_link);
            assert_eq!(later, (0, 0), "{ctx}");
            assert_eq!((a.port().sent, b.port().sent), (1, 0), "{ctx}");
        }
    }
}

#[test]
fn traffic_from_both_sides_crosses_once_each_way() {
    let (mut a, mut b) = pair();
    assert!(a.radio().push_rx(&grp_flood(20), 32, -70));
    assert!(b.radio().push_rx(&grp_flood(21), 32, -70));
    let (na, nb) = run_pair(&mut a, &mut b, 2, 10_000, false);
    assert_eq!((na, nb), (2, 2));
    assert_eq!((a.port().sent, b.port().sent), (1, 1));
    assert_eq!(
        (
            a.role.bridge().stats().injected,
            b.role.bridge().stats().injected
        ),
        (1, 1)
    );
}

/// A reply that comes in over the bridge counts as one off the air: it ends a request pair's
/// hold on the repeater that bridges it (ZephCore hears both in `onRecvPacket`).
#[test]
fn a_reply_that_comes_over_the_bridge_revives_a_dead_pair() {
    let (_a, mut b) = pair();
    let me = b.role.identity().pub_key[0];
    let (dst, src) = (
        if me == 0x80 { 0x81 } else { 0x80 },
        if me == 0xB1 { 0xB2 } else { 0xB1 },
    );
    let req = |n: u8| {
        let mut body = vec![dst, src];
        body.extend((0..24u8).map(|i| i.wrapping_add(n)));
        build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_REQ, None, &[], &body)
    };
    let mut t = 0u32;
    for i in 0..11u8 {
        t = (1 + u32::from(i) * 15) * 60_000;
        b.step(t);
        assert!(b.radio().push_rx(&req(i), 32, -70));
        b.step(t + 1);
        b.step(t + 1_500);
    }
    assert_eq!(b.role.handler().dead_pair.num_dead(), 1);
    let mut body = vec![src, dst];
    body.extend_from_slice(&[0x33; 24]);
    b.port().inp.push(build(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_RESPONSE,
        None,
        &[],
        &body,
    ));
    b.step(t + 60_000);
    assert_eq!(b.role.handler().dead_pair.num_dead(), 0);
}
