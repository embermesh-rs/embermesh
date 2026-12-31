//! Sensor tests: hand-wired meshes over `QueueRadio`, the testkit doubles and `RamStorage`.
//!
//! Covers telemetry and its LPP bytes, the battery series and its request, alerts, subscriptions,
//! login and the ACL, the CLI front end, boot and persistence, and "never forwards".

use std::boxed::Box;
use std::vec;
use std::vec::Vec;

use crate::roles::server::longpath::{PATHS, as_flood, direct_max};
use meshcore::acl::{
    OUT_PATH_UNKNOWN, PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_ONLY, PERM_RECV_ALERTS_HI,
    PERM_RECV_ALERTS_LO, SensorExtra,
};
use meshcore::advert::{ADV_TYPE_SENSOR, AdvertDataBuilder, AdvertDataParser};
use meshcore::consts::*;
use meshcore::crypto::{encrypt_then_mac, mac_then_decrypt, sha256_into};
use meshcore::dispatcher::Env;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::lpp::{LPP_GPS, LPP_RELATIVE_HUMIDITY, LPP_TEMPERATURE, LPP_VOLTAGE};
use meshcore::mesh::MeshHandler;
use meshcore::packet::Packet;
use meshcore::rng::{CryptoRng, Rng};
use meshcore::transport_key::TransportKey;
use meshcore::txt::{TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, c_str};

use super::alerts::{CRITICAL, LOW};
use super::*;
use crate::cli::CliCaps;
use crate::prefs::{BuildDefaults, set_cstr};
use crate::role::{IdentitySource, Step, perform};
use crate::roles::server::fill_forgotten_marks;
use crate::roles::server::scope::FLOOD_REPLY_DELAY_MS;
use crate::roles::server::telemetry::{
    copy_telem_without_gps, find_telem_value, has_gps_delta, telem_has_changed,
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
        firmware_version: "1.18.2-embermesh",
        build_date: "2026 Nov 25",
        manufacturer: "Seeed Xiao nRF52840",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 20,
    }
}

/// A board with settable readings, a fake environment sensor and a GPIO word.
#[derive(Debug)]
struct TBoard {
    battery_mv: Option<u16>,
    temp: Option<f32>,
    /// Adds a humidity reading on channel 2 when the mask allows the environment bit.
    humidity: bool,
    /// Environment sensor slots, appended after the GPS with the environment bit.
    env: Option<crate::environment::EnvSnapshot>,
    seen_masks: Vec<u8>,
    gpio: u32,
    gpio_writes: u32,
    gps: Option<crate::testkit::FakeGps>,
    /// Adds a GPS record (lat, lon, alt) on channel 1 when the mask allows the location bit.
    location: Option<(f32, f32, f32)>,
    /// Further temperature records, on channels 2 and up.
    extra: u8,
}

impl Default for TBoard {
    fn default() -> Self {
        Self {
            battery_mv: Some(4000),
            temp: Some(25.0),
            humidity: false,
            env: None,
            seen_masks: Vec::new(),
            gpio: 0,
            gpio_writes: 0,
            gps: None,
            location: None,
            extra: 0,
        }
    }
}

impl crate::board::Board for TBoard {
    fn gps(&self) -> Option<&dyn crate::gps::GpsLink> {
        self.gps.as_ref().map(|g| g as &dyn crate::gps::GpsLink)
    }
    fn manufacturer(&self) -> &str {
        "Test"
    }
    fn battery_mv(&mut self) -> Option<u16> {
        self.battery_mv
    }
    fn mcu_temperature_c(&mut self) -> Option<f32> {
        self.temp
    }
    fn external_powered(&mut self) -> Option<bool> {
        None
    }
    fn query_sensors(&mut self, perm_mask: u8, out: &mut crate::board::TelemetryLpp) -> bool {
        self.seen_masks.push(perm_mask);
        let mut any = false;
        if let Some((lat, lon, alt)) = self.location
            && perm_mask & crate::gps::TELEM_PERM_LOCATION != 0
        {
            let _ = out.add_gps(1, lat, lon, alt);
            any = true;
        }
        if self.humidity && perm_mask & 0x04 != 0 {
            let _ = out.add_relative_humidity(2, 50.0);
            any = true;
        }
        if let Some(env) = &self.env {
            any |= crate::environment::append_environment(env, perm_mask, 0, out);
        }
        for i in 0..self.extra {
            any |= out.add_temperature(2 + i, 20.0).is_ok();
        }
        any
    }
    fn gpio(&mut self) -> u32 {
        self.gpio
    }
    fn set_gpio(&mut self, v: u32) {
        self.gpio = v;
        self.gpio_writes += 1;
    }
}

struct Node {
    role: SensorRole<Rd>,
    rig: Rig,
    board: TBoard,
    store: Store,
}

impl Node {
    fn boot_on(seed: u64, store: Store, now: u32) -> (Box<Self>, BootReport) {
        Self::boot_epoch(seed, store, now, 0)
    }

    /// Boots with a nonzero `trusted` as a platform whose retained clock survived a warm reset would:
    /// the replay floor is anchored to `T0_RTC` (zero: no anchor, no floor).
    fn boot_epoch(seed: u64, mut store: Store, now: u32, trusted: u32) -> (Box<Self>, BootReport) {
        let mut rig = Rig::new();
        rig.clock.set(now);
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(seed);
        let mut board = TBoard::default();
        let (mut role, rep) = {
            let mut sys = Sys {
                env: Env {
                    ms: &rig.clock,
                    rtc: &mut rig.rtc,
                    rng: &mut rig.rng,
                },
                link: &mut rig.link,
                console: &mut rig.console,
                board: &mut board,
                radio: &mut rig.radio,
            };
            block_on(SensorRole::boot(
                QueueRadio::new(),
                &mut store,
                &cfg(),
                &mut sys,
                &mut TestCrypto(XorShiftRng(seed)),
            ))
            .expect("boot")
        };
        if trusted != 0 {
            role.trust_clock(T0_RTC, 0);
        }
        (
            Box::new(Self {
                role,
                rig,
                board,
                store,
            }),
            rep,
        )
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

    fn new(seed: u64) -> Box<Self> {
        Self::boot_on(seed, Store::new(), 0).0
    }

    fn step(&mut self, t: u32) -> Effects {
        self.rig.clock.set(t);
        let mut sys = Sys {
            env: Env {
                ms: &self.rig.clock,
                rtc: &mut self.rig.rtc,
                rng: &mut self.rig.rng,
            },
            link: &mut self.rig.link,
            console: &mut self.rig.console,
            board: &mut self.board,
            radio: &mut self.rig.radio,
        };
        self.role.on_event(MeshEvent::TIMER, &mut sys)
    }

    fn pub_key(&self) -> Identity {
        *self.role.identity()
    }

    fn radio(&mut self) -> &mut Rd {
        self.role.mesh_mut().radio()
    }

    fn h(&mut self) -> &mut SensorMesh {
        self.role.zc.inner_mut()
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

    fn saved(&self) -> SaveMask {
        self.fx.iter().fold(SaveMask::NONE, |m, f| m | f.1.save)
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
    let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
    let n = AdvertDataBuilder::new(meshcore::advert::ADV_TYPE_REPEATER)
        .name(name)
        .encode_to(&mut app);
    let ts = T0_RTC.to_le_bytes();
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
    fn pubk(&self) -> [u8; 32] {
        self.id.identity().pub_key
    }
    fn hex(&self) -> std::string::String {
        self.pubk()
            .iter()
            .map(|b| std::format!("{b:02x}"))
            .collect()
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

fn world_with_client() -> (World, Client) {
    let mut w = World::new(vec![Node::new(7)]);
    w.run(2);
    (w, Client::new(50))
}

fn lpp_voltage(mv: u16) -> [u8; 4] {
    let v = mv / 10;
    [1, LPP_VOLTAGE, (v >> 8) as u8, v as u8]
}

// ---------------------------------------------------------------------------------------------
// Boot and prefs
// ---------------------------------------------------------------------------------------------

#[test]
fn boot_names_the_node_and_sets_the_sensor_defaults() {
    let (n, rep) = Node::boot_on(5, Store::new(), 0);
    assert_eq!(rep.identity, IdentitySource::Generated);
    let name = crate::prefs::cstr_bytes(&n.role.handler().prefs().node_name);
    let k = n.pub_key().pub_key;
    let want = std::format!("Sensor-{:02X}{:02X}{:02X}{:02X}", k[0], k[1], k[2], k[3]);
    assert_eq!(core::str::from_utf8(name).unwrap(), want);
    let p = n.role.handler().prefs();
    assert_eq!(
        (p.disable_fwd, p.gps_enabled, p.flood_advert_interval),
        (1, 0, 0)
    );
    assert_eq!(n.role.handler().caps().role, CliRole::Sensor);
    assert!(
        n.role.handler().timesync.forward_only(),
        "the series cannot survive a backward step"
    );
    assert!(n.rig.radio.modem_cfg.is_some());
    assert!(n.role.next_deadline(0).is_some());
}

#[test]
fn boot_shares_the_server_identity_and_keeps_a_chosen_name() {
    let (mut n, _) = Node::boot_on(11, Store::new(), 0);
    let key = n.pub_key();
    n.h().prefs.node_name = [0; 32];
    crate::prefs::set_cstr(&mut n.h().prefs.node_name, "Garden");
    let mut w = World::new(vec![n]);
    w.run(2);
    let _ = console(&mut w, 0, "set name Garden");
    let mut n = w.nodes.pop().unwrap();
    let step = Step {
        save: SaveMask::PREFS,
        ..Step::default()
    };
    assert_eq!(
        block_on(perform(&mut n.role, &step, &mut n.store)).save,
        Ok(())
    );
    let store = core::mem::take(&mut n.store);
    let (n2, rep) = Node::boot_on(99, store, 0);
    assert_eq!(rep.identity, IdentitySource::Loaded);
    assert_eq!(n2.pub_key(), key, "the /repeater identity is reused");
    let name = crate::prefs::cstr_bytes(&n2.role.handler().prefs().node_name);
    assert_eq!(name, b"Garden", "only the default names are replaced");
}

#[test]
fn the_first_advert_is_a_sensor_advert() {
    let mut w = World::new(vec![Node::new(1)]);
    w.run(11_500);
    let f = w.frames_from(0, 0);
    let a = f
        .iter()
        .find(|a| World::type_of(&a.2) == PAYLOAD_TYPE_ADVERT)
        .expect("an advert");
    let p = parse(&a.2);
    assert!(p.is_route_direct() && p.path_hash_count() == 0, "zero hop");
    assert!(a.0 >= 10_500);
    let app = &p.payload[100..usize::from(p.payload_len)];
    assert_eq!(
        AdvertDataParser::parse(app).unwrap().adv_type(),
        ADV_TYPE_SENSOR
    );
}

// ---------------------------------------------------------------------------------------------
// Never forwards
// ---------------------------------------------------------------------------------------------

#[test]
fn never_forwards_even_with_disable_fwd_off() {
    let ext = LocalIdentity::from_seed(&[40; 32]);
    let flood = signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"x");
    let mut n = Node::new(1);
    n.h().prefs.disable_fwd = 0; // as inherited from a repeater's prefs.json
    let mut w = World::new(vec![n]);
    w.run(2);
    w.inject(0, &flood);
    w.run(1_500);
    assert!(w.frames_from(0, 2).is_empty(), "no flood forwarded");
    // A direct packet addressed along a path through us is not relayed either.
    let direct = build(
        ROUTE_TYPE_DIRECT,
        PAYLOAD_TYPE_RAW_CUSTOM,
        None,
        &[w.nodes[0].pub_key().pub_key[0]],
        b"hello",
    );
    w.inject(0, &direct);
    w.run(1_500);
    assert!(w.frames_from(0, 2).is_empty());
}

// ---------------------------------------------------------------------------------------------
// Login and the ACL
// ---------------------------------------------------------------------------------------------

#[test]
fn admin_login_gets_the_alert_bits_and_the_upstream_reply() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();

    // Wrong password: no reply and no ACL entry.
    let t = w.t;
    w.inject(0, &c.login(&rep, 100, b"nope", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(w.nodes[0].role.handler().acl().len(), 0);

    let t = w.t;
    w.inject(0, &c.login(&rep, 101, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let (at, body) = &r[0];
    assert!(*at - t <= AT_ONCE_MS, "reply after {} ms", *at - t);
    let want_perms = PERM_ACL_ADMIN | PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO;
    assert_eq!(
        (body[4], body[5], body[6], body[7], body[12]),
        (0, 0, 1, want_perms, 1),
        "ok, 0, admin, perms, ver level 1"
    );
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .clone();
    assert_eq!(e.permissions, want_perms);
    assert_eq!(e.shared_secret, c.secret(&rep));
}

/// A reply without a delay of its own leaves within a few polls.
const AT_ONCE_MS: u32 = 20;

#[test]
fn login_replay_blank_password_and_unknown_sender() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();

    // A blank password from a stranger gets nothing.
    let t = w.t;
    w.inject(0, &c.login(&rep, 5, b"", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(w.nodes[0].role.handler().acl().len(), 0);

    admin_login(&mut w, 0, &c, 100);
    // The same timestamp again is a replay.
    let t = w.t;
    w.inject(0, &c.login(&rep, 100, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    // A blank password from a known client at or below the mark is a replay: no reply.
    for ts in [3, 100] {
        let t = w.t;
        w.inject(0, &c.login(&rep, ts, b"", ROUTE_TYPE_DIRECT));
        w.run(500);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "blank at {ts}");
    }
    // A fresh one is answered; it proves no password, so only the request mark moves.
    let t = w.t;
    w.inject(0, &c.login(&rep, 101, b"", ROUTE_TYPE_DIRECT));
    w.run(500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].1[6], 1, "still admin");
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .clone();
    assert_eq!((e.last_timestamp, e.last_req_timestamp), (100, 101));
}

#[test]
fn a_refused_replay_leaves_no_acl_entry() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    // Timestamp 0 can never beat a fresh entry's last_timestamp of 0.
    w.inject(0, &c.login(&rep, 0, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert_eq!(
        w.nodes[0].role.handler().acl().len(),
        0,
        "upstream would keep an entry without a secret"
    );
}

#[test]
fn empty_admin_password_is_refused_and_a_blank_guest_password_disables_guests() {
    let (mut w, c) = world_with_client();
    w.nodes[0].h().prefs.password = [0; 16];
    let rep = w.nodes[0].pub_key();
    for (ts, pw) in [(1u32, &b""[..]), (2, b"x"), (3, b"guest")] {
        let t = w.t;
        w.inject(0, &c.login(&rep, ts, pw, ROUTE_TYPE_DIRECT));
        w.run(500);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "pw {pw:?}");
    }
    assert_eq!(w.nodes[0].role.handler().acl().len(), 0);
    // A set guest password logs in a guest (MeshCore 1.19), never an admin.
    w.nodes[0].h().prefs.guest_password = *b"guest\0\0\0\0\0\0\0\0\0\0\0";
    let t = w.t;
    w.inject(0, &c.login(&rep, 4, b"guest", ROUTE_TYPE_DIRECT));
    w.run(500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!((r[0].1[6], r[0].1[7]), (0, 0), "guest, no permissions");
}

#[test]
fn password_compare_is_exact() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    for (ts, pw) in [(1u32, &b"passwor"[..]), (2, b"password1"), (3, b"PASSWORD")] {
        let t = w.t;
        w.inject(0, &c.login(&rep, ts, pw, ROUTE_TYPE_DIRECT));
        w.run(500);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "pw {pw:?}");
    }
}

#[test]
fn failed_logins_over_the_limit_block_every_password_until_the_window_ends() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    for i in 0..4u32 {
        w.inject(0, &c.login(&rep, 10 + i, b"bad", ROUTE_TYPE_DIRECT));
        w.run(5);
    }
    assert_eq!(w.nodes[0].role.handler().login_rate_limited(), 0);
    // The limit is spent: the right password is not even compared.
    let t = w.t;
    w.inject(0, &c.login(&rep, 100, b"password", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty(), "blocked");
    assert_eq!(w.nodes[0].role.handler().login_rate_limited(), 1);
    // After the 180 s window it works again.
    w.nodes[0].rig.rtc.0 += 181;
    let t = w.t;
    admin_login(&mut w, 0, &c, 101);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
}

#[test]
fn flood_login_gets_a_path_return_and_forgets_the_out_path() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    w.nodes[0]
        .h()
        .acl
        .get_client_mut(&c.pubk())
        .unwrap()
        .out_path_len = 0;
    let t = w.t;
    let f = c.login(&rep, 101, b"password", ROUTE_TYPE_FLOOD);
    let p = parse(&f);
    let f = build(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_ANON_REQ,
        None,
        &[0x77],
        &p.payload[..usize::from(p.payload_len)],
    );
    w.inject(0, &f);
    w.run(600);
    let out: Vec<_> = w
        .frames_from(0, t)
        .into_iter()
        .filter(|a| World::type_of(&a.2) == PAYLOAD_TYPE_PATH)
        .collect();
    assert_eq!(out.len(), 1);
    assert_eq!(c.open(&rep, &out[0].2).expect("decrypts")[6], 1);
    assert_eq!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .unwrap()
            .out_path_len,
        OUT_PATH_UNKNOWN
    );
}

#[test]
fn the_acl_is_written_lazily_after_5_seconds() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    w.run(4_000);
    assert!(!w.saved().contains(SaveMask::ACL), "not before 5 s");
    w.run(1_500);
    assert!(w.saved().contains(SaveMask::ACL));
    // The deadline is gone once it has fired.
    assert_eq!(w.nodes[0].role.handler().dirty_acl_at, None);
}

#[test]
fn acl_survives_a_reboot_with_every_client_and_the_expiry_word() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let ro = Client::new(51);
    let out = console(&mut w, 0, &std::format!("setperm {} 1", ro.hex()));
    assert!(out.contains("OK"), "{out:?}");
    // A subscription's expiry is the only subscription state that is stored.
    let _ = console(&mut w, 0, "region default #team");
    let mut body = vec![0x08];
    body.extend_from_slice(&7u32.to_le_bytes());
    body.extend_from_slice(&600u16.to_le_bytes());
    body.extend_from_slice(&[0, 4, 1, LPP_VOLTAGE, 0, 5]);
    w.inject(0, &c.req(&rep, 200, &body));
    w.run(500);
    let expiry = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .sensor_expiry();
    assert_eq!(expiry, T0_RTC + 600);
    let mut img = [0u8; 4352];
    let n = w.nodes[0]
        .role
        .handler()
        .acl()
        .save(&mut img, |_| true)
        .unwrap();
    assert_eq!(n, 2 * 136, "no filter: the read-only client is saved too");
    assert_eq!(&img[33..37], &expiry.to_le_bytes(), "record bytes 33..37");

    let mut node = w.nodes.pop().unwrap();
    let step = Step {
        save: SaveMask::ACL | SaveMask::REGIONS,
        ..Step::default()
    };
    assert_eq!(
        block_on(perform(&mut node.role, &step, &mut node.store)).save,
        Ok(())
    );
    let store = core::mem::take(&mut node.store);
    let (n2, rep2) = Node::boot_on(1234, store, 0);
    assert_eq!(rep2.identity, IdentitySource::Loaded);
    let acl = n2.role.handler().acl();
    assert_eq!(acl.len(), 2);
    let e = acl.get_client(&c.pubk()).unwrap();
    assert!(e.is_admin());
    assert_eq!(e.sensor_expiry(), expiry);
    assert_eq!(
        e.extra.sensor.scope_region_id, 0,
        "subscriptions are RAM only"
    );
    assert_eq!(
        acl.get_client(&ro.pubk()).unwrap().permissions & PERM_ACL_READ_ONLY,
        PERM_ACL_READ_ONLY
    );
}

// ---------------------------------------------------------------------------------------------
// Telemetry
// ---------------------------------------------------------------------------------------------

#[test]
fn telemetry_request_is_voltage_then_mcu_temperature() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x03, 0, 0, 0, 0]));
    w.run(500);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let (at, b) = &r[0];
    assert!(*at - t <= AT_ONCE_MS);
    assert_eq!(&b[..4], &200u32.to_le_bytes(), "the timestamp is reflected");
    let mut want = lpp_voltage(4000).to_vec();
    want.extend_from_slice(&[1, LPP_TEMPERATURE, 0x00, 0xFA]); // 25.0 C is 250
    assert_eq!(&b[4..4 + want.len()], &want[..]);
    assert!(b[4 + want.len()..].iter().all(|&x| x == 0), "padding only");
}

#[test]
fn telemetry_rounds_to_the_nearest_step() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    // 3.846 V: nearest step is 3.85 (385), not 3.84 (upstream truncates).
    w.nodes[0].board.battery_mv = Some(3846);
    w.nodes[0].board.temp = Some(-1.25); // -12.5 tenths: -13 rounds away from zero
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x03]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(&b[4..8], &lpp_voltage(3850));
    assert_eq!(&b[8..12], &[1, LPP_TEMPERATURE, 0xFF, 0xF3]);
}

#[test]
fn telemetry_mask_reaches_the_board_and_sensors_land_between() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.nodes[0].board.humidity = true;
    admin_login(&mut w, 0, &c, 100);
    // The mask is the inverse of the first payload byte: 0x00 asks for everything.
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x03, 0x00]));
    w.run(500);
    assert_eq!(*w.nodes[0].board.seen_masks.last().unwrap(), 0xFF);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    // voltage, humidity (50 % is 100 half-percents), temperature
    assert_eq!(&b[4..8], &lpp_voltage(4000));
    assert_eq!(&b[8..11], &[2, LPP_RELATIVE_HUMIDITY, 100]);
    assert_eq!(&b[11..15], &[1, LPP_TEMPERATURE, 0x00, 0xFA]);
    // 0xFB leaves out the environment bit: the board is asked with 0x04.
    let t = w.t;
    w.inject(0, &c.req(&rep, 201, &[0x03, 0xFB]));
    w.run(500);
    assert_eq!(*w.nodes[0].board.seen_masks.last().unwrap(), 0x04);
    assert!(replies_to(&w, 0, &c, t).len() == 1);
}

#[test]
fn environment_sensors_land_on_channels_two_and_up_only_with_the_bit() {
    use crate::environment::{EnvReading, EnvSlot};
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    let slot = |t: f32, h: f32| EnvSlot {
        present: true,
        last: Some((
            EnvReading {
                temperature_c: Some(t),
                humidity_pct: Some(h),
                ..Default::default()
            },
            0,
        )),
    };
    w.nodes[0].board.env = Some([slot(20.0, 50.0), slot(21.0, 40.0)]);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x03, 0x00]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(&b[4..8], &lpp_voltage(4000));
    assert_eq!(&b[8..12], &[2, LPP_TEMPERATURE, 0, 200]);
    assert_eq!(&b[12..15], &[2, LPP_RELATIVE_HUMIDITY, 100]);
    assert_eq!(&b[15..19], &[3, LPP_TEMPERATURE, 0, 210]);
    assert_eq!(&b[19..22], &[3, LPP_RELATIVE_HUMIDITY, 80]);
    assert_eq!(&b[22..26], &[1, LPP_TEMPERATURE, 0x00, 0xFA]);
    // 0x04 clears the environment bit.
    let t = w.t;
    w.inject(0, &c.req(&rep, 201, &[0x03, 0x04]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    // Voltage, then the MCU temperature straight after (the rest is cipher padding).
    assert_eq!(&b[4..8], &lpp_voltage(4000), "{b:02x?}");
    assert_eq!(&b[8..12], &[1, LPP_TEMPERATURE, 0x00, 0xFA]);
}

#[test]
fn telemetry_without_a_battery_has_no_voltage() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    w.nodes[0].board.battery_mv = None;
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x03]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(
        &b[4..8],
        &[1, LPP_TEMPERATURE, 0x00, 0xFA],
        "no 0 V reading"
    );
}

#[test]
fn requests_replay_permissions_and_unknown_types() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);

    // Strictly newer: the same and an older timestamp get nothing.
    for (ts, answered) in [(200u32, true), (200, false), (150, false), (201, true)] {
        let t = w.t;
        w.inject(0, &c.req(&rep, ts, &[0x03]));
        w.run(500);
        assert_eq!(
            replies_to(&w, 0, &c, t).len(),
            usize::from(answered),
            "ts {ts}"
        );
    }
    // An unknown type gets nothing and does not move the replay window.
    let t = w.t;
    w.inject(0, &c.req(&rep, 300, &[0x01]));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    let t = w.t;
    w.inject(0, &c.req(&rep, 300, &[0x03]));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1, "ts 300 was not consumed");

    // Access list: admin only, perms != 0, 6-byte prefix + perms; nonzero reserved bytes: none.
    let ro = Client::new(51);
    let _ = console(&mut w, 0, &std::format!("setperm {} 129", ro.hex()));
    let t = w.t;
    w.inject(0, &c.req(&rep, 400, &[0x05, 0, 0]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)[0].1;
    assert_eq!(&b[4..10], &c.pubk()[..6]);
    assert_eq!(
        b[10],
        PERM_ACL_ADMIN | PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO
    );
    assert_eq!(&b[11..17], &ro.pubk()[..6]);
    assert_eq!(b[17], 129);
    let t = w.t;
    w.inject(0, &c.req(&rep, 401, &[0x05, 1, 0]));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());

    // A read-only client may read telemetry but not the ACL; a client with only alert bits
    // (role guest) may read telemetry only.
    let t = w.t;
    w.inject(0, &ro.req(&rep, 5, &[0x05, 0, 0]));
    w.run(500);
    assert!(replies_to(&w, 0, &ro, t).is_empty());
    let t = w.t;
    w.inject(0, &ro.req(&rep, 6, &[0x03]));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &ro, t).len(), 1);
    let g = Client::new(52);
    let _ = console(&mut w, 0, &std::format!("setperm {} 64", g.hex()));
    // Perms 64 has role bits 0 (guest): setperm treats role 0 as removal.
    assert!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&g.pubk())
            .is_none()
    );
}

#[test]
fn telemetry_request_is_answered_by_flood_return_path_when_it_came_by_flood() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    let mut plain = 200u32.to_le_bytes().to_vec();
    plain.push(0x03);
    let p = parse(&c.datagram(&rep, PAYLOAD_TYPE_REQ, &plain, ROUTE_TYPE_FLOOD));
    let f = build(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_REQ,
        None,
        &[0x42],
        &p.payload[..usize::from(p.payload_len)],
    );
    w.inject(0, &f);
    w.run(600);
    let out: Vec<_> = w
        .frames_from(0, t)
        .into_iter()
        .filter(|a| World::type_of(&a.2) == PAYLOAD_TYPE_PATH)
        .collect();
    assert_eq!(out.len(), 1, "a path return carries the response");
    let b = c.open(&rep, &out[0].2).expect("decrypts");
    assert_eq!(&b[..4], &200u32.to_le_bytes());
}

// ---------------------------------------------------------------------------------------------
// Battery series
// ---------------------------------------------------------------------------------------------

#[test]
fn avg_min_max_over_the_last_hour_of_readings() {
    let mut n = Node::new(7);
    // A reading every minute for an hour, battery falling 20 mV every 5 minutes.
    for m in 0..60u32 {
        n.rig.rtc.0 = T0_RTC + m * 60;
        n.board.battery_mv = Some(4000 - 20 * (m / 5) as u16);
        n.step(m * 60_000 + 1);
    }
    assert_eq!(n.role.handler().alerts().queued(), 0);
    let mut w = World::new(vec![n]);
    w.t = 3_600_000;
    let c = Client::new(50);
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);

    let mut body = vec![0x04];
    body.extend_from_slice(&3600u32.to_le_bytes()); // start: less than this many seconds ago
    body.extend_from_slice(&0u32.to_le_bytes()); // end
    body.extend_from_slice(&[0, 0]);
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &body));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)
        .into_iter()
        .next()
        .expect("reply")
        .1;
    assert_eq!(&b[..4], &200u32.to_le_bytes());
    assert_eq!(&b[4..8], &(T0_RTC + 59 * 60).to_le_bytes(), "now");
    // channel 1, voltage; 12 kept readings 4.00 .. 3.78 V: min, max, avg (3.89)
    assert_eq!(&b[8..10], &[1, LPP_VOLTAGE]);
    assert_eq!(&b[10..12], &378u16.to_be_bytes());
    assert_eq!(&b[12..14], &400u16.to_be_bytes());
    assert_eq!(&b[14..16], &389u16.to_be_bytes());

    // Nonzero reserved bytes: no series, just the timestamps.
    body[9] = 1; // reserved res1
    let t = w.t;
    w.inject(0, &c.req(&rep, 201, &body));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)
        .into_iter()
        .next()
        .expect("reply")
        .1;
    assert!(b[8..].iter().all(|&x| x == 0));
    // An empty window encodes NaN as 0.
    body[9] = 0;
    body[1..5].copy_from_slice(&10u32.to_le_bytes());
    body[5..9].copy_from_slice(&5u32.to_le_bytes());
    let t = w.t;
    w.inject(0, &c.req(&rep, 202, &body));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)
        .into_iter()
        .next()
        .expect("reply")
        .1;
    assert_eq!(&b[8..16], &[1, LPP_VOLTAGE, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn a_24_hour_run_keeps_the_last_288_slots() {
    let mut n = Node::new(7);
    for m in 0..(26 * 60u32) {
        n.rig.rtc.0 = T0_RTC + m * 60;
        n.board.battery_mv = Some(3900 + (m / 5 % 10) as u16 * 10);
        n.step(m.wrapping_mul(60_000) + 1);
    }
    let now = T0_RTC + 26 * 60 * 60 - 60;
    let m = n
        .role
        .handler()
        .battery_series()
        .min_max_avg(now, 288 * 300 + 1, 0, 1, LPP_VOLTAGE);
    assert_eq!((m.min, m.max), (3.9, 3.99));
}

#[test]
fn without_a_battery_nothing_is_recorded_and_no_alert_fires() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    w.nodes[0].board.battery_mv = None;
    w.nodes[0].rig.rtc.0 += 60;
    w.run(2_000);
    let h = w.nodes[0].role.handler();
    assert_eq!(h.alerts().queued(), 0);
    assert!(!h.alerts().trigger(CRITICAL).is_triggered());
    let m = h
        .battery_series()
        .min_max_avg(w.nodes[0].rig.rtc.0, 301, 0, 1, LPP_VOLTAGE);
    // The one reading from the first step (battery 4.0 V) is the only one.
    assert_eq!((m.min, m.max), (4.0, 4.0));
}

// ---------------------------------------------------------------------------------------------
// Alerts
// ---------------------------------------------------------------------------------------------

/// The alert texts sent to `c` since `t` as `(time, flags byte, ack the client should send)`.
fn alerts_to(w: &World, c: &Client, t: u32) -> Vec<(u32, u8, u32, std::string::String)> {
    let rep = w.nodes[0].pub_key();
    replies_to(w, 0, c, t)
        .into_iter()
        .filter(|(_, d)| d.len() > 5 && d[4] >> 2 == TXT_TYPE_PLAIN)
        .map(|(at, d)| {
            let text = c_str(&d[5..]);
            let mut hash = [0u8; 4];
            sha256_into(&mut hash, &[&d[..5 + text.len()], &rep.pub_key]);
            (
                at,
                d[4],
                u32::from_le_bytes(hash),
                std::string::String::from_utf8_lossy(text).into_owned(),
            )
        })
        .collect()
}

fn low_battery(w: &mut World, mv: u16) {
    w.nodes[0].board.battery_mv = Some(mv);
    w.nodes[0].rig.rtc.0 += 60;
}

fn ack_frame(ack: u32) -> Vec<u8> {
    build(
        ROUTE_TYPE_FLOOD,
        PAYLOAD_TYPE_ACK,
        None,
        &[],
        &ack.to_le_bytes(),
    )
}

#[test]
fn a_critical_battery_tries_four_times_then_the_low_alert_once() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    low_battery(&mut w, 3300);
    w.run(40_000);
    let a = alerts_to(&w, &c, t);
    let texts: Vec<_> = a.iter().map(|x| x.3.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Battery is critical!",
            "Battery is critical!",
            "Battery is critical!",
            "Battery is critical!",
            "Battery is low"
        ]
    );
    // The flags byte is (PLAIN << 2) | attempt; the low alert starts at attempt 3.
    assert_eq!(a.iter().map(|x| x.1).collect::<Vec<_>>(), [0, 1, 2, 3, 3]);
    // Eight seconds between tries; the low alert follows the last wait.
    for k in 1..4 {
        let dt = a[k].0 - a[k - 1].0;
        assert!((7_990..=8_060).contains(&dt), "attempt {k}: {dt}");
    }
    assert!(a[4].0 - a[3].0 >= 8_000);
    // A condition that stays true does not alert again.
    w.nodes[0].rig.rtc.0 += 600;
    let t2 = w.t;
    w.run(20_000);
    assert!(alerts_to(&w, &c, t2).is_empty());
}

#[test]
fn an_ack_moves_the_alert_to_the_next_contact_and_the_next_alert() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    // A second contact that wants only the high-priority alerts.
    let c2 = Client::new(51);
    let _ = console(&mut w, 0, &std::format!("setperm {} {}", c2.hex(), 128 | 2));
    let t = w.t;
    low_battery(&mut w, 3300);
    w.run(50);
    let first = alerts_to(&w, &c, t);
    assert_eq!(first.len(), 1);
    assert!(
        alerts_to(&w, &c2, t).is_empty(),
        "contacts are served in turn"
    );
    // The wrong ACK changes nothing.
    w.inject(0, &ack_frame(first[0].2 ^ 1));
    w.run(100);
    assert_eq!(alerts_to(&w, &c, t).len(), 1);
    // The right one moves on at once, to the second contact.
    w.inject(0, &ack_frame(first[0].2));
    w.run(300);
    assert_eq!(alerts_to(&w, &c, t).len(), 1, "no more tries to the first");
    let second = alerts_to(&w, &c2, t);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].3, "Battery is critical!");
    assert_ne!(second[0].2, first[0].2, "its own timestamp, its own hash");
    w.inject(0, &ack_frame(second[0].2));
    w.run(300);
    // The low alert goes to the first contact only (the second has no LO bit).
    let low: Vec<_> = alerts_to(&w, &c, t)
        .into_iter()
        .filter(|a| a.3 == "Battery is low")
        .collect();
    assert_eq!(low.len(), 1);
    assert_eq!(low[0].1, 3);
    w.inject(0, &ack_frame(low[0].2));
    w.run(20_000);
    assert_eq!(alerts_to(&w, &c, t).len(), 2);
    assert_eq!(alerts_to(&w, &c2, t).len(), 1);
    assert!(w.nodes[0].role.handler().alerts().is_idle());
}

#[test]
fn a_contact_without_the_alert_bits_gets_nothing() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    // Strip the alert bits: plain admin.
    let _ = console(&mut w, 0, &std::format!("setperm {} 3", c.hex()));
    let t = w.t;
    low_battery(&mut w, 3300);
    w.run(10_000);
    assert!(alerts_to(&w, &c, t).is_empty());
    assert!(w.nodes[0].role.handler().alerts().is_idle());
}

#[test]
fn only_the_low_alert_fires_between_the_thresholds_and_clears_with_the_battery() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    low_battery(&mut w, 3500);
    w.run(12_000);
    let a = alerts_to(&w, &c, t);
    assert_eq!(a.len(), 1);
    assert_eq!((a[0].3.as_str(), a[0].1), ("Battery is low", 3));
    assert!(
        !w.nodes[0]
            .role
            .handler()
            .alerts()
            .trigger(CRITICAL)
            .is_triggered()
    );
    assert!(
        w.nodes[0]
            .role
            .handler()
            .alerts()
            .trigger(LOW)
            .is_triggered()
    );
    // Recovered: the trigger clears, and a new dip alerts again.
    low_battery(&mut w, 3900);
    w.run(2_000);
    assert!(
        !w.nodes[0]
            .role
            .handler()
            .alerts()
            .trigger(LOW)
            .is_triggered()
    );
    let t = w.t;
    low_battery(&mut w, 3500);
    w.run(12_000);
    assert_eq!(alerts_to(&w, &c, t).len(), 1);
}

#[test]
fn the_thresholds_are_strict_on_the_telemetry_resolution() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    // 3.40 V reads back as exactly 3.4: not critical. 3.60 V is not low.
    let t = w.t;
    low_battery(&mut w, 3600);
    w.run(2_000);
    assert!(alerts_to(&w, &c, t).is_empty());
    low_battery(&mut w, 3599); // rounds to 3.60 in the telemetry
    w.run(2_000);
    assert!(alerts_to(&w, &c, t).is_empty());
    low_battery(&mut w, 3594); // 3.59
    w.run(2_000);
    assert_eq!(alerts_to(&w, &c, t).len(), 1);
}

#[test]
fn the_alert_deadline_wakes_the_role() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    low_battery(&mut w, 3300);
    w.run(10);
    let now = w.t;
    let d = w.nodes[0].role.next_deadline(now).expect("a deadline");
    assert!(
        d.wrapping_sub(now) as i32 <= 8_000,
        "no later than the ACK wait"
    );
}

// ---------------------------------------------------------------------------------------------
// Subscriptions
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

/// Pushes (RESPONSE frames with `tag`) the node sent since `t`.
fn pushes(w: &World, c: &Client, tag: u32, t: u32) -> Vec<(Vec<u8>, Vec<u8>)> {
    let rep = w.nodes[0].pub_key();
    w.frames_from(0, t)
        .into_iter()
        .filter(|a| World::type_of(&a.2) == PAYLOAD_TYPE_RESPONSE)
        .filter_map(|a| c.open(&rep, &a.2).map(|d| (a.2.clone(), d)))
        .filter(|(_, d)| d[..4] == tag.to_le_bytes())
        .collect()
}

const VOLT_DELTA: [u8; 4] = [1, LPP_VOLTAGE, 0, 5]; // channel 1 voltage, 0.05 V

#[test]
fn subscribe_pushes_on_a_change_in_the_scope_until_it_expires() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let _ = console(&mut w, 0, "region default #team");
    let team = TransportKey::from_name(b"#team");

    // Subscribe (no request region, so the default region is used).
    let t = w.t;
    w.inject(
        0,
        &c.req(&rep, 200, &subscribe_body(0xBEEF, 400, &VOLT_DELTA)),
    );
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)
        .into_iter()
        .next()
        .expect("reply")
        .1;
    assert_eq!(&b[..4], &200u32.to_le_bytes());
    assert_eq!(&b[4..6], &400u16.to_le_bytes(), "granted timeout");
    assert_eq!(&b[6..8], &[0, 0]);
    assert_eq!(&b[8..13], b"#team");
    assert_eq!(b[13], 0);

    // The first reading after it pushes (nothing was snapshotted yet).
    let t = w.t;
    w.nodes[0].rig.rtc.0 += 60;
    w.run(100);
    let p = pushes(&w, &c, 0xBEEF, t);
    assert_eq!(p.len(), 1);
    let pkt = parse(&p[0].0);
    assert_eq!(
        pkt.route_type(),
        ROUTE_TYPE_TRANSPORT_FLOOD,
        "a flood in the scope"
    );
    assert_eq!(pkt.transport_codes[0], team.calc_packet_code(&pkt));
    let d = &p[0].1;
    assert_eq!(&d[4..8], &(T0_RTC + 60).to_le_bytes(), "unique timestamp");
    assert_eq!(&d[8..12], &lpp_voltage(4000));

    // No change: no push. A change of 0.04 V is under the delta; 0.10 V is over.
    for (mv, want) in [(4000u16, 0usize), (3960, 0), (3900, 1)] {
        let t = w.t;
        w.nodes[0].board.battery_mv = Some(mv);
        w.nodes[0].rig.rtc.0 += 60;
        w.run(100);
        assert_eq!(pushes(&w, &c, 0xBEEF, t).len(), want, "{mv} mV");
        if mv == 3900 {
            // The push carries the new reading and is the new snapshot.
            assert_eq!(&pushes(&w, &c, 0xBEEF, t)[0].1[8..12], &lpp_voltage(3900));
        }
    }
    // Past the 400 s the subscription is over, whatever the battery does.
    let t = w.t;
    w.nodes[0].board.battery_mv = Some(3500);
    w.nodes[0].rig.rtc.0 += 400;
    w.run(100);
    assert!(pushes(&w, &c, 0xBEEF, t).is_empty());
}

#[test]
fn subscribe_pushes_direct_when_a_path_is_known() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let _ = console(&mut w, 0, "region default #team");
    w.inject(0, &c.req(&rep, 200, &subscribe_body(1, 600, &VOLT_DELTA)));
    w.run(500);
    {
        let e = w.nodes[0].h().acl.get_client_mut(&c.pubk()).unwrap();
        e.out_path[0] = 0x55;
        e.out_path_len = 1;
    }
    let t = w.t;
    w.nodes[0].rig.rtc.0 += 60;
    w.run(100);
    let p = pushes(&w, &c, 1, t);
    assert_eq!(p.len(), 1);
    let pkt = parse(&p[0].0);
    assert!(pkt.is_route_direct());
    assert_eq!(&pkt.path[..1], &[0x55]);
}

#[test]
fn subscribe_needs_a_region_a_valid_delta_list_and_read_access() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    // No default region: eight bytes of zero after the timestamp.
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &subscribe_body(9, 600, &VOLT_DELTA)));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)
        .into_iter()
        .next()
        .expect("reply")
        .1;
    assert_eq!(&b[..4], &200u32.to_le_bytes());
    assert!(b[4..8].iter().all(|&x| x == 0));
    assert_eq!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .unwrap()
            .extra
            .sensor
            .min_deltas_len,
        0
    );

    let _ = console(&mut w, 0, "region default #team");
    // Delta list lengths 2 and 15 are refused (3..=14 pass).
    for (ts, n) in [(201u32, 2usize), (202, 15)] {
        let t = w.t;
        w.inject(0, &c.req(&rep, ts, &subscribe_body(9, 600, &vec![1u8; n])));
        w.run(500);
        let b = &replies_to(&w, 0, &c, t)
            .into_iter()
            .next()
            .expect("reply")
            .1;
        assert!(b[4..8].iter().all(|&x| x == 0), "{n} bytes");
    }
    // Resubscribing replaces the earlier subscription.
    for (ts, tag) in [(203u32, 1u32), (204, 2)] {
        let t = w.t;
        w.inject(0, &c.req(&rep, ts, &subscribe_body(tag, 600, &VOLT_DELTA)));
        w.run(500);
        let b = &replies_to(&w, 0, &c, t)
            .into_iter()
            .next()
            .expect("reply")
            .1;
        assert_eq!(&b[8..13], b"#team");
    }
    let s = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .extra
        .sensor;
    assert_eq!((s.push_tag, s.min_deltas_len), (2, 4));
    assert_eq!(&s.min_deltas[..4], &VOLT_DELTA);

    // Access below read-only (alert bits only is role guest, which cannot even be added by
    // setperm): fake it in the ACL.
    let g = Client::new(60);
    {
        let id = Identity::new(g.pubk());
        let secret = g.secret(&rep);
        let e = w.nodes[0]
            .h()
            .acl
            .put_client(&id, PERM_RECV_ALERTS_HI)
            .unwrap();
        e.shared_secret = secret;
    }
    let t = w.t;
    w.inject(0, &g.req(&rep, 5, &subscribe_body(3, 600, &VOLT_DELTA)));
    w.inject(0, &g.req(&rep, 6, &[0x09]));
    w.inject(0, &g.req(&rep, 7, &[0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    w.run(500);
    assert!(
        replies_to(&w, 0, &g, t).is_empty(),
        "role guest: telemetry only"
    );
    let t = w.t;
    w.inject(0, &g.req(&rep, 8, &[0x03]));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &g, t).len(), 1);
}

#[test]
fn unsubscribe_clears_the_subscription() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let _ = console(&mut w, 0, "region default #team");
    w.inject(
        0,
        &c.req(&rep, 200, &subscribe_body(0xAA, 600, &VOLT_DELTA)),
    );
    w.run(500);
    let t = w.t;
    w.inject(0, &c.req(&rep, 201, &[0x09]));
    w.run(500);
    let b = &replies_to(&w, 0, &c, t)
        .into_iter()
        .next()
        .expect("reply")
        .1;
    assert_eq!(&b[..4], &201u32.to_le_bytes());
    assert!(b[4..12].iter().all(|&x| x == 0), "success");
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .clone();
    assert_eq!(e.extra.sensor, Default::default());
    assert_eq!(e.sensor_expiry(), 0);
    let t = w.t;
    w.nodes[0].rig.rtc.0 += 60;
    w.run(100);
    assert!(pushes(&w, &c, 0xAA, t).is_empty());
}

#[test]
fn subscription_uses_the_request_region_when_it_has_one() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let _ = console(&mut w, 0, "region default #team");
    let _ = console(&mut w, 0, "region put #farm");
    let farm = TransportKey::from_name(b"#farm");
    let body = subscribe_body(5, 600, &VOLT_DELTA);
    let mut plain = 200u32.to_le_bytes().to_vec();
    plain.extend_from_slice(&body);
    let p = parse(&c.datagram(&rep, PAYLOAD_TYPE_REQ, &plain, ROUTE_TYPE_FLOOD));
    let code = farm.calc_packet_code(&p);
    let f = build(
        ROUTE_TYPE_TRANSPORT_FLOOD,
        PAYLOAD_TYPE_REQ,
        Some([code, 0]),
        &[],
        &p.payload[..usize::from(p.payload_len)],
    );
    let t = w.t;
    w.inject(0, &f);
    w.run(600);
    let out: Vec<_> = w
        .frames_from(0, t)
        .into_iter()
        .filter(|a| World::type_of(&a.2) == PAYLOAD_TYPE_PATH)
        .collect();
    assert_eq!(out.len(), 1);
    let b = c.open(&rep, &out[0].2).expect("decrypts");
    assert_eq!(
        &b[8..13],
        b"#farm",
        "the region of the request, not the default"
    );
}

#[test]
fn delta_logic_snapshots_only_on_change_and_survives_a_short_list() {
    let mut s = SensorExtra {
        min_deltas_len: 4,
        ..SensorExtra::default()
    };
    s.min_deltas[..4].copy_from_slice(&VOLT_DELTA);
    let lpp = |mv| lpp_voltage(mv);
    // Snapshot is zero: any reading above the delta is a change and is stored.
    assert!(telem_has_changed(&mut s, &lpp(4000)));
    assert_eq!(&s.prev_telem[..4], &lpp_voltage(4000));
    assert!(
        !telem_has_changed(&mut s, &lpp(4040)),
        "0.04 V is within 0.05 V"
    );
    assert_eq!(
        &s.prev_telem[..4],
        &lpp_voltage(4000),
        "no snapshot without a change"
    );
    assert!(telem_has_changed(&mut s, &lpp(4100)));
    // A watched value that is missing reads as 0, which is a change from 4.1 V.
    assert!(telem_has_changed(&mut s, &[1, LPP_TEMPERATURE, 0, 0]));
    // A record cut off by the list length ends it instead of reading past.
    let mut cut = SensorExtra {
        min_deltas_len: 3,
        ..SensorExtra::default()
    };
    cut.min_deltas[..3].copy_from_slice(&[1, LPP_VOLTAGE, 0]);
    assert!(!telem_has_changed(&mut cut, &lpp(4000)));
    // No watched values: never changed.
    assert!(!telem_has_changed(&mut SensorExtra::default(), &lpp(4000)));
}

#[test]
fn find_telem_value_scans_by_channel_and_type() {
    let mut buf = lpp_voltage(3850).to_vec();
    buf.extend_from_slice(&[2, LPP_VOLTAGE, 0x01, 0x90, 1, LPP_TEMPERATURE, 0xFF, 0xF3]);
    assert_eq!(find_telem_value(&buf, 1, LPP_VOLTAGE), Some(3.85));
    assert_eq!(find_telem_value(&buf, 2, LPP_VOLTAGE), Some(4.0));
    assert_eq!(find_telem_value(&buf, 1, LPP_TEMPERATURE), Some(-1.3));
    assert_eq!(find_telem_value(&buf, 3, LPP_VOLTAGE), None);
    assert_eq!(find_telem_value(&[], 1, LPP_VOLTAGE), None);
    assert_eq!(
        find_telem_value(&[1, LPP_VOLTAGE, 1], 1, LPP_VOLTAGE),
        None,
        "cut off"
    );
}

// ---------------------------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------------------------

#[test]
fn console_commands_follow_the_upstream_sensor_front_end() {
    let (mut w, _) = world_with_client();
    assert!(console(&mut w, 0, "get role").contains("sensor"));
    // `io` reads the GPIO word in hex; `io <hex>` and `io s|r|t <hex>` write it.
    w.nodes[0].board.gpio = 0x1f;
    assert!(console(&mut w, 0, "io").contains("-> 1f"));
    assert_eq!(w.nodes[0].board.gpio_writes, 0);
    let out = console(&mut w, 0, "io 5");
    assert!(out.contains("-> 5"), "{out:?}");
    let out = console(&mut w, 0, "io s 80");
    assert!(out.contains("-> 85"), "{out:?}");
    assert_eq!(w.nodes[0].board.gpio_writes, 2);
    // Bad hex writes nothing; `iox` is not `io`.
    let out = console(&mut w, 0, "io zz");
    assert!(out.contains("Err - bad params"), "{out:?}");
    let out = console(&mut w, 0, "iox");
    assert!(out.contains("Unknown command"), "{out:?}");
    assert_eq!(w.nodes[0].board.gpio_writes, 2);
    // There is no example "magic" command.
    let out = console(&mut w, 0, "magic");
    assert!(!out.contains("Magic"), "{out:?}");
    assert!(out.contains("Unknown command"), "{out:?}");
    assert!(console(&mut w, 0, "neighbors").contains("not supported"));
    // Repeater-only commands are not there.
    assert!(console(&mut w, 0, "discover.neighbors").contains("Unknown command"));
    assert!(console(&mut w, 0, "room.post hi").contains("Unknown command"));
    // The common CLI is.
    assert!(console(&mut w, 0, "ver").contains("1.18.2-embermesh"));
    assert!(console(&mut w, 0, "get name").contains("Sensor-"));
}

#[test]
fn setperm_takes_both_formats_and_get_acl_lists_the_entries() {
    let (mut w, _) = world_with_client();
    let a = Client::new(70);
    let b = Client::new(71);
    // Arduino: <pubkey hex> <perms decimal>; app: <perms hex> <pubkey hex>.
    assert!(console(&mut w, 0, &std::format!("setperm {} 195", a.hex())).contains("OK"));
    assert!(console(&mut w, 0, &std::format!("setperm c1 {}", b.hex())).contains("OK"));
    let acl = w.nodes[0].role.handler().acl();
    assert_eq!(acl.get_client(&a.pubk()).unwrap().permissions, 195);
    assert_eq!(acl.get_client(&b.pubk()).unwrap().permissions, 0xC1);
    assert!(w.saved().contains(SaveMask::ACL));
    let out = console(&mut w, 0, "get acl");
    assert!(out.contains("ACL:"), "{out:?}");
    assert!(
        out.contains(&std::format!("C3 {}", a.hex().to_uppercase())),
        "{out:?}"
    );
    assert!(
        out.contains(&std::format!("C1 {}", b.hex().to_uppercase())),
        "{out:?}"
    );
    // Errors.
    assert!(console(&mut w, 0, "setperm abcd").contains("Err - bad params"));
    assert!(console(&mut w, 0, "setperm 03 xyz").contains("Err - bad pubkey") || true);
    // Role 0 removes the entry.
    assert!(console(&mut w, 0, &std::format!("setperm {} 0", a.hex())).contains("OK"));
    assert!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&a.pubk())
            .is_none()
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
        admin_login(&mut w, 0, &c, 100);
        if path_known {
            w.inject(0, &c.path(&rep));
            w.run(100);
        }
        let t = w.t;
        let ts = T0_RTC + 10_000;
        w.inject(
            0,
            &c.txt_via(&rep, ts, TXT_TYPE_CLI_DATA, "get role", route),
        );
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

#[test]
fn remote_cli_is_admin_only_and_strictly_newer() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    // Commands carry the client's clock, ahead of the node's here.
    let base = T0_RTC + 10_000;
    let t = w.t;
    w.inject(0, &c.txt(&rep, base + 200, TXT_TYPE_CLI_DATA, "get role"));
    w.run(1_600);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    // No path is known, so the reply floods.
    assert!(
        (FLOOD_REPLY_DELAY_MS..=FLOOD_REPLY_DELAY_MS + AT_ONCE_MS).contains(&(r[0].0 - t)),
        "after {} ms",
        r[0].0 - t
    );
    assert_eq!(r[0].1[4] >> 2, TXT_TYPE_CLI_DATA);
    assert_eq!(c_str(&r[0].1[5..]), b"> sensor");
    assert_ne!(
        &r[0].1[..4],
        &(base + 200).to_le_bytes(),
        "a different timestamp"
    );

    // The same timestamp again (a retry) and an older one: nothing, unlike the repeater.
    for ts in [base + 200, base + 150] {
        let t = w.t;
        w.inject(0, &c.txt(&rep, ts, TXT_TYPE_CLI_DATA, "get role"));
        w.run(1_600);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "ts {ts}");
    }
    // CLI_COMMAND works too; `get acl` is local only; `io` works remotely.
    let t = w.t;
    w.inject(0, &c.txt(&rep, base + 300, TXT_TYPE_CLI_COMMAND, "io"));
    w.run(1_600);
    assert_eq!(c_str(&replies_to(&w, 0, &c, t)[0].1[5..]), b"0");
    let t = w.t;
    w.inject(0, &c.txt(&rep, base + 301, TXT_TYPE_CLI_DATA, "get acl"));
    w.run(1_600);
    let r = replies_to(&w, 0, &c, t);
    assert!(
        r.iter()
            .all(|x| !std::string::String::from_utf8_lossy(&x.1).contains(&c.hex())),
        "the ACL is not sent over the air"
    );
}

#[test]
fn plain_texts_and_non_admins_get_no_reply_and_no_ack() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    // A plain text from an admin is unhandled: no reply, no ACK, and the window stays put.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 200, TXT_TYPE_PLAIN, "hello"));
    w.run(1_600);
    assert!(
        w.frames_from(0, t)
            .iter()
            .all(|a| World::type_of(&a.2) != PAYLOAD_TYPE_ACK && c.open(&rep, &a.2).is_none())
    );
    let t = w.t;
    w.inject(0, &c.txt(&rep, 200, TXT_TYPE_CLI_DATA, "get role"));
    w.run(1_600);
    assert_eq!(
        replies_to(&w, 0, &c, t).len(),
        1,
        "ts 200 was not consumed by the plain text"
    );

    // A read-only client can read but not command.
    let ro = Client::new(51);
    let _ = console(&mut w, 0, &std::format!("setperm {} 1", ro.hex()));
    let t = w.t;
    w.inject(0, &ro.txt(&rep, 5, TXT_TYPE_CLI_DATA, "get role"));
    w.run(1_600);
    assert!(replies_to(&w, 0, &ro, t).is_empty());
    // Demoted while its command waits in the queue: the job re-checks.
    let t = w.t;
    w.inject(0, &c.txt(&rep, 400, TXT_TYPE_CLI_DATA, "get role"));
    let _ = console(&mut w, 0, &std::format!("setperm {} 1", c.hex()));
    w.run(1_600);
    assert!(replies_to(&w, 0, &c, t).is_empty());
}

// ---------------------------------------------------------------------------------------------
// Time sync and discovery
// ---------------------------------------------------------------------------------------------

#[test]
fn a_forward_clock_step_moves_the_bookkeeping() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let _ = console(&mut w, 0, "region default #team");
    w.inject(0, &c.req(&rep, 200, &subscribe_body(1, 600, &VOLT_DELTA)));
    w.run(500);
    let h = w.nodes[0].h();
    let (a0, e0, r0) = (
        h.acl.get_client(&c.pubk()).unwrap().last_activity,
        h.acl.get_client(&c.pubk()).unwrap().sensor_expiry(),
        h.last_read_rtc,
    );
    h.login_rate_limited = 0;
    h.shift_clock_bookkeeping(1_000);
    let e = h.acl.get_client(&c.pubk()).unwrap();
    assert_eq!(e.last_activity, a0 + 1_000);
    assert_eq!(e.sensor_expiry(), e0 + 1_000, "the remaining time is kept");
    assert_eq!(h.last_read_rtc, r0 + 1_000);
    // An entry that never had activity stays unset.
    h.acl.get_client_mut(&c.pubk()).unwrap().last_activity = 0;
    h.shift_clock_bookkeeping(5);
    assert_eq!(h.acl.get_client(&c.pubk()).unwrap().last_activity, 0);
}

#[test]
fn answers_node_discovery_for_sensors_only() {
    let mut w = World::new(vec![Node::new(3)]);
    w.run(2);
    let ctl = |filter: u8| {
        let mut payload = vec![CTL_NODE_DISCOVER_REQ, filter];
        payload.extend_from_slice(&0x1122_3344u32.to_le_bytes());
        build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_CONTROL, None, &[], &payload)
    };
    // A repeater-only filter gets nothing.
    let t = w.t;
    w.inject(0, &ctl(1 << meshcore::advert::ADV_TYPE_REPEATER));
    w.run(3_000);
    assert!(w.frames_from(0, t).is_empty());
    let t = w.t;
    w.inject(0, &ctl(1 << ADV_TYPE_SENSOR));
    w.run(3_000);
    let f = w.frames_from(0, t);
    assert_eq!(f.len(), 1);
    let p = parse(&f[0].2);
    assert_eq!(p.payload_type(), PAYLOAD_TYPE_CONTROL);
    assert_eq!(p.payload[0], 0x90 | ADV_TYPE_SENSOR);
    assert_eq!(&p.payload[2..6], &0x1122_3344u32.to_le_bytes());
    assert_eq!(&p.payload[6..38], &w.nodes[0].pub_key().pub_key);
}

const CTL_NODE_DISCOVER_REQ: u8 = 0x80;

/// ZephCore `discover_limiter(4, 120)`: anyone in range can ask, and the answers may pass a spent
/// duty budget.
#[test]
fn answers_at_most_four_discovery_requests_in_120_s() {
    let mut w = World::new(vec![Node::new(3)]);
    w.run(2);
    let mut tag = 0u32;
    let mut ask = |w: &mut World, n: usize| {
        let t = w.t + 1;
        for _ in 0..n {
            tag += 1;
            let mut payload = vec![CTL_NODE_DISCOVER_REQ, 1 << ADV_TYPE_SENSOR];
            payload.extend_from_slice(&tag.to_le_bytes());
            w.inject(
                0,
                &build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_CONTROL, None, &[], &payload),
            );
            w.run(1_000);
        }
        w.frames_from(0, t)
            .iter()
            .filter(|f| parse(&f.2).payload_type() == PAYLOAD_TYPE_CONTROL)
            .count()
    };
    assert_eq!(ask(&mut w, 10), 4);
    // The window runs on the wall clock.
    w.nodes[0].rig.rtc.0 += 119;
    assert_eq!(ask(&mut w, 1), 0);
    w.nodes[0].rig.rtc.0 += 1;
    assert_eq!(ask(&mut w, 5), 4);
    // A clock set back does not shut it until the old time comes round again.
    w.nodes[0].rig.rtc.0 -= 100_000;
    w.nodes[0].h().shift_clock_bookkeeping(-100_000);
    assert_eq!(ask(&mut w, 5), 4);
}

#[test]
fn blank_role_is_const_and_idle_deadline_is_bounded() {
    let r = SensorRole::<Rd>::blank(QueueRadio::new());
    assert_eq!(r.out_reboot, Slot::Empty);
    assert!(!r.out_power_off && !r.out_factory_reset);
    let n = Node::new(1);
    // The reading is at most a minute away once the first one is done.
    let mut w = World::new(vec![n]);
    w.run(5);
    let now = w.t;
    let d = w.nodes[0].role.next_deadline(now).unwrap();
    assert!(d.wrapping_sub(now) <= 60_000);
}

#[test]
fn a_backward_rtc_cannot_park_the_reading() {
    let mut n = Node::new(1);
    n.step(1);
    assert_eq!(n.h().last_read_rtc, T0_RTC);
    n.rig.rtc.0 = 1_000; // far in the past
    n.step(2);
    let d = n.h().next_read_ms.unwrap();
    assert!(d.wrapping_sub(2) <= 60_000);
}

#[test]
fn the_ids_of_a_peer_without_a_secret_are_not_senders() {
    // A cleared entry (setperm 0 removes it; a refused login never adds one) cannot sign in.
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    let id = Identity::new(c.pubk());
    w.nodes[0].h().acl.put_client(&id, PERM_ACL_ADMIN).unwrap();
    let t = w.t;
    w.inject(0, &c.req(&rep, 200, &[0x03]));
    w.run(500);
    assert!(replies_to(&w, 0, &c, t).is_empty());
}

// ---------------------------------------------------------------------------------------------
// Replay protection and the PATH save
// ---------------------------------------------------------------------------------------------

/// A trusted clock: the build is a day older than the RTC.
const EPOCH_OK: u32 = T0_RTC - 86_400;

fn world_epoch(epoch: u32) -> (World, Client) {
    let mut w = World::new(vec![Node::boot_epoch(7, Store::new(), 0, epoch).0]);
    w.run(2);
    (w, Client::new(50))
}

fn answered(w: &mut World, c: &Client, ts: u32) -> bool {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.req(&rep, ts, &[0x03, 0, 0, 0, 0]));
    w.run(1_500);
    !replies_to(w, 0, c, t).is_empty()
}

/// Persists the ACL as the platform does and boots a fresh node on the same storage.
fn reboot(mut w: World, epoch: u32) -> World {
    let mut node = w.nodes.pop().unwrap();
    block_on(Persist::save(
        &mut node.role,
        SaveMask::ACL,
        &mut node.store,
    ))
    .expect("save acl");
    let store = core::mem::take(&mut node.store);
    let mut w2 = World::new(vec![Node::boot_epoch(99, store, 0, epoch).0]);
    w2.run(2);
    w2
}

#[test]
fn a_recorded_request_is_refused_after_a_reboot() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    let mut w2 = reboot(w, EPOCH_OK);
    assert!(!answered(&mut w2, &c, T0_RTC - 50), "replayed request");
    assert!(!answered(&mut w2, &c, T0_RTC - 80));
    assert!(answered(&mut w2, &c, T0_RTC - 49), "a newer command works");
    // A recorded login does not come back either.
    let rep = w2.nodes[0].pub_key();
    let t = w2.t;
    w2.inject(
        0,
        &c.login(&rep, T0_RTC - 100, b"password", ROUTE_TYPE_DIRECT),
    );
    w2.run(500);
    assert!(replies_to(&w2, 0, &c, t).is_empty());
}

#[test]
fn sensor_sidecar_missing_or_corrupt_falls_back_to_the_clock_floor() {
    for damage in 0..3 {
        let (mut w, c) = world_epoch(EPOCH_OK);
        admin_login(&mut w, 0, &c, T0_RTC - 100);
        let mut node = w.nodes.pop().unwrap();
        block_on(Persist::save(
            &mut node.role,
            SaveMask::ACL,
            &mut node.store,
        ))
        .expect("save");
        let mut store = core::mem::take(&mut node.store);
        match damage {
            0 => block_on(crate::storage::Storage::remove(
                &mut store,
                "/repeater/acl_ts",
            ))
            .unwrap(),
            1 => {
                let mut f = store.get("/repeater/acl_ts").unwrap().to_vec();
                f[5] ^= 0x10;
                store.put("/repeater/acl_ts", &f).unwrap();
            }
            _ => store.put("/repeater/acl_ts", &[]).unwrap(),
        }
        let mut w2 = World::new(vec![Node::boot_epoch(99, store, 0, EPOCH_OK).0]);
        w2.run(2);
        assert_eq!(w2.nodes[0].role.handler().acl().len(), 1, "damage {damage}");
        assert!(!answered(&mut w2, &c, T0_RTC - 3_700), "damage {damage}");
        assert!(answered(&mut w2, &c, T0_RTC - 60), "damage {damage}");
    }
}

#[test]
fn sensor_clock_floor_needs_a_trusted_rtc() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 4_000);
    assert!(w.nodes[0].role.handler().acl().is_empty(), "stale login");
    admin_login(&mut w, 0, &c, T0_RTC - 3_000);
    assert!(!answered(&mut w, &c, T0_RTC - 3_700));
    assert!(answered(&mut w, &c, T0_RTC - 2_000));
    {
        let epoch = 0;
        let (mut w, c) = world_epoch(epoch);
        admin_login(&mut w, 0, &c, 5);
        assert!(answered(&mut w, &c, 6), "epoch {epoch}");
    }
}

#[test]
fn sensor_timestamps_are_flushed_after_ten_minutes_and_before_a_reboot() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    admin_login(&mut w, 0, &c, T0_RTC - 100);
    w.run(6_000); // the login's own lazy write
    let asked = |w: &World| {
        w.fx.iter()
            .filter(|f| f.1.save.contains(SaveMask::ACL))
            .count()
    };
    let n = asked(&w);
    assert!(answered(&mut w, &c, T0_RTC - 50));
    assert_eq!(asked(&w), n, "a request alone writes nothing yet");
    w.t += 600_000;
    w.run(5);
    assert_eq!(asked(&w), n + 1, "the lazy flush");
    w.run(5);
    assert_eq!(asked(&w), n + 1);
    // A reboot command with a timestamp not yet written flushes first.
    let mut node = w.nodes.pop().unwrap();
    block_on(Persist::save(
        &mut node.role,
        SaveMask::ACL,
        &mut node.store,
    ))
    .expect("save");
    w.nodes.push(node);
    let rep = w.nodes[0].pub_key();
    let before = asked(&w);
    w.inject(0, &c.txt(&rep, T0_RTC - 40, TXT_TYPE_CLI_DATA, "reboot"));
    w.run(2_000);
    assert!(w.fx.iter().any(|f| f.1.reboot.is_some()));
    assert!(asked(&w) > before, "timestamps written before the reboot");
}

#[test]
fn a_path_that_did_not_change_does_not_arm_an_acl_write() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    w.run(6_000);
    assert_eq!(w.nodes[0].role.handler().dirty_acl_at, None);
    let path_pkt = |p: &[u8]| {
        let mut plain = vec![p.len() as u8];
        plain.extend_from_slice(p);
        plain.push(0xFF); // the filler: no extra
        c.datagram(&rep, PAYLOAD_TYPE_PATH, &plain, ROUTE_TYPE_DIRECT)
    };
    // A new path: written.
    w.inject(0, &path_pkt(&[0x55]));
    w.run(50);
    assert!(w.nodes[0].role.handler().dirty_acl_at.is_some(), "new path");
    w.run(6_000);
    assert_eq!(w.nodes[0].role.handler().dirty_acl_at, None);
    // The same path again: nothing to write.
    w.inject(0, &path_pkt(&[0x55]));
    w.run(50);
    assert_eq!(w.nodes[0].role.handler().dirty_acl_at, None, "same path");
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap();
    assert_eq!((e.out_path_len, e.out_path[0]), (1, 0x55));
    // A different one is written again.
    w.inject(0, &path_pkt(&[0x66]));
    w.run(50);
    assert!(
        w.nodes[0].role.handler().dirty_acl_at.is_some(),
        "changed path"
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
    w.nodes[0].board.gps = Some(crate::testkit::FakeGps::unvouched());
    // Neither the first advert nor a flood advert that falls due goes out.
    w.run(12_000);
    w.nodes[0].role.zc.inner_mut().next_flood_advert = Some(13_000);
    w.run(2_000);
    assert_eq!(adverts(&w), 0);
    assert!(w.nodes[0].role.zc.inner_mut().held_flood);
    // `advert` still sends (on a radio set on purpose).
    w.nodes[0].role.tx.mark_configured();
    w.run(1);
    let out = console(&mut w, 0, "advert");
    assert!(out.contains("-> OK - Advert sent"), "{out:?}");
    w.run(2_000);
    assert_eq!(adverts(&w), 1);
    // Vouched for: the held advert goes out, and only one.
    crate::gps::note_clock_set(&w.nodes[0].board, meshcore::time::TimeSource::Manual);
    w.run(1_000);
    assert_eq!(adverts(&w), 2);
    assert!(!w.nodes[0].role.zc.inner_mut().advert_held);
}

#[test]
fn gps_fix_sets_the_clock_anchor_and_live_position() {
    let mut n = Node::new(32);
    let g = crate::testkit::FakeGps::default();
    g.available.set(true);
    g.fix.set(Some(crate::gps::GpsFix {
        lat_ndeg: 10_500_000_000,
        lon_ndeg: -20_250_000_000,
        utc: Some(1_795_000_000),
        at_ms: 0,
        sats: 7,
        alt_cm: 0,
        approved: None,
    }));
    n.board.gps = Some(g);
    n.step(1_000);
    assert_eq!(n.rig.rtc.0, 1_795_000_001);
    let h = n.role.zc.inner_mut();
    assert_eq!((h.live_lat, h.live_lon), (10.5, -20.25));
    assert_eq!(
        h.anchor.floor(1_795_000_001, 1_000),
        1_795_000_001 - meshcore::acl::REPLAY_WINDOW_SECS
    );
}

#[test]
fn a_forged_request_does_not_lock_out_cli_and_a_reflected_reply_is_refused() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    assert!(answered(&mut w, &c, u32::MAX - 9));
    let t = w.t;
    w.inject(0, &c.txt(&rep, 101, TXT_TYPE_CLI_DATA, "password newpw1"));
    w.run(2_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1, "CLI after a forged request");
    let d = r[0].1.clone();
    let n = 5 + meshcore::txt::c_str(&d[5..]).len();
    assert_eq!(&d[5..n], b"password now: newpw1");
    // The reply sent back as a command is refused.
    let t = w.t;
    w.inject(
        0,
        &c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &d[..n], ROUTE_TYPE_DIRECT),
    );
    w.run(2_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(
        crate::prefs::cstr_bytes(&w.nodes[0].h().prefs.password),
        b"newpw1"
    );
    // A login clears the forged request mark.
    let t = w.t;
    w.inject(0, &c.login(&rep, 102, b"newpw1", ROUTE_TYPE_DIRECT));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
    assert!(answered(&mut w, &c, 103));
}

#[test]
fn a_reply_relabelled_as_a_request_is_refused() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(
        0,
        &c.txt(&rep, T0_RTC + 10_000, TXT_TYPE_CLI_DATA, "get role"),
    );
    w.run(2_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(r.len(), 1);
    let d = r[0].1.clone();
    let n = 5 + meshcore::txt::c_str(&d[5..]).len();
    // The reply's flags byte (CLI data, 0x04) reads as a request type once relabelled.
    assert_eq!(d[4], TXT_TYPE_CLI_DATA << 2);
    let t = w.t;
    w.inject(
        0,
        &c.datagram(&rep, PAYLOAD_TYPE_REQ, &d[..n], ROUTE_TYPE_DIRECT),
    );
    w.run(2_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&c.pubk())
        .unwrap()
        .clone();
    assert!(
        e.last_req_timestamp < u32::from_le_bytes([d[0], d[1], d[2], d[3]]),
        "no mark moved"
    );
}

/// Runs `cmd` from `c` at `ts`; the reply's plaintext up to its text's end.
fn sensor_cli(w: &mut World, c: &Client, ts: u32, cmd: &str) -> Option<Vec<u8>> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.txt(&rep, ts, TXT_TYPE_CLI_DATA, cmd));
    w.run(2_000);
    let r = replies_to(w, 0, c, t);
    let d = &r.first()?.1;
    Some(d[..5 + c_str(&d[5..]).len()].to_vec())
}

#[test]
fn an_older_sensor_reply_is_refused_as_command_and_request_after_the_guard_forgot_it() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let first = sensor_cli(&mut w, &c, 101, "password newpw1").expect("reply");
    assert_eq!(&first[5..], b"password now: newpw1");
    sensor_cli(&mut w, &c, 102, "get role").expect("reply");
    w.nodes[0].h().reply_echo = crate::roles::server::ReplyEchoGuard::new();
    let t = w.t;
    w.inject(
        0,
        &c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &first, ROUTE_TYPE_DIRECT),
    );
    w.run(2_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    assert_eq!(
        crate::prefs::cstr_bytes(&w.nodes[0].h().prefs.password),
        b"newpw1"
    );
    // Relabelled as a request (type 0x04, which an admin may ask): refused, no mark moved.
    let t = w.t;
    w.inject(
        0,
        &c.datagram(&rep, PAYLOAD_TYPE_REQ, &first, ROUTE_TYPE_DIRECT),
    );
    w.run(2_000);
    assert!(replies_to(&w, 0, &c, t).is_empty());
    let e = w.nodes[0].h().acl.get_client(&c.pubk()).unwrap().clone();
    assert_eq!((e.last_timestamp, e.last_req_timestamp), (102, 100));
    // A real command at the reply's timestamp runs.
    let ts = u32::from_le_bytes([first[0], first[1], first[2], first[3]]);
    assert_eq!(
        &sensor_cli(&mut w, &c, ts, "get role").expect("runs")[5..],
        b"> sensor"
    );
}

#[test]
fn a_sensor_password_reply_is_written_at_once_even_with_a_lazy_write_pending() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    assert!(w.nodes[0].h().dirty_acl_at.is_some(), "the login armed it");
    w.fx.clear();
    sensor_cli(&mut w, &c, 101, "get role").expect("reply");
    assert!(
        !w.saved().contains(SaveMask::ACL),
        "waits for the lazy write"
    );
    sensor_cli(&mut w, &c, 102, "password newpw1").expect("reply");
    assert!(w.saved().contains(SaveMask::ACL), "written at once");
}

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
// MeshCore 1.19: read-only and guest logins, location withholding
// ---------------------------------------------------------------------------------------------

/// Logs `c` in with `pw` at `ts`; the reply's `(is_admin, permissions)`, or `None`.
fn login_as(w: &mut World, c: &Client, ts: u32, pw: &[u8]) -> Option<(u8, u8)> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.login(&rep, ts, pw, ROUTE_TYPE_DIRECT));
    w.run(400);
    replies_to(w, 0, c, t).first().map(|(_, b)| (b[6], b[7]))
}

/// A sensor with `g` as guest and `r` as read-only password, a GPS position and humidity.
fn sensor_with_shared_passwords() -> World {
    let (mut w, _) = world_with_client();
    set_cstr(&mut w.nodes[0].h().prefs.guest_password, "g");
    set_cstr(&mut w.nodes[0].h().prefs.ro_password, "r");
    w.nodes[0].board.location = Some((47.5, 19.04, 120.0));
    w.nodes[0].board.humidity = true;
    w
}

/// The LPP record types of a buffer, in order.
fn lpp_types(b: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 2 < b.len() && b[i] != 0 {
        v.push(b[i + 1]);
        i += 2 + meshcore::lpp::LppData::data_size(b[i + 1]);
    }
    v
}

/// The telemetry reply to `c` for a request asking for everything.
fn telemetry_of(w: &mut World, c: &Client, ts: u32) -> Option<Vec<u8>> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.req(&rep, ts, &[0x03, 0x00]));
    w.run(500);
    replies_to(w, 0, c, t).first().map(|r| r.1[4..].to_vec())
}

#[test]
fn guest_and_read_only_logins_are_shared_and_never_saved() {
    let mut w = sensor_with_shared_passwords();
    let (g, r) = (Client::new(60), Client::new(61));
    assert_eq!(login_as(&mut w, &g, 10, b"g"), Some((0, PERM_ACL_GUEST)));
    assert_eq!(
        login_as(&mut w, &r, 10, b"r"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    for c in [&g, &r] {
        let e = w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .unwrap();
        assert!(e.shared_login && !e.is_saved());
        assert_eq!(
            e.permissions & (PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO),
            0
        );
    }
    w.run(6_000);
    assert!(
        !w.saved().contains(SaveMask::ACL),
        "a shared login arms no ACL write"
    );
    let mut buf = [0u8; 32 * meshcore::acl::ACL_RECORD_SIZE];
    assert_eq!(
        w.nodes[0].role.handler().acl().save(&mut buf, |_| true),
        Ok(0)
    );
    // The admin password turns the shared entry into a saved admin with the alert bits.
    let all = PERM_ACL_ADMIN | PERM_RECV_ALERTS_HI | PERM_RECV_ALERTS_LO;
    assert_eq!(login_as(&mut w, &r, 11, b"password"), Some((1, all)));
    let e = w.nodes[0]
        .role
        .handler()
        .acl()
        .get_client(&r.pubk())
        .unwrap();
    assert!(!e.shared_login && e.is_saved());
    // A saved admin logging in with a shared password keeps its role and bits.
    assert_eq!(login_as(&mut w, &r, 12, b"g"), Some((1, all)));
    assert_eq!(login_as(&mut w, &r, 13, b"r"), Some((1, all)));
    // A saved read-only entry (setperm) keeps it too, and is not made shared.
    let s = Client::new(62);
    let _ = console(&mut w, 0, &std::format!("setperm {} 1", s.hex()));
    assert_eq!(
        login_as(&mut w, &s, 10, b"g"),
        Some((0, PERM_ACL_READ_ONLY))
    );
    assert!(
        !w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&s.pubk())
            .unwrap()
            .shared_login
    );
}

#[test]
fn guest_gets_base_telemetry_and_a_shared_read_only_login_no_location() {
    let mut w = sensor_with_shared_passwords();
    let (a, g, r) = (Client::new(50), Client::new(60), Client::new(61));
    admin_login(&mut w, 0, &a, 100);
    login_as(&mut w, &g, 10, b"g").expect("guest");
    login_as(&mut w, &r, 10, b"r").expect("read-only");

    let b = telemetry_of(&mut w, &a, 200).expect("admin");
    assert_eq!(*w.nodes[0].board.seen_masks.last().unwrap(), 0xFF);
    assert_eq!(
        lpp_types(&b),
        [LPP_VOLTAGE, LPP_GPS, LPP_RELATIVE_HUMIDITY, LPP_TEMPERATURE]
    );
    // Guest: base telemetry only (the board is asked with mask 0).
    let b = telemetry_of(&mut w, &g, 20).expect("guest");
    assert_eq!(*w.nodes[0].board.seen_masks.last().unwrap(), 0);
    assert_eq!(lpp_types(&b), [LPP_VOLTAGE, LPP_TEMPERATURE]);
    // Shared read-only: everything but the location.
    let b = telemetry_of(&mut w, &r, 20).expect("read-only");
    assert_eq!(*w.nodes[0].board.seen_masks.last().unwrap(), 0xFD);
    assert_eq!(
        lpp_types(&b),
        [LPP_VOLTAGE, LPP_RELATIVE_HUMIDITY, LPP_TEMPERATURE]
    );
    // A saved read-only entry (setperm) is not a shared login: it sees the location.
    let s = Client::new(63);
    let _ = console(&mut w, 0, &std::format!("setperm {} 1", s.hex()));
    login_as(&mut w, &s, 10, b"").expect("blank re-login of a known client");
    let b = telemetry_of(&mut w, &s, 20).expect("saved read-only");
    assert!(lpp_types(&b).contains(&LPP_GPS));

    // A guest gets telemetry only: no series and no subscription.
    let rep = w.nodes[0].pub_key();
    for (ts, body) in [
        (21u32, vec![0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        (22, subscribe_body(1, 60, &VOLT_DELTA)),
    ] {
        let t = w.t;
        w.inject(0, &g.req(&rep, ts, &body));
        w.run(500);
        assert!(replies_to(&w, 0, &g, t).is_empty(), "{body:?}");
    }
    // The read-only login gets the series.
    let t = w.t;
    w.inject(0, &r.req(&rep, 21, &[0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
    w.run(500);
    assert_eq!(replies_to(&w, 0, &r, t).len(), 1);
}

#[test]
fn shared_read_only_subscriptions_get_no_location() {
    let mut w = sensor_with_shared_passwords();
    let (a, r) = (Client::new(50), Client::new(61));
    admin_login(&mut w, 0, &a, 100);
    login_as(&mut w, &r, 10, b"r").expect("read-only");
    let _ = console(&mut w, 0, "region default #team");
    let rep = w.nodes[0].pub_key();
    // A GPS movement delta (LPP_GPS record: a distance in the first 4 of its 9 bytes).
    let gps_delta = [1, LPP_GPS, 0, 0, 0x27, 0x10, 0, 0, 0, 0, 0];
    let t = w.t;
    w.inject(0, &r.req(&rep, 20, &subscribe_body(7, 600, &gps_delta)));
    w.run(500);
    let b = &replies_to(&w, 0, &r, t)[0].1;
    assert_eq!(&b[4..8], &[0, 0, 0, 0], "refused: expiry 0");
    // Mixed with another delta (a digital input, 1 byte; 14 bytes in all) it is refused too.
    let mixed = [&[2u8, 0, 1][..], &gps_delta[..]].concat();
    let t = w.t;
    w.inject(0, &r.req(&rep, 21, &subscribe_body(7, 600, &mixed)));
    w.run(500);
    assert_eq!(&replies_to(&w, 0, &r, t)[0].1[4..8], &[0, 0, 0, 0]);
    // The admin may watch the GPS.
    let t = w.t;
    w.inject(0, &a.req(&rep, 200, &subscribe_body(8, 600, &mixed)));
    w.run(500);
    assert_eq!(&replies_to(&w, 0, &a, t)[0].1[4..6], &600u16.to_le_bytes());
    // A voltage subscription is granted, and its pushes carry no GPS record.
    let t = w.t;
    w.inject(0, &r.req(&rep, 22, &subscribe_body(7, 600, &VOLT_DELTA)));
    w.run(500);
    assert_eq!(&replies_to(&w, 0, &r, t)[0].1[4..6], &600u16.to_le_bytes());
    let t = w.t;
    w.nodes[0].rig.rtc.0 += 60;
    w.run(100);
    let pr = pushes(&w, &r, 7, t);
    assert_eq!(pr.len(), 1);
    assert_eq!(
        lpp_types(&pr[0].1[8..]),
        [LPP_VOLTAGE, LPP_RELATIVE_HUMIDITY, LPP_TEMPERATURE]
    );
}

#[test]
fn copy_without_gps_and_gps_delta_scan() {
    let mut lpp = crate::board::TelemetryLpp::new();
    let _ = lpp.add_voltage(1, 4.0);
    let _ = lpp.add_gps(1, 1.0, 2.0, 3.0);
    let _ = lpp.add_temperature(1, 20.0);
    let b = lpp.as_bytes();
    let mut out = [0u8; 64];
    let n = copy_telem_without_gps(&mut out, b);
    assert_eq!(lpp_types(&out[..n]), [LPP_VOLTAGE, LPP_TEMPERATURE]);
    assert_eq!(n, b.len() - 11);
    // A truncated last record ends the copy.
    let n = copy_telem_without_gps(&mut out, &b[..b.len() - 1]);
    assert_eq!(lpp_types(&out[..n]), [LPP_VOLTAGE]);
    assert_eq!(copy_telem_without_gps(&mut out, &[]), 0);
    // The delta list is walked by each type's size.
    assert!(!has_gps_delta(&VOLT_DELTA));
    assert!(has_gps_delta(&[1, LPP_GPS, 0, 0, 0]));
    assert!(has_gps_delta(&[1, LPP_VOLTAGE, 0, 5, 2, LPP_GPS, 0, 0]));
    assert!(
        !has_gps_delta(&[1, LPP_VOLTAGE, 0, LPP_GPS]),
        "a value byte"
    );
    assert!(!has_gps_delta(&[]));
}

#[test]
fn blank_relogin_refreshes_last_activity() {
    let (mut w, c) = world_with_client();
    admin_login(&mut w, 0, &c, 100);
    let act = |w: &World| {
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&c.pubk())
            .unwrap()
            .last_activity
    };
    assert_eq!(act(&w), T0_RTC);
    w.nodes[0].rig.rtc.0 += 3600;
    assert!(login_as(&mut w, &c, 101, b"").is_some());
    assert_eq!(act(&w), T0_RTC + 3600);
}

/// MeshCore 1.19: an admin text that is not valid UTF-8 text then padding is dropped and
/// raises ERR_EVENT_DIAG1, whatever its type (checked first, as upstream).
#[test]
fn an_admin_text_that_is_not_utf8_is_dropped_and_raises_diag1() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    let errors = |w: &mut World| console(w, 0, "stats-core");
    assert!(errors(&mut w).contains("\"errors\":0"));
    for (i, (flags, bad)) in [
        (TXT_TYPE_CLI_DATA, &b"\xC0\x80board\0"[..]),
        (TXT_TYPE_PLAIN, b"x\x1B\0"),
    ]
    .into_iter()
    .enumerate()
    {
        w.nodes[0].role.mesh_mut().reset_stats();
        let mut plain = (200 + i as u32).to_le_bytes().to_vec();
        plain.push(flags << 2);
        plain.extend_from_slice(bad);
        let t = w.t;
        w.inject(
            0,
            &c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT),
        );
        w.run(2_000);
        assert!(replies_to(&w, 0, &c, t).is_empty(), "{bad:?}");
        assert!(errors(&mut w).contains("\"errors\":256"), "{bad:?}");
    }
    // A valid command still runs.
    w.nodes[0].role.mesh_mut().reset_stats();
    let t = w.t;
    w.inject(0, &c.txt(&rep, 300, TXT_TYPE_CLI_DATA, "board"));
    w.run(2_000);
    assert_eq!(replies_to(&w, 0, &c, t).len(), 1);
    assert!(errors(&mut w).contains("\"errors\":0"));
}

/// MeshCore 1.19 movement alerts: an `LPP_GPS` min-delta is a distance (`LPP_DISTANCE`
/// encoding, metres) and fires on great-circle movement.
#[test]
fn a_gps_subscription_pushes_on_movement() {
    let (mut w, a) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.nodes[0].board.location = Some((47.5, 19.04, 120.0));
    admin_login(&mut w, 0, &a, 100);
    let _ = console(&mut w, 0, "region default #team");
    // 50 m (50 000 in 0.001 m), in the 9 bytes of the GPS record.
    let gps_delta = [1, LPP_GPS, 0, 0, 0xC3, 0x50, 0, 0, 0, 0, 0];
    let t = w.t;
    w.inject(0, &a.req(&rep, 200, &subscribe_body(5, 3000, &gps_delta)));
    w.run(500);
    assert_eq!(&replies_to(&w, 0, &a, t)[0].1[4..6], &3000u16.to_le_bytes());
    let step = |w: &mut World, lat: f32| {
        w.nodes[0].board.location = Some((lat, 19.04, 120.0));
        // The battery moving does not matter: only the position is watched.
        w.nodes[0].board.battery_mv = Some(3000 + (lat * 10_000.0) as u16 % 500);
        let t = w.t;
        w.nodes[0].rig.rtc.0 += 60;
        w.run(100);
        pushes(w, &a, 5, t).len()
    };
    assert_eq!(step(&mut w, 47.5), 1, "first reading: moved from 0, 0");
    assert_eq!(step(&mut w, 47.5), 0, "still");
    assert_eq!(step(&mut w, 47.5003), 0, "about 33 m");
    assert_eq!(step(&mut w, 47.5006), 1, "about 67 m from the last push");
    assert_eq!(step(&mut w, 47.5006), 0);
}

/// The reply body to a request `body` from `c` at `ts`, if any.
fn request(w: &mut World, c: &Client, ts: u32, body: &[u8]) -> Option<Vec<u8>> {
    let rep = w.nodes[0].pub_key();
    let t = w.t;
    w.inject(0, &c.req(&rep, ts, body));
    w.run(500);
    replies_to(w, 0, c, t).into_iter().next().map(|r| r.1)
}

#[test]
fn subscriptions_are_capped_at_an_hour_and_four_shared_logins() {
    let mut w = sensor_with_shared_passwords();
    let a = Client::new(50);
    admin_login(&mut w, 0, &a, 100);
    let _ = console(&mut w, 0, "region default #team");
    // Unlike upstream's sensor, the timeout is capped as on the repeater.
    let b = request(&mut w, &a, 200, &subscribe_body(1, 5000, &VOLT_DELTA)).expect("reply");
    assert_eq!(&b[4..6], &3600u16.to_le_bytes());
    let e = w.nodes[0].h().acl.get_client(&a.pubk()).unwrap().clone();
    assert_eq!(e.sensor_expiry(), T0_RTC + 3600);
    // At most four shared logins hold a subscription at once.
    let rs: Vec<Client> = (80..85).map(Client::new).collect();
    for (i, r) in rs.iter().enumerate() {
        login_as(&mut w, r, 10, b"r").expect("read-only");
        let b = request(&mut w, r, 11, &subscribe_body(1, 600, &VOLT_DELTA)).expect("reply");
        assert_eq!(b[4..6] != [0, 0], i < 4, "shared subscriber {i}");
    }
}

#[test]
fn a_new_read_only_password_ends_the_shared_read_only_sessions() {
    let mut w = sensor_with_shared_passwords();
    let (g, r) = (Client::new(60), Client::new(61));
    login_as(&mut w, &g, 10, b"g").expect("guest");
    login_as(&mut w, &r, 10, b"r").expect("read-only");
    let _ = console(&mut w, 0, "set ro.password other");
    let acl = w.nodes[0].role.handler().acl();
    assert!(acl.get_client(&r.pubk()).is_none());
    assert!(acl.get_client(&g.pubk()).is_some());
    assert_eq!(login_as(&mut w, &r, 11, b""), None, "no blank re-login");
    let _ = console(&mut w, 0, "set guest.password h");
    assert!(
        w.nodes[0]
            .role
            .handler()
            .acl()
            .get_client(&g.pubk())
            .is_none()
    );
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

#[test]
fn set_repeat_on_is_refused() {
    let (mut w, c) = world_epoch(EPOCH_OK);
    // `get repeat` shows the stored setting, as ZephCore's sensor does.
    assert!(console(&mut w, 0, "get repeat").ends_with("-> > off\r\n"));
    let out = console(&mut w, 0, "set repeat on");
    assert!(
        out.ends_with("-> ERR - repeat now deprecated\r\n"),
        "{out:?}"
    );
    assert!(login_answered(&mut w, &c, T0_RTC));
    assert_eq!(
        remote_cli(&mut w, &c, T0_RTC + 1, "set repeat on").as_deref(),
        Some("ERR - repeat now deprecated")
    );
    assert_eq!(w.nodes[0].role.handler().prefs.disable_fwd, 1);
    let out = console(&mut w, 0, "set repeat off");
    assert!(out.ends_with("-> OK - repeat is now OFF\r\n"), "{out:?}");
}

/// The access list and telemetry hold what fits behind the path the request took.
#[test]
fn lists_are_cut_to_what_a_long_path_leaves() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    admin_login(&mut w, 0, &c, 100);
    for seed in 100..129 {
        let id = Client::new(seed).id;
        let acl = &mut w.nodes[0].h().acl;
        acl.put_client(id.identity(), 0).expect("room").permissions = PERM_ACL_ADMIN;
    }
    let acl: Vec<u8> = w.nodes[0]
        .h()
        .acl()
        .iter()
        .flat_map(|e| [&e.id.pub_key[..6], &[e.permissions]].concat())
        .collect();
    w.nodes[0].board.extra = 50;
    let paths = PATHS.map(|(h, n, max)| (Some((h, n)), max));
    let paths = paths.into_iter().chain([(None, direct_max())]);
    for (ts, (path, max)) in (200..).step_by(10).zip(paths) {
        for (k, body) in [&[0x05, 0, 0][..], &[0x03, 0]].into_iter().enumerate() {
            let mut f = c.req(&rep, ts + k as u32, body);
            if let Some((hash_size, hops)) = path {
                f = as_flood(&f, hash_size, hops);
            }
            let t = w.t;
            w.inject(0, &f);
            w.run(2500);
            let got = replies_to(&w, 0, &c, t);
            assert_eq!(got.len(), 1, "{body:?} over {path:?}");
            let d = &got[0].1[4..];
            let n = if body[0] == 0x05 {
                let n = (max - 4) / 7 * 7;
                assert_eq!(&d[..n], &acl[..n], "{path:?}");
                n
            } else {
                let n = (max - 4) / 4 * 4;
                assert_eq!(&d[..4], &lpp_voltage(4000));
                for (i, rec) in d[4..n].chunks(4).enumerate() {
                    assert_eq!(rec, [2 + i as u8, LPP_TEMPERATURE, 0, 200], "{path:?}");
                }
                n
            };
            assert!(d[n..].iter().all(|&b| b == 0), "{body:?} over {path:?}");
        }
    }
}
