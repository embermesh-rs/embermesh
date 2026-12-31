//! Room server tests: one node over `QueueRadio`, scripted clients, the testkit doubles and
//! `RamStorage`. Every wire expectation comes from ZephCore `app/RoomServerMesh.cpp`.

use std::boxed::Box;
use std::vec;
use std::vec::Vec;

use crate::roles::server::longpath::{PATHS, as_flood, direct_max};
use meshcore::acl::{
    ClientAcl, OUT_PATH_UNKNOWN, PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_WRITE,
    PERM_ACL_ROLE_MASK,
};
use meshcore::advert::{ADV_TYPE_REPEATER, ADV_TYPE_ROOM, AdvertDataBuilder};
use meshcore::consts::*;
use meshcore::crypto::{encrypt_then_mac, mac_then_decrypt, sha256_into};
use meshcore::dispatcher::Env;
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::mesh::MeshHandler;
use meshcore::packet::Packet;
use meshcore::rng::{CryptoRng, Rng};
use meshcore::txt::{TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, TXT_TYPE_SIGNED_PLAIN, c_str};

use super::handler::keep_alive_head;
use super::*;
use crate::board::{Board, TelemetryLpp};
use crate::cli::{CliCaps, OtaStart};
use crate::datastore::ServerStore;
use crate::prefs::{BuildDefaults, set_cstr};
use crate::roles::server::scope::FLOOD_REPLY_DELAY_MS;
use crate::roles::server::{ct_eq, fill_forgotten_marks};
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{FakeBoard, ManualRtc, QueueRadio, Rig, XorShiftRng};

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

/// A board that records the permission mask it was asked for and adds a channel-2 reading.
#[derive(Default)]
struct SensorBoard {
    inner: FakeBoard,
    masks: Vec<u8>,
    /// `start ota` reboots into the bootloader's BLE DFU mode, as on an nRF52.
    ble_dfu: bool,
    /// Further temperature records, on channels 3 and up.
    extra: u8,
}

impl Board for SensorBoard {
    fn manufacturer(&self) -> &str {
        self.inner.manufacturer()
    }
    fn battery_mv(&mut self) -> Option<u16> {
        self.inner.battery_mv()
    }
    fn mcu_temperature_c(&mut self) -> Option<f32> {
        self.inner.mcu_temperature_c()
    }
    fn external_powered(&mut self) -> Option<bool> {
        self.inner.external_powered()
    }
    fn gps(&self) -> Option<&dyn crate::gps::GpsLink> {
        self.inner.gps()
    }
    fn query_sensors(&mut self, perm_mask: u8, out: &mut TelemetryLpp) -> bool {
        self.masks.push(perm_mask);
        let ok = out.add_temperature(2, 20.0).is_ok();
        for i in 0..self.extra {
            let _ = out.add_temperature(3 + i, 20.0);
        }
        ok
    }
    fn ota_start(&mut self) -> OtaStart {
        if self.ble_dfu {
            OtaStart::RebootToDfu
        } else {
            OtaStart::Unavailable
        }
    }
}

/// One room server with its doubles; `t` is the millisecond clock.
struct Room {
    role: RoomServerRole<Rd>,
    rig: Rig,
    board: SensorBoard,
    store: Store,
    t: u32,
    /// `(time, frame)` of every transmission.
    air: Vec<(u32, Vec<u8>)>,
    /// Every non-empty effect the role returned, with its time.
    fx: Vec<(u32, Effects)>,
}

impl Room {
    fn boot_on(seed: u64, store: Store) -> (Box<Self>, BootReport) {
        Self::boot_epoch(seed, store, 0)
    }

    /// Boots with a nonzero `trusted` as a platform whose retained clock survived a warm reset would:
    /// the replay floor is anchored to `T0_RTC` (zero: no anchor, no floor).
    fn boot_epoch(seed: u64, store: Store, trusted: u32) -> (Box<Self>, BootReport) {
        Self::boot_cfg(seed, store, trusted, &cfg())
    }

    /// [`Self::boot_epoch`] with another build configuration.
    fn boot_cfg(
        seed: u64,
        mut store: Store,
        trusted: u32,
        cfg: &BootCfg,
    ) -> (Box<Self>, BootReport) {
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(seed);
        let (mut role, rep) = {
            let mut sys = rig.sys();
            block_on(RoomServerRole::boot(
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
        let room = Box::new(Self {
            role,
            rig,
            board: SensorBoard::default(),
            store,
            t: 0,
            air: Vec::new(),
            fx: Vec::new(),
        });
        (room, rep)
    }

    fn new(seed: u64) -> Box<Self> {
        Self::boot_on(seed, Store::new()).0
    }

    fn rep(&self) -> Identity {
        *self.role.identity()
    }

    fn handler(&mut self) -> &mut RoomMesh {
        self.role.zc.inner_mut()
    }

    fn tick(&mut self) {
        self.t += 1;
        self.rig.clock.set(self.t);
        let fx = {
            let mut sys = crate::role::Sys {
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
        };
        if !fx.is_none() {
            self.fx.push((self.t, fx));
        }
        while let Some(f) = self.role.mesh_mut().radio().tx_log.pop_front() {
            self.air.push((self.t, f.to_vec()));
        }
    }

    fn run(&mut self, ms: u32) {
        for _ in 0..ms {
            self.tick();
        }
    }

    /// Hands the handler an exactly-sized decrypted plaintext from `c`, as a v2 envelope would
    /// (the v1 cipher always pads to 16 bytes, so only this reaches shorter ones).
    fn deliver(&mut self, ty: u8, c: &Client, data: &[u8]) {
        let pk = c.pubk();
        let idx = self
            .handler()
            .acl()
            .iter()
            .position(|e| e.id.pub_key == pk)
            .expect("logged in");
        let mut p = Packet::new();
        p.header = ROUTE_TYPE_DIRECT | (ty << PH_TYPE_SHIFT);
        let secret = [0u8; 32];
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

    fn inject(&mut self, frame: &[u8]) {
        assert!(self.role.mesh_mut().radio().push_rx(frame, 32, -70));
    }

    /// Runs `ms` after injecting `frame`.
    fn send(&mut self, frame: &[u8], ms: u32) {
        self.inject(frame);
        self.run(ms);
    }

    /// Saved-store bits requested since `from_t`.
    fn saves_since(&self, from_t: u32) -> SaveMask {
        self.fx
            .iter()
            .filter(|f| f.0 >= from_t)
            .fold(SaveMask::NONE, |m, f| m | f.1.save)
    }

    fn console(&mut self, line: &str) -> std::string::String {
        let before = self.rig.console.output.len();
        self.rig.console.push_input(line.as_bytes());
        self.rig.console.push_input(b"\r");
        self.run(2);
        std::string::ToString::to_string(&self.rig.console.output_str()[before..])
    }

    /// What the room sent `c` since `from_t`: decrypted RESPONSE, TXT_MSG and PATH payloads.
    fn replies_to(&self, c: &Client, from_t: u32) -> Vec<(u32, Vec<u8>)> {
        let rep = self.rep();
        self.air
            .iter()
            .filter(|a| a.0 >= from_t)
            .filter_map(|a| c.open(&rep, &a.1).map(|d| (a.0, d)))
            .collect()
    }

    /// ACK frames (plain and multipart) the room sent since `from_t`: `(time, type, payload)`.
    fn acks_since(&self, from_t: u32) -> Vec<(u32, u8, Vec<u8>)> {
        self.air
            .iter()
            .filter(|a| a.0 >= from_t)
            .filter_map(|a| {
                let p = parse(&a.1);
                let ty = p.payload_type();
                matches!(ty, PAYLOAD_TYPE_ACK | PAYLOAD_TYPE_MULTIPART)
                    .then(|| (a.0, ty, p.payload[..usize::from(p.payload_len)].to_vec()))
            })
            .collect()
    }

    /// Runs until the room pushes a post to `c` (a SIGNED_PLAIN text), at most `max_ms`;
    /// returns its decrypted plain text (padding included).
    fn next_push_to(&mut self, c: &Client, max_ms: u32) -> Option<Vec<u8>> {
        let mut seen = self.air.len();
        for _ in 0..max_ms {
            self.tick();
            let rep = self.rep();
            for a in &self.air[seen..] {
                if parse(&a.1).payload_type() != PAYLOAD_TYPE_TXT_MSG {
                    continue;
                }
                if let Some(d) = c.open(&rep, &a.1)
                    && d[4] >> 2 == TXT_TYPE_SIGNED_PLAIN
                {
                    return Some(d);
                }
            }
            seen = self.air.len();
        }
        None
    }
}

fn parse(frame: &[u8]) -> Packet {
    let mut p = Packet::new();
    p.read_from(frame).expect("valid frame");
    p
}

fn build(route: u8, ty: u8, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut p = Packet::new();
    p.header = route | (ty << PH_TYPE_SHIFT);
    p.path_len = path.len() as u8;
    p.path[..path.len()].copy_from_slice(path);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

fn signed_advert(id: &LocalIdentity, route: u8, name: &[u8]) -> Vec<u8> {
    let mut app = [0u8; MAX_ADVERT_DATA_SIZE];
    let n = AdvertDataBuilder::new(ADV_TYPE_REPEATER)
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
    build(route, PAYLOAD_TYPE_ADVERT, &[], &payload)
}

/// `sha256(parts)[..4]` as the u32 an ACK carries.
fn ack_of(parts: &[&[u8]]) -> u32 {
    let mut h = [0u8; 4];
    sha256_into(&mut h, parts);
    u32::from_le_bytes(h)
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
    /// `[ts][sync_since][password NUL]`.
    fn login(&self, rep: &Identity, ts: u32, sync_since: u32, pw: &[u8], route: u8) -> Vec<u8> {
        let mut data = ts.to_le_bytes().to_vec();
        data.extend_from_slice(&sync_since.to_le_bytes());
        data.extend_from_slice(pw);
        data.push(0);
        let mut payload = vec![rep.pub_key[0]];
        payload.extend_from_slice(&self.pubk());
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, &data);
        payload.extend_from_slice(&ct[..n]);
        build(route, PAYLOAD_TYPE_ANON_REQ, &[], &payload)
    }
    fn datagram(&self, rep: &Identity, ty: u8, plain: &[u8], route: u8) -> Vec<u8> {
        let mut payload = vec![rep.pub_key[0], self.pubk()[0]];
        let mut ct = [0u8; 200];
        let n = encrypt_then_mac(&self.secret(rep), &mut ct, plain);
        payload.extend_from_slice(&ct[..n]);
        build(route, ty, &[], &payload)
    }
    fn req_via(&self, rep: &Identity, ts: u32, body: &[u8], route: u8) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.extend_from_slice(body);
        self.datagram(rep, PAYLOAD_TYPE_REQ, &plain, route)
    }
    fn req(&self, rep: &Identity, ts: u32, body: &[u8]) -> Vec<u8> {
        self.req_via(rep, ts, body, ROUTE_TYPE_DIRECT)
    }
    fn txt(&self, rep: &Identity, ts: u32, flags: u8, text: &str) -> Vec<u8> {
        self.plain_txt(ts, flags, text, rep)
    }
    fn plain_txt(&self, ts: u32, flags: u8, text: &str, rep: &Identity) -> Vec<u8> {
        self.datagram(
            rep,
            PAYLOAD_TYPE_TXT_MSG,
            &self.txt_plain(ts, flags, text),
            ROUTE_TYPE_DIRECT,
        )
    }
    /// The plain text of a TXT_MSG, before encryption.
    fn txt_plain(&self, ts: u32, flags: u8, text: &str) -> Vec<u8> {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(flags << 2);
        plain.extend_from_slice(text.as_bytes());
        plain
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
    fn ack_frame(ack: u32) -> Vec<u8> {
        build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_ACK, &[], &ack.to_le_bytes())
    }
}

const PW: &[u8] = b"password";

/// Logs `c` in over a direct route with `pw` and runs 400 ms.
fn login(r: &mut Room, c: &Client, ts: u32, sync: u32, pw: &[u8]) {
    let rep = r.rep();
    r.send(&c.login(&rep, ts, sync, pw, ROUTE_TYPE_DIRECT), 400);
}

fn set_guest_password(r: &mut Room, pw: &str) {
    set_cstr(&mut r.handler().prefs.guest_password, pw);
}

/// A room with an admin (seed 10) logged in at ts 100.
fn room_with_admin() -> (Box<Room>, Client) {
    let mut r = Room::new(1);
    r.run(2);
    let admin = Client::new(10);
    login(&mut r, &admin, 100, 0, PW);
    (r, admin)
}

/// A room with an admin and a read-write member (seed 20, guest password "club") logged in.
fn room_with_two() -> (Box<Room>, Client, Client) {
    let (mut r, admin) = room_with_admin();
    set_guest_password(&mut r, "club");
    let b = Client::new(20);
    login(&mut r, &b, 100, 0, b"club");
    (r, admin, b)
}

// ---------------------------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------------------------

#[test]
fn boot_names_the_node_sets_room_defaults_and_applies_the_radio() {
    let mut r = Room::new(5);
    let k = r.rep().pub_key;
    let want = std::format!("Room-{:02X}{:02X}{:02X}{:02X}", k[0], k[1], k[2], k[3]);
    let p = r.role.prefs();
    assert_eq!(
        core::str::from_utf8(crate::prefs::cstr_bytes(&p.node_name)).unwrap(),
        want
    );
    assert_eq!(p.disable_fwd, 1, "a room server never forwards");
    assert_eq!(<RoomServerRole<Rd> as RoleInfo>::KIND, RoleKind::RoomServer);
    assert_eq!(r.rig.radio.tx_dbm, Some(22));
    assert_eq!(r.handler().initial_advert_at, Some(10_000));
    assert!(r.role.next_deadline(0).is_some());
}

#[test]
fn boot_keeps_a_stored_name_and_renames_the_repeater_default() {
    let mut r = Room::new(5);
    set_cstr(&mut r.handler().prefs.node_name, "Lobby");
    block_on(Persist::save(&mut r.role, SaveMask::PREFS, &mut r.store)).expect("save");
    let store = core::mem::take(&mut r.store);
    let (mut r2, rep) = Room::boot_on(9, store);
    assert_eq!(rep.identity, crate::role::IdentitySource::Loaded);
    assert_eq!(
        crate::prefs::cstr_bytes(&r2.handler().prefs.node_name),
        b"Lobby"
    );
    // A prefs file shared with a repeater says "Repeater": that is the default, not a choice.
    set_cstr(&mut r2.handler().prefs.node_name, "Repeater");
    block_on(Persist::save(&mut r2.role, SaveMask::PREFS, &mut r2.store)).expect("save");
    let store = core::mem::take(&mut r2.store);
    let (mut r3, _) = Room::boot_on(9, store);
    let name = crate::prefs::cstr_bytes(&r3.handler().prefs.node_name);
    assert!(name.starts_with(b"Room-"), "{name:?}");
}

#[test]
fn initial_advert_is_a_room_advert_after_ten_seconds() {
    let mut r = Room::new(3);
    r.run(10_400);
    assert!(r.air.is_empty(), "nothing before the 10 s timer + 500 ms");
    r.run(1_200);
    let adverts: Vec<_> = r
        .air
        .iter()
        .filter(|a| parse(&a.1).payload_type() == PAYLOAD_TYPE_ADVERT)
        .collect();
    assert_eq!(adverts.len(), 1);
    assert!(adverts[0].0 >= 10_500);
    let p = parse(&adverts[0].1);
    // pub(32) ts(4) sig(64) then the app data, whose first byte carries the type.
    assert_eq!(p.payload[100] & 0x0F, ADV_TYPE_ROOM);
}

// ---------------------------------------------------------------------------------------------
// Login and ACL
// ---------------------------------------------------------------------------------------------

#[test]
fn admin_login_replies_with_the_13_byte_login_ok_and_arms_the_lazy_acl_write() {
    let mut r = Room::new(1);
    r.run(2);
    let a = Client::new(10);
    let t0 = r.t;
    login(&mut r, &a, 100, 77, PW);
    let rep = r.replies_to(&a, t0);
    assert_eq!(rep.len(), 1);
    let (at, d) = (&rep[0].0, &rep[0].1);
    assert!(at - t0 <= 20, "sent at once, got {} ms", at - t0);
    // [now u32][0 = LOGIN_OK][0][is_admin][perms][rand 4][VER_LEVEL 2]
    assert_eq!(
        (d[4], d[5], d[6], d[7], d[12]),
        (0, 0, 1, PERM_ACL_ADMIN, 2)
    );
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().clone();
    assert!(e.is_admin());
    assert_eq!(e.extra.room.sync_since, 77);
    assert_eq!(e.last_timestamp, 100);
    assert_ne!(e.last_activity, 0);
    // Not saved at once: the write is lazy, 5 s after the login.
    assert!(!r.saves_since(t0).contains(SaveMask::ACL));
    r.run(4_400);
    assert!(!r.saves_since(t0).contains(SaveMask::ACL));
    r.run(900);
    assert!(r.saves_since(t0).contains(SaveMask::ACL));
}

#[test]
fn guest_password_gives_read_write_and_wrong_password_gets_no_reply() {
    let mut r = Room::new(1);
    r.run(2);
    set_guest_password(&mut r, "club");
    let b = Client::new(20);
    let t0 = r.t;
    login(&mut r, &b, 5, 0, b"club");
    let rep = r.replies_to(&b, t0);
    assert_eq!(rep.len(), 1);
    // Not admin (0), READ_WRITE.
    assert_eq!((rep[0].1[6], rep[0].1[7]), (0, PERM_ACL_READ_WRITE));

    let bad = Client::new(21);
    let t1 = r.t;
    login(&mut r, &bad, 5, 0, b"clubx");
    assert!(r.replies_to(&bad, t1).is_empty());
    assert!(r.handler().acl().get_client(&bad.pubk()).is_none());
}

#[test]
fn password_prefix_and_extension_do_not_match() {
    let mut r = Room::new(1);
    r.run(2);
    for (seed, pw) in [
        (30u8, &b"passwor"[..]),
        (31, b"password1"),
        (32, b"PASSWORD"),
    ] {
        let c = Client::new(seed);
        let t = r.t;
        login(&mut r, &c, 5, 0, pw);
        assert!(r.replies_to(&c, t).is_empty(), "{pw:?}");
    }
    assert!(r.handler().acl().is_empty());
}

#[test]
fn empty_guest_password_never_grants_read_write() {
    let mut r = Room::new(1);
    r.run(2);
    // The default guest password is empty: an empty request must not match it.
    assert_eq!(
        crate::prefs::cstr_bytes(&r.handler().prefs.guest_password),
        b""
    );
    let c = Client::new(40);
    let t = r.t;
    login(&mut r, &c, 5, 0, b"");
    assert!(r.replies_to(&c, t).is_empty());
    assert!(r.handler().acl().is_empty());
    // With allow_read_only the same request is a read-only guest, still not read-write.
    r.handler().prefs.allow_read_only = 1;
    let t = r.t;
    login(&mut r, &c, 6, 0, b"");
    let rep = r.replies_to(&c, t);
    assert_eq!(rep.len(), 1);
    assert_eq!(rep[0].1[7], PERM_ACL_GUEST);
}

#[test]
fn empty_admin_password_is_refused() {
    let mut r = Room::new(1);
    r.run(2);
    r.handler().prefs.password = [0; 16];
    let c = Client::new(41);
    let t = r.t;
    login(&mut r, &c, 5, 0, b"");
    assert!(
        r.replies_to(&c, t).is_empty(),
        "an empty password is no admin login"
    );
    assert!(r.handler().acl().is_empty());
}

#[test]
fn allow_read_only_makes_a_guest_who_is_never_saved() {
    let mut r = Room::new(1);
    r.run(2);
    r.handler().prefs.allow_read_only = 1;
    let g = Client::new(42);
    let t = r.t;
    login(&mut r, &g, 5, 0, b"anything");
    let rep = r.replies_to(&g, t);
    assert_eq!(rep.len(), 1);
    // is_admin byte 2 = guest with no permissions, perms 0.
    assert_eq!((rep[0].1[6], rep[0].1[7]), (2, 0));
    r.run(6_000);
    assert!(
        !r.saves_since(0).contains(SaveMask::ACL),
        "a guest login never arms the ACL write"
    );
}

#[test]
fn blank_password_needs_a_known_client() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    // Known: reuses the entry, no new permissions. At or below the mark (the login at 100) it
    // is a replay and gets no reply.
    for ts in [100, 99] {
        let t = r.t;
        r.send(&a.login(&rep, ts, 0, b"", ROUTE_TYPE_DIRECT), 400);
        assert!(r.replies_to(&a, t).is_empty(), "blank re-login at {ts}");
    }
    let t = r.t;
    r.send(&a.login(&rep, 101, 0, b"", ROUTE_TYPE_DIRECT), 400);
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].1[6], got[0].1[7]), (1, PERM_ACL_ADMIN));
    // It proves no password: the login and CLI mark stays, the request mark moves.
    let e = r.handler().acl().get_client(&a.pubk()).unwrap();
    assert_eq!((e.last_timestamp, e.last_req_timestamp), (100, 101));
    // Unknown: no reply, no entry.
    let u = Client::new(50);
    let t = r.t;
    r.send(&u.login(&rep, 1, 0, b"", ROUTE_TYPE_DIRECT), 400);
    assert!(r.replies_to(&u, t).is_empty());
    assert!(r.handler().acl().get_client(&u.pubk()).is_none());
}

#[test]
fn login_replay_is_refused() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    for ts in [100, 99] {
        let t = r.t;
        r.send(&a.login(&rep, ts, 0, PW, ROUTE_TYPE_DIRECT), 400);
        assert!(r.replies_to(&a, t).is_empty(), "ts {ts} <= last 100");
    }
    let t = r.t;
    r.send(&a.login(&rep, 101, 0, PW, ROUTE_TYPE_DIRECT), 400);
    assert_eq!(r.replies_to(&a, t).len(), 1);
}

#[test]
fn flood_login_forgets_the_path_and_answers_with_a_path_return() {
    let (mut r, a) = room_with_admin();
    {
        let h = r.handler();
        let e = h.acl.get_client_mut(&a.pubk()).unwrap();
        e.out_path_len = 1;
        e.out_path[0] = 0xAB;
    }
    let rep = r.rep();
    let t = r.t;
    r.send(&a.login(&rep, 101, 0, PW, ROUTE_TYPE_FLOOD), 700);
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().clone();
    assert_eq!(e.out_path_len, OUT_PATH_UNKNOWN);
    let frames: Vec<_> = r.air.iter().filter(|f| f.0 >= t).collect();
    assert_eq!(frames.len(), 1);
    let p = parse(&frames[0].1);
    assert_eq!(p.payload_type(), PAYLOAD_TYPE_PATH);
    assert!(p.is_route_flood());
    assert!(frames[0].0 - t <= 20, "sent at once");
    assert_eq!(
        r.replies_to(&a, t).len(),
        1,
        "the RESPONSE rides in the PATH"
    );
}

#[test]
fn failed_logins_over_the_limit_block_every_password_until_the_window_ends() {
    let (mut r, member) = room_with_admin();
    let rep = r.rep();
    for i in 0..4u32 {
        let c = Client::new(60 + i as u8);
        r.send(&c.login(&rep, 5, 0, b"nope", ROUTE_TYPE_DIRECT), 20);
    }
    // 4 wrong passwords per 180 s spend the limit; nothing is over it yet.
    assert_eq!(r.handler().login_rate_limited(), 0);
    // Now no password is compared, the right one included.
    let a = Client::new(11);
    let t = r.t;
    r.send(&a.login(&rep, 100, 0, PW, ROUTE_TYPE_DIRECT), 400);
    assert!(r.replies_to(&a, t).is_empty(), "blocked");
    assert!(r.handler().acl().get_client(&a.pubk()).is_none());
    assert_eq!(r.handler().login_rate_limited(), 1);
    // A known client's blank re-login is no password check: it still gets in.
    let t = r.t;
    r.send(&member.login(&rep, 150, 0, b"", ROUTE_TYPE_DIRECT), 400);
    assert_eq!(r.replies_to(&member, t).len(), 1);
    // The window rolls over after 180 s of wall clock: the right password works again.
    r.rig.rtc.0 += 181;
    let t = r.t;
    r.send(&a.login(&rep, 101, 0, PW, ROUTE_TYPE_DIRECT), 400);
    assert_eq!(r.replies_to(&a, t).len(), 1);
}

#[test]
fn a_clock_step_moves_the_failed_login_window_and_last_activity() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    for i in 0..5u32 {
        let c = Client::new(80 + i as u8);
        r.send(&c.login(&rep, 5, 0, b"nope", ROUTE_TYPE_DIRECT), 20);
    }
    assert_eq!(r.handler().login_rate_limited(), 1);
    let before = r
        .handler()
        .acl()
        .get_client(&a.pubk())
        .unwrap()
        .last_activity;
    r.handler().shift_clock_bookkeeping(3600);
    let after = r
        .handler()
        .acl()
        .get_client(&a.pubk())
        .unwrap()
        .last_activity;
    assert_eq!(after, before + 3600);
    for i in 0..4u32 {
        let c = Client::new(90 + i as u8);
        r.send(&c.login(&rep, 5, 0, b"nope", ROUTE_TYPE_DIRECT), 20);
    }
    // The window moved with the clock: still spent, so all four were refused unchecked.
    assert_eq!(r.handler().login_rate_limited(), 5, "window moved");
    // A step below zero clamps to 1; an unset activity stays unset.
    r.handler().shift_clock_bookkeeping(-4_000_000_000);
    assert_eq!(
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .last_activity,
        1
    );
}

#[test]
fn constant_time_compare_semantics() {
    assert!(ct_eq(b"abcd", b"abcd"));
    assert!(ct_eq(b"", b""));
    assert!(!ct_eq(b"abcd", b"abce"));
    assert!(!ct_eq(b"abcd", b"Abcd"));
    assert!(!ct_eq(b"abcd", b"abc"));
}

// ---------------------------------------------------------------------------------------------
// Posts
// ---------------------------------------------------------------------------------------------

#[test]
fn a_post_is_stored_and_acked_with_the_text_hash() {
    let (mut r, _a, b) = room_with_two();
    let rep = r.rep();
    let t = r.t;
    let plain = b.txt_plain(200, TXT_TYPE_PLAIN, "hello room");
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "hello room"), 800);
    assert_eq!(r.handler().num_posted(), 1);
    let acks = r.acks_since(t);
    assert_eq!(acks.len(), 1, "no path known: one flood ACK");
    assert!(acks[0].0 - t <= 20, "sent at once");
    assert_eq!(
        acks[0].2,
        ack_of(&[&plain, &b.pubk()]).to_le_bytes().to_vec()
    );
    assert!(parse(&r.air.iter().find(|f| f.0 == acks[0].0).unwrap().1).is_route_flood());
    let post = r
        .handler()
        .posts
        .iter()
        .find(|p| p.post_timestamp != 0)
        .copied()
        .unwrap();
    assert_eq!(post.text_bytes(), b"hello room");
    assert_eq!(post.author, b.pubk());
    // A post, not a reply: nothing else is sent to the author.
    assert!(r.replies_to(&b, t).is_empty());
}

#[test]
fn a_retried_post_is_acked_again_but_stored_once() {
    let (mut r, _a, b) = room_with_two();
    let rep = r.rep();
    let t = r.t;
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "once"), 600);
    // A retry has the same timestamp and text; the attempt number sits in the low two bits of
    // the flags byte, so its ciphertext (and packet hash) differs.
    let mut plain = b.txt_plain(200, TXT_TYPE_PLAIN, "once");
    plain[4] |= 1;
    r.send(
        &b.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT),
        600,
    );
    assert_eq!(r.handler().num_posted(), 1);
    let acks = r.acks_since(t);
    assert_eq!(acks.len(), 2);
    assert_ne!(acks[0].2, acks[1].2, "the ACK covers the attempt bits");
}

#[test]
fn a_guest_cannot_post_and_gets_no_ack() {
    let mut r = Room::new(1);
    r.run(2);
    r.handler().prefs.allow_read_only = 1;
    let g = Client::new(42);
    login(&mut r, &g, 5, 0, b"x");
    let rep = r.rep();
    let t = r.t;
    r.send(&g.txt(&rep, 6, TXT_TYPE_PLAIN, "let me in"), 800);
    assert_eq!(r.handler().num_posted(), 0);
    assert!(r.acks_since(t).is_empty());
}

#[test]
fn a_text_older_than_the_last_timestamp_is_ignored() {
    let (mut r, _a, b) = room_with_two();
    let rep = r.rep();
    let t = r.t;
    r.send(&b.txt(&rep, 99, TXT_TYPE_PLAIN, "old"), 600);
    assert_eq!(r.handler().num_posted(), 0);
    assert!(r.acks_since(t).is_empty());
    // An unsupported text type is ignored too.
    r.send(&b.txt(&rep, 300, TXT_TYPE_SIGNED_PLAIN, "typed"), 600);
    assert_eq!(r.handler().num_posted(), 0);
}

#[test]
fn a_post_with_a_known_path_is_acked_direct_and_multi_acked_when_enabled() {
    let (mut r, _a, b) = room_with_two();
    {
        let e = r.handler().acl.get_client_mut(&b.pubk()).unwrap();
        e.out_path_len = 1;
        e.out_path[0] = 0xCD;
    }
    let rep = r.rep();
    let t = r.t;
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "direct"), 800);
    let acks = r.acks_since(t);
    assert_eq!(acks.len(), 1);
    assert_eq!(acks[0].1, PAYLOAD_TYPE_ACK);
    assert!(parse(&r.air.iter().find(|f| f.0 == acks[0].0).unwrap().1).is_route_direct());

    r.handler().prefs.multi_acks = 1;
    let t = r.t;
    r.send(&b.txt(&rep, 300, TXT_TYPE_PLAIN, "direct 2"), 1000);
    let acks = r.acks_since(t);
    assert_eq!(acks.len(), 2, "multi-ack then ACK");
    assert_eq!(acks[0].1, PAYLOAD_TYPE_MULTIPART);
    assert_eq!(acks[1].1, PAYLOAD_TYPE_ACK);
    assert!(
        acks[0].0 - t <= 20 && acks[1].0 >= t + 300,
        "at once, and 300 ms later"
    );
    assert!(acks[1].0 > acks[0].0);
}

#[test]
fn add_system_post_ignores_empty_text_and_signs_as_the_room() {
    let mut r = Room::new(2);
    let me = r.rep();
    r.handler().add_system_post(&me, "", T0_RTC, 0);
    assert_eq!(r.handler().num_posted(), 0);
    r.handler().add_system_post(&me, "news", T0_RTC, 50);
    assert_eq!(r.handler().num_posted(), 1);
    let p = *r
        .handler()
        .posts
        .iter()
        .find(|p| p.post_timestamp != 0)
        .unwrap();
    assert_eq!((p.author, p.text_bytes()), (me.pub_key, &b"news"[..]));
    assert_eq!(r.handler().next_push, 1050, "push 1 s after the post");
}

// ---------------------------------------------------------------------------------------------
// Push engine
// ---------------------------------------------------------------------------------------------

#[test]
fn a_post_is_pushed_to_the_other_client_after_two_seconds_and_acked() {
    let (mut r, a, b) = room_with_two();
    let rep = r.rep();
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "hello"), 100);
    let post_ts = r
        .handler()
        .posts
        .iter()
        .map(|p| p.post_timestamp)
        .max()
        .unwrap();
    // The wall-clock gate: not before `rtc >= ts + 2`.
    let t = r.t;
    r.run(3_000);
    assert!(
        r.replies_to(&a, t)
            .iter()
            .all(|d| d.1[4] >> 2 != TXT_TYPE_SIGNED_PLAIN),
        "gate closed while the RTC has not moved"
    );
    r.rig.rtc.0 = T0_RTC + 10;
    let d = r.next_push_to(&a, 3_000).expect("pushed to the admin");
    assert_eq!(&d[..4], &post_ts.to_le_bytes());
    assert_eq!(d[4] >> 2, TXT_TYPE_SIGNED_PLAIN);
    assert_eq!(&d[5..9], &b.pubk()[..4], "author prefix");
    assert_eq!(&d[9..14], b"hello");
    assert_eq!(r.handler().num_post_pushes(), 1);

    // The author never gets its own post back.
    assert!(r.next_push_to(&b, 4_000).is_none());

    // The client's ACK advances sync_since and clears the pending ACK.
    let pending = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
    assert_ne!(pending.pending_ack, 0);
    let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
    let ack = ack_of(&[&d[..end], &a.pubk()]);
    assert_eq!(ack, pending.pending_ack);
    r.send(&Client::ack_frame(ack), 50);
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
    assert_eq!(
        (e.pending_ack, e.push_failures, e.sync_since),
        (0, 0, post_ts)
    );
    // Delivered: nothing more is pushed.
    assert!(r.next_push_to(&a, 4_000).is_none());
    assert_eq!(r.handler().num_post_pushes(), 1);
}

#[test]
fn an_ack_inside_a_path_return_also_confirms_the_push() {
    let (mut r, a, _b) = room_with_two();
    let me = r.rep();
    let now = r.t;
    r.handler().add_system_post(&me, "ping", T0_RTC, now);
    r.rig.rtc.0 = T0_RTC + 10;
    let d = r.next_push_to(&a, 4_000).expect("pushed");
    let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
    let ack = ack_of(&[&d[..end], &a.pubk()]);
    // PATH from the client carrying the ACK as its extra: [path_len 0][ACK type][ack 4].
    let mut plain = vec![0u8, PAYLOAD_TYPE_ACK];
    plain.extend_from_slice(&ack.to_le_bytes());
    let frame = a.datagram(&me, PAYLOAD_TYPE_PATH, &plain, ROUTE_TYPE_FLOOD);
    r.send(&frame, 100);
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
    assert_eq!(e.pending_ack, 0);
    assert_ne!(e.sync_since, 0);
}

#[test]
fn pushes_keep_post_order_one_per_interval() {
    let (mut r, a) = room_with_admin();
    let me = r.rep();
    for i in 0..3u32 {
        let t = r.t;
        let u = r.handler().next_unique(&ManualRtc(T0_RTC));
        r.handler()
            .add_system_post(&me, &std::format!("m{i}"), u, t);
    }
    r.rig.rtc.0 = T0_RTC + 10;
    let mut got = Vec::new();
    let mut times = Vec::new();
    for _ in 0..3 {
        let d = r.next_push_to(&a, 5_000).expect("push");
        times.push(r.t);
        let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
        got.push(d[9..end].to_vec());
        r.send(&Client::ack_frame(ack_of(&[&d[..end], &a.pubk()])), 1);
    }
    assert_eq!(got, [b"m0".to_vec(), b"m1".to_vec(), b"m2".to_vec()]);
    // After a push the engine waits SYNC_PUSH_INTERVAL (1200 ms).
    assert!(times[1] - times[0] >= 1_100, "{times:?}");
}

#[test]
fn a_full_ring_loses_the_oldest_posts_and_delivers_the_rest_in_order() {
    let (mut r, a) = room_with_admin();
    let me = r.rep();
    let total = MAX_UNSYNCED_POSTS as u32 + 3;
    for i in 0..total {
        let t = r.t;
        let u = r.handler().next_unique(&ManualRtc(T0_RTC));
        r.handler()
            .add_system_post(&me, &std::format!("p{i}"), u, t);
    }
    assert_eq!(r.handler().num_posted(), total as u16);
    r.rig.rtc.0 = T0_RTC + 100;
    let mut texts = Vec::new();
    while let Some(d) = r.next_push_to(&a, 3_000) {
        let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
        texts.push(std::string::String::from_utf8(d[9..end].to_vec()).unwrap());
        r.send(&Client::ack_frame(ack_of(&[&d[..end], &a.pubk()])), 1);
    }
    let want: Vec<_> = (3..total).map(|i| std::format!("p{i}")).collect();
    assert_eq!(
        texts, want,
        "posts 0..3 were overwritten, the rest arrive in order"
    );
}

#[test]
fn an_unacked_flood_push_times_out_after_12_s_and_stops_after_three_failures() {
    let (mut r, a, _b) = room_with_two();
    let me = r.rep();
    let now = r.t;
    r.handler().add_system_post(&me, "lost", T0_RTC, now);
    r.rig.rtc.0 = T0_RTC + 10;
    // First push: the flood timeout is 12 s.
    let mut pushes = 0;
    let first = loop {
        let before = r
            .handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .extra
            .room
            .pending_ack;
        r.tick();
        let room = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
        if before == 0 && room.pending_ack != 0 {
            break room;
        }
        assert!(r.t < 20_000, "no push");
    };
    assert_eq!(
        first.ack_timeout.wrapping_sub(r.t),
        PUSH_ACK_TIMEOUT_FLOOD_MS
    );
    pushes += 1;
    // Never acked: retries after each timeout, then gives up at 3 failures.
    let t0 = r.t;
    let mut times = vec![t0];
    let mut seen = r.air.len();
    for _ in 0..80_000 {
        r.tick();
        for f in &r.air[seen..] {
            if parse(&f.1).payload_type() == PAYLOAD_TYPE_TXT_MSG
                && let Some(d) = a.open(&me, &f.1)
                && d[4] >> 2 == TXT_TYPE_SIGNED_PLAIN
            {
                pushes += 1;
                times.push(f.0);
            }
        }
        seen = r.air.len();
    }
    let _ = t0;
    assert_eq!(
        pushes, 3,
        "three attempts, then the client is skipped: {times:?}"
    );
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
    assert_eq!((e.push_failures, e.pending_ack), (3, 0));
    // Both clients were pushed to, three times each.
    assert_eq!(r.handler().num_post_pushes(), 6);

    // Activity from the client resumes pushes (a REQ resets the failure count).
    let rep = r.rep();
    let before = r.handler().num_post_pushes();
    r.send(&a.req(&rep, 500, &[0x07]), 100);
    assert_eq!(
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .extra
            .room
            .push_failures,
        0
    );
    r.run(3_000);
    assert_eq!(
        r.handler().num_post_pushes(),
        before + 1,
        "pushes resumed for the active client only"
    );
}

/// While the channel is busy a push cannot leave, so no ACK can come: the room does not queue
/// another copy (ZephCore does, at every timeout), nor give the client up.
#[test]
fn a_push_that_has_not_left_is_not_queued_again() {
    let (mut r, a, _b) = room_with_two();
    let me = r.rep();
    let now = r.t;
    r.role.mesh_mut().radio().receiving = true;
    r.handler().add_system_post(&me, "held", T0_RTC, now);
    r.rig.rtc.0 = T0_RTC + 10;
    let queued = |r: &Room| {
        let pool = r.role.mesh().dispatcher().pool();
        (0..pool.outbound_total())
            .filter_map(|i| pool.outbound_packet(i))
            .filter(|p| p.payload_type() == PAYLOAD_TYPE_TXT_MSG)
            .count()
    };
    r.run(60_000);
    assert_eq!(queued(&r), 2, "one push per client");
    assert_eq!(r.handler().num_post_pushes(), 2);
    // A login starts the client's sync again, but its push is still there.
    r.send(&a.login(&me, 300, 0, PW, ROUTE_TYPE_DIRECT), 5_000);
    assert_eq!(r.handler().num_post_pushes(), 2);
    assert_eq!(queued(&r), 2);
    let failures = |r: &mut Room| -> Vec<u8> {
        r.handler()
            .acl()
            .iter()
            .map(|c| c.extra.room.push_failures)
            .collect()
    };
    assert_eq!(failures(&mut r), [0, 0]);

    // Once it has left, an unanswered push times out and is tried again as before.
    r.role.mesh_mut().radio().receiving = false;
    assert!(r.next_push_to(&a, 5_000).is_some());
    r.run(60_000);
    assert_eq!(queued(&r), 0);
    assert_eq!(failures(&mut r), [3, 3]);
}

/// Anyone can send texts with the address bytes of a push. A room never queues them, with
/// repeating enabled in the prefs either, so they cannot hold back a client's posts.
#[test]
fn forged_texts_of_others_do_not_hold_back_a_push() {
    let (mut r, a, b) = room_with_two();
    let me = r.rep();
    r.handler().prefs.disable_fwd = 0;
    r.role.mesh_mut().radio().receiving = true;
    let before = r.role.mesh().dispatcher().pool().outbound_total();
    for c in [&a, &b] {
        for (route, path) in [
            (ROUTE_TYPE_FLOOD, &[][..]),
            (ROUTE_TYPE_DIRECT, &[me.pub_key[0], c.pubk()[0]][..]),
        ] {
            let mut f = vec![
                route | (PAYLOAD_TYPE_TXT_MSG << PH_TYPE_SHIFT),
                path.len() as u8,
            ];
            f.extend_from_slice(path);
            f.extend_from_slice(&[c.pubk()[0], me.pub_key[0]]);
            f.extend_from_slice(&[0x5A + route; 18]);
            r.send(&f, 10);
        }
    }
    let pool = r.role.mesh().dispatcher().pool();
    assert_eq!(pool.outbound_total(), before, "nothing is repeated");
    let now = r.t;
    r.handler().add_system_post(&me, "post", T0_RTC, now);
    r.rig.rtc.0 = T0_RTC + 10;
    r.run(10_000);
    assert_eq!(r.handler().num_post_pushes(), 2, "one push per client");
}

#[test]
fn a_direct_push_timeout_scales_with_the_path_length() {
    let (mut r, a, _b) = room_with_two();
    {
        let e = r.handler().acl.get_client_mut(&a.pubk()).unwrap();
        e.out_path_len = 2;
        e.out_path[..2].copy_from_slice(&[0x11, 0x22]);
    }
    let me = r.rep();
    let now = r.t;
    r.handler().add_system_post(&me, "scaled", T0_RTC, now);
    r.rig.rtc.0 = T0_RTC + 10;
    let room = loop {
        r.tick();
        let room = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
        if room.pending_ack != 0 {
            break room;
        }
        assert!(r.t < 20_000, "no push");
    };
    // 4000 + 2000 * (2 hops + 1)
    assert_eq!(room.ack_timeout.wrapping_sub(r.t), 10_000);
    let sent = r
        .air
        .iter()
        .rev()
        .find(|f| parse(&f.1).payload_type() == PAYLOAD_TYPE_TXT_MSG)
        .expect("pushed");
    assert!(parse(&sent.1).is_route_direct());
}

#[test]
fn a_new_client_gets_the_backlog_after_sync_since() {
    let (mut r, _a) = room_with_admin();
    let me = r.rep();
    for i in 0..3u32 {
        let t = r.t;
        let u = r.handler().next_unique(&ManualRtc(T0_RTC));
        r.handler()
            .add_system_post(&me, &std::format!("b{i}"), u, t);
    }
    r.rig.rtc.0 = T0_RTC + 10;
    // The client says it already has everything up to the second post.
    set_guest_password(&mut r, "club");
    let c = Client::new(33);
    let mut stamps: Vec<u32> = r
        .handler()
        .posts
        .iter()
        .map(|p| p.post_timestamp)
        .filter(|&t| t != 0)
        .collect();
    stamps.sort_unstable();
    let second = stamps[1];
    login(&mut r, &c, 100, second, b"club");
    let d = r.next_push_to(&c, 5_000).expect("push");
    let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
    assert_eq!(&d[9..end], b"b2");
}

#[test]
fn the_push_deadline_follows_the_gates() {
    let (mut r, a) = room_with_admin();
    let me = r.rep();
    let now = r.t;
    assert_eq!(
        r.handler().ms_until_next_push(now, T0_RTC),
        None,
        "nothing to push"
    );
    r.handler().add_system_post(&me, "x", T0_RTC, now);
    // The post is 0 s old: 2 s gate (2000 ms) beats the 1 s push gate.
    assert_eq!(r.handler().ms_until_next_push(now, T0_RTC), Some(2000));
    assert_eq!(r.handler().ms_until_next_push(now, T0_RTC + 1), Some(1000));
    // Ready by the clock: the push gate (1000 ms after the post) still holds.
    assert_eq!(r.handler().ms_until_next_push(now, T0_RTC + 5), Some(1000));
    assert_eq!(
        r.handler().ms_until_next_push(now + 1000, T0_RTC + 5),
        Some(0)
    );
    // An in-flight push is waiting for its ACK timeout.
    {
        let e = r.handler().acl.get_client_mut(&a.pubk()).unwrap();
        e.extra.room.pending_ack = 7;
        e.extra.room.ack_timeout = now + 5000;
    }
    r.handler().next_push = now;
    assert_eq!(r.handler().ms_until_next_push(now, T0_RTC + 5), Some(5000));
    // A client skipped for failures has nothing due.
    {
        let e = r.handler().acl.get_client_mut(&a.pubk()).unwrap();
        e.extra.room.pending_ack = 0;
        e.extra.room.push_failures = 3;
    }
    assert_eq!(r.handler().ms_until_next_push(now, T0_RTC + 5), None);
    // The role folds it into its deadline.
    r.handler()
        .acl
        .get_client_mut(&a.pubk())
        .unwrap()
        .extra
        .room
        .push_failures = 0;
    r.handler().next_push = now;
    r.rig.rtc.0 = T0_RTC;
    r.run(1);
    assert!(r.role.next_deadline(r.t).is_some());
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

#[test]
fn keep_alive_resyncs_and_acks_with_the_unsynced_count() {
    let (mut r, a, b) = room_with_two();
    let rep = r.rep();
    // A post by `b`: unsynced for `a` only.
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "news"), 700);
    {
        let e = r.handler().acl.get_client_mut(&a.pubk()).unwrap();
        e.out_path_len = 1;
        e.out_path[0] = 0x55;
    }
    let force = 1_234u32;
    let mut body = vec![0x02];
    body.extend_from_slice(&force.to_le_bytes());
    let t = r.t;
    r.send(&a.req(&rep, 300, &body), 800);
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().extra.room;
    assert_eq!((e.sync_since, e.pending_ack), (force, 0));
    let acks = r.acks_since(t);
    assert_eq!(acks.len(), 1);
    assert!(acks[0].0 - t <= 20, "sent at once");
    // sha256(ts(4) 0x02 forceSince(4), client pub) then the unsynced count (1 post > 1234).
    let mut plain = 300u32.to_le_bytes().to_vec();
    plain.extend_from_slice(&body);
    assert_eq!(acks[0].2.len(), 5);
    assert_eq!(&acks[0].2[..4], &ack_of(&[&plain, &a.pubk()]).to_le_bytes());
    assert_eq!(acks[0].2[4], 1);

    // Without forceSince the sync point stays and the hash covers 4 zero bytes.
    let t = r.t;
    r.send(&a.req(&rep, 301, &[0x02]), 800);
    assert_eq!(
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .extra
            .room
            .sync_since,
        force
    );
    let acks = r.acks_since(t);
    let mut plain = 301u32.to_le_bytes().to_vec();
    plain.extend_from_slice(&[0x02, 0, 0, 0, 0]);
    assert_eq!(&acks[0].2[..4], &ack_of(&[&plain, &a.pubk()]).to_le_bytes());
}

#[test]
fn keep_alive_without_a_path_or_over_a_flood_gets_no_reply() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let t = r.t;
    r.send(&a.req(&rep, 300, &[0x02]), 800);
    assert!(r.acks_since(t).is_empty(), "no path known");
    {
        let e = r.handler().acl.get_client_mut(&a.pubk()).unwrap();
        e.out_path_len = 1;
        e.out_path[0] = 0x55;
    }
    let t = r.t;
    r.send(&a.req_via(&rep, 301, &[0x02], ROUTE_TYPE_FLOOD), 800);
    assert!(
        r.acks_since(t).is_empty(),
        "keep-alive is only answered direct"
    );
    assert!(r.replies_to(&a, t).is_empty());
}

#[test]
fn status_reports_the_post_counters() {
    let (mut r, a, b) = room_with_two();
    let rep = r.rep();
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "count me"), 100);
    let t = r.t;
    r.send(&a.req(&rep, 300, &[0x01]), 800);
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    let d = &got[0].1;
    assert_eq!(
        &d[..4],
        &300u32.to_le_bytes(),
        "the request timestamp is echoed"
    );
    let s = &d[4..4 + 52];
    assert_eq!(u16::from_le_bytes([s[0], s[1]]), 4000, "battery");
    assert_eq!(u16::from_le_bytes([s[48], s[49]]), 1, "n_posted");
    assert_eq!(u16::from_le_bytes([s[50], s[51]]), 0, "n_post_push");
    // A non-admin member may ask for the status as well.
    let t = r.t;
    r.send(&b.req(&rep, 301, &[0x01]), 800);
    assert_eq!(r.replies_to(&b, t).len(), 1);
}

#[test]
fn telemetry_masks_the_sensor_query_by_role_and_request() {
    let (mut r, a, b) = room_with_two();
    r.handler().prefs.allow_read_only = 1;
    let g = Client::new(43);
    login(&mut r, &g, 5, 0, b"whatever");
    let rep = r.rep();
    // Admin and member: ~payload[1].
    let t = r.t;
    r.send(&a.req(&rep, 300, &[0x03, 0x00]), 800);
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    let d = &got[0].1[4..];
    // voltage ch1, the board's ch2 reading, MCU temperature ch1.
    assert_eq!(&d[..4], &[1, 0x74, 0x01, 0x90], "4.000 V on channel 1");
    assert!(
        d.windows(2).any(|w| w == [2, 0x67]),
        "sensor channel present"
    );
    assert!(
        d.windows(2).any(|w| w == [1, 0x67]),
        "MCU temperature present"
    );
    r.send(&b.req(&rep, 301, &[0x03, 0x0F]), 800);
    // A read-only guest gets only the base telemetry.
    r.send(&g.req(&rep, 6, &[0x03, 0x00]), 800);
    assert_eq!(r.board.masks, [0xFF, 0xF0, 0x00]);
}

#[test]
fn access_list_is_for_admins_and_lists_members() {
    let (mut r, a, b) = room_with_two();
    let rep = r.rep();
    let t = r.t;
    r.send(&a.req(&rep, 300, &[0x05, 0, 0]), 800);
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    let d = &got[0].1;
    assert_eq!(&d[4..10], &a.pubk()[..6]);
    assert_eq!(d[10], PERM_ACL_ADMIN);
    assert_eq!(&d[11..17], &b.pubk()[..6]);
    assert_eq!(d[17], PERM_ACL_READ_WRITE);
    // Reserved bytes must be zero; a member gets nothing.
    let t = r.t;
    r.send(&a.req(&rep, 301, &[0x05, 1, 0]), 800);
    assert!(r.replies_to(&a, t).is_empty());
    r.send(&b.req(&rep, 302, &[0x05, 0, 0]), 800);
    assert!(r.replies_to(&b, t).is_empty());
}

#[test]
fn owner_info_and_replay_window_for_requests() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let t = r.t;
    r.send(&a.req(&rep, 300, &[0x07]), 800);
    let got = r.replies_to(&a, t);
    let d = &got[0].1;
    let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
    let text = core::str::from_utf8(&d[4..end]).unwrap();
    assert!(text.starts_with("1.18.2-zephcore\nRoom-"), "{text:?}");
    assert!(text.ends_with('\n'), "empty owner info: {text:?}");
    // The same timestamp is a replay and is not answered again (ZephCore 1.19.0).
    let t = r.t;
    r.send(&a.req_via(&rep, 300, &[0x07, 1], ROUTE_TYPE_FLOOD), 800);
    assert!(r.replies_to(&a, t).is_empty());
    let t = r.t;
    r.send(&a.req(&rep, 299, &[0x07, 1]), 800);
    assert!(r.replies_to(&a, t).is_empty());
    // A newer one is answered.
    let t = r.t;
    r.send(&a.req(&rep, 301, &[0x07, 1]), 800);
    assert!(!r.replies_to(&a, t).is_empty());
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
        let mut r = Room::boot_cfg(1, Store::new(), 0, &cfg).0;
        let a = Client::new(10);
        r.run(2);
        login(&mut r, &a, 100, 0, PW);
        let (name, owner) = ("n".repeat(31), "o".repeat(len - 31));
        let prefs = &mut r.handler().prefs;
        set_cstr(&mut prefs.node_name, &name);
        set_cstr(&mut prefs.owner_info, &owner);
        let mut frame = a.req(&r.rep(), 300, &[0x07]);
        if let Some(hops) = hops {
            let p = parse(&frame);
            let (path, payload) = (vec![0x55; hops], &p.payload[..usize::from(p.payload_len)]);
            frame = build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_REQ, &path, payload);
        }
        let t = r.t;
        r.send(&frame, 800);
        let got: Vec<_> = r
            .replies_to(&a, t)
            .iter()
            .map(|d| std::string::String::from_utf8_lossy(c_str(&d.1[4..])).into_owned())
            .collect();
        let want = [crate::roles::server::owner::limited_answer(
            shown, hops, &name, &owner,
        )];
        assert_eq!(got, want, "{firmware_version}, hops {hops:?}, {len} bytes");
    }
}

#[test]
fn a_flood_request_is_answered_with_a_path_return() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let t = r.t;
    r.send(&a.req_via(&rep, 300, &[0x07], ROUTE_TYPE_FLOOD), 800);
    let frames: Vec<_> = r.air.iter().filter(|f| f.0 >= t).collect();
    assert_eq!(frames.len(), 1);
    assert_eq!(parse(&frames[0].1).payload_type(), PAYLOAD_TYPE_PATH);
    assert_eq!(r.replies_to(&a, t).len(), 1);
}

#[test]
fn requests_from_strangers_are_dropped() {
    let (mut r, _a) = room_with_admin();
    let rep = r.rep();
    let s = Client::new(99);
    let t = r.t;
    r.send(&s.req(&rep, 1, &[0x01]), 800);
    r.send(&s.txt(&rep, 1, TXT_TYPE_PLAIN, "hi"), 800);
    assert!(
        r.air
            .iter()
            .all(|f| f.0 < t || s.open(&rep, &f.1).is_none())
    );
    assert_eq!(r.handler().num_posted(), 0);
}

// ---------------------------------------------------------------------------------------------
// Remote CLI
// ---------------------------------------------------------------------------------------------

#[test]
fn an_admin_runs_a_cli_command_and_the_reply_is_text_without_an_ack() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let t = r.t;
    r.send(&a.txt(&rep, 101, TXT_TYPE_CLI_DATA, "get role"), 900);
    assert!(r.acks_since(t).is_empty(), "CLI replies are not ACKed");
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    // No path is known, so the reply floods.
    assert!(
        (FLOOD_REPLY_DELAY_MS..=FLOOD_REPLY_DELAY_MS + 20).contains(&(got[0].0 - t)),
        "after {} ms",
        got[0].0 - t
    );
    let d = &got[0].1;
    assert_eq!(d[4] >> 2, TXT_TYPE_CLI_DATA);
    assert_ne!(
        &d[..4],
        &101u32.to_le_bytes(),
        "the reply timestamp differs from the request"
    );
    let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
    assert_eq!(&d[5..end], b"> room_server");
    assert_eq!(r.handler().num_posted(), 0, "a CLI text is not a post");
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
        let (mut r, c) = room_with_admin();
        let rep = r.rep();
        if path_known {
            r.send(&c.path(&rep), 100);
        }
        let t = r.t;
        let plain = c.txt_plain(101, TXT_TYPE_CLI_DATA, "get role");
        r.send(&c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, route), 900);
        let sent: Vec<_> = r.air.iter().filter(|f| f.0 >= t).collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(parse(&sent[0].1).is_route_direct(), path_known);
        let wait = if route == ROUTE_TYPE_DIRECT && path_known {
            0
        } else {
            FLOOD_REPLY_DELAY_MS
        };
        let after = sent[0].0 - t;
        assert!(
            (wait..=wait + 20).contains(&after),
            "route {route}, path known {path_known}: after {after} ms"
        );
    }
}

#[test]
fn a_retried_cli_command_and_a_member_get_no_reply() {
    let (mut r, a, b) = room_with_two();
    let rep = r.rep();
    // The login timestamp is the window: the same one again is a retry.
    let t = r.t;
    r.send(&a.txt(&rep, 100, TXT_TYPE_CLI_DATA, "get role"), 900);
    assert!(r.replies_to(&a, t).is_empty());
    // A member is not an admin.
    r.send(&b.txt(&rep, 150, TXT_TYPE_CLI_DATA, "get role"), 900);
    assert!(r.replies_to(&b, t).is_empty());
    assert!(r.handler().jobs.is_empty());
}

#[test]
fn an_admins_plain_text_is_a_post_not_a_command() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let t = r.t;
    r.send(&a.txt(&rep, 101, TXT_TYPE_PLAIN, "reboot"), 900);
    assert_eq!(r.handler().num_posted(), 1);
    assert_eq!(r.acks_since(t).len(), 1);
    assert!(r.fx.iter().all(|f| f.1.reboot.is_none()));
}

#[test]
fn remote_setperm_defers_the_acl_write_by_five_seconds() {
    let (mut r, a) = room_with_admin();
    r.run(5_500); // let the login's own write go
    let rep = r.rep();
    let newbie = Client::new(55);
    let hex: std::string::String = newbie
        .pubk()
        .iter()
        .map(|b| std::format!("{b:02x}"))
        .collect();
    let t = r.t;
    r.send(
        &a.txt(
            &rep,
            101,
            TXT_TYPE_CLI_DATA,
            &std::format!("setperm 03 {hex}"),
        ),
        900,
    );
    let got = r.replies_to(&a, t);
    let d = &got[0].1;
    let end = d.iter().rposition(|&x| x != 0).unwrap() + 1;
    assert_eq!(&d[5..end], b"OK");
    assert!(
        r.handler()
            .acl()
            .get_client(&newbie.pubk())
            .unwrap()
            .is_admin()
    );
    assert!(!r.saves_since(t).contains(SaveMask::ACL), "not immediately");
    r.run(4_300);
    assert!(r.saves_since(t).contains(SaveMask::ACL), "after the 5 s");
}

/// The admins a boot would read from the room's flash.
fn admins_on_flash(r: &mut Room) -> std::vec::Vec<[u8; 32]> {
    let mut acl = ClientAcl::new();
    let mut store = ServerStore::new(&mut r.store, cfg().build);
    let me = LocalIdentity::from_seed(&[0xEE; 32]);
    block_on(store.load_acl(&mut acl, &me)).expect("load");
    acl.iter()
        .filter(|c| c.is_admin())
        .map(|c| c.id.pub_key)
        .collect()
}

/// A console `setperm` that gives `c` the role `perms`.
fn console_setperm(r: &mut Room, perms: u8, c: &Client) {
    let hex: std::string::String = c.pubk().iter().map(|b| std::format!("{b:02x}")).collect();
    let out = r.console(&std::format!("setperm {perms:02x} {hex}"));
    assert!(out.contains("OK"), "{out:?}");
}

/// A `setperm` still waiting for its 5 s is saved in the step that asks for a reboot, a
/// power-off or the bootloader. No client was active, so nothing else asks for the write.
#[test]
fn a_halt_saves_a_pending_setperm() {
    for command in ["reboot", "poweroff", "start dfu", "start ota"] {
        let mut r = Room::new(4);
        r.board.ble_dfu = true;
        r.run(5);
        let newbie = Client::new(55);
        let t = r.t;
        console_setperm(&mut r, PERM_ACL_ADMIN, &newbie);
        r.run(1_000);
        assert!(!r.saves_since(t).contains(SaveMask::ACL), "deferred");
        r.console(command);
        let halt =
            r.fx.iter()
                .position(|f| f.0 >= t && (f.1.reboot.is_some() || f.1.power_off))
                .unwrap_or_else(|| panic!("`{command}` halts"));
        // The halt follows the saves of its own step (`perform`), and nothing after them.
        assert!(
            r.fx[..=halt]
                .iter()
                .any(|f| f.0 >= t && f.1.save.contains(SaveMask::ACL)),
            "`{command}` lost the permission"
        );
        block_on(Persist::save(&mut r.role, SaveMask::ACL, &mut r.store)).expect("save");
        assert_eq!(admins_on_flash(&mut r), [newbie.pubk()]);
        // Nothing is left for the 5 s timer or the last flush before the halt.
        let (t, ops) = (r.t, r.store.ops);
        r.run(5_500);
        assert!(
            !r.saves_since(t + 1).contains(SaveMask::ACL),
            "written once"
        );
        block_on(r.role.flush_pending(&mut r.store)).expect("nothing to flush");
        assert_eq!(r.store.ops, ops);
    }
}

/// A halt the platform asks for (the UI's power-off, the reboot after an update) does not pass
/// through the role: `flush_pending` writes the pending permission and the packet log.
#[test]
fn the_platform_hook_flushes_a_pending_setperm_and_the_packet_log() {
    let mut r = Room::new(4);
    r.role.tx.mark_configured();
    r.run(5);
    r.console("log start");
    r.console("advert");
    r.run(3_000);
    let newbie = Client::new(55);
    console_setperm(&mut r, PERM_ACL_ADMIN, &newbie);
    assert_eq!(admins_on_flash(&mut r), [[0; 32]; 0]);
    // A failed write is reported and stays owed.
    r.store.cut_at_op = Some(r.store.ops);
    let e = block_on(r.role.flush_pending(&mut r.store)).expect_err("the volume is gone");
    assert!(e.failed.contains(SaveMask::ACL));
    assert!(r.handler().acl_owed());
    r.store.cut_at_op = None;
    // The log drops its lines on a failure: give it a new one.
    r.console("advert");
    r.run(3_000);
    block_on(r.role.flush_pending(&mut r.store)).expect("flush");
    assert_eq!(admins_on_flash(&mut r), [newbie.pubk()]);
    let log = r.store.get("/packet_log").expect("the packet log");
    let text = std::string::String::from_utf8_lossy(log).into_owned();
    // The lines carry the room's clock, not the zero of a log that never got one.
    assert!(
        text.contains("TX, len=") && !text.contains("/1970"),
        "{text}"
    );
    let ops = r.store.ops;
    block_on(r.role.flush_pending(&mut r.store)).expect("nothing to flush");
    assert_eq!(r.store.ops, ops);
}

#[test]
fn console_room_post_and_repeat_and_neighbors() {
    let (mut r, a) = room_with_admin();
    let out = r.console("room.post hello everyone");
    assert!(out.contains("-> OK"), "{out:?}");
    assert_eq!(r.handler().num_posted(), 1);
    let me = r.rep();
    let p = *r
        .handler()
        .posts
        .iter()
        .find(|p| p.post_timestamp != 0)
        .unwrap();
    assert_eq!(
        (p.author, p.text_bytes()),
        (me.pub_key, &b"hello everyone"[..])
    );
    // The admin gets it pushed.
    r.rig.rtc.0 = T0_RTC + 10;
    assert!(r.next_push_to(&a, 4_000).is_some());
    let out = r.console("room.post");
    assert!(out.contains("Err - empty message"), "{out:?}");
    let out = r.console("set repeat on");
    assert!(out.contains("ERR - repeat now deprecated"), "{out:?}");
    assert_eq!(r.handler().prefs.disable_fwd, 1);
    let out = r.console("get neighbors");
    assert!(out.ends_with("  -> ??: neighbors\r\n"), "{out:?}");
    let out = r.console("neighbors");
    assert!(out.ends_with("  -> not supported\r\n"), "{out:?}");
    let out = r.console("get role");
    assert!(out.contains("room_server"), "{out:?}");
}

// ---------------------------------------------------------------------------------------------
// Forwarding, persistence
// ---------------------------------------------------------------------------------------------

#[test]
fn a_room_server_never_forwards_even_with_forwarding_enabled() {
    let mut r = Room::new(4);
    r.handler().prefs.disable_fwd = 0;
    let ext = LocalIdentity::from_seed(&[40; 32]);
    r.run(5);
    let t = r.t;
    r.send(&signed_advert(&ext, ROUTE_TYPE_FLOOD, b"ext"), 1500);
    assert!(
        r.air
            .iter()
            .all(|f| f.0 < t || parse(&f.1).payload_type() != PAYLOAD_TYPE_ADVERT),
        "nothing forwarded"
    );
}

#[test]
fn only_admins_survive_a_reboot_and_posts_are_gone() {
    let (mut r, admin, b) = room_with_two();
    let rep = r.rep();
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "ephemeral"), 100);
    assert_eq!(r.handler().acl().len(), 2);
    // Saved as the platform does for the role's ACL bit.
    block_on(Persist::save(&mut r.role, SaveMask::ACL, &mut r.store)).expect("save acl");
    let store = core::mem::take(&mut r.store);
    let (mut r2, boot) = Room::boot_on(777, store);
    assert_eq!(boot.identity, crate::role::IdentitySource::Loaded);
    assert_eq!(r2.rep(), rep);
    let acl = r2.handler().acl();
    assert_eq!(acl.len(), 1, "the read-write member is not saved");
    let e = acl.get_client(&admin.pubk()).unwrap();
    assert!(e.is_admin());
    assert_ne!(e.shared_secret, [0; 32]);
    assert_eq!(r2.handler().num_posted(), 0);
    assert!(r2.handler().posts.iter().all(|p| p.post_timestamp == 0));
}

#[test]
fn the_acl_file_keeps_sync_since() {
    let mut r = Room::new(1);
    r.run(2);
    let a = Client::new(10);
    login(&mut r, &a, 100, 4242, PW);
    block_on(Persist::save(&mut r.role, SaveMask::ACL, &mut r.store)).expect("save acl");
    let store = core::mem::take(&mut r.store);
    let (mut r2, _) = Room::boot_on(5, store);
    let e = r2.handler().acl().get_client(&a.pubk()).unwrap().clone();
    assert_eq!(e.extra.room.sync_since, 4242);
    assert_eq!(
        (e.last_timestamp, e.last_activity),
        (100, 0),
        "the replay window is restored from the sidecar; the activity time is RAM-only"
    );
    // And a freshly loaded admin has no pending push state.
    assert_eq!(e.extra.room.pending_ack, 0);
}

#[test]
fn a_blank_role_starts_empty() {
    let r = RoomServerRole::<Rd>::blank(QueueRadio::new());
    assert_eq!(r.out_reboot, Slot::Empty);
    assert!(!r.out_power_off && !r.out_factory_reset);
    assert_eq!(r.zc.inner().posts.len(), 0);
    assert_eq!(r.zc.inner().next_push, 0);
    // Raw-guest perms constant sanity: guest is role 0.
    assert_eq!(PERM_ACL_GUEST, 0);
}

// ---------------------------------------------------------------------------------------------
// Replay protection
// ---------------------------------------------------------------------------------------------

/// A trusted clock: the build is a day older than the RTC.
const EPOCH_OK: u32 = T0_RTC - 86_400;

fn room_epoch(epoch: u32) -> (Box<Room>, Client) {
    let mut r = Room::boot_epoch(1, Store::new(), epoch).0;
    r.run(2);
    (r, Client::new(10))
}

fn answered(r: &mut Room, c: &Client, ts: u32) -> bool {
    let rep = r.rep();
    let t = r.t;
    r.send(&c.req(&rep, ts, &[0x07]), 800);
    !r.replies_to(c, t).is_empty()
}

/// Persists the ACL as the platform does and boots a fresh room on the same storage.
fn reboot(mut r: Box<Room>, epoch: u32) -> Box<Room> {
    block_on(Persist::save(&mut r.role, SaveMask::ACL, &mut r.store)).expect("save acl");
    let store = core::mem::take(&mut r.store);
    let mut r2 = Room::boot_epoch(777, store, epoch).0;
    r2.run(2);
    r2
}

#[test]
fn a_recorded_admin_request_is_refused_after_a_reboot() {
    let (mut r, a) = room_epoch(EPOCH_OK);
    login(&mut r, &a, T0_RTC - 100, 0, PW);
    assert!(answered(&mut r, &a, T0_RTC - 50));
    let mut r2 = reboot(r, EPOCH_OK);
    // As ZephCore, the newest request's own timestamp is accepted again; an older one is not.
    assert!(
        !answered(&mut r2, &a, T0_RTC - 51),
        "replayed older request"
    );
    assert!(!answered(&mut r2, &a, T0_RTC - 90));
    assert!(answered(&mut r2, &a, T0_RTC - 49), "a newer command works");
}

/// An admin who is removed and then added as a member: what was recorded of the admin stays
/// refused after a reboot, though the ACL file holds only admins (`docs/differences.md`).
#[test]
fn an_admin_removed_and_added_as_a_member_leaves_its_marks() {
    let (mut r, a) = room_epoch(EPOCH_OK);
    login(&mut r, &a, T0_RTC - 100, 0, PW);
    let mut r = reboot(r, EPOCH_OK);
    for perms in [PERM_ACL_GUEST, PERM_ACL_READ_WRITE] {
        console_setperm(&mut r, perms, &a);
    }
    // Twice: the second save has only the marks the first boot read.
    for _ in 0..2 {
        r = reboot(r, EPOCH_OK);
        assert!(r.handler().acl().is_empty(), "a member is not saved");
        login(&mut r, &a, T0_RTC - 100, 0, PW);
        assert!(r.handler().acl().is_empty(), "the recorded login");
    }
    login(&mut r, &a, T0_RTC - 99, 0, PW);
    assert_eq!(perms_of(&mut r, &a), PERM_ACL_ADMIN, "a newer login works");
}

#[test]
fn room_sidecar_missing_or_corrupt_falls_back_to_the_clock_floor() {
    for damage in 0..3 {
        let (mut r, a) = room_epoch(EPOCH_OK);
        login(&mut r, &a, T0_RTC - 100, 0, PW);
        block_on(Persist::save(&mut r.role, SaveMask::ACL, &mut r.store)).expect("save acl");
        let mut store = core::mem::take(&mut r.store);
        match damage {
            0 => block_on(crate::storage::Storage::remove(
                &mut store,
                "/repeater/acl_ts",
            ))
            .unwrap(),
            1 => {
                let mut f = store.get("/repeater/acl_ts").unwrap().to_vec();
                f[6] ^= 1;
                store.put("/repeater/acl_ts", &f).unwrap();
            }
            _ => store.put("/repeater/acl_ts", &[1, 2, 3]).unwrap(),
        }
        let mut r2 = Room::boot_epoch(777, store, EPOCH_OK).0;
        r2.run(2);
        assert_eq!(r2.handler().acl().len(), 1, "damage {damage}");
        assert!(!answered(&mut r2, &a, T0_RTC - 3_700), "damage {damage}");
        assert!(answered(&mut r2, &a, T0_RTC - 60), "damage {damage}");
    }
}

#[test]
fn room_clock_floor_needs_a_trusted_rtc() {
    let (mut r, a) = room_epoch(EPOCH_OK);
    login(&mut r, &a, T0_RTC - 4_000, 0, PW);
    assert!(r.handler().acl().is_empty(), "stale admin login refused");
    login(&mut r, &a, T0_RTC - 3_000, 0, PW);
    assert!(!answered(&mut r, &a, T0_RTC - 3_700));
    assert!(answered(&mut r, &a, T0_RTC - 2_000));
    {
        let epoch = 0;
        let (mut r, a) = room_epoch(epoch);
        login(&mut r, &a, 5, 0, PW);
        assert!(answered(&mut r, &a, 6), "epoch {epoch}");
    }
}

#[test]
fn requests_and_keep_alives_need_a_timestamp_not_older_than_the_last() {
    let (mut r, a) = room_with_admin(); // last timestamp 100
    let rep = r.rep();
    // A keep-alive (type 2) with `forceSince`: the replay moves nothing, a newer one does.
    let keep = |ts: u32, since: u32| {
        let mut body = vec![0x02];
        body.extend_from_slice(&since.to_le_bytes());
        a.req(&rep, ts, &body)
    };
    r.send(&keep(99, 777), 300);
    assert_eq!(
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .extra
            .room
            .sync_since,
        0
    );
    r.send(&keep(101, 777), 300);
    let e = r.handler().acl().get_client(&a.pubk()).unwrap();
    // A keep-alive moves the request mark only.
    assert_eq!(
        (
            e.extra.room.sync_since,
            e.last_req_timestamp,
            e.last_timestamp
        ),
        (777, 101, 100)
    );
    // Back-to-back requests keep working (the mark advances on arrival); the same timestamp
    // is a replay (ZephCore 1.19.0), and so is an older one.
    assert!(answered(&mut r, &a, 102));
    assert!(answered(&mut r, &a, 103));
    // (Another request body: the same packet again would be a seen duplicate.)
    let t = r.t;
    r.send(&a.req(&rep, 103, &[0x07, 1]), 800);
    assert!(r.replies_to(&a, t).is_empty(), "same timestamp");
    let t = r.t;
    r.send(&a.req(&rep, 102, &[0x07, 2]), 800);
    assert!(r.replies_to(&a, t).is_empty(), "older");
}

/// An open room whose table is full of the given roles, 32 entries (none logged in).
fn full_room(roles: &[u8]) -> Box<Room> {
    let mut r = Room::new(1);
    r.run(2);
    r.handler().prefs.allow_read_only = 1;
    for (i, &perm) in roles.iter().enumerate() {
        let id = *LocalIdentity::from_seed(&[100 + i as u8; 32]).identity();
        let c = r.handler().acl.put_client(&id, perm).expect("room");
        c.last_activity = 1_000 + i as u32;
    }
    assert_eq!(r.handler().acl().len(), roles.len());
    r
}

#[test]
fn a_guest_login_evicts_only_a_guest_and_is_refused_when_there_is_none() {
    use meshcore::acl::{PERM_ACL_ADMIN, PERM_ACL_GUEST, PERM_ACL_READ_WRITE};
    let guest = Client::new(11);
    let n = meshcore::acl::MAX_CLIENTS;
    // One guest among admins and members: it is the one evicted, however recent.
    let mut roles = vec![PERM_ACL_ADMIN; n];
    roles[5] = PERM_ACL_READ_WRITE;
    roles[n - 1] = PERM_ACL_GUEST;
    let mut r = full_room(&roles);
    let victim = *LocalIdentity::from_seed(&[100 + (n as u8 - 1); 32]).identity();
    let rep = r.rep();
    r.send(&guest.login(&rep, 100, 0, b"", ROUTE_TYPE_DIRECT), 400);
    let acl = r.handler().acl();
    assert!(acl.get_client(&guest.pubk()).is_some(), "the guest got in");
    assert!(
        acl.get_client(&victim.pub_key).is_none(),
        "the old guest went"
    );
    assert_eq!(acl.iter().filter(|c| c.is_admin()).count(), n - 2);
    // No guest left: a second guest is refused and nobody is evicted.
    let other = Client::new(12);
    let mut roles = vec![PERM_ACL_ADMIN; n];
    roles[0] = PERM_ACL_READ_WRITE;
    let mut r = full_room(&roles);
    let rep = r.rep();
    let t = r.t;
    r.send(&other.login(&rep, 100, 0, b"", ROUTE_TYPE_DIRECT), 400);
    assert!(r.replies_to(&other, t).is_empty(), "refused: no reply");
    assert_eq!(r.handler().acl().len(), n);
    assert!(r.handler().acl().get_client(&other.pubk()).is_none());
    assert_eq!(
        r.handler().acl().iter().filter(|c| c.is_admin()).count(),
        n - 1
    );
}

#[test]
fn a_replayed_admin_login_evicts_nobody_and_guests_are_not_floored() {
    use meshcore::acl::PERM_ACL_GUEST;
    // A trusted clock; the table is full of guests. An admin login older than the floor is
    // refused before any entry is made, so no guest is thrown out for it.
    let mut r = Room::boot_epoch(1, Store::new(), EPOCH_OK).0;
    r.run(2);
    r.handler().prefs.allow_read_only = 1;
    let n = meshcore::acl::MAX_CLIENTS;
    for i in 0..n {
        let id = *LocalIdentity::from_seed(&[100 + i as u8; 32]).identity();
        r.handler()
            .acl
            .put_client(&id, PERM_ACL_GUEST)
            .expect("room");
    }
    let c = Client::new(12);
    let rep = r.rep();
    r.send(
        &c.login(&rep, T0_RTC - 5_000, 0, PW, ROUTE_TYPE_DIRECT),
        400,
    );
    assert_eq!(r.handler().acl().len(), n);
    assert!(r.handler().acl().get_client(&c.pubk()).is_none());
    // A fresh one gets in, evicting a guest.
    r.send(&c.login(&rep, T0_RTC - 5, 0, PW, ROUTE_TYPE_DIRECT), 400);
    assert!(r.handler().acl().get_client(&c.pubk()).unwrap().is_admin());
    assert_eq!(r.handler().acl().len(), n);
    // A guest whose clock is hours behind still logs in: the floor is for admins only.
    let g = Client::new(13);
    r.send(
        &g.login(&rep, T0_RTC - 50_000, 0, b"", ROUTE_TYPE_DIRECT),
        400,
    );
    assert!(r.handler().acl().get_client(&g.pubk()).is_some());
}

#[test]
fn gps_fix_sets_the_clock_anchor_and_live_position() {
    let mut r = Room::new(31);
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
    r.board.inner.gps = Some(g);
    r.tick();
    assert_eq!(r.rig.rtc.0, 1_795_000_000);
    assert_eq!((r.handler().live_lat, r.handler().live_lon), (10.5, -20.25));
    let t = r.t;
    let floor = r.handler().anchor.floor(1_795_000_000, t);
    assert_eq!(floor, 1_795_000_000 - meshcore::acl::REPLAY_WINDOW_SECS);
}

#[test]
fn a_gps_time_past_the_sign_ceiling_is_not_signed_with() {
    let build = 1_700_000_000u32;
    let ceiling = build + crate::uplink::TOKEN_MAX_AHEAD_SECS;
    for (utc, signed) in [(ceiling + 1, false), (ceiling, true)] {
        let mut r = Room::new(32);
        r.handler().timesync =
            crate::ext::timesync::MeshTimeSync::new(true).with_build_epoch(build);
        let g = crate::testkit::FakeGps::default();
        g.available.set(true);
        g.fix.set(Some(crate::gps::GpsFix {
            lat_ndeg: 10_500_000_000,
            lon_ndeg: -20_250_000_000,
            utc: Some(utc),
            ..crate::gps::GpsFix::default()
        }));
        r.board.inner.gps = Some(g);
        r.tick();
        assert_eq!(r.rig.rtc.0, utc);
        let t = r.t;
        // The admin floor follows the GPS either way; what is signed only up to the ceiling.
        assert!(r.handler().anchor.projected(t).is_some());
        assert_eq!(
            r.handler().sign_anchor.projected(t).is_some(),
            signed,
            "{utc}"
        );
    }
}

#[test]
fn automatic_adverts_wait_for_a_vouched_gps_time() {
    let adverts = |r: &Room| {
        r.air
            .iter()
            .filter(|a| parse(&a.1).payload_type() == PAYLOAD_TYPE_ADVERT)
            .count()
    };
    let mut r = Room::new(33);
    r.board.inner.gps = Some(crate::testkit::FakeGps::unvouched());
    // The first advert after boot is held, the zero-hop kind.
    r.run(12_000);
    assert_eq!(adverts(&r), 0);
    assert!(r.handler().advert_held && !r.handler().held_flood);
    // `advert` still sends (on a radio set on purpose).
    r.role.tx.mark_configured();
    r.run(1);
    let out = r.console("advert");
    assert!(out.contains("-> OK - Advert sent"), "{out:?}");
    r.run(2_000);
    assert_eq!(adverts(&r), 1);
    // Vouched for: the held advert goes out.
    crate::gps::note_clock_set(&r.board, meshcore::time::TimeSource::Manual);
    r.run(1_000);
    assert_eq!(adverts(&r), 2);
    assert!(!r.handler().advert_held);
}

// ---------------------------------------------------------------------------------------------
// Role escalation, request marks, reflected replies, padding
// ---------------------------------------------------------------------------------------------

fn perms_of(r: &mut Room, c: &Client) -> u8 {
    r.handler().acl().get_client(&c.pubk()).unwrap().permissions
}

#[test]
fn a_login_never_lowers_a_role() {
    let (mut r, a) = room_with_admin();
    set_guest_password(&mut r, "club");
    r.handler().prefs.allow_read_only = 1;
    // An admin who mistypes the password under allow.read.only stays admin.
    login(&mut r, &a, 101, 0, b"typo");
    assert_eq!(perms_of(&mut r, &a), PERM_ACL_ADMIN);
    // An admin who uses the room password stays admin, and the reply says so.
    let rep = r.rep();
    let t = r.t;
    r.send(&a.login(&rep, 102, 0, b"club", ROUTE_TYPE_DIRECT), 400);
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].1[6], got[0].1[7]), (1, PERM_ACL_ADMIN));
    assert_eq!(perms_of(&mut r, &a), PERM_ACL_ADMIN);
    // A member who logs in under allow.read.only with a wrong password stays read-write; the
    // admin password escalates them.
    let b = Client::new(20);
    login(&mut r, &b, 100, 0, b"club");
    assert_eq!(perms_of(&mut r, &b), PERM_ACL_READ_WRITE);
    login(&mut r, &b, 101, 0, b"wrong");
    assert_eq!(perms_of(&mut r, &b), PERM_ACL_READ_WRITE);
    login(&mut r, &b, 102, 0, PW);
    assert_eq!(perms_of(&mut r, &b), PERM_ACL_ADMIN);
}

#[test]
fn a_forged_request_does_not_lock_a_member_out_of_posts_or_login() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    assert!(answered(&mut r, &a, u32::MAX - 3));
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().clone();
    assert_eq!(
        (e.last_timestamp, e.last_req_timestamp),
        (100, u32::MAX - 3)
    );
    // CLI still runs.
    let t = r.t;
    r.send(&a.txt(&rep, 101, TXT_TYPE_CLI_DATA, "ver"), 1_500);
    assert_eq!(r.replies_to(&a, t).len(), 1);
    // A login clears the forged request mark.
    login(&mut r, &a, 102, 0, PW);
    assert!(answered(&mut r, &a, 103));
}

#[test]
fn a_keep_alive_must_be_nine_bytes_then_zero_padding() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let mut body = vec![0x02u8]; // REQ_TYPE_KEEP_ALIVE
    body.extend_from_slice(&777u32.to_le_bytes());
    body.extend_from_slice(&[0, 0, 3]); // garbage after the 9 bytes
    r.send(&a.req(&rep, 101, &body), 300);
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().clone();
    assert_eq!((e.extra.room.sync_since, e.last_req_timestamp), (0, 100));
}

#[test]
fn a_reflected_room_cli_reply_is_refused() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let t = r.t;
    r.send(
        &a.txt(&rep, 101, TXT_TYPE_CLI_DATA, "password newpw1"),
        1_500,
    );
    let got = r.replies_to(&a, t);
    assert_eq!(got.len(), 1);
    let d = got[0].1.clone();
    let n = 5 + meshcore::txt::c_str(&d[5..]).len();
    assert_eq!(&d[5..n], b"password now: newpw1");
    let t = r.t;
    r.send(
        &a.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &d[..n], ROUTE_TYPE_DIRECT),
        1_500,
    );
    assert!(r.replies_to(&a, t).is_empty());
    assert_eq!(
        crate::prefs::cstr_bytes(&r.handler().prefs.password),
        b"newpw1"
    );
}

/// Runs `cmd` from `c` at `ts`; the reply's plaintext up to its text's end.
fn room_cli(r: &mut Room, c: &Client, ts: u32, cmd: &str) -> Option<Vec<u8>> {
    let rep = r.rep();
    let t = r.t;
    r.send(&c.txt(&rep, ts, TXT_TYPE_CLI_DATA, cmd), 1_500);
    let got = r.replies_to(c, t);
    let d = &got.first()?.1;
    Some(d[..5 + meshcore::txt::c_str(&d[5..]).len()].to_vec())
}

#[test]
fn an_older_room_reply_is_refused_as_command_and_request_after_the_guard_forgot_it() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    let first = room_cli(&mut r, &a, 101, "password newpw1").expect("reply");
    assert_eq!(&first[5..], b"password now: newpw1");
    room_cli(&mut r, &a, 102, "get role").expect("reply");
    r.handler().reply_echo = crate::roles::server::ReplyEchoGuard::new();
    // As a command.
    let t = r.t;
    r.send(
        &a.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &first, ROUTE_TYPE_DIRECT),
        1_500,
    );
    assert!(r.replies_to(&a, t).is_empty());
    assert_eq!(
        crate::prefs::cstr_bytes(&r.handler().prefs.password),
        b"newpw1"
    );
    // Relabelled as a request: refused before it can move the request mark.
    r.send(
        &a.datagram(&rep, PAYLOAD_TYPE_REQ, &first, ROUTE_TYPE_DIRECT),
        1_500,
    );
    let e = r.handler().acl().get_client(&a.pubk()).unwrap().clone();
    assert_eq!((e.last_timestamp, e.last_req_timestamp), (102, 100));
    // A real command at the reply's timestamp runs.
    let ts = u32::from_le_bytes([first[0], first[1], first[2], first[3]]);
    assert_eq!(
        &room_cli(&mut r, &a, ts, "get role").expect("runs")[5..],
        b"> room_server"
    );
}

#[test]
fn a_password_reply_is_written_at_once_even_with_a_lazy_write_pending() {
    let (mut r, a) = room_with_admin();
    // The login armed the lazy (5 s) ACL write.
    assert!(r.handler().dirty_acl_at.is_some());
    let t = r.t;
    room_cli(&mut r, &a, 101, "get role").expect("reply");
    assert!(
        !r.saves_since(t).contains(SaveMask::ACL),
        "an ordinary reply waits for the lazy write"
    );
    let t = r.t;
    room_cli(&mut r, &a, 102, "password newpw1").expect("reply");
    assert!(r.saves_since(t).contains(SaveMask::ACL), "written at once");
}

#[test]
fn a_keep_alive_at_the_mark_is_a_replay_and_cannot_rewind_the_sync_point() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    {
        let e = r.handler().acl.get_client_mut(&a.pubk()).unwrap();
        e.out_path_len = 1;
        e.out_path[0] = 0x55;
    }
    let mut body = vec![0x02u8];
    body.extend_from_slice(&1_234u32.to_le_bytes());
    let keep_alive = a.req(&rep, 300, &body);
    r.send(&keep_alive, 800);
    let sync = |r: &mut Room| {
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .extra
            .room
            .sync_since
    };
    assert_eq!(sync(&mut r), 1_234);
    // The client has synced on since; the same keep-alive replayed at the mark would rewind it.
    r.handler()
        .acl
        .get_client_mut(&a.pubk())
        .unwrap()
        .extra
        .room
        .sync_since = 5_000;
    let mut other = vec![0x02u8];
    other.extend_from_slice(&1_000u32.to_le_bytes());
    let t = r.t;
    r.send(&a.req(&rep, 300, &other), 800);
    assert_eq!(sync(&mut r), 5_000, "refused at the mark");
    assert!(r.acks_since(t).is_empty());
    // Without forceSince the same timestamp is a replay too (ZephCore 1.19.0), and a newer
    // one with forceSince is accepted.
    let t = r.t;
    r.send(&a.req(&rep, 300, &[0x02]), 800);
    assert!(r.acks_since(t).is_empty());
    r.send(&a.req(&rep, 301, &other), 800);
    assert_eq!(sync(&mut r), 1_000);
}

#[test]
fn a_post_with_garbage_after_its_text_is_dropped() {
    let (mut r, _a, b) = room_with_two();
    let rep = r.rep();
    let mut plain = 200u32.to_le_bytes().to_vec();
    plain.push(TXT_TYPE_PLAIN << 2);
    plain.extend_from_slice(b"hi\0\x01\x02");
    let before = r.handler().num_posted();
    let t = r.t;
    r.send(
        &b.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT),
        1_000,
    );
    assert!(r.acks_since(t).is_empty(), "no ACK");
    assert_eq!(r.handler().num_posted(), before);
    // The attempt number and padding hint are allowed after a post's NUL.
    let mut plain = 201u32.to_le_bytes().to_vec();
    plain.push(TXT_TYPE_PLAIN << 2);
    plain.extend_from_slice(b"hi\0\x05\x5A");
    r.send(
        &b.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT),
        1_000,
    );
    assert_eq!(r.handler().num_posted(), before + 1);
}

// ---------------------------------------------------------------------------------------------
// Short (unpadded) plaintexts
// ---------------------------------------------------------------------------------------------

/// `[ts][0x02][extra]`, exactly as long as `total` (zero-filled past `extra`).
fn keep_alive_plain(ts: u32, force: u32, total: usize) -> Vec<u8> {
    let mut d = ts.to_le_bytes().to_vec();
    d.push(0x02);
    d.extend_from_slice(&force.to_le_bytes());
    d.resize(total, 0);
    d.truncate(total);
    d
}

fn client_state(r: &mut Room, c: &Client) -> (u32, u32) {
    let e = r.handler().acl().get_client(&c.pubk()).unwrap();
    (e.last_req_timestamp, e.extra.room.sync_since)
}

#[test]
fn keep_alive_head_zero_extends_to_nine_bytes() {
    assert_eq!(
        keep_alive_head(&[1, 2, 3, 4, 2]),
        [1, 2, 3, 4, 2, 0, 0, 0, 0]
    );
    assert_eq!(
        keep_alive_head(&[1, 2, 3, 4, 2, 9, 8]),
        [1, 2, 3, 4, 2, 9, 8, 0, 0]
    );
    assert_eq!(
        keep_alive_head(&[1, 2, 3, 4, 2, 9, 8, 7, 6, 5, 5]),
        [1, 2, 3, 4, 2, 9, 8, 7, 6]
    );
}

#[test]
fn short_keep_alives_are_judged_by_the_value_they_apply() {
    let (mut r, a) = room_with_admin();
    let ty = PAYLOAD_TYPE_REQ;
    // 9 bytes: a fresh forceSince applies, and a replay at the mark is refused.
    r.deliver(ty, &a, &keep_alive_plain(300, 1_234, 9));
    assert_eq!(client_state(&mut r, &a), (300, 1_234));
    r.handler()
        .acl
        .get_client_mut(&a.pubk())
        .unwrap()
        .extra
        .room
        .sync_since = 7;
    r.deliver(ty, &a, &keep_alive_plain(300, 1_234, 9));
    assert_eq!(client_state(&mut r, &a), (300, 7), "replay at the mark");
    r.deliver(ty, &a, &keep_alive_plain(301, 1_234, 9));
    assert_eq!(client_state(&mut r, &a), (301, 1_234));

    // 6 and 8 bytes (v2 only; a half forceSince): refused, nothing moves.
    for len in [6, 7, 8] {
        r.deliver(ty, &a, &keep_alive_plain(400, 0x0100_0000, len));
        assert_eq!(client_state(&mut r, &a), (301, 1_234), "len {len}");
    }

    // 5 bytes: no forceSince; refused at the mark (ZephCore 1.19.0), sync point kept.
    r.deliver(ty, &a, &keep_alive_plain(301, 0, 5));
    assert_eq!(client_state(&mut r, &a), (301, 1_234));
    r.deliver(ty, &a, &keep_alive_plain(302, 0, 5));
    assert_eq!(client_state(&mut r, &a), (302, 1_234));

    // 9 bytes with a zero forceSince at the mark: a replay, refused; nothing moves.
    r.deliver(ty, &a, &keep_alive_plain(302, 0, 9));
    assert_eq!(client_state(&mut r, &a), (302, 1_234));
}

#[test]
fn access_list_treats_missing_reserved_bytes_as_zero() {
    let (mut r, a, _b) = room_with_two();
    for (ts, body) in [
        (300u32, &[0x05u8][..]),
        (301, &[0x05, 0]),
        (302, &[0x05, 0, 0]),
    ] {
        let t = r.t;
        let mut d = ts.to_le_bytes().to_vec();
        d.extend_from_slice(body);
        r.deliver(PAYLOAD_TYPE_REQ, &a, &d);
        r.run(800);
        assert_eq!(r.replies_to(&a, t).len(), 1, "{body:?}");
    }
    let t = r.t;
    let mut d = 303u32.to_le_bytes().to_vec();
    d.extend_from_slice(&[0x05, 0, 1]);
    r.deliver(PAYLOAD_TYPE_REQ, &a, &d);
    r.run(800);
    assert!(r.replies_to(&a, t).is_empty());
}

/// MeshCore 1.19: a blank re-login marks the client active, so after a reboot (activity is not
/// saved) its pushes resume at once instead of after its next keep-alive or request.
#[test]
fn blank_relogin_after_a_reboot_resumes_pushes_at_once() {
    let (r, a) = room_with_admin();
    let mut r = reboot(r, 0);
    assert_eq!(
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .last_activity,
        0,
        "activity is not saved"
    );
    let rep = r.rep();
    let t = r.t;
    r.send(&a.login(&rep, 101, 0, b"", ROUTE_TYPE_DIRECT), 400);
    assert_eq!(r.replies_to(&a, t).len(), 1, "blank re-login answered");
    assert_eq!(
        r.handler()
            .acl()
            .get_client(&a.pubk())
            .unwrap()
            .last_activity,
        T0_RTC
    );
    set_guest_password(&mut r, "club");
    let b = Client::new(20);
    login(&mut r, &b, 100, 0, b"club");
    r.send(&b.txt(&rep, 200, TXT_TYPE_PLAIN, "after reboot"), 100);
    r.rig.rtc.0 = T0_RTC + 10;
    let d = r
        .next_push_to(&a, 4_000)
        .expect("pushed without a keep-alive");
    assert_eq!(&d[9..21], b"after reboot");
}

/// MeshCore 1.19: a post or command that is not valid UTF-8 text then padding is dropped (no
/// post, no ACK) and raises ERR_EVENT_DIAG1, from any client.
#[test]
fn a_text_that_is_not_utf8_is_dropped_and_raises_diag1() {
    let (mut r, a, b) = room_with_two();
    let rep = r.rep();
    let raw = |c: &Client, ts: u32, flags: u8, text: &[u8]| {
        let mut plain = ts.to_le_bytes().to_vec();
        plain.push(flags << 2);
        plain.extend_from_slice(text);
        c.datagram(&rep, PAYLOAD_TYPE_TXT_MSG, &plain, ROUTE_TYPE_DIRECT)
    };
    let status = |r: &mut Room, ts: u32| {
        let t = r.t;
        r.send(&a.req(&rep, ts, &[0x01]), 800);
        let d = r.replies_to(&a, t);
        u16::from_le_bytes([d[0].1[44], d[0].1[45]])
    };
    assert_eq!(status(&mut r, 150), 0);
    let posts = r.handler().posts.len();
    let t = r.t;
    r.send(&raw(&b, 200, TXT_TYPE_PLAIN, b"hi\xE2\x82\0"), 800);
    assert!(r.replies_to(&b, t).is_empty(), "no ACK");
    assert_eq!(r.handler().posts.len(), posts, "no post");
    assert_eq!(status(&mut r, 151), 0x0100);
    let out = r.console("stats-core");
    assert!(out.contains("\"errors\":256"), "{out}");
    // Valid UTF-8 posts, with the attempt byte after the NUL, still land.
    r.role.mesh.reset_stats();
    r.send(
        &raw(&b, 201, TXT_TYPE_PLAIN, "h\u{e9}llo\0\x04".as_bytes()),
        800,
    );
    assert_eq!(r.handler().posts.len(), posts + 1);
    assert_eq!(status(&mut r, 152), 0);
}

// ---------------------------------------------------------------------------------------------
// Admins and wrong clocks
// ---------------------------------------------------------------------------------------------

/// Sends a remote command dated `ts`; the text of the reply, if one came.
fn remote_cli(r: &mut Room, c: &Client, ts: u32, cmd: &str) -> Option<std::string::String> {
    let rep = r.rep();
    let t = r.t;
    r.send(&c.txt(&rep, ts, TXT_TYPE_CLI_DATA, cmd), 1_500);
    let (_, d) = r.replies_to(c, t).into_iter().next()?;
    Some(std::string::String::from_utf8_lossy(c_str(&d[5..])).into_owned())
}

/// Whether an admin login dated `ts` is answered.
fn login_answered(r: &mut Room, c: &Client, ts: u32) -> bool {
    let t = r.t;
    login(r, c, ts, 0, PW);
    !r.replies_to(c, t).is_empty()
}

#[test]
fn a_mistyped_remote_time_can_be_put_right() {
    let (mut r, c) = room_epoch(EPOCH_OK);
    assert!(login_answered(&mut r, &c, T0_RTC - 100));
    // Milliseconds: the number wraps to a date in 2079. The reply is as before.
    assert_eq!(
        remote_cli(&mut r, &c, T0_RTC, "time 1798761600000").as_deref(),
        Some("OK - clock set: 07:04 - 23/10/2079 UTC")
    );
    // The author's correction and another admin with a right clock are both taken.
    let fix = std::format!("time {}", T0_RTC + 60);
    let out = remote_cli(&mut r, &c, T0_RTC + 60, &fix).expect("the correction is answered");
    assert!(out.starts_with("OK - clock slewing back "), "{out}");
    assert!(login_answered(&mut r, &Client::new(77), T0_RTC + 100));
    // The floor still stands: a login recorded two hours ago is refused.
    assert!(!login_answered(&mut r, &Client::new(78), T0_RTC - 7_200));
    // The console keeps its meaning: its time moves the floor.
    let _ = r.console(&std::format!("time {}", T0_RTC + 86_400));
    assert!(!login_answered(&mut r, &Client::new(79), T0_RTC + 200));
    assert!(login_answered(&mut r, &Client::new(79), T0_RTC + 86_400));
}

/// Signs `c` in once with its clock a year ahead: from then on the right time is refused.
fn lock_out_by_a_clock_a_year_ahead(r: &mut Room, c: &Client) {
    assert!(login_answered(r, c, T0_RTC + 365 * 86_400));
    assert!(!login_answered(r, c, T0_RTC + 100));
}

#[test]
fn a_local_setperm_0_lowers_the_replay_marks_to_the_trusted_time() {
    // `now`: the test clock stands still, so the trusted time is the boot time.
    let now = T0_RTC;
    let (mut r, c) = room_epoch(EPOCH_OK);
    lock_out_by_a_clock_a_year_ahead(&mut r, &c);
    let out = r.console(&std::format!("setperm {} 0", c.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    assert!(r.handler().acl().get_client(&c.pubk()).is_none());
    // The saved list has the lower marks too.
    let mut r = reboot(r, EPOCH_OK);
    assert!(
        !login_answered(&mut r, &c, now),
        "not below the trusted time"
    );
    assert!(login_answered(&mut r, &c, now + 200));
    // From here on the new marks hold.
    assert!(!login_answered(&mut r, &c, now + 150));
    // A mark that is not ahead of the trusted time does not move: the login recorded before the
    // removal stays refused.
    let d = Client::new(78);
    assert!(login_answered(&mut r, &d, now - 50));
    let out = r.console(&std::format!("setperm {} 0", d.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    assert!(!login_answered(&mut r, &d, now - 50), "a recorded login");
    assert!(login_answered(&mut r, &d, now - 49));
}

#[test]
fn a_local_setperm_0_forgets_the_replay_marks_without_a_trusted_time() {
    let (mut r, c) = room_epoch(0);
    lock_out_by_a_clock_a_year_ahead(&mut r, &c);
    let out = r.console(&std::format!("setperm {} 0", c.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    // The saved list has forgotten them too.
    let mut r = reboot(r, 0);
    assert!(login_answered(&mut r, &c, T0_RTC - 365 * 86_400));
}

/// The marks are on flash before the removal: beside the ACL, or, for a client that was removed
/// with them and has a role again, in the shared marks file, which a save first merges with the
/// old one. The higher marks do not outlast it.
#[test]
fn a_local_setperm_0_lowers_the_replay_marks_already_on_flash() {
    let ahead = T0_RTC + 365 * 86_400;
    let me = LocalIdentity::from_seed(&[0xEE; 32]);
    for (epoch, mark) in [(EPOCH_OK, T0_RTC), (0, 0)] {
        for removed in [false, true] {
            let (mut r, c) = room_epoch(epoch);
            assert!(login_answered(&mut r, &c, ahead));
            if removed {
                let acl = &mut r.handler().acl;
                assert!(acl.apply_permissions(&me, &c.pubk(), PERM_ACL_GUEST));
            }
            let mut r = reboot(r, epoch);
            let shared = r.handler().acl().forgotten_timestamp(&c.pubk());
            assert_eq!(shared, if removed { ahead } else { 0 });
            if removed {
                console_setperm(&mut r, PERM_ACL_ADMIN, &c);
            }
            assert!(!login_answered(&mut r, &c, T0_RTC + 100));
            console_setperm(&mut r, PERM_ACL_GUEST, &c);
            let mut r = reboot(r, epoch);
            assert_eq!(r.handler().acl().forgotten_timestamp(&c.pubk()), mark);
            assert!(login_answered(&mut r, &c, T0_RTC + 100));
        }
    }
}

#[test]
fn a_remote_setperm_0_lowers_the_replay_marks_to_the_trusted_time() {
    // `now`: the test clock stands still, so the trusted time is the boot time.
    let now = T0_RTC;
    let (mut r, c) = room_epoch(EPOCH_OK);
    let admin = Client::new(77);
    assert!(login_answered(&mut r, &admin, now - 100));
    lock_out_by_a_clock_a_year_ahead(&mut r, &c);
    let line = std::format!("setperm {} 0", c.hex());
    assert_eq!(
        remote_cli(&mut r, &admin, now + 1, &line).as_deref(),
        Some("OK")
    );
    let mut r = reboot(r, EPOCH_OK);
    assert!(
        !login_answered(&mut r, &c, now),
        "not below the trusted time"
    );
    assert!(login_answered(&mut r, &c, now + 200));
    // A mark that is not ahead of the trusted time does not move: the login recorded before the
    // removal stays refused.
    let d = Client::new(78);
    assert!(login_answered(&mut r, &d, now - 50));
    let line = std::format!("setperm {} 0", d.hex());
    assert_eq!(
        remote_cli(&mut r, &admin, now + 2, &line).as_deref(),
        Some("OK")
    );
    assert!(!login_answered(&mut r, &d, now - 50), "a recorded login");
    assert!(login_answered(&mut r, &d, now - 49));
}

#[test]
fn a_remote_setperm_0_keeps_the_replay_marks_at_the_admins_own_time() {
    // The node's trusted time is a day behind the admin's clock.
    let now = T0_RTC + 86_400;
    let (mut r, c) = room_epoch(EPOCH_OK);
    let admin = Client::new(77);
    assert!(login_answered(&mut r, &admin, now - 100));
    lock_out_by_a_clock_a_year_ahead(&mut r, &c);
    let line = std::format!("setperm {} 0", c.hex());
    assert_eq!(
        remote_cli(&mut r, &admin, now, &line).as_deref(),
        Some("OK")
    );
    // What was recorded of the client before the removal stays refused.
    assert!(!login_answered(&mut r, &c, now - 50), "a recorded login");
    assert!(!login_answered(&mut r, &c, now));
    assert!(login_answered(&mut r, &c, now + 1));
}

#[test]
fn a_remote_setperm_0_keeps_the_replay_marks_without_a_trusted_time() {
    let (mut r, c) = room_epoch(0);
    let admin = Client::new(77);
    assert!(login_answered(&mut r, &admin, T0_RTC - 100));
    lock_out_by_a_clock_a_year_ahead(&mut r, &c);
    let line = std::format!("setperm {} 0", c.hex());
    assert_eq!(
        remote_cli(&mut r, &admin, T0_RTC, &line).as_deref(),
        Some("OK")
    );
    assert!(!login_answered(&mut r, &c, T0_RTC + 200));
}

#[test]
fn removing_a_guest_takes_no_other_clients_replay_marks() {
    // A guest whose clock was right, and one whose clock was a year ahead.
    for ts in [T0_RTC - 50, T0_RTC + 365 * 86_400] {
        let (mut r, c) = room_epoch(EPOCH_OK);
        let acl = &mut r.handler().acl;
        let others = fill_forgotten_marks(acl, 500);
        let guest = acl.put_guest_client(c.id.identity());
        guest.expect("room in the table").last_timestamp = ts;
        let out = r.console(&std::format!("setperm {} 0", c.hex()));
        assert!(out.ends_with("-> OK\r\n"), "{out:?}");
        let acl = r.handler().acl();
        assert_eq!(acl.len(), 0);
        assert!(others.iter().all(|k| acl.forgotten_timestamp(k) == 500));
    }
}

#[test]
fn an_open_room_counts_wrong_passwords_and_still_lets_guests_in() {
    let (mut r, admin) = room_with_admin();
    set_guest_password(&mut r, "club");
    r.handler().prefs.allow_read_only = 1;
    let role = |r: &mut Room, c: &Client| {
        r.handler()
            .acl()
            .get_client(&c.pubk())
            .map(|e| e.permissions & PERM_ACL_ROLE_MASK)
    };
    let enter = |r: &mut Room, seed: u8, ts: u32, pw: &[u8]| {
        let c = Client::new(seed);
        let t = r.t;
        login(r, &c, ts, 0, pw);
        assert_eq!(r.replies_to(&c, t).len(), 1, "{seed} is answered");
        role(r, &c)
    };
    // Any number of guests without a password, then three wrong ones: nothing is spent yet.
    for i in 0..8 {
        assert_eq!(enter(&mut r, 20 + i, 100, b""), Some(PERM_ACL_GUEST));
    }
    for i in 0..3 {
        assert_eq!(enter(&mut r, 30 + i, 100, b"guess"), Some(PERM_ACL_GUEST));
    }
    assert_eq!(
        enter(&mut r, 40, 100, b"club"),
        Some(PERM_ACL_READ_WRITE),
        "the limit is not spent"
    );
    // The fourth wrong password spends it: the right passwords now give guest rights only.
    assert_eq!(enter(&mut r, 33, 100, b"guess"), Some(PERM_ACL_GUEST));
    assert_eq!(r.handler().login_rate_limited(), 0);
    assert_eq!(enter(&mut r, 41, 100, PW), Some(PERM_ACL_GUEST));
    assert_eq!(enter(&mut r, 42, 100, b"club"), Some(PERM_ACL_GUEST));
    assert_eq!(r.handler().login_rate_limited(), 2, "not compared");
    // Guests without a password, a member and an admin the room knows are not affected.
    assert_eq!(enter(&mut r, 43, 100, b""), Some(PERM_ACL_GUEST));
    assert_eq!(enter(&mut r, 40, 200, b"club"), Some(PERM_ACL_READ_WRITE));
    login(&mut r, &admin, 200, 0, PW);
    assert_eq!(role(&mut r, &admin), Some(PERM_ACL_ADMIN));
    // Only the member's password was not compared.
    assert_eq!(r.handler().login_rate_limited(), 3);
    // The way out while the guessing goes on: an admin's key set on the console.
    let new_admin = Client::new(44);
    let out = r.console(&std::format!("setperm {} 3", new_admin.hex()));
    assert!(out.ends_with("-> OK\r\n"), "{out:?}");
    assert_eq!(enter(&mut r, 44, 200, PW), Some(PERM_ACL_ADMIN));
    assert_eq!(r.handler().login_rate_limited(), 3, "compared");
    // Without wrong passwords, the right one works again after the window. Four more spend the
    // next one: it can go on for as long as someone keeps guessing.
    r.rig.rtc.0 += 181;
    assert_eq!(enter(&mut r, 41, 300, PW), Some(PERM_ACL_ADMIN));
    for i in 0..4 {
        assert_eq!(enter(&mut r, 50 + i, 300, b"guess"), Some(PERM_ACL_GUEST));
    }
    assert_eq!(enter(&mut r, 42, 300, b"club"), Some(PERM_ACL_GUEST));
}

/// The access list and telemetry hold what fits behind the path the request took.
#[test]
fn lists_are_cut_to_what_a_long_path_leaves() {
    let (mut r, a) = room_with_admin();
    let rep = r.rep();
    for seed in 100..129 {
        let id = Client::new(seed).id;
        let acl = &mut r.handler().acl;
        acl.put_client(id.identity(), 0).expect("room").permissions = PERM_ACL_READ_WRITE;
    }
    let acl: Vec<u8> = r
        .handler()
        .acl()
        .iter()
        .flat_map(|e| [&e.id.pub_key[..6], &[e.permissions]].concat())
        .collect();
    r.board.extra = 50;
    let paths = PATHS.map(|(h, n, max)| (Some((h, n)), max));
    let paths = paths.into_iter().chain([(None, direct_max())]);
    for (ts, (path, max)) in (300..).step_by(10).zip(paths) {
        for (k, body) in [&[0x05, 0, 0][..], &[0x03, 0]].into_iter().enumerate() {
            let mut f = a.req(&rep, ts + k as u32, body);
            if let Some((hash_size, hops)) = path {
                f = as_flood(&f, hash_size, hops);
            }
            let t = r.t;
            r.send(&f, 2500);
            let got = r.replies_to(&a, t);
            assert_eq!(got.len(), 1, "{body:?} over {path:?}");
            let d = &got[0].1[4..];
            let n = if body[0] == 0x05 {
                let n = (max - 4) / 7 * 7;
                assert_eq!(&d[..n], &acl[..n], "{path:?}");
                n
            } else {
                // Voltage, the board's records, no room for more than whole ones.
                let n = (max - 4) / 4 * 4;
                assert_eq!(&d[..4], &[1, 0x74, 0x01, 0x90]);
                for (i, rec) in d[4..n].chunks(4).enumerate() {
                    assert_eq!(rec, [2 + i as u8, 0x67, 0, 200], "{path:?}");
                }
                n
            };
            assert!(d[n..].iter().all(|&b| b == 0), "{body:?} over {path:?}");
        }
    }
}
