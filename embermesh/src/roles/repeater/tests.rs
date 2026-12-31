//! Repeater tests: hand-wired meshes over `QueueRadio`, the testkit doubles and `RamStorage`.
//!
//! Catalog IDs ported: UNIT-POLICY-001 (reply route and scope truth tables), UNIT-POLICY-002
//! (hop-limit boundaries), UNIT-POLICY-003 (transport flood with code 0 is un-scoped).

use std::boxed::Box;
use std::vec;
use std::vec::Vec;

use crate::roles::server::longpath::{PATHS, as_flood, direct_max};
use meshcore::acl::{PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_ONLY, PERM_ACL_READ_WRITE};
use meshcore::advert::{ADV_TYPE_REPEATER, AdvertDataBuilder};
use meshcore::consts::*;
use meshcore::crypto::{encrypt_then_mac, mac_then_decrypt};
use meshcore::dispatcher::Env;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::mesh::MeshHandler;
use meshcore::packet::Packet;
use meshcore::rng::{CryptoRng, Rng};
use meshcore::transport_key::TransportKey;
use meshcore::txt::{TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, c_str};

use super::flood_filter::FloodDropStats;
use super::*;
use crate::cli::CliCaps;
use crate::prefs::{BuildDefaults, set_cstr};
use crate::role::{Driver, IdentitySource, Step, perform};
use crate::roles::server::scope::FLOOD_REPLY_DELAY_MS;
use crate::roles::server::{
    ReplyEchoGuard, ReplyRoute, ScopeChoice, choose_reply_route, choose_reply_scope,
    fill_forgotten_marks, hop_limit_exceeded, is_unscoped_flood,
};
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};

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
        firmware_version: "1.18.2-zephcore",
        build_date: "2026 Nov 24",
        manufacturer: "Seeed Xiao nRF52840",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 20,
    }
}

/// A volume that already holds a prefs file (a node upgraded in place), so the radio counts as
/// configured and the transmit guard (see `guard_tests.rs`) is open.
fn configured_store() -> Store {
    let b = BuildDefaults::default();
    let mut s = Store::new();
    block_on(crate::datastore::ServerStore::new(&mut s, b).save_prefs(&NodePrefs::repeater(&b)))
        .expect("seed prefs");
    s
}

struct Node {
    role: RepeaterRole<Rd>,
    rig: Rig,
    store: Store,
}

impl Node {
    fn boot_on(seed: u64, store: Store, now: u32) -> (Box<Self>, BootReport) {
        Self::boot_epoch(seed, store, now, 0)
    }

    /// Boots with a nonzero `trusted` as a platform whose retained clock survived a warm reset would:
    /// the replay floor is anchored to `T0_RTC` (zero: no anchor, no floor).
    fn boot_epoch(seed: u64, store: Store, now: u32, trusted: u32) -> (Box<Self>, BootReport) {
        Self::boot_cfg(seed, store, now, trusted, &cfg())
    }

    /// [`Self::boot_epoch`] with another build configuration.
    fn boot_cfg(
        seed: u64,
        mut store: Store,
        now: u32,
        trusted: u32,
        cfg: &BootCfg,
    ) -> (Box<Self>, BootReport) {
        let mut rig = Rig::new();
        rig.clock.set(now);
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(seed);
        let (mut role, rep) = {
            let mut sys = rig.sys();
            block_on(RepeaterRole::boot(
                QueueRadio::new(),
                &mut store,
                cfg,
                &mut sys,
                &mut TestCrypto(XorShiftRng(seed)),
            ))
            .expect("boot")
        };
        if trusted != 0 {
            role.trust_clock(T0_RTC, 0);
        }
        (Box::new(Self { role, rig, store }), rep)
    }

    fn new(seed: u64) -> Box<Self> {
        Self::boot_on(seed, configured_store(), 0).0
    }

    fn step(&mut self, t: u32) -> Effects {
        self.rig.clock.set(t);
        let mut sys = self.rig.sys();
        self.role.on_event(MeshEvent::TIMER, &mut sys)
    }

    fn pub_key(&self) -> Identity {
        *self.role.identity()
    }

    /// Hands the handler an exactly-sized decrypted plaintext from `c`, as a v2 envelope would
    /// (the v1 cipher always pads to 16 bytes, so only this reaches shorter ones).
    fn deliver(&mut self, ty: u8, c: &Client, data: &[u8]) {
        let rep = self.pub_key();
        let pk = c.pubk();
        let secret = c.secret(&rep);
        let idx = self
            .role
            .zc
            .inner_mut()
            .acl
            .iter()
            .position(|e| e.id.pub_key == pk)
            .expect("logged in");
        let mut p = Packet::new();
        p.header = ROUTE_TYPE_DIRECT | (ty << PH_TYPE_SHIFT);
        let role = &mut self.role;
        let mut env = Env {
            ms: &self.rig.clock,
            rtc: &mut self.rig.rtc,
            rng: &mut self.rig.rng,
        };
        role.mesh.with_ctx(role.zc.inner_mut(), &mut env, |h, ctx| {
            h.on_peer_data_recv(ctx, &p, ty, idx as u16, &secret, data);
        });
    }

    /// Calls `handle_login` with `data` as the whole plaintext; returns the reply length.
    fn login_with(&mut self, c: &Client, data: &[u8]) -> usize {
        let rep = self.pub_key();
        let secret = c.secret(&rep);
        let sender = &c.id.identity();
        let mut p = Packet::new();
        p.header = ROUTE_TYPE_DIRECT | (PAYLOAD_TYPE_ANON_REQ << PH_TYPE_SHIFT);
        let mut reply = [0u8; MAX_PACKET_PAYLOAD];
        let role = &mut self.role;
        let mut env = Env {
            ms: &self.rig.clock,
            rtc: &mut self.rig.rtc,
            rng: &mut self.rig.rng,
        };
        role.mesh.with_ctx(role.zc.inner_mut(), &mut env, |h, ctx| {
            h.handle_login(ctx, &p, sender, &secret, data, &mut reply)
        })
    }

    fn radio(&mut self) -> &mut Rd {
        self.role.mesh_mut().radio()
    }

    /// Takes every free packet out of the pool, so nothing can be sent until they are given back.
    fn drain_pool(&mut self) -> Vec<meshcore::pool::PacketHandle> {
        let role = &mut self.role;
        let mut env = Env {
            ms: &self.rig.clock,
            rtc: &mut self.rig.rtc,
            rng: &mut self.rig.rng,
        };
        role.mesh.with_ctx(role.zc.inner_mut(), &mut env, |_, ctx| {
            core::iter::from_fn(|| ctx.obtain_new_packet()).collect()
        })
    }

    /// Returns packets [`drain_pool`](Self::drain_pool) took.
    fn refill_pool(&mut self, held: Vec<meshcore::pool::PacketHandle>) {
        let role = &mut self.role;
        let mut env = Env {
            ms: &self.rig.clock,
            rtc: &mut self.rig.rtc,
            rng: &mut self.rig.rng,
        };
        role.mesh.with_ctx(role.zc.inner_mut(), &mut env, |_, ctx| {
            held.into_iter().for_each(|h| ctx.release(h));
        });
    }
}

/// Nodes in a sim with directed links; every TX goes to the linked nodes at once.
struct World {
    nodes: Vec<Box<Node>>,
    links: Vec<(usize, usize)>,
    t: u32,
    /// `(time, node, frame)` of every transmission.
    air: Vec<(u32, usize, Vec<u8>)>,
    /// Effects the nodes returned (`node`, effects) that were not empty.
    fx: Vec<(usize, Effects)>,
}

impl World {
    fn new(nodes: Vec<Box<Node>>) -> Self {
        Self {
            nodes,
            links: Vec::new(),
            t: 0,
            air: Vec::new(),
            fx: Vec::new(),
        }
    }

    fn link_both(&mut self, a: usize, b: usize) {
        self.links.push((a, b));
        self.links.push((b, a));
    }

    fn inject(&mut self, node: usize, frame: &[u8]) {
        assert!(self.nodes[node].radio().push_rx(frame, 32, -70));
    }

    fn tick(&mut self) {
        self.t += 1;
        for i in 0..self.nodes.len() {
            let fx = self.nodes[i].step(self.t);
            if !fx.is_none() {
                self.fx.push((i, fx));
            }
            while let Some(f) = self.nodes[i].radio().tx_log.pop_front() {
                let f: Vec<u8> = f.to_vec();
                let to: Vec<usize> = self
                    .links
                    .iter()
                    .filter(|l| l.0 == i)
                    .map(|l| l.1)
                    .collect();
                for j in to {
                    self.nodes[j].radio().push_rx(&f, 32, -70);
                }
                self.air.push((self.t, i, f));
            }
        }
    }

    fn run(&mut self, ms: u32) {
        for _ in 0..ms {
            self.tick();
        }
    }

    fn frames_from(&self, node: usize, from_t: u32) -> Vec<&(u32, usize, Vec<u8>)> {
        self.air
            .iter()
            .filter(|a| a.1 == node && a.0 >= from_t)
            .collect()
    }

    fn type_of(f: &[u8]) -> u8 {
        (f[0] >> 2) & 0x0F
    }
}

fn parse(frame: &[u8]) -> Packet {
    let mut p = Packet::new();
    p.read_from(frame).expect("valid frame");
    p
}

fn build(route: u8, ty: u8, codes: Option<[u16; 2]>, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut p = Packet::new();
    p.header = route | (ty << PH_TYPE_SHIFT);
    if let Some(c) = codes {
        p.transport_codes = c;
    }
    p.path_len = path.len() as u8;
    p.path[..path.len()].copy_from_slice(path);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

fn signed_advert(id: &LocalIdentity, route: u8, path: &[u8], name: &[u8]) -> Vec<u8> {
    signed_advert_at(id, route, path, name, T0_RTC)
}

fn signed_advert_at(id: &LocalIdentity, route: u8, path: &[u8], name: &[u8], ts: u32) -> Vec<u8> {
    let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
    let n = AdvertDataBuilder::new(ADV_TYPE_REPEATER)
        .name(name)
        .encode_to(&mut app);
    let ts = ts.to_le_bytes();
    let mut msg = Vec::new();
    msg.extend_from_slice(&id.identity().pub_key);
    msg.extend_from_slice(&ts);
    msg.extend_from_slice(&app[..n]);
    let sig = id.sign(&msg);
    let mut payload = Vec::new();
    payload.extend_from_slice(&id.identity().pub_key);
    payload.extend_from_slice(&ts);
    payload.extend_from_slice(&sig);
    payload.extend_from_slice(&app[..n]);
    build(route, PAYLOAD_TYPE_ADVERT, None, path, &payload)
}

/// A client with its own keys.
struct Client {
    id: LocalIdentity,
}

impl Client {
    fn new(seed: u8) -> Self {
        Self {
            id: LocalIdentity::from_seed(&[seed; 32]),
        }
    }
    fn hex(&self) -> std::string::String {
        self.pubk()
            .iter()
            .map(|b| std::format!("{b:02X}"))
            .collect()
    }

    fn pubk(&self) -> [u8; 32] {
        self.id.identity().pub_key
    }
    fn secret(&self, rep: &Identity) -> [u8; 32] {
        *self
            .id
            .shared_secret(&rep.pub_key)
            .expect("curve key")
            .as_bytes()
    }
    fn login(&self, rep: &Identity, ts: u32, pw: &[u8], route: u8) -> Vec<u8> {
        let mut data = ts.to_le_bytes().to_vec();
        data.extend_from_slice(pw);
        data.push(0);
        let mut payload = vec![rep.pub_key[0]];
        payload.extend_from_slice(&self.pubk());
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, &data);
        payload.extend_from_slice(&ct[..n]);
        build(route, PAYLOAD_TYPE_ANON_REQ, None, &[], &payload)
    }
    fn datagram(&self, rep: &Identity, ty: u8, plain: &[u8], route: u8) -> Vec<u8> {
        let mut payload = vec![rep.pub_key[0], self.pubk()[0]];
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, plain);
        payload.extend_from_slice(&ct[..n]);
        build(route, ty, None, &[], &payload)
    }
    fn req(&self, rep: &Identity, ts: u32, body: &[u8]) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.extend_from_slice(body);
        self.datagram(rep, PAYLOAD_TYPE_REQ, &plain, ROUTE_TYPE_DIRECT)
    }
    fn txt(&self, rep: &Identity, ts: u32, flags: u8, text: &str) -> Vec<u8> {
        self.txt_via(rep, ts, flags, text, ROUTE_TYPE_DIRECT)
    }
    fn txt_via(&self, rep: &Identity, ts: u32, flags: u8, text: &str, route: u8) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(flags << 2);
        plain.extend_from_slice(text.as_bytes());
        self.datagram(rep, PAYLOAD_TYPE_TXT_MSG, &plain, route)
    }
    /// A path return that gives `rep` a one-hop path to this client.
    fn path(&self, rep: &Identity) -> Vec<u8> {
        self.datagram(
            rep,
            PAYLOAD_TYPE_PATH,
            &[1, 0x33, 0xFF, 0],
            ROUTE_TYPE_DIRECT,
        )
    }
    /// Decrypts a reply (RESPONSE, TXT_MSG or the PATH return around one) from `rep`.
    fn open(&self, rep: &Identity, frame: &[u8]) -> Option<Vec<u8>> {
        let p = parse(frame);
        let ty = p.payload_type();
        if !matches!(
            ty,
            PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_TXT_MSG | PAYLOAD_TYPE_PATH
        ) || p.payload[0] != self.pubk()[0]
            || p.payload[1] != rep.pub_key[0]
        {
            return None;
        }
        let mut out = [0u8; MAX_PACKET_PAYLOAD];
        let n = mac_then_decrypt(
            &self.secret(rep),
            &mut out,
            &p.payload[2..usize::from(p.payload_len)],
        )?;
        let d = &out[..n];
        if ty == PAYLOAD_TYPE_PATH {
            let bl = usize::from(d[0] & 63) * (usize::from(d[0] >> 6) + 1);
            Some(d[2 + bl..].to_vec())
        } else {
            Some(d.to_vec())
        }
    }
}

fn replies_to(w: &World, node: usize, c: &Client, from_t: u32) -> Vec<(u32, Vec<u8>)> {
    let rep = w.nodes[node].pub_key();
    w.frames_from(node, from_t)
        .into_iter()
        .filter_map(|a| c.open(&rep, &a.2).map(|d| (a.0, d)))
        .collect()
}

fn admin_login(w: &mut World, node: usize, c: &Client, ts: u32) {
    let rep = w.nodes[node].pub_key();
    w.inject(node, &c.login(&rep, ts, b"password", ROUTE_TYPE_DIRECT));
    w.run(400);
}

fn console(w: &mut World, node: usize, line: &str) -> std::string::String {
    let before = w.nodes[node].rig.console.output.len();
    w.nodes[node].rig.console.push_input(line.as_bytes());
    w.nodes[node].rig.console.push_input(b"\r");
    w.run(2);
    let out = w.nodes[node].rig.console.output_str();
    std::string::ToString::to_string(&out[before..])
}

// ---------------------------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------------------------

#[test]
fn boot_generates_identity_saves_it_and_reloads_the_same_one() {
    let (mut n, rep) = Node::boot_on(11, Store::new(), 0);
    assert_eq!(rep.identity, IdentitySource::Generated);
    let key = n.pub_key();
    assert!(key.pub_key[0] != 0x00 && key.pub_key[0] != 0xFF);
    // Reboot on the same storage.
    let store = core::mem::take(&mut n.store);
    let (n2, rep2) = Node::boot_on(99, store, 0);
    assert_eq!(rep2.identity, IdentitySource::Loaded);
    assert_eq!(n2.pub_key(), key);
}

/// The 22 dBm an earlier firmware stored never reaches the radio of a board whose PA is damaged
/// above 19 dBm (the B&Q Station G2).
#[test]
fn a_stored_power_above_the_board_cap_never_reaches_the_radio() {
    let mut c = cfg();
    c.build.tx_power_dbm = 7;
    c.build.max_tx_power_dbm = Some(19);
    // `configured_store` holds 22 dBm.
    let (n, _) = Node::boot_cfg(5, configured_store(), 0, 0, &c);
    assert_eq!(n.rig.radio.tx_dbm, Some(19));
    // A fresh node starts at the board's own default.
    let (n, _) = Node::boot_cfg(5, Store::new(), 0, 0, &c);
    assert_eq!(n.rig.radio.tx_dbm, Some(7));
}

#[test]
fn boot_names_the_node_applies_radio_and_arms_timers() {
    let n = Node::new(5);
    let name = crate::prefs::cstr_bytes(&n.role.prefs().node_name);
    let k = n.pub_key().pub_key;
    let want = std::format!("Repeater-{:02X}{:02X}{:02X}{:02X}", k[0], k[1], k[2], k[3]);
    assert_eq!(core::str::from_utf8(name).unwrap(), want);
    let cfg = n.rig.radio.modem_cfg.expect("modem set at boot");
    assert_eq!((cfg.sf, cfg.cr), (7, 5));
    assert_eq!(n.rig.radio.tx_dbm, Some(22));
    let h = n.role.handler();
    assert_eq!(h.next_flood_advert, Some(47 * 3600 * 1000));
    assert_eq!(h.next_local_advert, None); // advert_interval 0
    assert_eq!(h.initial_advert_at, Some(10_000));
    // The earliest deadline is the poll or the first timer, never idle.
    assert!(n.role.next_deadline(0).is_some());
}

#[test]
fn boot_reports_prefs_and_surfaces_device_errors_only() {
    let (n, rep) = Node::boot_on(3, Store::new(), 0);
    assert_eq!(rep.prefs.source, crate::datastore::PrefsSource::Defaults);
    drop(n);
}

// ---------------------------------------------------------------------------------------------
// Adverts and forwarding
// ---------------------------------------------------------------------------------------------

#[test]
fn initial_zero_hop_advert_is_heard_as_a_neighbour() {
    let mut w = World::new(vec![Node::new(1), Node::new(2)]);
    w.link_both(0, 1);
    w.run(10_400);
    assert!(
        w.frames_from(0, 0).is_empty(),
        "nothing before the 10 s timer + 500 ms"
    );
    w.run(1_200);
    let f = w.frames_from(0, 0);
    assert!(!f.is_empty());
    let p = parse(&f[0].2);
    assert_eq!(p.payload_type(), PAYLOAD_TYPE_ADVERT);
    assert!(p.is_route_direct() && p.path_hash_count() == 0, "zero hop");
    assert!(f[0].0 >= 10_500, "10 s + the 500 ms send delay");
    let a = w.nodes[0].pub_key();
    let b = &w.nodes[1];
    assert!(
        b.role
            .handler()
            .neighbours()
            .iter()
            .any(|n| n.pub_key == a.pub_key && n.heard_timestamp == T0_RTC),
    );
    let out = console(&mut w, 1, "neighbors");
    let hex = std::format!(
        "{:02X}{:02X}{:02X}{:02X}:",
        a.pub_key[0],
        a.pub_key[1],
        a.pub_key[2],
        a.pub_key[3]
    );
    assert!(out.contains(&hex), "{out:?}");
}

#[test]
fn flood_is_forwarded_once_after_the_slot_draw() {
    let ext = LocalIdentity::from_seed(&[40; 32]);
    let mut w = World::new(vec![Node::new(1), Node::new(2)]);
    w.link_both(0, 1);
    let advert = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"ext");
    w.run(5);
    let t_in = w.t;
    w.inject(0, &advert);
    w.run(1_000);
    let fw = w.frames_from(0, t_in);
    assert_eq!(fw.len(), 1, "forwarded exactly once");
    let dt = fw[0].0 - t_in;
    // One to ten slots of 10 ms (the radio double names no slot width), plus the poll steps.
    assert!((10..=102).contains(&dt), "delay {dt} not in 10..=102");
    let p = parse(&fw[0].2);
    assert!(p.is_route_flood());
    assert_eq!(
        &p.path[..p.path_byte_len()],
        &[w.nodes[0].pub_key().pub_key[0]]
    );
    // B heard it and (as a repeater) forwards it too.
    // A hearing the duplicate from B does not forward again.
    w.run(2_000);
    assert_eq!(w.frames_from(0, t_in).len(), 1);
    // Heard with no hops, so the sender is a neighbour (a repeater advert).
    assert!(
        w.nodes[0]
            .role
            .handler()
            .neighbours()
            .iter()
            .any(|n| n.pub_key == ext.identity().pub_key)
    );
}

fn forwards(n: Box<Node>, frame: &[u8]) -> bool {
    let mut w = World::new(vec![n]);
    w.run(2);
    w.inject(0, frame);
    w.run(800);
    !w.frames_from(0, 2).is_empty()
}

#[test]
fn forwarding_rules() {
    let ext = LocalIdentity::from_seed(&[41; 32]);
    let flood = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"x");
    assert!(forwards(Node::new(1), &flood));

    // set repeat off
    let mut n = Node::new(1);
    n.role.zc.inner_mut().prefs.disable_fwd = 1;
    assert!(!forwards(n, &flood));

    // Eco of the low-battery mode: the setting still says on.
    let mut n = Node::new(1);
    n.role.zc.inner_mut().prefs.eco_on = 1;
    assert_eq!(n.role.prefs().disable_fwd, 0);
    assert!(!forwards(n, &flood));

    // advert hop limit (default flood_max_advert 8): 8 hops are refused, 7 pass.
    let eight = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[1, 2, 3, 4, 5, 6, 7, 8], b"x");
    let seven = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[1, 2, 3, 4, 5, 6, 7], b"x");
    assert!(!forwards(Node::new(1), &eight));
    assert!(forwards(Node::new(1), &seven));

    // loop detect (moderate): a 1-byte hash may appear once, not twice.
    let me = Node::new(1).pub_key().pub_key[0];
    let once = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[9, me], b"x");
    let twice = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[me, 9, me], b"x");
    assert!(forwards(Node::new(1), &once));
    assert!(!forwards(Node::new(1), &twice));
    let mut off = Node::new(1);
    off.role.zc.inner_mut().prefs.loop_detect = 0;
    assert!(forwards(off, &twice));

    // wildcard denies un-scoped floods: not forwarded.
    let mut deny = Node::new(1);
    deny.role.zc.inner_mut().regions.map.wildcard_mut().flags |= REGION_DENY;
    assert!(!forwards(deny, &flood));
}

const REGION_DENY: u8 = meshcore::region::REGION_DENY_FLOOD;

/// Injects each frame `gap` ms apart and returns which of them the node forwarded.
fn forwarded_each(w: &mut World, frames: &[Vec<u8>], gap: u32) -> Vec<bool> {
    frames
        .iter()
        .map(|f| {
            let t = w.t;
            w.inject(0, f);
            w.run(gap);
            !w.frames_from(0, t).is_empty()
        })
        .collect()
}

fn drop_stats(w: &World) -> FloodDropStats {
    w.nodes[0].role.handler().flood_filter.stats()
}

#[test]
fn hop_and_loop_drops_are_counted_and_the_filter_is_off_by_default() {
    let ext = LocalIdentity::from_seed(&[42; 32]);
    let me = Node::new(1).pub_key().pub_key[0];
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    let frames = [
        signed_advert_at(
            &ext,
            ROUTE_TYPE_FLOOD,
            &[1, 2, 3, 4, 5, 6, 7, 8],
            b"x",
            T0_RTC,
        ),
        signed_advert_at(&ext, ROUTE_TYPE_FLOOD, &[me, 9, me], b"x", T0_RTC + 1),
        signed_advert_at(&ext, ROUTE_TYPE_FLOOD, &[], b"x", T0_RTC + 4),
        signed_advert_at(&ext, ROUTE_TYPE_FLOOD, &[5], b"x", T0_RTC + 3),
    ];
    assert_eq!(
        forwarded_each(&mut w, &frames, 800),
        [false, false, true, true],
        "both filter rules off: an older advert from the same key still passes"
    );
    assert_eq!(
        drop_stats(&w),
        FloodDropStats {
            hops: 1,
            loops: 1,
            advert: 0,
            rate: 0
        }
    );
}

#[test]
fn advert_gap_holds_back_adverts_from_one_key() {
    let ext = LocalIdentity::from_seed(&[43; 32]);
    let mut n = Node::new(1);
    n.role.zc.inner_mut().prefs.flood_advert_gap = 1;
    let mut w = World::new(vec![n]);
    w.run(2);
    let at = |ts: u32| signed_advert_at(&ext, ROUTE_TYPE_FLOOD, &[], b"x", T0_RTC + ts);
    // First forwarded; a newer one 1 s later is inside the gap.
    assert_eq!(
        forwarded_each(&mut w, &[at(0), at(1)], 1_000),
        [true, false]
    );
    w.run(60_000);
    // After the gap one passes; inside the next gap even an older one does not.
    assert_eq!(
        forwarded_each(&mut w, &[at(5), at(3)], 1_000),
        [true, false]
    );
    w.run(60_000);
    // An older timestamp after the gap passes: the sender's clock may have stepped back.
    assert_eq!(forwarded_each(&mut w, &[at(2)], 1_000), [true]);
    let s = drop_stats(&w);
    assert_eq!((s.advert, s.rate), (2, 0));
}

#[test]
fn advert_far_ahead_of_a_trusted_clock_is_not_forwarded_or_booked() {
    use super::flood_filter::ADVERT_FUTURE_SLACK_SECS;
    let ext = LocalIdentity::from_seed(&[44; 32]);
    let (mut n, _) = Node::boot_epoch(1, configured_store(), 0, T0_RTC);
    n.role.zc.inner_mut().prefs.flood_advert_gap = 1;
    let mut w = World::new(vec![n]);
    w.run(2);
    let at = |ts: u32| signed_advert_at(&ext, ROUTE_TYPE_FLOOD, &[], b"x", ts);
    assert_eq!(
        forwarded_each(
            &mut w,
            &[
                at(u32::MAX),
                at(T0_RTC + ADVERT_FUTURE_SLACK_SECS + 60),
                at(T0_RTC + 1)
            ],
            1_000
        ),
        [false, false, true],
        "the forgeries were not booked, so the real advert passes at once"
    );
    assert_eq!(drop_stats(&w).advert, 2);
}

#[test]
fn flood_rate_limits_one_channel_and_clear_stats_resets_the_counters() {
    let mut n = Node::new(1);
    n.role.zc.inner_mut().prefs.flood_rate = 2;
    let mut w = World::new(vec![n]);
    w.run(2);
    let msg = |i: u8| {
        build(
            ROUTE_TYPE_FLOOD,
            PAYLOAD_TYPE_GRP_TXT,
            None,
            &[],
            &[0x11, i, 2, 3, 4, 5, 6, 7, 8],
        )
    };
    let other = build(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_TXT,
        None,
        &[],
        &[0x22, 1, 2, 3, 4, 5, 6, 7, 8],
    );
    let got = forwarded_each(&mut w, &[msg(1), msg(2), msg(3), other, msg(4)], 800);
    assert_eq!(got, [true, true, false, true, false]);
    assert_eq!(drop_stats(&w).rate, 2);
    // Direct packets are never rate limited.
    let direct = build(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_GRP_TXT,
        None,
        &[me_hash(&w)],
        &[0x11, 9, 2, 3],
    );
    assert_eq!(forwarded_each(&mut w, &[direct], 800), [true]);
    // A new window.
    w.run(60_000);
    assert_eq!(forwarded_each(&mut w, &[msg(5)], 800), [true]);

    let out = console(&mut w, 0, "get flood.drop.stats");
    assert!(
        out.ends_with("  -> > hops=0 loop=0 advert=0 rate=2\r\n"),
        "{out}"
    );
    let out = console(&mut w, 0, "get flood.retry.stats");
    assert!(
        out.ends_with("  -> > tracked=0 echoed=0 resent=0 rescued=0 skipped=0\r\n"),
        "{out}"
    );
    console(&mut w, 0, "clear stats");
    assert_eq!(drop_stats(&w), FloodDropStats::default());
}

fn me_hash(w: &World) -> u8 {
    w.nodes[0].pub_key().pub_key[0]
}

#[test]
fn transport_floods_follow_the_region_map() {
    let ext = LocalIdentity::from_seed(&[42; 32]);
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    // `region default #team` creates the region and makes it the default scope.
    let out = console(&mut w, 0, "region default #team");
    assert!(out.contains("default scope is now #team"), "{out:?}");
    assert!(!w.nodes[0].role.handler().default_scope().is_null());
    assert!(w.fx.iter().any(|f| f.1.save.contains(SaveMask::REGIONS)));

    let key = TransportKey::from_name(b"#team");
    let plain = parse(&signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"x"));
    let plain2 = parse(&signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"y"));
    let ok = build(
        ROUTE_TYPE_TRANSPORT_FLOOD,
        PAYLOAD_TYPE_ADVERT,
        Some([key.calc_packet_code(&plain2), 0]),
        &[],
        &plain2.payload[..usize::from(plain2.payload_len)],
    );
    let bad = build(
        ROUTE_TYPE_TRANSPORT_FLOOD,
        PAYLOAD_TYPE_ADVERT,
        Some([0x1234, 0]),
        &[],
        &plain.payload[..usize::from(plain.payload_len)],
    );
    let t = w.t;
    w.inject(0, &bad);
    w.run(800);
    assert!(
        w.frames_from(0, t).is_empty(),
        "unknown transport code is not forwarded"
    );
    w.inject(0, &ok);
    w.run(800);
    assert_eq!(w.frames_from(0, t).len(), 1, "a known region is forwarded");

    // The node's own flood advert carries the default scope's code.
    let t = w.t;
    let _ = console(&mut w, 0, "advert");
    w.run(2_500);
    let f = w.frames_from(0, t);
    assert_eq!(f.len(), 1, "{:?}", w.air.len());
    let p = parse(&f[0].2);
    assert_eq!(p.route_type(), ROUTE_TYPE_TRANSPORT_FLOOD);
    assert_eq!(p.transport_codes[0], key.calc_packet_code(&p));
}

// ---------------------------------------------------------------------------------------------
// Login, requests, remote CLI
// ---------------------------------------------------------------------------------------------

/// A reply without a delay of its own leaves within a few polls.
const AT_ONCE_MS: u32 = 20;

fn world_with_client() -> (World, Client) {
    (World::new(vec![Node::new(7)]), Client::new(50))
}

#[test]
fn login_admin_and_guest_and_wrong_password() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);

    // Wrong password: no reply, nothing in the ACL.
    let t = w.t;
    w.inject(0, &c.login(&rep, 100, b"nope", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(w.nodes[0].role.handler().acl().len(), 0);

    // Admin.
    let t = w.t;
    w.inject(0, &c.login(&rep, 101, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let (at, body) = &r[0];
    assert!(*at - t <= AT_ONCE_MS, "reply after {} ms", *at - t);
    assert_eq!(
        (body[4], body[5], body[6], body[7], body[12]),
        (0, 0, 1, PERM_ACL_ADMIN, 2)
    );
    assert!(
        w.fx.iter().any(|f| f.1.save.contains(SaveMask::ACL)),
        "an admin login flushes the ACL"
    );
    let acl = w.nodes[0].role.handler().acl();
    assert_eq!(acl.len(), 1);
    assert!(acl.get_client(&c.pubk()).unwrap().is_admin());

    // Replay of the same timestamp: no reply.
    let t = w.t;
    w.inject(0, &c.login(&rep, 101, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());

    // Guest: the default guest password is empty, which means open guest access.
    let g = Client::new(51);
    let t = w.t;
    w.inject(0, &g.login(&rep, 5, b"", ROUTE_TYPE_DIRECT));
    w.run(500);
    let r = replies_to(&w, 0, &g, t);
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].1[6], r[0].1[7]), (0, PERM_ACL_GUEST));
}

#[test]
fn empty_admin_password_never_grants_admin() {
    let (mut w, c) = world_with_client();
    w.nodes[0].role.zc.inner_mut().prefs.password = [0; 16];
    let rep = w.nodes[0].pub_key();
    w.run(2);
    let t = w.t;
    w.inject(0, &c.login(&rep, 1, b"", ROUTE_TYPE_DIRECT));
    w.run(500);
    // The open guest password (empty) still lets a guest in, but never as admin.
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].1[6], r[0].1[7]), (0, PERM_ACL_GUEST));
    assert!(
        !w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .unwrap()
            .is_admin()
    );
    // With both passwords empty, no password at all is an admin password either.
    let c2 = Client::new(61);
    w.nodes[0].role.zc.inner_mut().prefs.guest_password =
        [b'g', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let t = w.t;
    w.inject(0, &c2.login(&rep, 1, b"", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c2, t).is_empty());
}

#[test]
fn login_over_a_flood_gets_a_path_return() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    let t = w.t;
    // A flood that already crossed one repeater (hash 0x77).
    let mut f = c.login(&rep, 7, b"password", ROUTE_TYPE_FLOOD);
    f = {
        let p = parse(&f);
        build(
            ROUTE_TYPE_FLOOD,
            PAYLOAD_TYPE_ANON_REQ,
            None,
            &[0x77],
            &p.payload[..usize::from(p.payload_len)],
        )
    };
    w.inject(0, &f);
    w.run(600);
    let out: Vec<_> = w
        .frames_from(0, t)
        .into_iter()
        .filter(|a| World::type_of(&a.2) == PAYLOAD_TYPE_PATH)
        .collect();
    assert_eq!(out.len(), 1);
    let body = c.open(&rep, &out[0].2).expect("decrypts");
    assert_eq!(body[6], 1);
}

#[test]
fn failed_logins_over_the_limit_block_every_password_until_the_window_ends() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    let member = Client::new(61);
    admin_login(&mut w, 0, &member, 50);
    for i in 0..4u32 {
        w.inject(0, &c.login(&rep, 10 + i, b"bad", ROUTE_TYPE_DIRECT));
        w.run(5);
    }
    // 4 per 180 s spend the limit; nothing over it yet.
    assert_eq!(w.nodes[0].role.handler().login_rate_limited(), 0);
    // Now no password is compared, the right one included.
    let t = w.t;
    w.inject(0, &c.login(&rep, 100, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty(), "blocked");
    assert_eq!(w.nodes[0].role.handler().login_rate_limited(), 1);
    // A known client's blank re-login compares no password: it still gets in.
    let t = w.t;
    w.inject(0, &member.login(&rep, 60, b"", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &member, t).len(), 1);
    // After the 180 s window the right password works again.
    w.nodes[0].rig.rtc.0 += 181;
    let t = w.t;
    admin_login(&mut w, 0, &c, 101);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
}

#[test]
fn request_status_acl_and_replay() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);

    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x01]));
    w.run(500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let b = &r[0].1;
    assert_eq!(&b[..4], &200u32.to_le_bytes());
    assert_eq!(
        u16::from_le_bytes([b[4], b[5]]),
        4000,
        "battery from the board"
    );
    assert!(u32::from_le_bytes([b[24], b[25], b[26], b[27]]) <= 5); // sent_flood

    // Same timestamp again: replay, no reply.
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x01]));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());

    // Access list (admin only): one admin entry: 6 key bytes and the permissions.
    let t = w.t;
    w.inject(0, &c.req(&rep, 201, &[0x05, 0, 0]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(&b[4..10], &c.pubk()[..6]);
    assert_eq!(b[10], PERM_ACL_ADMIN);

    // Telemetry: voltage 4.00 V on channel 1 (LPP 116, 400 in 0.01 V).
    let t = w.t;
    w.inject(0, &c.req(&rep, 202, &[0x03, 0, 0, 0, 0]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(&b[4..8], &[1, LPP_VOLTAGE, 0x01, 0x90]);

    // Owner info: version, name, owner info.
    let t = w.t;
    w.inject(0, &c.req(&rep, 203, &[0x07]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert!(c_str(&b[4..]).starts_with(b"1.18.2-zephcore\nRepeater-"));
}

/// A long owner info is answered by a candidate wherever the final answers it, and the final's
/// reply is as ever.
#[test]
fn a_candidate_answers_an_owner_info_that_fits_the_finals_reply() {
    for (firmware_version, hops, len, shown) in crate::roles::server::owner::limits() {
        let cfg = BootCfg {
            firmware_version,
            ..cfg()
        };
        let node = Node::boot_cfg(7, configured_store(), 0, 0, &cfg).0;
        let mut w = World::new(vec![node]);
        let c = Client::new(10);
        w.run(2);
        admin_login(&mut w, 0, &c, 100);
        let (name, owner) = ("n".repeat(31), "o".repeat(len - 31));
        let prefs = &mut w.nodes[0].role.zc.inner_mut().prefs;
        set_cstr(&mut prefs.node_name, &name);
        set_cstr(&mut prefs.owner_info, &owner);
        let mut frame = c.req(&w.nodes[0].pub_key(), 200, &[0x07]);
        if let Some(hops) = hops {
            let p = parse(&frame);
            let (path, payload) = (vec![0x55; hops], &p.payload[..usize::from(p.payload_len)]);
            frame = build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_REQ, None, &path, payload);
        }
        let t = w.t;
        w.inject(0, &frame);
        w.run(800);
        let got: Vec<_> = replies_to(&w, 0, &c, t)
            .iter()
            .map(|r| std::string::String::from_utf8_lossy(c_str(&r.1[4..])).into_owned())
            .collect();
        let want = [crate::roles::server::owner::limited_answer(
            shown, hops, &name, &owner,
        )];
        assert_eq!(got, want, "{firmware_version}, hops {hops:?}, {len} bytes");
    }
}

const LPP_VOLTAGE: u8 = meshcore::lpp::LPP_VOLTAGE;

#[test]
fn req_then_cli_in_one_poll_is_not_a_replay() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.req(&rep, 600, &[0x01]));
    w.inject(0, &c.txt(&rep, 601, TXT_TYPE_CLI_DATA, "board"));
    w.run(3_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 2, "both the status reply and the CLI reply");
    // The window still blocks an older request.
    let t = w.t;
    w.inject(0, &c.req(&rep, 600, &[0x03, 0, 0, 0, 0]));
    w.run(1_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
}

/// A random source that returns the same bytes every time (`lo`, `hi`, then zeros).
struct Stuck(u16);
impl Rng for Stuck {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        d.fill(0);
        d[..2].copy_from_slice(&self.0.to_le_bytes());
    }
}
impl CryptoRng for Stuck {}

/// A stuck source whose one key starts with a reserved hash byte.
fn stuck_source() -> Stuck {
    let v = (0..=u16::MAX)
        .find(|&v| {
            let mut s = [0u8; 32];
            s[..2].copy_from_slice(&v.to_le_bytes());
            matches!(LocalIdentity::from_seed(&s).identity().pub_key[0], 0 | 0xFF)
        })
        .expect("some 16-bit seed gives a reserved first byte");
    Stuck(v)
}

#[test]
fn identity_generation_gives_up_after_100_attempts() {
    let mut tries = 0;
    let r = generate_with(
        &mut stuck_source(),
        &mut LocalIdentity::generate,
        &mut tries,
    );
    assert!(r.is_none());
    assert_eq!(tries, 100);
    // A working source stops at the first usable key.
    let mut tries = 0;
    assert!(
        generate_with(
            &mut TestCrypto(XorShiftRng(1)),
            &mut LocalIdentity::generate,
            &mut tries
        )
        .is_some()
    );
    assert!((1..100).contains(&tries));
}

#[test]
fn boot_fails_when_the_random_source_is_stuck() {
    let mut rig = Rig::new();
    let mut store = Store::new();
    let mut sys = rig.sys();
    let r = block_on(RepeaterRole::<Rd>::boot(
        QueueRadio::new(),
        &mut store,
        &cfg(),
        &mut sys,
        &mut stuck_source(),
    ));
    assert_eq!(r.err(), Some(crate::storage::StoreError::Io));
}

#[test]
fn guest_may_query_status_but_not_the_acl_or_the_cli() {
    let (mut w, _c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    let g = Client::new(60);
    w.run(2);
    w.inject(0, &g.login(&rep, 1, b"", ROUTE_TYPE_DIRECT));
    w.run(400);
    let t = w.t;
    w.inject(0, &g.req(&rep, 2, &[0x01]));
    w.run(500);
    assert_eq!(
        replies_to(&w, 0, &g, t).len(),
        1,
        "status is open to a guest"
    );
    let t = w.t;
    w.inject(0, &g.req(&rep, 3, &[0x05, 0, 0]));
    w.run(500);
    assert!(
        replies_to(&w, 0, &g, t).is_empty(),
        "no ACL listing for a guest"
    );
    let t = w.t;
    w.inject(0, &g.txt(&rep, 4, 1, "ver"));
    w.run(1_000);
    assert!(replies_to(&w, 0, &g, t).is_empty(), "no CLI for a guest");
}

#[test]
fn remote_cli_round_trip_after_the_poll() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.txt(&rep, 300, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let (at, d) = &r[0];
    // No path is known, so the reply floods.
    assert!(
        (FLOOD_REPLY_DELAY_MS..=FLOOD_REPLY_DELAY_MS + AT_ONCE_MS).contains(&(*at - t)),
        "after {} ms",
        *at - t
    );
    assert_eq!(d[4], TXT_TYPE_CLI_DATA << 2);
    assert_eq!(c_str(&d[5..]), b"1.18.2-zephcore (Build: 2026 Nov 24)");
    assert_ne!(
        &d[..4],
        &300u32.to_le_bytes(),
        "reply timestamp differs from the request's"
    );

    // A retry (same timestamp) is not run again.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 300, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());

    // An older timestamp is a replay.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 299, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());

    // Legacy plain text also gets an ACK, and the reply behind it.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 301, TXT_TYPE_PLAIN, "board"));
    w.run(1_000);
    let types = |w: &World, t| -> Vec<u8> {
        w.frames_from(0, t)
            .iter()
            .map(|a| World::type_of(&a.2))
            .collect()
    };
    assert_eq!(types(&w, t), [PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_TXT_MSG]);
    assert_eq!(
        c_str(&replies_to(&w, 0, &c, t)[0].1[5..]),
        b"Seeed Xiao nRF52840"
    );
}

/// A CLI reply waits when the command came in by flood or when the reply floods: the neighbours are
/// then forwarding a packet. Only a direct reply to a direct command goes at once.
#[test]
fn a_cli_reply_waits_when_the_command_or_the_reply_floods() {
    for (route, path_known) in [
        (ROUTE_TYPE_FLOOD, true),
        (ROUTE_TYPE_FLOOD, false),
        (ROUTE_TYPE_DIRECT, false),
        (ROUTE_TYPE_DIRECT, true),
    ] {
        let (mut w, c) = world_with_client();
        let rep = w.nodes[0].pub_key();
        w.run(2);
        admin_login(&mut w, 0, &c, 100);
        if path_known {
            w.inject(0, &c.path(&rep));
            w.run(100);
        }
        let t = w.t;
        w.inject(0, &c.txt_via(&rep, 300, TXT_TYPE_CLI_DATA, "board", route));
        w.run(1_000);
        let sent = w.frames_from(0, t);
        assert_eq!(sent.len(), 1);
        assert_eq!(parse(&sent[0].2).is_route_direct(), path_known);
        let wait = if route == ROUTE_TYPE_DIRECT && path_known {
            0
        } else {
            FLOOD_REPLY_DELAY_MS
        };
        let after = sent[0].0 - t;
        assert!(
            (wait..=wait + AT_ONCE_MS).contains(&after),
            "route {route}, path known {path_known}: after {after} ms"
        );
    }
}

/// The usual case of an app that floods its command to a repeater that knows the way back: both the
/// ACK and the reply go direct, the ACK at once and the reply after the wait.
#[test]
fn a_flooded_command_gets_its_direct_ack_at_once_and_its_direct_reply_later() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    w.inject(0, &c.path(&rep));
    w.run(100);
    let t = w.t;
    w.inject(
        0,
        &c.txt_via(&rep, 301, TXT_TYPE_PLAIN, "board", ROUTE_TYPE_FLOOD),
    );
    w.run(1_000);
    let sent = w.frames_from(0, t);
    let types: Vec<u8> = sent.iter().map(|a| World::type_of(&a.2)).collect();
    assert_eq!(types, [PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_TXT_MSG]);
    assert!(sent.iter().all(|a| parse(&a.2).is_route_direct()));
    assert!(sent[0].0 - t <= AT_ONCE_MS);
    assert!(
        (FLOOD_REPLY_DELAY_MS..=FLOOD_REPLY_DELAY_MS + AT_ONCE_MS).contains(&(sent[1].0 - t)),
        "after {} ms",
        sent[1].0 - t
    );
}

/// The wait of a flooded CLI reply is one of its packet in the queue: what is queued after it goes out
/// before it.
#[test]
fn a_waiting_cli_reply_holds_up_no_other_traffic() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.txt(&rep, 300, TXT_TYPE_CLI_DATA, "ver"));
    w.run(100);
    assert!(w.frames_from(0, t).is_empty());
    let g = Client::new(51);
    let t_login = w.t;
    w.inject(0, &g.login(&rep, 5, b"", ROUTE_TYPE_DIRECT));
    w.run(1_000);
    let login = replies_to(&w, 0, &g, t);
    let reply = replies_to(&w, 0, &c, t);
    assert_eq!((login.len(), reply.len()), (1, 1));
    assert!(login[0].0 - t_login <= AT_ONCE_MS);
    assert!(reply[0].0 - t >= FLOOD_REPLY_DELAY_MS);
}

/// A path to the client learnt between the ACK and the reply does not change the reply's route: as a
/// direct packet it would overtake the flood ACK.
#[test]
fn a_path_learnt_after_the_ack_does_not_move_the_reply_ahead_of_it() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let known = |w: &World| {
        let acl = w.nodes[0].role.handler().acl();
        acl.get_client(&c.pubk()).unwrap().out_path_len != meshcore::chat::OUT_PATH_UNKNOWN
    };
    assert!(!known(&w));
    let t = w.t;
    // Both are read in one poll, before the command runs.
    w.inject(0, &c.txt(&rep, 301, TXT_TYPE_PLAIN, "board"));
    let path = c.datagram(
        &rep,
        PAYLOAD_TYPE_PATH,
        &[1, 0x33, 0xFF, 0],
        ROUTE_TYPE_DIRECT,
    );
    w.inject(0, &path);
    w.run(1_000);
    assert!(known(&w));
    let sent = w.frames_from(0, t);
    let types: Vec<u8> = sent.iter().map(|a| World::type_of(&a.2)).collect();
    assert_eq!(types, [PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_TXT_MSG]);
    assert!(sent.iter().all(|a| parse(&a.2).is_route_flood()));
    // The neighbours forward the ACK: it goes at once, and the reply waits for them.
    assert!(sent[0].0 - t <= AT_ONCE_MS);
    assert!(
        (FLOOD_REPLY_DELAY_MS..=FLOOD_REPLY_DELAY_MS + AT_ONCE_MS).contains(&(sent[1].0 - t)),
        "after {} ms",
        sent[1].0 - t
    );
    // The next command's ACK and reply go by the path, which needs no wait.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 302, TXT_TYPE_PLAIN, "board"));
    w.run(1_000);
    let sent = w.frames_from(0, t);
    let types: Vec<u8> = sent.iter().map(|a| World::type_of(&a.2)).collect();
    assert_eq!(types, [PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_TXT_MSG]);
    assert!(sent.iter().all(|a| parse(&a.2).is_route_direct()));
    assert!(sent.iter().all(|a| a.0 - t <= 2 * AT_ONCE_MS));
}

#[test]
fn remote_cli_never_runs_local_only_commands_even_with_timestamp_zero() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    for (ts, cmd) in [
        (0u32, "get prv.key"),
        (5, "get prv.key"),
        (6, "get acl"),
        (7, "erase"),
    ] {
        let t = w.t;
        w.inject(0, &c.txt(&rep, ts, TXT_TYPE_CLI_DATA, cmd));
        w.run(1_000);
        for (_, d) in replies_to(&w, 0, &c, t) {
            let text = c_str(&d[5..]);
            assert!(text.len() < 64, "{cmd}: {:?}", core::str::from_utf8(text));
        }
    }
    assert!(w.fx.iter().all(|f| !f.1.factory_reset), "no remote erase");
}

#[test]
fn remote_cli_queue_holds_four() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    // Client clock ahead of the node's, so no command is at or before a reply's timestamp.
    let base = T0_RTC + 10_000;
    for i in 0..6u32 {
        let f = c.txt(&rep, base + i, TXT_TYPE_CLI_DATA, "board");
        w.inject(0, &f);
    }
    w.run(2_000);
    assert_eq!(replies_to(&w, 0, &c, t).len(), JOB_QUEUE_DEPTH);
    // The two dropped ones did not advance the replay window: a resend with other text works
    // (the identical packet is in the seen table).
    let t = w.t;
    w.inject(0, &c.txt(&rep, base + 4, TXT_TYPE_CLI_DATA, "ver"));
    w.run(8_000);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
}

#[test]
fn setperm_remote_and_local_checks_the_key() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let other = Client::new(70);
    let hex: std::string::String = other
        .pubk()
        .iter()
        .map(|b| std::format!("{b:02x}"))
        .collect();

    let t = w.t;
    w.inject(
        0,
        &c.txt(
            &rep,
            500,
            TXT_TYPE_CLI_DATA,
            &std::format!("setperm {hex} 2"),
        ),
    );
    w.run(1_200);
    let d = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(c_str(&d[5..]), b"OK");
    assert!(w.fx.iter().any(|f| f.1.save.contains(SaveMask::ACL)));
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&other.pubk())
        .unwrap();
    assert_eq!(e.permissions, 2);

    // A key that is not a curve point is refused.
    let bad = (0u8..=255)
        .map(|b| {
            let mut k = [0u8; 32];
            k[0] = b;
            k[31] = 0x02;
            k
        })
        .find(|k| {
            LocalIdentity::from_seed(&[1; 32])
                .shared_secret(k)
                .is_none()
        })
        .expect("an off-curve key");
    let hex: std::string::String = bad.iter().map(|b| std::format!("{b:02x}")).collect();
    let out = console(&mut w, 0, &std::format!("setperm {hex} 2"));
    assert!(out.contains("Err - invalid params"), "{out:?}");
    assert!(w.nodes[0].role.handler().acl().get_client(&bad).is_none());

    // Local app format: perms first; guest permissions delete the entry.
    let hex: std::string::String = other
        .pubk()
        .iter()
        .map(|b| std::format!("{b:02x}"))
        .collect();
    let out = console(&mut w, 0, &std::format!("setperm 0 {hex}"));
    assert!(out.contains("-> OK"), "{out:?}");
    assert!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&other.pubk())
            .is_none()
    );
}

// ---------------------------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------------------------

fn drive(node: Box<Node>, ev: u32) -> (Box<Driver<RepeaterRole<Rd>>>, Box<Rig>, Store, Step) {
    let Node {
        role,
        rig,
        mut store,
    } = *node;
    let mut rig = Box::new(rig);
    let mut d = Box::new(Driver::new(role));
    rig.clock.set(ev);
    let step = {
        let mut sys = rig.sys();
        d.step(MeshEvent::TIMER, &mut sys)
    };
    let _ = &mut store;
    (d, rig, store, step)
}

#[test]
fn acl_and_regions_survive_a_reboot_from_storage() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let _ = console(&mut w, 0, "region default #team");
    let key = w.nodes[0].pub_key();

    // Save what the role asked for, as the platform does.
    let mut node = w.nodes.pop().unwrap();
    let fx_save = w.fx.iter().fold(SaveMask::NONE, |m, f| m | f.1.save);
    assert!(fx_save.contains(SaveMask::ACL | SaveMask::REGIONS));
    let step = Step {
        save: fx_save,
        ..Step::default()
    };
    let rep = block_on(perform(&mut node.role, &step, &mut node.store));
    assert_eq!(rep.save, Ok(()));

    // "Halt": rebuild from the storage alone.
    let store = core::mem::take(&mut node.store);
    let (n2, boot) = Node::boot_on(1234, store, 0);
    assert_eq!(boot.identity, IdentitySource::Loaded);
    assert_eq!(n2.pub_key(), key);
    let acl = n2.role.handler().acl();
    assert_eq!(acl.len(), 1);
    let e = acl.get_client(&c.pubk()).unwrap();
    assert!(e.is_admin());
    assert_ne!(e.shared_secret, [0; 32], "secret recomputed on load");
    assert_eq!(
        e.last_timestamp, 100,
        "the replay window comes back from the sidecar"
    );
    assert!(!n2.role.handler().default_scope().is_null());

    // The restored admin can run a request without logging in again.
    let mut w2 = World::new(vec![n2]);
    w2.run(2);
    let t = w2.t;
    w2.inject(0, &c.req(&key, 101, &[0x01]));
    w2.run(500);
    assert_eq!(replies_to(&w2, 0, &c, t).len(), 1);
}

#[test]
fn driver_halt_and_set_prv_key_persists_on_identity_mask() {
    let mut w = World::new(vec![Node::new(9)]);
    w.run(2);
    let old = w.nodes[0].pub_key();
    // A valid new key: `set prv.key <128 hex>` takes the 64-byte private key.
    let new_id = LocalIdentity::from_seed(&[77; 32]);
    let exp = new_id.export();
    let hex: std::string::String = exp[..64].iter().map(|b| std::format!("{b:02x}")).collect();
    let out = console(&mut w, 0, &std::format!("set prv.key {hex}"));
    assert!(out.contains("-> OK"), "{out:?}");
    assert!(w.fx.iter().any(|f| f.1.save.contains(SaveMask::IDENTITY)));
    // The running identity does not change until the reboot.
    assert_eq!(w.nodes[0].pub_key(), old);

    let mut node = w.nodes.pop().unwrap();
    let step = Step {
        save: SaveMask::IDENTITY,
        ..Step::default()
    };
    assert_eq!(
        block_on(perform(&mut node.role, &step, &mut node.store)).save,
        Ok(())
    );
    let store = core::mem::take(&mut node.store);
    assert!(
        node.role.handler().staged_identity.is_none(),
        "staged key wiped once saved"
    );
    let (n2, _) = Node::boot_on(5, store, 0);
    assert_eq!(n2.pub_key(), *new_id.identity());
}

#[test]
fn reboot_request_goes_to_the_driver_with_the_delay() {
    let mut n = Node::new(3);
    n.rig.console.push_input(b"reboot\r");
    let (mut d, mut rig, _store, step) = drive(n, 5);
    assert_eq!(step.halt, None);
    assert!(d.next_wake(5).is_some());
    rig.clock.set(5 + crate::role::REBOOT_DELAY_MS);
    let step = {
        let mut sys = rig.sys();
        d.step(MeshEvent::TIMER, &mut sys)
    };
    assert!(matches!(step.halt, Some(crate::role::Halt::Reboot(_))));
}

/// How a command arrives, and whether a path to the client is known, when the reply has to wait: a
/// flooded command with a direct reply, both flooded, and a direct command with a flooded reply.
const WAITING_REPLIES: [(u8, bool); 3] = [
    (ROUTE_TYPE_FLOOD, true),
    (ROUTE_TYPE_FLOOD, false),
    (ROUTE_TYPE_DIRECT, false),
];

/// A reply to a remote command must start at least this long before the halt or the radio
/// change that the command asked for. The tests see when a transmission starts, not its airtime: on
/// a very slow preset the reply can take longer than this.
const REPLY_START_MARGIN_MS: u32 = 1_000;

/// A reply that waits [`FLOOD_REPLY_DELAY_MS`] still starts well before the reboot it announces.
#[test]
fn a_waiting_reply_to_a_remote_reboot_starts_well_before_the_halt() {
    for (route, path_known) in WAITING_REPLIES {
        let (mut w, c) = world_with_client();
        let rep = w.nodes[0].pub_key();
        w.run(2);
        admin_login(&mut w, 0, &c, 100);
        if path_known {
            w.inject(0, &c.path(&rep));
            w.run(100);
        }
        let t = w.t;
        w.inject(0, &c.txt_via(&rep, 300, TXT_TYPE_CLI_DATA, "reboot", route));

        // From here the driver runs the node, as on a board: it decides when to halt.
        let Node { role, mut rig, .. } = *w.nodes.remove(0);
        let mut d = Driver::new(role);
        let mut sent: Vec<(u32, Vec<u8>)> = Vec::new();
        let halted_at = (t + 1..t + 10_000).find(|&now| {
            rig.clock.set(now);
            let step = {
                let mut sys = rig.sys();
                d.step(MeshEvent::TIMER, &mut sys)
            };
            // A frame that starts in the very step that halts would be cut off, so it does not count.
            if step.halt.is_none() {
                while let Some(f) = d.role_mut().mesh_mut().radio().tx_log.pop_front() {
                    sent.push((now, f.to_vec()));
                }
            }
            step.halt.is_some()
        });
        let halted_at = halted_at.expect("the node halts");
        assert!(halted_at - t >= crate::role::REBOOT_DELAY_MS);

        assert_eq!(sent.len(), 1, "only the reply");
        let (at, frame) = &sent[0];
        assert_eq!(parse(frame).is_route_direct(), path_known);
        let plain = c.open(&rep, frame).expect("a reply to the client");
        assert_eq!(c_str(&plain[5..]), b"OK - rebooting");
        assert!(at - t >= FLOOD_REPLY_DELAY_MS, "after {} ms", at - t);
        assert!(
            halted_at >= at + REPLY_START_MARGIN_MS,
            "started at {at}, halted at {halted_at}"
        );
    }
}

#[test]
fn persist_reports_failed_stores_and_keeps_going() {
    use crate::storage::StoreError;
    let mut n = Node::new(3);
    // Full storage: 1 file slot only.
    let mut tiny = RamStorage::<1, 64>::new();
    let r = block_on(Persist::save(
        &mut n.role,
        SaveMask::PREFS | SaveMask::ACL | SaveMask::BONDS,
        &mut tiny,
    ));
    let e = r.expect_err("prefs do not fit in 64 bytes");
    assert!(e.failed.contains(SaveMask::PREFS));
    assert!(!e.failed.contains(SaveMask::BONDS));
    assert_eq!(e.error, StoreError::NoSpace);
}

// ---------------------------------------------------------------------------------------------
// CLI host and console
// ---------------------------------------------------------------------------------------------

#[test]
fn console_echoes_and_prints_the_arrow_reply() {
    let mut w = World::new(vec![Node::new(3)]);
    w.run(2);
    // Boot warned that the admin password is still the default (and did not print it).
    assert_eq!(
        w.nodes[0].rig.console.output_str(),
        "WARNING: the admin password is the default; change it with: password <new>\r\n"
    );
    w.nodes[0].rig.console.output.clear();
    w.nodes[0].rig.console.push_input(b"ver\r");
    w.run(2);
    assert_eq!(
        w.nodes[0].rig.console.output_str(),
        "ver\r\n  -> 1.18.2-zephcore (Build: 2026 Nov 24)\r\n"
    );
}

#[test]
fn clock_set_moves_the_rtc_and_prefs_changes_ask_for_a_save() {
    let mut w = World::new(vec![Node::new(3)]);
    w.run(2);
    let out = console(&mut w, 0, "time 1800000000");
    assert!(out.contains("-> OK"), "{out:?}");
    assert_eq!(w.nodes[0].rig.rtc.0, 1_800_000_000);
    let _ = console(&mut w, 0, "set name Hill");
    assert!(w.fx.iter().any(|f| f.1.save.contains(SaveMask::PREFS)));
    assert_eq!(
        crate::prefs::cstr_bytes(&w.nodes[0].role.prefs().node_name),
        b"Hill"
    );
}

#[test]
fn advert_command_sends_a_flood_advert_and_get_acl_prints_to_the_console() {
    let mut w = World::new(vec![Node::new(3)]);
    w.run(2);
    let t = w.t;
    let _ = console(&mut w, 0, "advert.zerohop");
    w.run(2_500);
    let f = w.frames_from(0, t);
    assert_eq!(f.len(), 1);
    assert!(parse(&f[0].2).is_route_direct());
    let c = Client::new(80);
    admin_login(&mut w, 0, &c, 100);
    let out = console(&mut w, 0, "get acl");
    assert!(out.contains("ACL:\r\n03 "), "{out:?}");
}

#[test]
fn discover_neighbors_sends_a_control_request_and_collects_answers() {
    let mut w = World::new(vec![Node::new(1), Node::new(2)]);
    w.link_both(0, 1);
    w.run(2);
    // A neighbour table entry is only made from the answer, so the table starts empty.
    assert!(
        w.nodes[0]
            .role
            .handler()
            .neighbours()
            .iter()
            .all(|n| n.heard_timestamp == 0)
    );
    let out = console(&mut w, 0, "discover.neighbors");
    assert!(out.contains("OK - Discover sent"), "{out:?}");
    w.run(2_000);
    let b = w.nodes[1].pub_key();
    assert!(
        w.nodes[0]
            .role
            .handler()
            .neighbours()
            .iter()
            .any(|n| n.pub_key == b.pub_key),
        "answered with the widened random delay"
    );
}

/// A node that does not repeat, by its setting or in eco, does not answer a discovery.
#[test]
fn a_node_that_does_not_repeat_is_not_discovered() {
    for (disable_fwd, eco) in [(1, 0), (0, 1)] {
        let mut w = World::new(vec![Node::new(1), Node::new(2)]);
        w.link_both(0, 1);
        w.nodes[1].role.zc.inner_mut().prefs.disable_fwd = disable_fwd;
        w.nodes[1].role.zc.inner_mut().prefs.eco_on = eco;
        w.run(2);
        console(&mut w, 0, "discover.neighbors");
        w.run(2_000);
        assert!(w.frames_from(1, 2).is_empty(), "{disable_fwd} {eco}");
    }
}

/// `get repeat` shows the setting; what the node tells others (the features byte) is what it does.
#[test]
fn eco_shows_in_the_features_and_not_in_the_setting() {
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    assert!(!w.nodes[0].role.handler().repeat_off());
    console(&mut w, 0, "set eco on");
    assert!(w.nodes[0].role.handler().repeat_off());
    assert!(console(&mut w, 0, "get repeat").contains("> on"));
    console(&mut w, 0, "set eco off");
    assert!(!w.nodes[0].role.handler().repeat_off());
    console(&mut w, 0, "set repeat off");
    assert!(w.nodes[0].role.handler().repeat_off());
}

#[test]
fn tempradio_applies_after_two_seconds_and_reverts() {
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    let before = w.nodes[0].rig.radio.modem_sets;
    let out = console(&mut w, 0, "tempradio 869.525,250,11,5,1");
    assert!(out.contains("-> OK"), "{out:?}");
    w.run(1_900);
    assert_eq!(w.nodes[0].rig.radio.modem_sets, before);
    w.run(200);
    assert_eq!(w.nodes[0].rig.radio.modem_sets, before + 1);
    assert_eq!(w.nodes[0].rig.radio.modem_cfg.unwrap().sf, 11);
    w.run(60_000);
    assert_eq!(w.nodes[0].rig.radio.modem_sets, before + 2);
    assert_eq!(w.nodes[0].rig.radio.modem_cfg.unwrap().sf, 7);
}

/// The client listens on the old settings, so a reply that waits [`FLOOD_REPLY_DELAY_MS`] must start
/// well before the radio changes.
#[test]
fn a_waiting_reply_to_a_remote_tempradio_starts_well_before_the_radio_changes() {
    for (route, path_known) in WAITING_REPLIES {
        let (mut w, c) = world_with_client();
        let rep = w.nodes[0].pub_key();
        w.run(2);
        admin_login(&mut w, 0, &c, 100);
        if path_known {
            w.inject(0, &c.path(&rep));
            w.run(100);
        }
        let before = w.nodes[0].rig.radio.modem_sets;
        let t = w.t;
        let line = "tempradio 869.525,250,11,5,1";
        w.inject(0, &c.txt_via(&rep, 300, TXT_TYPE_CLI_DATA, line, route));
        let mut changed_at = None;
        while changed_at.is_none() && w.t - t < 10_000 {
            w.run(1);
            if w.nodes[0].rig.radio.modem_sets != before {
                changed_at = Some(w.t);
            }
        }
        let changed_at = changed_at.expect("the radio settings change");
        assert_eq!(w.nodes[0].rig.radio.modem_cfg.unwrap().sf, 11);

        let frames = w.frames_from(0, t);
        assert_eq!(frames.len(), 1, "only the reply");
        assert_eq!(parse(&frames[0].2).is_route_direct(), path_known);
        let (at, plain) = &replies_to(&w, 0, &c, t)[0];
        assert!(c_str(&plain[5..]).starts_with(b"OK"));
        assert!(at - t >= FLOOD_REPLY_DELAY_MS, "after {} ms", at - t);
        assert!(
            changed_at >= at + REPLY_START_MARGIN_MS,
            "started at {at}, changed at {changed_at}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Policy: duty cycle and LBT
// ---------------------------------------------------------------------------------------------

#[test]
fn duty_cycle_follows_prefs_immediately() {
    use meshcore::dispatcher::{AdminExempt, DutyCycle};
    use meshcore::mesh::MeshHandler;
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    let pct = |w: &World| match w.nodes[0].role.policy().duty_cycle() {
        DutyCycle::Percent { pct, admin_exempt } => {
            assert_eq!(admin_exempt, AdminExempt::Local);
            pct
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(pct(&w), 10); // airtime factor 9
    let _ = console(&mut w, 0, "set af 1");
    assert_eq!(pct(&w), 50);
    assert_eq!(w.nodes[0].role.policy().duty_cycle_window_ms(), 3_600_000);
}

#[test]
fn lbt_refusal_requeues_and_the_frame_goes_out() {
    let ext = LocalIdentity::from_seed(&[43; 32]);
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    w.nodes[0].radio().lbt_refuse = 2;
    let t = w.t;
    w.inject(0, &signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"x"));
    w.run(5_000);
    assert_eq!(
        w.frames_from(0, t).len(),
        1,
        "requeued after each refusal, then sent"
    );
}

/// On a spent duty budget, requests and responses this node only repeats wait like everything
/// else, and do not let anything else out. Its own answer to the admin still goes.
#[test]
fn forwarded_admin_packets_do_not_lift_the_duty_limit() {
    let a = Client::new(51);
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].role.zc.inner_mut().prefs.airtime_factor = 99.0; // 1 %
    w.run(2);
    admin_login(&mut w, 0, &a, 100);
    w.run(12_000); // the boot advert is out

    // Spend the hour's 36 s, one 50 ms frame at a time, down to nothing. The gate opens at 25 ms.
    let budget = |w: &World| w.nodes[0].role.mesh().stats().tx_budget_ms;
    for _ in 0..10_000 {
        if budget(&w) == 0 {
            break;
        }
        if budget(&w) >= 25 {
            let n = &mut w.nodes[0];
            let mut sys = n.rig.sys();
            let role = &mut n.role;
            role.mesh.with_ctx(&mut role.zc, &mut sys.env, |_, ctx| {
                let h = ctx.create_raw_data(&[1, 2, 3, 4]).expect("free packet");
                ctx.send_zero_hop(h, None, 0);
            });
        }
        w.tick();
    }
    assert_eq!(budget(&w), 0);

    let t = w.t + 1;
    w.inject(0, &group_flood(1));
    for ty in [PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE] {
        let far = [
            0x11, 0x22, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, ty,
        ];
        w.inject(0, &build(ROUTE_TYPE_FLOOD, ty, None, &[], &far));
    }
    w.run(500);
    assert_eq!(
        w.nodes[0].role.mesh().dispatcher().pool().outbound_total(),
        3
    );
    assert_eq!(w.frames_from(0, t).len(), 0, "the limit holds");

    let rep = w.nodes[0].pub_key();
    w.inject(0, &a.req(&rep, 200, &[0x01]));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &a, t).len(), 1);
    assert_eq!(w.frames_from(0, t).len(), 1, "the answer, and only it");
    // The forwards go out as the budget comes back: 25 ms of it takes 2.5 s at 1 %.
    w.run(20_000);
    assert_eq!(w.frames_from(0, t).len(), 4);
}

/// The longest wait for airtime a forward can meet: a 1 % limit, and full packets of 29 s (SF12 at
/// 62.5 kHz). It is held for 24 minutes and still sent, as ZephCore does.
#[test]
fn a_forward_outlives_the_longest_wait_for_airtime() {
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].role.zc.inner_mut().prefs.airtime_factor = 99.0; // 1 %: 36 s an hour
    w.run(12_000); // the boot advert is out
    w.nodes[0].radio().airtime_ms = 29_000;
    let queued = |w: &World| w.nodes[0].role.mesh().dispatcher().pool().outbound_total();
    let budget = |w: &World| w.nodes[0].role.mesh().stats().tx_budget_ms;
    let second = |w: &mut World| {
        w.t += 999;
        w.tick();
    };

    // Two packets of its own spend the budget: the second goes out at half a packet's airtime.
    {
        let n = &mut w.nodes[0];
        let mut sys = n.rig.sys();
        let role = &mut n.role;
        role.mesh.with_ctx(&mut role.zc, &mut sys.env, |_, ctx| {
            for n in 0..2 {
                let h = ctx.create_raw_data(&[n, 2, 3, 4]).expect("free packet");
                ctx.send_zero_hop(h, None, 0);
            }
        });
    }
    for _ in 0..30 * 60 {
        if queued(&w) == 0 && budget(&w) == 0 {
            break;
        }
        second(&mut w);
    }
    assert_eq!((queued(&w), budget(&w)), (0, 0));

    let t = w.t + 1;
    w.inject(0, &group_flood(1));
    for _ in 0..24 * 60 {
        second(&mut w);
    }
    assert_eq!(w.frames_from(0, t).len(), 0, "no airtime yet");
    assert_eq!(queued(&w), 1, "still waiting for it");
    for _ in 0..60 {
        second(&mut w);
    }
    assert_eq!(w.frames_from(0, t).len(), 1, "sent once there is");
}

/// A channel message from someone else, told apart by `n`.
fn group_flood(n: u8) -> Vec<u8> {
    build(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_GRP_TXT,
        None,
        &[],
        &[0x5A, n, 1, 2, 3, 4, 5, 6],
    )
}

/// Someone keeps the channel busy while flood after flood comes in to be forwarded. The queue
/// fills, but the admin's requests are still heard and answered, and what has waited more than 30
/// minutes is not sent any more.
#[test]
fn a_busy_channel_does_not_shut_the_admin_out() {
    let a = Client::new(50);
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    admin_login(&mut w, 0, &a, 100);
    w.run(12_000); // the boot advert is out
    let queued = |w: &World| w.nodes[0].role.mesh().dispatcher().pool().outbound_total();
    assert_eq!(queued(&w), 0);

    w.nodes[0].radio().receiving = true;
    for n in 0..60 {
        w.inject(0, &group_flood(n));
        w.run(1_000);
    }
    assert_eq!(queued(&w), 24, "forwards stop short of the reserve");
    let rep = w.nodes[0].pub_key();
    w.inject(0, &a.req(&rep, 200, &[0x01]));
    w.inject(0, &a.txt(&rep, 201, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert_eq!(queued(&w), 26, "both were heard and answered");

    // The channel clears for a while: the answers go out.
    let t = w.t;
    w.nodes[0].radio().receiving = false;
    w.run(5_000);
    let got = replies_to(&w, 0, &a, t);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(queued(&w), 0);

    // Busy again. The answer to a request made now outlives every forward.
    w.nodes[0].radio().receiving = true;
    for n in 100..110 {
        w.inject(0, &group_flood(n));
        w.run(100);
    }
    w.inject(0, &a.req(&rep, 300, &[0x01]));
    w.run(1_000);
    assert_eq!(queued(&w), 11);
    for _ in 0..31 {
        w.t += 60_000;
        w.run(1_000);
    }
    assert_eq!(queued(&w), 1, "only the node's own packet is left");
    let t = w.t;
    w.nodes[0].radio().receiving = false;
    w.run(2_000);
    assert_eq!(replies_to(&w, 0, &a, t).len(), 1);
    assert_eq!(w.frames_from(0, t).len(), 1, "nothing stale is forwarded");
}

// ---------------------------------------------------------------------------------------------
// Catalog ports
// ---------------------------------------------------------------------------------------------

/// UNIT-POLICY-001.
#[test]
fn unit_policy_001_reply_routes_and_scopes() {
    use ReplyRoute::*;
    use ScopeChoice as S;
    let routes = [
        Flood,
        DirectOutPath,
        DirectSupplied,
        DirectSupplied,
        PathReturn,
        PathReturn,
        PathReturn,
        PathReturn,
    ];
    let scopes = [
        S::None,
        S::Default,
        S::None,
        S::None,
        S::Request,
        S::Request,
        S::Request,
        S::Request,
    ];
    for bits in 0..8u8 {
        let (a, b, c) = (bits & 4 != 0, bits & 2 != 0, bits & 1 != 0);
        assert_eq!(choose_reply_route(a, b, c), routes[usize::from(bits)]);
        assert_eq!(choose_reply_scope(a, b, c), scopes[usize::from(bits)]);
    }
}

/// UNIT-POLICY-002.
#[test]
fn unit_policy_002_hop_limit_boundaries() {
    let mut p = Packet::new();
    p.transport_codes = [0x1234, 0];
    for route in [ROUTE_TYPE_FLOOD, ROUTE_TYPE_TRANSPORT_FLOOD] {
        for ty in [PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_TXT_MSG] {
            p.header = route | (ty << PH_TYPE_SHIFT);
            let limit = if ty == PAYLOAD_TYPE_ADVERT {
                2
            } else if route == ROUTE_TYPE_FLOOD {
                3
            } else {
                5
            };
            for hops in 0..=6u8 {
                p.path_len = (2 << 6) | hops; // 3-byte hashes
                assert_eq!(
                    hop_limit_exceeded(&p, 5, 3, 2),
                    hops >= limit,
                    "{route} {ty} {hops}"
                );
            }
        }
    }
    p.header = ROUTE_TYPE_FLOOD;
    p.path_len = 0;
    assert!(hop_limit_exceeded(&p, 5, 0, 2));
}

/// UNIT-POLICY-003.
#[test]
fn unit_policy_003_code_zero_is_unscoped() {
    let mut p = Packet::new();
    p.transport_codes[1] = 0x5678;
    for code in [0x0000u16, 0x0001, 0xFFFE] {
        p.transport_codes[0] = code;
        p.header = ROUTE_TYPE_TRANSPORT_FLOOD | (PAYLOAD_TYPE_TXT_MSG << PH_TYPE_SHIFT);
        assert_eq!(is_unscoped_flood(&p), code == 0);
        p.path_len = 3; // one-byte hashes, 3 hops
        assert_eq!(hop_limit_exceeded(&p, 5, 3, 2), code == 0);
        p.path_len = 0;
        assert_eq!(hop_limit_exceeded(&p, 5, 0, 2), code == 0);
        p.header = ROUTE_TYPE_TRANSPORT_DIRECT | (PAYLOAD_TYPE_TXT_MSG << PH_TYPE_SHIFT);
        assert!(!is_unscoped_flood(&p));
        p.header = ROUTE_TYPE_FLOOD | (PAYLOAD_TYPE_TXT_MSG << PH_TYPE_SHIFT);
        assert!(is_unscoped_flood(&p));
        p.header = ROUTE_TYPE_DIRECT | (PAYLOAD_TYPE_TXT_MSG << PH_TYPE_SHIFT);
        assert!(!is_unscoped_flood(&p));
    }
}

// ---------------------------------------------------------------------------------------------
// Replay protection across a reboot: the timestamp sidecar and the clock floor
// ---------------------------------------------------------------------------------------------

/// A trusted clock: the build is a day older than the RTC.
const EPOCH_OK: u32 = T0_RTC - 86_400;

/// Persists what a halt would, as the platform does, and boots a fresh node on the same storage.
fn reboot(mut w: World, epoch: u32) -> World {
    let mut node = w.nodes.pop().unwrap();
    let step = Step {
        save: SaveMask::ACL,
        ..Step::default()
    };
    let rep = block_on(perform(&mut node.role, &step, &mut node.store));
    assert_eq!(rep.save, Ok(()));
    let store = core::mem::take(&mut node.store);
    let mut w2 = World::new(vec![Node::boot_epoch(1234, store, 0, epoch).0]);
    w2.run(2);
    w2
}

fn answered(w: &mut World, c: &Client, ts: u32) -> bool {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.req(&rep, ts, &[0x01]));
    w.run(500);
    !replies_to(w, 0, c, t).is_empty()
}

fn world_epoch(epoch: u32) -> (World, Client) {
    let mut w = World::new(vec![Node::boot_epoch(1, Store::new(), 0, epoch).0]);
    w.run(2);
    (w, Client::new(50))
}

#[test]
fn a_recorded_request_is_refused_after_a_reboot() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    let mut w2 = reboot(w, EPOCH_OK);
    // The attacker replays the request recorded before the reboot: it is inside the clock floor,
    // so only the sidecar stops it.
    assert!(!answered(&mut w2, &c, T0_RTC - 50));
    assert!(!answered(&mut w2, &c, T0_RTC - 80));
    // A newer command from the legitimate admin is accepted.
    assert!(answered(&mut w2, &c, T0_RTC - 49));
}

#[test]
fn a_recorded_login_cannot_come_back_after_a_reboot() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    let rep = w.nodes[0].pub_key();
    let login = c.login(&rep, T0_RTC - 100, b"password", ROUTE_TYPE_DIRECT);
    w.inject(0, &login);
    w.run(400);
    let mut w2 = reboot(w, EPOCH_OK);
    let t = w2.t;
    w2.inject(0, &login);
    w2.run(400);
    assert!(replies_to(&w2, 0, &c, t).is_empty(), "replayed login");
}

#[test]
fn without_a_sidecar_the_clock_floor_still_refuses_old_commands() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    for damage in 0..3 {
        let mut node = w.nodes.pop().unwrap();
        let step = Step {
            save: SaveMask::ACL,
            ..Step::default()
        };
        assert_eq!(
            block_on(perform(&mut node.role, &step, &mut node.store)).save,
            Ok(())
        );
        let mut store = core::mem::take(&mut node.store);
        // Both sidecars are lost (the marks file would still hold the request mark).
        block_on(crate::storage::Storage::remove(
            &mut store,
            "/repeater/acl_mk",
        ))
        .unwrap();
        match damage {
            0 => block_on(crate::storage::Storage::remove(
                &mut store,
                "/repeater/acl_ts",
            ))
            .unwrap(),
            1 => {
                let mut f = store.get("/repeater/acl_ts").unwrap().to_vec();
                let last = f.len() - 1;
                f[last] ^= 0xFF; // a damaged checksum
                store.put("/repeater/acl_ts", &f).unwrap();
            }
            _ => store.put("/repeater/acl_ts", b"junk").unwrap(),
        }
        w = World::new(vec![Node::boot_epoch(1234, store, 0, EPOCH_OK).0]);
        w.run(2);
        // The ACL itself loaded, the timestamps start at 0: a command inside the window is
        // accepted (the documented limit of a lost sidecar), one older than an hour is not.
        assert_eq!(w.nodes[0].role.handler().acl().len(), 1, "damage {damage}");
        assert!(!answered(&mut w, &c, T0_RTC - 3_700), "damage {damage}");
        assert!(answered(&mut w, &c, T0_RTC - 60), "damage {damage}");
    }
}

#[test]
fn the_clock_floor_applies_only_when_the_rtc_is_trusted() {
    // Trusted: a login and a command older than rtc - 3600 are refused.
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 4_000);
    let is_admin = |w: &World| {
        let acl = w.nodes[0].role.handler().acl();
        acl.get_client(&c.pubk()).is_some_and(|e| e.is_admin())
    };
    assert!(!is_admin(&w), "stale login");
    assert!(!answered(&mut w, &c, T0_RTC - 3_900));
    admin_login(&mut w, 0, &c, T0_RTC - 3_000);
    assert!(is_admin(&w));
    assert!(!answered(&mut w, &c, T0_RTC - 3_700));
    assert!(answered(&mut w, &c, T0_RTC - 2_000));
    // The remote CLI honours it too.
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.txt(&rep, T0_RTC - 1_500, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_600);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);

    // No build time known, or an RTC before the build: no floor (the old behaviour).
    {
        let epoch = 0;
        let (mut w, c) = world_epoch(epoch);
        admin_login(&mut w, 0, &c, 5);
        assert_eq!(w.nodes[0].role.handler().acl().len(), 1, "epoch {epoch}");
        assert!(answered(&mut w, &c, 6), "epoch {epoch}");
    }
}

#[test]
fn timestamps_are_flushed_after_ten_minutes_and_before_a_reboot() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    let asked = |w: &World| {
        w.fx.iter()
            .filter(|f| f.1.save.contains(SaveMask::ACL))
            .count()
    };
    let after_login = asked(&w);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    assert_eq!(asked(&w), after_login, "a request alone writes nothing yet");
    // Just before 10 minutes after the first change nothing is asked, then the flush is.
    w.t += 590_000;
    w.run(5);
    assert_eq!(asked(&w), after_login);
    w.t += 10_000;
    w.run(5);
    assert_eq!(asked(&w), after_login + 1, "the lazy flush");
    // Once written, more of the same does not repeat it until a timestamp moves again.
    w.run(5);
    assert_eq!(asked(&w), after_login + 1);
    // Performing it clears the dirt; a reboot command then flushes again only if dirty.
    let mut node = w.nodes.pop().unwrap();
    let step = Step {
        save: SaveMask::ACL,
        ..Step::default()
    };
    assert_eq!(
        block_on(perform(&mut node.role, &step, &mut node.store)).save,
        Ok(())
    );
    w.nodes.push(node);
    let before = asked(&w);
    let t = w.t;
    w.inject(
        0,
        &c.txt(
            &w.nodes[0].pub_key(),
            T0_RTC - 40,
            TXT_TYPE_CLI_DATA,
            "reboot",
        ),
    );
    w.run(1_600);
    let _ = t;
    assert!(
        asked(&w) > before,
        "a deliberate reboot writes the timestamps first"
    );
    assert!(w.fx.iter().any(|f| f.1.reboot.is_some()));
}

#[test]
fn a_mesh_time_step_a_year_ahead_does_not_lock_an_admin_out() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    // The mesh time sync (a neighbour's vote) steps the clock a year ahead: the floor stays on
    // the trusted anchor, so the admin, whose own clock is right, still gets through.
    w.nodes[0].rig.rtc.0 = T0_RTC + 365 * 86_400;
    assert!(answered(&mut w, &c, T0_RTC - 40));
    admin_login(&mut w, 0, &c, T0_RTC - 30);
    assert!(answered(&mut w, &c, T0_RTC - 20));
    // But a command from the far past is still refused.
    assert!(!answered(&mut w, &c, T0_RTC - 4_000));
}

#[test]
fn a_manual_time_set_anchors_the_floor_and_no_anchor_means_no_floor() {
    let (mut w, c) = world_epoch(0);
    // No anchor: an old login is accepted (only the sidecar protects).
    admin_login(&mut w, 0, &c, 5);
    assert!(answered(&mut w, &c, 6));
    // An admin sets the time: from now on the floor follows it.
    let out = console(&mut w, 0, &std::format!("time {}", T0_RTC + 1));
    assert!(out.contains("-> OK"), "{out:?}");
    assert!(!answered(&mut w, &c, T0_RTC - 4_000));
    assert!(answered(&mut w, &c, T0_RTC - 100));
}

#[test]
fn only_a_local_time_set_dates_what_the_uplink_signs() {
    let (mut w, c) = world_epoch(0);
    admin_login(&mut w, 0, &c, 5);
    let rep = w.nodes[0].pub_key();
    // A remote admin sets the time: the clock and the admin floor follow it...
    let line = std::format!("time {}", T0_RTC + 1_000);
    w.inject(0, &c.txt(&rep, 6, TXT_TYPE_CLI_DATA, &line));
    w.run(1_000);
    assert!(w.nodes[0].rig.rtc.0 >= T0_RTC + 1_000);
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    assert!(h.anchor.projected(now).is_some());
    // ...but not the time the uplink may sign tokens and adverts with.
    assert_eq!(h.sign_anchor.projected(now), None);
    // The local console's set does both.
    let out = console(&mut w, 0, &std::format!("time {}", T0_RTC + 5_000));
    assert!(out.contains("-> OK"), "{out:?}");
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    let signed = h.sign_anchor.projected(now).expect("anchored");
    assert!(
        (T0_RTC + 5_000..T0_RTC + 5_100).contains(&signed),
        "{signed}"
    );
}

#[test]
fn an_earlier_local_time_is_slewed_to_and_what_the_uplink_signs_never_goes_back() {
    let (mut w, _c) = world_epoch(0);
    let out = console(&mut w, 0, &std::format!("time {}", T0_RTC + 5_000));
    assert!(out.contains("-> OK - clock set"), "{out:?}");
    let now = w.t;
    let signed = w.nodes[0]
        .role
        .zc
        .inner_mut()
        .sign_anchor
        .projected(now)
        .expect("anchored");
    // The true time is 1000 s earlier than the time shown: the clock slews to it.
    let out = console(&mut w, 0, &std::format!("time {}", T0_RTC + 4_000));
    assert!(out.contains("-> OK - clock slewing back "), "{out:?}");
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    let after = h.sign_anchor.projected(now).expect("anchored");
    assert!(
        after >= signed,
        "the signing time went back: {signed} -> {after}"
    );
    // The admin floor follows the true time, not the time still shown.
    let floor = h.anchor.floor(T0_RTC + 5_000, now);
    // (true time + 600 s slack - 1 h, not the time shown + the same.)
    assert!((T0_RTC + 1_000..T0_RTC + 1_100).contains(&floor), "{floor}");
    // A time later than the one shown is a step and re-anchors what is signed.
    let out = console(&mut w, 0, &std::format!("time {}", T0_RTC + 9_000));
    assert!(out.contains("-> OK - clock set"), "{out:?}");
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    let signed = h.sign_anchor.projected(now).expect("anchored");
    assert!(
        (T0_RTC + 9_000..T0_RTC + 9_100).contains(&signed),
        "{signed}"
    );
}

#[test]
fn a_clock_restored_mid_slew_keeps_the_admin_floor_on_the_true_time() {
    // The retained clock shows 2 h ahead of the true time, T0_RTC (a slew was running).
    let ahead = T0_RTC + 7_200;
    let (mut w, c) = world_epoch(0);
    w.nodes[0].rig.rtc.0 = ahead;
    let now = w.t;
    w.nodes[0].role.trust_clock_slewing(ahead, T0_RTC, now);
    // An admin whose clock is right is accepted, though the node's clock is 2 h ahead.
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    // Anchoring the floor to the time shown instead would have refused that admin.
    let (mut w, c) = world_epoch(0);
    w.nodes[0].rig.rtc.0 = ahead;
    let now = w.t;
    w.nodes[0].role.trust_clock(ahead, now);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    assert!(!answered(&mut w, &c, T0_RTC - 50));
}

#[test]
fn members_and_guests_with_skewed_clocks_still_log_in() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    let rep = w.nodes[0].pub_key();
    // The guest password is empty: an empty request is a guest login.
    let t = w.t;
    w.inject(0, &c.login(&rep, T0_RTC - 50_000, b"", ROUTE_TYPE_DIRECT));
    w.run(400);
    assert!(!replies_to(&w, 0, &c, t).is_empty(), "guest login");
    // The same clock as an admin is refused.
    let a = Client::new(51);
    admin_login(&mut w, 0, &a, T0_RTC - 50_000);
    let acl = w.nodes[0].role.handler().acl();
    assert!(!acl.get_client(&a.pubk()).is_some_and(|e| e.is_admin()));
}

#[test]
fn an_admin_cli_command_flushes_the_timestamps_at_once() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    let asked = |w: &World| {
        w.fx.iter()
            .filter(|f| f.1.save.contains(SaveMask::ACL))
            .count()
    };
    let n = asked(&w);
    let rep = w.nodes[0].pub_key();
    w.inject(0, &c.txt(&rep, T0_RTC - 50, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert_eq!(asked(&w), n + 1, "written right after the command");
}

// ---------------------------------------------------------------------------------------------
// GPS
// ---------------------------------------------------------------------------------------------

fn fake_gps(n: &mut Node) -> &crate::testkit::FakeGps {
    n.rig.board.gps.get_or_insert_with(Default::default)
}

/// Runs one console line and returns its reply.
fn cli(n: &mut Node, t: u32, line: &str) -> std::string::String {
    let before = n.rig.console.output.len();
    n.rig.console.push_input(line.as_bytes());
    n.rig.console.push_input(b"\r");
    n.step(t);
    std::string::ToString::to_string(&n.rig.console.output_str()[before..])
}

#[test]
fn a_gps_fix_before_the_build_day_does_not_set_the_clock() {
    use crate::gps::GpsFix;
    let mut n = Node::new(22);
    fake_gps(&mut n).available.set(true);
    n.role.zc.inner_mut().timesync =
        crate::ext::timesync::MeshTimeSync::new(false).with_build_epoch(1_790_000_000);
    let before = n.rig.rtc.0;
    // Plausible for the receiver, but before the firmware could have been built.
    fake_gps(&mut n).fix.set(Some(GpsFix {
        lat_ndeg: 1_000_000_000,
        lon_ndeg: 1_000_000_000,
        utc: Some(1_780_000_000),
        at_ms: 0,
        ..GpsFix::default()
    }));
    n.step(2_000);
    assert_eq!(n.rig.rtc.0, before);
    // The position is still taken.
    assert_eq!(n.role.zc.inner().live_lat, 1.0);
    // From the build day on the fix sets the clock.
    fake_gps(&mut n).fix.set(Some(GpsFix {
        lat_ndeg: 1_000_000_000,
        lon_ndeg: 1_000_000_000,
        utc: Some(1_790_000_000),
        at_ms: 3_000,
        ..GpsFix::default()
    }));
    n.step(3_000);
    assert_eq!(n.rig.rtc.0, 1_790_000_000);
}

#[test]
fn gps_fix_sets_the_clock_and_reanchors_the_replay_floor() {
    use crate::gps::GpsFix;
    let gps_time = 1_795_000_000u32;
    let mut n = Node::new(21);
    fake_gps(&mut n).available.set(true);
    // No trusted time yet: no floor.
    assert_eq!(n.role.zc.inner_mut().anchor.floor(T0_RTC, 0), 0);
    fake_gps(&mut n).fix.set(Some(GpsFix {
        lat_ndeg: -33_854_666_667,
        lon_ndeg: 151_209_300_000,
        utc: Some(gps_time),
        at_ms: 0,
        sats: 9,
        alt_cm: 0,
        approved: None,
    }));
    n.step(2_000);
    // The fix waited 2 s: the clock is `gps_time + 2`, and the floor is an hour behind it.
    assert_eq!(n.rig.rtc.0, gps_time + 2);
    assert_eq!(
        n.role.zc.inner_mut().anchor.floor(gps_time + 2, 2_000),
        gps_time + 2 - meshcore::acl::REPLAY_WINDOW_SECS
    );
    assert_eq!(n.role.zc.inner().live_lat, -33.854_666_667);
    assert_eq!(n.role.zc.inner().live_lon, 151.209_300_000);

    // GPS may step the clock back (existing clock rules): the floor follows it, not the old time.
    n.rig.rtc = ManualRtc(gps_time + 50_000);
    fake_gps(&mut n).fix.set(Some(GpsFix {
        utc: Some(gps_time + 10),
        at_ms: 3_000,
        lat_ndeg: 1_000_000_000,
        lon_ndeg: 1_000_000_000,
        ..GpsFix::default()
    }));
    n.step(3_000);
    assert_eq!(n.rig.rtc.0, gps_time + 10);
    assert_eq!(
        n.role.zc.inner_mut().anchor.floor(gps_time + 10, 3_000),
        gps_time + 10 - meshcore::acl::REPLAY_WINDOW_SECS
    );

    // A fix with an implausible date (a receiver's power-on default) moves nothing but the
    // position, and leaves the anchor alone.
    let live = n.rig.rtc.0;
    fake_gps(&mut n).fix.set(Some(GpsFix {
        utc: Some(1_000_000_000),
        at_ms: 4_000,
        lat_ndeg: 2_000_000_000,
        lon_ndeg: 2_000_000_000,
        ..GpsFix::default()
    }));
    n.step(4_000);
    assert_eq!(n.rig.rtc.0, live);
    assert_eq!(n.role.zc.inner().live_lat, 2.0);
}

#[test]
fn a_gps_time_past_the_sign_ceiling_is_not_signed_with() {
    use crate::gps::GpsFix;
    let build = 1_700_000_000u32;
    let ceiling = build + crate::uplink::TOKEN_MAX_AHEAD_SECS;
    let fix = |utc, at_ms| GpsFix {
        lat_ndeg: 1_000_000_000,
        lon_ndeg: 1_000_000_000,
        utc: Some(utc),
        at_ms,
        ..GpsFix::default()
    };
    // Past two years after the build: the admin floor follows the GPS, what is signed does not.
    let mut n = Node::new(24);
    fake_gps(&mut n).available.set(true);
    n.role.zc.inner_mut().timesync =
        crate::ext::timesync::MeshTimeSync::new(false).with_build_epoch(build);
    fake_gps(&mut n).fix.set(Some(fix(ceiling + 1, 2_000)));
    n.step(2_000);
    assert_eq!(n.rig.rtc.0, ceiling + 1);
    let h = n.role.zc.inner_mut();
    assert!(h.anchor.projected(2_000).is_some());
    assert_eq!(h.sign_anchor.projected(2_000), None);
    // At the ceiling it is signed with.
    let mut n = Node::new(25);
    fake_gps(&mut n).available.set(true);
    n.role.zc.inner_mut().timesync =
        crate::ext::timesync::MeshTimeSync::new(false).with_build_epoch(build);
    fake_gps(&mut n).fix.set(Some(fix(ceiling, 2_000)));
    n.step(2_000);
    assert_eq!(
        n.role.zc.inner_mut().sign_anchor.projected(2_000),
        Some(ceiling)
    );
}

#[test]
fn a_gps_time_on_an_unset_clock_leaves_the_replay_floor_until_vouched_for() {
    use crate::gps::GpsFix;
    use crate::gps::guard::GpsGuard;
    let gps_time = 1_795_000_000u32;
    let mut n = Node::new(23);
    fake_gps(&mut n).available.set(true);
    n.role.zc.inner_mut().timesync =
        crate::ext::timesync::MeshTimeSync::new(false).with_build_epoch(1_790_000_000);
    // A guard with a trusted fix at 4 s.
    let mut g = GpsGuard::new(0, 1000);
    for i in 0..5u32 {
        g.check_fix(47.5, 19.05, 8, 12, gps_time - 4 + i, i * 1000);
    }
    *fake_gps(&mut n).guard.borrow_mut() = Some(g);
    // The clock is unset: the GPS sets it, but the admin replay floor stays unanchored.
    n.rig.rtc = ManualRtc(0);
    let fix = |at_ms| GpsFix {
        lat_ndeg: 47_500_000_000,
        lon_ndeg: 19_050_000_000,
        utc: Some(gps_time),
        at_ms,
        ..GpsFix::default()
    };
    fake_gps(&mut n).fix.set(Some(fix(4_000)));
    n.step(4_000);
    assert_eq!(n.rig.rtc.0, gps_time);
    assert_eq!(n.role.zc.inner_mut().anchor.floor(gps_time, 4_000), 0);
    // Set by hand (the operator agrees): the next GPS time anchors it.
    crate::gps::note_clock_set(&n.rig.board, meshcore::time::TimeSource::Manual);
    n.role.zc.inner_mut().anchor = Default::default();
    fake_gps(&mut n).fix.set(Some(fix(4_500)));
    n.step(4_500);
    assert_eq!(
        n.role.zc.inner_mut().anchor.floor(gps_time, 4_500),
        gps_time - meshcore::acl::REPLAY_WINDOW_SECS
    );
}

#[test]
fn automatic_adverts_wait_for_a_vouched_gps_time() {
    let adverts = |w: &World| {
        w.frames_from(0, 0)
            .iter()
            .filter(|f| World::type_of(&f.2) == PAYLOAD_TYPE_ADVERT)
            .count()
    };
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].rig.board.gps = Some(crate::testkit::FakeGps::unvouched());
    // Neither the first advert after boot nor a flood advert that falls due goes out.
    w.run(12_000);
    w.nodes[0].role.zc.inner_mut().next_flood_advert = Some(13_000);
    w.run(2_000);
    assert_eq!(adverts(&w), 0);
    let h = w.nodes[0].role.zc.inner_mut();
    assert!(h.held_flood, "the flood one is kept");
    assert!(h.next_flood_advert.is_some_and(|t| t > 14_000), "re-armed");
    // `advert` still sends, with its usual reply.
    let out = console(&mut w, 0, "advert");
    assert!(out.contains("-> OK - Advert sent"), "{out:?}");
    w.run(2_000);
    assert_eq!(adverts(&w), 1);
    // Set by hand: vouched for, and the held advert goes out at once, as a flood.
    crate::gps::note_clock_set(&w.nodes[0].rig.board, meshcore::time::TimeSource::Manual);
    let t = w.t;
    w.run(1_000);
    let f = w.frames_from(0, t);
    assert_eq!(f.len(), 1, "one held advert");
    let p = parse(&f[0].2);
    assert_eq!(p.payload_type(), PAYLOAD_TYPE_ADVERT);
    assert!(p.is_route_flood());
    assert!(!w.nodes[0].role.zc.inner_mut().advert_held);
    // The timers send again.
    w.nodes[0].role.zc.inner_mut().next_flood_advert = Some(w.t + 10);
    w.run(1_000);
    assert_eq!(adverts(&w), 3);
}

#[test]
fn a_held_advert_stays_held_while_the_packet_pool_is_empty() {
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].rig.board.gps = Some(crate::testkit::FakeGps::unvouched());
    w.run(12_000);
    assert!(w.nodes[0].role.zc.inner_mut().advert_held);
    // Vouched for while no packet is free: nothing goes out, and the advert stays held.
    let taken = w.nodes[0].drain_pool();
    assert!(!taken.is_empty());
    crate::gps::note_clock_set(&w.nodes[0].rig.board, meshcore::time::TimeSource::Manual);
    w.run(1_000);
    assert!(w.frames_from(0, 0).is_empty());
    assert!(
        w.nodes[0].role.zc.inner_mut().advert_held,
        "kept for the next try"
    );
    // A free packet again: the held advert goes out at the next call, not an interval later.
    w.nodes[0].refill_pool(taken);
    w.run(1_000);
    assert_eq!(w.frames_from(0, 0).len(), 1, "the held advert");
    assert!(!w.nodes[0].role.zc.inner_mut().advert_held);
}

#[test]
fn the_advert_hold_ends_after_a_day_without_vouching_for_the_time() {
    use crate::ext::timesync::ADVERT_HOLD_MAX_SECS;
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].rig.board.gps = Some(crate::testkit::FakeGps::unvouched());
    w.run(12_000);
    assert!(w.nodes[0].role.zc.inner_mut().advert_held);
    assert!(w.frames_from(0, 0).is_empty());
    // Short of a day of uptime: still held.
    let ts = &mut w.nodes[0].role.zc.inner_mut().timesync;
    ts.age_gps_hold(ADVERT_HOLD_MAX_SECS - 100);
    w.run(1_000);
    assert!(w.frames_from(0, 0).is_empty());
    // A day: the held advert goes out...
    let ts = &mut w.nodes[0].role.zc.inner_mut().timesync;
    ts.age_gps_hold(100);
    w.run(1_000);
    assert_eq!(w.frames_from(0, 0).len(), 1, "the held advert");
    let now = w.t;
    assert!(!w.nodes[0].role.zc.inner_mut().advert_held);
    // ...but the time is still not vouched for: no replay floor, nothing signed with it.
    assert!(crate::gps::time_unvouched(&w.nodes[0].rig.board));
    let h = w.nodes[0].role.zc.inner_mut();
    assert_eq!(h.anchor.projected(now), None, "no admin replay floor");
    assert_eq!(h.sign_anchor.projected(now), None, "nothing signed with it");
}

#[test]
fn an_unvouched_gps_time_restored_at_a_warm_reset_stays_untrusted_until_vouched_for() {
    // What the platform does after a warm reset whose retained block marked the GPS time as
    // not vouched for (`em_app::clock::trust_restored`): no `trust_clock`, and the guard holds
    // the time as not vouched for again.
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].rig.board.gps = Some(crate::testkit::FakeGps::unvouched());
    w.run(12_000);
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    assert_eq!(h.anchor.projected(now), None, "no admin replay floor");
    assert_eq!(h.sign_anchor.projected(now), None, "nothing signed with it");
    assert!(h.advert_held, "the first advert is held");
    assert!(w.frames_from(0, 0).is_empty());
    // Set on the local console: vouched for, both anchors follow, the held advert goes out.
    let out = console(&mut w, 0, &std::format!("time {}", T0_RTC + 100));
    assert!(out.contains("-> OK"), "{out:?}");
    w.run(1_000);
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    assert!(h.anchor.projected(now).is_some());
    assert!(h.sign_anchor.projected(now).is_some());
    assert!(!h.advert_held);
    assert_eq!(w.frames_from(0, 0).len(), 1);
}

#[test]
fn a_vouched_time_restored_at_a_warm_reset_is_trusted() {
    // A vouched-for block: the platform calls `trust_clock`; the guard is fresh (vouched for).
    let mut w = World::new(vec![Node::new(1)]);
    w.nodes[0].rig.board.gps = Some(crate::testkit::FakeGps::default());
    w.nodes[0].role.trust_clock(T0_RTC, 0);
    w.run(12_000);
    let now = w.t;
    let h = w.nodes[0].role.zc.inner_mut();
    assert!(h.anchor.projected(now).is_some());
    assert!(!h.advert_held);
    assert_eq!(w.frames_from(0, 0).len(), 1, "the first advert");
}

#[test]
fn gps_commands_reach_the_receiver() {
    use crate::cli::{GpsInfo, GpsState};
    let mut n = Node::new(22);
    // No receiver at all: the commands answer as without one.
    assert!(cli(&mut n, 100, "gps").contains("Error, gps provider not found"));
    assert!(cli(&mut n, 200, "gps on").contains("Error, gps toggle not found"));

    let g = fake_gps(&mut n);
    g.available.set(true);
    g.info.set(Some(GpsInfo {
        state: GpsState::Acquiring,
        satellites: 8,
        last_fix_age_s: 3,
        next_search_s: 0,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: Some((48_117_300_000, 11_516_666_667)),
    }));
    assert!(cli(&mut n, 300, "gps").contains("> off, "));
    assert!(cli(&mut n, 400, "gps on").contains("OK"));
    assert!(fake_gps(&mut n).enabled.get());
    assert_eq!(n.role.zc.inner().prefs.gps_enabled, 1);
    assert!(cli(&mut n, 500, "gps").contains("> on, active, 8 sats 3s ago, "));
    assert!(cli(&mut n, 600, "gps sync").contains("OK"));
    assert_eq!(fake_gps(&mut n).fresh.get(), 1);
    // `gps setloc` copies the live position into the prefs.
    assert!(cli(&mut n, 700, "gps setloc").contains("OK"));
    let p = &n.role.zc.inner().prefs;
    assert!((p.node_lat - 48.1173).abs() < 1e-9 && (p.node_lon - 11.516_666_667).abs() < 1e-9);
    // `set gps duty` and `gps standby` reach it, `get gps duty` reads it back.
    assert!(cli(&mut n, 800, "set gps duty 900").contains("900"));
    assert_eq!(fake_gps(&mut n).interval.get(), 900);
    assert!(cli(&mut n, 900, "get gps duty").contains("900"));
    assert!(cli(&mut n, 1000, "set gps standby 120").contains("120"));
    assert_eq!(fake_gps(&mut n).standby_max.get(), 120);
    // `sensor get/set gps` is the same switch.
    assert!(cli(&mut n, 1100, "sensor get gps").contains("1"));
    assert!(cli(&mut n, 1200, "gps off").contains("OK"));
    assert!(!fake_gps(&mut n).enabled.get());
    assert_eq!(n.role.zc.inner().prefs.gps_enabled, 0);
    assert!(cli(&mut n, 1300, "sensor get gps").contains("0"));
    assert!(cli(&mut n, 1400, "gps diag").contains("> req:0 en:1"));
    // A receiver that was not found takes no commands.
    fake_gps(&mut n).available.set(false);
    assert!(cli(&mut n, 1500, "gps sync").contains("gps provider not found"));
}

#[test]
fn gps_device_switch_is_saved_and_the_receiver_is_not_told_twice() {
    let mut n = Node::new(23);
    fake_gps(&mut n).available.set(true);
    fake_gps(&mut n).toggle.set(Some(false));
    n.role.zc.inner_mut().prefs.gps_enabled = 1;
    let fx = n.step(100);
    assert!(fx.save.contains(SaveMask::PREFS));
    assert_eq!(n.role.zc.inner().prefs.gps_enabled, 0);
    assert!(!n.step(200).save.contains(SaveMask::PREFS));
}

// ---------------------------------------------------------------------------------------------
// Replay marks, reflected replies and text padding
// ---------------------------------------------------------------------------------------------

/// The text of a CLI reply's plaintext (`[ts][flags][text][padding]`).
fn reply_text(d: &[u8]) -> &[u8] {
    c_str(&d[5..])
}

fn marks(w: &World, c: &Client) -> (u32, u32) {
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .clone();
    (e.last_timestamp, e.last_req_timestamp)
}

#[test]
fn a_forged_far_future_request_locks_out_neither_cli_nor_login() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    // A request with a far-future timestamp (one found by guessing the 16-bit MAC looks the
    // same once decrypted) is answered and moves only the request mark.
    assert!(answered(&mut w, &c, u32::MAX - 5));
    assert_eq!(marks(&w, &c), (100, u32::MAX - 5));
    // CLI still works.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 101, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert_eq!(
        replies_to(&w, 0, &c, t).len(),
        1,
        "CLI after a forged request"
    );
    // Requests are held by the forged mark until a login clears it.
    assert!(!answered(&mut w, &c, 102));
    admin_login(&mut w, 0, &c, 103);
    assert_eq!(marks(&w, &c), (103, 103));
    assert!(answered(&mut w, &c, 104));
}

#[test]
fn a_request_the_repeater_cannot_answer_moves_no_mark() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.req(&rep, 5_000, &[0x55]));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(marks(&w, &c), (100, 100));
    assert!(answered(&mut w, &c, 200));
}

#[test]
fn a_blank_re_login_at_or_below_the_mark_is_a_replay() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    for ts in [99, 100] {
        let t = w.t;
        w.inject(0, &c.login(&rep, ts, b"", ROUTE_TYPE_DIRECT));
        w.run(500);
        assert!(
            replies_to(&w, 0, &c, t).is_empty(),
            "blank re-login at {ts}"
        );
    }
    // A fresh one is answered. It never moves the CLI mark and never lowers the request mark
    // (only a password login clears a forged one).
    assert!(answered(&mut w, &c, u32::MAX - 1));
    let t = w.t;
    let blank = c.login(&rep, 150, b"", ROUTE_TYPE_DIRECT);
    w.inject(0, &blank);
    w.run(500);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
    assert_eq!(marks(&w, &c), (100, u32::MAX - 1));
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .clone();
    assert_eq!(e.last_blank_timestamp, 150);
    // An older blank re-login, above the CLI mark but at or below the blank mark, gets no
    // reply (a recorded one at 150 is the same case once the seen table has forgotten it).
    for ts in [120, 101] {
        let t = w.t;
        let f = c.login(&rep, ts, b"", ROUTE_TYPE_DIRECT);
        w.inject(0, &f);
        w.run(500);
        assert!(
            replies_to(&w, 0, &c, t).is_empty(),
            "replayed blank at {ts}"
        );
    }
}

#[test]
fn a_reflected_cli_reply_is_not_run_as_a_command() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    let password =
        |w: &mut World| cstr_bytes(&w.nodes[0].role.zc.inner_mut().prefs.password).to_vec();
    let t = w.t;
    w.inject(
        0,
        &c.txt(&rep, T0_RTC - 99, TXT_TYPE_CLI_DATA, "password newpw1"),
    );
    w.run(1_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let d = r[0].1.clone();
    assert_eq!(reply_text(&d), b"password now: newpw1");
    // Someone on air swaps the hash bytes and sends the reply back: same secret, same
    // plaintext, a timestamp newer than the mark. Run, it would set the password to
    // "now: newpw1".
    let n = 5 + reply_text(&d).len();
    let reflected = c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &d[..n], ROUTE_TYPE_DIRECT);
    let t = w.t;
    w.inject(0, &reflected);
    w.run(1_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(password(&mut w), b"newpw1");
    assert_eq!(marks(&w, &c).0, T0_RTC - 99, "the reflection moved no mark");

    // After a reboot through the store the guard and the reply mark are still there.
    let mut w = reboot(w, EPOCH_OK);
    let rep = w.nodes[0].pub_key();
    // (The test harness persists the ACL at the reboot, not the prefs.)
    let before = password(&mut w);
    let t = w.t;
    w.inject(0, &reflected);
    w.run(1_000);
    assert!(
        replies_to(&w, 0, &c, t).is_empty(),
        "reflected after a reboot"
    );
    assert_eq!(password(&mut w), before);

    // Another admin's 16 commands push the reply out of the guard; the client's own reply
    // marks (its recent replies) still refuse it.
    let other = Client::new(77);
    admin_login(&mut w, 0, &other, T0_RTC + 500);
    for i in 0..ReplyEchoGuard::SLOTS as u32 {
        let t = w.t;
        w.inject(
            0,
            &other.txt(&rep, T0_RTC + 1_000 + i, TXT_TYPE_CLI_DATA, "ver"),
        );
        w.run(1_000);
        assert_eq!(replies_to(&w, 0, &other, t).len(), 1, "command {i}");
    }
    let t = w.t;
    w.inject(0, &reflected);
    w.run(1_000);
    assert!(
        replies_to(&w, 0, &c, t).is_empty(),
        "reflected after 16 other replies"
    );
    assert_eq!(password(&mut w), before);
    // Commands back to back, at or below the node's reply timestamp (the client's clock is
    // behind the node's here), still run: replies are told apart by their content.
    for ts in [T0_RTC - 98, T0_RTC - 97] {
        let t = w.t;
        w.inject(0, &c.txt(&rep, ts, TXT_TYPE_CLI_DATA, "ver"));
        w.run(1_000);
        assert_eq!(replies_to(&w, 0, &c, t).len(), 1, "command at {ts}");
    }
}

/// Runs `cmd` from `c` at `ts` and returns the reply's plaintext up to its text's end (`None`
/// without a reply).
fn cli_reply(w: &mut World, c: &Client, ts: u32, cmd: &str) -> Option<Vec<u8>> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.txt(&rep, ts, TXT_TYPE_CLI_DATA, cmd));
    w.run(1_000);
    let r = replies_to(w, 0, c, t);
    let d = &r.first()?.1;
    Some(d[..5 + reply_text(d).len()].to_vec())
}

fn reply_ts(d: &[u8]) -> u32 {
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}

#[test]
fn an_older_reply_is_refused_after_the_guard_forgot_it_and_a_real_command_at_its_time_runs() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    let password =
        |w: &mut World| cstr_bytes(&w.nodes[0].role.zc.inner_mut().prefs.password).to_vec();
    let a = cli_reply(&mut w, &c, T0_RTC - 99, "password newpw1").expect("reply");
    assert_eq!(reply_text(&a), b"password now: newpw1");
    // A newer reply: the older one is no longer the newest.
    cli_reply(&mut w, &c, T0_RTC - 98, "ver").expect("reply");
    // The node-wide guard has moved on (other admins' replies).
    w.nodes[0].role.zc.inner_mut().reply_echo = ReplyEchoGuard::new();
    let t = w.t;
    w.inject(
        0,
        &c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &a, ROUTE_TYPE_DIRECT),
    );
    w.run(1_000);
    assert!(replies_to(&w, 0, &c, t).is_empty(), "reflected command ran");
    assert_eq!(password(&mut w), b"newpw1");
    // Relabelled as a request: refused, no mark moved.
    let t = w.t;
    w.inject(
        0,
        &c.datagram(&rep, PAYLOAD_TYPE_REQ, &a, ROUTE_TYPE_DIRECT),
    );
    w.run(1_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(marks(&w, &c), (T0_RTC - 98, T0_RTC - 100));
    // A real command that happens to carry the reply's timestamp is not a reflection.
    let r = cli_reply(&mut w, &c, reply_ts(&a), "get name").expect("a real command runs");
    assert!(reply_text(&r).starts_with(b"> "));
}

fn reply_marks(
    w: &mut World,
    c: &Client,
) -> [meshcore::acl::ReplyMark; meshcore::acl::REPLY_MARKS] {
    w.nodes[0]
        .role
        .zc
        .inner_mut()
        .acl
        .get_client(&c.pubk())
        .unwrap()
        .replies
}

#[test]
fn ordinary_replies_never_raise_the_mark_and_a_ring_of_commands_does() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    let rep = w.nodes[0].pub_key();
    // The client's clock runs behind the node's: no reply's timestamp is passed by its next
    // command, so the marks pile up.
    let t0 = T0_RTC - 600;
    admin_login(&mut w, 0, &c, t0);
    let k = meshcore::acl::REPLY_MARKS as u32;
    // Any number of ordinary commands: the oldest ordinary mark is pushed out, nothing raised.
    for i in 1..=3 * k {
        assert!(
            cli_reply(&mut w, &c, t0 + i, "ver").is_some(),
            "command {i}"
        );
        assert_eq!(marks(&w, &c).0, t0 + i);
    }
    // `password` replies read as commands: they push the ordinary marks out first.
    let mut first = None;
    for i in 1..=k {
        let d = cli_reply(&mut w, &c, t0 + 3 * k + i, &std::format!("password pw{i}"))
            .expect("answered");
        first.get_or_insert(reply_ts(&d));
        assert_eq!(marks(&w, &c).0, t0 + 3 * k + i);
    }
    assert!(reply_marks(&mut w, &c).iter().all(|m| m.is_command()));
    // The seventh finds only commands: the oldest goes, and the client's mark becomes its
    // timestamp, so that reply sent back is refused as no newer than the mark.
    let last = cli_reply(&mut w, &c, t0 + 4 * k + 1, "password pw7").expect("answered");
    let first = first.expect("replies");
    assert_eq!(marks(&w, &c).0, first);
    let t = w.t;
    w.inject(0, &c.txt(&rep, t0 + 4 * k + 2, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert!(
        replies_to(&w, 0, &c, t).is_empty(),
        "older than the raised mark"
    );
    // Once the client's clock passes the replies, commands run again.
    assert!(cli_reply(&mut w, &c, reply_ts(&last) + 1, "ver").is_some());
}

#[test]
fn a_reply_a_region_load_would_take_as_a_row_is_marked_as_a_command() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    console(&mut w, 0, "region put west");
    let d = cli_reply(&mut w, &c, T0_RTC - 99, "region home west").expect("reply");
    assert!(reply_text(&d).starts_with(b" home is now"));
    let ordinary = cli_reply(&mut w, &c, T0_RTC - 98, "ver").expect("reply");
    let m = reply_marks(&mut w, &c);
    let find = |ts: u32| m.iter().find(|x| x.ts == ts).expect("mark");
    assert!(find(reply_ts(&d)).is_command());
    assert!(!find(reply_ts(&ordinary)).is_command());
}

/// An anonymous request (regions, owner or clock) sent straight to the repeater, `args` being
/// its reply path. Returns the frames the repeater sends in answer.
fn anon_request(kind: u8, args: &[u8]) -> Vec<(u8, usize)> {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    let mut plain = 100u32.to_le_bytes().to_vec();
    plain.push(kind);
    plain.extend_from_slice(args);
    let mut payload = vec![rep.pub_key[0]];
    payload.extend_from_slice(&c.pubk());
    let mut ct = [0u8; 200];
    let n = encrypt_then_mac(&c.secret(&rep), &mut ct, &plain);
    payload.extend_from_slice(&ct[..n]);
    let t = w.t;
    w.inject(
        0,
        &build(
            ROUTE_TYPE_DIRECT,
            PAYLOAD_TYPE_ANON_REQ,
            None,
            &[],
            &payload,
        ),
    );
    w.run(500);
    w.frames_from(0, t)
        .iter()
        .map(|a| {
            let p = parse(&a.2);
            (p.header & PH_ROUTE_MASK, usize::from(p.path_len))
        })
        .collect()
}

#[test]
fn a_malformed_anonymous_request_is_not_answered() {
    for kind in [
        0x01, // regions
        0x02, // owner
        0x03, // clock
    ] {
        // Hash size 4 is reserved; 33 two-byte hashes exceed a path; 20 hashes and more bytes
        // than the block holds were never received.
        for bad in [&[0xC0u8][..], &[0x40 | 33], &[20]] {
            assert_eq!(anon_request(kind, bad), [], "kind {kind} path {bad:02x?}");
        }
        // An empty path is valid, in every hash size: a zero-hop direct reply.
        for good in [0x00u8, 0x40, 0x80] {
            assert_eq!(
                anon_request(kind, &[good]),
                [(ROUTE_TYPE_DIRECT, usize::from(good))],
                "kind {kind} path {good:02x}"
            );
        }
    }
}

#[test]
fn texts_and_passwords_must_be_text_then_zero_padding() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    // A login whose password is followed by garbage is dropped: no entry, no reply.
    let mut plain = 100u32.to_le_bytes().to_vec();
    plain.extend_from_slice(b"password\0\x07");
    let mut payload = vec![rep.pub_key[0]];
    payload.extend_from_slice(&c.pubk());
    let mut ct = [0u8; 200];
    let n = encrypt_then_mac(&c.secret(&rep), &mut ct, &plain);
    payload.extend_from_slice(&ct[..n]);
    let t = w.t;
    w.inject(
        0,
        &build(
            ROUTE_TYPE_DIRECT,
            PAYLOAD_TYPE_ANON_REQ,
            None,
            &[],
            &payload,
        ),
    );
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .is_none()
    );

    admin_login(&mut w, 0, &c, 100);
    // A command with a control character, or garbage after its NUL, moves nothing.
    for (ts, body) in [(500u32, &b"ver\x01"[..]), (501, b"ver\0\0\x09")] {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(TXT_TYPE_CLI_DATA << 2);
        plain.extend_from_slice(body);
        let t = w.t;
        w.inject(
            0,
            &c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT),
        );
        w.run(1_000);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "ts {ts}");
    }
    assert_eq!(marks(&w, &c).0, 100);
    let t = w.t;
    w.inject(0, &c.txt(&rep, 101, TXT_TYPE_CLI_DATA, "ver"));
    w.run(1_000);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
}

#[test]
fn an_admin_key_gets_past_a_spent_login_limit_and_others_do_not() {
    let (mut w, admin) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &admin, 100);
    let member = Client::new(61);
    w.inject(0, &member.login(&rep, 100, b"guest", ROUTE_TYPE_DIRECT));
    w.run(400);
    // Someone spends the limit.
    let stranger = Client::new(62);
    for i in 0..4u32 {
        w.inject(0, &stranger.login(&rep, 10 + i, b"bad", ROUTE_TYPE_DIRECT));
        w.run(5);
    }
    // The admin's key is an admin entry (the request decrypted with its secret): checked.
    let t = w.t;
    admin_login(&mut w, 0, &admin, 101);
    assert_eq!(replies_to(&w, 0, &admin, t).len(), 1, "admin locked out");
    // Anyone else, a known guest included, waits for the window.
    let t = w.t;
    w.inject(0, &member.login(&rep, 101, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &member, t).is_empty(), "guest not held");
}

#[test]
fn failed_datagrams_are_throttled_per_source_hash_and_counted() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    assert!(console(&mut w, 0, "get mac.throttled").contains("-> > 0"));
    // Datagrams claiming the client's hash with a MAC that never verifies.
    let forged = |n: u8| {
        let mut plain = (200 + u32::from(n)).to_le_bytes().to_vec();
        plain.push(0x01);
        let mut payload = vec![rep.pub_key[0], c.pubk()[0]];
        let mut ct = [0u8; 64];
        let k = encrypt_then_mac(&[0x5A; 32], &mut ct, &plain);
        payload.extend_from_slice(&ct[..k]);
        build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_REQ, None, &[], &payload)
    };
    for n in 0..6 {
        w.inject(0, &forged(n));
        w.run(5);
    }
    // 4 failures spend the budget; the next two are not decrypted.
    assert!(console(&mut w, 0, "get mac.throttled").contains("-> > 2"));
    // The real client is held until the window ends too.
    assert!(!answered(&mut w, &c, 300));
}

// ---------------------------------------------------------------------------------------------
// Packet log file
// ---------------------------------------------------------------------------------------------

/// What the platform does with a step's effects: the saves, then the dump to a console buffer.
fn perform_fx(node: &mut Node, w_fx: &[(usize, Effects)]) -> Vec<u8> {
    let mut step = Step::default();
    for (_, f) in w_fx {
        step.save |= f.save;
        step.dump_log |= f.dump_log;
    }
    let mut out = Vec::new();
    let rep = block_on(crate::role::perform_with_console(
        &mut node.role,
        &step,
        &mut node.store,
        &mut |b: &[u8]| out.extend_from_slice(b),
    ));
    assert_eq!(rep.save, Ok(()));
    out
}

#[test]
fn log_start_traffic_log_dumps_the_lines_then_eof() {
    let (mut w, c) = world_with_client();
    w.run(2);
    let rep = w.nodes[0].pub_key();
    // Off at boot: this frame is not logged.
    w.inject(0, &c.login(&rep, 100, b"password", ROUTE_TYPE_DIRECT));
    w.run(50);
    assert!(console(&mut w, 0, "log start").contains("logging on"));
    w.inject(0, &c.login(&rep, 101, b"password", ROUTE_TYPE_DIRECT));
    w.run(400);

    w.fx.clear();
    let out = console(&mut w, 0, "log");
    assert!(
        !out.contains("EOF"),
        "the reply waits for the file: {out:?}"
    );
    assert!(w.fx.iter().any(|(_, f)| f.dump_log));
    let mut node = w.nodes.pop().expect("node");
    let dumped = perform_fx(&mut node, &w.fx);
    let text = std::string::String::from_utf8(dumped).expect("ascii");
    assert_eq!(text.matches("RX, len=").count(), 1, "{text}");
    assert!(
        text.contains("TX, len="),
        "the login reply is logged: {text}"
    );
    assert!(text.ends_with("  ->    EOF\r\n"), "{text:?}");
    assert!(text.find("RX, len=").unwrap() < text.find("EOF").unwrap());
}

#[test]
fn log_erase_removes_the_files_and_log_stop_flushes() {
    use crate::roles::server::pktlog::PKTLOG_PATHS;
    let (mut w, c) = world_with_client();
    w.run(2);
    let rep = w.nodes[0].pub_key();
    console(&mut w, 0, "log start");
    w.inject(0, &c.login(&rep, 101, b"password", ROUTE_TYPE_DIRECT));
    w.run(50);
    w.fx.clear();
    assert!(console(&mut w, 0, "log stop").contains("logging off"));
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PKTLOG)));
    let mut node = w.nodes.pop().expect("node");
    perform_fx(&mut node, &w.fx);
    assert!(node.store.get(PKTLOG_PATHS[0]).is_some());

    // Back in a world to type `log erase`.
    w.nodes.push(node);
    w.fx.clear();
    assert!(console(&mut w, 0, "log erase").contains("log erased"));
    let mut node = w.nodes.pop().expect("node");
    perform_fx(&mut node, &w.fx);
    assert!(node.store.get(PKTLOG_PATHS[0]).is_none());
    assert!(node.store.get(PKTLOG_PATHS[1]).is_none());
}

#[test]
fn remote_log_never_dumps() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    w.fx.clear();
    let _ = console(&mut w, 0, "log start");
    assert!(w.fx.iter().all(|(_, f)| !f.dump_log));
    assert!(w.nodes[0].role.handler().pktlog.is_on());
}

/// The repeater with a bridge.
#[path = "tests_bridge.rs"]
mod bridged;

/// The repeater with an extension.
#[path = "tests_ext.rs"]
mod extended;

/// The dead-pair filter.
#[path = "tests_filter.rs"]
mod dead_pair;

/// The twin guard.
#[path = "tests_twin.rs"]
mod twin_guard;

// ---------------------------------------------------------------------------------------------
// Short (unpadded) plaintexts
// ---------------------------------------------------------------------------------------------

#[test]
fn handle_login_refuses_a_plaintext_shorter_than_five_bytes() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    for len in 0..5 {
        let data = [1u8, 2, 3, 4][..len.min(4)].to_vec();
        assert_eq!(w.nodes[0].login_with(&c, &data), 0, "len {len}");
    }
}

#[test]
fn access_list_treats_missing_reserved_bytes_as_zero() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    for (ts, body) in [
        (300u32, &[0x05u8][..]),
        (301, &[0x05, 0]),
        (302, &[0x05, 0, 0]),
    ] {
        let t = w.t;
        let mut d = ts.to_le_bytes().to_vec();
        d.extend_from_slice(body);
        w.nodes[0].deliver(PAYLOAD_TYPE_REQ, &c, &d);
        w.run(800);
        assert_eq!(replies_to(&w, 0, &c, t).len(), 1, "{body:?}");
    }
    let t = w.t;
    let mut d = 303u32.to_le_bytes().to_vec();
    d.extend_from_slice(&[0x05, 0, 1]);
    w.nodes[0].deliver(PAYLOAD_TYPE_REQ, &c, &d);
    w.run(800);
    assert!(replies_to(&w, 0, &c, t).is_empty());
}

// ---------------------------------------------------------------------------------------------
// MeshCore 1.19: read-only password, shared logins, blank re-login activity
// ---------------------------------------------------------------------------------------------

/// Logs `c` in with `pw` at `ts` and returns the login reply's `(is_admin, permissions)`, or
/// `None` without a reply.
fn login_as(w: &mut World, c: &Client, ts: u32, pw: &[u8]) -> Option<(u8, u8)> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.login(&rep, ts, pw, ROUTE_TYPE_DIRECT));
    w.run(400);
    let r = replies_to(w, 0, c, t);
    assert!(r.len() <= 1);
    r.first().map(|(_, b)| (b[6], b[7]))
}

fn entry(w: &World, c: &Client) -> Option<meshcore::acl::ClientInfo> {
    w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .cloned()
}

/// Gives `c` a saved role, as `setperm` does.
fn setperm(w: &mut World, c: &Client, perms: u8) {
    let role = &mut w.nodes[0].role;
    let me = role.mesh.self_id();
    assert!(
        role.zc
            .inner_mut()
            .acl
            .apply_permissions(me, &c.pubk(), perms)
    );
}

fn acl_saved_bytes(w: &World) -> usize {
    let mut buf = [0u8; 32 * meshcore::acl::ACL_RECORD_SIZE];
    w.nodes[0]
        .role
        .handler()
        .acl()
        .save(&mut buf, |_| true)
        .expect("fits")
}

#[test]
fn read_only_login_gets_role_one_and_is_not_saved() {
    let (mut w, c) = world_with_client();
    w.run(2);
    // No read-only password: the read-only login is a wrong password.
    assert_eq!(login_as(&mut w, &c, 10, b"reader"), None);
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "reader",
    );
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.guest_password,
        "visitor",
    );
    let fx_before = w.fx.len();
    assert_eq!(
        login_as(&mut w, &c, 11, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    let e = entry(&w, &c).expect("in the ACL");
    assert!(e.shared_login && !e.is_saved());
    assert_eq!(e.permissions, PERM_ACL_READ_ONLY);
    assert_eq!(acl_saved_bytes(&w), 0, "a shared login is never saved");
    assert!(
        !w.fx[fx_before..]
            .iter()
            .any(|f| f.1.save.contains(SaveMask::ACL)),
        "no ACL write for a shared login"
    );
    // The guest password gives a shared guest entry; a later read-only login of the same
    // unsaved entry changes its role, as upstream.
    let g = Client::new(52);
    assert_eq!(
        login_as(&mut w, &g, 1, b"visitor"),
        Some((0, PERM_ACL_GUEST))
    );
    assert!(entry(&w, &g).unwrap().shared_login);
    assert_eq!(
        login_as(&mut w, &g, 2, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    // The admin password still wins over an equal read-only password (the CLI forbids it).
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "password",
    );
    let a = Client::new(53);
    assert_eq!(
        login_as(&mut w, &a, 1, b"password"),
        Some((1, PERM_ACL_ADMIN))
    );
}

#[test]
fn shared_login_never_changes_a_saved_role_and_admin_login_clears_shared() {
    let (mut w, c) = world_with_client();
    w.run(2);
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "reader",
    );
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.guest_password,
        "visitor",
    );
    // A saved read-write member logging in with a shared password keeps its role.
    setperm(&mut w, &c, PERM_ACL_READ_WRITE);
    for (ts, pw) in [(10, &b"visitor"[..]), (11, b"reader")] {
        assert_eq!(login_as(&mut w, &c, ts, pw), Some((0, PERM_ACL_READ_WRITE)));
        let e = entry(&w, &c).unwrap();
        assert!(e.is_saved() && !e.shared_login, "{pw:?}");
    }
    // An admin stays admin.
    let a = Client::new(54);
    assert_eq!(
        login_as(&mut w, &a, 10, b"password"),
        Some((1, PERM_ACL_ADMIN))
    );
    assert_eq!(
        login_as(&mut w, &a, 11, b"visitor"),
        Some((1, PERM_ACL_ADMIN))
    );
    assert_eq!(
        login_as(&mut w, &a, 12, b"reader"),
        Some((1, PERM_ACL_ADMIN))
    );
    assert!(entry(&w, &a).unwrap().is_saved());
    // A shared read-only entry logging in with the admin password becomes a saved admin.
    let r = Client::new(55);
    assert_eq!(
        login_as(&mut w, &r, 10, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    let before = acl_saved_bytes(&w);
    let fx_before = w.fx.len();
    assert_eq!(
        login_as(&mut w, &r, 11, b"password"),
        Some((1, PERM_ACL_ADMIN))
    );
    let e = entry(&w, &r).unwrap();
    assert!(!e.shared_login && e.is_saved() && e.is_admin());
    assert_eq!(acl_saved_bytes(&w), before + meshcore::acl::ACL_RECORD_SIZE);
    assert!(
        w.fx[fx_before..]
            .iter()
            .any(|f| f.1.save.contains(SaveMask::ACL)),
        "the new admin is written at once"
    );
}

#[test]
fn shared_login_never_evicts_a_saved_entry() {
    let (mut w, _c) = world_with_client();
    w.run(2);
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "reader",
    );
    // A full table of saved members.
    let members: Vec<Client> = (100..132).map(Client::new).collect();
    for m in &members {
        setperm(&mut w, m, PERM_ACL_READ_WRITE);
    }
    assert_eq!(w.nodes[0].role.handler().acl().len(), 32);
    // Neither a read-only nor a guest login gets in: no unsaved entry to evict.
    let r = Client::new(60);
    assert_eq!(login_as(&mut w, &r, 10, b"reader"), None);
    assert_eq!(login_as(&mut w, &r, 11, b""), None);
    assert!(entry(&w, &r).is_none());
    assert!(members.iter().all(|m| entry(&w, m).is_some()));
    // The admin password evicts the least active saved member (none is unsaved).
    w.nodes[0]
        .role
        .zc
        .inner_mut()
        .acl
        .get_client_mut(&members[0].pubk())
        .unwrap()
        .last_activity = 5;
    for m in &members[1..] {
        w.nodes[0]
            .role
            .zc
            .inner_mut()
            .acl
            .get_client_mut(&m.pubk())
            .unwrap()
            .last_activity = 50;
    }
    let a = Client::new(61);
    assert_eq!(
        login_as(&mut w, &a, 10, b"password"),
        Some((1, PERM_ACL_ADMIN))
    );
    assert!(entry(&w, &members[0]).is_none());
    // Make room with one shared entry: a later shared login evicts it, never a member.
    setperm(&mut w, &members[1], 0); // removes it
    let s1 = Client::new(62);
    assert_eq!(
        login_as(&mut w, &s1, 10, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    // A guest login may not evict the read-only one; another read-only login may.
    let s2 = Client::new(63);
    assert_eq!(login_as(&mut w, &s2, 10, b""), None);
    assert_eq!(
        login_as(&mut w, &s2, 11, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    assert!(entry(&w, &s1).is_none(), "the unsaved entry went");
    assert!(members[2..].iter().all(|m| entry(&w, m).is_some()));
    assert!(entry(&w, &a).unwrap().is_admin());
}

/// Fills the access list with guest logins from fresh keys `from..`, until it is full.
fn fill_with_guests(w: &mut World, from: u8) {
    let mut k = from;
    while w.nodes[0].role.handler().acl().len() < meshcore::acl::MAX_CLIENTS {
        login_as(w, &Client::new(k), 1, b"").expect("guest");
        k += 1;
    }
}

#[test]
fn guests_cannot_evict_read_only_sessions_and_an_evicted_one_cannot_be_replayed() {
    let (mut w, _c) = world_with_client();
    w.run(2);
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "reader",
    );
    // A read-only session, the first entry and as active as the guests that follow.
    let r = Client::new(60);
    assert_eq!(
        login_as(&mut w, &r, 10, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    fill_with_guests(&mut w, 100);
    // An outsider with the (blank) guest password logs in from fresh keys: only guests go.
    for k in 200..240 {
        login_as(&mut w, &Client::new(k), 1, b"").expect("evicts a guest");
        assert!(
            entry(&w, &r).is_some(),
            "guest {k} evicted the read-only session"
        );
    }
    // Another read-only login evicts it (the least active unsaved entry)...
    w.nodes[0]
        .role
        .zc
        .inner_mut()
        .acl
        .get_client_mut(&r.pubk())
        .unwrap()
        .last_activity = 0;
    assert_eq!(
        login_as(&mut w, &Client::new(61), 5, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    assert!(entry(&w, &r).is_none());
    // Guests churning through the full table, more of them than the ring has slots, cannot
    // push the read-only marks out of it.
    for k in 100..240 {
        login_as(&mut w, &Client::new(k), 2, b"").expect("evicts a guest");
    }
    // ...and its recorded login cannot re-create it: the marks it left are kept.
    assert_eq!(login_as(&mut w, &r, 10, b"reader"), None);
    assert_eq!(login_as(&mut w, &r, 9, b"reader"), None);
    assert!(entry(&w, &r).is_none());
    // A fresh login from it works, and starts from its old marks.
    assert_eq!(
        login_as(&mut w, &r, 11, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    assert_eq!(entry(&w, &r).unwrap().last_timestamp, 11);
}

#[test]
fn a_recorded_read_only_login_and_request_are_refused_after_a_reboot() {
    let (mut w, _) = world_epoch(EPOCH_OK);
    let set_ro = |w: &mut World| {
        set_cstr(
            &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
            "reader",
        );
    };
    set_ro(&mut w);
    let r = Client::new(60);
    let rep = w.nodes[0].pub_key();
    // No read-only login yet: no shared marks file.
    let mut w = reboot(w, EPOCH_OK);
    assert!(w.nodes[0].store.get("/repeater/acl_sh").is_none());
    set_ro(&mut w);
    let login = r.login(&rep, T0_RTC - 100, b"reader", ROUTE_TYPE_DIRECT);
    let t = w.t;
    w.inject(0, &login);
    w.run(400);
    assert_eq!(replies_to(&w, 0, &r, t).len(), 1, "logged in");
    assert!(answered(&mut w, &r, T0_RTC - 50));

    let mut w2 = reboot(w, EPOCH_OK);
    assert_eq!(
        &w2.nodes[0].store.get("/repeater/acl_sh").expect("written")[..4],
        b"EMS1"
    );
    set_ro(&mut w2);
    // The attacker replays the recorded login, then the recorded request: both refused (a
    // read-only login is not held to the clock floor, only to its own marks).
    let t = w2.t;
    w2.inject(0, &login);
    w2.run(400);
    assert!(replies_to(&w2, 0, &r, t).is_empty(), "replayed login");
    assert!(entry(&w2, &r).is_none());
    assert!(!answered(&mut w2, &r, T0_RTC - 50), "replayed request");
    // The user's next login and request work.
    assert_eq!(
        login_as(&mut w2, &r, T0_RTC - 40, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    assert!(answered(&mut w2, &r, T0_RTC - 30));
}

#[test]
fn blank_relogin_refreshes_last_activity() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    assert_eq!(entry(&w, &c).unwrap().last_activity, T0_RTC);
    w.nodes[0].rig.rtc.0 += 3600;
    assert_eq!(login_as(&mut w, &c, 101, b""), Some((1, PERM_ACL_ADMIN)));
    assert_eq!(entry(&w, &c).unwrap().last_activity, T0_RTC + 3600);
    // A replayed blank re-login is refused and does not move it.
    w.nodes[0].rig.rtc.0 += 10;
    assert_eq!(login_as(&mut w, &c, 101, b""), None);
    assert_eq!(entry(&w, &c).unwrap().last_activity, T0_RTC + 3600);
}

// ---------------------------------------------------------------------------------------------
// MeshCore 1.19: the UTF-8 text rule and ERR_EVENT_DIAG1
// ---------------------------------------------------------------------------------------------

/// A text datagram with raw text bytes (no NUL added).
fn raw_txt(c: &Client, rep: &Identity, ts: u32, flags: u8, text: &[u8]) -> Vec<u8> {
    let mut plain = ts.to_le_bytes().to_vec();
    plain.push(flags << 2);
    plain.extend_from_slice(text);
    c.datagram(rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT)
}

/// `err_events` of a GET_STATUS reply to `c` (offset 40 of the stats block).
fn err_events(w: &mut World, c: &Client, ts: u32) -> u16 {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.req(&rep, ts, &[0x01]));
    w.run(500);
    let b = &replies_to(w, 0, c, t)[0].1;
    u16::from_le_bytes([b[44], b[45]])
}

#[test]
fn an_admin_text_that_is_not_utf8_is_dropped_and_raises_diag1() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    assert_eq!(err_events(&mut w, &c, 101), 0);
    // A guest's bad text is not looked at (the text branch is admin only, as upstream).
    let g = Client::new(51);
    w.inject(0, &g.login(&rep, 1, b"", ROUTE_TYPE_DIRECT));
    w.run(400);
    w.inject(0, &raw_txt(&g, &rep, 2, TXT_TYPE_CLI_DATA, b"\x80ver\0"));
    w.run(1_000);
    assert_eq!(err_events(&mut w, &c, 102), 0);
    // A lone continuation byte, a cut sequence, a C0 control, a second byte after the NUL.
    for (i, bad) in [
        &b"\x80ver\0"[..],
        b"ver\xC3",
        b"v\x01er\0",
        b"ver\0\x05\x05",
    ]
    .into_iter()
    .enumerate()
    {
        w.nodes[0].role.mesh.reset_stats();
        let t = w.t;
        w.inject(
            0,
            &raw_txt(&c, &rep, 200 + i as u32, TXT_TYPE_CLI_DATA, bad),
        );
        w.run(1_500);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "{bad:?}: no CLI reply");
        assert_eq!(
            w.nodes[0]
                .role
                .handler()
                .acl()
                .get_client(&c.pubk())
                .unwrap()
                .last_timestamp,
            100,
            "{bad:?}: the mark did not move"
        );
        assert_eq!(err_events(&mut w, &c, 300 + i as u32), 0x0100, "{bad:?}");
    }
    // Serial stats show it too.
    let out = console(&mut w, 0, "stats-core");
    assert!(out.contains("\"errors\":256"), "{out}");
    // A plain legacy command with no ACK either; valid UTF-8 (and the attempt byte) still runs.
    w.nodes[0].role.mesh.reset_stats();
    let t = w.t;
    w.inject(0, &raw_txt(&c, &rep, 400, TXT_TYPE_PLAIN, b"ver\xFF\0"));
    w.run(1_500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    let t = w.t;
    w.inject(
        0,
        &raw_txt(&c, &rep, 401, TXT_TYPE_CLI_DATA, "v\u{e9}r\0".as_bytes()),
    );
    w.run(1_500);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1, "valid UTF-8 runs");
    let t = w.t;
    w.inject(0, &raw_txt(&c, &rep, 402, TXT_TYPE_PLAIN, b"ver\0\x05"));
    w.run(1_500);
    assert!(
        !replies_to(&w, 0, &c, t).is_empty(),
        "attempt byte after the NUL"
    );
    assert_eq!(
        err_events(&mut w, &c, 403),
        0x0100,
        "from the 0xFF text only"
    );
}

// ---------------------------------------------------------------------------------------------
// MeshCore 1.19: telemetry subscriptions
// ---------------------------------------------------------------------------------------------

fn subscribe_body(tag: u32, timeout: u16, deltas: &[u8]) -> Vec<u8> {
    let mut body = vec![0x08];
    body.extend_from_slice(&tag.to_le_bytes());
    body.extend_from_slice(&timeout.to_le_bytes());
    body.push(0);
    body.push(deltas.len() as u8);
    body.extend_from_slice(deltas);
    body
}

/// Pushes (RESPONSE frames starting with `tag`) node 0 sent to `c` since `t`.
fn pushes(w: &World, c: &Client, tag: u32, t: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    let rep = w.nodes[0].pub_key();
    w.frames_from(0, t)
        .into_iter()
        .filter(|a| World::type_of(&a.2) == PAYLOAD_TYPE_RESPONSE)
        .filter_map(|a| c.open(&rep, &a.2).map(|d| (a.2.clone(), d)))
        .filter(|(_, d)| d[..4] == tag.to_le_bytes())
        .collect()
}

/// The reply body to a request `body` from `c` at `ts`, if any.
fn request(w: &mut World, c: &Client, ts: u32, body: &[u8]) -> Option<Vec<u8>> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.req(&rep, ts, body));
    w.run(500);
    replies_to(w, 0, c, t).into_iter().next().map(|r| r.1)
}

/// LPP record types of a buffer.
fn lpp_types(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 2 < b.len() && b[i] != 0 {
        v.push(b[i + 1]);
        i += 2 + meshcore::lpp::LppData::data_size(b[i + 1]);
    }
    v
}

/// Channel 1 voltage, minimum delta 0.05 V.
const VOLT_DELTA: [u8; 4] = [1, meshcore::lpp::LPP_VOLTAGE, 0, 5];

/// One reading interval later.
fn next_reading(w: &mut World) -> u32 {
    let t = w.t;
    w.nodes[0].rig.rtc.0 += SENSOR_READ_INTERVAL_SECS;
    w.run(100);
    t
}

#[test]
fn subscribe_needs_read_only_and_answers_with_the_capped_timeout_and_scope() {
    let (mut w, a) = world_with_client();
    w.run(2);
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "reader",
    );
    let (g, r) = (Client::new(70), Client::new(71));
    login_as(&mut w, &g, 1, b"").expect("guest");
    login_as(&mut w, &r, 1, b"reader").expect("read-only");
    admin_login(&mut w, 0, &a, 100);
    // No scope yet (no request region, no default region): refused, expiry 0.
    let b = request(&mut w, &r, 2, &subscribe_body(9, 600, &VOLT_DELTA)).expect("reply");
    assert_eq!(&b[..8], &[2, 0, 0, 0, 0, 0, 0, 0]);
    let _ = console(&mut w, 0, "region default #team");
    // A guest gets no reply (it is not answerable, so the mark does not move either).
    assert!(request(&mut w, &g, 3, &subscribe_body(9, 600, &VOLT_DELTA)).is_none());
    assert!(request(&mut w, &g, 4, &[0x09]).is_none());
    // Read-only: granted, with the timeout capped at an hour and the scope's name.
    let b = request(&mut w, &r, 3, &subscribe_body(9, 5000, &VOLT_DELTA)).expect("reply");
    assert_eq!(&b[4..6], &TELEM_SUBSCRIBE_MAX_SECS.to_le_bytes());
    assert_eq!(&b[6..8], &[0, 0]);
    assert_eq!(&b[8..13], b"#team");
    let e = entry(&w, &r).unwrap();
    assert_eq!(e.sensor_expiry(), T0_RTC + 3600);
    assert_eq!(e.extra.sensor.push_tag, 9);
    // A delta list outside 3..=14 bytes is refused.
    for bad in [&[1u8, 2][..], &[0u8; 15][..]] {
        let b = request(
            &mut w,
            &a,
            101 + bad.len() as u32,
            &subscribe_body(1, 60, bad),
        )
        .expect("reply");
        assert_eq!(&b[4..8], &[0, 0, 0, 0], "{} bytes", bad.len());
    }
    // A subscribe shorter than its 8-byte header (an exact plaintext, as a v2 envelope can
    // carry) is not answered.
    let t = w.t;
    let mut d = 120u32.to_le_bytes().to_vec();
    d.extend_from_slice(&[0x08, 1, 2, 3, 4, 5, 6, 7]);
    w.nodes[0].deliver(PAYLOAD_TYPE_REQ, &a, &d);
    w.run(800);
    assert!(replies_to(&w, 0, &a, t).is_empty());
    // Unsubscribe clears it; the reply is 8 zero bytes and 2 random ones.
    let b = request(&mut w, &r, 5, &[0x09]).expect("reply");
    assert!(b.len() >= 14);
    assert_eq!(&b[4..12], &[0; 8]);
    let e = entry(&w, &r).unwrap();
    assert_eq!(
        (e.extra.sensor, e.sensor_expiry()),
        (meshcore::acl::SensorExtra::default(), 0)
    );
}

#[test]
fn subscribers_get_pushes_on_change_and_read_only_ones_no_location() {
    let (mut w, a) = world_with_client();
    w.run(2);
    set_cstr(
        &mut w.nodes[0].role.zc.inner_mut().prefs.ro_password,
        "reader",
    );
    w.nodes[0].rig.board.location = Some((47.5, 19.04, 120.0));
    let r = Client::new(71);
    admin_login(&mut w, 0, &a, 100);
    login_as(&mut w, &r, 1, b"reader").expect("read-only");
    let _ = console(&mut w, 0, "region default #team");
    let team = TransportKey::from_name(b"#team");
    // No subscriber: nothing is read (no GPS query every minute).
    w.nodes[0].rig.board.temp_reads = 0;
    next_reading(&mut w);
    assert!(w.nodes[0].role.handler().next_read_ms.is_none());

    request(&mut w, &a, 200, &subscribe_body(0xA, 600, &VOLT_DELTA)).expect("admin");
    request(&mut w, &r, 2, &subscribe_body(0xB, 600, &VOLT_DELTA)).expect("read-only");
    // A shared read-only login may not watch the position (unlike upstream, as the sensor).
    let gps = [1, meshcore::lpp::LPP_GPS, 0, 0, 0x27, 0x10, 0, 0, 0, 0, 0];
    let b = request(&mut w, &r, 3, &subscribe_body(0xC, 600, &gps)).expect("reply");
    assert_eq!(&b[4..8], &[0, 0, 0, 0]);
    request(&mut w, &r, 4, &subscribe_body(0xB, 600, &VOLT_DELTA)).expect("read-only again");
    assert!(w.nodes[0].role.handler().next_read_ms.is_some());

    // The first reading pushes to both (nothing snapshotted yet), as a flood in the scope.
    let t = next_reading(&mut w);
    let pa = pushes(&w, &a, 0xA, t);
    let pr = pushes(&w, &r, 0xB, t);
    assert_eq!((pa.len(), pr.len()), (1, 1));
    let pkt = parse(&pa[0].0);
    assert_eq!(pkt.route_type(), ROUTE_TYPE_TRANSPORT_FLOOD);
    assert_eq!(pkt.transport_codes[0], team.calc_packet_code(&pkt));
    use meshcore::lpp::{LPP_GPS, LPP_TEMPERATURE, LPP_VOLTAGE};
    assert_eq!(
        lpp_types(&pa[0].1[8..]),
        [LPP_VOLTAGE, LPP_GPS, LPP_TEMPERATURE]
    );
    assert_eq!(
        lpp_types(&pr[0].1[8..]),
        [LPP_VOLTAGE, LPP_TEMPERATURE],
        "no location for a shared read-only login"
    );
    assert_eq!(&pa[0].1[8..12], &[1, LPP_VOLTAGE, 0x01, 0x90]);

    // Under the delta: nothing; over it: a push with the new reading.
    w.nodes[0].rig.board.battery_mv = Some(3960);
    let t = next_reading(&mut w);
    assert!(pushes(&w, &a, 0xA, t).is_empty());
    w.nodes[0].rig.board.battery_mv = Some(3900);
    let t = next_reading(&mut w);
    let pa = pushes(&w, &a, 0xA, t);
    assert_eq!(pa.len(), 1);
    assert_eq!(&pa[0].1[8..12], &[1, LPP_VOLTAGE, 0x01, 0x86]);
    // A known path: direct.
    {
        let e = w.nodes[0]
            .role
            .zc
            .inner_mut()
            .acl
            .get_client_mut(&a.pubk())
            .unwrap();
        e.out_path[0] = 0x55;
        e.out_path_len = 1;
    }
    w.nodes[0].rig.board.battery_mv = Some(3800);
    let t = next_reading(&mut w);
    let pa = pushes(&w, &a, 0xA, t);
    assert!(parse(&pa[0].0).is_route_direct());
    // Unsubscribed and expired subscriptions get nothing.
    request(&mut w, &a, 201, &[0x09]).expect("unsubscribe");
    w.nodes[0].rig.board.battery_mv = Some(3500);
    w.nodes[0].rig.rtc.0 += 600;
    let t = next_reading(&mut w);
    assert!(pushes(&w, &a, 0xA, t).is_empty());
    assert!(pushes(&w, &r, 0xB, t).is_empty());
    assert!(w.nodes[0].role.handler().next_read_ms.is_none());
}

#[test]
fn a_new_shared_password_ends_the_sessions_it_opened() {
    let (mut w, _c) = world_with_client();
    w.run(2);
    let _ = console(&mut w, 0, "set ro.password reader");
    let (r, g, m) = (Client::new(70), Client::new(71), Client::new(72));
    assert_eq!(
        login_as(&mut w, &r, 10, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    assert_eq!(login_as(&mut w, &g, 10, b""), Some((0, PERM_ACL_GUEST)));
    setperm(&mut w, &m, PERM_ACL_READ_ONLY);
    assert_eq!(
        login_as(&mut w, &m, 10, b"reader"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    // The same password again changes nothing.
    assert!(console(&mut w, 0, "set ro.password reader").contains("OK"));
    assert!(entry(&w, &r).is_some());
    // A new read-only password ends the shared read-only session only: a blank re-login
    // cannot keep it alive.
    assert!(console(&mut w, 0, "set ro.password other").contains("OK"));
    assert!(entry(&w, &r).is_none());
    // (A blank login is now only a guest login: the guest password is still blank.)
    assert_eq!(login_as(&mut w, &r, 11, b""), Some((0, PERM_ACL_GUEST)));
    assert!(entry(&w, &g).is_some());
    assert!(entry(&w, &m).is_some(), "a saved read-only member stays");
    // A new guest password ends the guest sessions.
    let out = console(&mut w, 0, "set guest.password visitor");
    assert!(out.contains("OK"), "{out}");
    assert_eq!(
        crate::prefs::cstr_bytes(&w.nodes[0].role.zc.inner().prefs.guest_password),
        b"visitor"
    );
    assert!(entry(&w, &g).is_none());
    assert_eq!(login_as(&mut w, &g, 11, b""), None);
    assert!(entry(&w, &m).is_some());
    // The old passwords no longer work; the new ones do.
    assert_eq!(login_as(&mut w, &r, 12, b"reader"), None);
    assert_eq!(
        login_as(&mut w, &r, 13, b"other"),
        Some((0, PERM_ACL_READ_ONLY))
    );
}

#[test]
fn telemetry_requests_query_the_sensors_with_the_permission_mask() {
    use meshcore::lpp::{LPP_GPS, LPP_TEMPERATURE, LPP_VOLTAGE};
    let (mut w, a) = world_with_client();
    w.run(2);
    let _ = console(&mut w, 0, "set ro.password reader");
    w.nodes[0].rig.board.location = Some((47.5, 19.04, 120.0));
    let (g, r) = (Client::new(70), Client::new(71));
    admin_login(&mut w, 0, &a, 100);
    login_as(&mut w, &g, 1, b"").expect("guest");
    login_as(&mut w, &r, 1, b"reader").expect("read-only");
    // An admin gets the board's sensors, the location included...
    let b = request(&mut w, &a, 200, &[0x03, 0x00]).expect("admin");
    assert_eq!(lpp_types(&b[4..]), [LPP_VOLTAGE, LPP_GPS, LPP_TEMPERATURE]);
    assert_eq!(&b[4..8], &[1, LPP_VOLTAGE, 0x01, 0x90]);
    // ...unless the request leaves the location out (the inverse mask byte).
    let b = request(&mut w, &a, 201, &[0x03, 0x02]).expect("admin");
    assert_eq!(lpp_types(&b[4..]), [LPP_VOLTAGE, LPP_TEMPERATURE]);
    // A guest gets the base telemetry only, a shared read-only login no location.
    let b = request(&mut w, &g, 2, &[0x03, 0x00]).expect("guest");
    assert_eq!(lpp_types(&b[4..]), [LPP_VOLTAGE, LPP_TEMPERATURE]);
    let b = request(&mut w, &r, 2, &[0x03, 0x00]).expect("read-only");
    assert_eq!(lpp_types(&b[4..]), [LPP_VOLTAGE, LPP_TEMPERATURE]);
    // A saved read-only member (setperm) sees the location.
    let m = Client::new(72);
    setperm(&mut w, &m, PERM_ACL_READ_ONLY);
    let b = request(&mut w, &m, 2, &[0x03, 0x00]).expect("member");
    assert_eq!(lpp_types(&b[4..]), [LPP_VOLTAGE, LPP_GPS, LPP_TEMPERATURE]);
}

#[test]
fn a_new_subscribe_keeps_the_snapshot_of_the_last_push() {
    let (mut w, a) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &a, 100);
    let _ = console(&mut w, 0, "region default #team");
    request(&mut w, &a, 200, &subscribe_body(0xA, 600, &VOLT_DELTA)).expect("subscribe");
    let t = next_reading(&mut w);
    assert_eq!(pushes(&w, &a, 0xA, t).len(), 1, "the first reading");
    // Subscribing again (a renewal) keeps the snapshot, as upstream: an unchanged reading
    // pushes nothing.
    request(&mut w, &a, 201, &subscribe_body(0xA, 600, &VOLT_DELTA)).expect("renew");
    assert_eq!(
        &entry(&w, &a).unwrap().extra.sensor.prev_telem[..4],
        &[1, meshcore::lpp::LPP_VOLTAGE, 0x01, 0x90]
    );
    let t = next_reading(&mut w);
    assert!(pushes(&w, &a, 0xA, t).is_empty());
}

#[test]
fn shared_logins_hold_at_most_four_subscriptions() {
    let (mut w, a) = world_with_client();
    w.run(2);
    let _ = console(&mut w, 0, "set ro.password reader");
    let _ = console(&mut w, 0, "region default #team");
    admin_login(&mut w, 0, &a, 100);
    let rs: Vec<Client> = (80..86).map(Client::new).collect();
    for r in &rs {
        login_as(&mut w, r, 1, b"reader").expect("read-only");
    }
    let cap = crate::roles::server::telemetry::MAX_SHARED_SUBSCRIPTIONS;
    for (i, r) in rs.iter().enumerate() {
        let b = request(&mut w, r, 2, &subscribe_body(1, 600, &VOLT_DELTA)).expect("reply");
        let granted = b[4..6] != [0, 0];
        assert_eq!(granted, i < cap, "shared subscriber {i}");
    }
    // A subscriber may renew its own; an admin is not counted or held to the cap.
    let b = request(&mut w, &rs[0], 3, &subscribe_body(1, 600, &VOLT_DELTA)).expect("reply");
    assert_ne!(&b[4..6], &[0, 0]);
    let b = request(&mut w, &a, 200, &subscribe_body(1, 600, &VOLT_DELTA)).expect("reply");
    assert_ne!(&b[4..6], &[0, 0]);
    // One unsubscribes (or expires): another shared login may take the place.
    request(&mut w, &rs[1], 4, &[0x09]).expect("unsubscribe");
    let b = request(&mut w, &rs[5], 3, &subscribe_body(1, 600, &VOLT_DELTA)).expect("reply");
    assert_ne!(&b[4..6], &[0, 0]);
    w.nodes[0].rig.rtc.0 += 601;
    let b = request(&mut w, &rs[4], 3, &subscribe_body(1, 600, &VOLT_DELTA)).expect("reply");
    assert_ne!(&b[4..6], &[0, 0], "the others expired");
}

#[test]
fn a_short_delta_list_is_checked_for_gps_as_stored() {
    let (mut w, _a) = world_with_client();
    w.run(2);
    let _ = console(&mut w, 0, "set ro.password reader");
    let _ = console(&mut w, 0, "region default #team");
    let r = Client::new(71);
    login_as(&mut w, &r, 1, b"reader").expect("read-only");
    // An exact plaintext (as a v2 envelope carries) that claims 11 delta bytes but sends only
    // the GPS record's channel and type: the stored, zero-padded list watches the position.
    let mut d = 2u32.to_le_bytes().to_vec();
    d.extend_from_slice(&subscribe_body(1, 600, &[1, meshcore::lpp::LPP_GPS]));
    let n = d.len();
    d[n - 3] = 11; // min_deltas_len
    let t = w.t;
    w.nodes[0].deliver(PAYLOAD_TYPE_REQ, &r, &d);
    w.run(800);
    let b = &replies_to(&w, 0, &r, t)[0].1;
    assert_eq!(&b[4..8], &[0, 0, 0, 0], "refused");
    assert_eq!(entry(&w, &r).unwrap().extra.sensor.min_deltas_len, 0);
}

#[test]
fn an_idle_repeater_pushes_within_a_reading_interval_of_a_subscribe() {
    let (mut w, a) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &a, 100);
    let _ = console(&mut w, 0, "region default #team");
    let rep = w.nodes[0].pub_key();
    // Drive the node as the firmware does: wake only when it asks to, the RTC following the
    // monotonic clock, and no other traffic.
    let node = &mut w.nodes[0];
    let mut now = w.t + 1_000;
    node.rig.rtc.0 += 1;
    let _ = node.radio().push_rx(
        &a.req(&rep, 200, &subscribe_body(0xA, 600, &VOLT_DELTA)),
        32,
        -70,
    );
    let start_rtc = node.rig.rtc.0;
    let start = now;
    // The pass that grants the subscription also arms the reading: it does not rely on a later
    // wake (the reply's transmission) to notice the subscription.
    let _ = node.step(now);
    assert!(node.role.handler().has_subscribers(start_rtc));
    assert!(node.role.handler().next_read_ms.is_some());
    let mut pushed_at = None;
    for _ in 0..200 {
        let _ = node.step(now);
        let mut frames = Vec::new();
        while let Some(f) = node.radio().tx_log.pop_front() {
            frames.push(f.to_vec());
        }
        if frames.iter().any(|f| {
            World::type_of(f) == PAYLOAD_TYPE_RESPONSE
                && a.open(&rep, f)
                    .is_some_and(|d| d[..4] == 0xAu32.to_le_bytes())
        }) {
            pushed_at = Some(now);
            break;
        }
        let Some(next) = node.role.next_deadline(now) else {
            break; // asleep with nothing to wake for: the reading never comes
        };
        let next = next.max(now + 1);
        node.rig.rtc.0 = start_rtc + (next - start) / 1000;
        now = next;
    }
    let at = pushed_at.expect("a push with no other traffic");
    assert!(
        at - start <= 61_000,
        "first push {} ms after the subscribe",
        at - start
    );
}

// ---------------------------------------------------------------------------------------------
// Light sleep (`get pm`, `powersaving`)
// ---------------------------------------------------------------------------------------------

#[test]
fn light_sleep_commands_reach_the_board_and_a_build_without_it_says_so() {
    use crate::cli::PowerSaving;
    // No light sleep (the nRF boards): the stored setting only, and `get pm` refuses.
    let mut n = Node::new(31);
    assert!(cli(&mut n, 100, "get pm").contains("Error: no light sleep on this build"));
    assert!(cli(&mut n, 200, "powersaving on").contains("on - Immediate effect"));
    assert_eq!(n.rig.board.pm_set, None);

    // A light-sleep build: the board's statistics, its awake window, and the setting applied.
    let mut c = cfg();
    c.cli_caps.power_saving = PowerSaving::LightSleep;
    let mut n = Node::boot_cfg(32, configured_store(), 0, 0, &c).0;
    n.rig.board.pm_text = Some("> on asleep 87.3% awake 12s of 98s");
    assert!(cli(&mut n, 100, "get pm").contains("> on asleep 87.3% awake 12s of 98s"));
    n.rig.board.pm_window_s = 540;
    assert!(cli(&mut n, 200, "powersaving on").contains("on - After 540 s (console window)"));
    assert_eq!(n.rig.board.pm_set, Some(true));
    assert_eq!(n.role.zc.inner().prefs.powersaving_enabled, 1);
    n.rig.board.pm_window_s = 0;
    assert!(cli(&mut n, 300, "powersaving on").contains("on - Immediate effect"));
    assert!(cli(&mut n, 400, "powersaving off").contains("off"));
    assert_eq!(n.rig.board.pm_set, Some(false));
    assert_eq!(n.role.zc.inner().prefs.powersaving_enabled, 0);
    assert!(cli(&mut n, 500, "powersaving").contains("off"));
}

// ---------------------------------------------------------------------------------------------
// Admins and wrong clocks
// ---------------------------------------------------------------------------------------------

/// Sends a remote command dated `ts`; the text of the reply, if one came.
fn remote_cli(w: &mut World, c: &Client, ts: u32, cmd: &str) -> Option<std::string::String> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.txt(&rep, ts, TXT_TYPE_CLI_DATA, cmd));
    w.run(1_500);
    let (_, d) = replies_to(w, 0, c, t).into_iter().next()?;
    Some(std::string::String::from_utf8_lossy(c_str(&d[5..])).into_owned())
}

/// Whether an admin login dated `ts` is answered.
fn login_answered(w: &mut World, c: &Client, ts: u32) -> bool {
    let t = w.t;
    admin_login(w, 0, c, ts);
    !replies_to(w, 0, c, t).is_empty()
}

#[test]
fn a_mistyped_remote_time_can_be_put_right() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    assert!(login_answered(&mut w, &c, T0_RTC - 100));
    // Milliseconds: the number wraps to a date in 2079. The reply is as before.
    assert_eq!(
        remote_cli(&mut w, &c, T0_RTC, "time 1798761600000").as_deref(),
        Some("OK - clock set: 07:04 - 23/10/2079 UTC")
    );
    // The author's correction and another admin with a right clock are both taken.
    let fix = std::format!("time {}", T0_RTC + 60);
    let r = remote_cli(&mut w, &c, T0_RTC + 60, &fix).expect("the correction is answered");
    assert!(r.starts_with("OK - clock slewing back "), "{r}");
    assert!(login_answered(&mut w, &Client::new(77), T0_RTC + 100));
    // The floor still stands: a login recorded two hours ago is refused.
    assert!(!login_answered(&mut w, &Client::new(78), T0_RTC - 7_200));
    // The console keeps its meaning: its time moves the floor.
    let _ = console(&mut w, 0, &std::format!("time {}", T0_RTC + 86_400));
    assert!(!login_answered(&mut w, &Client::new(79), T0_RTC + 200));
    assert!(login_answered(&mut w, &Client::new(79), T0_RTC + 86_400));
}

/// Signs `c` in once with its clock a year ahead: from then on the right time is refused.
fn lock_out_by_a_clock_a_year_ahead(w: &mut World, c: &Client) {
    assert!(login_answered(w, c, T0_RTC + 365 * 86_400));
    assert!(!login_answered(w, c, T0_RTC + 100));
}

#[test]
fn a_local_setperm_0_lowers_the_replay_marks_to_the_trusted_time() {
    // `now`: the test clock stands still, so the trusted time is the boot time.
    let now = T0_RTC;
    let (mut w, c) = world_epoch(EPOCH_OK);
    lock_out_by_a_clock_a_year_ahead(&mut w, &c);
    let out = console(&mut w, 0, &std::format!("setperm {} 0", c.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    assert!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .is_none()
    );
    // The saved list has the lower marks too.
    let mut w = reboot(w, EPOCH_OK);
    assert!(
        !login_answered(&mut w, &c, now),
        "not below the trusted time"
    );
    assert!(login_answered(&mut w, &c, now + 200));
    // From here on the new marks hold.
    assert!(!login_answered(&mut w, &c, now + 150));
    // A mark that is not ahead of the trusted time does not move: the login recorded before the
    // removal stays refused.
    let d = Client::new(78);
    assert!(login_answered(&mut w, &d, now - 50));
    let out = console(&mut w, 0, &std::format!("setperm {} 0", d.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    assert!(!login_answered(&mut w, &d, now - 50), "a recorded login");
    assert!(login_answered(&mut w, &d, now - 49));
}

#[test]
fn a_local_setperm_0_forgets_the_replay_marks_without_a_trusted_time() {
    let (mut w, c) = world_epoch(0);
    lock_out_by_a_clock_a_year_ahead(&mut w, &c);
    let out = console(&mut w, 0, &std::format!("setperm {} 0", c.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    // The saved list has forgotten them too.
    let mut w = reboot(w, 0);
    assert!(login_answered(&mut w, &c, T0_RTC - 365 * 86_400));
}

#[test]
fn a_remote_setperm_0_lowers_the_replay_marks_to_the_trusted_time() {
    // `now`: the test clock stands still, so the trusted time is the boot time.
    let now = T0_RTC;
    let (mut w, c) = world_epoch(EPOCH_OK);
    let admin = Client::new(77);
    assert!(login_answered(&mut w, &admin, now - 100));
    lock_out_by_a_clock_a_year_ahead(&mut w, &c);
    let line = std::format!("setperm {} 0", c.hex());
    assert_eq!(
        remote_cli(&mut w, &admin, now + 1, &line).as_deref(),
        Some("OK")
    );
    let mut w = reboot(w, EPOCH_OK);
    assert!(
        !login_answered(&mut w, &c, now),
        "not below the trusted time"
    );
    assert!(login_answered(&mut w, &c, now + 200));
    // A mark that is not ahead of the trusted time does not move: the login recorded before the
    // removal stays refused.
    let d = Client::new(78);
    assert!(login_answered(&mut w, &d, now - 50));
    let line = std::format!("setperm {} 0", d.hex());
    assert_eq!(
        remote_cli(&mut w, &admin, now + 2, &line).as_deref(),
        Some("OK")
    );
    assert!(!login_answered(&mut w, &d, now - 50), "a recorded login");
    assert!(login_answered(&mut w, &d, now - 49));
}

#[test]
fn a_remote_setperm_0_keeps_the_replay_marks_at_the_admins_own_time() {
    // The node's trusted time is a day behind the admin's clock.
    let now = T0_RTC + 86_400;
    let (mut w, c) = world_epoch(EPOCH_OK);
    let admin = Client::new(77);
    assert!(login_answered(&mut w, &admin, now - 100));
    lock_out_by_a_clock_a_year_ahead(&mut w, &c);
    let line = std::format!("setperm {} 0", c.hex());
    assert_eq!(
        remote_cli(&mut w, &admin, now, &line).as_deref(),
        Some("OK")
    );
    // What was recorded of the client before the removal stays refused.
    assert!(!login_answered(&mut w, &c, now - 50), "a recorded login");
    assert!(!login_answered(&mut w, &c, now));
    assert!(login_answered(&mut w, &c, now + 1));
}

#[test]
fn a_remote_setperm_0_keeps_the_replay_marks_without_a_trusted_time() {
    let (mut w, c) = world_epoch(0);
    let admin = Client::new(77);
    assert!(login_answered(&mut w, &admin, T0_RTC - 100));
    lock_out_by_a_clock_a_year_ahead(&mut w, &c);
    let line = std::format!("setperm {} 0", c.hex());
    assert_eq!(
        remote_cli(&mut w, &admin, T0_RTC, &line).as_deref(),
        Some("OK")
    );
    assert!(!login_answered(&mut w, &c, T0_RTC + 200));
}

#[test]
fn removing_a_guest_takes_no_other_clients_replay_marks() {
    // A guest whose clock was right, and one whose clock was a year ahead.
    for ts in [T0_RTC - 50, T0_RTC + 365 * 86_400] {
        let (mut w, c) = world_epoch(EPOCH_OK);
        let acl = &mut w.nodes[0].role.zc.inner_mut().acl;
        let others = fill_forgotten_marks(acl, 500);
        let guest = acl.put_shared_client(c.id.identity(), PERM_ACL_GUEST);
        guest.expect("room in the table").last_timestamp = ts;
        let out = console(&mut w, 0, &std::format!("setperm {} 0", c.hex()));
        assert!(out.ends_with("-> OK\r\n"), "{out:?}");
        let acl = w.nodes[0].role.handler().acl();
        assert_eq!(acl.len(), 0);
        assert!(others.iter().all(|k| acl.forgotten_timestamp(k) == 500));
    }
}

// ---------------------------------------------------------------------------------------------
// Replies to requests that came over a long path
// ---------------------------------------------------------------------------------------------

/// Sends the request body `body` as from `c` over `path` (hash size, hops; `None`: direct) and
/// returns the one reply's plain text. A flood must be answered with a path return.
fn ask(w: &mut World, c: &Client, ts: u32, body: &[u8], path: Option<(u8, u8)>) -> Vec<u8> {
    let rep = w.nodes[0].pub_key();
    let mut f = c.req(&rep, ts, body);
    if let Some((hash_size, hops)) = path {
        f = as_flood(&f, hash_size, hops);
    }
    let t = w.t;
    w.inject(0, &f);
    w.run(2500);
    if path.is_some() {
        // An advert timer may fire meanwhile.
        let sent: Vec<_> = w
            .frames_from(0, t)
            .into_iter()
            .map(|a| World::type_of(&a.2))
            .filter(|&ty| ty != PAYLOAD_TYPE_ADVERT)
            .collect();
        assert_eq!(sent, [PAYLOAD_TYPE_PATH], "{path:?}");
    }
    let mut got = replies_to(w, 0, c, t);
    assert_eq!(got.len(), 1, "{body:02x?} over {path:?}");
    let reply = got.remove(0).1;
    assert_eq!(&reply[..4], &ts.to_le_bytes());
    reply
}

/// The paths of [`PATHS`] and a direct request, with the most bytes each reply may have.
fn all_paths() -> impl Iterator<Item = (Option<(u8, u8)>, usize)> {
    PATHS
        .into_iter()
        .map(|(h, n, max)| (Some((h, n)), max))
        .chain([(None, direct_max())])
}

#[test]
fn the_neighbour_list_holds_the_entries_that_fit_and_pages_on() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    for (i, n) in w.nodes[0]
        .role
        .zc
        .inner_mut()
        .neighbours
        .iter_mut()
        .take(20)
        .enumerate()
    {
        n.pub_key = [i as u8 + 1; 32];
        n.heard_timestamp = i as u32 + 1;
        n.snr = i as i8;
    }
    let mut ts = 200;
    for (path, max) in all_paths() {
        let mut offset = 0u16;
        while offset < 20 {
            ts += 1;
            // Version 0, up to 255 entries from `offset`, oldest first, 4-byte key prefixes.
            let [lo, hi] = offset.to_le_bytes();
            let r = ask(&mut w, &c, ts, &[0x06, 0, 255, lo, hi, 1, 4], path);
            let fit = (max - 8).min(130) / 9;
            let sent = fit.min(usize::from(20 - offset));
            assert_eq!(u16::from_le_bytes([r[4], r[5]]), 20, "total");
            assert_eq!(
                usize::from(u16::from_le_bytes([r[6], r[7]])),
                sent,
                "count over {path:?}"
            );
            for (k, e) in r[8..8 + 9 * sent].chunks(9).enumerate() {
                let i = offset as u8 + k as u8;
                assert_eq!(&e[..4], &[i + 1; 4]);
                assert_eq!(e[8], i);
            }
            assert!(r[8 + 9 * sent..].iter().all(|&b| b == 0), "nothing more");
            offset += sent as u16;
        }
    }
}

#[test]
fn the_access_list_holds_the_entries_that_fit() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    for seed in 100..129 {
        let id = Client::new(seed).id;
        let acl = &mut w.nodes[0].role.zc.inner_mut().acl;
        acl.put_client(id.identity(), 0).expect("room").permissions = PERM_ACL_READ_WRITE;
    }
    let want: Vec<u8> = w.nodes[0]
        .role
        .handler()
        .acl()
        .iter()
        .flat_map(|e| [&e.id.pub_key[..6], &[e.permissions]].concat())
        .collect();
    assert_eq!(want.len(), 30 * 7);
    for (ts, (path, max)) in (200..).zip(all_paths()) {
        let r = ask(&mut w, &c, ts, &[0x05, 0, 0], path);
        let n = (max - 4) / 7 * 7;
        assert_eq!(&r[4..4 + n], &want[..n], "{path:?}");
        assert!(r[4 + n..].iter().all(|&b| b == 0), "{path:?}");
    }
}

#[test]
fn telemetry_holds_the_records_that_fit() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    w.nodes[0].rig.board.extra_temperatures = 50;
    for (ts, (path, max)) in (200..).zip(all_paths()) {
        let r = ask(&mut w, &c, ts, &[0x03, 0], path);
        // The voltage, then as many 4-byte temperature records as the rest holds.
        let sensors = (max - 8) / 4;
        assert_eq!(&r[4..8], &[1, LPP_VOLTAGE, 0x01, 0x90]);
        for (i, rec) in r[8..8 + 4 * sensors].chunks(4).enumerate() {
            assert_eq!(rec, [2 + i as u8, 103, 0, 200], "{path:?}");
        }
        assert!(r[8 + 4 * sensors..].iter().all(|&b| b == 0), "{path:?}");
    }
}

#[test]
fn a_long_owner_info_is_answered_over_every_path() {
    let (mut w, c) = world_with_client();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let prefs = &mut w.nodes[0].role.zc.inner_mut().prefs;
    set_cstr(&mut prefs.node_name, &"n".repeat(31));
    set_cstr(&mut prefs.owner_info, &"o".repeat(119));
    let mut full = Vec::new();
    for (ts, (path, max)) in (200..).zip(all_paths()) {
        let r = ask(&mut w, &c, ts, &[0x07], path);
        if full.is_empty() {
            let version = w.nodes[0].role.handler().fw_version();
            full = std::format!("{version}\n{}\n{}", "n".repeat(31), "o".repeat(119)).into_bytes();
        }
        let n = full.len().min(max - 4);
        assert_eq!(&r[4..4 + n], &full[..n], "{path:?}");
        assert!(r[4 + n..].iter().all(|&b| b == 0), "{path:?}");
    }
}

/// The replies of a fixed size fit behind the longest path.
#[test]
fn fixed_size_replies_are_sent_over_every_path() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    for (ts, (hash_size, hops, _)) in (100..).step_by(10).zip(PATHS) {
        let t = w.t;
        let login = c.login(&rep, ts, b"password", ROUTE_TYPE_DIRECT);
        w.inject(0, &as_flood(&login, hash_size, hops));
        w.run(2500);
        let r = replies_to(&w, 0, &c, t);
        assert_eq!(r.len(), 1, "login over {hops} hops");
        assert_eq!(r[0].1[6], 1);
        let status = ask(&mut w, &c, ts + 1, &[0x01], Some((hash_size, hops)));
        assert_eq!(u16::from_le_bytes([status[4], status[5]]), 4000);
    }
}

/// An anonymous region list (direct requests only) holds the whole names that a datagram
/// carries.
#[test]
fn a_long_region_list_is_answered_with_whole_names() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    let names: Vec<_> = (0..20).map(|i| std::format!("region{i:04}")).collect();
    for name in &names {
        console(&mut w, 0, &std::format!("region put {name}"));
        console(&mut w, 0, &std::format!("region allowf {name}"));
    }
    let mut plain = T0_RTC.to_le_bytes().to_vec();
    plain.extend_from_slice(&[0x01, 0]);
    let mut payload = vec![rep.pub_key[0]];
    payload.extend_from_slice(&c.pubk());
    let mut ct = [0u8; 200];
    let n = encrypt_then_mac(&c.secret(&rep), &mut ct, &plain);
    payload.extend_from_slice(&ct[..n]);
    let t = w.t;
    let frame = build(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_ANON_REQ,
        None,
        &[],
        &payload,
    );
    w.inject(0, &frame);
    w.run(2500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let list = core::str::from_utf8(c_str(&r[0].1[8..])).expect("text");
    let got: Vec<_> = list.split(',').collect();
    // `*` and 14 names of 10 bytes and a comma in the 159 bytes after the clock.
    assert_eq!(got[0], "*");
    assert_eq!(got[1..], names[..14]);
}
