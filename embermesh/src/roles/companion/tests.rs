//! Companion tests: the role driven through the testkit `QueueLink`/`QueueRadio`, with a second
//! companion hand-wired over the radio, and `RamStorage` for persistence.
//!
//! ZephCore's catalog has no companion-role cases (its companion logic is untested on the host);
//! the chat-layer cases UNIT-CHAT-001/002 live in `meshcore::chat`. Expected frames here are
//! derived from `app/CompanionMesh.cpp` byte for byte.

use std::boxed::Box;
use std::vec;
use std::vec::Vec;

use meshcore::companion::*;
use meshcore::consts::{MAX_TRANS_UNIT, PAYLOAD_TYPE_RESPONSE, PH_TYPE_SHIFT, ROUTE_TYPE_DIRECT};
use meshcore::crypto::encrypt_then_mac;
use meshcore::identity::LocalIdentity;
use meshcore::packet::Packet;
use meshcore::rng::{CryptoRng, Rng};
use meshcore::txt::TXT_TYPE_PLAIN;

use super::handler::{OfflineQueue, QUEUED_FRAME_MAX};
use super::*;
use crate::cli::CliCaps;
use crate::prefs::BuildDefaults;
use crate::role::{Driver, Halt, perform};
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};

type Rd = QueueRadio<32>;
type Store = RamStorage<12, 6144>;
type Comp = CompanionRole<Rd, 24, 4>;

const T0_RTC: u32 = 1_700_000_000;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

fn cfg() -> BootCfg {
    cfg_with(BuildDefaults::default())
}

/// [`cfg`] with another board's build values.
fn cfg_with(build: BuildDefaults) -> BootCfg {
    BootCfg {
        firmware_version: "v1.18.2-zephcore",
        build_date: "24 Nov 2026",
        manufacturer: "Seeed Xiao nRF52840",
        build,
        cli_caps: CliCaps::repeater(),
        build_epoch: 0,
        adv_blob_slots: 20,
    }
}

/// A volume that already holds a prefs file (a node upgraded in place), so the radio counts as
/// configured and the transmit guard (see `guard_tests.rs`) is open. The v-contact is off, so it
/// does not show in the contact dumps of the tests about other features; its own tests use
/// [`vc_store`].
fn configured_store() -> Store {
    let b = BuildDefaults::default();
    let mut p = NodePrefs::companion(&b);
    p.v_contact_enabled = 0;
    store_with(&p)
}

/// A configured volume holding `prefs`.
fn store_with(prefs: &NodePrefs) -> Store {
    let b = BuildDefaults::default();
    let mut s = Store::new();
    block_on(crate::datastore::CompanionStore::new(&mut s, b).save_prefs(prefs))
        .expect("seed prefs");
    s
}

/// [`configured_store`] with the v-contact on (the companion default).
fn vc_store() -> Store {
    store_with(&NodePrefs::companion(&BuildDefaults::default()))
}

struct Node {
    /// Boxed and booted in place, so a test's stack holds no copy of the (large) role.
    role: Box<Comp>,
    rig: Rig,
    store: Store,
    t: u32,
}

impl Node {
    fn boot_on(seed: u64, store: Store, t: u32) -> (Box<Self>, BootReport) {
        Self::boot_with(seed, store, t, &cfg())
    }

    fn boot_with(seed: u64, store: Store, t: u32, cfg: &BootCfg) -> (Box<Self>, BootReport) {
        Self::boot_rig(seed, store, t, cfg, Rig::new())
    }

    /// [`boot_with`](Self::boot_with) on a prepared rig (a board with a reset reason, say).
    fn boot_rig(
        seed: u64,
        mut store: Store,
        t: u32,
        cfg: &BootCfg,
        mut rig: Rig,
    ) -> (Box<Self>, BootReport) {
        rig.clock.set(t);
        rig.rtc = ManualRtc(T0_RTC);
        rig.rng = XorShiftRng(seed);
        let mut role = Box::new(Comp::blank(QueueRadio::new()));
        let rep = {
            let mut sys = rig.sys();
            block_on(role.boot_in_place(
                &mut store,
                cfg,
                &mut sys,
                &mut TestCrypto(XorShiftRng(seed ^ 0x5555)),
            ))
            .expect("boot")
        };
        (
            Box::new(Self {
                role,
                rig,
                store,
                t,
            }),
            rep,
        )
    }

    fn new(seed: u64) -> Box<Self> {
        let mut n = Self::boot_on(seed, configured_store(), 0).0;
        n.rig.link.connect();
        n.step();
        n
    }

    fn step(&mut self) -> Effects {
        self.rig.clock.set(self.t);
        let mut total = Effects::NONE;
        let mut read = self.event(MeshEvent::LINK_RX, &mut total);
        read |= self.event(MeshEvent::TIMER, &mut total);
        // A share or export completes on the step after the driver read its advert.
        if read {
            self.event(MeshEvent::TIMER, &mut total);
        }
        total
    }

    /// One `on_event`, then what the driver does with a blob write or read. Returns whether a
    /// blob was read.
    fn event(&mut self, ev: MeshEvent, total: &mut Effects) -> bool {
        let mut sys = self.rig.sys();
        let fx = self.role.on_event(ev, &mut sys);
        if fx.save.contains(SaveMask::BLOBS) {
            block_on(self.role.save(SaveMask::BLOBS, &mut self.store)).expect("blob save");
        }
        let read = fx.blob_read;
        if let Some(k) = read {
            block_on(self.role.load_blob(k, &mut self.store)).expect("blob read");
        }
        total.save |= fx.save;
        total.reboot = total.reboot.or(fx.reboot);
        total.power_off |= fx.power_off;
        total.low_battery |= fx.low_battery;
        total.low_battery_quiet |= fx.low_battery_quiet;
        total.factory_reset |= fx.factory_reset;
        read.is_some()
    }

    fn drain(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(f) = self.rig.link.pop_tx() {
            out.push(f.to_vec());
        }
        out
    }

    /// Sends one command and returns every frame that came back.
    fn cmd(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        self.drain();
        assert!(self.rig.link.push_rx(frame));
        self.step();
        self.drain()
    }

    /// The single reply to a command.
    fn one(&mut self, frame: &[u8]) -> Vec<u8> {
        let r = self.cmd(frame);
        assert_eq!(r.len(), 1, "replies to {:02x?}: {:02x?}", frame.first(), r);
        r.into_iter().next().unwrap_or_default()
    }

    fn pub_key(&self) -> [u8; 32] {
        self.role.identity().pub_key
    }

    fn radio(&mut self) -> &mut Rd {
        self.role.mesh.radio()
    }
}

/// Runs both nodes for `ms`, delivering every transmitted frame to the other.
fn run(a: &mut Node, b: &mut Node, ms: u32) {
    for _ in 0..ms / 10 {
        a.t += 10;
        b.t += 10;
        a.step();
        b.step();
        while let Some(f) = a.radio().tx_log.pop_front() {
            b.radio().push_rx(&f, 32, -60);
        }
        while let Some(f) = b.radio().tx_log.pop_front() {
            a.radio().push_rx(&f, 32, -60);
        }
    }
}

/// Two nodes that have heard each other's flood advert and are app-connected (v3).
fn pair() -> (Box<Node>, Box<Node>) {
    let mut a = Node::new(1);
    let mut b = Node::new(2);
    for n in [&mut a, &mut b] {
        n.one(&[CMD_DEVICE_QUERY, 3]);
        n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
    }
    assert_eq!(a.one(&[CMD_SEND_SELF_ADVERT, 1]), [RESP_CODE_OK]);
    run(&mut a, &mut b, 2000);
    assert_eq!(b.one(&[CMD_SEND_SELF_ADVERT, 1]), [RESP_CODE_OK]);
    run(&mut a, &mut b, 2000);
    a.drain();
    b.drain();
    (a, b)
}

fn send_txt(to: &[u8; 32], txt_type: u8, ts: u32, text: &[u8]) -> Vec<u8> {
    let mut f = vec![CMD_SEND_TXT_MSG, txt_type, 0];
    f.extend_from_slice(&ts.to_le_bytes());
    f.extend_from_slice(&to[..6]);
    f.extend_from_slice(text);
    f
}

fn key_cmd(op: u8, key: &[u8; 32]) -> Vec<u8> {
    let mut f = vec![op];
    f.extend_from_slice(key);
    f
}

// ---- handshake -------------------------------------------------------------------------------

#[test]
fn device_query_reports_device_info() {
    let mut n = Node::new(7);
    let r = n.one(&[CMD_DEVICE_QUERY, 3]);
    assert_eq!(r.len(), DeviceInfo::LEN);
    let d = DeviceInfo::decode(&r).expect("device info");
    assert_eq!(d.firmware_ver_code, 14);
    assert_eq!(d.max_contacts_div2, (24 - 8) / 2);
    assert_eq!(d.max_group_channels, 4);
    #[cfg(not(feature = "handheld-pin"))]
    assert_eq!(d.ble_pin, 123_456);
    #[cfg(feature = "handheld-pin")]
    assert_eq!(d.ble_pin, 0);
    assert_eq!(&d.build_date[..11], b"24 Nov 2026");
    assert_eq!(d.build_date[11], 0);
    assert_eq!(&d.manufacturer[..19], b"Seeed Xiao nRF52840");
    assert_eq!(&d.version[..16], b"v1.18.2-zephcore");
    assert_eq!((d.repeat_enabled, d.path_hash_mode), (0, 1));
    assert_eq!(
        n.one(&[CMD_DEVICE_QUERY]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
}

/// The app shows a final's text as ever, and a candidate's number whole: the 20-byte field would
/// cut `EmberMesh v1.19.0.1-rc.8` down to the final's text.
#[test]
fn device_info_shows_the_number_of_a_final_and_of_a_candidate() {
    for (firmware_version, field) in [
        ("EmberMesh v1.19.0.1", b"EmberMesh v1.19.0.1\0"),
        ("EmberMesh v1.19.0.1-rc.8", b"v1.19.0.1-rc.8\0\0\0\0\0\0"),
        ("EmberMesh v1.19.0.1-rc.10", b"v1.19.0.1-rc.10\0\0\0\0\0"),
    ] {
        let cfg = BootCfg {
            firmware_version,
            ..cfg()
        };
        let mut n = Node::boot_with(7, configured_store(), 0, &cfg).0;
        n.rig.link.connect();
        n.step();
        let d = DeviceInfo::decode(&n.one(&[CMD_DEVICE_QUERY, 3])).expect("device info");
        assert_eq!(&d.version, field, "{firmware_version}");
    }
}

#[test]
fn default_role_reports_zephcore_contact_count() {
    let real = DEFAULT_MAX_CONTACTS - meshcore::chat::MAX_ANON_CONTACTS;
    assert_eq!(real, 350);
    assert_eq!(real / 2, 175);
}

#[test]
fn app_start_reports_self_info() {
    let mut n = Node::new(7);
    let r = n.one(&[CMD_APP_START, 1, 0, 0, 0, 0, 0, 0, b'm', b'c']);
    let s = SelfInfo::decode(&r).expect("self info");
    let p = n.role.prefs().clone();
    assert_eq!(s.adv_type, 1);
    assert_eq!((s.tx_power_dbm, s.max_tx_power), (22, 22));
    assert_eq!(s.pub_key, n.pub_key());
    assert_eq!(s.freq_khz, (p.freq * 1000.0) as u32);
    assert_eq!(s.bw_hz, 62_500);
    assert_eq!((s.sf, s.cr), (7, 5));
    // Default name: the first four key bytes in hex.
    let k = n.pub_key();
    let want = std::format!("{:02X}{:02X}{:02X}{:02X}", k[0], k[1], k[2], k[3]);
    assert_eq!(s.name, want.as_bytes());
    assert_eq!(r.len(), SelfInfo::FIXED_LEN + 8);
    assert_eq!(
        n.one(&[CMD_APP_START, 0, 0]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
}

/// A board with a lower power cap (the AB Labs LR2021 carrier: 17 dBm). As ZephCore, whose
/// companion uses the fixed `MAX_LORA_TX_POWER` (22): SELF_INFO reports 22 and
/// `CMD_SET_RADIO_TX_POWER` accepts up to 22; the radio clamps to the board's cap, and the prefs
/// sanitiser does at the next boot.
#[test]
fn capped_board_keeps_zephcore_companion_power_limits() {
    let build = BuildDefaults {
        tx_power_dbm: 17,
        max_tx_power_dbm: Some(17),
        ..BuildDefaults::default()
    };
    let (mut n, _) = Node::boot_with(11, configured_store(), 0, &cfg_with(build));
    n.rig.link.connect();
    n.step();
    let r = n.one(&[CMD_APP_START, 1, 0, 0, 0, 0, 0, 0, b'm', b'c']);
    let s = SelfInfo::decode(&r).expect("self info");
    // The stored 22 dBm is sanitised to the cap at boot; the reported maximum stays 22.
    assert_eq!((s.tx_power_dbm, s.max_tx_power), (17, 22));
    assert_eq!(n.one(&[CMD_SET_RADIO_TX_POWER, 20]), [RESP_CODE_OK]);
    assert_eq!(n.role.prefs().tx_power_dbm, 20);
    assert_eq!(n.rig.radio.tx_dbm, Some(20));
    assert_eq!(
        n.one(&[CMD_SET_RADIO_TX_POWER, 23]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
}

/// A node upgraded in place onto a board whose PA is damaged above 19 dBm (the B&Q Station G2):
/// the 22 dBm another firmware stored never reaches the radio.
#[test]
fn a_stored_power_above_the_board_cap_never_reaches_the_radio() {
    let build = BuildDefaults {
        tx_power_dbm: 7,
        max_tx_power_dbm: Some(19),
        ..BuildDefaults::default()
    };
    let mut p = NodePrefs::companion(&BuildDefaults::default());
    assert_eq!(p.tx_power_dbm, 22);
    p.v_contact_enabled = 0;
    let (n, _) = Node::boot_with(12, store_with(&p), 0, &cfg_with(build));
    assert_eq!(n.rig.radio.tx_dbm, Some(19));
    assert_eq!(n.role.prefs().tx_power_dbm, 19);
}

#[test]
fn nothing_is_sent_without_a_client() {
    let (mut n, _) = Node::boot_on(3, Store::new(), 0);
    assert!(n.rig.link.push_rx(&[CMD_DEVICE_QUERY, 3]));
    n.step();
    assert!(n.drain().is_empty());
}

// ---- contacts --------------------------------------------------------------------------------

fn contact_bytes(key: [u8; 32], name: &[u8], lastmod: Option<u32>) -> Vec<u8> {
    let mut f = vec![CMD_ADD_UPDATE_CONTACT];
    f.extend_from_slice(&key);
    f.extend_from_slice(&[1, 0, 0xFF]);
    f.extend_from_slice(&[0; 64]);
    let mut nm = [0u8; 32];
    nm[..name.len()].copy_from_slice(name);
    f.extend_from_slice(&nm);
    f.extend_from_slice(&5u32.to_le_bytes());
    if let Some(lm) = lastmod {
        f.extend_from_slice(&10i32.to_le_bytes());
        f.extend_from_slice(&20i32.to_le_bytes());
        f.extend_from_slice(&lm.to_le_bytes());
    }
    f
}

fn some_key(seed: u64) -> [u8; 32] {
    LocalIdentity::generate(&mut TestCrypto(XorShiftRng(seed)))
        .identity()
        .pub_key
}

#[test]
fn add_get_list_and_remove_contacts() {
    let mut n = Node::new(9);
    let (k1, k2) = (some_key(100), some_key(101));
    assert_eq!(
        n.one(&contact_bytes(k1, b"alice", Some(1000))),
        [RESP_CODE_OK]
    );
    assert_eq!(n.one(&contact_bytes(k2, b"bob", None)), [RESP_CODE_OK]);

    let r = n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &k1));
    let c = ContactFrame::decode_update(&r, 0, 0, 0).expect("contact");
    assert_eq!(
        (c.code, c.pub_key, c.lastmod),
        (RESP_CODE_CONTACT, k1, 1000)
    );
    assert_eq!((c.gps_lat, c.gps_lon, c.last_advert_timestamp), (10, 20, 5));
    assert_eq!(&c.name[..6], b"alice\0");

    // Full dump: start, two contacts, end with the newest lastmod (bob's is the RTC time).
    let r = n.cmd(&[CMD_GET_CONTACTS]);
    assert_eq!(r[0], [RESP_CODE_CONTACTS_START, 2, 0, 0, 0]);
    assert_eq!(r.len(), 4);
    assert_eq!(r[1][0], RESP_CODE_CONTACT);
    assert_eq!(r[3][0], RESP_CODE_END_OF_CONTACTS);
    assert_eq!(&r[3][1..], &T0_RTC.to_le_bytes());

    // Since filter: only bob is newer than 1000.
    let mut f = vec![CMD_GET_CONTACTS];
    f.extend_from_slice(&1000u32.to_le_bytes());
    let r = n.cmd(&f);
    assert_eq!(r.len(), 3);
    assert_eq!(&r[1][1..33], &k2);

    assert_eq!(n.one(&key_cmd(CMD_REMOVE_CONTACT, &k1)), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&key_cmd(CMD_REMOVE_CONTACT, &k1)),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    assert_eq!(
        n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &k1)),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    assert_eq!(n.one(&key_cmd(CMD_RESET_PATH, &k2)), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&contact_bytes(k1, b"x", None)[..100]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
}

#[test]
fn contact_table_full_is_reported() {
    let mut n = Node::new(9);
    for i in 0..16 {
        assert_eq!(
            n.one(&contact_bytes(some_key(200 + i), b"c", None)),
            [RESP_CODE_OK]
        );
    }
    assert_eq!(
        n.one(&contact_bytes(some_key(300), b"c", None)),
        [RESP_CODE_ERR, ERR_CODE_TABLE_FULL]
    );
}

#[test]
fn contact_dump_streams_past_a_busy_link() {
    let mut n = Node::new(9);
    for i in 0..14 {
        n.one(&contact_bytes(some_key(400 + i), b"c", None));
    }
    assert!(n.rig.link.push_rx(&[CMD_GET_CONTACTS]));
    n.step();
    // The link holds 8 frames; the rest follow as the app reads.
    let mut got = n.drain();
    assert_eq!(got.len(), 8);
    for _ in 0..4 {
        n.t += LINK_RETRY_MS;
        n.step();
        got.extend(n.drain());
    }
    assert_eq!(got.len(), 1 + 14 + 1);
    assert_eq!(got[15][0], RESP_CODE_END_OF_CONTACTS);
    assert_eq!(&got[15][1..], &T0_RTC.to_le_bytes());
}

#[test]
fn second_dump_while_active_is_bad_state_and_disconnect_cancels() {
    let mut n = Node::new(9);
    for i in 0..16 {
        n.one(&contact_bytes(some_key(500 + i), b"c", None));
    }
    assert!(n.rig.link.push_rx(&[CMD_GET_CONTACTS]));
    n.step(); // 8 frames sit in the link
    assert!(n.role.iter.active);
    // A second dump while one runs is refused.
    assert_eq!(n.drain().len(), 8);
    assert!(n.rig.link.push_rx(&[CMD_GET_CONTACTS]));
    n.step();
    let got = n.drain();
    assert_eq!(got[0], [RESP_CODE_ERR, ERR_CODE_BAD_STATE]);
    assert!(n.role.iter.active);
    n.rig.link.disconnect();
    n.step();
    assert!(!n.role.iter.active);
    n.rig.link.tx.clear();
    n.rig.link.connect();
    n.step();
    assert_eq!(n.cmd(&[CMD_GET_CONTACTS])[0][0], RESP_CODE_CONTACTS_START);
}

// ---- messaging between two nodes ---------------------------------------------------------------

#[test]
fn adverts_add_contacts_and_push_new_contact() {
    let (mut a, mut b) = pair();
    let r = a.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &b.pub_key()));
    assert_eq!(r[0], RESP_CODE_CONTACT);
    let r = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
    assert_eq!(r[0], RESP_CODE_CONTACT);
}

#[test]
fn dm_is_acked_and_confirmed() {
    let (mut a, mut b) = pair();
    let bk = b.pub_key();
    let r = a.one(&send_txt(&bk, TXT_TYPE_PLAIN, T0_RTC, b"hello bob"));
    let s = SentFrame::decode(&r).expect("sent");
    assert_eq!(s.is_flood, 1);
    assert_ne!(s.tag, 0);
    run(&mut a, &mut b, 3000);

    // B: MSG_WAITING, then the message on sync.
    let pushes = b.drain();
    assert!(
        pushes.iter().any(|f| f == &[PUSH_CODE_MSG_WAITING]),
        "{pushes:02x?}"
    );
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    let cm = ContactMsg::decode(&m).expect("message");
    assert!(cm.v3);
    assert_eq!(cm.sender_prefix, a.pub_key()[..6]);
    assert_eq!((cm.txt_type, cm.timestamp), (TXT_TYPE_PLAIN, T0_RTC));
    assert_eq!(cm.data, b"hello bob");
    assert_eq!(
        b.one(&[CMD_SYNC_NEXT_MESSAGE]),
        [RESP_CODE_NO_MORE_MESSAGES]
    );

    // A: the ACK came back as SEND_CONFIRMED with the expected tag.
    let got = a.drain();
    let conf = got
        .iter()
        .find(|f| f[0] == PUSH_CODE_SEND_CONFIRMED)
        .unwrap_or_else(|| panic!("no confirm in {got:02x?}"));
    let c = SendConfirmed::decode(conf).expect("confirm");
    assert_eq!(c.ack, s.tag);

    // The reply now goes direct: B learned A's path from the flood.
    let r = b.one(&send_txt(&a.pub_key(), TXT_TYPE_PLAIN, T0_RTC + 1, b"hi"));
    assert_eq!(SentFrame::decode(&r).expect("sent").is_flood, 0);
}

#[test]
fn ui_snapshot_counts_messages_and_lists_recent_contacts() {
    use crate::role::Role;
    use crate::ui::{MsgKind, UiSnap};
    let (mut a, mut b) = pair();
    let mut snap = UiSnap::default();
    b.role.ui_snapshot(&mut snap, T0_RTC + 100);
    assert_eq!(
        (snap.unread, snap.queued_total, snap.newest),
        (0, 0, MsgKind::None)
    );
    assert!(snap.app_connected);

    b.rig.link.disconnect();
    b.step();
    a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"offline"));
    run(&mut a, &mut b, 3000);
    b.role.ui_snapshot(&mut snap, T0_RTC + 100);
    assert_eq!(
        (snap.unread, snap.queued_total, snap.newest),
        (1, 1, MsgKind::Contact)
    );
    assert!(!snap.app_connected);
    // The sender was heard: it is in the recent list with a plausible age.
    assert!(snap.recent_count >= 1);
    assert!(snap.recent[0].age_s <= 100 + 5);

    // A snapshot changes nothing: asking twice gives the same answer.
    let mut again = UiSnap::default();
    b.role.ui_snapshot(&mut again, T0_RTC + 100);
    assert_eq!(snap, again);
}

#[test]
fn ui_advert_wake_bits_send_adverts_and_plain_wakes_do_not() {
    use crate::role::MeshEvent;
    let (mut a, _b) = pair();
    a.radio().tx_log.clear();
    let mut total = Effects::NONE;
    for _ in 0..30 {
        a.t += 10;
        a.rig.clock.set(a.t);
        a.event(MeshEvent::TIMER, &mut total);
    }
    assert!(a.radio().tx_log.is_empty(), "a plain wake sends nothing");
    for (bit, flood) in [
        (crate::ui::EV_ADVERT_ZERO_HOP, false),
        (crate::ui::EV_ADVERT_FLOOD, true),
    ] {
        a.radio().tx_log.clear();
        // A new second each time: an advert is stamped with the clock, and an identical one is
        // a duplicate of the last.
        a.rig.rtc = ManualRtc(a.rig.rtc.0 + 10);
        a.event(bit, &mut total);
        // The mesh clock must move for a flood's random retransmit delay to elapse.
        for _ in 0..600 {
            a.t += 10;
            a.rig.clock.set(a.t);
            a.event(MeshEvent::TIMER, &mut total);
        }
        let sent: Vec<Vec<u8>> = a.radio().tx_log.iter().map(|f| f.to_vec()).collect();
        assert!(
            !sent.is_empty(),
            "the UI bit sends an advert (flood: {flood})"
        );
        // Route type is the low two bits of the header: 1 flood, 2 direct (zero-hop is a
        // direct packet with an empty path); the advert payload type is 4.
        let adv = sent
            .iter()
            .find(|f| f[0] >> 2 & 0x0F == 4)
            .expect("an advert packet");
        let route = adv[0] & 3;
        if flood {
            assert!(route == 1 || route == 0, "flood route {route}");
        } else {
            assert!(route == 2, "zero-hop route {route}");
        }
    }
}

#[test]
fn dm_while_disconnected_waits_and_reprompts() {
    let (mut a, mut b) = pair();
    b.rig.link.disconnect();
    b.step();
    a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"offline"));
    run(&mut a, &mut b, 3000);
    assert!(b.rig.link.tx.is_empty());
    assert_eq!(b.role.handler().offline_queue_len(), 1);

    b.rig.link.connect();
    b.step();
    // The housekeeping watchdog prompts within one tick once the app has been quiet.
    let mut prompted = false;
    for _ in 0..12 {
        b.t += 500;
        b.step();
        prompted |= b.drain().iter().any(|f| f == &[PUSH_CODE_MSG_WAITING]);
    }
    assert!(prompted);
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(ContactMsg::decode(&m).expect("message").data, b"offline");
    // Not confirmed yet: a disconnect keeps it queued for the next session.
    b.rig.link.disconnect();
    b.step();
    b.rig.link.connect();
    b.step();
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(ContactMsg::decode(&m).expect("message").data, b"offline");
    assert_eq!(
        b.one(&[CMD_SYNC_NEXT_MESSAGE]),
        [RESP_CODE_NO_MORE_MESSAGES]
    );
}

#[test]
fn sync_finished_only_on_no_more_messages() {
    let mut n = Node::new(7);
    assert_eq!(n.rig.link.sync_finished, 0);
    assert_eq!(
        n.one(&[CMD_SYNC_NEXT_MESSAGE]),
        [RESP_CODE_NO_MORE_MESSAGES]
    );
    assert_eq!(n.rig.link.sync_finished, 1);
    // Other commands do not signal it.
    n.cmd(&[CMD_DEVICE_QUERY, 3]);
    assert_eq!(n.rig.link.sync_finished, 1);
}

#[test]
fn v2_app_gets_legacy_message_layout() {
    let (mut a, mut b) = pair();
    b.one(&[CMD_DEVICE_QUERY, 2]);
    a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"v2"));
    run(&mut a, &mut b, 3000);
    b.drain();
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(m[0], RESP_CODE_CONTACT_MSG_RECV);
    assert!(!ContactMsg::decode(&m).expect("message").v3);
}

#[test]
fn channel_message_reaches_the_other_node() {
    let (mut a, mut b) = pair();
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&(T0_RTC + 5).to_le_bytes());
    f.extend_from_slice(b"to all");
    assert_eq!(a.one(&f), [RESP_CODE_OK]);
    run(&mut a, &mut b, 3000);
    b.drain();
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    let cm = ChannelMsg::decode(&m).expect("channel message");
    assert_eq!((cm.channel_idx, cm.timestamp), (0, T0_RTC + 5));
    let name = a.role.prefs().node_name;
    let mut want = meshcore::txt::c_str(&name).to_vec();
    want.extend_from_slice(b": to all");
    assert_eq!(cm.text, &want[..]);

    // Unsupported type, missing channel.
    f[1] = 1;
    assert_eq!(a.one(&f), [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]);
    f[1] = 0;
    f[2] = 9;
    assert_eq!(a.one(&f), [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]);
}

#[test]
fn channel_message_frame_lengths_follow_1_19() {
    let (mut a, _b) = pair();
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&(T0_RTC + 5).to_le_bytes());
    // Seven bytes: an empty text is sent and answered OK.
    assert_eq!(f.len(), 7);
    assert_eq!(a.one(&f), [RESP_CODE_OK]);
    let tx = transmitted(&mut a, 2000);
    assert!(!tx.is_empty(), "the empty channel text went out");
    // Under seven: not this command at all.
    assert_eq!(a.one(&f[..6]), [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]);
    assert_eq!(a.one(&f[..1]), [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]);
    // A missing channel answers NOT_FOUND, as a failed send does.
    f[2] = 9;
    assert_eq!(a.one(&f), [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]);
}

#[test]
fn remote_cli_from_permitted_contact_runs_and_replies() {
    let (mut a, mut b) = pair();
    // B lets A run CLI commands (flag 0x10).
    let r = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
    let mut upd = r.clone();
    upd[0] = CMD_ADD_UPDATE_CONTACT;
    upd[34] = 0x10;
    assert_eq!(b.one(&upd), [RESP_CODE_OK]);

    let r = a.one(&send_txt(&b.pub_key(), 3, 0, b"ver"));
    assert_eq!(SentFrame::decode(&r).expect("sent").tag, 0);
    run(&mut a, &mut b, 4000);
    a.drain();
    let m = a.one(&[CMD_SYNC_NEXT_MESSAGE]);
    let cm = ContactMsg::decode(&m).expect("cli reply");
    assert_eq!(cm.txt_type, 1);
    assert!(cm.data.starts_with(b"v1.18.2-zephcore"), "{:?}", cm.data);

    // A command outside upstream's companion set is refused remotely.
    a.one(&send_txt(&b.pub_key(), 3, 0, b"erase"));
    run(&mut a, &mut b, 4000);
    a.drain();
    let m = a.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(
        ContactMsg::decode(&m).expect("cli reply").data,
        b"Unknown command"
    );
}

#[test]
fn remote_cli_without_permission_is_queued_for_the_app() {
    let (mut a, mut b) = pair();
    a.one(&send_txt(&b.pub_key(), 3, 0, b"reboot"));
    run(&mut a, &mut b, 3000);
    b.drain();
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    let cm = ContactMsg::decode(&m).expect("queued");
    assert_eq!((cm.txt_type, cm.data), (3, &b"reboot"[..]));
}

#[test]
fn status_request_round_trip_gives_binary_push_for_unknown_response() {
    // A companion does not answer status requests: no reply, but the SENT frame is right.
    let (mut a, b) = pair();
    let r = a.one(&key_cmd(CMD_SEND_STATUS_REQ, &b.pub_key()));
    assert_eq!(r[0], RESP_CODE_SENT);
    assert_eq!(
        a.one(&key_cmd(CMD_SEND_STATUS_REQ, &some_key(9))),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
}

/// A RESPONSE from `b` to `a`, as `b`'s role would send it over a zero-hop direct path.
fn response_from(b: &Node, a: &Node, data: &[u8]) -> Vec<u8> {
    let secret = b
        .role
        .mesh
        .self_id()
        .shared_secret(&a.pub_key())
        .expect("curve key");
    let mut payload = vec![a.pub_key()[0], b.pub_key()[0]];
    let mut ct = [0u8; 200];
    let n = encrypt_then_mac(secret.as_bytes(), &mut ct, data);
    payload.extend_from_slice(&ct[..n]);
    let mut p = Packet::new();
    p.header = ROUTE_TYPE_DIRECT | (PAYLOAD_TYPE_RESPONSE << PH_TYPE_SHIFT);
    p.payload[..payload.len()].copy_from_slice(&payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

#[test]
fn long_status_and_telemetry_responses_fill_the_app_frame() {
    for (command, push) in [
        (CMD_SEND_STATUS_REQ, PUSH_CODE_STATUS_RESPONSE),
        (CMD_SEND_TELEMETRY_REQ, PUSH_CODE_TELEMETRY_RESPONSE),
    ] {
        let (mut a, b) = pair();
        let mut req = vec![command];
        if command == CMD_SEND_TELEMETRY_REQ {
            req.extend_from_slice(&[0, 0, 0]);
        }
        req.extend_from_slice(&b.pub_key());
        let tag = SentFrame::decode(&a.one(&req)).expect("sent").tag;
        let body: Vec<u8> = (0..172u8).collect();
        let mut data = tag.to_le_bytes().to_vec();
        data.extend_from_slice(&body);
        let frame = response_from(&b, &a, &data);
        a.radio().push_rx(&frame, 32, -60);
        let mut got = Vec::new();
        for _ in 0..200 {
            a.t += 10;
            a.step();
            got.extend(a.drain());
        }
        let r = got
            .iter()
            .find(|f| f[0] == push)
            .unwrap_or_else(|| panic!("no push {push:02x} in {got:02x?}"));
        assert_eq!(r.len(), MAX_FRAME_SIZE);
        assert_eq!(&r[2..8], &b.pub_key()[..6]);
        assert_eq!(&r[8..], &body[..MAX_FRAME_SIZE - 8]);
    }
}

#[test]
fn telemetry_request_is_answered_per_permissions() {
    let (mut a, mut b) = pair();
    b.role.h().prefs.telemetry_mode_base = 2;
    let mut f = vec![CMD_SEND_TELEMETRY_REQ, 0, 0, 0];
    f.extend_from_slice(&b.pub_key());
    let r = a.one(&f);
    let tag = SentFrame::decode(&r).expect("sent").tag;
    run(&mut a, &mut b, 4000);
    let got = a.drain();
    let t = got
        .iter()
        .find(|f| f[0] == PUSH_CODE_TELEMETRY_RESPONSE)
        .unwrap_or_else(|| panic!("no telemetry in {got:02x?} (tag {tag:08x})"));
    assert_eq!(&t[2..8], &b.pub_key()[..6]);
    // Battery 4000 mV on channel 1 (LPP voltage), then 25 °C.
    assert_eq!(&t[8..12], &[1, 116, 0x01, 0x90]);

    // Self telemetry.
    let r = a.one(&[CMD_SEND_TELEMETRY_REQ, 0, 0, 0]);
    assert_eq!(r[0], PUSH_CODE_TELEMETRY_RESPONSE);
    assert_eq!(&r[2..8], &a.pub_key()[..6]);
}

#[test]
fn path_discovery_returns_both_paths() {
    let (mut a, mut b) = pair();
    let mut f = vec![CMD_SEND_PATH_DISCOVERY_REQ, 0];
    f.extend_from_slice(&b.pub_key());
    // Discovery answers only with the base telemetry permission.
    b.role.h().prefs.telemetry_mode_base = 2;
    let s = SentFrame::decode(&a.one(&f)).expect("sent");
    assert_eq!(s.is_flood, 1);
    run(&mut a, &mut b, 4000);
    let got = a.drain();
    let p = got
        .iter()
        .find(|f| f[0] == PUSH_CODE_PATH_DISCOVERY_RESPONSE)
        .unwrap_or_else(|| panic!("no discovery in {got:02x?}"));
    let d = PathDiscoveryResponse::decode(p).expect("decode");
    assert_eq!(d.pub_key_prefix, b.pub_key()[..6]);
}

// ---- export / import ---------------------------------------------------------------------------

#[test]
fn export_self_and_import_on_another_node() {
    let mut a = Node::new(11);
    let mut b = Node::new(12);
    let r = a.one(&[CMD_EXPORT_CONTACT]);
    assert_eq!(r[0], RESP_CODE_EXPORT_CONTACT);
    let mut f = vec![CMD_IMPORT_CONTACT];
    f.extend_from_slice(&r[1..]);
    // Processed at once (as if received): the app hears of the new contact.
    let mut adv = vec![PUSH_CODE_ADVERT];
    adv.extend_from_slice(&a.pub_key());
    assert_eq!(b.cmd(&f), [vec![RESP_CODE_OK], adv]);
    let c = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
    assert_eq!(c[0], RESP_CODE_CONTACT);
    // A second import of the same advert is a replay: no change, but the command is OK.
    assert_eq!(b.one(&f), [RESP_CODE_OK]);
    // Short and non-advert blobs.
    assert_eq!(b.one(&f[..98]), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    let mut bad = f.clone();
    bad[1] = 0x00; // REQ, not ADVERT
    assert_eq!(b.one(&bad), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
}

#[test]
fn export_and_share_heard_contact() {
    let (mut a, b) = pair();
    let r = a.one(&key_cmd(CMD_EXPORT_CONTACT, &b.pub_key()));
    assert_eq!(r[0], RESP_CODE_EXPORT_CONTACT);
    let mut p = meshcore::packet::Packet::new();
    p.read_from(&r[1..]).expect("advert packet");
    assert_eq!(&p.payload[..32], &b.pub_key());
    assert_eq!(
        a.one(&key_cmd(CMD_SHARE_CONTACT, &b.pub_key())),
        [RESP_CODE_OK]
    );
    assert_eq!(
        a.one(&key_cmd(CMD_EXPORT_CONTACT, &some_key(5))),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    // Known but never heard: no stored advert.
    a.one(&contact_bytes(some_key(6), b"z", None));
    assert_eq!(
        a.one(&key_cmd(CMD_EXPORT_CONTACT, &some_key(6))),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
}

/// The stored record of `key` in the node's `adv_blobs` file, if any.
fn stored_blob(store: &Store, key: &[u8; 32]) -> Option<super::blobs::BlobRec> {
    use super::blobs::{BLOB_REC_SIZE, BlobRec};
    let file = store.get("/adv_blobs")?;
    file.as_chunks::<BLOB_REC_SIZE>()
        .0
        .iter()
        .map(BlobRec::from_bytes)
        .find(|r| r.key == key[..7] && r.len != 0)
}

/// The advert of a contact heard before a reboot is still there afterwards, so
/// share and export keep working (the all-RAM version answered `ERR_BAD_STATE` and
/// `ERR_NOT_FOUND`).
#[test]
fn share_and_export_work_after_a_reboot() {
    big_stack(share_and_export_after_reboot_scenario);
}

fn share_and_export_after_reboot_scenario() {
    let (mut a, b) = pair();
    let before = a.one(&key_cmd(CMD_EXPORT_CONTACT, &b.pub_key()));
    assert_eq!(before[0], RESP_CODE_EXPORT_CONTACT);
    // The file is ZephCore's: 20 slots of 180 bytes, the heard advert stamped at its arrival.
    assert_eq!(a.store.get("/adv_blobs").map(<[u8]>::len), Some(20 * 180));
    // The advert is held in RAM until the halt (or the 15 minutes) writes it; the export above
    // already saw it.
    assert!(stored_blob(&a.store, &b.pub_key()).is_none());
    block_on(a.role.flush_pending(&mut a.store)).expect("flush before the reboot");
    let rec = stored_blob(&a.store, &b.pub_key()).expect("stored");
    assert_eq!(rec.timestamp, T0_RTC);
    assert_eq!(&rec.data[..usize::from(rec.len)], &before[1..]);
    block_on(a.role.save(SaveMask::CONTACTS, &mut a.store)).expect("save contacts");

    let Node { store, .. } = *a;
    let (mut a, rep) = Node::boot_on(77, store, 0);
    assert_eq!(rep.identity, IdentitySource::Loaded);
    a.rig.link.connect();
    a.step();
    a.one(&[CMD_DEVICE_QUERY, 3]);
    a.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
    assert_eq!(a.one(&key_cmd(CMD_EXPORT_CONTACT, &b.pub_key())), before);
    assert_eq!(
        a.one(&key_cmd(CMD_SHARE_CONTACT, &b.pub_key())),
        [RESP_CODE_OK]
    );
    a.t += 10;
    a.step();
    let sent = a.radio().tx_log.pop_front().expect("shared advert on air");
    let mut p = meshcore::packet::Packet::new();
    p.read_from(&sent).expect("packet");
    assert_eq!(p.payload_type(), meshcore::consts::PAYLOAD_TYPE_ADVERT);
    assert_eq!(&p.payload[..32], &b.pub_key());
    // A contact never heard (no stored advert) is still the old answers.
    a.one(&contact_bytes(some_key(6), b"z", None));
    assert_eq!(
        a.one(&key_cmd(CMD_EXPORT_CONTACT, &some_key(6))),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
    assert_eq!(
        a.one(&key_cmd(CMD_SHARE_CONTACT, &some_key(6))),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
}

/// The command waits for the driver's read, holds back later commands, and gives up after 3 s
/// when no read comes.
#[test]
fn export_waits_for_the_blob_read_and_times_out_without_one() {
    use crate::effects::BlobKey;
    let (mut a, b) = pair();
    a.drain();
    let k = BlobKey(b.pub_key()[..7].try_into().expect("7 bytes"));
    let event = |a: &mut Node, f: Option<&[u8]>| {
        if let Some(f) = f {
            assert!(a.rig.link.push_rx(f));
        }
        a.rig.clock.set(a.t);
        let mut sys = a.rig.sys();
        let fx = a.role.on_event(MeshEvent::LINK_RX, &mut sys);
        (fx, a.drain())
    };

    let (fx, got) = event(&mut a, Some(&key_cmd(CMD_EXPORT_CONTACT, &b.pub_key())));
    assert_eq!(fx.blob_read, Some(k));
    assert!(got.is_empty(), "no reply before the read");
    // A command behind it waits (replies stay in order).
    let (fx, got) = event(&mut a, Some(&[CMD_GET_BATT_AND_STORAGE]));
    assert_eq!(fx.blob_read, None);
    assert!(got.is_empty());
    assert!(
        a.role
            .next_deadline(a.t)
            .is_some_and(|d| d.wrapping_sub(a.t) <= 3000)
    );

    block_on(a.role.load_blob(k, &mut a.store)).expect("read");
    assert_eq!(a.role.next_deadline(a.t), Some(a.t), "due at once");
    let (_, got) = event(&mut a, None);
    assert_eq!(got.len(), 2);
    assert_eq!(got[0][0], RESP_CODE_EXPORT_CONTACT);
    assert_eq!(got[1][0], RESP_CODE_BATT_AND_STORAGE);

    // No read (the driver dropped the request): ERR_BAD_STATE after 3 s, not before.
    let (_, got) = event(&mut a, Some(&key_cmd(CMD_EXPORT_CONTACT, &b.pub_key())));
    assert!(got.is_empty());
    a.t += 2999;
    assert!(event(&mut a, None).1.is_empty());
    a.t += 1;
    assert_eq!(event(&mut a, None).1, [[RESP_CODE_ERR, ERR_CODE_BAD_STATE]]);
    // A read that arrives late is ignored and the next command works.
    block_on(a.role.load_blob(k, &mut a.store)).expect("read");
    assert_eq!(
        a.one(&key_cmd(CMD_EXPORT_CONTACT, &b.pub_key()))[0],
        RESP_CODE_EXPORT_CONTACT
    );
}

/// A failed slot write is reported on `SaveMask::BLOBS` and the put is dropped.
#[test]
fn blob_write_failure_is_reported_and_the_put_dropped() {
    let mut n = Node::new(81);
    let key = some_key(9);
    assert!(n.role.h().blobs.push(&key, &[7; 120], 5, 0));
    n.store.fail_writes = 1;
    let e = block_on(n.role.save(SaveMask::BLOBS, &mut n.store)).expect_err("fails");
    assert_eq!((e.failed, e.error), (SaveMask::BLOBS, StoreError::Io));
    assert!(!n.role.h().blobs.has_queued());
    assert_eq!(block_on(n.role.save(SaveMask::BLOBS, &mut n.store)), Ok(()));
    assert!(stored_blob(&n.store, &key).is_none());
}

/// The slots of `adv_blobs` holding a record, as keys' first bytes.
fn stored_keys(store: &Store) -> Vec<u8> {
    use super::blobs::{BLOB_REC_SIZE, BlobRec};
    store.get("/adv_blobs").map_or_else(Vec::new, |f| {
        f.as_chunks::<BLOB_REC_SIZE>()
            .0
            .iter()
            .map(BlobRec::from_bytes)
            .filter(|r| r.len != 0)
            .map(|r| r.key[0])
            .collect()
    })
}

/// A put the way the advert hook makes it: a 120-byte packet of `tag`, key `[tag; 7]`.
fn put_advert(n: &mut Node, tag: u8) {
    let ms = n.t;
    assert!(
        n.role
            .h()
            .blobs
            .push(&[tag; 32], &[tag; 120], 1000 + u32::from(tag), ms)
    );
}

/// One step at `t` ms; the blob save the driver would do for it.
fn step_blobs_at(n: &mut Node, t: u32) -> Effects {
    n.t = t;
    n.step()
}

/// Saved adverts reach the file in one write, [`BLOB_FLUSH_MS`] after the first of them and not
/// before, however many came meanwhile.
#[test]
fn adverts_are_written_in_one_batch_at_the_flush_time() {
    use super::blobs::BLOB_FLUSH_MS;
    let mut n = Node::new(90);
    n.t = 10_000;
    for tag in 1..=3 {
        put_advert(&mut n, tag);
        step_blobs_at(&mut n, 10_000 + u32::from(tag) * 1000);
    }
    let writes = n.store.writes;
    assert!(stored_keys(&n.store).is_empty(), "in RAM, not in the file");
    // The time runs from the first put (t = 10 s).
    assert_eq!(n.role.h().blobs.deadline(), Some(10_000 + BLOB_FLUSH_MS));
    let fx = step_blobs_at(&mut n, 10_000 + BLOB_FLUSH_MS - 1);
    assert!(!fx.save.contains(SaveMask::BLOBS));
    assert!(stored_keys(&n.store).is_empty());
    let fx = step_blobs_at(&mut n, 10_000 + BLOB_FLUSH_MS);
    assert!(fx.save.contains(SaveMask::BLOBS));
    assert_eq!(stored_keys(&n.store), [1, 2, 3]);
    assert_eq!(n.store.writes, writes + 1, "one write for the three");
    // Idle afterwards: nothing is scheduled and nothing is written again.
    assert_eq!(n.role.h().blobs.deadline(), None);
    let fx = step_blobs_at(&mut n, 10_000 + 3 * BLOB_FLUSH_MS);
    assert!(!fx.save.contains(SaveMask::BLOBS));
    assert_eq!(n.store.writes, writes + 1);
    // The next put starts the next interval.
    put_advert(&mut n, 4);
    step_blobs_at(&mut n, 10_000 + 3 * BLOB_FLUSH_MS + 1);
    assert_eq!(stored_keys(&n.store), [1, 2, 3]);
    assert_eq!(
        n.role.h().blobs.deadline(),
        Some(10_000 + 3 * BLOB_FLUSH_MS + BLOB_FLUSH_MS)
    );
}

/// A reboot command writes the saved adverts with the other lazy writes, at once.
#[test]
fn the_reboot_command_flushes_the_saved_adverts() {
    let mut n = Node::new(91);
    put_advert(&mut n, 1);
    put_advert(&mut n, 2);
    n.step();
    assert!(stored_keys(&n.store).is_empty());
    assert_eq!(
        n.one(&[CMD_REBOOT, b'r', b'e', b'b', b'o', b'o', b't']),
        [RESP_CODE_OK]
    );
    assert_eq!(stored_keys(&n.store), [1, 2]);
    assert!(!n.role.h().blobs.is_pending());
}

/// Any halt flushes: a role-asked power-off (here the low battery) and, through
/// `flush_pending`, one the platform asked for. A node with nothing held back writes nothing.
#[test]
fn power_off_and_the_platform_hook_flush_the_saved_adverts() {
    let mut n = Node::new(92);
    put_advert(&mut n, 1);
    n.step();
    n.rig.board.battery_mv = Some(3100);
    n.rig.board.external_powered = Some(false);
    let fx = low_battery_steps(&mut n, 30_000, 3);
    assert!(fx[2].low_battery);
    assert!(fx[2].save.contains(SaveMask::BLOBS));
    // `Node::event` performs the BLOBS save of each step.
    assert_eq!(stored_keys(&n.store), [1]);

    let mut n = Node::new(93);
    put_advert(&mut n, 7);
    n.step();
    assert!(stored_keys(&n.store).is_empty());
    block_on(n.role.flush_pending(&mut n.store)).expect("flush");
    assert_eq!(stored_keys(&n.store), [7]);
    let writes = n.store.writes;
    block_on(n.role.flush_pending(&mut n.store)).expect("nothing to flush");
    assert_eq!(n.store.writes, writes);
}

/// A factory reset drops the saved adverts: nothing is written to the volume that is about to
/// be erased, and nothing puts the file back before the halt.
#[test]
fn a_factory_reset_drops_the_saved_adverts() {
    let mut n = Node::new(94);
    put_advert(&mut n, 1);
    n.step();
    put_advert(&mut n, 2); // still queued
    let writes = n.store.writes;
    let reply = n.cmd(&[CMD_FACTORY_RESET, b'r', b'e', b's', b'e', b't']);
    assert_eq!(reply, [[RESP_CODE_OK]]);
    assert!(!n.role.h().blobs.is_pending());
    assert!(stored_keys(&n.store).is_empty());
    assert_eq!(n.store.writes, writes, "no write on the way to the erase");
}

/// A failed write keeps the records and tries again after a backoff, once, not on every step;
/// then it lands.
#[test]
fn a_failed_batch_write_is_retried_after_a_backoff() {
    use super::blobs::BLOB_FLUSH_MS;
    use super::handler::CONTACTS_RETRY_MS;
    let mut n = Node::new(95);
    put_advert(&mut n, 1);
    put_advert(&mut n, 2);
    let due = n.t + BLOB_FLUSH_MS;
    step_blobs_at(&mut n, 1000);
    n.store.fail_writes = 1;
    n.t = due;
    n.rig.clock.set(n.t);
    let fx = {
        let mut sys = n.rig.sys();
        n.role.on_event(MeshEvent::TIMER, &mut sys)
    };
    assert!(fx.save.contains(SaveMask::BLOBS));
    let e = block_on(n.role.save(SaveMask::BLOBS, &mut n.store)).expect_err("write fails");
    assert_eq!((e.failed, e.error), (SaveMask::BLOBS, StoreError::Io));
    assert!(n.role.h().blobs.is_pending(), "records kept");
    assert!(stored_keys(&n.store).is_empty());
    // The role wants one step to schedule the retry; that step does not write.
    assert_eq!(n.role.next_deadline(n.t), Some(n.t));
    let fx = n.step();
    assert!(!fx.save.contains(SaveMask::BLOBS));
    assert_eq!(n.role.h().blobs.deadline(), Some(n.t + CONTACTS_RETRY_MS));
    // Steps meanwhile (a hot loop would write on each) do nothing.
    for k in 1..10 {
        let fx = step_blobs_at(&mut n, due + k * 5_000);
        assert!(!fx.save.contains(SaveMask::BLOBS), "step {k}");
    }
    assert!(stored_keys(&n.store).is_empty());
    let fx = step_blobs_at(&mut n, due + CONTACTS_RETRY_MS);
    assert!(fx.save.contains(SaveMask::BLOBS));
    assert_eq!(stored_keys(&n.store), [1, 2]);
    assert!(!n.role.h().blobs.is_pending());
}

#[test]
fn private_key_export_import() {
    let mut a = Node::new(13);
    let r = a.one(&[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!((r[0], r.len()), (RESP_CODE_PRIVATE_KEY, 65));
    let id = LocalIdentity::import(&r[1..]).expect("key");
    assert_eq!(id.identity().pub_key, a.pub_key());

    let other = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(77)));
    let mut f = vec![CMD_IMPORT_PRIVATE_KEY];
    f.extend_from_slice(&other.export()[..64]);
    assert_eq!(a.cmd(&f), [vec![RESP_CODE_OK]]);
    assert_eq!(a.pub_key(), other.identity().pub_key);
    // The new key is staged for the identity file.
    let mut sys = a.rig.sys();
    let fx = a.role.on_event(MeshEvent::NONE, &mut sys);
    assert!(fx.save.is_empty());
    block_on(a.role.save(SaveMask::IDENTITY, &mut a.store)).expect("save");
    assert_eq!(
        &a.store.get("/_main.id").expect("identity")[..32],
        &other.identity().pub_key
    );

    // A key that fails validation, and a short frame.
    let mut bad = vec![CMD_IMPORT_PRIVATE_KEY];
    bad.extend_from_slice(&[0u8; 64]);
    assert_eq!(a.one(&bad), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!(a.one(&bad[..40]), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!(a.pub_key(), other.identity().pub_key);
}

/// The card's store belongs to one identity, so its task has to hear of another one.
#[test]
fn another_identity_is_noticed_and_the_same_one_again_is_not() {
    use crate::ui_tap::UiRole;
    let mut n = Node::new(13);
    let own = n.one(&[CMD_EXPORT_PRIVATE_KEY])[1..].to_vec();
    let root = n.role.sd_root_key();
    assert_eq!(n.role.sd_identity_gen(), 0);
    let import = |n: &mut Node, key: &[u8]| {
        let mut f = vec![CMD_IMPORT_PRIVATE_KEY];
        f.extend_from_slice(key);
        assert_eq!(n.cmd(&f), [vec![RESP_CODE_OK]]);
    };
    import(&mut n, &own);
    assert_eq!(n.role.sd_identity_gen(), 0, "the same key");
    let other = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(77)));
    import(&mut n, &other.export()[..64]);
    assert_eq!(n.role.sd_identity_gen(), 1);
    assert_ne!(n.role.sd_root_key()[..], root[..]);
    // And in the CLI.
    let mut f = b"\x42set prv.key ".to_vec();
    for b in &own {
        f.extend_from_slice(std::format!("{b:02x}").as_bytes());
    }
    n.one(&f);
    assert_eq!(n.role.sd_identity_gen(), 2);
    assert_eq!(n.role.sd_root_key()[..], root[..]);
}

// ---- sign --------------------------------------------------------------------------------------

#[test]
fn sign_flow() {
    let mut n = Node::new(14);
    assert_eq!(
        n.one(&[CMD_SIGN_FINISH]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
    assert_eq!(
        n.one(&[CMD_SIGN_DATA, 1]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
    let r = n.one(&[CMD_SIGN_START]);
    assert_eq!(r, [RESP_CODE_SIGN_START, 0, 0x00, 0x20, 0, 0]);
    assert_eq!(
        n.one(&[CMD_SIGN_FINISH]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
    assert_eq!(n.one(&[CMD_SIGN_DATA, b'a', b'b']), [RESP_CODE_OK]);
    assert_eq!(n.one(&[CMD_SIGN_DATA, b'c']), [RESP_CODE_OK]);
    let r = n.one(&[CMD_SIGN_FINISH]);
    assert_eq!((r[0], r.len()), (RESP_CODE_SIGNATURE, 65));
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&r[1..]);
    assert!(n.role.identity().verify(&sig, b"abc"));
    // Finished: the state is gone.
    assert_eq!(
        n.one(&[CMD_SIGN_FINISH]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );

    // Overflow.
    n.one(&[CMD_SIGN_START]);
    let chunk = [CMD_SIGN_DATA; 170];
    for _ in 0..(MAX_SIGN_DATA_LEN / 169) {
        assert_eq!(n.one(&chunk), [RESP_CODE_OK]);
    }
    assert_eq!(n.one(&chunk), [RESP_CODE_ERR, ERR_CODE_TABLE_FULL]);

    // A disconnect drops the session.
    n.rig.link.disconnect();
    n.step();
    n.rig.link.connect();
    n.step();
    assert_eq!(
        n.one(&[CMD_SIGN_FINISH]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
}

/// Sends `chunks` in one signing session and returns the reply to `CMD_SIGN_FINISH`.
fn sign_chunks(n: &mut Node, chunks: &[&[u8]]) -> Vec<u8> {
    assert_eq!(n.one(&[CMD_SIGN_START])[0], RESP_CODE_SIGN_START);
    for chunk in chunks {
        let frame = [&[CMD_SIGN_DATA][..], chunk].concat();
        assert_eq!(n.one(&frame), [RESP_CODE_OK]);
    }
    n.one(&[CMD_SIGN_FINISH])
}

#[test]
fn sign_refuses_the_reserved_prefix_and_clears_the_buffer() {
    let mut n = Node::new(14);
    let refused: [&[&[u8]]; 4] = [
        &[b"embermesh-fleet/"],
        &[b"embermesh-fleet/change 1"],
        &[b"ember", b"mesh-fle", b"et/", b"data"],
        &[b"e", b"mbermesh-fleet/"],
    ];
    for chunks in refused {
        assert_eq!(
            sign_chunks(&mut n, chunks),
            [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG],
            "{chunks:?}"
        );
        assert!(!n.role.sign.active);
        assert_eq!(n.role.sign.len, 0);
        assert!(n.role.sign.buf.iter().all(|&b| b == 0));
        // As after a completed signature.
        assert_eq!(
            n.one(&[CMD_SIGN_FINISH]),
            [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
        );
        assert_eq!(
            n.one(&[CMD_SIGN_DATA, 1]),
            [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
        );
    }
}

#[test]
fn sign_takes_near_misses_of_the_reserved_prefix() {
    let mut n = Node::new(14);
    let signed: [&[u8]; 4] = [
        b"embermesh-fleet",
        b"xembermesh-fleet/",
        b"EMBERMESH-FLEET/data",
        b"normal data",
    ];
    for msg in signed {
        let r = sign_chunks(&mut n, &[msg]);
        assert_eq!(r[0], RESP_CODE_SIGNATURE, "{msg:?}");
        assert_eq!(r[1..], n.role.mesh.self_id().sign(msg));
    }
}

// ---- settings ----------------------------------------------------------------------------------

/// An LR1110 has no 7.8 kHz: the app gets the illegal-argument error and nothing changes. An
/// SX126x takes it.
#[test]
fn set_radio_params_refuses_7_8_khz_on_an_lr1110() {
    let mut f = vec![CMD_SET_RADIO_PARAMS];
    f.extend_from_slice(&915_000u32.to_le_bytes());
    f.extend_from_slice(&7_800u32.to_le_bytes());
    f.extend_from_slice(&[8, 5]);
    assert_eq!(Node::new(15).one(&f), [RESP_CODE_OK]);

    let build = BuildDefaults {
        radio_kind: crate::prefs::RadioKind::Lr1110,
        ..BuildDefaults::default()
    };
    let (mut n, _) = Node::boot_with(16, configured_store(), 0, &cfg_with(build));
    n.rig.link.connect();
    n.step();
    let before = (n.role.prefs().freq, n.role.prefs().bw);
    let modem = n.rig.radio.modem_cfg;
    assert_eq!(n.one(&f), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!((n.role.prefs().freq, n.role.prefs().bw), before);
    assert_eq!(n.rig.radio.modem_cfg, modem);
    f[5..9].copy_from_slice(&10_400u32.to_le_bytes());
    assert_eq!(n.one(&f), [RESP_CODE_OK]);
}

#[test]
fn set_radio_params_refuses_a_frequency_the_radio_lacks() {
    let lr2021 = BuildDefaults {
        radio_kind: crate::prefs::RadioKind::Lr2021,
        ..BuildDefaults::default()
    };
    for (build, khz, ok) in [
        (BuildDefaults::default(), 960_000, true),
        (BuildDefaults::default(), 1_000_000, false),
        (BuildDefaults::default(), 2_400_000, false),
        (lr2021, 1_000_000, false),
        (lr2021, 2_400_000, true),
    ] {
        let (mut n, _) = Node::boot_with(16, configured_store(), 0, &cfg_with(build));
        n.rig.link.connect();
        n.step();
        let before = (n.role.prefs().freq, n.rig.radio.modem_cfg);
        let mut f = vec![CMD_SET_RADIO_PARAMS];
        f.extend_from_slice(&u32::to_le_bytes(khz));
        f.extend_from_slice(&62_500u32.to_le_bytes());
        f.extend_from_slice(&[8, 5]);
        if ok {
            assert_eq!(n.one(&f), [RESP_CODE_OK], "{khz}");
        } else {
            assert_eq!(n.one(&f), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG], "{khz}");
            assert_eq!((n.role.prefs().freq, n.rig.radio.modem_cfg), before);
        }
    }
}

#[test]
fn radio_and_tuning_settings() {
    let mut n = Node::new(15);
    let mut f = vec![CMD_SET_RADIO_PARAMS];
    f.extend_from_slice(&869_525u32.to_le_bytes());
    f.extend_from_slice(&250_000u32.to_le_bytes());
    f.extend_from_slice(&[11, 5]);
    assert_eq!(n.one(&f), [RESP_CODE_OK]);
    let m = n.rig.radio.modem_cfg.expect("applied");
    assert_eq!((m.freq_mhz, m.bw_khz, m.sf, m.cr), (869.525, 250.0, 11, 5));
    // Repeat on a non-off-grid frequency, bad SF, short.
    f.push(1);
    assert_eq!(n.one(&f), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    f.pop();
    f[9] = 13;
    assert_eq!(n.one(&f), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!(n.one(&f[..10]), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);

    assert_eq!(n.one(&[CMD_SET_RADIO_TX_POWER, 10]), [RESP_CODE_OK]);
    assert_eq!(n.rig.radio.tx_dbm, Some(10));
    assert_eq!(
        n.one(&[CMD_SET_RADIO_TX_POWER, 23]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_SET_RADIO_TX_POWER, (-10i8) as u8]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );

    let mut t = vec![CMD_SET_TUNING_PARAMS];
    t.extend_from_slice(&1500u32.to_le_bytes());
    t.extend_from_slice(&2000u32.to_le_bytes());
    assert_eq!(n.one(&t), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_GET_TUNING_PARAMS]),
        [RESP_CODE_TUNING_PARAMS, 0xDC, 0x05, 0, 0, 0xD0, 0x07, 0, 0]
    );

    assert_eq!(
        n.one(&[CMD_SET_OTHER_PARAMS, 1, 0x26, 2, 1]),
        [RESP_CODE_OK]
    );
    let p = n.role.prefs();
    assert_eq!(
        (
            p.manual_add_contacts,
            p.telemetry_mode_base,
            p.telemetry_mode_loc,
            p.telemetry_mode_env,
            p.advert_loc_policy,
            p.multi_acks
        ),
        (1, 2, 1, 2, 2, 1)
    );

    assert_eq!(n.one(&[CMD_SET_AUTOADD_CONFIG, 0x1F, 99]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_GET_AUTOADD_CONFIG]),
        [RESP_CODE_AUTOADD_CONFIG, 0x1F, 64]
    );
    assert_eq!(n.one(&[CMD_SET_PATH_HASH_MODE, 0, 2]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_SET_PATH_HASH_MODE, 0, 3]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );

    let mut pin = vec![CMD_SET_DEVICE_PIN];
    pin.extend_from_slice(&654_321u32.to_le_bytes());
    #[cfg(not(feature = "handheld-pin"))]
    {
        assert_eq!(n.one(&pin), [RESP_CODE_OK]);
        pin[1..5].copy_from_slice(&99_999u32.to_le_bytes());
        assert_eq!(n.one(&pin), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
        let d = DeviceInfo::decode(&n.one(&[CMD_DEVICE_QUERY, 3])).expect("info");
        assert_eq!((d.ble_pin, d.path_hash_mode), (654_321, 2));
    }
    #[cfg(feature = "handheld-pin")]
    {
        assert_eq!(n.one(&pin), [RESP_CODE_DISABLED]);
        let d = DeviceInfo::decode(&n.one(&[CMD_DEVICE_QUERY, 3])).expect("info");
        assert_eq!((d.ble_pin, d.path_hash_mode), (0, 2));
        assert_eq!(n.role.prefs().ble_pin, 0);
    }

    let mut ll = vec![CMD_SET_ADVERT_LATLON];
    ll.extend_from_slice(&45_000_000i32.to_le_bytes());
    ll.extend_from_slice(&(-120_000_000i32).to_le_bytes());
    assert_eq!(n.one(&ll), [RESP_CODE_OK]);
    ll[1..5].copy_from_slice(&91_000_000i32.to_le_bytes());
    assert_eq!(n.one(&ll), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);

    assert_eq!(
        n.one(&[CMD_SET_ADVERT_NAME, b'Z', b'e', b'd']),
        [RESP_CODE_OK]
    );
    assert_eq!(meshcore::txt::c_str(&n.role.prefs().node_name), b"Zed");
}

#[test]
fn the_app_may_set_an_earlier_time_but_not_one_before_the_build_day() {
    let mut cfg = cfg();
    cfg.build_epoch = T0_RTC - 1_000;
    let (mut n, _) = Node::boot_with(17, configured_store(), 0, &cfg);
    n.rig.link.connect();
    n.step();
    let set = |n: &mut Node, t: u32| {
        let mut f = vec![CMD_SET_DEVICE_TIME];
        f.extend_from_slice(&t.to_le_bytes());
        n.one(&f)
    };
    // Later: a step. Earlier, from the build day on: accepted (the clock slews to it).
    assert_eq!(set(&mut n, T0_RTC + 500), [RESP_CODE_OK]);
    assert_eq!(n.rig.rtc.0, T0_RTC + 500);
    assert_eq!(set(&mut n, T0_RTC - 1_000), [RESP_CODE_OK]);
    assert_eq!(n.rig.rtc.0, T0_RTC - 1_000);
    // Before the build day and not after the clock: refused, the clock untouched.
    assert_eq!(
        set(&mut n, T0_RTC - 1_001),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(n.rig.rtc.0, T0_RTC - 1_000);
    // A time after the clock is never refused.
    assert_eq!(set(&mut n, T0_RTC - 999), [RESP_CODE_OK]);
}

#[test]
fn time_and_scope_and_custom_vars() {
    let mut n = Node::new(16);
    assert_eq!(
        n.one(&[CMD_GET_DEVICE_TIME]),
        [&[RESP_CODE_CURR_TIME][..], &T0_RTC.to_le_bytes()].concat()
    );
    let mut st = vec![CMD_SET_DEVICE_TIME];
    st.extend_from_slice(&(T0_RTC + 100).to_le_bytes());
    assert_eq!(n.one(&st), [RESP_CODE_OK]);
    assert_eq!(n.rig.rtc.0, T0_RTC + 100);
    // An earlier time is accepted (the clock slews to it; the test clock shows it at once),
    // as the build epoch here is 0.
    st[1..5].copy_from_slice(&(T0_RTC).to_le_bytes());
    assert_eq!(n.one(&st), [RESP_CODE_OK]);
    assert_eq!(n.rig.rtc.0, T0_RTC);

    assert_eq!(
        n.one(&[CMD_GET_DEFAULT_FLOOD_SCOPE]),
        [RESP_CODE_DEFAULT_FLOOD_SCOPE]
    );
    let mut sc = vec![CMD_SET_DEFAULT_FLOOD_SCOPE];
    let mut name = [0u8; 31];
    name[..4].copy_from_slice(b"#nyc");
    sc.extend_from_slice(&name);
    sc.extend_from_slice(&[7u8; 16]);
    assert_eq!(n.one(&sc), [RESP_CODE_OK]);
    let r = n.one(&[CMD_GET_DEFAULT_FLOOD_SCOPE]);
    assert_eq!(r.len(), 48);
    assert_eq!(&r[1..5], b"#nyc");
    sc[1] = 0;
    assert_eq!(n.one(&sc), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!(n.one(&[CMD_SET_DEFAULT_FLOOD_SCOPE]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_GET_DEFAULT_FLOOD_SCOPE]),
        [RESP_CODE_DEFAULT_FLOOD_SCOPE]
    );

    assert_eq!(n.one(&[CMD_SET_FLOOD_SCOPE_KEY, 1]), [RESP_CODE_OK]);
    assert_eq!(n.one(&[CMD_SET_FLOOD_SCOPE_KEY, 0]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_SET_FLOOD_SCOPE_KEY, 1, 0]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );

    assert_eq!(
        n.one(&[CMD_GET_CUSTOM_VARS]),
        b"\x15gps_interval:300,meshtimesync:0".to_vec()
    );
    assert_eq!(n.one(b"\x29meshtimesync:1"), [RESP_CODE_OK]);
    assert_eq!(
        n.one(b"\x29gps_interval:0"),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(n.one(b"\x29nothing"), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!(n.one(b"\x29foo:1"), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);

    let r = n.one(&[CMD_GET_ALLOWED_REPEAT_FREQ]);
    assert_eq!(r.len(), 1 + 3 * 8);
}

#[test]
fn channels_get_and_set() {
    let mut n = Node::new(17);
    let r = n.one(&[CMD_GET_CHANNEL, 0]);
    let c = ChannelInfo::decode(&r).expect("channel");
    assert_eq!(&c.name[..7], b"Public\0");
    assert_eq!(c.secret, super::PUBLIC_PSK);
    let r = n.one(&[CMD_GET_CHANNEL, 3]);
    assert_eq!(ChannelInfo::decode(&r).expect("empty slot").name, [0; 32]);
    assert_eq!(
        n.one(&[CMD_GET_CHANNEL, 4]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );

    let mut f = vec![CMD_SET_CHANNEL, 2];
    let mut name = [0u8; 32];
    name[..4].copy_from_slice(b"team");
    f.extend_from_slice(&name);
    f.extend_from_slice(&[9u8; 16]);
    assert_eq!(n.one(&f), [RESP_CODE_OK]);
    let c = ChannelInfo::decode(&n.one(&[CMD_GET_CHANNEL, 2])).expect("channel");
    assert_eq!((&c.name[..5], c.secret), (&b"team\0"[..], [9u8; 16]));
    let mut long = f.clone();
    long.extend_from_slice(&[0u8; 16]);
    assert_eq!(n.one(&long), [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]);
    assert_eq!(n.one(&f[..49]), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
}

#[test]
fn stats_frames() {
    let mut n = Node::new(18);
    assert_eq!(n.one(&[CMD_GET_STATS, 0]).len(), 11);
    assert_eq!(n.one(&[CMD_GET_STATS, 1]).len(), 14);
    assert_eq!(n.one(&[CMD_GET_STATS, 2]).len(), 30);
    assert_eq!(
        n.one(&[CMD_GET_STATS, 3]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_GET_STATS]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_GET_BATT_AND_STORAGE]),
        [
            RESP_CODE_BATT_AND_STORAGE,
            0xA0,
            0x0F,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0
        ]
    );
}

#[test]
fn run_cli_command_replies_locally() {
    let mut n = Node::new(19);
    let r = n.one(b"\x42ver");
    assert_eq!(r[0], RESP_CODE_CLI_REPLY);
    assert!(r[1..].starts_with(b"v1.18.2-zephcore"), "{:?}", &r[1..]);
    let r = n.one(b"\x42get role");
    assert_eq!(&r[1..], b"> companion");
    let r = n.one(b"\x42ab|get role");
    assert_eq!(&r[1..], b"ab|> companion");
    let r = n.one(b"\x42xyzzy");
    assert_eq!(r[0], RESP_CODE_CLI_REPLY);
    assert!(r.len() > 1);
    assert_eq!(
        n.one(&[CMD_RUN_CLI_COMMAND]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    // `set name` saves the prefs.
    n.drain();
    assert!(n.rig.link.push_rx(b"\x42set name Remy"));
    let fx = n.step();
    assert!(fx.save.contains(SaveMask::PREFS));
    assert_eq!(meshcore::txt::c_str(&n.role.prefs().node_name), b"Remy");
}

#[test]
fn console_line_runs_the_cli() {
    let mut n = Node::new(20);
    n.rig.console.push_input(b"get role\r");
    n.step();
    assert_eq!(
        n.rig.console.output_str(),
        "get role\r\n  -> > companion\r\n"
    );
}

#[test]
fn bootreason_reports_the_board_shutdown_reason() {
    let mut n = Node::new(23);
    n.rig.board.shutdown_reason = "Low Voltage";
    n.rig.console.push_input(b"get pwrmgt.bootreason\r");
    n.step();
    assert_eq!(
        n.rig.console.output_str(),
        "get pwrmgt.bootreason\r\n  -> > Reset: power-on; Shutdown: Low Voltage\r\n"
    );
}

#[test]
fn bootloader_ver_comes_from_the_board() {
    let mut n = Node::new(24);
    n.rig.console.push_input(b"get bootloader.ver\r");
    n.step();
    assert_eq!(
        n.rig.console.output_str(),
        "get bootloader.ver\r\n  -> > unknown\r\n"
    );
    n.rig.board.bootloader = Some("0.9.2-OTAFIX2.3-BP1.4");
    n.rig.console.push_input(b"get bootloader.ver\r");
    n.step();
    assert!(
        n.rig
            .console
            .output_str()
            .ends_with("get bootloader.ver\r\n  -> > 0.9.2-OTAFIX2.3-BP1.4\r\n")
    );
}

/// A companion with `CliCaps::companion_wifi` reads the station state from the board.
fn wifi_node(seed: u64) -> Box<Node> {
    let mut build = cfg();
    build.cli_caps.companion_wifi = true;
    let mut n = Node::boot_with(seed, configured_store(), 0, &build).0;
    n.rig.link.connect();
    n.step();
    n
}

#[test]
fn wifi_status_and_ip_come_from_the_board() {
    let mut n = wifi_node(24);
    assert_eq!(&n.one(b"\x42get wifi.status")[1..], b"> disconnected");
    assert_eq!(&n.one(b"\x42get wifi.ip")[1..], b"> (not connected)");
    n.rig.board.wifi_ip = Some([192, 168, 1, 9]);
    assert_eq!(&n.one(b"\x42get wifi.status")[1..], b"> connected");
    assert_eq!(&n.one(b"\x42get wifi.ip")[1..], b"> 192.168.1.9");
    n.rig.board.wifi_ip = Some([10, 0, 0, 255]);
    assert_eq!(&n.one(b"\x42get wifi.ip")[1..], b"> 10.0.0.255");
}

#[test]
fn wifi_commands_are_unknown_without_the_cap() {
    let mut n = Node::new(25);
    n.rig.board.wifi_ip = Some([192, 168, 1, 9]);
    let r = n.one(b"\x42get wifi.status");
    assert_ne!(&r[1..], b"> connected");
    assert_ne!(&r[1..], b"> disconnected");
}

#[test]
fn console_masks_the_wifi_password_echo_only() {
    let mut n = wifi_node(26);
    n.rig.console.push_input(b"set wifi.pwd hunter22\r");
    n.step();
    let out = n.rig.console.output_str();
    assert_eq!(
        out,
        "set wifi.pwd ********\r\n  -> > wifi.pwd updated (reboot to apply)\r\n"
    );
    assert!(!out.contains("hunter2"));
    assert_eq!(meshcore::txt::c_str(&n.role.prefs().wifi_pwd), b"hunter22");
}

/// Over TCP (an untrusted link) the key export and import answer `RESP_CODE_DISABLED`, as with
/// the switches off, and change nothing; the same node over a trusted link still serves them.
#[test]
fn tcp_refuses_key_export_and_import() {
    let mut n = wifi_node(27);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY]), [RESP_CODE_DISABLED]);
    let other = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(28)));
    let mut imp = vec![CMD_IMPORT_PRIVATE_KEY];
    imp.extend_from_slice(&other.export()[..64]);
    let before = n.pub_key();
    assert_eq!(n.one(&imp), [RESP_CODE_DISABLED]);
    // A short (invalid) import is refused the same way, before its arguments are looked at.
    assert_eq!(n.one(&[CMD_IMPORT_PRIVATE_KEY, 1]), [RESP_CODE_DISABLED]);
    assert_eq!(n.pub_key(), before);
    // The app CLI's own key commands are gated the same way.
    assert_eq!(&n.one(b"\x42get prv.key")[1..], b"??: prv.key");
    let mut hex = std::string::String::new();
    for b in &other.export()[..64] {
        hex.push_str(&std::format!("{b:02x}"));
    }
    let mut f = b"\x42set prv.key ".to_vec();
    f.extend_from_slice(hex.as_bytes());
    let r = n.one(&f);
    assert!(
        r[1..].starts_with(b"unknown config: prv.key"),
        "{:?}",
        &r[1..]
    );
    assert_eq!(n.pub_key(), before);

    // Back on a trusted link (USB or Bluetooth): served again.
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    let r = n.one(&[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!(r[0], RESP_CODE_PRIVATE_KEY);
    assert_eq!(r.len(), 1 + 64);
}

/// With `wifi.keyexport` on, a TCP app exports the key; everything else stays refused over TCP.
/// It takes effect at once, both ways.
#[test]
fn wifi_keyexport_opens_the_key_export_only() {
    use crate::link::LinkTrust::{Trusted, Untrusted};
    let mut n = wifi_node(41);
    assert_eq!(&n.one(b"\x42get wifi.keyexport")[1..], b"> 0");
    let r = n.one(b"\x42set wifi.keyexport 1");
    assert!(
        r[1..].starts_with(b"> wifi.keyexport is now 1. Warning: ")
            && r.ends_with(b"Network: (not set)"),
        "the whole warning fits the frame"
    );
    let want = n.one(&[CMD_EXPORT_PRIVATE_KEY]);

    n.rig.link.trust = Untrusted;
    assert_eq!(&n.one(b"\x42get wifi.keyexport")[1..], b"> 1");
    let r = n.one(&[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!((r[0], r.len()), (RESP_CODE_PRIVATE_KEY, 1 + 64));
    assert!(r == want, "the node's own key");
    let before = n.pub_key();
    let mut imp = vec![CMD_IMPORT_PRIVATE_KEY];
    imp.extend_from_slice(
        &LocalIdentity::generate(&mut TestCrypto(XorShiftRng(42))).export()[..64],
    );
    for cmd in [
        imp,
        vec![CMD_SIGN_START],
        vec![CMD_SIGN_DATA, 1],
        vec![CMD_SIGN_FINISH],
        vec![CMD_SET_DEVICE_PIN, 0xA0, 0x86, 0x01, 0x00],
        b"\x33reset".to_vec(),
    ] {
        assert_eq!(n.one(&cmd), [RESP_CODE_DISABLED], "cmd {}", cmd[0]);
    }
    assert_eq!(n.pub_key(), before);
    let refused = crate::cli::REFUSED_OVER_WIFI.as_bytes();
    assert_eq!(&n.one(b"\x42get prv.key")[1..], b"??: prv.key");
    assert!(n.one(b"\x42set prv.key 00")[1..].starts_with(b"unknown config: prv.key"));
    assert_eq!(
        &n.one(b"\x42get wifi.pwd")[1..],
        crate::cli::WIFI_PWD_REFUSED.as_bytes()
    );
    assert_eq!(&n.one(b"\x42set find.allow 0011223344556677")[1..], refused);
    assert_eq!(&n.one(b"\x42erase")[1..], refused);

    // The build's own switch still wins.
    n.role.key_export = false;
    assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY]), [RESP_CODE_DISABLED]);
    n.role.key_export = true;

    n.rig.link.trust = Trusted;
    assert_eq!(
        &n.one(b"\x42set wifi.keyexport 0")[1..],
        b"> wifi.keyexport is now 0"
    );
    n.rig.link.trust = Untrusted;
    assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY]), [RESP_CODE_DISABLED]);
}

/// `wifi.keyexport`'s replies: exactly 0 or 1, and the network named when it goes on.
#[test]
fn wifi_keyexport_replies() {
    let mut n = wifi_node(47);
    let mut run = |line: &str| {
        let mut sys = n.rig.sys();
        let mut fx = Effects::NONE;
        let source = CliSource::App;
        let r = n
            .role
            .run_cli(line.as_bytes(), 0, source, &mut sys, &mut fx);
        let on = n.role.prefs().wifi_key_export;
        let text = std::string::String::from(r.as_str());
        (text, fx.save.contains(SaveMask::PREFS), on)
    };
    for bad in [" ", " 10", " 1x", " -1", " on", " 2", " 1 1"] {
        let (r, saved, on) = run(&std::format!("set wifi.keyexport{bad}"));
        assert_eq!(
            (r.as_str(), saved, on),
            ("ERROR: use 0|1", false, 0),
            "`{bad}`"
        );
    }
    // Other spellings, and a second command on the line, are not the setting.
    for c in [
        "SET WIFI.KEYEXPORT 1",
        "set WIFI.keyexport 1",
        "set  wifi.keyexport 1",
        "set wifi.keyexport",
        "set wifi.keyexport1",
        "set wifi.key 1",
        "set wifi.enabled 1\nset wifi.keyexport 1",
        "set wifi.ssid x\rset wifi.keyexport 1",
    ] {
        assert_eq!(run(c).2, 0, "`{c}`");
    }
    let _ = run;
    // As after a reboot, each time the network differs.
    let mut n = wifi_node(47);
    let mut run = |line: &str, ssid: &[u8]| {
        n.role.wifi_staged = false;
        let p = &mut n.role.h().prefs.wifi_ssid;
        p.fill(0);
        p[..ssid.len()].copy_from_slice(ssid);
        let mut sys = n.rig.sys();
        let mut fx = Effects::NONE;
        let source = CliSource::App;
        let r = n
            .role
            .run_cli(line.as_bytes(), 0, source, &mut sys, &mut fx);
        let on = n.role.prefs().wifi_key_export;
        let text = std::string::String::from(r.as_str());
        (text, fx.save.contains(SaveMask::PREFS), on)
    };
    let warning = "> wifi.keyexport is now 1. Warning: anyone who can reach the WiFi port can \
                   copy the private key. Network: ";
    let (r, saved, on) = run("set wifi.keyexport 1", b"");
    assert_eq!(
        (r, saved, on),
        (std::format!("{warning}(not set)"), true, 1)
    );
    assert_eq!(run("01|get wifi.keyexport", b"").0, "01|> 1");
    let ssid = "N".repeat(32);
    let r = run("set wifi.keyexport 1", ssid.as_bytes()).0;
    assert_eq!(r, std::format!("{warning}{ssid}"));
    assert!(r.len() <= 150, "one v-contact message");
    let (r, saved, on) = run("set wifi.keyexport 0", b"");
    assert_eq!(
        (r.as_str(), saved, on),
        ("> wifi.keyexport is now 0", true, 0)
    );
    assert_eq!(run("get wifi.keyexport", b"").0, "> 0");
}

/// After any `wifi.*` change, whoever made it, `wifi.keyexport` cannot go on until the reboot:
/// the node is still on its old network, where the key would open at once. Off always works.
#[test]
fn wifi_keyexport_waits_for_the_reboot_after_a_network_change() {
    const REFUSED: &str = "Err - WiFi settings changed, reboot first";
    let run = |n: &mut Node, line: &str, source, untrusted| {
        n.role.rx_untrusted = untrusted;
        let mut sys = n.rig.sys();
        let mut fx = Effects::NONE;
        let r = n
            .role
            .run_cli(line.as_bytes(), T0_RTC, source, &mut sys, &mut fx);
        n.role.rx_untrusted = false;
        std::string::String::from(r.as_str())
    };
    for line in [
        "set wifi.ssid Home",
        "set wifi.pwd 12345678",
        "set wifi.enabled 1",
        "set wifi.clear",
    ] {
        for (source, untrusted) in [
            (CliSource::Console, false),
            (CliSource::App, false),
            (CliSource::App, true),
            (CliSource::Remote, false),
        ] {
            let mut n = wifi_node(48);
            // Reading a setting, or changing another one, does not count.
            run(&mut n, "get wifi.ssid", source, untrusted);
            run(&mut n, "set wifi.keyexport 1", CliSource::App, false);
            assert_eq!(n.role.prefs().wifi_key_export, 1, "`{line}`");
            run(&mut n, "set wifi.keyexport 0", CliSource::App, false);
            assert_eq!(n.role.prefs().wifi_key_export, 0, "`{line}`");

            run(&mut n, line, source, untrusted);
            for by in [CliSource::App, CliSource::Console] {
                let r = run(&mut n, "set wifi.keyexport 1", by, false);
                assert_eq!(r, REFUSED, "`{line}`");
                assert_eq!(n.role.prefs().wifi_key_export, 0, "`{line}`");
            }
            n.rig.link.trust = crate::link::LinkTrust::Untrusted;
            assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY]), [RESP_CODE_DISABLED]);
            n.rig.link.trust = crate::link::LinkTrust::Trusted;
            n.role.h().prefs.wifi_key_export = 1;
            run(&mut n, "set wifi.keyexport 0", CliSource::App, false);
            assert_eq!(n.role.prefs().wifi_key_export, 0, "`{line}`");
        }
    }
}

/// An image without companion WiFi does not know the setting.
#[test]
fn wifi_keyexport_needs_companion_wifi() {
    let mut n = Node::new(48);
    for (line, want) in [
        ("get wifi.keyexport", "??: wifi.keyexport"),
        ("set wifi.keyexport 1", "unknown config: wifi.keyexport 1"),
    ] {
        let mut sys = n.rig.sys();
        let mut fx = Effects::NONE;
        let r = n
            .role
            .run_cli(line.as_bytes(), 0, CliSource::App, &mut sys, &mut fx);
        assert_eq!(r.as_str(), want);
        assert!(fx.save.is_empty());
    }
}

/// The USB console turns `wifi.keyexport` on, and it survives a reboot; a prefs file without
/// the key boots with it off.
#[test]
fn wifi_keyexport_from_the_console_is_saved() {
    let mut n = wifi_node(43);
    n.rig.console.push_input(b"set wifi.keyexport 1\r");
    let fx = n.step();
    assert!(fx.save.contains(SaveMask::PREFS) && fx.reboot.is_none());
    assert_eq!(n.role.prefs().wifi_key_export, 1);
    let mut build = cfg();
    build.cli_caps.companion_wifi = true;
    for (stored, want) in [
        (n.role.prefs().clone(), RESP_CODE_PRIVATE_KEY),
        (
            NodePrefs::companion(&BuildDefaults::default()),
            RESP_CODE_DISABLED,
        ),
    ] {
        let mut m = Node::boot_with(43, store_with(&stored), 0, &build).0;
        m.rig.link.connect();
        m.step();
        m.rig.link.trust = crate::link::LinkTrust::Untrusted;
        assert_eq!(m.one(&[CMD_EXPORT_PRIVATE_KEY])[0], want);
    }
}

/// A TCP client cannot turn `wifi.keyexport` on (or off): not by its CLI in any spelling, and
/// not by a message to the node's own contact.
#[test]
fn tcp_cannot_set_wifi_keyexport() {
    let refused = crate::cli::REFUSED_OVER_WIFI;
    let mut build = cfg();
    build.cli_caps.companion_wifi = true;
    let mut n = Node::boot_with(44, vc_store(), 0, &build).0;
    n.rig.link.connect();
    n.step();
    vc_session(&mut n);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    for on in [0, 1] {
        n.role.h().prefs.wifi_key_export = on;
        let line = std::format!("set wifi.keyexport {}", 1 - on);
        for (cli, want) in [
            (line.clone(), std::string::String::from(refused)),
            (std::format!("  {line}"), std::string::String::from(refused)),
            (std::format!("01|{line}"), std::format!("01|{refused}")),
        ] {
            let r = n.one(std::format!("\x42{cli}").as_bytes());
            assert_eq!(&r[1..], want.as_bytes(), "`{cli}`");
        }
        // The v-contact lowers the first letter, as a phone keyboard capitalises it.
        for (i, text) in [line.clone(), line.replacen('s', "S", 1)]
            .iter()
            .enumerate()
        {
            let ts = T0_RTC + 5 + u32::from(on) * 10 + i as u32;
            n.cmd(&vc_chat(&n, 0, ts, text.as_bytes()));
            assert_eq!(vc_messages(&mut n), [refused], "`{text}`");
        }
        assert_eq!(n.role.prefs().wifi_key_export, on);
    }
    // The same message over Bluetooth is served, in one message.
    n.role.h().prefs.wifi_key_export = 0;
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    n.cmd(&vc_chat(&n, 0, T0_RTC + 50, b"set wifi.keyexport 1"));
    assert_eq!(vc_messages(&mut n).len(), 1);
    assert_eq!(n.role.prefs().wifi_key_export, 1);
    // With it on, the v-contact still withholds the key.
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    n.cmd(&vc_chat(&n, 0, T0_RTC + 60, b"get prv.key"));
    let got = vc_messages(&mut n);
    assert!(got.len() == 1 && got[0].len() < 64, "no key in {got:?}");
}

/// A contact with the remote-CLI permission can neither set nor read `wifi.keyexport`.
#[test]
fn a_remote_contact_cannot_set_wifi_keyexport() {
    let mut n = wifi_node(45);
    for ts in [1, T0_RTC] {
        for line in [
            "set wifi.keyexport 1",
            " 01|set wifi.keyexport 1",
            "get wifi.keyexport",
        ] {
            let mut sys = n.rig.sys();
            let mut fx = Effects::NONE;
            let r = n
                .role
                .run_cli(line.as_bytes(), ts, CliSource::Remote, &mut sys, &mut fx);
            assert!(r.as_str().ends_with("Unknown command"), "{}", r.as_str());
            assert!(!fx.save.contains(SaveMask::PREFS));
        }
    }
    assert_eq!(n.role.prefs().wifi_key_export, 0);
}

/// A remote contact or a TCP client that changes the network turns `wifi.keyexport` off, so it
/// cannot choose where the key is exposed; the owner's own change over a trusted path keeps it.
#[test]
fn an_untrusted_network_change_turns_wifi_keyexport_off() {
    let mut n = wifi_node(46);
    for line in [
        "set wifi.ssid evil",
        "set wifi.pwd evilpass",
        "set wifi.enabled 1",
        "set wifi.clear",
    ] {
        for (source, untrusted, want) in [
            (CliSource::Remote, false, 0),
            (CliSource::App, true, 0),
            (CliSource::App, false, 1),
            (CliSource::Console, false, 1),
        ] {
            n.role.h().prefs.wifi_key_export = 1;
            n.role.rx_untrusted = untrusted;
            let mut sys = n.rig.sys();
            let mut fx = Effects::NONE;
            let r = n
                .role
                .run_cli(line.as_bytes(), T0_RTC, source, &mut sys, &mut fx);
            assert!(r.as_str().starts_with("> wifi"), "{}", r.as_str());
            assert!(fx.save.contains(SaveMask::PREFS));
            assert_eq!(n.role.prefs().wifi_key_export, want, "`{line}`");
        }
    }
    n.role.rx_untrusted = false;
}

/// Over TCP the app's CLI refuses `get wifi.pwd`; `set wifi.pwd` and the other WiFi commands
/// still work, and over a trusted link `get wifi.pwd` answers as upstream.
#[test]
fn tcp_refuses_get_wifi_pwd() {
    let mut n = wifi_node(29);
    assert_eq!(
        &n.one(b"\x42set wifi.pwd hunter22")[1..],
        b"> wifi.pwd updated (reboot to apply)"
    );
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    let r = n.one(b"\x42get wifi.pwd");
    assert_eq!(&r[1..], crate::cli::WIFI_PWD_REFUSED.as_bytes());
    assert!(!r.windows(7).any(|w| w == b"hunter2"));
    // Leading spaces and a request tag reach the same command.
    let r = n.one(b"\x42  01|get wifi.pwd");
    assert!(!r.windows(7).any(|w| w == b"hunter2"), "{:?}", &r[1..]);
    assert_eq!(
        &n.one(b"\x42set wifi.pwd s3cretpw")[1..],
        b"> wifi.pwd updated (reboot to apply)"
    );
    assert_eq!(&n.one(b"\x42get wifi.status")[1..], b"> disconnected");

    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    assert_eq!(&n.one(b"\x42get wifi.pwd")[1..], b"> s3cretpw");
    // The USB console is physical access: not gated.
    n.rig.console.push_input(b"get wifi.pwd\r");
    n.step();
    assert!(n.rig.console.output_str().contains("> s3cretpw"));
}

/// Replies that carry a secret, asked for over Bluetooth or USB, never reach a TCP client
/// connected at the same time; ordinary replies do (every app sees them, as upstream).
#[test]
fn secrets_asked_over_bluetooth_never_reach_tcp() {
    let mut n = wifi_node(31);
    n.one(b"\x42set wifi.pwd hunter22");
    n.rig.link.tcp_listening = true;
    let r = n.one(&[CMD_EXPORT_PRIVATE_KEY]);
    assert_eq!(r[0], RESP_CODE_PRIVATE_KEY);
    assert!(n.rig.link.tcp_tx.is_empty(), "the key went to TCP");
    let r = n.one(b"\x42get prv.key");
    assert!(r.len() > 64);
    assert!(n.rig.link.tcp_tx.is_empty(), "get prv.key went to TCP");
    assert_eq!(&n.one(b"\x42get wifi.pwd")[1..], b"> hunter22");
    assert!(
        n.rig.link.tcp_tx.is_empty(),
        "the WiFi password went to TCP"
    );
    // An ordinary reply goes to both.
    assert_eq!(&n.one(b"\x42get wifi.status")[1..], b"> disconnected");
    assert_eq!(n.rig.link.tcp_tx.len(), 1);
}

/// Over TCP, the remote-CLI permission cannot be granted to a contact: a new contact gets it
/// cleared, an existing one keeps its stored value whatever the frame says.
#[test]
fn tcp_cannot_grant_remote_cli() {
    use meshcore::chat::contact::CONTACT_FLAG_REMOTE_CLI;
    fn add(n: &mut Node, key: [u8; 32], flags: u8) {
        let mut f = vec![CMD_ADD_UPDATE_CONTACT];
        f.extend_from_slice(&key);
        f.push(1); // ADV_TYPE_CHAT
        f.push(flags);
        f.push(0xFF); // path unknown
        f.extend_from_slice(&[0u8; meshcore::consts::MAX_PATH_SIZE]);
        let mut name = [0u8; 32];
        name[..3].copy_from_slice(b"bob");
        f.extend_from_slice(&name);
        f.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(n.one(&f), [RESP_CODE_OK]);
    }
    fn flags(n: &mut Node, key: &[u8; 32]) -> u8 {
        n.role
            .zc
            .inner_mut()
            .tables()
            .lookup_contact_by_pub_key(key, 32)
            .map(|c| c.flags)
            .expect("contact")
    }
    let mut n = wifi_node(32);
    let a = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(33)))
        .identity()
        .pub_key;
    let b = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(34)))
        .identity()
        .pub_key;
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    add(&mut n, a, CONTACT_FLAG_REMOTE_CLI | 0x01);
    assert_eq!(
        flags(&mut n, &a),
        0x01,
        "new contact got remote CLI over TCP"
    );
    add(&mut n, a, CONTACT_FLAG_REMOTE_CLI);
    assert_eq!(
        flags(&mut n, &a),
        0,
        "existing contact got remote CLI over TCP"
    );
    // Granted over Bluetooth, it stays when TCP rewrites the contact.
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    add(&mut n, b, CONTACT_FLAG_REMOTE_CLI);
    assert_eq!(flags(&mut n, &b), CONTACT_FLAG_REMOTE_CLI);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    add(&mut n, b, 0x01);
    assert_eq!(flags(&mut n, &b), CONTACT_FLAG_REMOTE_CLI | 0x01);
}

/// Over TCP: no signing, no PIN change, the PIN is not reported, and the find allow list
/// cannot be extended. Over a trusted link all of them work.
#[test]
fn tcp_refuses_signing_pin_and_find_allow() {
    let mut n = wifi_node(35);
    #[cfg(not(feature = "handheld-pin"))]
    n.one(&[CMD_SET_DEVICE_PIN, 0x40, 0xE2, 0x01, 0x00]); // 123456 over a trusted link
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    for cmd in [
        vec![CMD_SIGN_START],
        vec![CMD_SIGN_DATA, 1, 2],
        vec![CMD_SIGN_FINISH],
        vec![CMD_SET_DEVICE_PIN, 0x87, 0xD6, 0x12, 0x00], // 1234567: refused before the check
        vec![CMD_SET_DEVICE_PIN, 0xA0, 0x86, 0x01, 0x00], // 100000
    ] {
        assert_eq!(n.one(&cmd), [RESP_CODE_DISABLED], "{cmd:02x?}");
    }
    #[cfg(not(feature = "handheld-pin"))]
    assert_eq!(n.role.prefs().ble_pin, 123_456);
    let q = n.one(&[CMD_DEVICE_QUERY, 3]);
    let info = DeviceInfo::decode(&q).expect("device info");
    assert_eq!(info.ble_pin, 0);
    let other = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(36)))
        .identity()
        .pub_key;
    let hex: std::string::String = other[..8].iter().map(|b| std::format!("{b:02x}")).collect();
    let r = n.one(std::format!("\x42set find.allow {hex}").as_bytes());
    assert_eq!(&r[1..], crate::cli::REFUSED_OVER_WIFI.as_bytes());

    // A signing session started over Bluetooth cannot be fed or finished over TCP.
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    assert_eq!(n.one(&[CMD_SIGN_START])[0], RESP_CODE_SIGN_START);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    assert_eq!(n.one(&[CMD_SIGN_DATA, 1]), [RESP_CODE_DISABLED]);
    assert_eq!(n.one(&[CMD_SIGN_FINISH]), [RESP_CODE_DISABLED]);
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    assert_eq!(n.one(&[CMD_SIGN_DATA, 1]), [RESP_CODE_OK]);
    assert_eq!(n.one(&[CMD_SIGN_FINISH])[0], RESP_CODE_SIGNATURE);
    let q = n.one(&[CMD_DEVICE_QUERY, 3]);
    #[cfg(not(feature = "handheld-pin"))]
    assert_eq!(
        DeviceInfo::decode(&q).expect("device info").ble_pin,
        123_456
    );
    #[cfg(feature = "handheld-pin")]
    assert_eq!(DeviceInfo::decode(&q).expect("device info").ble_pin, 0);
}

/// The handheld: the app command never sets the PIN, on any link (Bluetooth, USB, TCP), for any
/// value, and the PIN is reported on none; the screen still sets it.
#[cfg(feature = "handheld-pin")]
#[test]
fn the_handheld_takes_the_pin_from_no_link() {
    let mut n = wifi_node(39);
    let pin = |v: u32| {
        let mut f = vec![CMD_SET_DEVICE_PIN];
        f.extend_from_slice(&v.to_le_bytes());
        f
    };
    // The test rig has one link kind per trust: trusted stands for Bluetooth and USB alike.
    for trust in [
        crate::link::LinkTrust::Trusted,
        crate::link::LinkTrust::Untrusted,
    ] {
        n.rig.link.trust = trust;
        for f in [
            pin(654_321),
            pin(0),
            pin(123_456),
            pin(99_999),
            vec![CMD_SET_DEVICE_PIN],
            vec![CMD_SET_DEVICE_PIN, 1, 2],
        ] {
            assert_eq!(n.one(&f), [RESP_CODE_DISABLED], "{trust:?} {f:02x?}");
        }
        assert_eq!(n.role.prefs().ble_pin, 0);
        let q = n.one(&[CMD_DEVICE_QUERY, 3]);
        assert_eq!(DeviceInfo::decode(&q).expect("device info").ble_pin, 0);
    }
    // A PIN of the user's (set on the screen) is not reported either.
    let prefs = NodePrefs {
        ble_pin: 654_321,
        ..NodePrefs::default()
    };
    let mut n = Node::boot_with(40, store_with(&prefs), 0, &cfg()).0;
    n.rig.link.connect();
    n.step();
    assert_eq!(n.role.prefs().ble_pin, 654_321);
    assert_eq!(n.one(&pin(0)), [RESP_CODE_DISABLED]);
    assert_eq!(n.role.prefs().ble_pin, 654_321);
    let q = n.one(&[CMD_DEVICE_QUERY, 3]);
    assert_eq!(DeviceInfo::decode(&q).expect("device info").ble_pin, 0);
}

/// Over TCP the factory reset (app command and CLI `erase`) is refused and changes nothing;
/// over a trusted link both still work.
#[test]
fn tcp_refuses_factory_reset() {
    let mut n = wifi_node(37);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    assert!(n.rig.link.push_rx(b"\x33reset"));
    let fx = n.step();
    assert!(!fx.factory_reset && fx.reboot.is_none());
    assert_eq!(n.drain(), [vec![RESP_CODE_DISABLED]]);
    assert!(n.rig.link.push_rx(b"\x42erase"));
    let fx = n.step();
    assert!(!fx.factory_reset && fx.reboot.is_none());
    let r = n.drain();
    assert_eq!(&r[0][1..], crate::cli::REFUSED_OVER_WIFI.as_bytes());
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    assert!(n.rig.link.push_rx(b"\x42erase"));
    let fx = n.step();
    assert!(fx.factory_reset);
}

/// Over TCP the app's CLI cannot power the node off or put it in its flashing mode; `reboot` and
/// `start ota` still run, and over a trusted link so do the others.
#[test]
fn tcp_refuses_dfu_and_power_off_only() {
    use crate::link::LinkTrust::{Trusted, Untrusted};
    let mut n = wifi_node(48);
    n.rig.board.gdfu = crate::bootloader::GdfuBootloader::Proxy;
    let mut run = |trust, line: &str| {
        n.rig.link.trust = trust;
        n.drain();
        assert!(n.rig.link.push_rx(&[b"\x42", line.as_bytes()].concat()));
        let fx = n.step();
        let r = n.drain();
        assert_eq!((r.len(), r[0][0]), (1, RESP_CODE_CLI_REPLY), "{line}");
        let text = std::string::String::from_utf8(r[0][1..].to_vec()).expect("text");
        (fx.reboot, fx.power_off, text)
    };
    let refused = "Err - not available over WiFi, use USB or Bluetooth";
    for (line, reply) in [
        ("start dfu", "OK - rebooting to UF2 DFU"),
        ("start gdfu.proxy", "OK - rebooting to GDFU proxy"),
        ("poweroff", "OK - powering off"),
        ("shutdown", "OK - powering off"),
        // Anything after the word is ignored, as in ZephCore.
        ("shutdown now", "OK - powering off"),
    ] {
        for (tag, spaces) in [("", ""), ("ab|", ""), ("ab|", "  ")] {
            let l = std::format!("{spaces}{tag}{line}");
            assert_eq!(
                run(Untrusted, &l),
                (None, false, std::format!("{tag}{refused}")),
                "{l}"
            );
            let (reboot, power_off, text) = run(Trusted, &l);
            assert_eq!(text, std::format!("{tag}{reply}"), "{l}");
            assert_eq!(power_off, !line.starts_with("start"), "{l}");
            assert_eq!(reboot.is_some(), line.starts_with("start"), "{l}");
        }
        // Commands are case-sensitive: in capitals they are no commands, over any link.
        for l in [
            line.to_uppercase(),
            std::format!("ab|{}", line.to_uppercase()),
        ] {
            for trust in [Untrusted, Trusted] {
                let (reboot, power_off, text) = run(trust, &l);
                assert_eq!((reboot, power_off), (None, false), "{l}");
                assert!(text.ends_with("Unknown command"), "{l}: {text}");
            }
        }
    }
    let (reboot, _, text) = run(Untrusted, "reboot");
    assert_eq!(reboot, Some(crate::effects::RebootKind::Normal));
    assert_eq!(text, "OK - rebooting");
    assert_eq!(run(Untrusted, "start ota"), run(Trusted, "start ota"));
}

/// The same for a message to the v-contact that came over TCP. A phone keyboard's capital first
/// letter does not get around it.
#[test]
fn tcp_refuses_dfu_and_power_off_through_the_v_contact() {
    use crate::link::LinkTrust::{Trusted, Untrusted};
    let mut build = cfg();
    build.cli_caps.companion_wifi = true;
    let mut n = Node::boot_with(49, vc_store(), 0, &build).0;
    n.rig.board.gdfu = crate::bootloader::GdfuBootloader::Proxy;
    n.rig.link.connect();
    n.step();
    vc_session(&mut n);
    let lines = [
        "start dfu",
        "Start dfu",
        "start gdfu.proxy",
        "Start gdfu.proxy",
        "poweroff",
        "Poweroff",
        "Shutdown",
        "ab|shutdown",
    ];
    for (i, line) in lines.into_iter().enumerate() {
        let ts = T0_RTC + 5 + 2 * i as u32;
        n.rig.link.trust = Untrusted;
        let f = vc_chat(&n, 0, ts, line.as_bytes());
        assert!(n.rig.link.push_rx(&f));
        let fx = n.step();
        assert_eq!((fx.reboot, fx.power_off), (None, false), "{line}");
        let tag = if line.contains('|') { "ab|" } else { "" };
        let refused = std::format!("{tag}{}", crate::cli::HALT_REFUSED_OVER_WIFI);
        assert_eq!(vc_messages(&mut n), [refused], "{line}");
        // Over Bluetooth or USB it runs.
        n.rig.link.trust = Trusted;
        let f = vc_chat(&n, 0, ts + 1, line.as_bytes());
        assert!(n.rig.link.push_rx(&f));
        let fx = n.step();
        assert!(fx.reboot.is_some() || fx.power_off, "{line}");
        vc_messages(&mut n);
    }
}

/// A TCP app being connected takes the three commands from nobody else: not from the console
/// (or the device's own screen, which runs the CLI the same way), and not from a remote admin.
#[test]
fn a_tcp_client_does_not_keep_others_from_powering_the_node_off() {
    let mut n = wifi_node(50);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    n.one(b"\x42ver");
    n.rig.console.push_input(b"poweroff\r");
    assert!(n.step().power_off);
    n.rig.console.push_input(b"start dfu\r");
    assert!(n.step().reboot.is_some());

    let (mut a, mut b) = pair();
    let mut upd = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
    upd[0] = CMD_ADD_UPDATE_CONTACT;
    upd[34] = 0x10; // the remote-CLI permission
    assert_eq!(b.one(&upd), [RESP_CODE_OK]);
    b.rig.link.trust = crate::link::LinkTrust::Untrusted;
    b.one(b"\x42ver");
    a.one(&send_txt(&b.pub_key(), 3, 0, b"poweroff"));
    run(&mut a, &mut b, 4000);
    a.drain();
    let m = a.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(
        ContactMsg::decode(&m).expect("cli reply").data,
        b"OK - powering off"
    );
}

/// A TCP `APP_START` leaves a Bluetooth app's signing session and its held v-contact confirm
/// alone.
#[test]
fn tcp_app_start_keeps_signing_session() {
    let mut n = wifi_node(38);
    assert_eq!(n.one(&[CMD_SIGN_START])[0], RESP_CODE_SIGN_START);
    assert_eq!(n.one(&[CMD_SIGN_DATA, 1]), [RESP_CODE_OK]);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    let r = n.one(&[CMD_APP_START, 1, 0, 0, 0, 0, 0, 0, b'm', b'c']);
    assert_eq!(r[0], RESP_CODE_SELF_INFO);
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    assert_eq!(n.one(&[CMD_SIGN_DATA, 2]), [RESP_CODE_OK]);
    assert_eq!(n.one(&[CMD_SIGN_FINISH])[0], RESP_CODE_SIGNATURE);
    // A Bluetooth APP_START still resets the session.
    assert_eq!(n.one(&[CMD_SIGN_START])[0], RESP_CODE_SIGN_START);
    n.one(&[CMD_APP_START, 1, 0, 0, 0, 0, 0, 0, b'm', b'c']);
    assert_eq!(
        n.one(&[CMD_SIGN_FINISH]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
}

/// The untrusted mark lasts for its frame only: a trusted frame handled in the same step after
/// a TCP one is served.
#[test]
fn untrusted_mark_does_not_outlive_its_frame() {
    let mut n = wifi_node(30);
    n.rig.link.trust = crate::link::LinkTrust::Untrusted;
    assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY]), [RESP_CODE_DISABLED]);
    assert!(!n.role.rx_untrusted);
    n.rig.link.trust = crate::link::LinkTrust::Trusted;
    assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY])[0], RESP_CODE_PRIVATE_KEY);
}

/// ZephCore's companion USB text line is 128 bytes (`USB_TEXT_LINE_MAX`): 127 characters are
/// kept, the rest dropped without echo.
#[test]
fn console_line_is_127_characters() {
    let mut n = Node::new(22);
    let mut line = std::vec![b'x'; 200];
    line.push(b'\r');
    n.rig.console.push_input(&line);
    n.step();
    // Only the first 127 characters were echoed (the reply itself starts after them).
    assert!(n.rig.console.output_str().starts_with(&"x".repeat(127)));
    assert!(!n.rig.console.output_str().contains(&"x".repeat(128)));
}

// ---- malformed input ---------------------------------------------------------------------------

#[test]
fn malformed_frames_never_panic() {
    let mut n = Node::new(21);
    let mut rng = XorShiftRng(99);
    for op in 0..=0x50u8 {
        for len in 1..=12usize {
            let mut f = vec![0u8; len];
            f[0] = op;
            rng.fill_bytes(&mut f[1..]);
            // Never reboot or reset from fuzz: those need their magic words.
            n.drain();
            assert!(n.rig.link.push_rx(&f));
            let fx = n.step();
            assert!(fx.reboot.is_none() && !fx.factory_reset);
        }
        let mut big = vec![0xA5u8; MAX_FRAME_SIZE];
        big[0] = op;
        n.drain();
        assert!(n.rig.link.push_rx(&big));
        n.step();
    }
}

#[test]
fn unknown_and_short_commands_give_upstream_errors() {
    let mut n = Node::new(22);
    assert_eq!(n.one(&[0x2C]), [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]);
    assert_eq!(
        n.one(&[0x7F, 1, 2]),
        [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]
    );
    assert_eq!(
        n.one(&send_txt(&[0; 32], 0, 0, b"")),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&send_txt(&some_key(3), 0, 0, b"x")),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    assert_eq!(
        n.one(&[CMD_REBOOT, b'r']),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_FACTORY_RESET, b'r']),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_SEND_RAW_DATA, 0xFF, 1, 2, 3, 4]),
        [RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]
    );
    assert_eq!(
        n.one(&[CMD_SEND_RAW_DATA, 2, 1, 2, 3, 4]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(n.one(&[CMD_SEND_RAW_DATA, 0, 1, 2, 3, 4]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_SEND_CONTROL_DATA, 0x10]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(n.one(&[CMD_SEND_CONTROL_DATA, 0x80, 1]), [RESP_CODE_OK]);
    assert_eq!(n.one(&[CMD_SEND_TRACE_PATH]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_SEND_TRACE_PATH, 1, 0, 0, 0, 2, 0, 0, 0]),
        [RESP_CODE_OK]
    );
    let r = n.one(&[CMD_SEND_TRACE_PATH, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0xAB, 0xCD]);
    assert_eq!(&r[..6], &[RESP_CODE_SENT, 0, 1, 0, 0, 0]);
    assert_eq!(
        n.one(&[
            CMD_SEND_TRACE_PATH,
            1,
            0,
            0,
            0,
            2,
            0,
            0,
            0,
            1,
            0xAB,
            0xCD,
            0xEF
        ]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_SEND_RAW_PACKET, 0, 0]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_SEND_RAW_PACKET, 0, 0xF0, 0]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&key_cmd(CMD_HAS_CONNECTION, &some_key(3))),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    assert_eq!(n.one(&[CMD_LOGOUT]), [RESP_CODE_OK]);
    assert_eq!(
        n.one(&[CMD_GET_ADVERT_PATH, 0]),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.one(&[CMD_GET_ADVERT_PATH, 0, 1, 2, 3, 4, 5, 6, 7]),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    // Login to an unknown key; anon request to an unknown key creates a transient contact.
    assert_eq!(
        n.one(&key_cmd(CMD_SEND_LOGIN, &some_key(3))),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    let mut anon = key_cmd(CMD_SEND_ANON_REQ, &some_key(3));
    anon.push(1);
    assert_eq!(n.one(&anon)[0], RESP_CODE_SENT);
    // The transient contact is not listed.
    assert_eq!(
        n.cmd(&[CMD_GET_CONTACTS])[0],
        [RESP_CODE_CONTACTS_START, 0, 0, 0, 0]
    );
}

// ---- persistence -------------------------------------------------------------------------------

#[test]
fn contacts_are_written_lazily() {
    let mut n = Node::new(23);
    n.t = 1000;
    assert!(
        n.rig
            .link
            .push_rx(&contact_bytes(some_key(1), b"lazy", None))
    );
    let fx = n.step();
    assert!(!fx.save.contains(SaveMask::CONTACTS));
    assert_eq!(
        n.role
            .next_deadline(n.t)
            .map(|t| t.wrapping_sub(1000) <= LAZY_WRITE_DELAY_MS),
        Some(true)
    );
    n.t = 1000 + LAZY_WRITE_DELAY_MS - 1;
    assert!(!n.step().save.contains(SaveMask::CONTACTS));
    n.t = 1000 + LAZY_WRITE_DELAY_MS;
    assert!(n.step().save.contains(SaveMask::CONTACTS));
    n.t += LAZY_WRITE_DELAY_MS;
    assert!(n.step().save.is_empty());
}

/// Runs `f` on a thread with room for roles moved by value (debug builds copy them).
fn big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test thread");
}

#[test]
fn state_survives_a_driver_reboot() {
    big_stack(reboot_scenario);
}

fn reboot_scenario() {
    let mut n = Node::new(24);
    let key = n.pub_key();
    let k1 = some_key(31);
    let mut ch = vec![CMD_SET_CHANNEL, 1];
    let mut name = [0u8; 32];
    name[..4].copy_from_slice(b"crew");
    ch.extend_from_slice(&name);
    ch.extend_from_slice(&[3u8; 16]);
    for f in [
        &contact_bytes(k1, b"keeper", Some(77))[..],
        &ch,
        &[CMD_SET_ADVERT_NAME, b'K', b'e', b'e', b'p'],
        b"\x13reboot",
    ] {
        assert!(n.rig.link.push_rx(f));
    }

    let Node {
        role,
        mut rig,
        mut store,
        mut t,
    } = *n;
    let mut drv = Box::new(Driver::new(*role));
    let mut saved = SaveMask::NONE;
    let mut halted = false;
    for _ in 0..30 {
        t += 100;
        rig.clock.set(t);
        let step = drv.step(MeshEvent::LINK_RX, &mut rig.sys());
        saved |= step.save;
        let rep = block_on(perform(drv.role_mut(), &step, &mut store));
        assert_eq!(rep.save, Ok(()));
        if step.halt == Some(Halt::Reboot(crate::effects::RebootKind::Normal)) {
            halted = true;
            break;
        }
    }
    assert!(halted);
    assert!(saved.contains(SaveMask::PREFS | SaveMask::CONTACTS | SaveMask::CHANNELS));
    assert_eq!(rig.link.tx.len(), 4);
    assert!(rig.link.tx.iter().all(|f| f[..] == [RESP_CODE_OK]));
    drop(drv);

    let (mut m, rep) = Node::boot_on(999, store, 0);
    assert_eq!(rep.identity, IdentitySource::Loaded);
    assert_eq!(m.pub_key(), key);
    assert_eq!(meshcore::txt::c_str(&m.role.prefs().node_name), b"Keep");
    m.rig.link.connect();
    m.step();
    let c = m.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &k1));
    assert_eq!(
        ContactFrame::decode_update(&c, 0, 0, 0)
            .expect("contact")
            .lastmod,
        77
    );
    let c = ChannelInfo::decode(&m.one(&[CMD_GET_CHANNEL, 1])).expect("channel");
    assert_eq!(c.secret, [3u8; 16]);
    let c = ChannelInfo::decode(&m.one(&[CMD_GET_CHANNEL, 0])).expect("channel");
    assert_eq!(&c.name[..6], b"Public");
}

#[test]
fn first_boot_generates_and_saves_identity_and_public_channel() {
    let (n, rep) = Node::boot_on(25, Store::new(), 0);
    assert_eq!(rep.identity, IdentitySource::Generated);
    assert!(n.store.get("/_main.id").is_some());
    assert_eq!(n.store.get("/channels2").map(<[u8]>::len), Some(4 * 68));
    assert!(n.store.get("/prefs.json").is_some());
    let k = n.role.mesh.self_id().export();
    let mut prv = [0u8; 64];
    prv.copy_from_slice(&k[..64]);
    assert!(LocalIdentity::validate_private_key(&prv));
    assert_eq!(n.rig.radio.modem_sets, 1);
}

#[test]
fn factory_reset_formats_and_reboots() {
    let mut n = Node::new(26);
    assert!(n.rig.link.push_rx(b"\x33reset"));
    let fx = n.step();
    assert!(fx.factory_reset);
    assert_eq!(fx.reboot, Some(crate::effects::RebootKind::Normal));
    assert_eq!(n.drain(), [vec![RESP_CODE_OK]]);
}

// ---- units -------------------------------------------------------------------------------------

#[test]
fn offline_queue_drops_channel_messages_first() {
    let mut q = Box::new(OfflineQueue::new());
    q.push(&[RESP_CODE_CONTACT_MSG_RECV_V3, 0], &mut false);
    q.push(&[RESP_CODE_CHANNEL_MSG_RECV_V3, 1], &mut false);
    for i in 2..OFFLINE_QUEUE_SIZE {
        q.push(&[RESP_CODE_CONTACT_MSG_RECV_V3, i as u8], &mut false);
    }
    assert_eq!(q.len(), OFFLINE_QUEUE_SIZE);
    q.push(&[RESP_CODE_CONTACT_MSG_RECV_V3, 0xEE], &mut false);
    assert_eq!(q.len(), OFFLINE_QUEUE_SIZE);
    assert_eq!(q.peek(), Some(&[RESP_CODE_CONTACT_MSG_RECV_V3, 0][..]));
    q.confirm();
    assert_eq!(q.peek(), Some(&[RESP_CODE_CONTACT_MSG_RECV_V3, 2][..]));
    // No channel message left: the oldest goes.
    q.push(&[RESP_CODE_CONTACT_MSG_RECV_V3, 0xEF], &mut false);
    q.push(&[RESP_CODE_CONTACT_MSG_RECV_V3, 0xF0], &mut false);
    assert_eq!(q.peek(), Some(&[RESP_CODE_CONTACT_MSG_RECV_V3, 3][..]));
    // Long frames are cut to the slot size.
    let mut q = Box::new(OfflineQueue::new());
    q.push(&[7u8; MAX_FRAME_SIZE], &mut false);
    assert_eq!(q.peek().map(<[u8]>::len), Some(QUEUED_FRAME_MAX));
    q.confirm();
    q.confirm();
    assert!(q.is_empty());
}

#[test]
fn timeouts_follow_zephcore() {
    use meshcore::chat::ChatHandler;
    let h = super::handler::CompanionHandler::new(NodePrefs::default());
    assert_eq!(h.calc_flood_timeout_millis_for(100), 500 + 2400);
    assert_eq!(h.calc_direct_timeout_millis_for(100, 2), 500 + 850 * 3);
    // The path-hash size bits are masked off.
    assert_eq!(h.calc_direct_timeout_millis_for(100, 0x42), 500 + 850 * 3);
}

/// Static RAM of the production role (default `C`, `CH`) on the host; the target figure is
/// within a few bytes (pointer width only changes `usize` fields).
#[test]
fn static_size_of_default_role() {
    let full = core::mem::size_of::<CompanionRole<QueueRadio<1>>>();
    let handler = core::mem::size_of::<super::handler::CompanionHandler>();
    let contact = core::mem::size_of::<meshcore::chat::ContactInfo>();
    std::println!(
        "CompanionRole<_, {DEFAULT_MAX_CONTACTS}, {DEFAULT_MAX_CHANNELS}> = {full} B \
         (handler {handler} B, ContactInfo {contact} B)"
    );
    assert!(full < 200 * 1024);
}

// ---- security review fixes ---------------------------------------------------------------------

/// Gives `who`'s contact on `n` the remote-CLI flag.
fn allow_cli(n: &mut Node, who: &[u8; 32]) {
    let mut upd = n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, who));
    upd[0] = CMD_ADD_UPDATE_CONTACT;
    upd[34] = 0x10;
    assert_eq!(n.one(&upd), [RESP_CODE_OK]);
}

/// Sends a CLI command from `a` to `b` with an explicit timestamp, bypassing the app path
/// (which always stamps with the node clock).
fn send_cli_raw(a: &mut Node, to: &[u8; 32], ts: u32, text: &[u8]) {
    let mut sys = a.rig.sys();
    a.role
        .chat(&mut sys, |h, c| {
            c.send_command_data(h, to, ts, 0, meshcore::txt::TXT_TYPE_CLI_COMMAND, text)
        })
        .expect("sent");
}

/// An allow-listed contact cannot reach local-only commands with timestamp 0.
#[test]
fn remote_cli_with_timestamp_zero_is_dropped() {
    let (mut a, mut b) = pair();
    allow_cli(&mut b, &a.pub_key());
    send_cli_raw(&mut a, &b.pub_key(), 0, b"get prv.key");
    run(&mut a, &mut b, 4000);
    a.drain();
    assert_eq!(a.role.handler().offline_queue_len(), 0, "no reply at all");

    // With a real timestamp the command is refused as non-upstream.
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 50, b"get prv.key");
    run(&mut a, &mut b, 4000);
    a.drain();
    let m = a.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(
        ContactMsg::decode(&m).expect("reply").data,
        b"Unknown command"
    );
}

/// A replayed remote command (same timestamp, packet no longer in the seen table) is
/// not run again.
#[test]
fn remote_cli_replay_is_dropped() {
    let (mut a, mut b) = pair();
    allow_cli(&mut b, &a.pub_key());
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 10, b"reboot");
    let mut captured = None;
    let mut reboots = 0;
    for _ in 0..300 {
        a.t += 10;
        b.t += 10;
        a.step();
        reboots += usize::from(b.step().reboot.is_some());
        while let Some(f) = a.radio().tx_log.pop_front() {
            if captured.is_none() {
                captured = Some(f.clone());
            }
            b.radio().push_rx(&f, 32, -60);
        }
        b.radio().tx_log.clear();
    }
    assert_eq!(reboots, 1);
    let raw = captured.expect("command sent");
    // Forget it was seen, then replay it.
    let mut p = meshcore::packet::Packet::new();
    p.read_from(&raw).expect("packet");
    b.role.mesh.tables_mut().clear(&p);
    b.radio().push_rx(&raw, 32, -60);
    for _ in 0..300 {
        b.t += 10;
        assert!(b.step().reboot.is_none(), "replay ran");
    }
    // An older timestamp is refused too; a newer one runs.
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 5, b"reboot");
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 11, b"ver");
    let mut cli_replies = 0;
    for _ in 0..400 {
        a.t += 10;
        b.t += 10;
        a.step();
        assert!(b.step().reboot.is_none());
        while let Some(f) = a.radio().tx_log.pop_front() {
            b.radio().push_rx(&f, 32, -60);
        }
        while let Some(f) = b.radio().tx_log.pop_front() {
            a.radio().push_rx(&f, 32, -60);
        }
    }
    a.drain();
    while let Some(m) = Some(a.one(&[CMD_SYNC_NEXT_MESSAGE])) {
        if m == [RESP_CODE_NO_MORE_MESSAGES] {
            break;
        }
        let cm = ContactMsg::decode(&m).expect("reply");
        assert!(cm.data.starts_with(b"v1.18.2-zephcore"));
        cli_replies += 1;
    }
    assert_eq!(cli_replies, 1);
}

/// The key switches gate the app link's CLI but not the USB console.
#[test]
fn key_switches_gate_app_cli_not_console() {
    let mut n = Node::new(40);
    n.role.key_export = false;
    n.role.key_import = false;
    assert_eq!(n.one(&[CMD_EXPORT_PRIVATE_KEY]), [RESP_CODE_DISABLED]);
    let r = n.one(b"\x42get prv.key");
    assert_eq!(&r[1..], b"??: prv.key");

    let other = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(41)));
    let mut hex = std::string::String::new();
    for b in &other.export()[..64] {
        hex.push_str(&std::format!("{b:02x}"));
    }
    let mut f = b"\x42set prv.key ".to_vec();
    f.extend_from_slice(hex.as_bytes());
    let before = n.pub_key();
    let r = n.one(&f);
    assert!(
        r[1..].starts_with(b"unknown config: prv.key"),
        "{:?}",
        &r[1..]
    );
    assert_eq!(n.pub_key(), before);
    let mut imp = vec![CMD_IMPORT_PRIVATE_KEY];
    imp.extend_from_slice(&other.export()[..64]);
    assert_eq!(n.one(&imp), [RESP_CODE_DISABLED]);

    // The USB console is physical access: not gated.
    n.rig.console.push_input(b"get prv.key\r");
    n.step();
    let own = n.role.mesh.self_id().export();
    let mut want = std::string::String::new();
    for b in &own[..32] {
        want.push_str(&std::format!("{b:02X}"));
    }
    assert!(
        n.rig.console.output_str().contains(&want),
        "{}",
        n.rig.console.output_str()
    );

    // On by default: the app may read the key.
    let mut m = Node::new(42);
    let r = m.one(b"\x42get prv.key");
    assert!(r.len() > 64, "{:?}", &r[1..]);
}

/// The app's mark on the head ends when a full queue drops the head, and only then.
#[test]
fn offline_queue_ends_the_sync_mark_with_the_head() {
    const CONTACT: u8 = RESP_CODE_CONTACT_MSG_RECV_V3;
    const CHANNEL: u8 = RESP_CODE_CHANNEL_MSG_RECV_V3;
    let full = |head: u8, rest: u8| {
        let mut q = Box::new(OfflineQueue::new());
        q.push(&[head, 0], &mut false);
        for i in 1..OFFLINE_QUEUE_SIZE {
            q.push(&[rest, i as u8], &mut false);
        }
        q
    };
    // The head is dropped, as the oldest message or as the oldest channel message.
    for (head, rest) in [(CONTACT, CONTACT), (CHANNEL, CONTACT), (CHANNEL, CHANNEL)] {
        let mut q = full(head, rest);
        let mut pending = true;
        q.push(&[CONTACT, 0xEE], &mut pending);
        assert!(!pending);
        assert_eq!(q.peek(), Some(&[rest, 1][..]));
    }
    // A later channel message goes instead: the head stays marked.
    let mut q = full(CONTACT, CHANNEL);
    let mut pending = true;
    q.push_quiet(&[CONTACT, 0xEE], &mut pending);
    assert!(pending);
    assert_eq!(q.peek(), Some(&[CONTACT, 0][..]));
    q.confirm();
    assert_eq!(q.peek(), Some(&[CHANNEL, 2][..]));
}

/// A message that arrives over the mesh while the queue is full and the app has not confirmed
/// the head takes the head's place: the next sync removes no other message.
#[test]
fn a_full_queue_loses_nothing_the_app_has_not_been_handed() {
    let (mut a, mut b) = pair();
    for i in 0..OFFLINE_QUEUE_SIZE {
        b.role
            .h()
            .offline
            .push(&[RESP_CODE_CONTACT_MSG_RECV_V3, i as u8], &mut false);
    }
    let code = RESP_CODE_CONTACT_MSG_RECV_V3;
    assert_eq!(b.one(&[CMD_SYNC_NEXT_MESSAGE]), [code, 0]);
    let total = b.role.handler().offline.total();
    let to = b.pub_key();
    a.cmd(&send_txt(&to, 0, T0_RTC + 100, b"over a full queue"));
    run(&mut a, &mut b, 5000);
    assert_eq!(b.role.handler().offline.total(), total + 1, "not queued");
    for i in 1..OFFLINE_QUEUE_SIZE {
        assert_eq!(b.one(&[CMD_SYNC_NEXT_MESSAGE]), [code, i as u8]);
    }
    let last = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert!(last.ends_with(b"over a full queue"), "{last:02x?}");
    assert_eq!(
        b.one(&[CMD_SYNC_NEXT_MESSAGE]),
        [RESP_CODE_NO_MORE_MESSAGES]
    );
}

// ---- code review fixes -------------------------------------------------------------------------

/// A client replaced in the same step (Disconnected then Connected queued) starts clean: the old
/// session's frames, sign state and dump do not carry over.
#[test]
fn replacing_client_gets_a_clean_session() {
    let mut n = Node::new(50);
    n.one(&[CMD_SIGN_START]);
    n.one(&[CMD_SIGN_DATA, 1, 2, 3]);
    // Fill the link so the next reply waits in the role's outbox.
    for _ in 0..8 {
        assert!(n.rig.link.tx.push_back(crate::link::Frame::new()).is_ok());
    }
    assert!(n.rig.link.push_rx(&[CMD_EXPORT_PRIVATE_KEY]));
    n.step();
    assert!(!n.role.handler().out.is_empty());
    n.rig.link.disconnect();
    n.rig.link.tx.clear();
    n.rig.link.connect();
    n.step();
    assert!(
        n.drain().is_empty(),
        "old session's frames leaked to the new client"
    );
    assert_eq!(
        n.one(&[CMD_SIGN_FINISH]),
        [RESP_CODE_ERR, ERR_CODE_BAD_STATE]
    );
}

/// A contact learned during the reboot delay is still written before the halt.
#[test]
fn contacts_dirtied_after_a_reboot_request_are_saved() {
    let mut a = Node::new(51);
    let mut b = Node::new(52);
    assert!(b.rig.link.push_rx(b"\x13reboot"));
    let mut saves = SaveMask::NONE;
    let fx = b.step();
    assert!(fx.reboot.is_some());
    assert_eq!(a.one(&[CMD_SEND_SELF_ADVERT, 1]), [RESP_CODE_OK]);
    for _ in 0..150 {
        a.t += 10;
        b.t += 10;
        a.step();
        saves |= b.step().save;
        while let Some(f) = a.radio().tx_log.pop_front() {
            b.radio().push_rx(&f, 32, -60);
        }
    }
    assert!(saves.contains(SaveMask::CONTACTS));
    block_on(b.role.save(saves, &mut b.store)).expect("save");
    let file = b.store.get("/contacts3.000").expect("contacts file");
    assert_eq!(&file[..32], &a.pub_key());
}

/// channels2 is written at boot only when the default channel was just created.
#[test]
fn channels_file_is_not_rewritten_on_every_boot() {
    let (n, _) = Node::boot_on(53, Store::new(), 0);
    let mut store = n.store;
    let one = store.get("/channels2").expect("channels")[..68].to_vec();
    store.put("/channels2", &one).expect("put");
    let (n, _) = Node::boot_on(53, store, 0);
    assert_eq!(n.store.get("/channels2").map(<[u8]>::len), Some(68));
}

/// An ACK for a message to a contact deleted meanwhile is still confirmed to the app.
#[test]
fn ack_for_deleted_contact_is_still_confirmed() {
    let (mut a, mut b) = pair();
    // Learn the paths first, so the next message goes direct and its ACK is a plain ACK
    // packet. (A flooded message is acked inside a PATH that only a known contact can
    // decrypt, as upstream.)
    a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"x"));
    run(&mut a, &mut b, 3000);
    b.one(&send_txt(&a.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"y"));
    run(&mut a, &mut b, 3000);
    a.drain();
    let s = SentFrame::decode(&a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC + 1, b"z")))
        .expect("sent");
    assert_eq!(s.is_flood, 0);
    assert_eq!(
        a.one(&key_cmd(CMD_REMOVE_CONTACT, &b.pub_key())),
        [RESP_CODE_OK]
    );
    run(&mut a, &mut b, 3000);
    let got = a.drain();
    let c = got
        .iter()
        .find(|f| f[0] == PUSH_CODE_SEND_CONFIRMED)
        .unwrap_or_else(|| panic!("no confirm in {got:02x?}"));
    assert_eq!(SendConfirmed::decode(c).expect("confirm").ack, s.tag);
}

/// The link-retry deadline is absolute: asked later, it is already due (QA: a stalled dump
/// waited for an unrelated wake).
#[test]
fn link_retry_deadline_is_absolute() {
    let mut n = Node::new(60);
    for i in 0..14 {
        n.one(&contact_bytes(some_key(600 + i), b"c", None));
    }
    assert!(n.rig.link.push_rx(&[CMD_GET_CONTACTS]));
    n.step();
    assert!(n.role.iter.active);
    let at = n.role.next_deadline(n.t).expect("retry armed");
    assert!(at.wrapping_sub(n.t) <= LINK_RETRY_MS);
    // Queried much later, the same deadline is in the past (due), not pushed forward.
    let later = n.t + 10_000;
    let d = n.role.next_deadline(later).expect("still armed");
    assert!((later.wrapping_sub(d) as i32) >= 0);
    // Once drained, the dump finishes and the retry is cleared.
    n.drain();
    n.t += LINK_RETRY_MS;
    n.step();
    n.drain();
    n.t += LINK_RETRY_MS;
    n.step();
    assert!(!n.role.iter.active);
    assert!(n.role.retry_at.is_none());
}

/// Console output from the CLI reaches the USB console only for console commands.
#[test]
fn cli_console_output_goes_to_the_console_only() {
    use crate::cli::CliHost;
    let mut n = Node::new(70);
    for to_console in [false, true] {
        let mut sys = n.rig.sys();
        let mut host = cli_host::Host {
            mesh: &mut n.role.mesh,
            zc: &mut n.role.zc,
            sys: &mut sys,
            cfg: n.role.cfg.get(),
            caps: n.role.caps.get(),
            staged: &mut n.role.staged_identity,
            save: SaveMask::NONE,
            key_export: true,
            key_import: true,
            wifi_pwd_readable: true,
            halt_ok: true,
            factory_reset_ok: true,
            secret: false,
            to_console,
            app_link: false,
            vc: &mut n.role.vc,
        };
        host.console_write(b"ACL:\r\n");
    }
    assert_eq!(n.rig.console.output_str(), "ACL:\r\n");
}

// ---- contacts file room and failed saves -----------------------------------------------------

#[test]
fn adds_are_refused_when_the_file_could_no_longer_be_saved() {
    let mut n = Node::new(31);
    n.role.h().contacts_max = Some(2);
    let (k1, k2, k3) = (some_key(500), some_key(501), some_key(502));
    assert_eq!(n.one(&contact_bytes(k1, b"a", None)), [RESP_CODE_OK]);
    assert_eq!(n.one(&contact_bytes(k2, b"b", None)), [RESP_CODE_OK]);
    // A new key is refused, an update of a known one is not, and removing makes room again.
    assert_eq!(
        n.one(&contact_bytes(k3, b"c", None)),
        [RESP_CODE_ERR, ERR_CODE_TABLE_FULL]
    );
    assert_eq!(n.one(&contact_bytes(k1, b"a2", None)), [RESP_CODE_OK]);
    assert_eq!(n.one(&key_cmd(CMD_REMOVE_CONTACT, &k2)), [RESP_CODE_OK]);
    assert_eq!(n.one(&contact_bytes(k3, b"c", None)), [RESP_CODE_OK]);

    // Import is refused the same way.
    let mut a = Node::new(32);
    let exp = a.one(&[CMD_EXPORT_CONTACT]);
    let mut f = vec![CMD_IMPORT_CONTACT];
    f.extend_from_slice(&exp[1..]);
    assert_eq!(n.one(&f), [RESP_CODE_ERR, ERR_CODE_TABLE_FULL]);
    n.role.h().contacts_max = None;
    assert_eq!(n.cmd(&f)[0], [RESP_CODE_OK]);
}

#[test]
fn import_checks_length_first_then_room_only_for_a_new_key() {
    let (mut a, mut b) = (Node::new(35), Node::new(36));
    let exp = a.one(&[CMD_EXPORT_CONTACT]);
    let mut f = vec![CMD_IMPORT_CONTACT];
    f.extend_from_slice(&exp[1..]);
    b.role.h().contacts_max = Some(0);
    // A bad length is an illegal argument even when there is no room.
    assert_eq!(b.one(&f[..98]), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    // A new key with no room is refused.
    assert_eq!(b.one(&f), [RESP_CODE_ERR, ERR_CODE_TABLE_FULL]);
    // A key already known needs no room.
    b.role.h().contacts_max = None;
    assert_eq!(b.cmd(&f)[0], [RESP_CODE_OK]);
    b.role.h().contacts_max = Some(0);
    assert_eq!(b.one(&f), [RESP_CODE_OK]);
}

#[test]
fn auto_add_from_an_advert_is_refused_with_contacts_full() {
    let (mut a, mut b) = (Node::new(33), Node::new(34));
    for n in [&mut a, &mut b] {
        n.one(&[CMD_DEVICE_QUERY, 3]);
        n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
    }
    b.role.h().contacts_max = Some(0);
    assert_eq!(a.one(&[CMD_SEND_SELF_ADVERT, 1]), [RESP_CODE_OK]);
    let mut seen = Vec::new();
    for _ in 0..200 {
        run(&mut a, &mut b, 10);
        seen.extend(b.drain());
    }
    assert_eq!(
        seen.iter()
            .filter(|f| f[..] == [PUSH_CODE_CONTACTS_FULL])
            .count(),
        1
    );
    assert_eq!(
        b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key())),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
}

#[test]
fn a_failed_contacts_save_rearms_the_write_and_notifies_once() {
    let mut n = Node::new(35);
    n.t = 1000;
    n.step();
    n.drain();
    // No lazy write is pending: the only near deadline is the 30 s battery check.
    assert!(
        n.role
            .next_deadline(n.t)
            .is_none_or(|t| t.wrapping_sub(n.t) > 600_000 || t.wrapping_sub(n.t) <= 30_000)
    );

    // The save failed with no space: the lazy write is armed again, the app told once.
    n.role.after_contacts_save(Err(StoreError::NoSpace));
    assert!(n.role.next_deadline(n.t) == Some(n.t));
    n.step();
    assert_eq!(n.drain(), [vec![PUSH_CODE_CONTACTS_FULL]]);
    assert_eq!(
        n.role.h().dirty_contacts,
        Some(n.t + CONTACTS_RETRY_FULL_MS)
    );
    // The same episode does not notify again; the retry fires and fails again.
    n.t += CONTACTS_RETRY_FULL_MS;
    assert!(n.step().save.contains(SaveMask::CONTACTS));
    n.role.after_contacts_save(Err(StoreError::NoSpace));
    n.step();
    assert!(n.drain().is_empty());
    assert!(n.role.h().dirty_contacts.is_some());

    // A device error retries sooner and says nothing; a success ends the episode.
    n.role.h().dirty_contacts = None;
    n.role.after_contacts_save(Err(StoreError::Io));
    n.step();
    assert_eq!(n.role.h().dirty_contacts, Some(n.t + CONTACTS_RETRY_MS));
    n.role.after_contacts_save(Ok(()));
    assert!(!n.role.h().full_notified && n.role.h().contacts_retry.is_none());
}

#[test]
fn failed_channels_and_prefs_saves_are_rearmed() {
    let mut n = Node::new(37);
    n.t = 1000;
    n.step();
    n.drain();
    n.role.h().channels_retry = Some(CONTACTS_RETRY_MS);
    n.role.h().prefs_retry = Some(CONTACTS_RETRY_FULL_MS);
    assert_eq!(n.role.next_deadline(n.t), Some(n.t));
    assert!(n.step().save.is_empty());
    assert_eq!(n.role.h().dirty_channels, Some(n.t + CONTACTS_RETRY_MS));
    assert_eq!(n.role.h().dirty_prefs, Some(n.t + CONTACTS_RETRY_FULL_MS));
    n.t += CONTACTS_RETRY_MS;
    let s = n.step().save;
    assert!(s.contains(SaveMask::CHANNELS) && !s.contains(SaveMask::PREFS));
    n.t += CONTACTS_RETRY_FULL_MS;
    assert!(n.step().save.contains(SaveMask::PREFS));
}

#[test]
fn ui_snapshot_carries_radio_counters_and_the_clock_tag() {
    use crate::role::Role;
    use crate::ui::{TIME_TAG_FRESH_S, TimeTag, UiSnap};
    let mut n = Node::new(41);
    let mut snap = UiSnap::default();
    n.role.ui_snapshot(&mut snap, T0_RTC);
    assert!(snap.has_radio_stats);
    assert_eq!(snap.time_tag, TimeTag::Local, "never set from outside");

    // The app sets the clock: tag A while fresh, back to L after the freshness window.
    let mut st = vec![CMD_SET_DEVICE_TIME];
    st.extend_from_slice(&(T0_RTC + 100).to_le_bytes());
    assert_eq!(n.one(&st), [RESP_CODE_OK]);
    n.role.ui_snapshot(&mut snap, T0_RTC + 100);
    assert_eq!(snap.time_tag, TimeTag::App);
    n.role
        .ui_snapshot(&mut snap, T0_RTC + 100 + TIME_TAG_FRESH_S);
    assert_eq!(snap.time_tag, TimeTag::App, "the window is inclusive");
    n.role
        .ui_snapshot(&mut snap, T0_RTC + 101 + TIME_TAG_FRESH_S);
    assert_eq!(snap.time_tag, TimeTag::Local);
}

#[test]
fn ui_switch_bits_persist_prefs_and_off_grid_retunes() {
    use crate::ui::{EV_BLE_OFF, EV_BUZZER_OFF, EV_LEDS_OFF, EV_OFFGRID_OFF, EV_OFFGRID_ON};
    let mut n = Node::new(42);
    let mut total = Effects::NONE;
    n.event(MeshEvent::TIMER, &mut total);
    assert!(!total.save.contains(SaveMask::PREFS));

    n.event(EV_LEDS_OFF | EV_BUZZER_OFF | EV_BLE_OFF, &mut total);
    assert!(total.save.contains(SaveMask::PREFS));
    let p = n.role.prefs();
    assert_eq!((p.leds_disabled, p.buzzer_quiet, p.ble_disabled), (1, 1, 1));

    // Off-grid: on retunes to the nearest off-grid frequency (the default frequency is not an
    // off-grid one), off returns.
    let home = n.role.prefs().freq;
    let mut fx = Effects::NONE;
    n.event(EV_OFFGRID_ON, &mut fx);
    assert!(fx.save.contains(SaveMask::PREFS));
    assert!(crate::cli::offgrid::offgrid_active(n.role.prefs()));
    assert_ne!(n.role.prefs().freq, home);
    let mut fx = Effects::NONE;
    n.event(EV_OFFGRID_OFF, &mut fx);
    assert!(fx.save.contains(SaveMask::PREFS));
    assert!(!crate::cli::offgrid::offgrid_active(n.role.prefs()));
    assert_eq!(n.role.prefs().freq, home);
    // Already off: nothing to save.
    let mut fx = Effects::NONE;
    n.event(EV_OFFGRID_OFF, &mut fx);
    assert!(!fx.save.contains(SaveMask::PREFS));
}

// ---- GPS ------------------------------------------------------------------------------

fn fake_gps(n: &mut Node) -> &crate::testkit::FakeGps {
    n.rig.board.gps.get_or_insert_with(Default::default)
}

#[test]
fn gps_custom_vars_follow_the_receiver() {
    let mut n = Node::new(40);
    fake_gps(&mut n).interval.set(300);
    // A receiver that is not available (no module found) is not listed.
    assert_eq!(
        n.one(&[CMD_GET_CUSTOM_VARS]),
        b"\x15gps_interval:300,meshtimesync:0".to_vec()
    );
    fake_gps(&mut n).available.set(true);
    assert_eq!(
        n.one(&[CMD_GET_CUSTOM_VARS]),
        b"\x15gps:0,gps_interval:300,meshtimesync:0".to_vec()
    );
    // `gps:1` switches the receiver and the prefs; the interval goes to the receiver clamped.
    assert_eq!(n.one(b"\x29gps:1"), [RESP_CODE_OK]);
    assert!(fake_gps(&mut n).enabled.get() && n.role.h().prefs.gps_enabled == 1);
    assert_eq!(n.one(b"\x29gps_interval:5"), [RESP_CODE_OK]);
    assert_eq!(fake_gps(&mut n).interval.get(), 10);
    assert_eq!(n.role.h().prefs.gps_interval, 10);
    assert_eq!(
        n.one(&[CMD_GET_CUSTOM_VARS]),
        b"\x15gps:1,gps_interval:10,meshtimesync:0".to_vec()
    );
    assert_eq!(n.one(b"\x29gps:0"), [RESP_CODE_OK]);
    assert!(!fake_gps(&mut n).enabled.get() && n.role.h().prefs.gps_enabled == 0);
    // Out of range intervals are refused and change nothing.
    assert_eq!(
        n.one(b"\x29gps_interval:86401"),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(fake_gps(&mut n).interval.get(), 10);
}

#[test]
fn gps_fix_sets_clock_position_and_blocks_phone_time() {
    use crate::gps::GpsFix;
    let mut n = Node::new(41);
    let gps_time = 1_795_000_000u32;
    fake_gps(&mut n).available.set(true);
    fake_gps(&mut n).enabled.set(true);
    n.t = 4_000;
    // The fix was validated 3 s before the role looks at it: the clock gets the aged time.
    fake_gps(&mut n).fix.set(Some(GpsFix {
        lat_ndeg: 48_117_300_000,
        lon_ndeg: -11_516_666_667,
        alt_cm: 54_540,
        sats: 8,
        utc: Some(gps_time),
        at_ms: 1_000,
        approved: None,
    }));
    n.step();
    assert_eq!(n.rig.rtc.0, gps_time + 3);
    let p = &n.role.h().prefs;
    assert!((p.node_lat - 48.1173).abs() < 1e-9 && (p.node_lon + 11.516_666_667).abs() < 1e-9);
    assert!(fake_gps(&mut n).fix.take().is_none());
    // While the GPS has set the clock a phone's time is answered OK and ignored.
    fake_gps(&mut n).synced.set(true);
    let mut st = vec![CMD_SET_DEVICE_TIME];
    st.extend_from_slice(&(gps_time + 5_000).to_le_bytes());
    assert_eq!(n.one(&st), [RESP_CODE_OK]);
    assert_eq!(n.rig.rtc.0, gps_time + 3);
    fake_gps(&mut n).synced.set(false);
    assert_eq!(n.one(&st), [RESP_CODE_OK]);
    assert_eq!(n.rig.rtc.0, gps_time + 5_000);

    // A fix without a date, or with one before 2025, moves the position but not the clock.
    for utc in [None, Some(1_700_000_000)] {
        let before = n.rig.rtc.0;
        let at_ms = n.t;
        fake_gps(&mut n).fix.set(Some(GpsFix {
            lat_ndeg: 1_000_000_000,
            lon_ndeg: 2_000_000_000,
            utc,
            at_ms,
            ..GpsFix::default()
        }));
        n.step();
        assert_eq!(n.rig.rtc.0, before, "{utc:?}");
        assert!((n.role.h().prefs.node_lat - 1.0).abs() < 1e-9);
    }
}

/// The GPS position goes into the self advert only when the location policy says so: with the
/// default prefs (`advert.loc none`) a fix moves `node_lat`/`node_lon` but no advert carries it.
#[test]
fn a_gps_fix_stays_out_of_the_advert_unless_the_policy_shares_it() {
    use crate::gps::GpsFix;
    use meshcore::advert::AdvertDataParser;
    fn self_advert(n: &mut Node) -> AdvertDataParser<'static> {
        n.radio().tx_log.clear();
        assert_eq!(n.one(&[CMD_SEND_SELF_ADVERT, 0]), [RESP_CODE_OK]);
        n.t += 10;
        n.step();
        let sent = n.radio().tx_log.pop_front().expect("advert on air");
        let mut p = meshcore::packet::Packet::new();
        p.read_from(&sent).expect("packet");
        assert_eq!(p.payload_type(), meshcore::consts::PAYLOAD_TYPE_ADVERT);
        // Public key, timestamp and signature, then the app data.
        let app = p.payload[100..usize::from(p.payload_len)].to_vec();
        AdvertDataParser::parse(Vec::leak(app)).expect("app data")
    }
    let mut n = Node::new(44);
    assert_eq!(
        n.role.h().prefs.advert_loc_policy,
        crate::prefs::ADVERT_LOC_NONE
    );
    fake_gps(&mut n).available.set(true);
    fake_gps(&mut n).enabled.set(true);
    let at_ms = n.t;
    fake_gps(&mut n).fix.set(Some(GpsFix {
        lat_ndeg: 48_117_300_000,
        lon_ndeg: 11_516_666_667,
        sats: 8,
        at_ms,
        ..GpsFix::default()
    }));
    n.step();
    assert!((n.role.h().prefs.node_lat - 48.1173).abs() < 1e-9);
    let a = self_advert(&mut n);
    assert!(
        !a.has_lat_lon(),
        "location in an advert with advert.loc none"
    );
    // With the policy set to share it, the same position goes out.
    n.role.h().prefs.advert_loc_policy = crate::prefs::ADVERT_LOC_PREFS;
    let a = self_advert(&mut n);
    assert!(a.has_lat_lon());
    assert_eq!(a.lat_e6(), 48_117_300);
}

#[test]
fn gps_fix_reaches_the_app_in_self_info_and_self_telemetry() {
    use crate::cli::{GpsInfo, GpsState};
    use crate::gps::GpsFix;
    let mut n = Node::new(44);
    let t = n.t;
    let g = fake_gps(&mut n);
    g.available.set(true);
    g.enabled.set(true);
    // The receiver's validated fix: Sydney, -33.8688 / 151.2093.
    let (lat_ndeg, lon_ndeg) = (-33_868_800_000_i64, 151_209_300_000_i64);
    g.info.set(Some(GpsInfo {
        state: GpsState::Standby,
        satellites: 8,
        last_fix_age_s: 5,
        next_search_s: 100,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: Some((lat_ndeg, lon_ndeg)),
    }));
    g.fix.set(Some(GpsFix {
        lat_ndeg,
        lon_ndeg,
        sats: 8,
        at_ms: t,
        ..GpsFix::default()
    }));
    n.step();
    // APP_START: the live fix, in micro-degrees.
    let r = n.one(&[CMD_APP_START, 1, 0, 0, 0, 0, 0, 0, b'm', b'c']);
    let s = SelfInfo::decode(&r).expect("self info");
    assert_eq!(
        (s.lat, s.lon),
        (-33_868_800, 151_209_300),
        "SELF_INFO position"
    );
    // Self telemetry with every permission: the GPS record, 0.0001 deg in 3 bytes each.
    let r = n.one(&[CMD_SEND_TELEMETRY_REQ, 0, 0, 0]);
    assert_eq!(&r[12..14], &[1, 136], "{r:02x?}");
    assert_eq!(&r[14..17], &[0xFA, 0xD5, 0x00], "lat -338688");
    assert_eq!(&r[17..20], &[0x17, 0x12, 0x9D], "lon 1512093");
}

#[test]
fn gps_device_switch_is_saved_in_the_prefs() {
    let mut n = Node::new(42);
    fake_gps(&mut n).toggle.set(Some(false));
    n.role.h().prefs.gps_enabled = 1;
    let fx = n.step();
    assert!(fx.save.contains(SaveMask::PREFS));
    assert_eq!(n.role.h().prefs.gps_enabled, 0);
    // Reported once.
    assert!(!n.step().save.contains(SaveMask::PREFS));
}

#[test]
fn gps_position_in_self_telemetry_only_with_a_fix_and_permission() {
    use crate::cli::{GpsInfo, GpsState};
    let mut n = Node::new(43);
    let g = fake_gps(&mut n);
    g.available.set(true);
    g.enabled.set(true);
    // On but no fix yet: battery and temperature only, never a 0, 0 position.
    let r = n.one(&[CMD_SEND_TELEMETRY_REQ, 0, 0, 0]);
    assert!(!r[8..].windows(2).any(|w| w == [1, 136]), "{r:02x?}");
    let g = fake_gps(&mut n);
    g.info.set(Some(GpsInfo {
        state: GpsState::Standby,
        satellites: 8,
        last_fix_age_s: 5,
        next_search_s: 100,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: Some((48_117_300_000, 11_516_666_667)),
    }));
    g.state.set(crate::gps::GpsState {
        alt_cm: 54_540,
        ..Default::default()
    });
    n.step();
    let fresh = fake_gps(&mut n).fresh.get();
    let r = n.one(&[CMD_SEND_TELEMETRY_REQ, 0, 0, 0]);
    // Voltage (4 bytes), then the GPS record: 0.0001 deg and 0.01 m in 3 bytes each.
    assert_eq!(&r[12..14], &[1, 136], "{r:02x?}");
    assert_eq!(&r[14..17], &[0x07, 0x57, 0x95]); // 481173
    assert_eq!(&r[17..20], &[0x01, 0xC1, 0xDF]); // 115167
    assert_eq!(&r[20..23], &[0x00, 0xD5, 0x0C]); // 54540
    // The request asked the receiver for a fresher fix (at the next step).
    n.step();
    assert!(fake_gps(&mut n).fresh.get() > fresh);
    // Switched off: no position.
    fake_gps(&mut n).enabled.set(false);
    n.step();
    let r = n.one(&[CMD_SEND_TELEMETRY_REQ, 0, 0, 0]);
    assert!(!r[8..].windows(2).any(|w| w == [1, 136]));
}

#[test]
fn environment_records_sit_between_gps_and_mcu_temperature_with_the_permission_bit() {
    use crate::cli::{GpsInfo, GpsState};
    use crate::environment::{EnvReading, EnvSlot, TELEM_PERM_ENVIRONMENT};
    let mut n = Node::new(44);
    let g = fake_gps(&mut n);
    g.available.set(true);
    g.enabled.set(true);
    g.info.set(Some(GpsInfo {
        state: GpsState::Standby,
        satellites: 8,
        last_fix_age_s: 5,
        next_search_s: 100,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: Some((48_117_300_000, 11_516_666_667)),
    }));
    n.rig.board.env = Some([
        EnvSlot {
            present: true,
            last: Some((
                EnvReading {
                    temperature_c: Some(20.0),
                    humidity_pct: Some(50.0),
                    ..Default::default()
                },
                0,
            )),
        },
        EnvSlot::EMPTY,
    ]);
    n.step();
    let r = n.one(&[CMD_SEND_TELEMETRY_REQ, 0, 0, 0]);
    // Voltage (4), GPS (11) on channel 1, then channel 2 temperature and humidity, then the MCU
    // temperature on channel 1: the GPS record is not doubled.
    assert_eq!(&r[8..12], &[1, 116, 0x01, 0x90], "{r:02x?}");
    assert_eq!(&r[12..14], &[1, 136]);
    assert_eq!(&r[23..27], &[2, 103, 0, 200]);
    assert_eq!(&r[27..30], &[2, 104, 100]);
    assert_eq!(&r[30..34], &[1, 103, 0, 250]);
    assert_eq!(r.len(), 34, "{r:02x?}");
    // Without the environment bit nothing of the sensors shows.
    let mut buf = [0u8; 200];
    let k = n
        .role
        .h()
        .self_telemetry(crate::roles::companion::handler::TELEM_PERM_BASE, &mut buf);
    assert!(!buf[..k].windows(2).any(|w| w == [2, 103]));
    assert_eq!(k, 8);
    let k = n.role.h().self_telemetry(TELEM_PERM_ENVIRONMENT, &mut buf);
    assert_eq!(k, 4 + 4 + 3 + 4);
}

// ---- low battery (app/PowerPolicy.cpp) ---------------------------------------------------------

/// Steps a node at 30 s intervals from `from`, `n` times; the effects of each step.
fn low_battery_steps(node: &mut Node, from: u32, n: u32) -> Vec<Effects> {
    (0..n)
        .map(|i| {
            node.t = from + i * 30_000;
            node.step()
        })
        .collect()
}

#[test]
fn low_battery_powers_off_on_the_third_low_reading() {
    let mut n = Node::new(40);
    // The first sample was taken at boot with a full cell; the next ones are 30 s apart.
    assert_eq!(n.role.prefs().auto_shutdown_mv, 3200);
    n.rig.board.battery_mv = Some(3100);
    n.rig.board.external_powered = Some(false);
    let fx = low_battery_steps(&mut n, 30_000, 3);
    assert_eq!(
        fx.iter().map(|f| f.low_battery).collect::<Vec<_>>(),
        [false, false, true]
    );
    // The role flushes its lazy writes with the halt, and goes quiet afterwards.
    assert!(n.role.halt_pending);
    let more = low_battery_steps(&mut n, 120_000, 2);
    assert!(more.iter().all(|f| !f.low_battery));
}

#[test]
fn low_battery_is_a_driver_halt_with_the_low_voltage_reason() {
    big_stack(|| {
        let mut n = Node::new(41);
        n.rig.board.battery_mv = Some(3000);
        let Node { role, mut rig, .. } = *n;
        let mut drv = Box::new(Driver::new(*role));
        // Sampled at boot (t = 0); readings at 30, 60 and 90 s are the three low ones.
        for t in [30_000, 60_000, 90_000] {
            rig.clock.set(t);
            assert_eq!(drv.step(MeshEvent::TIMER, &mut rig.sys()).halt, None);
        }
        // The driver armed the halt REBOOT_DELAY_MS later and the loop wakes for it.
        let at = 90_000 + crate::role::REBOOT_DELAY_MS;
        assert_eq!(drv.next_wake(90_000), Some(at));
        rig.clock.set(at - 1);
        assert_eq!(drv.step(MeshEvent::TIMER, &mut rig.sys()).halt, None);
        rig.clock.set(at);
        assert_eq!(
            drv.step(MeshEvent::TIMER, &mut rig.sys()).halt,
            Some(Halt::LowBattery)
        );
    });
}

#[test]
fn low_battery_never_cuts_external_or_unknown_power_or_a_missing_cell() {
    // External power, unknown external power (treated as external), no battery reading and a
    // dead-cell reading under 2 V ("no battery") all stay up.
    for (mv, ext) in [
        (Some(3000), Some(true)),
        (Some(3000), None),
        (None, Some(false)),
        (Some(1500), Some(false)),
    ] {
        let mut n = Node::new(42);
        n.rig.board.battery_mv = mv;
        n.rig.board.external_powered = ext;
        let fx = low_battery_steps(&mut n, 30_000, 6);
        assert!(fx.iter().all(|f| !f.low_battery), "{mv:?} {ext:?}");
        assert!(!n.role.halt_pending);
    }
}

#[test]
fn low_battery_is_off_without_auto_shutdown() {
    let mut n = Node::new(43);
    n.rig.board.battery_mv = Some(3000);
    n.role.caps.as_mut().expect("booted").auto_shutdown = false;
    assert!(
        low_battery_steps(&mut n, 30_000, 6)
            .iter()
            .all(|f| !f.low_battery)
    );
    // A cutoff of 0 is off as well.
    let mut n = Node::new(44);
    n.rig.board.battery_mv = Some(3000);
    n.role.h().prefs.auto_shutdown_mv = 0;
    assert!(
        low_battery_steps(&mut n, 30_000, 6)
            .iter()
            .all(|f| !f.low_battery)
    );
}

#[test]
fn low_battery_tick_is_a_deadline() {
    let n = Node::new(45);
    // Sampled at boot (t = 0): the next sample is due 30 s later.
    let d = n.role.next_deadline(1_000);
    assert!(d.is_some_and(|t| t <= 30_000));
}

#[test]
fn ui_snapshot_lists_heard_adverts_newest_first_with_clean_names() {
    use crate::role::Role;
    use crate::ui::UiSnap;
    let (_a, mut b) = pair();
    let h = b.role.zc.inner_mut().handler_mut();
    h.advert_paths =
        [super::handler::AdvertPathEntry::EMPTY; super::handler::ADVERT_PATH_TABLE_SIZE];
    let heard = [
        (T0_RTC + 10, "\u{1F98A} AS Contrab".as_bytes()),
        (T0_RTC + 90, b"Newest"),
        (T0_RTC + 50, "Caf\u{E9} Node With Long Name".as_bytes()),
        (T0_RTC + 30, b""),
        (T0_RTC + 70, b"Fourth"),
        (T0_RTC + 5, b"Oldest"),
    ];
    for (e, (t, name)) in h.advert_paths.iter_mut().zip(heard) {
        e.recv_timestamp = t;
        e.name[..name.len()].copy_from_slice(name);
    }
    let mut snap = UiSnap::default();
    b.role.ui_snapshot(&mut snap, T0_RTC + 100);
    let rows: std::vec::Vec<(&str, u32)> = (0..usize::from(snap.recent_count))
        .map(|i| (snap.recent_name(i), snap.recent[i].age_s))
        .collect();
    // The nameless entry is skipped, the fifth-newest does not fit; ages are against the
    // receive time; names are plain ASCII cut at 15 characters.
    assert_eq!(
        rows,
        [("Newest", 10), ("Fourth", 30), ("Cafe Node With ", 50)]
    );
    // A clock that went back clamps the age to 0.
    b.role.ui_snapshot(&mut snap, T0_RTC);
    assert!(
        snap.recent[..usize::from(snap.recent_count)]
            .iter()
            .all(|r| r.age_s == 0)
    );
}

// ---- ZephCore 1.18.3 command checks ------------------------------------------------------------

/// The stored advert timestamp of `key`, from `CMD_GET_CONTACT_BY_KEY`.
fn advert_ts(n: &mut Node, key: &[u8; 32]) -> u32 {
    let r = n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, key));
    let at = 1 + 32 + 3 + 64 + 32;
    u32::from_le_bytes([r[at], r[at + 1], r[at + 2], r[at + 3]])
}

#[test]
fn the_app_never_lowers_a_contacts_advert_timestamp() {
    let mut n = Node::new(9);
    let k = some_key(150);
    let with_ts = |ts: u32| {
        let mut f = contact_bytes(k, b"alice", None);
        let at = 1 + 32 + 3 + 64 + 32;
        f[at..at + 4].copy_from_slice(&ts.to_le_bytes());
        f
    };
    assert_eq!(n.one(&with_ts(500)), [RESP_CODE_OK]);
    assert_eq!(advert_ts(&mut n, &k), 500);
    // Lower: the update applies, the advert replay guard keeps its mark.
    assert_eq!(n.one(&with_ts(3)), [RESP_CODE_OK]);
    assert_eq!(advert_ts(&mut n, &k), 500);
    // Higher: raised.
    assert_eq!(n.one(&with_ts(900)), [RESP_CODE_OK]);
    assert_eq!(advert_ts(&mut n, &k), 900);
}

#[test]
fn tuning_refuses_an_airtime_factor_over_nine() {
    let mut n = Node::new(9);
    let tune = |af_x1000: u32| {
        let mut t = vec![CMD_SET_TUNING_PARAMS];
        t.extend_from_slice(&0u32.to_le_bytes());
        t.extend_from_slice(&af_x1000.to_le_bytes());
        t
    };
    assert_eq!(n.one(&tune(9000)), [RESP_CODE_OK]);
    assert_eq!(n.one(&tune(9001)), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    assert_eq!(
        n.one(&tune(u32::MAX)),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
    assert_eq!(
        n.role.prefs().airtime_factor,
        9.0,
        "the refused value is not kept"
    );
}

#[test]
fn small_order_keys_are_refused_at_the_command() {
    let mut n = Node::new(9);
    let mut one = [0u8; 32];
    one[0] = 1; // the identity point
    for k in [[0u8; 32], one] {
        assert_eq!(
            n.one(&contact_bytes(k, b"evil", None)),
            [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
        );
        let mut anon = key_cmd(CMD_SEND_ANON_REQ, &k);
        anon.push(1);
        assert_eq!(n.one(&anon), [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
    }
    assert_eq!(
        n.cmd(&[CMD_GET_CONTACTS])[0],
        [RESP_CODE_CONTACTS_START, 0, 0, 0, 0]
    );
}

#[test]
fn set_radio_params_takes_the_narrow_bandwidths_and_refuses_others() {
    let mut n = Node::new(9);
    let radio = |bw_hz: u32| {
        let mut f = vec![CMD_SET_RADIO_PARAMS];
        f.extend_from_slice(&869_525u32.to_le_bytes());
        f.extend_from_slice(&bw_hz.to_le_bytes());
        f.extend_from_slice(&[8, 5]);
        f
    };
    for ok in [7_800, 10_400, 15_600, 20_800, 31_250, 41_700, 62_500] {
        assert_eq!(n.one(&radio(ok)), [RESP_CODE_OK], "{ok} Hz");
    }
    for bad in [100_000, 42_000, 6_900, 600_000] {
        assert_eq!(
            n.one(&radio(bad)),
            [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG],
            "{bad} Hz"
        );
    }
}

// ---- v-contact ---------------------------------------------------------------------------------

use super::vcontact::{VC_CONFIRM_DELAY_MS, VC_SHUTDOWN_GRACE_MS, VContact};

/// A companion with the v-contact on (the default), an app session started and its first message
/// sync done (so `MSG_WAITING` prompts are no longer held).
fn vc_node(seed: u64) -> Box<Node> {
    let mut n = Node::boot_on(seed, vc_store(), 0).0;
    n.rig.link.connect();
    n.step();
    vc_session(&mut n);
    n
}

/// `CMD_APP_START`, then a message sync to its end.
fn vc_session(n: &mut Node) {
    n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
    while n.cmd(&[CMD_SYNC_NEXT_MESSAGE]) != [vec![RESP_CODE_NO_MORE_MESSAGES]] {}
}

/// The texts of the queued v-contact messages (v2 layout: the text starts at byte 13), read with
/// message syncs.
fn vc_messages(n: &mut Node) -> Vec<std::string::String> {
    let vk = n.role.vc.pubkey;
    let mut out = Vec::new();
    loop {
        let r = n.cmd(&[CMD_SYNC_NEXT_MESSAGE]);
        let f = r.last().expect("a reply");
        if f[0] == RESP_CODE_NO_MORE_MESSAGES {
            return out;
        }
        assert_eq!(f[0], RESP_CODE_CONTACT_MSG_RECV);
        assert_eq!(&f[1..7], &vk[..6], "from the v-contact");
        assert_eq!((f[7], f[8]), (0xFF, TXT_TYPE_PLAIN));
        out.push(std::string::String::from_utf8(f[13..].to_vec()).expect("text"));
    }
}

/// `SEND_TXT_MSG` to the v-contact.
fn vc_chat(n: &Node, attempt: u8, ts: u32, text: &[u8]) -> Vec<u8> {
    let mut f = send_txt(&n.role.vc.pubkey, TXT_TYPE_PLAIN, ts, text);
    f[2] = attempt;
    f
}

fn sent_frame(tag: u32) -> Vec<u8> {
    let mut f = vec![RESP_CODE_SENT, 0];
    f.extend_from_slice(&tag.to_le_bytes());
    f.extend_from_slice(&3000u32.to_le_bytes());
    f
}

fn confirm_frame(ack: u32) -> Vec<u8> {
    let mut f = vec![PUSH_CODE_SEND_CONFIRMED];
    f.extend_from_slice(&ack.to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f
}

/// Runs `n` for `ms` in 10 ms steps and returns what reached the app.
fn vc_run(n: &mut Node, ms: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for _ in 0..ms / 10 {
        n.t += 10;
        n.step();
        out.extend(n.drain());
    }
    out
}

#[test]
fn vcontact_key_is_derived_from_the_identity() {
    let n = vc_node(60);
    assert_eq!(
        n.role.vc.pubkey,
        VContact::derive_key(n.role.mesh.self_id())
    );
    assert_ne!(n.role.vc.pubkey, n.pub_key());
    assert_eq!(
        n.role.vc.lastmod, T0_RTC,
        "stamped at boot: the clock was valid"
    );
}

#[test]
fn vcontact_frames_are_answered_and_never_reach_the_radio() {
    let mut n = vc_node(61);
    let vk = n.role.vc.pubkey;
    let ts = T0_RTC + 5;

    // Chat: SENT with the app's ack, MSG_WAITING for the reply, the confirm 300 ms later.
    let ack = VContact::delivery_ack(ts.to_le_bytes(), 0, b"ver", &n.pub_key());
    let r = n.cmd(&vc_chat(&n, 0, ts, b"ver"));
    assert_eq!(r, [sent_frame(ack), vec![PUSH_CODE_MSG_WAITING]]);

    // Lookup by key, advert path (direct, lastmod), reset path, flags, telemetry.
    let r = n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &vk));
    let c = ContactFrame::decode_update(&r, 0, 0, 0).expect("contact");
    assert_eq!(
        (c.code, c.pub_key, c.out_path_len),
        (RESP_CODE_CONTACT, vk, 0)
    );
    assert_eq!(c.name[0], b'v');
    assert_eq!(&c.name[1..9], &n.role.prefs().node_name[..8]);
    let mut ap = vec![CMD_GET_ADVERT_PATH, 0];
    ap.extend_from_slice(&vk[..7]);
    let mut want = vec![RESP_CODE_ADVERT_PATH];
    want.extend_from_slice(&T0_RTC.to_le_bytes());
    want.push(0);
    assert_eq!(n.one(&ap), want);
    assert_eq!(n.one(&key_cmd(CMD_RESET_PATH, &vk)), [RESP_CODE_OK]);
    let mut tel = vec![CMD_SEND_TELEMETRY_REQ, 0, 0, 0];
    tel.extend_from_slice(&vk);
    let r = n.cmd(&tel);
    assert_eq!(r.len(), 2);
    assert_eq!((r[0][0], r[0][1], r[0].len()), (RESP_CODE_SENT, 0, 10));
    assert_ne!(&r[0][2..6], &[0; 4], "a tag, never 0");
    assert_eq!(r[1][0], PUSH_CODE_TELEMETRY_RESPONSE);
    assert_eq!(&r[1][2..8], &vk[..6]);
    assert_eq!(&r[1][8..12], &[1, 0x74, 0x01, 0x90], "LPP voltage 4.00 V");

    // Nothing was ever queued for the radio, and nothing goes out later.
    vc_run(&mut n, 5000);
    let now = n.t;
    assert!(n.radio().tx_log.is_empty());
    assert_eq!(n.role.mesh.dispatcher().pool().outbound_count(now), 0);
    // The same frames for a key that is no contact fail the normal way.
    let other = some_key(5);
    assert_eq!(
        n.one(&send_txt(&other, TXT_TYPE_PLAIN, ts, b"ver")),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    assert_eq!(
        n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &other)),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
}

#[test]
fn vcontact_confirm_is_held_300_ms_and_flushed_by_the_next_send() {
    let mut n = vc_node(62);
    let ts = T0_RTC + 7;
    let ack = VContact::delivery_ack(ts.to_le_bytes(), 1, b"get role", &n.pub_key());
    let sent_at = n.t;
    n.cmd(&vc_chat(&n, 1, ts, b"get role"));
    // The loop wakes for it.
    let wake = crate::role::Role::next_deadline(&*n.role, n.t).expect("a deadline");
    assert!(wake.wrapping_sub(n.t) <= VC_CONFIRM_DELAY_MS);
    assert_eq!(n.role.vc.confirm_due(), Some(sent_at + VC_CONFIRM_DELAY_MS));
    n.t = sent_at + VC_CONFIRM_DELAY_MS - 1;
    n.step();
    assert!(n.drain().is_empty(), "not before 300 ms");
    n.t += 1;
    n.step();
    assert_eq!(n.drain(), [confirm_frame(ack)]);

    // A second send flushes the first confirm right after its own SENT.
    let (t1, t2) = (ts + 1, ts + 2);
    let a1 = VContact::delivery_ack(t1.to_le_bytes(), 0, b"ver", &n.pub_key());
    let a2 = VContact::delivery_ack(t2.to_le_bytes(), 0, b"ver", &n.pub_key());
    n.cmd(&vc_chat(&n, 0, t1, b"ver"));
    let r = n.cmd(&vc_chat(&n, 0, t2, b"ver"));
    assert_eq!(&r[..2], &[sent_frame(a2), confirm_frame(a1)]);

    // APP_START drops a held confirm.
    let r = n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
    assert_eq!(r.len(), 1);
    assert!(!n.role.vc.confirm_pending());
    assert!(
        vc_run(&mut n, 1000)
            .iter()
            .all(|f| f[0] != PUSH_CODE_SEND_CONFIRMED)
    );
}

#[test]
fn vcontact_chat_runs_the_cli_once_per_timestamp() {
    let mut n = vc_node(63);
    let ts = T0_RTC + 9;
    // The first character is lower-cased (a phone's capital); the ack covers the text as sent.
    let ack = VContact::delivery_ack(ts.to_le_bytes(), 0, b"Get role", &n.pub_key());
    assert_eq!(n.cmd(&vc_chat(&n, 0, ts, b"Get role"))[0], sent_frame(ack));
    // A resend (same timestamp, any attempt or text): acked again (the first confirm, still
    // held, goes first), not run again.
    let ack2 = VContact::delivery_ack(ts.to_le_bytes(), 1, b"ver", &n.pub_key());
    assert_eq!(
        n.cmd(&vc_chat(&n, 1, ts, b"ver")),
        [sent_frame(ack2), confirm_frame(ack)]
    );
    // Timestamp 0 is never remembered: both run.
    n.cmd(&vc_chat(&n, 0, 0, b"get role"));
    n.cmd(&vc_chat(&n, 0, 0, b"get role"));
    assert_eq!(
        vc_messages(&mut n),
        ["> companion", "> companion", "> companion"]
    );
    // An unknown command is answered as the CLI answers it.
    n.cmd(&vc_chat(&n, 0, ts + 1, b"nonsense"));
    assert_eq!(vc_messages(&mut n), ["Unknown command"]);

    // CLI data and CLI command types are taken; signed plain is not.
    for (ty, want) in [
        (meshcore::txt::TXT_TYPE_CLI_DATA, RESP_CODE_SENT),
        (3, RESP_CODE_SENT),
    ] {
        let mut f = vc_chat(&n, 0, ts + 10 + u32::from(ty), b"get role");
        f[1] = ty;
        assert_eq!(n.cmd(&f)[0][0], want);
    }
    let mut f = vc_chat(&n, 0, ts + 20, b"get role");
    f[1] = 2;
    assert_eq!(n.cmd(&f), [vec![RESP_CODE_ERR, ERR_CODE_UNSUPPORTED_CMD]]);
    // A frame without text is not the v-contact's: the normal handler refuses it.
    assert_eq!(
        n.one(&vc_chat(&n, 0, ts + 21, b"")),
        [RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]
    );
}

/// With a TCP port in the image, a v-contact CLI reply that carries a secret is withheld: it
/// would become a message any connected app (a TCP client too) can sync.
#[test]
fn vcontact_withholds_secrets_in_a_wifi_image() {
    let mut build = cfg();
    build.cli_caps.companion_wifi = true;
    let mut n = Node::boot_with(65, vc_store(), 0, &build).0;
    n.rig.link.connect();
    n.step();
    vc_session(&mut n);
    n.cmd(&vc_chat(&n, 0, T0_RTC + 5, b"get prv.key"));
    assert_eq!(vc_messages(&mut n), [crate::cli::REFUSED_OVER_WIFI]);
    n.cmd(&vc_chat(&n, 0, T0_RTC + 6, b"set wifi.pwd hunter22"));
    vc_messages(&mut n);
    n.cmd(&vc_chat(&n, 0, T0_RTC + 7, b"get wifi.pwd"));
    assert_eq!(vc_messages(&mut n), [crate::cli::REFUSED_OVER_WIFI]);
    n.cmd(&vc_chat(&n, 0, T0_RTC + 8, b"get role"));
    assert_eq!(vc_messages(&mut n), ["> companion"]);

    // Without the port the key comes back as before.
    let mut m = vc_node(66);
    m.cmd(&vc_chat(&m, 0, T0_RTC + 5, b"get prv.key"));
    let got = vc_messages(&mut m);
    assert!(got.len() == 1 && got[0].len() > 64, "{got:?}");
}

#[test]
fn vcontact_flags_are_kept_in_the_prefs_only() {
    let mut n = vc_node(64);
    let vk = n.role.vc.pubkey;
    let mut f = contact_bytes(vk, b"ignored", None);
    f[34] = 0x01;
    n.drain();
    assert!(n.rig.link.push_rx(&f));
    let fx = n.step();
    assert_eq!(n.drain(), [vec![RESP_CODE_OK]]);
    assert!(fx.save.contains(SaveMask::PREFS));
    assert_eq!(n.role.prefs().v_contact_flags, 1);
    assert_eq!(n.role.num_contacts(), 0, "never into the table");
    // 33 and 34 bytes: OK, nothing changes.
    assert_eq!(n.one(&f[..33]), [RESP_CODE_OK]);
    assert_eq!(n.one(&f[..34]), [RESP_CODE_OK]);
    assert_eq!(n.role.prefs().v_contact_flags, 1);
    let r = n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &vk));
    assert_eq!(r[34], 1, "the flags byte of the contact frame");
}

#[test]
fn vcontact_remove_hides_it_for_the_session() {
    let mut n = vc_node(65);
    let vk = n.role.vc.pubkey;
    let dump = |n: &mut Node| n.cmd(&[CMD_GET_CONTACTS]);
    let r = dump(&mut n);
    assert_eq!(r[0], [RESP_CODE_CONTACTS_START, 1, 0, 0, 0]);
    assert_eq!(&r[1][1..33], &vk);
    assert_eq!(r[2][0], RESP_CODE_END_OF_CONTACTS);

    assert_eq!(n.one(&key_cmd(CMD_REMOVE_CONTACT, &vk)), [RESP_CODE_OK]);
    assert_eq!(
        dump(&mut n),
        [
            vec![RESP_CODE_CONTACTS_START, 0, 0, 0, 0],
            vec![RESP_CODE_END_OF_CONTACTS, 0, 0, 0, 0]
        ]
    );
    // Chat still works; its reply is queued without a prompt.
    let r = n.cmd(&vc_chat(&n, 0, T0_RTC + 3, b"get role"));
    assert_eq!(r.len(), 1, "SENT only, no MSG_WAITING: {r:02x?}");
    assert_eq!(n.role.handler().offline_queue_len(), 1);
    // The next session brings it back.
    vc_session(&mut n);
    assert_eq!(dump(&mut n)[0], [RESP_CODE_CONTACTS_START, 1, 0, 0, 0]);
}

#[test]
fn vcontact_off_is_not_intercepted_and_set_pushes_delete_and_advert() {
    let mut n = vc_node(66);
    let vk = n.role.vc.pubkey;
    let cli = |n: &mut Node, line: &[u8]| {
        let mut f = vec![CMD_RUN_CLI_COMMAND];
        f.extend_from_slice(line);
        n.cmd(&f)
    };
    n.role.h().prefs.v_contact_flags = 3;
    let r = cli(&mut n, b"set v.contact off");
    let mut del = vec![PUSH_CODE_CONTACT_DELETED];
    del.extend_from_slice(&vk);
    assert_eq!(r[0], del);
    assert_eq!(n.role.prefs().v_contact_flags, 0, "the app dropped them");
    assert_eq!(
        n.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &vk)),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
    assert_eq!(
        n.cmd(&[CMD_GET_CONTACTS])[0],
        [RESP_CODE_CONTACTS_START, 0, 0, 0, 0]
    );
    // The same state again pushes nothing.
    assert_eq!(cli(&mut n, b"set v.contact off").len(), 1);
    let r = cli(&mut n, b"set v.contact on");
    assert_eq!((r[0][0], &r[0][1..33]), (PUSH_CODE_NEW_ADVERT, &vk[..]));
    assert_eq!(r[0][34], 0, "flags 0");
}

#[test]
fn vcontact_rename_pushes_an_advert_before_the_ok() {
    let mut n = vc_node(67);
    n.rig.rtc = ManualRtc(T0_RTC + 50);
    let mut f = vec![CMD_SET_ADVERT_NAME];
    f.extend_from_slice(b"Renamed");
    let r = n.cmd(&f);
    assert_eq!(r.len(), 2);
    assert_eq!(r[0][0], PUSH_CODE_NEW_ADVERT);
    assert_eq!(&r[0][100..109], b"vRenamed\0");
    assert_eq!(r[1], [RESP_CODE_OK]);
    assert_eq!(n.role.vc.lastmod, T0_RTC + 50);
}

#[test]
fn vcontact_is_rekeyed_on_private_key_import() {
    let mut n = vc_node(68);
    let old = n.role.vc.pubkey;
    n.role.h().prefs.v_contact_flags = 1;
    // A key that passes validation (as in `private_key_export_import`).
    let other = LocalIdentity::generate(&mut TestCrypto(XorShiftRng(77)));
    let mut f = vec![CMD_IMPORT_PRIVATE_KEY];
    f.extend_from_slice(&other.export()[..64]);
    n.drain();
    assert!(n.rig.link.push_rx(&f));
    let fx = n.step();
    let r = n.drain();
    let new = VContact::derive_key(&other);
    assert_ne!(new, old);
    assert_eq!(n.pub_key(), other.identity().pub_key, "{r:02x?}");
    assert_eq!(n.role.vc.pubkey, new);
    let mut del = vec![PUSH_CODE_CONTACT_DELETED];
    del.extend_from_slice(&old);
    assert_eq!(r.len(), 3);
    assert_eq!(r[0], del, "the old key first");
    assert_eq!((r[1][0], &r[1][1..33]), (PUSH_CODE_NEW_ADVERT, &new[..]));
    assert_eq!(r[1][34], 0, "flags cleared");
    assert_eq!(r[2], [RESP_CODE_OK]);
    assert_eq!(n.role.prefs().v_contact_flags, 0);
    assert!(fx.save.contains(SaveMask::PREFS | SaveMask::IDENTITY));
}

#[test]
fn vcontact_waits_for_a_valid_clock_and_holds_notices() {
    let mut rig = Rig::new();
    rig.board.reset_reason = "PIN";
    let cfg = BootCfg {
        build_epoch: T0_RTC + 1000,
        ..cfg()
    };
    let mut n = Node::boot_rig(69, vc_store(), 0, &cfg, rig).0;
    n.rig.link.connect();
    n.step();
    vc_session(&mut n);
    // Not activated: no stamp, absent from the dump, the notice held.
    assert_eq!(n.role.vc.lastmod, 0);
    assert_eq!(n.role.vc.pending_len(), 1);
    assert_eq!(
        n.cmd(&[CMD_GET_CONTACTS])[0],
        [RESP_CODE_CONTACTS_START, 0, 0, 0, 0]
    );
    // Chat works meanwhile (its replies are not held).
    n.cmd(&vc_chat(&n, 0, 5, b"get role"));
    assert_eq!(vc_messages(&mut n), ["> companion"]);

    // The app sets the time: activated with an advert, the notice queued.
    let mut f = vec![CMD_SET_DEVICE_TIME];
    f.extend_from_slice(&(T0_RTC + 2000).to_le_bytes());
    let r = n.cmd(&f);
    assert_eq!(r[0], [RESP_CODE_OK]);
    assert_eq!(r[1][0], PUSH_CODE_NEW_ADVERT);
    assert_eq!(r[2], [PUSH_CODE_MSG_WAITING]);
    assert_eq!(n.role.vc.lastmod, T0_RTC + 2000);
    assert_eq!(vc_messages(&mut n), ["Restarted: PIN(reset button)"]);
}

#[test]
fn vcontact_boot_notice_reports_a_low_battery_shutdown() {
    let mut rig = Rig::new();
    rig.board.reset_reason = "LOWPOWER";
    rig.board.shutdown_reason = "Low Voltage";
    let mut n = Node::boot_rig(70, vc_store(), 0, &cfg(), rig).0;
    n.rig.link.connect();
    n.step();
    n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
    assert_eq!(vc_messages(&mut n), ["Last shutdown: low battery"]);
    // A quiet cause alone says nothing.
    let mut rig = Rig::new();
    rig.board.reset_reason = "LOWPOWER";
    let n = Node::boot_rig(70, vc_store(), 0, &cfg(), rig).0;
    assert_eq!(n.role.handler().offline_queue_len(), 0);
}

#[test]
fn vcontact_messages_count_as_unread_but_not_as_new_mail() {
    use crate::role::Role;
    use crate::ui::UiSnap;
    let mut n = vc_node(71);
    n.cmd(&vc_chat(&n, 0, T0_RTC + 1, b"get role"));
    let mut snap = UiSnap::default();
    n.role.ui_snapshot(&mut snap, T0_RTC);
    assert_eq!((snap.unread, snap.queued_total), (1, 0));
}

#[test]
fn battery_alert_goes_through_the_vcontact_only_when_it_is_on() {
    for on in [true, false] {
        let mut n = vc_node(72);
        n.role.h().prefs.v_contact_enabled = u8::from(on);
        n.role.h().prefs.auto_shutdown_mv = 0;
        n.role.h().prefs.v_battery_alert_mv = 3500;
        n.rig.board.battery_mv = Some(3400);
        n.rig.board.external_powered = Some(false);
        let fx = low_battery_steps(&mut n, 30_000, 3);
        assert!(fx.iter().all(|f| !f.low_battery));
        let want: &[&str] = if on {
            &["Battery low: 3400 mV (alert at 3500 mV)"]
        } else {
            &[]
        };
        n.role.h().prefs.v_contact_enabled = 1;
        assert_eq!(vc_messages(&mut n), want, "v-contact on: {on}");
    }
}

/// A board that cannot tell external power (every ESP32-S3 but the T-Deck) sends the alert, and
/// on two cells in series at the pack's own default.
#[test]
fn battery_alert_goes_out_where_external_power_is_unknown() {
    for (full, mv, want) in [
        (4190, 3400, "Battery low: 3400 mV (alert at 3500 mV)"),
        (8400, 6900, "Battery low: 6900 mV (alert at 7000 mV)"),
    ] {
        let mut n = vc_node(76);
        // As the ESP32-S3 images: no auto-shutdown, and the threshold a new node has.
        let caps = n.role.caps.as_mut().expect("booted");
        caps.auto_shutdown = false;
        caps.battery_full_mv = full;
        n.role.h().prefs.v_battery_alert_mv = crate::prefs::BATTERY_ALERT_BOARD_DEFAULT;
        n.rig.board.battery_mv = Some(mv);
        n.rig.board.external_powered = None;
        let fx = low_battery_steps(&mut n, 30_000, 6);
        assert!(fx.iter().all(|f| !f.low_battery));
        assert_eq!(vc_messages(&mut n), [want]);
    }
}

#[test]
fn low_battery_with_the_app_connected_says_so_then_powers_off_quietly() {
    let mut n = vc_node(73);
    n.rig.board.battery_mv = Some(3100);
    n.rig.board.external_powered = Some(false);
    let fx = low_battery_steps(&mut n, 30_000, 3);
    assert!(fx.iter().all(|f| !f.low_battery), "the grace runs first");
    assert!(n.drain().contains(&vec![PUSH_CODE_MSG_WAITING]));
    let decided = n.t;
    assert_eq!(
        crate::role::Role::next_deadline(&*n.role, decided)
            .map(|t| t <= decided + VC_SHUTDOWN_GRACE_MS),
        Some(true)
    );
    // The app fetches the notices during the grace (the default alert is at cutoff + 200 mV).
    assert_eq!(
        vc_messages(&mut n),
        [
            "Battery low: 3100 mV (alert at 3400 mV)",
            "Powering off: low battery"
        ]
    );
    n.t = decided + VC_SHUTDOWN_GRACE_MS - 1;
    assert!(!n.step().low_battery);
    n.t += 1;
    let fx = n.step();
    assert!(fx.low_battery && fx.low_battery_quiet);
    assert!(n.role.halt_pending);

    // Without an app: at once, and the reason is saved.
    let mut n = vc_node(74);
    n.rig.link.disconnect();
    n.rig.board.battery_mv = Some(3100);
    n.rig.board.external_powered = Some(false);
    let fx = low_battery_steps(&mut n, 30_000, 3);
    assert!(fx[2].low_battery && !fx[2].low_battery_quiet);
}

/// A `reboot` sent through the v-contact: its confirm reaches the app before the halt. There is
/// no gate on the pending confirm (ZephCore's `transportTxIdle`); the ordering holds by delay,
/// [`VC_CONFIRM_DELAY_MS`] being shorter than the driver's `REBOOT_DELAY_MS`, and this proves it.
#[test]
fn vcontact_reboot_confirms_before_the_halt() {
    big_stack(|| {
        let n = vc_node(75);
        let ts = T0_RTC + 11;
        let ack = VContact::delivery_ack(ts.to_le_bytes(), 0, b"reboot", &n.pub_key());
        let f = vc_chat(&n, 0, ts, b"reboot");
        let Node {
            role, mut rig, t, ..
        } = *n;
        let mut drv = Box::new(Driver::new(*role));
        assert!(rig.link.push_rx(&f));
        rig.clock.set(t);
        assert_eq!(drv.step(MeshEvent::LINK_RX, &mut rig.sys()).halt, None);
        let mut confirmed = false;
        let mut at = t;
        loop {
            while let Some(fr) = rig.link.pop_tx() {
                confirmed |= fr[..] == confirm_frame(ack)[..];
            }
            at = drv.next_wake(at).expect("a deadline");
            rig.clock.set(at);
            if drv.step(MeshEvent::TIMER, &mut rig.sys()).halt.is_some() {
                break;
            }
        }
        assert!(confirmed, "confirm sent before the halt");
        assert!(at >= t + crate::role::REBOOT_DELAY_MS);
    });
}

/// Through the driver: a low-battery power-off told to the app is the halt that saves no reason.
#[test]
fn notified_low_battery_is_a_driver_halt_without_a_reason() {
    big_stack(|| {
        let mut n = vc_node(76);
        n.rig.board.battery_mv = Some(3100);
        n.rig.board.external_powered = Some(false);
        let t0 = n.t;
        let Node { role, mut rig, .. } = *n;
        let mut drv = Box::new(Driver::new(*role));
        let mut at = t0;
        let halt = loop {
            at = drv.next_wake(at).expect("a deadline").max(at + 1);
            rig.clock.set(at);
            if let Some(h) = drv.step(MeshEvent::TIMER, &mut rig.sys()).halt {
                break h;
            }
            assert!(at < t0 + 200_000, "no halt");
        };
        assert_eq!(halt, Halt::LowBatteryNotified);
    });
}

/// The newest-message kind the UI shows comes from the last counted message: a v-contact reply
/// queued after a channel message leaves it at Channel.
#[test]
fn vcontact_reply_does_not_change_the_newest_kind() {
    use crate::role::Role;
    use crate::ui::{MsgKind, UiSnap};
    let mut n = vc_node(77);
    let mut snap = UiSnap::default();
    n.role.ui_snapshot(&mut snap, T0_RTC);
    assert_eq!(snap.newest, MsgKind::None);
    // A channel message as the mesh hook queues it (v3 layout: code, SNR, reserved, index ...).
    let ch = [
        RESP_CODE_CHANNEL_MSG_RECV_V3,
        0,
        0,
        0,
        0,
        0xFF,
        0,
        1,
        2,
        3,
        4,
        b'h',
        b'i',
    ];
    n.role.h().offline.push(&ch, &mut false);
    n.cmd(&vc_chat(&n, 0, T0_RTC + 1, b"get role"));
    n.role.ui_snapshot(&mut snap, T0_RTC);
    assert_eq!(
        (snap.unread, snap.queued_total, snap.newest),
        (2, 1, MsgKind::Channel)
    );
    // Only quiet messages waiting (the counted one was read): no new-mail kind.
    n.role.h().offline.confirm();
    n.role.h().offline.confirm();
    n.cmd(&vc_chat(&n, 0, T0_RTC + 2, b"get role"));
    n.role.ui_snapshot(&mut snap, T0_RTC);
    assert_eq!((snap.unread, snap.newest), (1, MsgKind::None));
}

// ---- find me -----------------------------------------------------------------------------------

/// Runs one CLI line over the app link and returns the reply text.
fn cli(n: &mut Node, line: &str) -> std::string::String {
    let mut f = vec![CMD_RUN_CLI_COMMAND];
    f.extend_from_slice(line.as_bytes());
    let r = n.one(&f);
    assert_eq!(r[0], RESP_CODE_CLI_REPLY, "{line}");
    std::string::String::from_utf8(r[1..].to_vec()).expect("utf-8 reply")
}

/// The first 8 key bytes as the CLI prints them (16 uppercase hex digits).
fn hex8(key: &[u8; 32]) -> std::string::String {
    key[..8].iter().map(|b| std::format!("{b:02X}")).collect()
}

fn find_until(n: &Node) -> u32 {
    Role::find_until_ms(&*n.role)
}

/// Every message queued for the app, as (txt_type, text).
fn app_messages(n: &mut Node) -> Vec<(u8, Vec<u8>)> {
    n.drain();
    let mut out = Vec::new();
    loop {
        let m = n.one(&[CMD_SYNC_NEXT_MESSAGE]);
        if m == [RESP_CODE_NO_MORE_MESSAGES] {
            return out;
        }
        let cm = ContactMsg::decode(&m).expect("contact message");
        out.push((cm.txt_type, cm.data.to_vec()));
    }
}

/// Runs both nodes for `ms` and reports whether `b` asked for a reboot.
fn run_watch_reboot(a: &mut Node, b: &mut Node, ms: u32) -> bool {
    let mut reboot = false;
    for _ in 0..ms / 10 {
        a.t += 10;
        b.t += 10;
        a.step();
        reboot |= b.step().reboot.is_some();
        while let Some(f) = a.radio().tx_log.pop_front() {
            b.radio().push_rx(&f, 32, -60);
        }
        while let Some(f) = b.radio().tx_log.pop_front() {
            a.radio().push_rx(&f, 32, -60);
        }
    }
    reboot
}

#[test]
fn find_beep_from_a_listed_contact_starts_the_alert_and_replies() {
    let (mut a, mut b) = pair();
    let a_hex = hex8(&a.pub_key());
    let b_hex = hex8(&b.pub_key());
    assert_eq!(cli(&mut b, &std::format!("set find.allow {a_hex}")), "OK");
    assert_eq!(cli(&mut a, "get find.last"), "> none");

    assert_eq!(cli(&mut a, &std::format!("find beep {b_hex}")), "OK");
    run(&mut a, &mut b, 4000);
    assert_ne!(find_until(&b), 0, "alert on");
    assert!(cli(&mut b, "get find").starts_with("> on left=11"));
    // Nothing reached the lost node's app: neither the command nor anything else.
    assert!(app_messages(&mut b).is_empty());

    // The finder recorded the reading; the reply also reached its app.
    let last = cli(&mut a, "get find.last");
    let b_name = std::format!(
        "{:02X}{:02X}{:02X}{:02X}",
        b.pub_key()[0],
        b.pub_key()[1],
        b.pub_key()[2],
        b.pub_key()[3]
    );
    assert!(
        last.starts_with(&std::format!("> {b_name} on left=")),
        "{last}"
    );
    assert!(
        last.contains(" out=-60/8.00 back=-60/8.00 hops=0/0 trend=first age="),
        "{last}"
    );
    let msgs = app_messages(&mut a);
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].0, meshcore::txt::TXT_TYPE_CLI_DATA);
    assert!(msgs[0].1.starts_with(b"> on left="), "{:?}", msgs[0].1);
    assert!(msgs[0].1.ends_with(b" rssi=-60 snr=8.00 hops=0"));

    // A second reading from the same place is steady; `find stop` ends the alert.
    assert_eq!(cli(&mut a, &std::format!("find beep {b_hex}")), "OK");
    run(&mut a, &mut b, 4000);
    assert!(cli(&mut a, "get find.last").contains(" trend=steady "));
    assert_eq!(cli(&mut a, &std::format!("find stop {b_hex}")), "OK");
    run(&mut a, &mut b, 4000);
    assert_eq!(find_until(&b), 0, "alert off");
    let last = cli(&mut a, "get find.last");
    assert!(
        last.starts_with(&std::format!("> {b_name} off left=0s ")),
        "{last}"
    );
}

#[test]
fn find_me_from_an_unlisted_contact_goes_to_the_app_as_today() {
    let (mut a, mut b) = pair();
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 10, b"find me");
    run(&mut a, &mut b, 4000);
    assert_eq!(find_until(&b), 0, "no alert");
    assert_eq!(
        app_messages(&mut b),
        [(meshcore::txt::TXT_TYPE_CLI_COMMAND, b"find me".to_vec())]
    );
    assert!(app_messages(&mut a).is_empty(), "no reply");
}

#[test]
fn a_listed_contact_can_run_find_me_and_nothing_else() {
    let (mut a, mut b) = pair();
    let a_hex = hex8(&a.pub_key());
    assert_eq!(cli(&mut b, &std::format!("set find.allow {a_hex}")), "OK");
    let mut ts = T0_RTC + 10;
    for line in [
        &b"reboot"[..],
        b"get find",
        b"set find.allow 0000000000",
        b"find me 0",
        b"find beep x",
        b"ver",
    ] {
        ts += 1;
        send_cli_raw(&mut a, &b.pub_key(), ts, line);
        assert!(!run_watch_reboot(&mut a, &mut b, 4000), "ran {line:?}");
        assert!(!b.role.halt_pending);
        assert_eq!(
            app_messages(&mut b),
            [(meshcore::txt::TXT_TYPE_CLI_COMMAND, line.to_vec())],
            "{line:?} is queued for the app"
        );
        assert!(app_messages(&mut a).is_empty(), "no reply to {line:?}");
    }
    assert_eq!(find_until(&b), 0);
    // `find me stop` runs too.
    send_cli_raw(&mut a, &b.pub_key(), ts + 1, b"find me 30");
    run(&mut a, &mut b, 4000);
    assert!(cli(&mut b, "get find").starts_with("> on left="));
    send_cli_raw(&mut a, &b.pub_key(), ts + 2, b"find me stop");
    run(&mut a, &mut b, 4000);
    assert_eq!(find_until(&b), 0);
    let msgs = app_messages(&mut a);
    assert_eq!(msgs.len(), 2);
    assert!(msgs[0].1.starts_with(b"> on left="));
    assert!(msgs[1].1.starts_with(b"> off rssi=-60 snr=8.00 hops="));
    assert!(app_messages(&mut b).is_empty());
}

#[test]
fn a_replayed_find_me_is_dropped() {
    let (mut a, mut b) = pair();
    let a_hex = hex8(&a.pub_key());
    assert_eq!(cli(&mut b, &std::format!("set find.allow {a_hex}")), "OK");
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 10, b"find me");
    run(&mut a, &mut b, 4000);
    assert_ne!(find_until(&b), 0);
    // Stopped without the owner hold, so only the replay check can refuse what follows.
    b.role.h().find.stop();
    // The same timestamp (other text, so the packet is new) and an older one are refused.
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 10, b"find me 30");
    run(&mut a, &mut b, 4000);
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 9, b"find me 40");
    run(&mut a, &mut b, 4000);
    assert_eq!(find_until(&b), 0, "replay ran");
    assert!(app_messages(&mut b).is_empty());
    let msgs = app_messages(&mut a);
    assert_eq!(msgs.len(), 1, "one reply, to the first command only");
}

#[test]
fn a_flagged_contact_can_run_the_find_commands() {
    let (mut a, mut b) = pair();
    allow_cli(&mut b, &a.pub_key());
    let a_hex = hex8(&a.pub_key());
    a.one(&send_txt(
        &b.pub_key(),
        3,
        0,
        std::format!("set find.allow {a_hex}").as_bytes(),
    ));
    run(&mut a, &mut b, 4000);
    assert_eq!(app_messages(&mut a), [(1, b"OK".to_vec())]);
    assert_eq!(cli(&mut b, "get find"), "> off allow=1");
    // Its `find me` gets the remote answer, with the readings.
    a.one(&send_txt(&b.pub_key(), 3, 0, b"find me 9"));
    run(&mut a, &mut b, 4000);
    let msgs = app_messages(&mut a);
    assert_eq!(msgs.len(), 1);
    assert!(
        msgs[0].1.starts_with(b"> on left=") && msgs[0].1.ends_with(b" rssi=-60 snr=8.00 hops=0"),
        "{:?}",
        msgs[0].1
    );
    a.one(&send_txt(&b.pub_key(), 3, 0, b"find me 0"));
    run(&mut a, &mut b, 4000);
    assert_eq!(app_messages(&mut a), [(1, b"Error: range 1-600".to_vec())]);
}

#[test]
fn find_local_cli_replies() {
    let mut n = Node::new(60);
    let (k1, k2, k3) = (some_key(600), some_key(601), some_key(602));
    for (k, name) in [(k1, &b"alice"[..]), (k2, b"twin"), (k3, b"twin")] {
        assert_eq!(n.one(&contact_bytes(k, name, None)), [RESP_CODE_OK]);
    }
    assert_eq!(cli(&mut n, "get find"), "> off allow=0");
    assert_eq!(cli(&mut n, "get find.allow"), "> none");
    assert_eq!(cli(&mut n, "get find.last"), "> none");
    assert_eq!(cli(&mut n, "find me"), "> on left=120s");
    assert_eq!(
        cli(&mut n, "find me 30"),
        "> on left=120s",
        "never shortened"
    );
    assert_eq!(cli(&mut n, "find me 600"), "> on left=600s");
    assert_eq!(cli(&mut n, "get find"), "> on left=600s allow=0");
    assert_eq!(cli(&mut n, "find me 0"), "Error: range 1-600");
    assert_eq!(cli(&mut n, "find me 601"), "Error: range 1-600");
    assert_eq!(cli(&mut n, "find me stop"), "> off");
    assert_eq!(cli(&mut n, "ab|find me 5"), "ab|> on left=5s");
    assert_eq!(cli(&mut n, "  find me stop  "), "> off");

    assert_eq!(cli(&mut n, "set find.allow alice"), "OK");
    assert_eq!(cli(&mut n, "set find.allow alice"), "OK", "already listed");
    assert_eq!(cli(&mut n, "set find.allow twin"), "Error: ambiguous name");
    assert_eq!(
        cli(&mut n, "set find.allow nobody"),
        "Error: contact not found"
    );
    assert_eq!(cli(&mut n, "set find.allow"), "Error: contact not found");
    assert_eq!(
        cli(&mut n, "set find.allow Alice"),
        "Error: contact not found"
    );
    let k2_hex = hex8(&k2);
    assert_eq!(
        cli(&mut n, &std::format!("set find.allow {}", &k2_hex[..8])),
        "OK"
    );
    assert_eq!(cli(&mut n, "get find.allow"), "> alice,twin");
    assert_eq!(cli(&mut n, "get find"), "> off allow=2");
    assert_eq!(
        cli(&mut n, "set find.allow 1234567"),
        "Error: contact not found"
    );

    assert_eq!(cli(&mut n, "find beep alice"), "OK");
    assert_eq!(cli(&mut n, "find stop alice"), "OK");
    assert_eq!(cli(&mut n, "find beep twin"), "Error: ambiguous name");
    assert_eq!(cli(&mut n, "find beep nobody"), "Error: contact not found");

    assert_eq!(cli(&mut n, "set find.deny nobody"), "Error: not in list");
    assert_eq!(cli(&mut n, "set find.deny twin"), "Error: ambiguous name");
    assert_eq!(
        cli(&mut n, &std::format!("set find.deny {}", &k2_hex[..8])),
        "OK"
    );
    assert_eq!(
        cli(&mut n, &std::format!("set find.deny {}", &k2_hex[..8])),
        "Error: not in list"
    );
    assert_eq!(cli(&mut n, "set find.deny alice"), "OK");
    assert_eq!(cli(&mut n, "set find.allow alice"), "OK");
    assert_eq!(cli(&mut n, "set find.deny all"), "OK");
    assert_eq!(cli(&mut n, "get find.allow"), "> none");

    // Not find lines: the CLI answers them as before.
    for line in ["find", "find mex", "get findx", "set find.x 1", "FIND ME"] {
        let mut f = vec![CMD_RUN_CLI_COMMAND];
        f.extend_from_slice(line.as_bytes());
        let ours = n.one(&f);
        let mut m = Node::new(61);
        assert_eq!(ours, m.one(&f), "{line}");
    }
    // The console takes them too.
    n.rig.console.push_input(b"get find\r");
    n.step();
    assert!(n.rig.console.output_str().ends_with("-> > off allow=0\r\n"));
}

#[test]
fn find_allow_list_is_cut_at_the_reply_cap() {
    let mut n = Node::new(62);
    for i in 0..8u8 {
        let k = some_key(700 + u64::from(i));
        let name = [b'a' + i; 31];
        assert_eq!(n.one(&contact_bytes(k, &name, None)), [RESP_CODE_OK]);
        let line = std::format!("set find.allow {}", core::str::from_utf8(&name).unwrap());
        assert_eq!(cli(&mut n, &line), "OK");
    }
    assert_eq!(cli(&mut n, "set find.allow x"), "Error: contact not found");
    let k = some_key(800);
    assert_eq!(n.one(&contact_bytes(k, b"ninth", None)), [RESP_CODE_OK]);
    assert_eq!(cli(&mut n, "set find.allow ninth"), "Error: list full");
    // An app frame holds 171 bytes of text: five names of 31 and the marker.
    let r = cli(&mut n, "get find.allow");
    assert!(r.len() < meshcore::consts::MAX_FRAME_SIZE, "{}", r.len());
    assert!(r.ends_with("eeeeeee,..."), "{r}");
    assert_eq!(r.matches(',').count(), 5);
    // The console holds 255: seven names (2 + 7 * 32 - 1 = 225), the eighth would not fit.
    n.rig.console.push_input(b"get find.allow\r");
    n.step();
    let out = n.rig.console.output_str();
    assert!(out.ends_with("ggggggg,...\r\n"), "{out}");
    assert!(out.len() <= 255 + 32);
    // A deleted contact shows as its key prefix.
    let first = some_key(700);
    assert_eq!(n.one(&key_cmd(CMD_REMOVE_CONTACT, &first)), [RESP_CODE_OK]);
    let r = cli(&mut n, "get find.allow");
    assert!(r.starts_with(&std::format!("> {},", hex8(&first))), "{r}");
}

#[test]
fn find_stop_event_expiry_and_deadline() {
    let mut n = Node::new(63);
    assert_eq!(find_until(&n), 0);
    assert_eq!(cli(&mut n, "find me 10"), "> on left=10s");
    let until = find_until(&n);
    assert_eq!(until & 1, 1);
    assert_eq!(until, (n.t + 10_000) | 1);
    assert!(
        n.role
            .next_deadline(n.t)
            .is_some_and(|d| d.wrapping_sub(n.t) <= 10_001)
    );
    let mut total = Effects::NONE;
    n.event(crate::ui::EV_FIND_STOP, &mut total);
    assert_eq!(find_until(&n), 0);

    // The timeout clears it on the step at the end time.
    cli(&mut n, "find me 1");
    n.t += 1001;
    n.step();
    assert_eq!(find_until(&n), 0);
    assert_eq!(cli(&mut n, "get find"), "> off allow=0");

    // A reboot request ends it too.
    cli(&mut n, "find me 60");
    assert!(n.rig.link.push_rx(b"\x13reboot"));
    n.step();
    assert_eq!(find_until(&n), 0);
}

#[test]
fn find_allow_list_is_saved_and_loaded() {
    big_stack(find_save_load_scenario);
}

fn find_save_load_scenario() {
    let mut n = Node::new(64);
    let k = some_key(900);
    assert_eq!(n.one(&contact_bytes(k, b"pal", None)), [RESP_CODE_OK]);
    n.drain();
    assert!(n.rig.link.push_rx(b"\x42set find.allow pal"));
    let fx = n.step();
    assert!(fx.save.contains(SaveMask::FIND));
    // A refused or unchanged line saves nothing.
    assert!(n.rig.link.push_rx(b"\x42set find.allow pal"));
    assert!(!n.step().save.contains(SaveMask::FIND));
    assert!(n.rig.link.push_rx(b"\x42find me"));
    assert!(!n.step().save.contains(SaveMask::FIND));
    block_on(
        n.role
            .save(SaveMask::FIND | SaveMask::CONTACTS, &mut n.store),
    )
    .expect("save");
    let file = n
        .store
        .get(crate::datastore::paths::COMPANION_FIND_ACL)
        .expect("file");
    assert_eq!(&file[..5], b"EMF1\x01");
    assert_eq!(&file[5..], &k[..8]);

    let store = core::mem::take(&mut n.store);
    let mut m = Node::boot_on(64, store, 0).0;
    m.rig.link.connect();
    m.step();
    assert_eq!(cli(&mut m, "get find"), "> off allow=1");
    assert_eq!(cli(&mut m, "get find.allow"), "> pal");

    // A damaged file loads as an empty list.
    let mut store = core::mem::take(&mut m.store);
    block_on(crate::storage::Storage::write_atomic(
        &mut store,
        crate::datastore::paths::COMPANION_FIND_ACL,
        &mut crate::storage::SliceSource::new(b"EMF1\x02short"),
    ))
    .expect("write");
    let mut m = Node::boot_on(64, store, 0).0;
    m.rig.link.connect();
    m.step();
    assert_eq!(cli(&mut m, "get find"), "> off allow=0");
}

/// Makes `who` a listed contact on `on`.
fn find_allow(on: &mut Node, who: &[u8; 32]) {
    assert_eq!(cli(on, &std::format!("set find.allow {}", hex8(who))), "OK");
}

#[test]
fn an_owner_stop_holds_off_remote_restarts_for_five_minutes() {
    let (mut a, mut b) = pair();
    find_allow(&mut b, &a.pub_key());
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 10, b"find me");
    run(&mut a, &mut b, 4000);
    assert_ne!(find_until(&b), 0);
    // A press on the device stops it.
    let mut fx = Effects::NONE;
    b.event(crate::ui::EV_FIND_STOP, &mut fx);
    assert_eq!(find_until(&b), 0);
    app_messages(&mut a);
    // The listed contact asks again: answered, but it stays off.
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 11, b"find me");
    run(&mut a, &mut b, 4000);
    assert_eq!(find_until(&b), 0);
    let m = app_messages(&mut a);
    assert_eq!(m.len(), 1);
    assert!(m[0].1.starts_with(b"> off rssi="), "{:?}", m[0].1);
    assert!(
        b.role
            .next_deadline(b.t)
            .is_some_and(|d| d.wrapping_sub(b.t) <= super::find::FIND_OWNER_HOLD_MS)
    );
    // After five minutes it works again.
    b.t += super::find::FIND_OWNER_HOLD_MS;
    a.t = b.t;
    b.step();
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 12, b"find me");
    run(&mut a, &mut b, 4000);
    assert_ne!(find_until(&b), 0);
    // A local `find me stop` holds too; a contact with the remote-CLI flag is not held.
    assert_eq!(cli(&mut b, "find me stop"), "> off");
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 13, b"find me");
    run(&mut a, &mut b, 4000);
    assert_eq!(find_until(&b), 0);
    allow_cli(&mut b, &a.pub_key());
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC + 14, b"find me");
    run(&mut a, &mut b, 4000);
    assert_ne!(find_until(&b), 0, "an admin is not held");
    // A local start ends the hold.
    assert_eq!(cli(&mut b, "find me stop"), "> off");
    assert_eq!(cli(&mut b, "find me 5"), "> on left=5s");
    assert!(!b.role.handler().find.owner_hold(b.t));
}

#[test]
fn a_find_me_far_from_the_clock_is_dropped() {
    let (mut a, mut b) = pair();
    find_allow(&mut b, &a.pub_key());
    let w = FIND_TS_WINDOW_S;
    for ts in [T0_RTC + w + 1, T0_RTC - w - 1] {
        send_cli_raw(&mut a, &b.pub_key(), ts, b"find me");
        run(&mut a, &mut b, 4000);
        assert_eq!(find_until(&b), 0, "ts {ts}");
    }
    assert!(app_messages(&mut a).is_empty(), "no reply");
    assert!(app_messages(&mut b).is_empty(), "not for the app either");
    // Inside the window it runs (the dropped ones did not advance the replay check).
    send_cli_raw(&mut a, &b.pub_key(), T0_RTC - w, b"find me");
    run(&mut a, &mut b, 4000);
    assert_ne!(find_until(&b), 0);
}

#[test]
fn a_find_only_job_is_dropped_once_the_sender_is_denied() {
    let mut n = Node::new(65);
    let k = some_key(950);
    assert_eq!(n.one(&contact_bytes(k, b"gone", None)), [RESP_CODE_OK]);
    let mut text = heapless::Vec::new();
    text.extend_from_slice(b"find me").unwrap();
    // Queued while it was listed; denied before the job runs.
    assert!(
        n.role
            .h()
            .cli_queue
            .push_back(super::handler::RemoteCli {
                pub_key: k,
                sender_ts: T0_RTC,
                text,
                rx: super::find::RxInfo {
                    rssi: -50,
                    snr_q4: 0,
                    hops: 0,
                },
                find_only: true,
            })
            .is_ok()
    );
    n.step();
    assert_eq!(find_until(&n), 0);
    assert!(n.radio().tx_log.is_empty(), "no reply sent");
}

#[test]
fn a_tagged_find_me_takes_the_remote_path() {
    let (mut a, mut b) = pair();
    allow_cli(&mut b, &a.pub_key());
    a.one(&send_txt(&b.pub_key(), 3, 0, b"ab|find me 9"));
    run(&mut a, &mut b, 4000);
    let m = app_messages(&mut a);
    assert_eq!(m.len(), 1);
    assert!(
        m[0].1.starts_with(b"ab|> on left=") && m[0].1.ends_with(b" rssi=-60 snr=8.00 hops=0"),
        "{:?}",
        m[0].1
    );
    // A listed contact may tag it too.
    let (mut c, mut d) = pair();
    find_allow(&mut d, &c.pub_key());
    send_cli_raw(&mut c, &d.pub_key(), T0_RTC + 10, b"xy|find me");
    run(&mut c, &mut d, 4000);
    assert_ne!(find_until(&d), 0);
    assert!(app_messages(&mut c)[0].1.starts_with(b"xy|> on left="));
}

#[test]
fn a_flat_battery_ends_the_alert() {
    let mut n = Node::new(66);
    assert_eq!(cli(&mut n, "find me 600"), "> on left=600s");
    n.rig.board.battery_mv = Some(3100);
    n.rig.board.external_powered = Some(false);
    let fx = low_battery_steps(&mut n, 30_000, 3);
    assert!(fx[2].low_battery);
    assert_eq!(
        find_until(&n),
        0,
        "off in the step that decides the power-off"
    );
    // With the v-contact on, the power-off waits for the notice, the alert does not.
    let mut v = vc_node(67);
    assert_eq!(cli(&mut v, "find me 600"), "> on left=600s");
    v.rig.board.battery_mv = Some(3100);
    v.rig.board.external_powered = Some(false);
    let fx = low_battery_steps(&mut v, 30_000, 3);
    assert!(fx.iter().all(|f| !f.low_battery), "the notice goes first");
    assert!(v.role.shutdown_at.is_some());
    assert_eq!(find_until(&v), 0);
}

#[test]
fn a_failed_find_acl_save_is_retried() {
    let mut n = Node::new(68);
    let k = some_key(960);
    assert_eq!(n.one(&contact_bytes(k, b"pal", None)), [RESP_CODE_OK]);
    n.drain();
    assert!(n.rig.link.push_rx(b"\x42set find.allow pal"));
    assert!(n.step().save.contains(SaveMask::FIND));
    n.store.fail_writes = 1;
    assert!(block_on(n.role.save(SaveMask::FIND, &mut n.store)).is_err());
    assert_eq!(n.role.h().find_retry, Some(CONTACTS_RETRY_MS));
    assert_eq!(n.role.next_deadline(n.t), Some(n.t));
    assert!(!n.step().save.contains(SaveMask::FIND));
    assert_eq!(n.role.h().dirty_find, Some(n.t + CONTACTS_RETRY_MS));
    n.t += CONTACTS_RETRY_MS;
    assert!(n.step().save.contains(SaveMask::FIND));
    block_on(n.role.save(SaveMask::FIND, &mut n.store)).expect("save");
    assert_eq!(n.role.h().find_retry, None);
    assert!(
        n.store
            .get(crate::datastore::paths::COMPANION_FIND_ACL)
            .is_some()
    );
    // A retry still pending is flushed with a halt.
    n.store.fail_writes = 1;
    assert!(block_on(n.role.save(SaveMask::FIND, &mut n.store)).is_err());
    n.step();
    assert!(n.rig.link.push_rx(b"\x13reboot"));
    assert!(n.step().save.contains(SaveMask::FIND));
}

// ---- damaged-packet recovery ---------------------------------------------------------------

/// A wall clock after 2024, so the recovery engine checks message times against it.
const DMG_RTC: u32 = 1_750_000_000;

/// Runs an app CLI line and returns the reply text.
fn app_cli(n: &mut Node, line: &str) -> std::string::String {
    let mut f = vec![CMD_RUN_CLI_COMMAND];
    f.extend_from_slice(line.as_bytes());
    let r = n.one(&f);
    assert_eq!(r[0], RESP_CODE_CLI_REPLY);
    std::string::String::from_utf8(r[1..].to_vec()).expect("utf-8 reply")
}

/// Steps `n` alone for `ms`.
fn idle(n: &mut Node, ms: u32) {
    for _ in 0..ms / 10 {
        n.t += 10;
        n.step();
    }
}

/// Steps `n` alone for `ms` and returns what it transmitted.
fn transmitted(n: &mut Node, ms: u32) -> Vec<Vec<u8>> {
    idle(n, ms);
    let mut out = Vec::new();
    while let Some(f) = n.radio().tx_log.pop_front() {
        out.push(f.to_vec());
    }
    out
}

fn set_channel(n: &mut Node, idx: u8, name: &[u8], secret: &[u8; 16]) {
    let mut f = vec![CMD_SET_CHANNEL, idx];
    let mut nm = [0u8; 32];
    nm[..name.len()].copy_from_slice(name);
    f.extend_from_slice(&nm);
    f.extend_from_slice(secret);
    assert_eq!(n.one(&f), [RESP_CODE_OK]);
}

/// Offset of the ciphertext in an on-air text frame (after the MAC).
fn ct_offset(frame: &[u8], dm: bool) -> usize {
    let mut p = meshcore::packet::Packet::new();
    p.read_from(frame).expect("frame parses");
    let head = frame.len() - usize::from(p.payload_len);
    // DM: dest, src, MAC(2); group: channel hash, MAC(2).
    head + if dm { 4 } else { 3 }
}

/// A pair where B can capture damaged frames, runs recovery, has a `Damaged` channel at index 1
/// and a clock after 2024; returns `(a, b)` with every radio log empty.
fn dmg_pair() -> (Box<Node>, Box<Node>) {
    let (mut a, mut b) = pair();
    b.rig.radio.supports_damaged = true;
    b.rig.rtc = ManualRtc(DMG_RTC);
    a.rig.rtc = ManualRtc(DMG_RTC);
    assert_eq!(app_cli(&mut b, "dmg on"), "OK");
    set_channel(&mut b, 1, b"Damaged", &[9; 16]);
    a.radio().tx_log.clear();
    b.radio().tx_log.clear();
    a.drain();
    b.drain();
    (a, b)
}

/// A's public-channel message `text` stamped `ts`, as it went on air (not delivered to B).
fn grp_frame(a: &mut Node, ts: u32, text: &[u8]) -> Vec<u8> {
    let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
    f.extend_from_slice(&ts.to_le_bytes());
    f.extend_from_slice(text);
    assert_eq!(a.one(&f), [RESP_CODE_OK]);
    // The first transmission (a flood resend may follow it).
    let tx = transmitted(a, 2000);
    tx.into_iter().next().expect("the channel frame went out")
}

/// A's DM of `txt_type` to B, as it went on air (the first transmission only).
fn dm_frame(a: &mut Node, b_key: &[u8; 32], txt_type: u8, ts: u32, text: &[u8]) -> Vec<u8> {
    a.one(&send_txt(b_key, txt_type, ts, text));
    let tx = transmitted(a, 2000);
    tx.into_iter().next().expect("the DM went out")
}

/// Contacts of `n`, for before/after comparison (the cached secret is not compared).
fn contacts_of(n: &mut Node) -> Vec<meshcore::chat::ContactInfo> {
    n.role.zc.inner_mut().tables().contacts().to_vec()
}

/// What the mesh keeps about received frames: whether its duplicate table holds `frame`, and
/// its receive counters (the TX budget, which moves with time, is left out).
#[derive(Debug, PartialEq)]
struct MeshView {
    seen: bool,
    recv_flood: u32,
    recv_direct: u32,
    rx_air_ms: u32,
    flood_dups: u32,
    direct_dups: u32,
}

fn mesh_view(n: &Node, frame: &[u8]) -> MeshView {
    let mut p = meshcore::packet::Packet::new();
    let seen = p.read_from(frame).is_ok() && n.role.mesh.tables().contains(&p);
    let st = n.role.mesh.stats();
    let t = n.role.mesh.tables();
    MeshView {
        seen,
        recv_flood: st.recv_flood,
        recv_direct: st.recv_direct,
        rx_air_ms: st.rx_air_ms,
        flood_dups: t.num_flood_dups(),
        direct_dups: t.num_direct_dups(),
    }
}

/// Feeds `frame` to B as a damaged frame, runs B past the hold, and checks that B did nothing
/// a received frame does: no transmission, no contact or path change, no remote CLI job, and
/// nothing in the mesh's duplicate table or receive counters.
fn feed_damaged(b: &mut Node, frame: &[u8]) {
    let before = contacts_of(b);
    let mesh_before = mesh_view(b, frame);
    assert!(b.rig.radio.push_damaged(frame, 20, -90));
    idle(b, 20_000);
    assert!(b.rig.radio.damaged.is_empty(), "the frame was taken");
    assert!(b.radio().tx_log.is_empty(), "a damaged frame causes no TX");
    assert_eq!(contacts_of(b), before, "contacts and paths unchanged");
    assert!(b.role.handler().cli_queue.is_empty(), "no CLI job");
    let mesh_after = mesh_view(b, frame);
    // Unless an intact copy put it there before (a test of that case), the damaged packet is
    // not in the seen table.
    assert!(
        mesh_before.seen || !mesh_after.seen,
        "the damaged packet entered the seen table"
    );
    assert_eq!(
        mesh_after, mesh_before,
        "seen table and receive counters unchanged"
    );
}

/// The negative control for `feed_damaged`'s mesh checks: the same bytes received as a clean
/// frame do enter the seen table and move the receive counters, so the checks can fail.
#[test]
fn the_mesh_checks_of_a_damaged_frame_can_fail() {
    let (mut a, mut b) = dmg_pair();
    let mut f = grp_frame(&mut a, DMG_RTC - 60, b"hello there, this text spans blocks");
    let ct = ct_offset(&f, false);
    f[ct + 16 + 3] ^= 0x10;
    let before = mesh_view(&b, &f);
    assert!(!before.seen);
    assert!(b.radio().push_rx(&f, 20, -90));
    idle(&mut b, 1000);
    let after = mesh_view(&b, &f);
    assert!(after.seen, "a clean receive marks the packet seen");
    assert_ne!(after, before);
    assert!(after.recv_flood > before.recv_flood);
}

#[test]
fn dmg_cli_toggles_capture_and_saves_the_prefs() {
    let mut n = Node::new(301);
    n.rig.radio.supports_damaged = true;
    assert_eq!(app_cli(&mut n, "get dmg"), "> off");
    n.drain();
    // On drops a frame left in the radio's slot from before, too.
    assert!(n.rig.radio.push_damaged(&[1, 2, 3], 0, -90));
    assert!(n.rig.link.push_rx(b"\x42dmg on"));
    let fx = n.step();
    assert!(fx.save.contains(SaveMask::PREFS));
    n.drain();
    assert!(n.rig.radio.damaged_capture);
    assert!(
        n.rig.radio.damaged.is_empty(),
        "the slot was drained on enable"
    );
    assert_eq!(n.role.prefs().dmg, crate::prefs::DMG_ON);
    assert_eq!(
        app_cli(&mut n, "get dmg"),
        "> on all=off chan=none crc=0 read=0 shown=0 fixed=0 hidden=0 merged=0 dropped=0 \
         unfinished=0"
    );
    assert_eq!(app_cli(&mut n, "set dmg.all on"), "OK");
    assert_eq!(
        n.role.prefs().dmg,
        crate::prefs::DMG_ON | crate::prefs::DMG_ALL
    );
    assert!(app_cli(&mut n, "get dmg").starts_with("> on all=on chan=none"));
    assert_eq!(
        app_cli(&mut n, "set dmg.all maybe"),
        "ERROR: use on|off|1|0"
    );
    assert_eq!(app_cli(&mut n, "get dmg.from"), "> none");
    assert_eq!(app_cli(&mut n, "get dmg.log"), "> none");
    assert_eq!(app_cli(&mut n, "dmg reset"), "OK");

    // Off stops capture and drops a frame waiting in the radio's slot.
    assert!(n.rig.radio.push_damaged(&[1, 2, 3], 0, -90));
    assert_eq!(app_cli(&mut n, "dmg off"), "OK");
    assert!(!n.rig.radio.damaged_capture);
    assert!(n.rig.radio.damaged.is_empty(), "the slot was drained");
    assert_eq!(app_cli(&mut n, "get dmg"), "> off");
    assert_eq!(n.role.prefs().dmg, crate::prefs::DMG_ALL);
    assert_eq!(app_cli(&mut n, "set dmg.all 0"), "OK");
    assert_eq!(n.role.prefs().dmg, 0);

    // The USB console takes the same lines.
    n.rig.console.push_input(b"get dmg\r");
    n.step();
    assert_eq!(n.rig.console.output_str(), "get dmg\r\n  -> > off\r\n");
}

#[test]
fn dmg_test_commands_exist_only_with_the_radio_feature() {
    let mut n = Node::new(303);
    // A radio without the bench feature: the lines are unknown, as any other.
    let before = app_cli(&mut n, "get dmg.test");
    assert!(!before.contains("corrupted"), "{before}");
    assert!(!app_cli(&mut n, "set dmg.test 10").starts_with("OK"));
    n.rig.radio.dmg_test = Some((33, 2));
    assert_eq!(app_cli(&mut n, "get dmg.test"), "> 33% corrupted 2");
    assert_eq!(app_cli(&mut n, "set dmg.test 100"), "OK");
    assert_eq!(app_cli(&mut n, "get dmg.test"), "> 100% corrupted 2");
    assert_eq!(app_cli(&mut n, "set dmg.test 0"), "OK");
    assert_eq!(app_cli(&mut n, "ab|get dmg.test"), "ab|> 0% corrupted 2");
    for bad in ["101", "-1", "x"] {
        assert_eq!(
            app_cli(&mut n, &std::format!("set dmg.test {bad}")),
            "ERROR: use 0-100",
            "{bad}"
        );
    }
    assert_eq!(
        n.rig.radio.dmg_test,
        Some((0, 2)),
        "bad values change nothing"
    );
}

#[test]
fn dmg_lines_take_and_echo_a_cli_tag() {
    let mut n = Node::new(302);
    n.rig.radio.supports_damaged = true;
    assert_eq!(app_cli(&mut n, "ab|get dmg"), "ab|> off");
    assert_eq!(app_cli(&mut n, "  cd|dmg on"), "cd|OK");
    assert!(n.rig.radio.damaged_capture);
    assert_eq!(
        app_cli(&mut n, "ef|set dmg.all x"),
        "ef|ERROR: use on|off|1|0"
    );
    assert_eq!(app_cli(&mut n, "gh|dmg off"), "gh|OK");
    assert!(!n.rig.radio.damaged_capture);
    // A tag needs two characters after it, as the CLI: `ab|x` is not a tagged line.
    assert_ne!(app_cli(&mut n, "ab|x"), "ab|OK");
}

#[test]
fn dmg_is_not_reachable_from_a_remote_contact() {
    let (mut a, mut b) = pair();
    let r = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
    let mut upd = r.clone();
    upd[0] = CMD_ADD_UPDATE_CONTACT;
    upd[34] = 0x10;
    assert_eq!(b.one(&upd), [RESP_CODE_OK]);
    a.one(&send_txt(&b.pub_key(), 3, 0, b"dmg on"));
    run(&mut a, &mut b, 4000);
    a.drain();
    let m = a.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(
        ContactMsg::decode(&m).expect("cli reply").data,
        b"Unknown command"
    );
    assert_eq!(b.role.prefs().dmg, 0);
}

#[test]
fn dmg_setting_survives_a_reboot_and_off_leaves_the_radio_alone() {
    big_stack(dmg_boot_scenario);
}

fn dmg_boot_scenario() {
    let mut p = NodePrefs::companion(&BuildDefaults::default());
    p.v_contact_enabled = 0;
    p.dmg = crate::prefs::DMG_ON | crate::prefs::DMG_ALL;
    let mut rig = Rig::new();
    rig.radio.supports_damaged = true;
    let (n, _) = Node::boot_rig(302, store_with(&p), 0, &cfg(), rig);
    assert!(n.rig.radio.damaged_capture, "capture asked for at boot");
    assert!(n.role.dmg.on() && n.role.dmg.all());

    // Off (the default): capture is never asked for, and nothing is taken from the radio.
    let mut rig = Rig::new();
    rig.radio.supports_damaged = true;
    let (mut n, _) = Node::boot_rig(303, configured_store(), 0, &cfg(), rig);
    assert!(!n.rig.radio.damaged_capture);
    assert!(n.rig.radio.push_damaged(&[1, 2, 3], 0, -90));
    idle(&mut n, 1000);
    assert_eq!(
        n.rig.radio.damaged.len(),
        1,
        "capture off: today's behaviour"
    );
    assert!(n.role.handler().offline.is_empty());
}

#[test]
fn damaged_channel_message_goes_to_the_damaged_channel_and_changes_nothing() {
    let (mut a, mut b) = dmg_pair();
    let ts = DMG_RTC - 60;
    let mut f = grp_frame(&mut a, ts, b"hello there, this text spans blocks");
    // One bit in ciphertext block 1.
    let ct = ct_offset(&f, false);
    f[ct + 16 + 3] ^= 0x10;
    feed_damaged(&mut b, &f);
    let w = b.drain();
    assert!(w.iter().any(|f| f == &[PUSH_CODE_MSG_WAITING]), "{w:02x?}");
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    let cm = ChannelMsg::decode(&m).expect("channel message");
    assert_eq!((cm.channel_idx, cm.timestamp), (1, ts));
    assert_eq!(cm.path_len, meshcore::chat::OUT_PATH_UNKNOWN);
    // The one flipped bit is repaired, so the MAC matches: the whole text, verified.
    let a_name =
        std::string::String::from_utf8_lossy(meshcore::txt::c_str(&a.role.prefs().node_name))
            .into_owned();
    assert_eq!(
        std::str::from_utf8(cm.text).expect("UTF-8"),
        std::format!("dmg+ #Public: {a_name}: hello there, this text spans blocks")
    );
    let st = app_cli(&mut b, "get dmg");
    assert!(st.contains(" chan=1 crc=1 read=1 shown=1 fixed=1 "), "{st}");
    // Quiet: the UI does not count it as new mail.
    assert_eq!(b.role.handler().offline.total(), 0);
}

#[test]
fn without_a_damaged_channel_nothing_is_queued() {
    let (mut a, mut b) = dmg_pair();
    // Remove the channel again (an empty slot).
    set_channel(&mut b, 1, b"", &[0; 16]);
    let mut f = grp_frame(&mut a, DMG_RTC - 60, b"hello there, this text spans blocks");
    let ct = ct_offset(&f, false);
    f[ct + 16 + 3] ^= 0x10;
    feed_damaged(&mut b, &f);
    assert!(b.role.handler().offline.is_empty());
    assert!(app_cli(&mut b, "get dmg").contains(" chan=none crc=1 read=1 shown=0"));
    assert!(app_cli(&mut b, "get dmg.log").contains("#Public"));
}

#[test]
fn damaged_channel_must_be_named_exactly_and_hold_a_private_key() {
    let (_a, mut b) = dmg_pair();
    let chan = |b: &mut Node| -> std::string::String {
        let s = app_cli(b, "get dmg");
        s.split(' ')
            .find_map(|w| w.strip_prefix("chan="))
            .expect("chan field")
            .into()
    };
    assert_eq!(chan(&mut b), "1");
    let hashtag: [u8; 16] = {
        use sha2::{Digest, Sha256};
        let d = Sha256::digest(b"#damaged");
        let mut k = [0u8; 16];
        k.copy_from_slice(&d[..16]);
        k
    };
    for (name, key) in [
        (&b"damaged"[..], [9u8; 16]),
        (b"DAMAGED", [9; 16]),
        (b"#damaged", hashtag),
        (b"Damaged", PUBLIC_PSK),
        (b"Damaged", hashtag),
        (b"Damaged ", [9; 16]),
    ] {
        set_channel(&mut b, 1, name, &key);
        assert_eq!(chan(&mut b), "none", "{name:?} refused");
    }
    set_channel(&mut b, 2, b"Damaged", &[7; 16]);
    assert_eq!(chan(&mut b), "2");
}

#[test]
fn a_damaged_copy_of_a_frame_already_seen_is_dropped_before_the_engine() {
    let (mut a, mut b) = dmg_pair();
    let f = grp_frame(&mut a, DMG_RTC - 60, b"seen before");
    // The intact copy first: the mesh records its packet hash.
    assert!(b.radio().push_rx(&f, 32, -60));
    idle(&mut b, 100);
    b.drain();
    while !b.role.handler().offline.is_empty() {
        b.role.h().offline.confirm();
    }
    b.radio().tx_log.clear();
    // A "damaged" copy with the same payload (only a CRC or path error): never handed in.
    feed_damaged(&mut b, &f);
    assert!(b.role.handler().offline.is_empty());
    assert!(app_cli(&mut b, "get dmg").contains(" crc=0 "));
}

#[test]
fn an_intact_copy_hides_the_damaged_one() {
    let (mut a, mut b) = dmg_pair();
    let intact = grp_frame(&mut a, DMG_RTC - 60, b"hello there, this text spans blocks");
    let mut f = intact.clone();
    let ct = ct_offset(&f, false);
    f[ct + 16 + 3] ^= 0x10;
    assert!(b.rig.radio.push_damaged(&f, 20, -90));
    idle(&mut b, 100);
    assert!(b.radio().push_rx(&intact, 32, -60));
    idle(&mut b, 12_000);
    // Only the intact message is queued.
    assert_eq!(b.role.handler().offline.len(), 1);
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    assert_eq!(ChannelMsg::decode(&m).expect("channel").channel_idx, 0);
    let st = app_cli(&mut b, "get dmg");
    assert!(
        st.contains(" shown=0 ") && st.contains(" hidden=1 "),
        "{st}"
    );
}

#[test]
fn damaged_dm_is_never_acked_and_a_damaged_cli_command_never_runs() {
    let (mut a, mut b) = dmg_pair();
    // B lets A run CLI commands.
    let r = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
    let mut upd = r.clone();
    upd[0] = CMD_ADD_UPDATE_CONTACT;
    upd[34] = 0x10;
    assert_eq!(b.one(&upd), [RESP_CODE_OK]);
    b.drain();
    let bk = b.pub_key();

    let ts = DMG_RTC - 30;
    let mut f = dm_frame(&mut a, &bk, TXT_TYPE_PLAIN, ts, b"a direct message to you");
    let ct = ct_offset(&f, true);
    f[ct + 16 + 2] ^= 0x04;
    feed_damaged(&mut b, &f);
    let m = b.one(&[CMD_SYNC_NEXT_MESSAGE]);
    let cm = ChannelMsg::decode(&m).expect("delivered as a channel message");
    assert_eq!((cm.channel_idx, cm.timestamp), (1, ts));
    // Repaired and verified; labelled with the contact's name.
    let a_name =
        std::string::String::from_utf8_lossy(meshcore::txt::c_str(&a.role.prefs().node_name))
            .into_owned();
    assert_eq!(
        std::str::from_utf8(cm.text).expect("UTF-8"),
        std::format!("dmg+ @{a_name}: a direct message to you")
    );
    let st = app_cli(&mut b, "get dmg");
    assert!(st.contains(" shown=1 fixed=1 "), "{st}");

    // A CLI command with damage in a later block: nothing runs, nothing is sent back.
    let mut f = dm_frame(&mut a, &bk, 1, ts + 1, b"set name Mallory-the-long");
    let ct = ct_offset(&f, true);
    f[ct + 16 + 2] ^= 0x04;
    let name = b.role.prefs().node_name;
    let queued = b.role.handler().offline.len();
    feed_damaged(&mut b, &f);
    assert_eq!(b.role.prefs().node_name, name);
    assert_eq!(b.role.handler().offline.len(), queued, "nothing delivered");
}

#[test]
fn a_damaged_find_me_from_a_listed_contact_starts_no_alert() {
    let (mut a, mut b) = dmg_pair();
    let a_hex = hex8(&a.pub_key());
    assert_eq!(cli(&mut b, &std::format!("set find.allow {a_hex}")), "OK");
    b.drain();
    let bk = b.pub_key();

    // Long enough (with its tag) to span two cipher blocks, so the damage lands in the second.
    let ts = DMG_RTC - 30;
    let line = b"ab|find me 600";
    let intact = dm_frame(&mut a, &bk, meshcore::txt::TXT_TYPE_CLI_COMMAND, ts, line);
    let mut f = intact.clone();
    let ct = ct_offset(&f, true);
    f[ct + 16 + 2] ^= 0x04;
    feed_damaged(&mut b, &f);
    assert_eq!(find_until(&b), 0, "a damaged frame never starts the alert");
    assert!(
        cli(&mut b, "get find").starts_with("> off"),
        "{}",
        cli(&mut b, "get find")
    );

    // The same frame intact does start it, so the damaged copy was what was refused.
    b.radio().push_rx(&intact, 32, -60);
    idle(&mut b, 4000);
    assert_ne!(find_until(&b), 0, "the intact frame starts the alert");
}

// ---- crypto v2 policy (experimental feature) -------------------------------------------------

#[cfg(feature = "crypto-v2")]
mod crypto_v2 {
    use super::super::crypto_pol::{CRYPTO_POL_MAX, CryptoPolTable, PeerKind, Stored, contact_key};
    use super::*;
    use meshcore::consts::{PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_TXT_MSG};
    use meshcore::envelope::{CryptoPolicy, Envelope, classify};
    use meshcore::packet::Packet;

    /// The envelope of each text (DM or channel) in `frames`.
    fn text_envs(frames: &[Vec<u8>]) -> Vec<Envelope> {
        frames
            .iter()
            .filter_map(|f| {
                let mut p = Packet::new();
                p.read_from(f).ok()?;
                let head = match p.payload_type() {
                    PAYLOAD_TYPE_TXT_MSG => 2,
                    PAYLOAD_TYPE_GRP_TXT => 1,
                    _ => return None,
                };
                classify(usize::from(p.payload_len) - head)
            })
            .collect()
    }

    /// Steps `n` alone for `ms` and returns what it transmitted, not delivered anywhere.
    fn capture(n: &mut Node, ms: u32) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for _ in 0..ms / 10 {
            n.t += 10;
            n.step();
            while let Some(f) = n.radio().tx_log.pop_front() {
                out.push(f.to_vec());
            }
        }
        out
    }

    fn deliver(to: &mut Node, frames: &[Vec<u8>]) {
        for f in frames {
            to.radio().push_rx(f, 32, -60);
        }
    }

    /// Every message waiting for `n`'s app.
    fn inbox(n: &mut Node) -> Vec<Vec<u8>> {
        n.drain();
        let mut out = Vec::new();
        loop {
            let m = n.one(&[CMD_SYNC_NEXT_MESSAGE]);
            if m == [RESP_CODE_NO_MORE_MESSAGES] {
                return out;
            }
            out.push(m);
        }
    }

    fn policy_of(n: &mut Node, who: &[u8; 32]) -> std::string::String {
        cli(n, &std::format!("get crypto {}", hex8(who)))
    }

    fn set_policy(n: &mut Node, who: &[u8; 32], p: &str) {
        assert_eq!(cli(n, &std::format!("set crypto {} {p}", hex8(who))), "OK");
    }

    /// A DM from `a` to `b` stamped `ts`; returns `a`'s frames, not delivered.
    fn dm(a: &mut Node, b: &Node, ts: u32, text: &[u8]) -> Vec<Vec<u8>> {
        a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, ts, text));
        capture(a, 500)
    }

    fn confirmed(n: &mut Node) -> bool {
        n.drain().iter().any(|f| f[0] == PUSH_CODE_SEND_CONFIRMED)
    }

    #[test]
    fn v2_to_v2_is_delivered_and_acked() {
        let (mut a, mut b) = pair();
        set_policy(&mut a, &b.pub_key(), "v2");
        set_policy(&mut b, &a.pub_key(), "v2");
        let f = dm(&mut a, &b, T0_RTC, b"over siv");
        assert_eq!(text_envs(&f), [Envelope::V2Siv]);
        deliver(&mut b, &f);
        run(&mut a, &mut b, 3000);
        assert!(confirmed(&mut a), "the ACK came back");
        let m = inbox(&mut b);
        assert_eq!(m.len(), 1);
        assert_eq!(
            ContactMsg::decode(&m[0]).expect("message").data,
            b"over siv"
        );
        // The reply goes back under v2 too.
        let f = dm(&mut b, &a, T0_RTC + 1, b"back");
        assert_eq!(text_envs(&f), [Envelope::V2Siv]);
    }

    #[test]
    fn a_fresh_v2_message_upgrades_a_legacy_contact() {
        let (mut a, mut b) = pair();
        set_policy(&mut a, &b.pub_key(), "v2");
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
        let f = dm(&mut a, &b, T0_RTC, b"hi");
        deliver(&mut b, &f);
        let fx = b.step();
        assert_eq!(inbox(&mut b).len(), 1);
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> v2");
        assert!(fx.save.contains(SaveMask::CRYPTO), "the upgrade is saved");
        let f = dm(&mut b, &a, T0_RTC + 1, b"hello");
        assert_eq!(text_envs(&f), [Envelope::V2Siv]);
        // Nothing moves it back down: a v1 message is still accepted, the policy stays.
        set_policy(&mut a, &b.pub_key(), "legacy");
        let f = dm(&mut a, &b, T0_RTC + 2, b"old style");
        assert_eq!(text_envs(&f), [Envelope::V1]);
        deliver(&mut b, &f);
        b.step();
        assert_eq!(inbox(&mut b).len(), 1);
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> v2");
    }

    #[test]
    fn a_replayed_old_v2_message_does_not_upgrade() {
        let (mut a, mut b) = pair();
        set_policy(&mut a, &b.pub_key(), "v2");
        // Recorded on the air, not delivered.
        let recorded = dm(&mut a, &b, T0_RTC, b"recorded");
        assert_eq!(text_envs(&recorded), [Envelope::V2Siv]);
        // A later v1 message reaches b first.
        set_policy(&mut a, &b.pub_key(), "legacy");
        let sent = dm(&mut a, &b, T0_RTC + 5, b"later");
        deliver(&mut b, &sent);
        b.step();
        // The recording, replayed: shown (legacy accepts v2), but older than what was accepted.
        deliver(&mut b, &recorded);
        b.step();
        assert_eq!(inbox(&mut b).len(), 2);
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
        assert_eq!(cli(&mut b, "get crypto"), "> none");
    }

    #[test]
    fn a_v2_message_far_from_the_clock_does_not_upgrade() {
        let (mut a, mut b) = pair();
        set_policy(&mut a, &b.pub_key(), "v2");
        for ts in [T0_RTC - 3600, T0_RTC + 3600] {
            let sent = dm(&mut a, &b, ts, b"stale");
            deliver(&mut b, &sent);
            b.step();
            assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy", "{ts}");
        }
        assert_eq!(inbox(&mut b).len(), 2, "both shown");
        // And without a valid clock nothing upgrades either.
        b.role.cfg = Slot::Full(BootCfg {
            build_epoch: T0_RTC + 10,
            ..cfg()
        });
        b.role.h().timesync = MeshTimeSync::new(true).with_build_epoch(T0_RTC + 10);
        let sent = dm(&mut a, &b, T0_RTC, b"no clock");
        deliver(&mut b, &sent);
        b.step();
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
    }

    /// The seed of a node whose 1-byte hash equals that of the node of seed 1.
    fn colliding_seed() -> u64 {
        let id = |s: u64| {
            LocalIdentity::generate(&mut TestCrypto(XorShiftRng(s ^ 0x5555)))
                .identity()
                .pub_key[0]
        };
        let want = id(1);
        (2..5000)
            .find(|&s| id(s) == want)
            .expect("a colliding seed")
    }

    #[test]
    fn a_reflected_old_v2_message_does_not_upgrade() {
        // Two contacts whose 1-byte hashes collide: a payload b sealed for a opens on b as
        // if a had sent it (the accepted reflection residual).
        let seed_b = colliding_seed();
        let mut a = Node::new(1);
        let mut b = Node::new(seed_b);
        assert_eq!(a.pub_key()[0], b.pub_key()[0]);
        for n in [&mut a, &mut b] {
            n.one(&[CMD_DEVICE_QUERY, 3]);
            n.cmd(&[CMD_APP_START, 0, 0, 0, 0, 0, 0, 0, b'a']);
        }
        a.one(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        b.one(&[CMD_SEND_SELF_ADVERT, 1]);
        run(&mut a, &mut b, 2000);
        a.drain();
        b.drain();
        set_policy(&mut b, &a.pub_key(), "v2");
        let sent = dm(&mut b, &a, T0_RTC, b"mine");
        assert_eq!(text_envs(&sent), [Envelope::V2Siv]);
        // b restarts without its table (it was never saved: every peer legacy, nothing pinned,
        // and the seen table is empty), and time has moved on.
        block_on(b.role.save(SaveMask::CONTACTS, &mut b.store)).expect("save");
        let store = core::mem::take(&mut b.store);
        let t = b.t;
        let mut b = Node::boot_on(seed_b, store, t).0;
        b.rig.link.connect();
        b.step();
        b.one(&[CMD_DEVICE_QUERY, 3]);
        assert_eq!(b.role.h().crypto.entries(), CryptoPolTable::new().entries());
        b.rig.rtc = crate::testkit::ManualRtc(T0_RTC + 1000);
        deliver(&mut b, &sent);
        b.step();
        let m = inbox(&mut b);
        assert_eq!(m.len(), 1, "the reflection opened as a message from a");
        assert_eq!(ContactMsg::decode(&m[0]).expect("message").data, b"mine");
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
    }

    #[test]
    fn a_pinned_legacy_contact_never_upgrades() {
        let (mut a, mut b) = pair();
        set_policy(&mut b, &a.pub_key(), "legacy");
        assert_eq!(
            b.role
                .h()
                .crypto
                .stored(PeerKind::Contact, &contact_key(&a.pub_key())),
            Some(Stored::LegacyPinned)
        );
        set_policy(&mut a, &b.pub_key(), "v2");
        for i in 0..3 {
            let sent = dm(&mut a, &b, T0_RTC + i, b"v2 please");
            deliver(&mut b, &sent);
            b.step();
        }
        assert_eq!(inbox(&mut b).len(), 3, "accepted, as legacy accepts v2");
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
        let f = dm(&mut b, &a, T0_RTC + 9, b"still v1");
        assert_eq!(text_envs(&f), [Envelope::V1]);
    }

    #[test]
    fn v2only_drops_v1() {
        let (mut a, mut b) = pair();
        set_policy(&mut b, &a.pub_key(), "v2only");
        let f = dm(&mut a, &b, T0_RTC, b"plain v1");
        assert_eq!(text_envs(&f), [Envelope::V1]);
        deliver(&mut b, &f);
        run(&mut a, &mut b, 3000);
        assert!(inbox(&mut b).is_empty(), "refused");
        assert!(!confirmed(&mut a), "never ACKed");
        // v2 from the same contact gets through.
        set_policy(&mut a, &b.pub_key(), "v2");
        let sent = dm(&mut a, &b, T0_RTC + 1, b"siv");
        deliver(&mut b, &sent);
        run(&mut a, &mut b, 3000);
        assert_eq!(inbox(&mut b).len(), 1);
        assert!(confirmed(&mut a));
    }

    #[test]
    fn a_full_table_means_no_upgrade() {
        let (mut a, mut b) = pair();
        for i in 0..CRYPTO_POL_MAX as u8 {
            b.role
                .h()
                .crypto
                .set(PeerKind::Channel, &[i; 8], CryptoPolicy::V2)
                .expect("room");
        }
        b.role.h().crypto.take_dirty();
        set_policy(&mut a, &b.pub_key(), "v2");
        let sent = dm(&mut a, &b, T0_RTC, b"hi");
        deliver(&mut b, &sent);
        let fx = b.step();
        assert_eq!(inbox(&mut b).len(), 1, "still shown");
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
        assert!(!fx.save.contains(SaveMask::CRYPTO));
        assert_eq!(
            cli(
                &mut b,
                &std::format!("set crypto {} v2", hex8(&a.pub_key()))
            ),
            "Error: list full"
        );
    }

    #[test]
    fn a_channel_stays_legacy_after_v2_traffic() {
        let (mut a, mut b) = pair();
        assert_eq!(cli(&mut a, "set crypto.ch Public v2"), "OK");
        let mut f = vec![CMD_SEND_CHANNEL_TXT_MSG, 0, 0];
        f.extend_from_slice(&T0_RTC.to_le_bytes());
        f.extend_from_slice(b"to all");
        assert_eq!(a.one(&f), [RESP_CODE_OK]);
        let air = capture(&mut a, 3000);
        let envs = text_envs(&air);
        assert!(
            !envs.is_empty() && envs.iter().all(|&e| e == Envelope::V2Siv),
            "{envs:?}"
        );
        deliver(&mut b, &air);
        b.step();
        let m = inbox(&mut b);
        assert_eq!(m.len(), 1, "a legacy channel accepts v2");
        assert!(ChannelMsg::decode(&m[0]).is_some());
        assert_eq!(cli(&mut b, "get crypto.ch Public"), "> legacy");
        assert_eq!(cli(&mut b, "get crypto.ch 0"), "> legacy");
        assert_eq!(cli(&mut b, "get crypto"), "> none");
        // v2only on a channel refuses v1.
        assert_eq!(cli(&mut b, "set crypto.ch 0 v2only"), "OK");
        assert_eq!(cli(&mut a, "set crypto.ch 0 legacy"), "OK");
        f[3..7].copy_from_slice(&(T0_RTC + 1).to_le_bytes());
        assert_eq!(a.one(&f), [RESP_CODE_OK]);
        let air = capture(&mut a, 3000);
        let envs = text_envs(&air);
        assert!(
            !envs.is_empty() && envs.iter().all(|&e| e == Envelope::V1),
            "{envs:?}"
        );
        deliver(&mut b, &air);
        b.step();
        assert!(inbox(&mut b).is_empty());
    }

    #[test]
    fn cli_replies() {
        let (mut a, b) = pair();
        let bk = hex8(&b.pub_key());
        let name = std::string::String::from_utf8(
            meshcore::txt::c_str(&b.role.prefs().node_name).to_vec(),
        )
        .expect("utf-8 name");
        assert_eq!(cli(&mut a, "get crypto"), "> none");
        assert_eq!(cli(&mut a, &std::format!("get crypto {bk}")), "> legacy");
        assert_eq!(cli(&mut a, &std::format!("get crypto {name}")), "> legacy");
        for (line, want) in [
            ("set crypto", "Error: policy is legacy, v2 or v2only"),
            ("set crypto v2", "Error: policy is legacy, v2 or v2only"),
            ("set crypto nobody v2", "Error: contact not found"),
            ("get crypto nobody", "Error: contact not found"),
            ("get crypto.ch", "Error: channel not found"),
            ("get crypto.ch nosuch", "Error: channel not found"),
            ("get crypto.ch 3", "Error: channel not found"),
            (
                "get crypto.ch 99999999999999999999",
                "Error: channel not found",
            ),
            (
                "set crypto.ch Public",
                "Error: policy is legacy, v2 or v2only",
            ),
            (
                "set crypto.ch Public v3",
                "Error: policy is legacy, v2 or v2only",
            ),
            ("set crypto.ch nosuch v2", "Error: channel not found"),
        ] {
            assert_eq!(cli(&mut a, line), want, "{line}");
        }
        assert_eq!(
            cli(&mut a, &std::format!("set crypto {bk} V2")),
            "Error: policy is legacy, v2 or v2only"
        );
        assert_eq!(cli(&mut a, &std::format!("set crypto {name} v2only")), "OK");
        assert_eq!(cli(&mut a, "set crypto.ch 0 v2"), "OK");
        assert_eq!(
            cli(&mut a, "get crypto"),
            std::format!("> {name}=v2only,#Public=v2")
        );
        assert_eq!(cli(&mut a, &std::format!("set crypto {bk} legacy")), "OK");
        assert_eq!(cli(&mut a, "set crypto.ch Public legacy"), "OK");
        assert_eq!(cli(&mut a, "get crypto"), std::format!("> {name}=legacy"));
        // A tag is echoed, as for every CLI line.
        assert_eq!(cli(&mut a, "ab|get crypto.ch 0"), "ab|> legacy");
        // The console takes the same commands.
        a.rig.console.push_input(b"get crypto.ch 0\r");
        a.step();
        assert!(
            a.rig
                .console
                .output_str()
                .ends_with("get crypto.ch 0\r\n  -> > legacy\r\n")
        );
    }

    #[test]
    fn get_crypto_is_cut_to_the_reply() {
        let mut n = Node::new(90);
        for i in 0..CRYPTO_POL_MAX as u8 {
            n.role
                .h()
                .crypto
                .set(PeerKind::Contact, &[i; 8], CryptoPolicy::V2Only)
                .expect("room");
        }
        let r = cli(&mut n, "get crypto");
        assert!(r.starts_with("> 0000000000000000=v2only,"), "{r}");
        assert!(r.ends_with(",..."), "{r}");
        assert!(r.len() < meshcore::consts::MAX_FRAME_SIZE);
    }

    #[test]
    fn remote_contacts_never_reach_the_crypto_commands() {
        let (mut a, mut b) = pair();
        // B lets A run CLI commands (flag 0x10).
        let r = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
        let mut upd = r.clone();
        upd[0] = CMD_ADD_UPDATE_CONTACT;
        upd[34] = 0x10;
        assert_eq!(b.one(&upd), [RESP_CODE_OK]);
        let line = std::format!("set crypto {} v2only", hex8(&a.pub_key()));
        a.one(&send_txt(&b.pub_key(), 3, 0, line.as_bytes()));
        run(&mut a, &mut b, 4000);
        a.drain();
        let m = a.one(&[CMD_SYNC_NEXT_MESSAGE]);
        let reply = ContactMsg::decode(&m).expect("cli reply");
        assert_ne!(reply.data, b"OK");
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> legacy");
        assert_eq!(cli(&mut b, "get crypto"), "> none");
    }

    /// A contact of type `ty` (2 repeater, 3 room server, 4 sensor) named `name`.
    fn typed_contact(key: [u8; 32], name: &[u8], ty: u8) -> Vec<u8> {
        let mut f = contact_bytes(key, name, None);
        f[33] = ty;
        f
    }

    #[test]
    fn a_server_contact_is_always_legacy() {
        use meshcore::consts::PAYLOAD_TYPE_ANON_REQ;
        let mut n = Node::new(91);
        let room = some_key(910);
        let rep = some_key(911);
        assert_eq!(n.one(&typed_contact(room, b"room", 3)), [RESP_CODE_OK]);
        assert_eq!(n.one(&typed_contact(rep, b"rep", 2)), [RESP_CODE_OK]);
        n.drain();
        // The CLI refuses v2 for a server; legacy is OK and stores nothing.
        for p in ["v2", "v2only"] {
            for who in ["room", "rep"] {
                assert_eq!(
                    cli(&mut n, &std::format!("set crypto {who} {p}")),
                    "Error: not a chat contact"
                );
            }
        }
        assert_eq!(cli(&mut n, "set crypto room legacy"), "OK");
        assert_eq!(cli(&mut n, "get crypto"), "> none");

        // A v2only entry for the room in the file (an older image, or an edited file) is
        // ignored: its login and its posts are still sealed V1.
        n.role
            .h()
            .crypto
            .set(PeerKind::Contact, &contact_key(&room), CryptoPolicy::V2Only)
            .expect("room");
        block_on(
            n.role
                .save(SaveMask::CRYPTO | SaveMask::CONTACTS, &mut n.store),
        )
        .expect("save");
        let store = core::mem::take(&mut n.store);
        let mut m = Node::boot_on(91, store, 0).0;
        m.rig.link.connect();
        m.step();
        m.one(&[CMD_DEVICE_QUERY, 3]);
        assert_eq!(
            m.role
                .h()
                .crypto
                .stored(PeerKind::Contact, &contact_key(&room)),
            Some(Stored::V2Only)
        );
        assert_eq!(cli(&mut m, "get crypto room"), "> legacy");
        let mut login = key_cmd(CMD_SEND_LOGIN, &room);
        login.extend_from_slice(b"password");
        assert_eq!(m.one(&login)[0], RESP_CODE_SENT);
        let air = capture(&mut m, 500);
        let anon: Vec<_> = air
            .iter()
            .filter_map(|f| {
                let mut p = Packet::new();
                p.read_from(f).ok()?;
                (p.payload_type() == PAYLOAD_TYPE_ANON_REQ)
                    .then(|| classify(usize::from(p.payload_len) - 33))
            })
            .collect();
        assert_eq!(anon, [Some(Envelope::V1)], "the login is V1");
        m.one(&send_txt(&room, TXT_TYPE_PLAIN, T0_RTC, b"post"));
        assert_eq!(text_envs(&capture(&mut m, 500)), [Envelope::V1]);
        // Removing the stale entry is `set ... legacy`.
        assert_eq!(cli(&mut m, "set crypto room legacy"), "OK");
        assert_eq!(cli(&mut m, "get crypto"), "> none");

        // A server is never marked for an upgrade, and v1 from it is never refused.
        use meshcore::chat::ChatHandler;
        let snap = m
            .role
            .zc
            .inner_mut()
            .tables()
            .contacts()
            .iter()
            .find(|c| c.id.pub_key == rep)
            .expect("rep")
            .clone();
        let h = m.role.h();
        h.crypto
            .set(PeerKind::Contact, &contact_key(&rep), CryptoPolicy::V2Only)
            .expect("room");
        let peer = meshcore::chat::ChatPeer::Contact(&snap);
        assert!(ChatHandler::accept_envelope(h, peer, Envelope::V1));
        h.crypto.remove(PeerKind::Contact, &contact_key(&rep));
        assert!(ChatHandler::accept_envelope(h, peer, Envelope::V2Siv));
        assert_eq!(h.v2_pending, None);
    }

    #[test]
    fn the_table_is_saved_loaded_and_a_damaged_file_reported() {
        let mut n = Node::new(64);
        let k = some_key(900);
        assert_eq!(n.one(&contact_bytes(k, b"pal", None)), [RESP_CODE_OK]);
        n.drain();
        assert!(n.rig.link.push_rx(b"\x42set crypto pal v2only"));
        assert!(n.step().save.contains(SaveMask::CRYPTO));
        // An unchanged value saves nothing.
        assert!(n.rig.link.push_rx(b"\x42set crypto pal v2only"));
        assert!(!n.step().save.contains(SaveMask::CRYPTO));
        block_on(
            n.role
                .save(SaveMask::CRYPTO | SaveMask::CONTACTS, &mut n.store),
        )
        .expect("save");
        let file = n
            .store
            .get(crate::datastore::paths::COMPANION_CRYPTO_POL)
            .expect("file");
        assert_eq!(&file[..5], b"EMC1\x01");
        assert_eq!(file[5], 0);
        assert_eq!(&file[6..14], &k[..8]);
        assert_eq!(file[14], 2);

        let store = core::mem::take(&mut n.store);
        let mut m = Node::boot_on(64, store, 0).0;
        m.rig.link.connect();
        m.step();
        assert_eq!(cli(&mut m, "get crypto pal"), "> v2only");
        assert!(!m.rig.console.output_str().contains("damaged"));

        // A damaged file loads as an empty table and is reported.
        let mut store = core::mem::take(&mut m.store);
        block_on(crate::storage::Storage::write_atomic(
            &mut store,
            crate::datastore::paths::COMPANION_CRYPTO_POL,
            &mut crate::storage::SliceSource::new(b"EMC1\x01short"),
        ))
        .expect("write");
        let mut m = Node::boot_on(64, store, 0).0;
        assert!(
            m.rig.console.output_str().contains(CRYPTO_POL_DAMAGED),
            "{}",
            m.rig.console.output_str()
        );
        m.rig.link.connect();
        m.step();
        assert_eq!(
            cli(&mut m, "get crypto"),
            "> damaged file: set crypto reset starts empty"
        );
        assert_eq!(cli(&mut m, "get crypto pal"), "> legacy");
    }

    #[test]
    fn a_remote_cli_reply_uses_the_contacts_envelope() {
        let (mut a, mut b) = pair();
        // B lets A run CLI commands (flag 0x10), and talks to A only in v2.
        let r = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &a.pub_key()));
        let mut upd = r.clone();
        upd[0] = CMD_ADD_UPDATE_CONTACT;
        upd[34] = 0x10;
        assert_eq!(b.one(&upd), [RESP_CODE_OK]);
        set_policy(&mut b, &a.pub_key(), "v2only");
        set_policy(&mut a, &b.pub_key(), "v2");
        a.one(&send_txt(&b.pub_key(), 3, 0, b"ver"));
        let cmd = capture(&mut a, 500);
        assert_eq!(text_envs(&cmd), [Envelope::V2Siv]);
        deliver(&mut b, &cmd);
        let reply = capture(&mut b, 3000);
        let envs = text_envs(&reply);
        assert!(!envs.is_empty(), "a reply was sent");
        assert!(envs.iter().all(|&e| e == Envelope::V2Siv), "{envs:?}");
        deliver(&mut a, &reply);
        a.step();
        let m = inbox(&mut a);
        assert_eq!(m.len(), 1);
        assert!(
            ContactMsg::decode(&m[0])
                .expect("cli reply")
                .data
                .starts_with(b"v1.18.2-zephcore")
        );
    }

    #[test]
    fn deleting_a_contact_frees_its_entry_and_clear_drops_one() {
        let (mut a, b) = pair();
        let bk = b.pub_key();
        set_policy(&mut a, &bk, "v2only");
        assert_eq!(a.one(&key_cmd(CMD_REMOVE_CONTACT, &bk)), [RESP_CODE_OK]);
        assert_eq!(cli(&mut a, "get crypto"), "> none");

        // An entry whose contact is gone (an older file, say) is dropped by its hex prefix.
        let gone = some_key(4242);
        a.role
            .h()
            .crypto
            .set(PeerKind::Contact, &contact_key(&gone), CryptoPolicy::V2)
            .expect("room");
        let hex = hex8(&gone);
        assert_eq!(cli(&mut a, &std::format!("set crypto {hex} clear")), "OK");
        assert_eq!(
            cli(&mut a, &std::format!("set crypto {hex} clear")),
            "Error: not in list"
        );
        assert_eq!(cli(&mut a, "set crypto ABCD clear"), "Error: not in list");
        // A live contact: `clear` removes even a pin (it is then plain legacy again).
        let ak = a.pub_key();
        let mut b = b;
        set_policy(&mut b, &ak, "legacy");
        assert_eq!(
            cli(&mut b, &std::format!("set crypto {} clear", hex8(&ak))),
            "OK"
        );
        assert_eq!(
            b.role
                .h()
                .crypto
                .stored(PeerKind::Contact, &contact_key(&ak)),
            None
        );
        // Channels: by name, and by the key `get crypto` shows once the channel is gone.
        assert_eq!(cli(&mut a, "set crypto.ch Public v2"), "OK");
        assert_eq!(cli(&mut a, "set crypto.ch Public clear"), "OK");
        assert_eq!(cli(&mut a, "get crypto"), "> none");
        a.role
            .h()
            .crypto
            .set(PeerKind::Channel, &[0x5A; 8], CryptoPolicy::V2Only)
            .expect("room");
        assert_eq!(cli(&mut a, "get crypto"), "> #5A5A5A5A5A5A5A5A=v2only");
        assert_eq!(cli(&mut a, "set crypto.ch #5A5A5A5A5A5A5A5A clear"), "OK");
        assert_eq!(
            cli(&mut a, "set crypto.ch #5A5A5A5A5A5A5A5A clear"),
            "Error: not in list"
        );
        assert_eq!(
            cli(&mut a, "set crypto.ch nosuch clear"),
            "Error: channel not found"
        );
    }

    #[test]
    fn automatic_upgrades_leave_room_for_the_users_entries() {
        let (mut a, mut b) = pair();
        // B's table holds only automatic upgrades from strangers.
        for i in 0..CRYPTO_POL_MAX as u8 {
            b.role.h().crypto.auto_upgrade(&[i; 8]);
        }
        assert_eq!(
            b.role.h().crypto.entries().len(),
            super::super::crypto_pol::CRYPTO_POL_AUTO_MAX
        );
        // A real contact's upgrade still lands (the oldest automatic entry goes) ...
        set_policy(&mut a, &b.pub_key(), "v2");
        let sent = dm(&mut a, &b, T0_RTC, b"hi");
        deliver(&mut b, &sent);
        b.step();
        assert_eq!(policy_of(&mut b, &a.pub_key()), "> v2");
        assert_eq!(b.role.h().crypto.stored(PeerKind::Contact, &[0; 8]), None);
        // ... and so does every setting of the user's.
        for i in 0..CRYPTO_POL_MAX as u8 {
            b.role
                .h()
                .crypto
                .set(PeerKind::Channel, &[i; 8], CryptoPolicy::V2)
                .expect("the user's half is free");
        }
    }

    #[test]
    fn a_damaged_file_is_kept_until_the_user_resets() {
        let mut n = Node::new(66);
        let k = some_key(901);
        assert_eq!(n.one(&contact_bytes(k, b"pal", None)), [RESP_CODE_OK]);
        n.drain();
        block_on(n.role.save(SaveMask::CONTACTS, &mut n.store)).expect("save");
        let mut store = core::mem::take(&mut n.store);
        let bad: &[u8] = b"EMC1\x01damaged!";
        block_on(crate::storage::Storage::write_atomic(
            &mut store,
            crate::datastore::paths::COMPANION_CRYPTO_POL,
            &mut crate::storage::SliceSource::new(bad),
        ))
        .expect("write");
        let mut m = Node::boot_on(66, store, 0).0;
        m.rig.link.connect();
        m.step();
        assert_eq!(
            cli(&mut m, "get crypto"),
            "> damaged file: set crypto reset starts empty"
        );
        for line in [
            "set crypto pal v2",
            "set crypto.ch 0 v2only",
            "set crypto pal clear",
        ] {
            assert_eq!(
                cli(&mut m, line),
                "Error: policy file damaged, set crypto reset first",
                "{line}"
            );
        }
        assert_eq!(cli(&mut m, "get crypto pal"), "> legacy");
        // A save asked for anyway leaves the file alone.
        block_on(m.role.save(SaveMask::CRYPTO, &mut m.store)).expect("save");
        assert_eq!(
            m.store.get(crate::datastore::paths::COMPANION_CRYPTO_POL),
            Some(bad)
        );
        // The user starts over: an empty table, saved.
        assert!(m.rig.link.push_rx(b"\x42set crypto reset"));
        assert!(m.step().save.contains(SaveMask::CRYPTO));
        block_on(m.role.save(SaveMask::CRYPTO, &mut m.store)).expect("save");
        assert_eq!(
            m.store.get(crate::datastore::paths::COMPANION_CRYPTO_POL),
            Some(&b"EMC1\0"[..])
        );
        assert_eq!(cli(&mut m, "get crypto"), "> none");
        assert_eq!(cli(&mut m, "set crypto pal v2"), "OK");
    }

    #[test]
    fn damaged_packet_recovery_skips_v2only_peers() {
        use super::super::dmg::{DMG_ALL_MAX_KEYS, DmgKeys, DmgTarget};
        let (mut a, b) = pair();
        let bk = b.pub_key();
        let lists = |a: &mut Node| {
            a.role.with_dmg(|_, keys| {
                let mut dm = heapless::Vec::<DmgTarget, DMG_ALL_MAX_KEYS>::new();
                let mut ch = heapless::Vec::<DmgTarget, DMG_ALL_MAX_KEYS>::new();
                keys.candidates(false, None, &mut ch);
                // Last: a hash-matched list lets the secret be computed.
                keys.candidates(true, Some(bk[0]), &mut dm);
                let mut s = [0u8; 32];
                let read = keys.secret(DmgTarget::Contact(contact_key(&bk)), &mut s);
                (dm.len(), ch.len(), read)
            })
        };
        assert_eq!(lists(&mut a), (1, 1, true));
        set_policy(&mut a, &bk, "v2");
        assert_eq!(lists(&mut a), (1, 1, true), "v2 still accepts v1");
        set_policy(&mut a, &bk, "v2only");
        assert_eq!(cli(&mut a, "set crypto.ch Public v2only"), "OK");
        assert_eq!(lists(&mut a), (0, 0, false));
    }

    #[test]
    fn a_failed_save_is_retried() {
        let mut n = Node::new(68);
        let k = some_key(960);
        assert_eq!(n.one(&contact_bytes(k, b"pal", None)), [RESP_CODE_OK]);
        n.drain();
        assert!(n.rig.link.push_rx(b"\x42set crypto pal v2"));
        assert!(n.step().save.contains(SaveMask::CRYPTO));
        n.store.fail_writes = 1;
        assert!(block_on(n.role.save(SaveMask::CRYPTO, &mut n.store)).is_err());
        assert_eq!(n.role.h().crypto_retry, Some(CONTACTS_RETRY_MS));
        assert_eq!(n.role.next_deadline(n.t), Some(n.t));
        assert!(!n.step().save.contains(SaveMask::CRYPTO));
        assert_eq!(n.role.h().dirty_crypto, Some(n.t + CONTACTS_RETRY_MS));
        n.t += CONTACTS_RETRY_MS;
        assert!(n.step().save.contains(SaveMask::CRYPTO));
        block_on(n.role.save(SaveMask::CRYPTO, &mut n.store)).expect("save");
        assert_eq!(n.role.h().crypto_retry, None);
        // A retry still pending is flushed with a halt.
        n.store.fail_writes = 1;
        assert!(block_on(n.role.save(SaveMask::CRYPTO, &mut n.store)).is_err());
        n.step();
        assert!(n.rig.link.push_rx(b"\x13reboot"));
        assert!(n.step().save.contains(SaveMask::CRYPTO));
    }
}

// ---- route hold and flooded ACKs for repeats (ZephCore 1.19.0) --------------------------------
//
// The oracle transcripts (`route_hold`, `route_hold_lru`, `repeat_ack` in companion.json) check
// these rules against ZephCore frame by frame; these tests cover the firmware side of them.

/// The fingerprint of the route to `who` stored on `n`.
fn route_fp_on(n: &mut Node, who: &[u8; 32]) -> u32 {
    let mut t = n.role.zc.inner_mut().tables();
    let c = t.lookup_contact_by_pub_key(who, 32).expect("contact");
    super::route_hold::route_fingerprint(&c.out_path, c.out_path_len)
}

/// A pair that has learned direct routes both ways (a flooded DM each way, acked by a path).
fn routed_pair() -> (Box<Node>, Box<Node>) {
    let (mut a, mut b) = pair();
    a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"x"));
    run(&mut a, &mut b, 3000);
    b.one(&send_txt(&a.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"y"));
    run(&mut a, &mut b, 3000);
    a.drain();
    b.drain();
    (a, b)
}

/// `a` sends `b` a direct text that `b` acknowledges; returns its `SENT` frame.
fn delivered_direct(a: &mut Node, b: &mut Node, ts: u32) -> SentFrame {
    let s = SentFrame::decode(&a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, ts, b"direct")))
        .expect("sent");
    assert_eq!(s.is_flood, 0);
    run(a, b, 3000);
    assert!(
        a.drain().iter().any(|f| f[0] == PUSH_CODE_SEND_CONFIRMED),
        "not confirmed"
    );
    s
}

#[test]
fn an_acked_direct_text_holds_its_route() {
    let (mut a, mut b) = routed_pair();
    let bk = b.pub_key();
    let fp = route_fp_on(&mut a, &bk);
    // A flooded text proved no route.
    assert!(!a.role.handler().route_hold.holds(&bk, fp));
    delivered_direct(&mut a, &mut b, T0_RTC + 1);
    assert!(a.role.handler().route_hold.holds(&bk, fp));
    // Not for another route, and not for another contact.
    assert!(!a.role.handler().route_hold.holds(&bk, fp ^ 1));
    assert!(!a.role.handler().route_hold.holds(&a.pub_key(), fp));
}

#[test]
fn reset_path_lets_a_held_route_go() {
    let (mut a, mut b) = routed_pair();
    let bk = b.pub_key();
    delivered_direct(&mut a, &mut b, T0_RTC + 1);
    let fp = route_fp_on(&mut a, &bk);
    assert_eq!(a.one(&key_cmd(CMD_RESET_PATH, &bk)), [RESP_CODE_OK]);
    assert!(!a.role.handler().route_hold.holds(&bk, fp));
    // An unknown contact: NOT_FOUND, as before.
    assert_eq!(
        a.one(&key_cmd(CMD_RESET_PATH, &[0x99; 32])),
        [RESP_CODE_ERR, ERR_CODE_NOT_FOUND]
    );
}

#[test]
fn two_unanswered_direct_texts_let_a_held_route_go() {
    let (mut a, mut b) = routed_pair();
    let bk = b.pub_key();
    delivered_direct(&mut a, &mut b, T0_RTC + 1);
    let fp = route_fp_on(&mut a, &bk);
    for (k, still_held) in [(2, true), (3, false)] {
        // The other node never hears it (the frame is dropped), so no ACK comes back.
        let s = SentFrame::decode(&a.one(&send_txt(&bk, TXT_TYPE_PLAIN, T0_RTC + k, b"lost")))
            .expect("sent");
        assert_eq!(s.is_flood, 0);
        let sent_at = a.t;
        // The role asks to be woken when the wait runs out, so the miss counts on time.
        assert_eq!(
            a.role
                .next_deadline(a.t)
                .map(|t| t.wrapping_sub(sent_at) <= s.est_timeout_ms),
            Some(true)
        );
        assert_eq!(
            a.role.handler().ack_wait_deadline(a.t),
            Some(sent_at + s.est_timeout_ms)
        );
        a.t += s.est_timeout_ms - 1;
        a.step();
        assert!(a.role.handler().route_hold.holds(&bk, fp)); // not yet run out
        a.t += 1;
        a.step();
        assert_eq!(a.role.handler().route_hold.holds(&bk, fp), still_held);
        assert_eq!(a.role.handler().ack_wait_deadline(a.t), None); // counted once
        a.radio().tx_log.clear();
    }
}

#[test]
fn a_flooded_text_has_no_ack_wait_deadline() {
    let (mut a, b) = pair();
    let s = SentFrame::decode(&a.one(&send_txt(&b.pub_key(), TXT_TYPE_PLAIN, T0_RTC, b"f")))
        .expect("sent");
    assert_eq!(s.is_flood, 1);
    assert_eq!(a.role.handler().ack_wait_deadline(a.t), None);
}

#[test]
fn a_restart_forgets_held_routes() {
    big_stack(|| {
        let (mut a, mut b) = routed_pair();
        let bk = b.pub_key();
        delivered_direct(&mut a, &mut b, T0_RTC + 1);
        let fp = route_fp_on(&mut a, &bk);
        assert!(a.role.handler().route_hold.holds(&bk, fp));
        // The route itself is saved with the contacts; the hold is RAM only.
        block_on(a.role.save(SaveMask::CONTACTS, &mut a.store)).expect("save");
        let Node { store, .. } = *a;
        let (mut m, _) = Node::boot_on(1, store, 0);
        assert_eq!(route_fp_on(&mut m, &bk), fp);
        assert!(!m.role.handler().route_hold.holds(&bk, fp));
    });
}

/// The app on `b` sends `a` a text with this attempt number; returns the route type of the ACK
/// `a` sends back (the only packet it sends).
fn ack_route_for_attempt(a: &mut Node, b: &mut Node, ts: u32, attempt: u8) -> u8 {
    let mut f = send_txt(&a.pub_key(), TXT_TYPE_PLAIN, ts, b"are you there");
    f[2] = attempt;
    let s = SentFrame::decode(&b.one(&f)).expect("sent");
    assert_eq!(s.is_flood, 0);
    let mut sent = Vec::new();
    for _ in 0..300 {
        a.t += 10;
        b.t += 10;
        a.step();
        b.step();
        while let Some(f) = b.radio().tx_log.pop_front() {
            a.radio().push_rx(&f, 32, -60);
        }
        while let Some(f) = a.radio().tx_log.pop_front() {
            // A flood whose echo is not heard is sent again, byte for byte: one packet.
            if !sent.iter().any(|s: &Vec<u8>| s[..] == f[..]) {
                sent.push(f.to_vec());
            }
            b.radio().push_rx(&f, 32, -60);
        }
    }
    assert_eq!(sent.len(), 1, "{sent:02x?}");
    let hdr = sent[0][0];
    assert_eq!((hdr >> 2) & 0x0F, meshcore::consts::PAYLOAD_TYPE_ACK);
    hdr & 0x03
}

#[test]
fn only_the_first_repeat_of_a_dm_gets_a_flooded_ack() {
    use meshcore::consts::{ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD};
    let (mut a, mut b) = routed_pair();
    let ts = T0_RTC + 50;
    assert_eq!(
        ack_route_for_attempt(&mut a, &mut b, ts, 0),
        ROUTE_TYPE_DIRECT
    );
    assert_eq!(
        ack_route_for_attempt(&mut a, &mut b, ts, 1),
        ROUTE_TYPE_FLOOD
    );
    assert_eq!(
        ack_route_for_attempt(&mut a, &mut b, ts, 2),
        ROUTE_TYPE_DIRECT
    );
    assert_eq!(
        ack_route_for_attempt(&mut a, &mut b, ts, 3),
        ROUTE_TYPE_DIRECT
    );
    // Another text: direct again, and its own first repeat floods.
    assert_eq!(
        ack_route_for_attempt(&mut a, &mut b, ts + 1, 0),
        ROUTE_TYPE_DIRECT
    );
    assert_eq!(
        ack_route_for_attempt(&mut a, &mut b, ts + 1, 1),
        ROUTE_TYPE_FLOOD
    );
}

#[test]
fn a_repeated_dm_lets_our_held_route_go() {
    let (mut a, mut b) = routed_pair();
    let bk = b.pub_key();
    delivered_direct(&mut a, &mut b, T0_RTC + 1);
    let fp = route_fp_on(&mut a, &bk);
    assert!(a.role.handler().route_hold.holds(&bk, fp));
    ack_route_for_attempt(&mut a, &mut b, T0_RTC + 60, 0);
    assert!(a.role.handler().route_hold.holds(&bk, fp)); // a first copy is no sign
    ack_route_for_attempt(&mut a, &mut b, T0_RTC + 60, 1);
    assert!(!a.role.handler().route_hold.holds(&bk, fp)); // the ACK never got there
}

/// An app's edit of a room server contact keeps how far its posts have been read (`sync_since`,
/// which the app's frame does not carry): with 0 the room sends its old posts again.
#[test]
fn an_app_edit_keeps_sync_since() {
    let (a, mut b) = pair();
    let key = a.pub_key();
    let sync_since = |b: &mut Node| {
        let mut t = b.role.zc.inner_mut().tables();
        t.lookup_contact_by_pub_key(&key, 32).expect("a").sync_since
    };
    {
        let mut t = b.role.zc.inner_mut().tables();
        t.lookup_contact_by_pub_key(&key, 32).expect("a").sync_since = 1_700_000_123;
    }
    let mut upd = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &key));
    upd[0] = CMD_ADD_UPDATE_CONTACT;
    upd[34] ^= 1; // the favourite flag
    assert_eq!(b.one(&upd), [RESP_CODE_OK]);
    let stored = b.one(&key_cmd(CMD_GET_CONTACT_BY_KEY, &key));
    assert_eq!(stored[34], upd[34], "the edit itself is stored");
    assert_eq!(sync_since(&mut b), 1_700_000_123);
    // Removed and added again it is a new contact, which has read nothing.
    assert_eq!(b.one(&key_cmd(CMD_REMOVE_CONTACT, &key)), [RESP_CODE_OK]);
    assert_eq!(b.one(&upd), [RESP_CODE_OK]);
    assert_eq!(sync_since(&mut b), 0);
}

/// A telemetry request over the longest paths is answered with a path return that holds the
/// largest reading this node has: position and both environment sensors with every value.
#[test]
fn telemetry_requests_over_long_paths_are_answered() {
    use crate::cli::{GpsInfo, GpsState};
    use crate::environment::{EnvReading, EnvSlot};
    use crate::roles::server::longpath::{PATHS, as_flood};
    for (hash_size, hops, _) in PATHS {
        let (mut a, mut b) = pair();
        {
            let prefs = &mut b.role.h().prefs;
            prefs.telemetry_mode_base = 2;
            prefs.telemetry_mode_loc = 2;
            prefs.telemetry_mode_env = 2;
        }
        let g = fake_gps(&mut b);
        g.available.set(true);
        g.enabled.set(true);
        g.info.set(Some(GpsInfo {
            state: GpsState::Standby,
            satellites: 8,
            last_fix_age_s: 5,
            next_search_s: 100,
            acquiring_s: 0,
            fix_live: false,
            position_ndeg: Some((48_117_300_000, 11_516_666_667)),
        }));
        let slot = EnvSlot {
            present: true,
            last: Some((
                EnvReading {
                    temperature_c: Some(20.0),
                    humidity_pct: Some(50.0),
                    pressure_hpa: Some(1000.0),
                    gas_ohm: Some(12_345),
                },
                u64::from(b.t),
            )),
        };
        b.rig.board.env = Some([slot; 2]);
        b.step();
        let mut reading = [0u8; 200];
        let n = b.role.h().self_telemetry(0xFF, &mut reading);
        // Voltage, position, two sensors of five records each, MCU temperature.
        assert_eq!(n, 4 + 11 + 2 * 21 + 4);

        let mut f = vec![CMD_SEND_TELEMETRY_REQ, 0, 0, 0];
        f.extend_from_slice(&b.pub_key());
        a.one(&f);
        let mut request = None;
        for _ in 0..500 {
            a.t += 10;
            a.step();
            if let Some(tx) = a.radio().tx_log.pop_front() {
                request = Some(tx.to_vec());
                break;
            }
        }
        let request = as_flood(&request.expect("request sent"), hash_size, hops);
        assert!(b.radio().push_rx(&request, 32, -60));
        let mut answered = false;
        let mut got = Vec::new();
        for _ in 0..500 {
            b.t += 10;
            b.step();
            while let Some(tx) = b.radio().tx_log.pop_front() {
                let mut p = Packet::new();
                assert!(p.read_from(&tx).is_ok());
                answered |= p.payload_type() == meshcore::consts::PAYLOAD_TYPE_PATH;
                a.radio().push_rx(&tx, 32, -60);
            }
            a.t += 10;
            a.step();
            got.extend(a.drain());
        }
        assert!(answered, "{hops} hops of {hash_size} bytes");
        let r = got
            .iter()
            .find(|f| f[0] == PUSH_CODE_TELEMETRY_RESPONSE)
            .unwrap_or_else(|| panic!("no telemetry after {hops} hops of {hash_size} bytes"));
        // The whole reading, then only the cipher's zero padding.
        assert_eq!(&r[8..8 + n], &reading[..n]);
        assert!(r[8 + n..].iter().all(|&x| x == 0), "{r:02x?}");
    }
}
