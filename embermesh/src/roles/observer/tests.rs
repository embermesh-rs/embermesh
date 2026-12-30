//! Observer tests over a fake uplink, a scripted radio, the testkit doubles and `RamStorage`.
//! Expected texts are transcribed from ZephCore `helpers/MeshcoreJson.h`,
//! `app/ObserverMesh.cpp` and `app/main_observer.cpp`.

use std::boxed::Box;
use std::collections::VecDeque;
use std::format;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::dispatcher::Env;
use meshcore::identity::LocalIdentity;
use meshcore::packet::Packet;
use meshcore::radio::{RadioStats, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::{CryptoRng, Rng};
use meshcore::time::{ClockError, RtcClock};

use super::advert::*;
use super::json::*;
use super::*;
use crate::board::Board;
use crate::cli::{CliCaps, OtaStart, OtaStop};
use crate::effects::Effects;
use crate::prefs::{BuildDefaults, set_cstr};
use crate::storage::StorageUsage;
use crate::storage::ram::{RamStorage, block_on};
use crate::testkit::{
    BufConsole, FakeBoard, ManualClock, QueueLink, RecordingRadioCtl, XorShiftRng,
};
use crate::uplink::{
    BROKERS_PATH, BrokerCfg, CA_MAX, CA_PATH, CREDS_PATH, LinkState, MAX_BROKERS, PUB_PAYLOAD_MAX,
    Reconnect, SlotState, SntpSample, TopicKind, UplinkCommon, UplinkNews,
};

// ---------------------------------------------------------------------------------------------
// Doubles
// ---------------------------------------------------------------------------------------------

/// What one `configure` call handed over.
struct Configured {
    common: UplinkCommon,
    brokers: Vec<BrokerCfg>,
}

/// Records everything the role hands to the network side.
#[derive(Default)]
struct FakeUplink {
    configs: Vec<(Configured, Reconnect)>,
    ca: Option<Vec<u8>>,
    published: Vec<(TopicKind, Vec<u8>)>,
    /// The target mask of each published message.
    targets: Vec<u8>,
    tokens: Vec<(usize, Option<Vec<u8>>)>,
    link: LinkState,
    /// Slot states; a slot not set here is up for slot 0 while `link.mqtt_connected`.
    slots: [Option<SlotState>; MAX_BROKERS],
    lost: [u32; MAX_BROKERS],
    news: UplinkNews,
    refuse: bool,
}

impl FakeUplink {
    fn last_cfg(&self) -> &UplinkCommon {
        &self.configs.last().expect("configured").0.common
    }
    fn last_brokers(&self) -> &[BrokerCfg] {
        &self.configs.last().expect("configured").0.brokers
    }
    fn texts(&self) -> Vec<(TopicKind, String)> {
        self.published
            .iter()
            .map(|(t, p)| (*t, String::from_utf8(p.clone()).expect("utf-8")))
            .collect()
    }
}

impl UplinkPort for FakeUplink {
    fn configure(&mut self, common: &UplinkCommon, brokers: &[BrokerCfg], reconnect: Reconnect) {
        self.configs.push((
            Configured {
                common: common.clone(),
                brokers: brokers.to_vec(),
            },
            reconnect,
        ));
    }
    fn set_ca(&mut self, pem: &[u8]) {
        self.ca = Some(pem.to_vec());
    }
    fn publish(&mut self, targets: u8, topic: TopicKind, payload: &[u8]) -> bool {
        if self.refuse {
            return false;
        }
        self.published.push((topic, payload.to_vec()));
        self.targets.push(targets);
        true
    }
    fn post_token(&mut self, slot: usize, token: Option<&[u8]>) {
        self.tokens.push((slot, token.map(<[u8]>::to_vec)));
    }
    fn link(&self) -> LinkState {
        self.link
    }
    fn slot_state(&self, slot: usize) -> SlotState {
        match self.slots.get(slot).copied().flatten() {
            Some(s) => s,
            None if slot == 0 && self.link.mqtt_connected => SlotState::Up,
            None => SlotState::Disabled,
        }
    }
    fn take_news(&mut self) -> UplinkNews {
        core::mem::take(&mut self.news)
    }
    fn overruns(&self, slot: usize) -> u32 {
        self.lost.get(slot).copied().unwrap_or(0)
    }
}

/// The testkit board with scripted `start ota` / `stop ota` answers.
struct OtaBoard {
    inner: FakeBoard,
    start: OtaStart,
    stop: OtaStop,
}

impl Default for OtaBoard {
    fn default() -> Self {
        Self {
            inner: FakeBoard::default(),
            start: OtaStart::Unavailable,
            stop: OtaStop::NotSupported,
        }
    }
}

impl Board for OtaBoard {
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
    fn reset_reason(&self) -> &str {
        self.inner.reset_reason()
    }
    fn boot_voltage_mv(&self) -> u16 {
        self.inner.boot_voltage_mv()
    }
    fn shutdown_reason(&self) -> &str {
        self.inner.shutdown_reason()
    }
    fn storage_kb(&self) -> Option<StorageUsage> {
        self.inner.storage_kb()
    }
    fn ota_start(&mut self) -> OtaStart {
        self.start.clone()
    }
    fn ota_stop(&mut self) -> OtaStop {
        self.stop
    }
}

/// A radio fed frames with their SNR (quarter dB), RSSI and score.
#[derive(Default)]
struct ScriptRadio {
    rx: VecDeque<(Vec<u8>, i8, i16, f32)>,
    score: f32,
    noise: i16,
    recv_errors: u32,
    tx: u32,
}

impl Radio for ScriptRadio {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let (f, snr_q4, rssi_dbm, score) = self.rx.pop_front()?;
        buf[..f.len()].copy_from_slice(&f);
        self.score = score;
        Some(RxMeta {
            len: f.len() as u8,
            snr_q4,
            rssi_dbm,
        })
    }
    fn est_airtime_ms(&self, _len: usize) -> u32 {
        50
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        self.score
    }
    fn start_send_raw(&mut self, _frame: &[u8]) -> Result<(), TxStartError> {
        self.tx += 1;
        Err(TxStartError::Blocked)
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        None
    }
    fn is_tx_active(&self) -> bool {
        false
    }
    fn on_send_finished(&mut self) {}
    fn is_in_recv_mode(&self) -> bool {
        true
    }
    fn is_receiving(&mut self) -> bool {
        false
    }
    fn noise_floor(&self) -> i16 {
        self.noise
    }
    fn stats(&self) -> RadioStats {
        RadioStats {
            recv_errors: self.recv_errors,
            recv: 44,
            sent: 0,
        }
    }
}

/// A wall clock that, like `WallClock`, refuses a backward step except from the mesh sync or
/// an external reference.
struct TestRtc(u32);
impl RtcClock for TestRtc {
    fn now(&self) -> u32 {
        self.0
    }
    fn set(&mut self, t: u32, src: TimeSource) -> Result<(), ClockError> {
        if t < self.0 && !matches!(src, TimeSource::MeshConsensus | TimeSource::Gps) {
            return Err(ClockError::BackwardStep);
        }
        self.0 = t;
        Ok(())
    }
}

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

type Store = RamStorage<12, 6144>;
type Obs = ObserverRole<ScriptRadio, FakeUplink>;

const T0: u32 = 1_800_000_000;

fn cfg() -> BootCfg {
    BootCfg {
        firmware_version: "1.19.0.1",
        build_date: "2026 Nov 30",
        manufacturer: "XIAO ESP32S3",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        build_epoch: 1_790_000_000,
        adv_blob_slots: 20,
    }
}

struct Node {
    role: Box<Obs>,
    clock: ManualClock,
    rtc: TestRtc,
    rng: XorShiftRng,
    link: QueueLink<2>,
    console: BufConsole<16384>,
    board: OtaBoard,
    radio: RecordingRadioCtl,
    store: Store,
    last: Effects,
}

macro_rules! sys {
    ($n:expr) => {
        Sys {
            env: Env {
                ms: &$n.clock,
                rtc: &mut $n.rtc,
                rng: &mut $n.rng,
            },
            link: &mut $n.link,
            console: &mut $n.console,
            board: &mut $n.board,
            radio: &mut $n.radio,
        }
    };
}

impl Node {
    fn boot_on(store: Store, now: u32) -> (Self, BootReport) {
        let mut n = Node {
            role: Box::new(ObserverRole::blank(
                ScriptRadio::default(),
                FakeUplink::default(),
            )),
            clock: ManualClock::new(),
            rtc: TestRtc(T0),
            rng: XorShiftRng(7),
            link: QueueLink::new(),
            console: BufConsole::new(),
            board: OtaBoard::default(),
            radio: RecordingRadioCtl::default(),
            store,
            last: Effects::NONE,
        };
        n.clock.set(now);
        let rep = {
            let mut sys = sys!(n);
            block_on(n.role.boot_in_place(
                &mut n.store,
                &cfg(),
                &mut sys,
                &mut TestCrypto(XorShiftRng(11)),
            ))
            .expect("boot")
        };
        (n, rep)
    }

    fn new() -> Self {
        Self::boot_on(Store::new(), 5_000).0
    }

    /// One step; saves what it asks for, as the platform does.
    fn step(&mut self) -> Effects {
        let fx = {
            let mut sys = sys!(self);
            self.role.on_event(MeshEvent::TIMER, &mut sys)
        };
        if !fx.save.is_empty() {
            block_on(self.role.save(fx.save, &mut self.store)).expect("save");
        }
        self.last = fx;
        fx
    }

    fn take_output(&mut self) -> String {
        let s = String::from_utf8_lossy(&self.console.output).into_owned();
        self.console.output.clear();
        s
    }

    /// Types `input`, steps, and returns the console output.
    fn type_bytes(&mut self, input: &[u8]) -> String {
        self.take_output();
        assert_eq!(self.console.push_input(input), input.len());
        self.step();
        self.take_output()
    }

    /// Runs one command line and returns its reply, checking the framing.
    fn cmd(&mut self, line: &str) -> String {
        let out = self.type_bytes(format!("{line}\r").as_bytes());
        let echo = masked(line);
        let rest = out
            .strip_prefix(echo.as_str())
            .unwrap_or_else(|| panic!("echo of {line:?} in {out:?}"));
        if rest == "\r\n" {
            return String::new();
        }
        let body = rest
            .strip_prefix("\r\n  -> ")
            .and_then(|r| r.strip_suffix("\r\n\r\n"))
            .unwrap_or_else(|| panic!("framing of {line:?}: {rest:?}"));
        body.into()
    }

    fn up(&mut self) -> &mut FakeUplink {
        self.role.uplink_mut()
    }

    fn hex(&self) -> String {
        String::from_utf8(self.role.core.addon.pub_hex().to_vec()).unwrap()
    }

    fn rx(&mut self, frame: &[u8], snr_q4: i8, rssi: i16, score: f32) {
        self.role
            .disp
            .radio_mut()
            .rx
            .push_back((frame.to_vec(), snr_q4, rssi, score));
        self.step();
    }
}

/// What the console echoes for `line`: secrets as `*`.
fn masked(line: &str) -> String {
    let mut out = Vec::new();
    let mut typed = Vec::new();
    for &b in line.as_bytes().iter().take(255) {
        out.push(if super::cli::is_secret_entry(&typed) {
            b'*'
        } else {
            b
        });
        typed.push(b);
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn uhex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

// ---------------------------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------------------------

fn pj<'a>(raw: &'a [u8], name: &'a [u8]) -> PacketJson<'a> {
    PacketJson {
        origin: name,
        origin_id: b"0A1B",
        epoch: 1_800_000_000,
        raw,
        packet_type: 4,
        route_direct: false,
        payload_len: 100,
        snr: 6,
        rssi: -97,
        score_x1000: 512,
        hash: Some([0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xF0, 0x0D]),
    }
}

fn packet(p: &PacketJson<'_>) -> String {
    let mut out = [0u8; 1024];
    let n = write_packet_json(&mut out, p).expect("fits");
    String::from_utf8(out[..n].to_vec()).unwrap()
}

#[test]
fn packet_json_matches_the_c_format() {
    // 1_800_000_000 = 2027-01-15 08:00:00 UTC.
    let got = packet(&pj(&[0x00, 0xAB, 0x0F], b"Observer-0A1B2C3D"));
    let want = "{\"type\":\"PACKET\",\"origin\":\"Observer-0A1B2C3D\",\"origin_id\":\"0A1B\",\
        \"timestamp\":\"2027-01-15T08:00:00.000000\",\"direction\":\"rx\",\"time\":\"08:00:00\",\
        \"date\":\"15/1/2027\",\"len\":\"3\",\"packet_type\":\"4\",\"route\":\"F\",\
        \"payload_len\":\"100\",\"raw\":\"00AB0F\",\"SNR\":\"6\",\"RSSI\":\"-97\",\"score\":\"512\",\
        \"hash\":\"DEADBEEFCAFEF00D\"}";
    assert_eq!(got, want);
}

#[test]
fn packet_json_route_hash_signs_and_empty_raw() {
    let mut p = pj(&[], b"");
    p.route_direct = true;
    p.hash = None;
    p.snr = -7;
    p.rssi = i32::MIN;
    p.score_x1000 = -1;
    p.epoch = 0;
    let s = packet(&p);
    assert!(s.contains("\"origin\":\"\""));
    assert!(s.contains("\"timestamp\":\"1970-01-01T00:00:00.000000\""));
    assert!(s.contains("\"date\":\"1/1/1970\""));
    assert!(s.contains("\"len\":\"0\""));
    assert!(s.contains("\"route\":\"D\""));
    assert!(s.contains("\"raw\":\"\""));
    assert!(s.contains("\"SNR\":\"-7\",\"RSSI\":\"-2147483648\",\"score\":\"-1\""));
    assert!(s.ends_with("\"hash\":\"0000000000000000\"}"));
}

#[test]
fn utc_parts_edges() {
    assert_eq!(utc_parts(0), (1970, 1, 1, 0, 0, 0));
    assert_eq!(utc_parts(86_399), (1970, 1, 1, 23, 59, 59));
    assert_eq!(utc_parts(68_169_600), (1972, 2, 29, 0, 0, 0));
    assert_eq!(utc_parts(951_782_400), (2000, 2, 29, 0, 0, 0));
    assert_eq!(utc_parts(2_147_483_647), (2038, 1, 19, 3, 14, 7));
    assert_eq!(utc_parts(2_147_483_648), (2038, 1, 19, 3, 14, 8));
    assert_eq!(utc_parts(4_107_542_400), (2100, 3, 1, 0, 0, 0));
    assert_eq!(utc_parts(u32::MAX), (2106, 2, 7, 6, 28, 15));
}

#[test]
fn name_is_escaped_and_nothing_else_is() {
    let mut p = pj(&[1], b"a\"b\\c\nd\re\tf");
    p.origin_id = b"ab\"cd";
    let s = packet(&p);
    assert!(
        s.contains("\"origin\":\"a\\\"b\\\\c\\u000ad\\u000de\\u0009f\",\"origin_id\":\"ab\"cd\""),
        "{s}"
    );
}

#[test]
fn an_escaped_name_is_cut_at_63_bytes_between_characters() {
    let origin = |name: &[u8]| {
        let s = packet(&pj(&[1], name));
        let at = s.find("\"origin\":\"").unwrap() + 10;
        s[at..s.find("\",\"origin_id\"").unwrap()].to_string()
    };
    // Ten escapes of six bytes, then room for three more.
    let ten = "\\u0001".repeat(10);
    assert_eq!(origin(&[1; 31]), ten);
    let tail = |rest: &[u8]| origin(&[&[1; 10][..], rest].concat());
    assert_eq!(tail(b"abcd"), format!("{ten}abc"));
    assert_eq!(tail(b"ab\"c"), format!("{ten}ab"), "nothing after the cut");
    assert_eq!(tail(b"a\"b"), format!("{ten}a\\\""));
    // A character of more bytes, and a byte that is not UTF-8, are not split either.
    assert_eq!(tail("ab\u{e9}".as_bytes()), format!("{ten}ab"));
    assert_eq!(tail("a\u{e9}b".as_bytes()), format!("{ten}a\u{e9}"));
    assert_eq!(tail(b"\xff"), ten);
    assert_eq!(origin(b"\x1f\x7f \xc3\xa9"), "\\u001f\u{7f} \u{e9}");
}

#[test]
fn capacity_follows_snprintf() {
    let p = pj(&[1, 2, 3], b"x");
    let full = packet(&p).len();
    let mut big = [0u8; 1024];
    for cap in [0, 1, 64, full - 1, full] {
        assert_eq!(
            write_packet_json(&mut big[..cap], &p),
            Err(Truncated { needed: full }),
            "{cap}"
        );
    }
    assert_eq!(write_packet_json(&mut big[..full + 1], &p), Ok(full));
}

#[test]
fn the_longest_packet_json_fits_the_payload_limit() {
    // 255 raw bytes and a 31-byte name: ZephCore's longest message.
    let raw = [0xA5u8; 255];
    let name = [b'n'; 31];
    let mut out = [0u8; PUB_PAYLOAD_MAX];
    let mut p = pj(&raw, &name);
    p.origin_id = &[b'F'; 64];
    p.payload_len = 184;
    p.snr = -128;
    p.rssi = -32768;
    p.score_x1000 = -1_000_000;
    assert!(write_packet_json(&mut out, &p).is_ok());
    // A name of 31 control bytes is cut at 63 bytes when escaped.
    p.origin = &[1; 31];
    assert!(write_packet_json(&mut out, &p).is_ok());
}

#[test]
fn the_longest_status_json_of_a_candidate_fits_the_payload_limit() {
    // A status over the limit is not sent at all. The name is one that fills its 63 bytes.
    let s = StatusJson {
        status: "online",
        epoch: u32::MAX,
        origin: &[1u8; 31],
        origin_id: &[b'F'; 64],
        freq: 2_480.123,
        bw: 1_625.0,
        sf: 12,
        cr: 8,
        model: "a board name of forty bytes, over any now",
        firmware_version: "EmberMesh v1.19.0.1-rc.99",
        battery_mv: u16::MAX,
        uptime_secs: u32::MAX,
        debug_flags: u32::MAX,
        queue_len: u32::MAX,
        noise_floor: i16::MIN,
        tx_air_secs: u32::MAX,
        rx_air_secs: u32::MAX,
        recv_errors: u32::MAX,
        packets_recv: u32::MAX,
        packets_sent: u32::MAX,
        repeat: false,
    };
    let mut out = [0u8; PUB_PAYLOAD_MAX];
    let n = write_status_json(&mut out, &s).expect("fits");
    let text = core::str::from_utf8(&out[..n]).expect("text");
    assert!(text.contains("\"firmware_version\":\"EmberMesh v1.19.0.1-rc.99\""));
}

#[test]
fn status_json_matches_the_c_format() {
    let s = StatusJson {
        status: "online",
        epoch: 1_800_000_000,
        origin: b"Alpha",
        origin_id: b"0A1B",
        freq: 869.618,
        bw: 62.5,
        sf: 7,
        cr: 5,
        model: "XIAO ESP32S3",
        firmware_version: "1.19.0.1",
        battery_mv: 0,
        uptime_secs: 3723,
        debug_flags: 0,
        queue_len: 0,
        noise_floor: -112,
        tx_air_secs: 11,
        rx_air_secs: 22,
        recv_errors: 9,
        packets_recv: 44,
        packets_sent: 55,
        repeat: false,
    };
    let mut out = [0u8; 1024];
    let n = write_status_json(&mut out, &s).unwrap();
    let want = "{\"status\":\"online\",\"timestamp\":\"2027-01-15T08:00:00.000000\",\
        \"origin\":\"Alpha\",\"origin_id\":\"0A1B\",\"radio\":\"869.618,62.5,7,5\",\
        \"model\":\"XIAO ESP32S3\",\"firmware_version\":\"1.19.0.1\",\
        \"client_version\":\"zephcoretomqtt/1.1\",\"repeat\":\"off\",\"stats\":{\
        \"battery_mv\":0,\"uptime_secs\":3723,\"debug_flags\":0,\"queue_len\":0,\
        \"noise_floor\":-112,\"tx_air_secs\":11,\"rx_air_secs\":22,\"recv_errors\":9,\
        \"packets_recv\":44,\"packets_sent\":55}}";
    assert_eq!(core::str::from_utf8(&out[..n]).unwrap(), want);
    assert_eq!(
        write_status_json(&mut out[..n], &s),
        Err(Truncated { needed: n })
    );
    // A forwarding node says so.
    let on = StatusJson { repeat: true, ..s };
    let m = write_status_json(&mut out, &on).unwrap();
    assert_eq!(
        core::str::from_utf8(&out[..m]).unwrap(),
        want.replace("\"repeat\":\"off\"", "\"repeat\":\"on\"")
    );
    // A repeater fills the counters the observer leaves at 0 (battery, flags, queue).
    let full = StatusJson {
        battery_mv: 4012,
        debug_flags: 3,
        queue_len: 2,
        tx_air_secs: 61,
        rx_air_secs: 254,
        ..s
    };
    let m = write_status_json(&mut out, &full).unwrap();
    assert_eq!(
        core::str::from_utf8(&out[..m]).unwrap(),
        want.replace("\"battery_mv\":0", "\"battery_mv\":4012")
            .replace("\"debug_flags\":0", "\"debug_flags\":3")
            .replace("\"queue_len\":0", "\"queue_len\":2")
            .replace("\"tx_air_secs\":11", "\"tx_air_secs\":61")
            .replace("\"rx_air_secs\":22", "\"rx_air_secs\":254")
    );
}

// ---------------------------------------------------------------------------------------------
// Self-advert
// ---------------------------------------------------------------------------------------------

#[test]
fn self_advert_frame_layout_and_signature() {
    let id = LocalIdentity::from_seed(&[0x11; 32]);
    let mut out = [0u8; SELF_ADVERT_MAX];
    let n = build_self_advert(&id, 0x0403_0201, -2, 0x0807_0605, b"Hill", &mut out);
    assert_eq!(n, 111 + 4 + 1);
    assert_eq!(&out[..2], &[0x12, 0x00]);
    assert_eq!(&out[2..34], &id.identity().pub_key);
    assert_eq!(&out[34..38], &[1, 2, 3, 4]);
    assert_eq!(out[102], 0x91);
    assert_eq!(&out[103..107], &[0xFE, 0xFF, 0xFF, 0xFF]);
    assert_eq!(&out[107..111], &[5, 6, 7, 8]);
    assert_eq!(&out[111..116], b"Hill\0");
    let mut msg = out[2..38].to_vec();
    msg.extend_from_slice(&out[102..n]);
    let sig: [u8; 64] = out[38..102].try_into().unwrap();
    assert!(id.identity().verify(&sig, &msg));
    // The frame parses as a direct advert with a 114-byte payload.
    let mut p = Packet::new();
    assert!(meshcore::dispatcher::try_parse_packet(&mut p, &out[..n]));
    assert_eq!((p.payload_type(), p.is_route_direct()), (4, true));
    assert_eq!(usize::from(p.payload_len), n - 2);
}

#[test]
fn self_advert_cuts_an_overlong_name() {
    let id = LocalIdentity::from_seed(&[0x12; 32]);
    let mut out = [0u8; SELF_ADVERT_MAX];
    assert_eq!(build_self_advert(&id, 0, 1, 1, &[b'x'; 79], &mut out), 191);
    assert_eq!(build_self_advert(&id, 0, 1, 1, &[b'x'; 80], &mut out), 191);
    assert_eq!(build_self_advert(&id, 0, 1, 1, &[b'x'; 200], &mut out), 191);
    assert_eq!(out[190], 0);
    assert_eq!(build_self_advert(&id, 0, 1, 1, &[b'x'; 78], &mut out), 190);
}

#[test]
fn self_advert_skip_rules() {
    assert!(!self_advert_wanted(0, 0, b"Hill"));
    assert!(self_advert_wanted(1, 0, b"Hill"));
    assert!(self_advert_wanted(0, -1, b"Hill"));
    assert!(!self_advert_wanted(1, 1, b"Observer-AABBCCDD"));
    assert!(!self_advert_wanted(1, 1, b"Observer-"));
    assert!(self_advert_wanted(1, 1, b"Observer"));
    assert!(self_advert_wanted(1, 1, b"observer-AABBCCDD"));
    assert!(self_advert_wanted(1, 1, b""));
}

// ---------------------------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------------------------

#[test]
fn fresh_boot_names_configures_and_prints_the_banner() {
    let (mut n, rep) = Node::boot_on(Store::new(), 5_000);
    assert_eq!(rep.identity, crate::role::IdentitySource::Generated);
    let hex = n.hex();
    assert_eq!(hex, uhex(&n.role.identity().pub_key));
    let want_name = format!("Observer-{}", &hex[..8]);
    assert_eq!(cstr_bytes(&n.role.prefs().node_name), want_name.as_bytes());
    assert_eq!(n.role.prefs().tx_power_dbm, 0);
    assert_eq!(n.role.creds().mqtt_port, 8883);
    assert_eq!(n.role.creds().mqtt_tls, 1);
    // Receive only: the gate is closed, the modem runs the prefs.
    assert_eq!(n.radio.gate, TxGate::Unconfigured);
    assert_eq!(n.radio.modem_cfg, Some(modem_of(n.role.prefs())));
    assert_eq!(n.radio.dc_wanted, Some(false));
    let up = n.role.uplink();
    assert_eq!(up.configs.len(), 1);
    assert_eq!(up.configs[0].1, Reconnect::Wifi);
    assert_eq!(up.ca.as_deref(), Some(&[][..]));
    let c = up.last_cfg();
    assert_eq!(
        c.packets_topic,
        format!("meshcore/XXX/{hex}/packets").as_str()
    );
    assert_eq!(
        c.status_topic,
        format!("meshcore/XXX/{hex}/status").as_str()
    );
    assert_eq!(c.client_id, format!("{want_name}-{}", &hex[..8]).as_str());
    // The name is saved.
    let saved = n.store.get("/repeater/prefs.json").expect("prefs");
    assert!(String::from_utf8_lossy(saved).contains(&want_name));
    let out = n.take_output();
    let want_head = format!(
        "\r\n=== EmberMesh Observer ===\r\nNode:  {want_name}\r\nKey:   {}...\r\n\
         Radio: 869.618 MHz  BW62.5  SF7  CR5  TX0dBm\r\n\r\n\
         WiFi:  DISCONNECTED   (SSID: not set)\r\nMQTT:  DISCONNECTED   (host: not set)\r\n\
         IATA:  not set\r\n\r\n--- Configure: network ---\r\n",
        &hex[..32]
    );
    assert!(out.starts_with(&want_head), "{out}");
    assert!(
        out.ends_with(
            "help                       Show this screen\r\n=========================\r\n"
        )
    );
    assert_eq!(out.matches("\r\n").count(), 59);
}

#[test]
fn boot_keeps_a_chosen_name_and_renames_the_old_default() {
    for (name, kept) in [
        ("Observer", true),
        ("Hill", true),
        ("Repeater", false),
        ("", false),
    ] {
        let mut s = Store::new();
        let mut p = NodePrefs::repeater(&BuildDefaults::default());
        set_cstr(&mut p.node_name, name);
        block_on(ServerStore::new(&mut s, BuildDefaults::default()).save_prefs(&p)).unwrap();
        let (n, _) = Node::boot_on(s, 0);
        let got = cstr_bytes(&n.role.prefs().node_name);
        if kept {
            assert_eq!(got, name.as_bytes());
        } else {
            assert!(got.starts_with(b"Observer-") && got.len() == 17, "{name}");
        }
    }
}

#[test]
fn boot_keeps_the_identity_on_reboot() {
    let (n, _) = Node::boot_on(Store::new(), 0);
    let key = n.role.identity().pub_key;
    let (n2, rep) = Node::boot_on(n.store, 0);
    assert_eq!(rep.identity, crate::role::IdentitySource::Loaded);
    assert_eq!(n2.role.identity().pub_key, key);
}

#[test]
fn boot_reads_the_creds_file_as_zephcore_does() {
    let mut c = ObserverCreds::defaults();
    c.wifi_ssid[..7].copy_from_slice(b"HomeNet");
    c.mqtt_iata[..3].copy_from_slice(b"BUD");
    c.mqtt_port = 1883;
    c.lat_e6 = 47_497_900;
    let img = c.to_bytes();
    // Exact, longer (first 404 bytes) and short (defaults).
    let mut long = img.to_vec();
    long.extend_from_slice(&[0xEE; 9]);
    for (file, want_port) in [
        (img.to_vec(), 1883),
        (long, 1883),
        (img[..403].to_vec(), 8883),
        (Vec::new(), 8883),
    ] {
        let mut s = Store::new();
        s.put(CREDS_PATH, &file).unwrap();
        let (n, _) = Node::boot_on(s, 0);
        assert_eq!(n.role.creds().mqtt_port, want_port);
        if want_port == 1883 {
            assert_eq!(*n.role.creds().to_bytes(), *img);
            let hex = n.hex();
            assert_eq!(
                n.role.uplink().last_cfg().packets_topic,
                format!("meshcore/BUD/{hex}/packets").as_str()
            );
        } else {
            assert_eq!(
                *n.role.creds().to_bytes(),
                *ObserverCreds::defaults().to_bytes()
            );
        }
    }
}

#[test]
fn boot_loads_the_ca_and_ignores_an_oversized_one() {
    let mut s = Store::new();
    s.put(
        CA_PATH,
        b"-----BEGIN CERTIFICATE-----\nAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    let (n, _) = Node::boot_on(s, 0);
    assert_eq!(n.role.ca().len(), 57);
    assert_eq!(n.role.uplink().ca.as_deref(), Some(n.role.ca()));
    let mut s = Store::new();
    s.put(CA_PATH, &[b'A'; CA_MAX + 1]).unwrap();
    let (n, _) = Node::boot_on(s, 0);
    assert!(n.role.ca().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Console and CLI
// ---------------------------------------------------------------------------------------------

#[test]
fn console_framing_matches_process_cli_rx() {
    let mut n = Node::new();
    assert_eq!(
        n.type_bytes(b"get role\r"),
        "get role\r\n  -> observer\r\n\r\n"
    );
    assert_eq!(
        n.type_bytes(b"get role\n"),
        "get role\r\n  -> observer\r\n\r\n"
    );
    // CRLF: the LF ends an empty line.
    assert_eq!(
        n.type_bytes(b"get role\r\n"),
        "get role\r\n  -> observer\r\n\r\n\r\n"
    );
    assert_eq!(n.type_bytes(b"\r"), "\r\n");
    assert_eq!(n.type_bytes(b"get na"), "get na");
    let name = format!("Observer-{}", &n.hex()[..8]);
    assert_eq!(n.type_bytes(b"me\r"), format!("me\r\n  -> {name}\r\n\r\n"));
    assert_eq!(
        n.type_bytes(b"get nam\x7fme\r"),
        format!(
            "get nam\x08 \x08me\r\n  -> Observer-{}\r\n\r\n",
            &n.hex()[..8]
        )
    );
    assert_eq!(n.type_bytes(b"\x7f\x08\r"), "\r\n");
    assert_eq!(
        n.type_bytes(b"abc\x7f\x7f\x7f\r"),
        "abc\x08 \x08\x08 \x08\x08 \x08\r\n"
    );
    // reboot with a trailing space is a plain unknown command.
    assert_eq!(n.cmd("reboot "), "ERR unknown command (type 'help')");
    // A NUL ends the command; "\0x" alone is an empty command, which prints the banner.
    assert_eq!(n.cmd("get role\0x"), "observer");
    let out = n.type_bytes(b"\0x\r");
    assert!(
        out.starts_with("\0x\r\n=== EmberMesh Observer ===\r\n"),
        "{out:?}"
    );
    assert!(out.ends_with("=========================\r\n\r\n"));
}

#[test]
fn help_prints_the_banner_with_the_link_state() {
    let mut n = Node::new();
    n.up().link = LinkState {
        wifi_ready: true,
        mqtt_connected: false,
    };
    n.cmd("set wifi.ssid HomeNet");
    n.cmd("set mqtt.iata BUD");
    let out = n.type_bytes(b"help\r");
    assert!(out.starts_with("help\r\n=== EmberMesh Observer ===\r\n"));
    assert!(out.contains("\r\nWiFi:  CONNECTED      (SSID: HomeNet)\r\n"));
    assert!(out.contains("\r\nMQTT:  DISCONNECTED   (host: not set)\r\n"));
    assert!(out.contains("\r\nIATA:  BUD\r\n"));
    assert!(out.ends_with("=========================\r\n\r\n"));
}

#[test]
fn long_lines_are_cut_at_255_characters() {
    let mut n = Node::new();
    let line = "x".repeat(300);
    let out = n.type_bytes(format!("{line}\r").as_bytes());
    assert_eq!(
        out,
        format!(
            "{}\r\n  -> ERR unknown command (type 'help')\r\n\r\n",
            "x".repeat(255)
        )
    );
    // Replies are cut at 255 bytes.
    let r = n.cmd(&format!("get {}", "k".repeat(250)));
    assert_eq!(r.len(), 255);
    assert!(r.starts_with("ERR unknown key: kkk"));
    let r = n.cmd(&format!("get {}", "k".repeat(238)));
    assert_eq!(r.len(), 255);
    let r = n.cmd(&format!("get {}", "k".repeat(237)));
    assert_eq!(r.len(), 254);
}

#[test]
fn every_get_on_a_fresh_node() {
    let mut n = Node::new();
    let hex = n.hex();
    let rows: Vec<(&str, String)> = vec![
        ("get role", "observer".into()),
        ("get name", format!("Observer-{}", &hex[..8])),
        ("get public.key", hex.clone()),
        ("get board", "XIAO ESP32S3".into()),
        ("get version", "1.19.0.1 (2026 Nov 30)".into()),
        ("get radio", "freq=869.618 bw=62.5 sf=7 cr=5 tx=0dBm".into()),
        ("get wifi.ssid", "(not set)".into()),
        ("get wifi.status", "disconnected".into()),
        ("get mqtt.status", "disconnected".into()),
        ("get mqtt.host", "(not set)".into()),
        ("get mqtt.user", "(not set)".into()),
        ("get mqtt.iata", "(not set)".into()),
        ("get mqtt.port", "8883".into()),
        ("get mqtt.tls", "1".into()),
        ("get mqtt.ca", "(not set)".into()),
        ("get lat", "(not set)".into()),
        ("get lon", "(not set)".into()),
        ("get wifi.psk", "ERR unknown key: wifi.psk".into()),
        ("get mqtt.password", "ERR unknown key: mqtt.password".into()),
        ("get ", "ERR unknown key: ".into()),
        ("get  name", "ERR unknown key:  name".into()),
        ("get name ", "ERR unknown key: name ".into()),
        ("get Name", "ERR unknown key: Name".into()),
        ("get", "ERR unknown command (type 'help')".into()),
        ("GET name", "ERR unknown command (type 'help')".into()),
        ("set", "ERR unknown command (type 'help')".into()),
        ("set ", "ERR unknown key".into()),
        ("set name", "ERR unknown key".into()),
        ("set foo bar", "ERR unknown key".into()),
        ("set wifi.ssidx a", "ERR unknown key".into()),
        ("set  name x", "ERR unknown key".into()),
        ("status", "ERR unknown command (type 'help')".into()),
        ("Help", "ERR unknown command (type 'help')".into()),
    ];
    for (cmd, want) in rows {
        assert_eq!(n.cmd(cmd), want, "{cmd}");
        assert!(n.last.save.is_empty(), "{cmd} saved");
    }
    assert!(
        n.cmd("get meshtimesync")
            .starts_with("off (dry-run) eligible=0")
    );
    n.up().link = LinkState {
        wifi_ready: true,
        mqtt_connected: true,
    };
    assert_eq!(n.cmd("get wifi.status"), "connected");
    assert_eq!(n.cmd("get mqtt.status"), "connected");
}

#[test]
fn set_name_truncates_saves_and_renames_the_client() {
    let mut n = Node::new();
    assert_eq!(n.cmd("set name Alpha"), "name=Alpha");
    assert_eq!(n.last.save, SaveMask::PREFS);
    let (cfg, rc) = n.role.uplink().configs.last().unwrap();
    let id = format!("Alpha-{}", &n.hex()[..8]);
    assert_eq!(
        (cfg.common.client_id.as_str(), *rc),
        (id.as_str(), Reconnect::None)
    );
    // A long name is cut so the key prefix fits.
    n.cmd("set name 0123456789abcdefghijklmnopqrstu");
    let id = format!("0123456789abcdefghijklm-{}", &n.hex()[..8]);
    assert_eq!(n.role.uplink().last_cfg().client_id, id.as_str());
    assert_eq!(
        n.cmd("set name 0123456789012345678901234567890123456789"),
        "name=0123456789012345678901234567890"
    );
    assert_eq!(n.cmd("set name   padded  "), "name=  padded  ");
    assert_eq!(n.cmd("set name "), "name=");
    assert_eq!(n.cmd("get name"), "");
    assert_eq!(n.cmd("set name a\"b\\c"), "name=a\"b\\c");
    assert_eq!(n.cmd("set namex y"), "ERR unknown key");
    // Survives a reboot.
    n.cmd("set name Hilltop");
    let (n2, _) = Node::boot_on(n.store, 0);
    assert_eq!(cstr_bytes(&n2.role.prefs().node_name), b"Hilltop");
}

#[test]
fn set_freq_follows_atof_and_the_load_range() {
    let mut n = Node::new();
    let sets = n.radio.modem_sets;
    for (arg, want) in [
        ("869.618", "freq=869.618 MHz"),
        ("915000000", "freq=915.000 MHz"),
        ("868100000", "freq=868.100 MHz"),
        ("1000000", "ERR freq must be 150-2500 MHz"),
        ("1000001", "ERR freq must be 150-2500 MHz"),
        ("150", "freq=150.000 MHz"),
        ("149.999", "ERR freq must be 150-2500 MHz"),
        ("960", "freq=960.000 MHz"),
        // In the command's range, above the radio's.
        ("960.5", "ERR freq must be 150-960 MHz"),
        ("2500", "ERR freq must be 150-960 MHz"),
        ("2500.001", "ERR freq must be 150-2500 MHz"),
        ("abc", "ERR freq must be 150-2500 MHz"),
        ("nan", "ERR freq must be 150-2500 MHz"),
        ("4.33e2", "freq=433.000 MHz"),
        ("915.5MHz", "freq=915.500 MHz"),
        ("  433.175", "freq=433.175 MHz"),
    ] {
        assert_eq!(n.cmd(&format!("set freq {arg}")), want, "{arg}");
    }
    // 1000001 Hz is 1.000001 MHz: under the range, refused.
    assert_eq!(n.radio.modem_sets - sets, 8);
    assert_eq!(n.cmd("get radio"), "freq=433.175 bw=62.5 sf=7 cr=5 tx=0dBm");
    assert_eq!(n.radio.modem_cfg.unwrap().freq_mhz, 433.175);
}

#[test]
fn set_sf_cr_and_bw() {
    let mut n = Node::new();
    for (cmd, want) in [
        ("set sf 12", "sf=12"),
        ("set sf 5", "sf=5"),
        ("set sf 4", "ERR sf must be 5-12"),
        ("set sf 13", "ERR sf must be 5-12"),
        ("set sf abc", "ERR sf must be 5-12"),
        ("set sf 7.9", "sf=7"),
        ("set sf +9", "sf=9"),
        ("set sf 4294967303", "ERR sf must be 5-12"),
        ("set cr 8", "cr=8"),
        ("set cr 4", "ERR cr must be 5-8"),
        ("set cr 07", "cr=7"),
        ("set cr 0x7", "ERR cr must be 5-8"),
        ("set bw 0", "bw=125.00 kHz"),
        ("set bw 3", "bw=62.50 kHz"),
        ("set bw 4", "bw=41.70 kHz"),
        ("set bw 5", "bw=31.25 kHz"),
        ("set bw 6", "ERR bw must be 7-500 kHz (or index 0-5)"),
        ("set bw 7.8", "bw=7.80 kHz"),
        ("set bw 500", "bw=500.00 kHz"),
        ("set bw 500.1", "ERR bw must be 7-500 kHz (or index 0-5)"),
        // In range but no LoRa bandwidth (ZephCore 1.18.3 `zcRadioBwValid`).
        ("set bw 100", "ERR bw must be 7-500 kHz (or index 0-5)"),
        ("set bw 42", "ERR bw must be 7-500 kHz (or index 0-5)"),
        ("set bw 203", "ERR bw must be 7-500 kHz (or index 0-5)"),
        ("set bw 6.99", "ERR bw must be 7-500 kHz (or index 0-5)"),
        ("set bw 0.5", "bw=125.00 kHz"),
        ("set bw 2.9", "bw=500.00 kHz"),
        ("set bw abc", "bw=125.00 kHz"),
        ("set bw -1", "ERR bw must be 7-500 kHz (or index 0-5)"),
        ("set bw 62.5", "bw=62.50 kHz"),
    ] {
        assert_eq!(n.cmd(cmd), want, "{cmd}");
        let saved = !want.starts_with("ERR");
        assert_eq!(n.last.save.contains(SaveMask::PREFS), saved, "{cmd}");
    }
    assert_eq!(n.cmd("get radio"), "freq=869.618 bw=62.5 sf=9 cr=7 tx=0dBm");
}

#[test]
fn set_meshtimesync() {
    let mut n = Node::new();
    assert_eq!(n.cmd("set meshtimesync on"), "meshtimesync=on");
    assert_eq!(n.role.prefs().meshtimesync, 1);
    assert!(n.cmd("get meshtimesync").starts_with("on eligible=0"));
    for bad in ["ON", "1", "", "on "] {
        assert_eq!(
            n.cmd(&format!("set meshtimesync {bad}")),
            "ERR must be on or off"
        );
    }
    assert_eq!(n.cmd("set meshtimesync off"), "meshtimesync=off");
    assert_eq!(n.role.prefs().meshtimesync, 0);
}

#[test]
fn a_wifi_name_or_password_that_cannot_work_is_refused() {
    let mut n = Node::new();
    let ssid = "s".repeat(32);
    let psk = "p".repeat(63);
    n.cmd(&format!("set wifi.ssid {ssid}"));
    n.cmd(&format!("set wifi.psk {psk}"));
    let applied = n.role.uplink().configs.len();
    assert_eq!(
        n.cmd(&format!("set wifi.ssid {ssid}s")),
        "ERR SSID must be 1-32 characters"
    );
    for bad in ["1234567".into(), format!("{psk}p")] {
        assert_eq!(
            n.cmd(&format!("set wifi.psk {bad}")),
            "ERR password must be 8-63 characters"
        );
    }
    assert_eq!(n.cmd("get wifi.ssid"), ssid);
    assert_eq!(n.role.uplink().configs.len(), applied);
    // An empty value still clears the field (an empty password: an open network).
    assert_eq!(n.cmd("set wifi.ssid "), "wifi.ssid= (reconnecting)");
    assert_eq!(n.cmd("set wifi.psk "), "wifi.psk=*** (saved, reconnecting)");
    assert_eq!(n.cmd("get wifi.ssid"), "(not set)");
}

#[test]
fn wifi_and_mqtt_text_settings() {
    let mut n = Node::new();
    let hex = n.hex();
    let rows = [
        (
            "set wifi.ssid My Net 5G",
            "wifi.ssid=My Net 5G (reconnecting)",
            Reconnect::Wifi,
        ),
        (
            "set wifi.psk correct horse",
            "wifi.psk=*** (saved, reconnecting)",
            Reconnect::Wifi,
        ),
        (
            "set mqtt.host broker.example.org",
            "mqtt.host=broker.example.org (reconnecting)",
            Reconnect::Mqtt,
        ),
        (
            "set mqtt.user alice",
            "mqtt.user=alice (reconnecting)",
            Reconnect::Mqtt,
        ),
        (
            "set mqtt.password pa ss",
            "mqtt.password=*** (saved, reconnecting)",
            Reconnect::Mqtt,
        ),
        (
            "set mqtt.iata BUD",
            "mqtt.iata=BUD (topics updated, reconnecting)",
            Reconnect::Mqtt,
        ),
    ];
    for (cmd, want, rc) in rows {
        assert_eq!(n.cmd(cmd), want);
        assert_eq!(n.last.save, SaveMask::UPLINK);
        assert_eq!(n.role.uplink().configs.last().unwrap().1, rc);
    }
    let c = n.role.creds();
    assert_eq!(cstr_bytes(&c.wifi_psk), b"correct horse");
    assert_eq!(cstr_bytes(&c.mqtt_password), b"pa ss");
    assert_eq!(
        n.role.uplink().last_cfg().status_topic,
        format!("meshcore/BUD/{hex}/status").as_str()
    );
    assert_eq!(n.cmd("get mqtt.iata"), "BUD");
    assert_eq!(n.cmd("get wifi.ssid"), "My Net 5G");
    assert_eq!(n.cmd("get mqtt.host"), "broker.example.org");
    assert_eq!(n.cmd("get mqtt.user"), "alice");
    // Truncation to the field size less one.
    let r = n.cmd(&format!("set mqtt.host {}", "h".repeat(200)));
    assert_eq!(r, format!("mqtt.host={} (reconnecting)", "h".repeat(127)));
    assert_eq!(
        n.cmd("set mqtt.iata ABCDEFGHIJ"),
        "mqtt.iata=ABCDEFG (topics updated, reconnecting)"
    );
    // Clearing.
    assert_eq!(
        n.cmd("set mqtt.iata "),
        "mqtt.iata= (topics updated, reconnecting)"
    );
    assert_eq!(n.cmd("get mqtt.iata"), "(not set)");
    assert_eq!(
        n.role.uplink().last_cfg().packets_topic,
        format!("meshcore/XXX/{hex}/packets").as_str()
    );
    assert_eq!(n.cmd("set wifi.ssid"), "ERR unknown key");
    // The file on flash is the struct image.
    assert_eq!(
        n.store.get(CREDS_PATH).unwrap(),
        &n.role.creds().to_bytes()[..]
    );
}

#[test]
fn mqtt_port_and_tls() {
    let mut n = Node::new();
    for (cmd, want) in [
        ("set mqtt.port 1883", "mqtt.port=1883 (reconnecting)"),
        ("set mqtt.port 1", "mqtt.port=1 (reconnecting)"),
        ("set mqtt.port 65535", "mqtt.port=65535 (reconnecting)"),
        ("set mqtt.port 0", "ERR port must be 1-65535"),
        ("set mqtt.port 65536", "ERR port must be 1-65535"),
        ("set mqtt.port -1", "ERR port must be 1-65535"),
        ("set mqtt.port abc", "ERR port must be 1-65535"),
        ("set mqtt.port 8883x", "mqtt.port=8883 (reconnecting)"),
        ("set mqtt.port 22.9", "mqtt.port=22 (reconnecting)"),
        ("get mqtt.port", "22"),
        ("set mqtt.tls 0", "mqtt.tls=0 (reconnecting)"),
        ("get mqtt.tls", "0"),
        ("set mqtt.tls 2", "mqtt.tls=2 (reconnecting)"),
        ("get mqtt.tls", "2"),
        ("set mqtt.tls 255", "mqtt.tls=1 (reconnecting)"),
        ("set mqtt.tls -1", "mqtt.tls=1 (reconnecting)"),
        ("set mqtt.tls abc", "mqtt.tls=0 (reconnecting)"),
    ] {
        assert_eq!(n.cmd(cmd), want, "{cmd}");
    }
    assert_eq!(n.role.uplink().configs.last().unwrap().1, Reconnect::Mqtt);
}

#[test]
fn lat_lon() {
    let mut n = Node::new();
    let before = n.role.uplink().configs.len();
    for (cmd, want) in [
        ("set lat 47.4979", "lat=47.497900"),
        ("get lat", "47.497900"),
        ("set lon -19.0402", "lon=-19.040200"),
        ("get lon", "-19.040200"),
        ("set lat 90", "lat=90.000000"),
        ("set lat -90.000001", "ERR lat must be -90..90"),
        ("set lat 91", "ERR lat must be -90..90"),
        ("set lon 180.000001", "ERR lon must be -180..180"),
        ("set lon -180", "lon=-180.000000"),
        ("set lat 0.0000019", "lat=0.000002"),
        ("get lat", "0.000001"),
        ("set lat 33.33", "lat=33.330000"),
        ("get lat", "33.330000"),
        ("set lat abc", "lat=0.000000"),
        ("get lat", "(not set)"),
        ("set lat -inf", "ERR lat must be -90..90"),
    ] {
        assert_eq!(n.cmd(cmd), want, "{cmd}");
    }
    assert_eq!(n.role.creds().lon_e6, -180_000_000);
    // No reconnect for a position.
    assert!(
        n.role.uplink().configs[before..]
            .iter()
            .all(|(_, rc)| *rc == Reconnect::None)
    );
}

/// `start ota` / `stop ota` (beyond ZephCore's observer): the platform's answers, worded as in
/// the other roles' CLI.
#[test]
fn start_and_stop_ota() {
    let mut n = Node::new();
    assert_eq!(
        n.cmd("start ota"),
        "Err: no OTA in this build - flash over USB"
    );
    assert_eq!(n.cmd("stop ota"), "Not supported");
    assert_eq!(n.last.reboot, None);
    for (start, want, reboot) in [
        (
            OtaStart::WifiStarted {
                addr: [10, 0, 0, 42],
                reboot: false,
                wpa2_key: None,
                unsigned: false,
            },
            "Started: http://10.0.0.42/update",
            None,
        ),
        (
            OtaStart::WifiStarted {
                addr: [10, 0, 0, 42],
                reboot: false,
                wpa2_key: None,
                unsigned: true,
            },
            "Started: http://10.0.0.42/update (WARNING: dev build, unsigned updates accepted)",
            None,
        ),
        (OtaStart::WifiError(-115), "Error starting OTA: -115", None),
        (OtaStart::WifiAlready, "OTA already active", None),
        (
            OtaStart::WifiStarted {
                addr: [192, 168, 100, 1],
                reboot: true,
                wpa2_key: None,
                unsigned: false,
            },
            "Started: http://192.168.100.1/update",
            Some(RebootKind::WifiOta),
        ),
    ] {
        n.board.start = start;
        assert_eq!(n.cmd("start ota"), want);
        assert_eq!(n.last.reboot, reboot);
    }
    for (stop, want, reboot) in [
        (OtaStop::WifiStopped { reboot: false }, "OTA stopped", None),
        (OtaStop::NotActive, "OTA not active", None),
        (
            OtaStop::WifiStopped { reboot: true },
            "OTA stopped",
            Some(RebootKind::Normal),
        ),
    ] {
        n.board.stop = stop;
        assert_eq!(n.cmd("stop ota"), want);
        assert_eq!(n.last.reboot, reboot);
    }
    // Exact lines only.
    assert_eq!(n.cmd("start ota now"), "ERR unknown command (type 'help')");
    assert_eq!(n.cmd("stop  ota"), "ERR unknown command (type 'help')");
}

#[test]
fn reboot_and_erase() {
    let mut n = Node::new();
    assert_eq!(n.cmd("reboot"), "OK - rebooting");
    assert_eq!(n.last.reboot, Some(RebootKind::Normal));
    assert!(!n.last.factory_reset);
    assert_eq!(n.cmd("erase"), "File system erase: OK - rebooting");
    assert_eq!(n.last.reboot, Some(RebootKind::Normal));
    assert!(n.last.factory_reset);
    n.step();
    assert_eq!(n.last.reboot, None);
}

const PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

#[test]
fn ca_paste_saves_and_hands_over_the_pem() {
    for eol in ["\r", "\n", "\r\n"] {
        let mut n = Node::new();
        assert_eq!(
            n.cmd("set mqtt.ca begin"),
            "mqtt.ca: paste the PEM certificate, then an empty line (ESC aborts)"
        );
        let mut input = String::new();
        for l in PEM.lines() {
            input.push_str(l);
            input.push_str(eol);
        }
        input.push_str(eol);
        let out = n.type_bytes(input.as_bytes());
        assert!(
            out.ends_with(&format!(
                "\r\n  -> mqtt.ca={} bytes (saved, reconnecting)\r\n\r\n",
                PEM.len()
            )),
            "{out:?}"
        );
        assert_eq!(n.role.ca(), PEM.as_bytes());
        assert_eq!(n.role.uplink().ca.as_deref(), Some(PEM.as_bytes()));
        assert_eq!(n.role.uplink().configs.last().unwrap().1, Reconnect::Mqtt);
        assert_eq!(n.store.get(CA_PATH), Some(PEM.as_bytes()));
        assert_eq!(n.cmd("get mqtt.ca"), format!("{} bytes", PEM.len()));
        // Back to commands, and the CA survives a reboot.
        let (n2, _) = Node::boot_on(n.store, 0);
        assert_eq!(n2.role.ca(), PEM.as_bytes());
    }
}

#[test]
fn ca_paste_after_a_crlf_command_does_not_end_at_once() {
    let mut n = Node::new();
    let out =
        n.type_bytes(format!("set mqtt.ca begin\r\n{}\r\n", PEM.replace('\n', "\r\n")).as_bytes());
    assert!(out.contains("mqtt.ca: paste"));
    assert_eq!(n.role.ca(), PEM.as_bytes());
}

#[test]
fn ca_paste_errors_clear_the_ca() {
    let mut n = Node::new();
    n.cmd("set mqtt.ca begin");
    let out = n.type_bytes(b"hello\r\r");
    assert!(out.ends_with("\r\n  -> ERR mqtt.ca: no PEM certificate, CA cleared\r\n\r\n"));
    assert!(n.role.ca().is_empty());
    assert_eq!(n.last.save, SaveMask::UPLINK);
    n.cmd("set mqtt.ca begin");
    let line = "A".repeat(200);
    for _ in 0..25 {
        n.type_bytes(format!("{line}\r").as_bytes());
    }
    let out = n.type_bytes(b"\r");
    assert!(out.ends_with("\r\n  -> ERR mqtt.ca too large (max 4096 bytes), CA cleared\r\n\r\n"));
    assert!(n.role.ca().is_empty());
    assert!(n.store.get(CA_PATH).is_none());
    assert_eq!(n.cmd("get role"), "observer");
}

#[test]
fn ca_clear_and_bad_argument() {
    let mut n = Node::new();
    n.cmd("set mqtt.ca begin");
    n.type_bytes(format!("{}\r", PEM.replace('\n', "\r")).as_bytes());
    assert!(n.store.get(CA_PATH).is_some());
    assert_eq!(n.cmd("set mqtt.ca clear"), "mqtt.ca cleared (reconnecting)");
    assert!(n.role.ca().is_empty());
    assert_eq!(n.role.uplink().ca.as_deref(), Some(&[][..]));
    assert!(n.store.get(CA_PATH).is_none());
    assert_eq!(n.cmd("get mqtt.ca"), "(not set)");
    assert_eq!(n.cmd("set mqtt.ca foo"), "ERR mqtt.ca: use begin or clear");
    assert_eq!(n.cmd("set mqtt.ca"), "ERR unknown key");
}

#[test]
fn creds_persist_across_a_reboot() {
    let mut n = Node::new();
    n.cmd("set wifi.ssid Lab");
    n.cmd("set mqtt.port 1883");
    n.cmd("set lat 1.5");
    let img = n.role.creds().to_bytes();
    let (n2, _) = Node::boot_on(n.store, 0);
    assert_eq!(*n2.role.creds().to_bytes(), *img);
}

// ---------------------------------------------------------------------------------------------
// Receive path
// ---------------------------------------------------------------------------------------------

fn advert_frame(id: &LocalIdentity, ts: u32, header: u8, path: &[u8]) -> Vec<u8> {
    let app = [0x81u8, b'P', b'e', b'e', b'r'];
    let mut msg = id.identity().pub_key.to_vec();
    msg.extend_from_slice(&ts.to_le_bytes());
    msg.extend_from_slice(&app);
    let sig = id.sign(&msg);
    let mut f = vec![header, path.len() as u8];
    f.extend_from_slice(path);
    f.extend_from_slice(&id.identity().pub_key);
    f.extend_from_slice(&ts.to_le_bytes());
    f.extend_from_slice(&sig);
    f.extend_from_slice(&app);
    f
}

#[test]
fn every_reception_is_published_with_its_own_metadata() {
    let mut n = Node::new();
    let hex = n.hex();
    let name = format!("Observer-{}", &hex[..8]);
    // A direct text message over 3 hops.
    let frame = [0x0A, 3, 1, 2, 3, 0xAA, 0xBB, 0xCC];
    n.rx(&frame, -29, -97, 0.4567);
    n.rx(&frame, 25, -40, 1.0);
    let msgs = n.role.uplink().texts();
    assert_eq!(msgs.len(), 2);
    let mut p = Packet::new();
    assert!(meshcore::dispatcher::try_parse_packet(&mut p, &frame));
    let want = format!(
        "{{\"type\":\"PACKET\",\"origin\":\"{name}\",\"origin_id\":\"{hex}\",\
         \"timestamp\":\"2027-01-15T08:00:00.000000\",\"direction\":\"rx\",\"time\":\"08:00:00\",\
         \"date\":\"15/1/2027\",\"len\":\"8\",\"packet_type\":\"2\",\"route\":\"D\",\
         \"payload_len\":\"3\",\"raw\":\"0A03010203AABBCC\",\"SNR\":\"-7\",\"RSSI\":\"-97\",\
         \"score\":\"456\",\"hash\":\"{}\"}}",
        uhex(&p.packet_hash())
    );
    assert_eq!(msgs[0], (TopicKind::Packets, want));
    assert!(
        msgs[1]
            .1
            .contains("\"SNR\":\"6\",\"RSSI\":\"-40\",\"score\":\"1000\"")
    );
    // Never transmitted.
    assert_eq!(n.role.disp.radio().tx, 0);
}

#[test]
fn unparseable_frames_publish_nothing() {
    let mut n = Node::new();
    n.rx(&[0x01], 0, 0, 1.0);
    n.rx(&[0x81, 0, 1, 2], 0, 0, 1.0);
    let mut big = vec![0x01, 0];
    big.extend_from_slice(&[0; 185]);
    n.rx(&big, 0, 0, 1.0);
    assert!(n.role.uplink().published.is_empty());
    n.rx(&[0x15, 0, 9], 4, -1, 0.5);
    assert_eq!(n.role.uplink().published.len(), 1);
    assert!(
        n.role.uplink().texts()[0]
            .1
            .contains("\"route\":\"F\",\"payload_len\":\"1\"")
    );
}

#[test]
fn a_full_uplink_queue_counts_drops() {
    let mut n = Node::new();
    n.up().refuse = true;
    n.rx(&[0x15, 0, 9], 0, 0, 0.5);
    assert_eq!(n.role.dropped(), 1);
}

#[test]
fn verified_adverts_feed_the_time_sync() {
    let mut n = Node::new();
    let peer = LocalIdentity::from_seed(&[0x33; 32]);
    let base = n.cmd("get meshtimesync");
    assert!(!base.contains("\r\n "));
    // A bad signature is ignored, as are share rebroadcasts and adverts over the hop cap.
    let mut bad = advert_frame(&peer, T0, 0x11, &[]);
    bad[40] ^= 1;
    n.rx(&bad, 0, 0, 1.0);
    let mut share = vec![0x10, 0, 0, 0, 0];
    share.extend_from_slice(&advert_frame(&peer, T0, 0x10, &[])[1..]);
    n.rx(&share, 0, 0, 1.0);
    n.rx(&advert_frame(&peer, T0, 0x11, &[1, 2, 3, 4]), 0, 0, 1.0);
    assert_eq!(n.cmd("get meshtimesync"), base);
    assert_eq!(n.role.uplink().published.len(), 3);
    n.rx(&advert_frame(&peer, T0, 0x11, &[1, 2]), 0, 0, 1.0);
    let s = n.cmd("get meshtimesync");
    let k = peer.identity().pub_key;
    assert!(
        s.contains(&format!("\r\n {:02x}{:02x} h2 n1", k[0], k[1])),
        "{s}"
    );
}

// ---------------------------------------------------------------------------------------------
// Status, self-advert, news
// ---------------------------------------------------------------------------------------------

#[test]
fn status_is_published_only_while_connected() {
    let mut n = Node::new();
    n.role.disp.radio_mut().noise = -101;
    n.role.disp.radio_mut().recv_errors = 9;
    n.clock.set(5_000 + STATUS_PERIOD_MS);
    n.step();
    assert!(n.role.uplink().published.is_empty());
    n.up().link.mqtt_connected = true;
    n.clock.set(5_000 + 2 * STATUS_PERIOD_MS - 1);
    n.step();
    assert!(n.role.uplink().published.is_empty());
    n.clock.advance(1);
    n.step();
    let msgs = n.role.uplink().texts();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].0, TopicKind::Status);
    assert!(msgs[0].1.contains("\"uptime_secs\":600,"));
    assert!(msgs[0].1.contains("\"noise_floor\":-101,"));
    assert!(
        msgs[0]
            .1
            .contains("\"recv_errors\":9,\"packets_recv\":44,\"packets_sent\":0}")
    );
    assert!(msgs[0].1.contains("\"tx_air_secs\":0,\"rx_air_secs\":"));
    assert!(msgs[0].1.contains("\"radio\":\"869.618,62.5,7,5\",\"model\":\"XIAO ESP32S3\",\"firmware_version\":\"1.19.0.1\""));
    assert_eq!(
        n.role.next_deadline(n.clock.0.get()),
        Some(5_000 + 3 * STATUS_PERIOD_MS)
    );
}

#[test]
fn uptime_counts_whole_seconds_since_boot_as_zephcore() {
    // Boot at 5.999 s, now 6.000 s: one whole second has passed on the uptime clock.
    let (mut n, _) = Node::boot_on(Store::new(), 5_999);
    n.up().link.mqtt_connected = true;
    n.clock.set(6_000);
    n.role.publish_status(&mut sys!(n));
    assert!(n.role.uplink().texts()[0].1.contains("\"uptime_secs\":1,"));
}

#[test]
fn a_new_session_gets_the_status_and_the_self_advert() {
    let mut n = Node::new();
    n.role.trust_clock(T0, 5_000);
    n.up().link.mqtt_connected = true;
    n.up().news.connected = 1;
    n.step();
    // Default name and no position: status only.
    assert_eq!(n.role.uplink().published.len(), 1);
    n.cmd("set name Hilltop");
    n.cmd("set lat 47.4979");
    n.up().published.clear();
    n.up().news.connected = 1;
    n.step();
    let msgs = n.role.uplink().texts();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].0, TopicKind::Status);
    assert_eq!(msgs[1].0, TopicKind::Packets);
    let a = &msgs[1].1;
    assert!(a.contains("\"origin\":\"Hilltop\""));
    assert!(
        a.contains("\"len\":\"119\",\"packet_type\":\"4\",\"route\":\"D\",\"payload_len\":\"117\"")
    );
    assert!(
        a.contains("\"SNR\":\"0\",\"RSSI\":\"0\",\"score\":\"0\",\"hash\":\"0000000000000000\"}")
    );
    let raw_hex = a
        .split("\"raw\":\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let mut want = [0u8; SELF_ADVERT_MAX];
    let len = build_self_advert(&n.role.id, T0, 47_497_900, 0, b"Hilltop", &mut want);
    assert_eq!(raw_hex, uhex(&want[..len]));
}

#[test]
fn sntp_sets_the_clock_either_way_and_does_not_hold_off_the_mesh_sync() {
    let mut n = Node::new();
    n.clock.set(10_000);
    n.up().news.sntp = Some(SntpSample {
        unix_secs: T0 + 100,
        at_ms: 7_000,
    });
    n.step();
    assert_eq!(n.rtc.0, T0 + 103);
    assert!(!n.cmd("get meshtimesync").contains(" sup="));
    // A later reading behind the clock corrects it.
    n.up().news.sntp = Some(SntpSample {
        unix_secs: T0,
        at_ms: 10_000,
    });
    n.step();
    assert_eq!(n.rtc.0, T0);
}

#[test]
fn a_far_sntp_step_moves_the_clock_but_not_the_signed_time() {
    let mut n = advertiser();
    n.clock.set(5_000);
    n.role.trust_clock(T0, 5_000);
    // Three days ahead of the trusted reading, with no mesh consensus: the clock follows...
    n.up().news.sntp = Some(SntpSample {
        unix_secs: T0 + 3 * 86_400,
        at_ms: 5_000,
    });
    n.step();
    assert_eq!(n.rtc.0, T0 + 3 * 86_400);
    // ...the self-advert stays on the trusted reading.
    n.up().published.clear();
    assert_eq!(n.role.publish_self_advert(&mut sys!(n)), Publish::Queued);
    assert_eq!(advert_ts(&n), Some(T0));
    // A reading past two years after the build is never trusted, even with nothing before it.
    let mut n = advertiser();
    n.clock.set(5_000);
    n.up().news.sntp = Some(SntpSample {
        unix_secs: 1_790_000_000 + crate::uplink::TOKEN_MAX_AHEAD_SECS + 1,
        at_ms: 5_000,
    });
    n.step();
    assert_eq!(n.role.publish_self_advert(&mut sys!(n)), Publish::Skipped);
}

/// A node with a position and a name, connected.
fn advertiser() -> Node {
    let mut n = Node::new();
    n.cmd("set name Hilltop");
    n.cmd("set lat 1.5");
    n.up().link.mqtt_connected = true;
    n
}

fn advert_ts(n: &Node) -> Option<u32> {
    let t = n.role.uplink().texts();
    let a = t.iter().find(|(k, _)| *k == TopicKind::Packets)?;
    let raw = a.1.split("\"raw\":\"").nth(1)?.split('"').next()?;
    let b: Vec<u8> = (0..raw.len() / 2)
        .map(|i| u8::from_str_radix(&raw[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    Some(u32::from_le_bytes(b[34..38].try_into().unwrap()))
}

#[test]
fn self_advert_needs_a_trusted_clock() {
    let mut n = advertiser();
    n.up().news.connected = 1;
    n.step();
    // Status only: the clock has no trusted source yet.
    assert_eq!(n.role.uplink().published.len(), 1);
    assert_eq!(advert_ts(&n), None);
    assert_eq!(n.role.publish_self_advert(&mut sys!(n)), Publish::Skipped);
    // A network time sample is trusted.
    n.up().news.sntp = Some(SntpSample {
        unix_secs: T0 + 50,
        at_ms: 5_000,
    });
    n.step();
    assert_eq!(n.role.publish_self_advert(&mut sys!(n)), Publish::Queued);
    assert_eq!(advert_ts(&n), Some(T0 + 50));
}

#[test]
fn self_advert_time_is_capped_at_the_trusted_reading() {
    let mut n = advertiser();
    n.role.trust_clock(T0, 5_000);
    // Something (the mesh consensus, say) moves the clock far ahead.
    n.rtc.0 = T0 + 10_000_000;
    n.clock.set(65_000);
    assert_eq!(n.role.publish_self_advert(&mut sys!(n)), Publish::Queued);
    assert_eq!(advert_ts(&n), Some(T0 + 60));
    // A clock behind the trusted reading is used as it is.
    n.up().published.clear();
    n.rtc.0 = T0 - 5;
    n.role.publish_self_advert(&mut sys!(n));
    assert_eq!(advert_ts(&n), Some(T0 - 5));
    // ...and the trusted reading follows it down: a clock pushed ahead again is capped at that
    // time plus the uptime since, not at the old reading.
    n.up().published.clear();
    n.rtc.0 = T0 + 10_000_000;
    n.clock.set(75_000); // 10 s later
    n.role.publish_self_advert(&mut sys!(n));
    assert_eq!(advert_ts(&n), Some(T0 - 5 + 10));
}

#[test]
fn a_refused_connect_message_is_retried() {
    let mut n = advertiser();
    n.role.trust_clock(T0, 5_000);
    n.up().refuse = true;
    n.up().news.connected = 1;
    n.step();
    assert_eq!(n.role.dropped(), 2);
    assert_eq!(n.role.next_deadline(5_000), Some(5_000 + RETRY_MS));
    n.up().refuse = false;
    n.clock.set(5_000 + RETRY_MS - 1);
    n.step();
    assert!(n.role.uplink().published.is_empty());
    n.clock.set(5_000 + RETRY_MS);
    n.step();
    let kinds: Vec<_> = n.role.uplink().published.iter().map(|m| m.0).collect();
    assert_eq!(kinds, [TopicKind::Status, TopicKind::Packets]);
    // Nothing more is pending.
    n.clock.advance(10 * RETRY_MS);
    n.step();
    assert_eq!(n.role.uplink().published.len(), 2);
    // A session that went away drops the pending status rather than retrying forever.
    n.up().refuse = true;
    n.up().news.connected = 1;
    n.step();
    n.up().refuse = false;
    n.up().link.mqtt_connected = false;
    n.clock.advance(RETRY_MS);
    n.step();
    assert!(n.role.next_deadline(n.clock.0.get()).unwrap() - n.clock.0.get() > RETRY_MS);
}

#[test]
fn next_deadline_is_never_idle() {
    let n = Node::new();
    let d = n.role.next_deadline(5_000).unwrap();
    assert!(d.wrapping_sub(5_000) <= STATUS_PERIOD_MS);
}

#[test]
fn debug_does_not_show_secrets() {
    let mut n = Node::new();
    n.cmd("set mqtt.password s3cretPW");
    n.cmd("set wifi.psk wifiPSK99");
    let s = format!("{:?}", n.role);
    assert!(!s.contains("s3cretPW") && !s.contains("wifiPSK99"));
}

#[test]
fn a_failed_save_is_reported() {
    let mut n = Node::new();
    n.cmd("set wifi.ssid Lab");
    // The step saved it; a change not yet written is what a save writes.
    let _ = n.role.core.addon.creds_mut();
    // A store with no room for the credentials file.
    let mut tiny = RamStorage::<12, 64>::new();
    let r = block_on(n.role.save(SaveMask::UPLINK, &mut tiny));
    let e = r.expect_err("too small");
    assert_eq!(e.failed, SaveMask::UPLINK);
    assert_eq!(e.error, StoreError::NoSpace);
}

#[test]
fn trace_hash_is_zephcores() {
    // ZephCore hashes a TRACE packet's path length as one byte; upstream as two.
    let mut n = Node::new();
    let frame = [0x26, 2, 7, 8, 0x11, 0x22, 0x33, 0x44];
    n.rx(&frame, 0, 0, 0.5);
    let mut p = Packet::new();
    assert!(meshcore::dispatcher::try_parse_packet(&mut p, &frame));
    let mut want = [0u8; 8];
    meshcore::crypto::sha256_into(&mut want, &[&[9, 2], &[0x11, 0x22, 0x33, 0x44]]);
    assert_ne!(want, p.packet_hash());
    let msg = &n.role.uplink().texts()[0].1;
    assert!(
        msg.contains(&format!("\"hash\":\"{}\"", uhex(&want))),
        "{msg}"
    );
}

#[test]
fn secrets_are_not_echoed() {
    let mut n = Node::new();
    let out = n.type_bytes(b"set wifi.psk hunter22\r");
    assert_eq!(
        out,
        "set wifi.psk ********\r\n  -> wifi.psk=*** (saved, reconnecting)\r\n\r\n"
    );
    let out = n.type_bytes(b"set mqtt.password ab\x7fc\r");
    assert_eq!(
        out,
        "set mqtt.password **\x08 \x08*\r\n  -> mqtt.password=*** (saved, reconnecting)\r\n\r\n"
    );
    assert_eq!(cstr_bytes(&n.role.creds().mqtt_password), b"ac");
    // Other settings echo as typed.
    assert!(
        n.type_bytes(b"set mqtt.user bob\r")
            .starts_with("set mqtt.user bob\r\n")
    );
}

#[test]
fn nan_position_is_refused() {
    let mut n = Node::new();
    assert_eq!(n.cmd("set lat nan"), "ERR lat must be -90..90");
    assert_eq!(n.cmd("set lon nan"), "ERR lon must be -180..180");
    assert_eq!(n.cmd("set lon -nan"), "ERR lon must be -180..180");
    assert!(n.last.save.is_empty());
}

#[test]
fn ca_paste_abort_and_private_key() {
    let mut n = Node::new();
    n.cmd("set mqtt.ca begin");
    n.type_bytes(format!("{}\r", PEM.replace('\n', "\r")).as_bytes());
    // `begin` drops the old CA at once, on the network side too.
    let out = n.type_bytes(b"set mqtt.ca begin\r");
    assert!(out.contains("paste the PEM"));
    assert!(n.role.ca().is_empty());
    assert_eq!(n.role.uplink().ca.as_deref(), Some(&[][..]));
    assert!(n.store.get(CA_PATH).is_none());
    // ESC aborts, even part way through a line.
    let out = n.type_bytes(b"-----BEGIN CERT\x1b");
    assert!(
        out.ends_with("\r\n  -> mqtt.ca paste aborted, CA cleared\r\n\r\n"),
        "{out:?}"
    );
    assert!(n.role.ca().is_empty());
    assert_eq!(n.cmd("get role"), "observer");
    // Ctrl-C too.
    n.cmd("set mqtt.ca begin");
    let out = n.type_bytes(b"abc\r\x03");
    assert!(out.ends_with("aborted, CA cleared\r\n\r\n"));
    // Outside a paste, ESC is an ordinary character.
    assert_eq!(
        n.type_bytes(b"\x1b\r"),
        "\x1b\r\n  -> ERR unknown command (type 'help')\r\n\r\n"
    );
    // A private key is refused and not kept.
    n.cmd("set mqtt.ca begin");
    let key = "-----BEGIN PRIVATE KEY-----\rMIIE\r-----END PRIVATE KEY-----\r";
    let out = n.type_bytes(format!("{PEM}{key}\r").replace('\n', "\r").as_bytes());
    assert!(
        out.ends_with("\r\n  -> ERR mqtt.ca: that is a private key, refused, CA cleared\r\n\r\n")
    );
    assert!(n.role.ca().is_empty());
    assert!(n.store.get(CA_PATH).is_none());
}

#[test]
fn iata_takes_letters_and_digits_only() {
    let mut n = Node::new();
    let hex = n.hex();
    for bad in ["A B", "a/b", "#", "+", "BÜD", "x-1"] {
        assert_eq!(
            n.cmd(&format!("set mqtt.iata {bad}")),
            "ERR iata must be letters and digits",
            "{bad}"
        );
        assert!(n.last.save.is_empty());
    }
    assert_eq!(
        n.cmd("set mqtt.iata Sea9"),
        "mqtt.iata=Sea9 (topics updated, reconnecting)"
    );
    assert_eq!(
        n.role.uplink().last_cfg().packets_topic,
        format!("meshcore/Sea9/{hex}/packets").as_str()
    );
    assert_eq!(
        n.cmd("set mqtt.iata "),
        "mqtt.iata= (topics updated, reconnecting)"
    );
}

#[test]
fn non_utf8_name_bytes_are_escaped() {
    let p = pj(&[1], b"a\xffb\xc3");
    let s = packet(&p);
    assert!(s.contains("\"origin\":\"a\\u00ffb\\u00c3\""), "{s}");
}

#[test]
fn console_debug_shows_no_typed_text() {
    let mut n = Node::new();
    n.type_bytes(b"set wifi.psk topsecret");
    let s = format!("{:?}", n.role.console);
    assert!(!s.contains("topsecret") && s.contains("len"), "{s}");
}

#[test]
fn the_ca_file_is_written_only_when_the_ca_changes() {
    // An oversized CA is not loaded, and a creds save does not delete it.
    let mut s = Store::new();
    s.put(CA_PATH, &[b'A'; CA_MAX + 1]).unwrap();
    let (mut n, _) = Node::boot_on(s, 0);
    n.cmd("set lat 1.5");
    assert_eq!(n.last.save, SaveMask::UPLINK);
    assert_eq!(n.store.get(CA_PATH).map(<[u8]>::len), Some(CA_MAX + 1));
    // Clearing it is explicit.
    n.cmd("set mqtt.ca clear");
    assert!(n.store.get(CA_PATH).is_none());
}

/// A store whose reads of one file fail with a device error.
struct Faulty<'a> {
    inner: &'a mut Store,
    bad: &'static str,
}

impl crate::storage::Storage for Faulty<'_> {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        if path == self.bad {
            return Err(StoreError::Io);
        }
        self.inner.read(path, offset, buf).await
    }
    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        if path == self.bad {
            return Err(StoreError::Io);
        }
        self.inner.len(path).await
    }
    async fn write_atomic<S: crate::storage::WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.inner.write_atomic(path, src).await
    }
    async fn write_in_place<S: crate::storage::WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.inner.write_in_place(path, src).await
    }
    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        self.inner.write_at(path, offset, data).await
    }
    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        self.inner.remove(path).await
    }
    async fn format(&mut self) -> Result<(), StoreError> {
        self.inner.format().await
    }
}

#[test]
fn unreadable_creds_are_never_overwritten_with_defaults() {
    let mut n = Node::new();
    n.cmd("set wifi.ssid Lab");
    n.cmd("set mqtt.ca begin");
    n.type_bytes(format!("{}\r", PEM.replace('\n', "\r")).as_bytes());
    let creds = n.store.get(CREDS_PATH).unwrap().to_vec();
    // Boot again on a store whose creds file cannot be read.
    let mut store = core::mem::take(&mut n.store);
    {
        let mut faulty = Faulty {
            inner: &mut store,
            bad: CREDS_PATH,
        };
        let mut sys = sys!(n);
        block_on(n.role.boot_in_place(
            &mut faulty,
            &cfg(),
            &mut sys,
            &mut TestCrypto(XorShiftRng(1)),
        ))
        .expect("boot");
    }
    // Defaults in RAM, the CA still loaded.
    assert_eq!(n.role.creds().mqtt_port, 8883);
    assert_eq!(n.role.ca(), PEM.as_bytes());
    n.store = store;
    let fx = {
        n.console.push_input(b"set lat 2\r");
        let mut sys = sys!(n);
        n.role.on_event(MeshEvent::LINK_RX, &mut sys)
    };
    let e = block_on(n.role.save(fx.save, &mut n.store)).expect_err("refused");
    assert_eq!((e.failed, e.error), (SaveMask::UPLINK, StoreError::Io));
    assert_eq!(n.store.get(CREDS_PATH).unwrap(), &creds[..]);
    assert_eq!(n.store.get(CA_PATH), Some(PEM.as_bytes()));
}

#[test]
fn a_missing_creds_file_is_not_an_error() {
    let mut n = Node::new();
    n.cmd("set lat 2");
    assert!(n.store.get(CREDS_PATH).is_some());
}

// ---------------------------------------------------------------------------------------------
// The banner through a small console buffer
// ---------------------------------------------------------------------------------------------

/// A console whose TX buffer is as small as the ESP32-S3 USB pipe: `write` drops what does not
/// fit and `write_room` reports the room, as the firmware's console does. [`drain`] hands the
/// buffered bytes to the host.
struct PipeConsole {
    input: VecDeque<u8>,
    pipe: Vec<u8>,
    host: Vec<u8>,
}

const PIPE_LEN: usize = 2048;

impl PipeConsole {
    fn new() -> Self {
        Self {
            input: VecDeque::new(),
            pipe: Vec::new(),
            host: Vec::new(),
        }
    }

    fn drain(&mut self) {
        self.host.append(&mut self.pipe);
    }

    fn take_host(&mut self) -> String {
        self.drain();
        let s = String::from_utf8_lossy(&self.host).into_owned();
        self.host.clear();
        s
    }
}

impl crate::link::Console for PipeConsole {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            match self.input.pop_front() {
                Some(b) => {
                    buf[n] = b;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }
    fn write(&mut self, data: &[u8]) {
        let room = PIPE_LEN - self.pipe.len();
        self.pipe.extend_from_slice(&data[..data.len().min(room)]);
    }
    fn write_room(&self) -> usize {
        PIPE_LEN - self.pipe.len()
    }
}

impl Node {
    /// One step with `con` as the console.
    fn step_on(&mut self, con: &mut PipeConsole) {
        let mut sys = Sys {
            env: Env {
                ms: &self.clock,
                rtc: &mut self.rtc,
                rng: &mut self.rng,
            },
            link: &mut self.link,
            console: con,
            board: &mut self.board,
            radio: &mut self.radio,
        };
        self.role.on_event(MeshEvent::TIMER, &mut sys);
    }
}

/// What `help` prints on a console without a size limit.
fn full_help(n: &mut Node) -> String {
    n.type_bytes(b"help\r")
}

#[test]
fn the_banner_is_longer_than_the_usb_pipe() {
    let mut n = Node::new();
    assert!(full_help(&mut n).len() > PIPE_LEN);
}

#[test]
fn help_reaches_a_small_console_whole_over_several_steps() {
    let mut n = Node::new();
    n.cmd("set wifi.ssid HomeNet");
    let want = full_help(&mut n);
    let mut con = PipeConsole::new();
    con.input.extend(b"help\r");
    n.step_on(&mut con);
    // The first step fills the pipe with whole lines only; the rest waits.
    assert!(con.pipe.len() <= PIPE_LEN && con.pipe.ends_with(b"\r\n"));
    assert!(n.role.banner.is_active());
    let d = n.role.next_deadline(5_000).unwrap();
    assert_eq!(d, 5_000 + super::cli::BANNER_RETRY_MS);
    // Without draining nothing more goes in, and nothing is lost.
    n.step_on(&mut con);
    let mut steps = 0;
    while n.role.banner.is_active() {
        con.drain();
        n.step_on(&mut con);
        steps += 1;
        assert!(steps < 10, "the banner never finished");
    }
    assert_eq!(con.take_host(), want);
}

#[test]
fn input_typed_during_a_banner_is_answered_after_it() {
    let mut n = Node::new();
    let help = full_help(&mut n);
    let mut con = PipeConsole::new();
    con.input.extend(b"help\rget role\r");
    n.step_on(&mut con);
    // The second line waits: no echo inside the banner.
    con.drain();
    n.step_on(&mut con);
    con.drain();
    n.step_on(&mut con);
    let out = con.take_host();
    let tail = "get role\r\n  -> observer\r\n\r\n";
    assert_eq!(out, format!("{help}{tail}"));
}

#[test]
fn the_boot_banner_reaches_a_small_console_whole() {
    // A node booted on an unlimited console prints the reference banner.
    let mut reference = Node::new();
    let want = reference.take_output();
    assert!(want.len() > PIPE_LEN, "{}", want.len());

    let mut n = Node {
        role: Box::new(ObserverRole::blank(
            ScriptRadio::default(),
            FakeUplink::default(),
        )),
        clock: ManualClock::new(),
        rtc: TestRtc(T0),
        rng: XorShiftRng(7),
        link: QueueLink::new(),
        console: BufConsole::new(),
        board: OtaBoard::default(),
        radio: RecordingRadioCtl::default(),
        store: Store::new(),
        last: Effects::NONE,
    };
    n.clock.set(5_000);
    let mut con = PipeConsole::new();
    {
        let mut sys = Sys {
            env: Env {
                ms: &n.clock,
                rtc: &mut n.rtc,
                rng: &mut n.rng,
            },
            link: &mut n.link,
            console: &mut con,
            board: &mut n.board,
            radio: &mut n.radio,
        };
        block_on(n.role.boot_in_place(
            &mut n.store,
            &cfg(),
            &mut sys,
            &mut TestCrypto(XorShiftRng(11)),
        ))
        .expect("boot");
    }
    assert!(n.role.banner.is_active());
    while n.role.banner.is_active() {
        con.drain();
        n.step_on(&mut con);
    }
    assert_eq!(con.take_host(), want);
}

// ---------------------------------------------------------------------------------------------
// Extra brokers
// ---------------------------------------------------------------------------------------------

#[test]
fn extra_broker_commands_reach_the_addon_and_persist() {
    let mut n = Node::new();
    n.role.set_broker_cap(3);
    assert_eq!(
        n.cmd("set mqtt1.host b1.example"),
        "mqtt1.host=b1.example (reconnecting)"
    );
    assert_eq!(n.last.save, SaveMask::UPLINK);
    assert_eq!(n.role.uplink().configs.last().unwrap().1, Reconnect::Mqtt);
    assert_eq!(
        n.cmd("set mqtt1.enable on"),
        "mqtt1.enable=on (reconnecting)"
    );
    assert_eq!(
        n.cmd("set mqtt1.auth token"),
        "mqtt1.auth=token (reconnecting); WARN token exposed: use tls or wss with verify on"
    );
    let b = &n.role.uplink().last_brokers()[1];
    assert!(b.enabled);
    assert_eq!((b.host_str(), b.port), ("b1.example", 1883));
    assert_eq!(n.cmd("get mqtt1.host"), "b1.example");
    assert_eq!(n.cmd("set mqtt3.host x"), "ERR broker limit 3");
    assert_eq!(n.last.save, SaveMask::NONE);
    n.up().slots[1] = Some(SlotState::Backoff(20));
    n.up().lost[1] = 4;
    assert_eq!(n.cmd("get mqtt1.status"), "backoff 20s overruns=4 insecure");
    assert_eq!(n.cmd("get mqtt.transport"), "tls");
    assert_eq!(
        n.cmd("set mqtt.transport wss"),
        "mqtt.transport=wss (reconnecting) verify=off"
    );
    assert_eq!(n.cmd("get mqtt.tls"), "1");
    // Unknown fields and malformed slots stay the observer's errors.
    assert_eq!(n.cmd("get mqtt1.bogus"), "ERR unknown key: mqtt1.bogus");
    assert_eq!(n.cmd("set mqtt1.bogus 1"), "ERR unknown key");
    assert!(n.store.get(BROKERS_PATH).is_some());
    // A reboot reads them back.
    let store = core::mem::take(&mut n.store);
    let (mut n2, _) = Node::boot_on(store, 5_000);
    assert_eq!(n2.cmd("get mqtt1.host"), "b1.example");
    assert_eq!(n2.cmd("get mqtt1.auth"), "token");
    assert_eq!(n2.cmd("get mqtt.transport"), "wss");
}

#[test]
fn extra_broker_passwords_echo_as_stars() {
    let mut n = Node::new();
    n.role.set_broker_cap(3);
    assert!(super::cli::is_secret_entry(b"set mqtt2.password "));
    assert!(super::cli::is_secret_entry(b"set mqtt2.password x"));
    assert!(!super::cli::is_secret_entry(b"set mqtt2.password"));
    assert!(!super::cli::is_secret_entry(b"set mqtt.passwordx "));
    assert!(!super::cli::is_secret_entry(b"set mqttx.password "));
    let out = n.type_bytes(b"set mqtt2.password topsecret\r");
    assert!(!out.contains("topsecret"), "{out}");
    assert!(
        out.contains("mqtt2.password=*** (saved, reconnecting)"),
        "{out}"
    );
    assert_eq!(n.cmd("get mqtt2.password"), "***");
}

#[test]
fn help_brokers_lists_the_extra_broker_commands() {
    let mut n = Node::new();
    let out = n.type_bytes(b"help brokers\r");
    let mut want = String::from("help brokers");
    for l in crate::uplink::broker_cli::BROKER_HELP {
        want.push_str(l);
        want.push_str("\r\n");
    }
    want.push_str("\r\n");
    assert_eq!(out, want);
    // The banner points at it.
    let out = n.type_bytes(b"help\r");
    assert!(
        out.contains("help brokers               More brokers"),
        "{out}"
    );
}

#[test]
fn a_new_broker_gets_its_own_greeting() {
    let mut n = advertiser();
    n.role.set_broker_cap(3);
    let now = n.clock.0.get();
    n.role.trust_clock(T0, now);
    n.up().published.clear();
    n.up().targets.clear();
    n.up().slots[2] = Some(SlotState::Up);
    n.up().news.connected = 0b100;
    n.step();
    assert_eq!(n.up().targets, vec![0b100, 0b100]);
    let texts = n.up().texts();
    assert_eq!(texts[0].0, TopicKind::Status);
    assert_eq!(texts[1].0, TopicKind::Packets);
}

#[test]
fn a_token_request_is_answered_from_the_trusted_clock() {
    let mut n = Node::new();
    n.cmd("set mqtt.iata BUD");
    n.cmd("set mqtt.host broker.test");
    // The fresh node has no trusted clock: refused.
    n.up().news.token_wanted = 1;
    n.step();
    assert_eq!(n.up().tokens, vec![(0, None)]);
    // The platform vouches for its clock: a token for the host.
    n.up().tokens.clear();
    let now = n.clock.0.get();
    n.role.trust_clock(T0, now);
    n.up().news.token_wanted = 1;
    n.step();
    let (slot, tok) = n.up().tokens[0].clone();
    assert_eq!(slot, 0);
    let mut want = [0u8; crate::uplink::TOKEN_MAX];
    let len = crate::uplink::token::write_token(
        &mut want,
        &n.role.id,
        "broker.test",
        T0,
        T0 + crate::uplink::TOKEN_TTL_S,
    )
    .unwrap();
    assert_eq!(tok.as_deref(), Some(&want[..len]));
}

#[test]
fn ca_paste_abort_line_crlf_then_cr_and_junk() {
    let mut n = Node::new();
    // The line `abort` aborts.
    n.cmd("set mqtt.ca begin");
    let out = n.type_bytes(b"-----BEGIN CERTIFICATE-----\rabort\r");
    assert!(
        out.ends_with("\r\n  -> mqtt.ca paste aborted, CA cleared\r\n\r\n"),
        "{out:?}"
    );
    assert!(n.role.ca().is_empty());
    // CRLF lines, then a lone CR for the empty line: the paste ends there and the next line is
    // a command again.
    let typed = format!(
        "set mqtt.ca begin\r\n{}\rget mqtt.ca\r\n",
        PEM.replace('\n', "\r\n")
    );
    let out = n.type_bytes(typed.as_bytes());
    assert!(out.contains("(saved, reconnecting)"), "{out:?}");
    assert_eq!(n.role.ca(), PEM.as_bytes());
    assert!(
        out.contains(&format!("get mqtt.ca\r\n  -> {} bytes\r\n", PEM.len())),
        "{out:?}"
    );
    // A command typed into the paste is refused with the paste, never saved.
    n.cmd("set mqtt.ca begin");
    let typed = format!(
        "{}\rset mqtt.password x\r\r",
        PEM.trim_end().replace('\n', "\r")
    );
    let out = n.type_bytes(typed.as_bytes());
    assert!(
        out.ends_with("\r\n  -> ERR mqtt.ca: text outside the certificate, CA cleared\r\n\r\n"),
        "{out:?}"
    );
    assert!(n.role.ca().is_empty());
    assert!(n.store.get(CA_PATH).is_none());
}

/// The observer never transmits, but a role that does reads its prefs: it must not write them
/// without the `radio_unset` marker while no preset was chosen.
#[test]
fn prefs_are_not_saved_without_the_radio_unset_marker() {
    const MARKER: &str = crate::datastore::paths::SERVER_RADIO_UNSET;
    const PREFS: &str = crate::datastore::paths::SERVER_PREFS_JSON;
    let broken = || {
        let mut s = Store::new();
        s.fail_path = Some(MARKER);
        Node::boot_on(s, 0).0
    };
    let mut n = broken();
    assert!(block_on(n.role.save(SaveMask::PREFS, &mut n.store)).is_err());
    assert!(n.store.get(PREFS).is_none());
    n.store.fail_path = None;
    block_on(n.role.save(SaveMask::PREFS, &mut n.store)).expect("save");
    assert!(n.store.get(MARKER).is_some() && n.store.get(PREFS).is_some());

    // A chosen frequency saves even if the marker never could be written.
    let mut n = broken();
    n.cmd("set freq 915");
    assert!(n.store.get(PREFS).is_some() && n.store.get(MARKER).is_none());

    // An existing marker goes once a frequency is chosen and saved, not with another setting.
    let (mut n, _) = Node::boot_on(Store::new(), 0);
    n.cmd("set name Other");
    assert!(n.store.get(MARKER).is_some());
    n.cmd("set freq 915");
    assert!(n.store.get(PREFS).is_some() && n.store.get(MARKER).is_none());

    // A refused saved preset leaves the marker behind.
    let mut s = Store::new();
    let mut p = NodePrefs::repeater(&BuildDefaults::default());
    p.sf = 0;
    block_on(ServerStore::new(&mut s, BuildDefaults::default()).save_prefs(&p)).unwrap();
    let (n, _) = Node::boot_on(s, 0);
    assert!(n.store.get(MARKER).is_some());
}
