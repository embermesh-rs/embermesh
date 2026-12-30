//! Observer conformance against ZephCore. Replays every case of `vectors/observer/*.json`
//! (recorded from the real `helpers/MeshcoreJson.h`, `app/observer_creds.cpp`,
//! `app/ObserverMesh.cpp` and the console functions of `app/main_observer.cpp` by
//! `oracle/src/observer_harness.cpp`) into `embermesh::roles::observer`, and compares the JSON,
//! the credential bytes, the CLI replies, the console bytes, the topics and the published
//! messages.
//!
//! Accepted differences (each is a recorded difference of the observer, re-proved per case):
//!
//! * `ESCAPE`: the node name is escaped in the JSON (`"`, `\`, control bytes); ZephCore copies
//!   it raw. The expected JSON is compared after escaping its `origin` value.
//! * `TITLE`: the banner title says EmberMesh Observer.
//! * `TLS2`: `set mqtt.tls 2` keeps 2 (TLS with a CA check); ZephCore stores 1.
//! * `CA`: `set mqtt.ca begin|clear` and `get mqtt.ca` are new; ZephCore answers
//!   `ERR unknown key`. Their replies are not compared, and the paste is ended with an empty line.
//! * `HARNESS`: the oracle drives `handleCLI` and `begin()` directly, without `main()`: an
//!   unnamed node keeps an empty name there (`main()` names it `Observer-XXXXXXXX`, as the role
//!   does at boot), `reboot`/`erase` (handled by `main()`) and the empty command (never
//!   dispatched by the console) reach `handleCLI`. The role is driven through its console.
//! * `SECRET`: the value typed after `set wifi.psk ` or `set mqtt.password ` echoes as `*`;
//!   ZephCore echoes it in clear.
//! * `NAN`: `set lat nan` / `set lon nan` are refused with the range error (ZephCore converts
//!   the NaN to an integer, which is undefined). The current vectors hold no such case.
//! * `TIMER`: the oracle runs no timers. In the CLI sessions the role's own status timer
//!   fires when a step moves the clock past it; the replay predicts those steps and drops
//!   exactly that one status message.
//! * `CLOCK`: the replay vouches for the clock after boot (`trust_clock`), as a platform with
//!   a retained clock does; the role publishes its self-advert only from a trusted clock, and
//!   trusts no clock more than two years past the build (`below_sign_ceiling`): a case whose
//!   clock is past that publishes no self-advert.
//! * `IATA`: `set mqtt.iata` takes letters and digits only; the oracle stores anything, so its
//!   topics and creds file are not compared until the next valid code.
//! * `FREQ`: the board's SX1262 stops at 960 MHz, so `set freq` above it is refused where
//!   ZephCore takes up to 1000 MHz (its prefs keep the oracle's value until the next accepted
//!   one), and a saved frequency above it is replaced by the default preset at boot.
//! * `HELP`: the banner lists TLS mode 2, the CA commands and `help brokers` (the extra
//!   brokers' commands, which ZephCore does not have).
//! * `CLIENT_ID`, `SNTP`: the client id (name plus key prefix) and the network time policy
//!   are not in the vectors (the oracle stubs MQTT and SNTP).
//!
//! Limitation of `HARNESS`: with an unnamed oracle node, the role's generated name is mapped
//! back to the empty name in the replies and the JSON; a step where both a generated and an
//! empty name could appear is not told apart, and the self-advert of the unnamed node is not
//! compared (the oracle advertises the empty name, the role never advertises the generated
//! one).
//! * Cases the role cannot produce (a JSON `len` that is not the raw length, a packet type
//!   over 15, non-zero status counters, a noise floor outside `i16`) are skipped.
//!
//! Run: `cargo test -p em-conformance --test observer -- --nocapture`

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use embermesh::cli::CliCaps;
use embermesh::datastore::ServerStore;
use embermesh::link::NullLink;
use embermesh::prefs::{BuildDefaults, NodePrefs, cstr_bytes};
use embermesh::role::{BootCfg, BootInPlace, MeshEvent, Persist, Role, Sys};
use embermesh::roles::observer::json::{
    PacketJson, StatusJson, Truncated, write_packet_json, write_status_json,
};
use embermesh::roles::observer::{ObserverRole, STATUS_PERIOD_MS};
use embermesh::storage::ram::{RamStorage, block_on};
use embermesh::testkit::{BufConsole, FakeBoard, RecordingRadioCtl, XorShiftRng};
use embermesh::uplink::{
    BrokerCfg, CA_PATH, CREDS_LEN, CREDS_PATH, LinkState, ObserverCreds, Reconnect, SlotState,
    TopicKind, UplinkCommon, UplinkNews, UplinkPort,
};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::dispatcher::Env;
use meshcore::identity::LocalIdentity;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::{CryptoRng, Rng};
use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};
use serde_json::Value;

const BOARD: &str = "XIAO ESP32S3";
const VERSION: &str = "1.18.2-zephcore";
const BUILD_DATE: &str = "2026 Nov 24";
/// The oracle build's FIRMWARE_BUILD_EPOCH.
const ORACLE_BUILD_EPOCH: u32 = 1_795_478_400;

// ---- vectors ------------------------------------------------------------------------------------

fn cases(file: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors/observer")
        .join(file);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (generate the observer vectors)", path.display()));
    let v: Value = serde_json::from_str(&text).expect("vector JSON");
    v["cases"].as_array().expect("cases").clone()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("string: {v}"))
}

fn u(v: &Value) -> u64 {
    v.as_u64().unwrap_or_else(|| panic!("unsigned: {v}"))
}

fn i(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("integer: {v}"))
}

fn f(v: &Value) -> f32 {
    v.as_f64().unwrap_or_else(|| panic!("number: {v}")) as f32
}

/// The JSON string body of `name`, escaped as the role escapes it.
fn escape(name: &str) -> String {
    let mut o = String::new();
    for c in name.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o
}

/// ESCAPE: the expected JSON with its `origin` value escaped.
fn escape_origin(json: &str, name: &str) -> String {
    let raw = format!("\"origin\":\"{name}\",\"origin_id\"");
    if !json.contains(&raw) {
        return json.to_string();
    }
    json.replacen(
        &raw,
        &format!("\"origin\":\"{}\",\"origin_id\"", escape(name)),
        1,
    )
}

// ---- doubles ------------------------------------------------------------------------------------

#[derive(Default)]
struct Net {
    link: LinkState,
    configs: Vec<(UplinkCommon, Reconnect)>,
    published: Vec<(TopicKind, Vec<u8>)>,
}

struct Up(Rc<RefCell<Net>>);

impl UplinkPort for Up {
    fn configure(&mut self, common: &UplinkCommon, _brokers: &[BrokerCfg], reconnect: Reconnect) {
        self.0
            .borrow_mut()
            .configs
            .push((common.clone(), reconnect));
    }
    fn set_ca(&mut self, _pem: &[u8]) {}
    fn publish(&mut self, _targets: u8, topic: TopicKind, payload: &[u8]) -> bool {
        self.0
            .borrow_mut()
            .published
            .push((topic, payload.to_vec()));
        true
    }
    fn post_token(&mut self, _slot: usize, _token: Option<&[u8]>) {}
    fn link(&self) -> LinkState {
        self.0.borrow().link
    }
    /// The oracle has one broker: slot 0, up while MQTT is connected.
    fn slot_state(&self, slot: usize) -> SlotState {
        if slot == 0 && self.0.borrow().link.mqtt_connected {
            SlotState::Up
        } else {
            SlotState::Disabled
        }
    }
    fn take_news(&mut self) -> UplinkNews {
        UplinkNews::default()
    }
}

#[derive(Default)]
struct Air {
    rx: VecDeque<(Vec<u8>, i8, i16, f32)>,
    score: f32,
    noise: i16,
    errs: u32,
}

/// The oracle's script radio: each frame comes with its SNR, RSSI and score.
struct Rad(Rc<RefCell<Air>>);

impl Radio for Rad {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let mut a = self.0.borrow_mut();
        let (fr, snr_q4, rssi_dbm, score) = a.rx.pop_front()?;
        buf[..fr.len()].copy_from_slice(&fr);
        a.score = score;
        Some(RxMeta {
            len: fr.len() as u8,
            snr_q4,
            rssi_dbm,
        })
    }
    fn est_airtime_ms(&self, _len: usize) -> u32 {
        50
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        self.0.borrow().score
    }
    fn start_send_raw(&mut self, _frame: &[u8]) -> Result<(), TxStartError> {
        panic!("the observer transmitted")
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
        self.0.borrow().noise
    }
    fn stats(&self) -> RadioStats {
        RadioStats {
            recv_errors: self.0.borrow().errs,
            ..RadioStats::default()
        }
    }
}

/// The oracle's clocks: uptime in ms, and an RTC of `base + uptime / 1000`.
struct Ms(Rc<Cell<u32>>);
impl MillisClock for Ms {
    fn millis(&self) -> u32 {
        self.0.get()
    }
}
struct ORtc {
    ms: Rc<Cell<u32>>,
    base: u32,
}
impl RtcClock for ORtc {
    fn now(&self) -> u32 {
        self.base.wrapping_add(self.ms.get() / 1000)
    }
    fn set(&mut self, t: u32, _src: TimeSource) -> Result<(), ClockError> {
        self.base = t.wrapping_sub(self.ms.get() / 1000);
        Ok(())
    }
}

struct Crypto(XorShiftRng);
impl Rng for Crypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for Crypto {}

type Store = RamStorage<12, 6144>;

/// What a session starts from (`CObsConfig`).
#[derive(Default)]
struct Setup {
    prv_pub: Option<Vec<u8>>,
    rtc_base: u32,
    t_start: u32,
    noise: i16,
    errs: u32,
    wifi: bool,
    mqtt: bool,
    creds: Option<Vec<u8>>,
    /// name, freq, bw, sf, cr, tx, meshtimesync
    prefs: Option<(String, f32, f32, u8, u8, i8, u8)>,
}

impl Setup {
    fn from_input(inp: &Value) -> Self {
        let mut st = Setup {
            prv_pub: inp.get("self_prv_pub").map(|v| unhex(s(v))),
            rtc_base: inp.get("rtc_base").map_or(1_800_000_000, |v| u(v) as u32),
            t_start: inp.get("t_start_ms").map_or(5_000, |v| u(v) as u32),
            noise: inp.get("noise_floor").map_or(-112, |v| i(v) as i16),
            errs: inp.get("recv_errors").map_or(0, |v| u(v) as u32),
            wifi: inp.get("wifi_connected").is_some_and(|v| v == true),
            mqtt: inp.get("mqtt_connected").is_none_or(|v| v == true),
            creds: inp.get("creds").and_then(|v| v.as_str()).map(unhex),
            prefs: None,
        };
        if let Some(p) = inp.get("prefs").filter(|p| !p.is_null()) {
            st.prefs = Some((
                s(&p["name"]).into(),
                f(&p["freq"]),
                f(&p["bw"]),
                u(&p["sf"]) as u8,
                u(&p["cr"]) as u8,
                i(&p["tx_power_dbm"]) as i8,
                u(&p["meshtimesync"]) as u8,
            ));
        } else if let Some(name) = inp.get("name") {
            st.prefs = Some((
                s(name).into(),
                inp.get("freq").map_or(869.618, f),
                inp.get("bw").map_or(62.5, f),
                inp.get("sf").map_or(7, |v| u(v) as u8),
                inp.get("cr").map_or(5, |v| u(v) as u8),
                inp.get("tx_power_dbm").map_or(0, |v| i(v) as i8),
                0,
            ));
        }
        st
    }
}

struct Obs {
    role: Box<ObserverRole<Rad, Up>>,
    net: Rc<RefCell<Net>>,
    air: Rc<RefCell<Air>>,
    ms: Rc<Cell<u32>>,
    rtc: ORtc,
    rng: XorShiftRng,
    console: BufConsole<16384>,
    board: FakeBoard,
    radio: RecordingRadioCtl,
    store: Store,
}

macro_rules! sys {
    ($o:expr, $clk:expr, $link:expr) => {
        Sys {
            env: Env {
                ms: &$clk,
                rtc: &mut $o.rtc,
                rng: &mut $o.rng,
            },
            link: &mut $link,
            console: &mut $o.console,
            board: &mut $o.board,
            radio: &mut $o.radio,
        }
    };
}

impl Obs {
    fn boot(st: &Setup) -> Self {
        let net = Rc::new(RefCell::new(Net::default()));
        let air = Rc::new(RefCell::new(Air {
            noise: st.noise,
            errs: st.errs,
            ..Air::default()
        }));
        let ms = Rc::new(Cell::new(st.t_start));
        let mut store = Store::new();
        let b = BuildDefaults::default();
        if let Some(k) = &st.prv_pub {
            let id = LocalIdentity::import(k).expect("identity");
            block_on(ServerStore::new(&mut store, b).save_identity(&id)).expect("identity");
        }
        if let Some((name, freq, bw, sf, cr, tx, mts)) = &st.prefs {
            let mut p = NodePrefs::repeater(&b);
            p.node_name = [0; 32];
            let n = name.len().min(31);
            p.node_name[..n].copy_from_slice(&name.as_bytes()[..n]);
            (p.freq, p.bw, p.sf, p.cr, p.tx_power_dbm, p.meshtimesync) =
                (*freq, *bw, *sf, *cr, *tx, *mts);
            block_on(ServerStore::new(&mut store, b).save_prefs(&p)).expect("prefs");
        }
        if let Some(c) = &st.creds {
            store.put(CREDS_PATH, c).expect("creds");
        }
        net.borrow_mut().link = LinkState {
            wifi_ready: st.wifi,
            mqtt_connected: st.mqtt,
        };
        let mut o = Obs {
            role: Box::new(ObserverRole::blank(Rad(air.clone()), Up(net.clone()))),
            net,
            air,
            rtc: ORtc {
                ms: ms.clone(),
                base: st.rtc_base,
            },
            ms,
            rng: XorShiftRng(3),
            console: BufConsole::new(),
            board: FakeBoard::default(),
            radio: RecordingRadioCtl::default(),
            store,
        };
        let cfg = BootCfg {
            firmware_version: VERSION,
            build_date: BUILD_DATE,
            manufacturer: BOARD,
            build: b,
            cli_caps: CliCaps::repeater(),
            build_epoch: ORACLE_BUILD_EPOCH,
            adv_blob_slots: 20,
        };
        let clk = Ms(o.ms.clone());
        let mut link = NullLink;
        {
            let mut sys = sys!(o, clk, link);
            block_on(o.role.boot_in_place(
                &mut o.store,
                &cfg,
                &mut sys,
                &mut Crypto(XorShiftRng(9)),
            ))
            .expect("boot");
        }
        // CLOCK: the platform vouches for a retained clock, as after a warm reset.
        let rtc_now = o.rtc.now();
        o.role.trust_clock(rtc_now, st.t_start);
        o.console.output.clear();
        o.net.borrow_mut().published.clear();
        o
    }

    fn with<T>(&mut self, f: impl FnOnce(&mut ObserverRole<Rad, Up>, &mut Sys<'_>) -> T) -> T {
        let clk = Ms(self.ms.clone());
        let mut link = NullLink;
        let mut sys = sys!(self, clk, link);
        f(&mut self.role, &mut sys)
    }

    /// One step with `input` typed; returns the console output and the saves done.
    fn step(&mut self, input: &[u8]) -> (Vec<u8>, embermesh::effects::SaveMask) {
        self.console.output.clear();
        assert_eq!(self.console.push_input(input), input.len(), "console input");
        let fx = self.with(|r, sys| r.on_event(MeshEvent::LINK_RX, sys));
        if !fx.save.is_empty() {
            block_on(self.role.save(fx.save, &mut self.store)).expect("save");
        }
        (self.console.output.to_vec(), fx.save)
    }

    fn published(&mut self) -> Vec<(u64, String)> {
        let p = std::mem::take(&mut self.net.borrow_mut().published);
        p.into_iter()
            .map(|(t, b)| {
                // The oracle's enum mqtt_pub_topic: 0 status, 1 packets.
                let n = match t {
                    TopicKind::Status => 0,
                    TopicKind::Packets => 1,
                };
                (n, String::from_utf8(b).expect("utf-8 JSON"))
            })
            .collect()
    }

    fn name(&self) -> String {
        String::from_utf8_lossy(cstr_bytes(&self.role.prefs().node_name)).into_owned()
    }
}

/// Compares published messages, with ESCAPE applied to the expected JSON (`name` is the node
/// name when they were published) and HARNESS (`unnamed`: the oracle's node has an empty name
/// where the role has `Observer-XXXXXXXX`).
fn check_published(
    id: &str,
    want: &Value,
    got: &[(u64, String)],
    name: &str,
    unnamed: Option<&str>,
) {
    let want = want.as_array().expect("published");
    assert_eq!(want.len(), got.len(), "{id}: published count: {got:?}");
    for (w, (topic, json)) in want.iter().zip(got) {
        assert_eq!(u(&w["topic"]), *topic, "{id}: topic");
        let mut exp = escape_origin(s(&w["json"]), name);
        if let Some(def) = unnamed {
            exp = exp.replacen("\"origin\":\"\"", &format!("\"origin\":\"{def}\""), 1);
        }
        assert_eq!(&exp, json, "{id}");
    }
}

/// The frequency of an oracle `freq=<MHz> MHz` reply that the board's radio lacks (`FREQ`).
fn refused_freq(oracle_reply: &str) -> Option<f64> {
    let mhz: f64 = oracle_reply
        .strip_prefix("freq=")?
        .strip_suffix(" MHz")?
        .parse()
        .ok()?;
    (mhz > SX1262_MAX_MHZ).then_some(mhz)
}

// ---- packet_json.json, status_json.json ---------------------------------------------------------

/// Cases the role cannot produce: a `len` that is not the raw length and packet types over 15.
const PACKET_JSON_SKIPS: usize = 6;
/// Cases with a noise floor outside `i16` (the counters and `repeat` are compared).
const STATUS_JSON_SKIPS: usize = 2;

/// ESCAPE, by hand: the test's own `escape` matches a literal expected string, so the
/// replay does not compare the role with itself.
fn escape_is_what_the_role_writes() {
    let name = "q\"a\\b\nc\u{1}";
    assert_eq!(escape(name), r#"q\"a\\b\nc\u0001"#);
    let p = PacketJson {
        origin: name.as_bytes(),
        origin_id: b"AB",
        epoch: 0,
        raw: &[],
        packet_type: 4,
        route_direct: false,
        payload_len: 0,
        snr: 0,
        rssi: 0,
        score_x1000: 0,
        hash: None,
    };
    let mut out = [0u8; 512];
    let n = write_packet_json(&mut out, &p).unwrap();
    assert!(
        std::str::from_utf8(&out[..n])
            .unwrap()
            .starts_with(r#"{"type":"PACKET","origin":"q\"a\\b\nc\u0001","origin_id":"AB","#)
    );
}

#[test]
fn packet_json() {
    escape_is_what_the_role_writes();
    let (mut run, mut skipped) = (0, 0);
    for c in cases("packet_json.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        let raw = unhex(s(&inp["raw"]));
        let ptype = u(&inp["packet_type"]);
        if i(&inp["raw_len"]) != raw.len() as i64 || ptype > 15 {
            skipped += 1;
            continue;
        }
        let origin = s(&inp["origin"]);
        let hash = inp["hash"].as_str().map(|h| {
            let b = unhex(h);
            <[u8; 8]>::try_from(b).expect("8-byte hash")
        });
        let p = PacketJson {
            origin: origin.as_bytes(),
            origin_id: s(&inp["origin_id"]).as_bytes(),
            epoch: u(&inp["epoch"]) as u32,
            raw: &raw,
            packet_type: ptype as u8,
            route_direct: s(&inp["route"]) == "D",
            payload_len: u(&inp["payload_len"]) as usize,
            snr: i(&inp["snr"]) as i32,
            rssi: i(&inp["rssi"]) as i32,
            score_x1000: i(&inp["score_x1000"]) as i32,
            hash,
        };
        let cap = u(&inp["cap"]) as usize;
        let mut out = vec![0u8; cap];
        let got = write_packet_json(&mut out, &p);
        let exp = escape_origin(s(&c["expect"]["json"]), origin);
        let full = i(&c["expect"]["ret"]) as usize + exp.len() - s(&c["expect"]["json"]).len();
        // The escaped text is longer, so it needs room of its own (`needed` counts it).
        if full >= cap {
            assert_eq!(got, Err(Truncated { needed: full }), "{id}");
        } else {
            let n = got.unwrap_or_else(|e| panic!("{id}: {e}"));
            let text = std::str::from_utf8(&out[..n]).unwrap();
            assert_eq!(text, exp, "{id}");
        }
        run += 1;
    }
    println!("packet_json: {run} compared, {skipped} skipped (not producible by the role)");
    // Pinned: a new vector the role cannot produce must be looked at, not skipped silently.
    assert_eq!(skipped, PACKET_JSON_SKIPS, "packet_json skips");
}

#[test]
fn status_json() {
    let (mut run, mut skipped) = (0, 0);
    for c in cases("status_json.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        if c["kind"] == "status_publish" {
            status_publish(id, inp, &c["expect"]);
            run += 1;
            continue;
        }
        // The writer takes every counter; a vector with a value outside the role's types
        // (a 16-bit battery or noise floor, 32-bit counters) cannot come from a role.
        let noise = i(&inp["noise_floor"]);
        let fits = |k: &str, max: u64| u(&inp[k]) <= max;
        let u32_max = u64::from(u32::MAX);
        if i16::try_from(noise).is_err()
            || !fits("battery_mv", u64::from(u16::MAX))
            || !["debug_flags", "queue_len", "tx_air_secs", "rx_air_secs"]
                .iter()
                .all(|k| fits(k, u32_max))
        {
            skipped += 1;
            continue;
        }
        let radio: Vec<&str> = s(&inp["radio"]).split(',').collect();
        let origin = s(&inp["origin"]);
        let st = StatusJson {
            status: s(&inp["status"]),
            epoch: u(&inp["epoch"]) as u32,
            origin: origin.as_bytes(),
            origin_id: s(&inp["origin_id"]).as_bytes(),
            freq: radio[0].parse().unwrap(),
            bw: radio[1].parse().unwrap(),
            sf: radio[2].parse().unwrap(),
            cr: radio[3].parse().unwrap(),
            model: s(&inp["model"]),
            firmware_version: s(&inp["firmware_version"]),
            battery_mv: u(&inp["battery_mv"]) as u16,
            uptime_secs: u(&inp["uptime_secs"]) as u32,
            debug_flags: u(&inp["debug_flags"]) as u32,
            queue_len: u(&inp["queue_len"]) as u32,
            noise_floor: noise as i16,
            tx_air_secs: u(&inp["tx_air_secs"]) as u32,
            rx_air_secs: u(&inp["rx_air_secs"]) as u32,
            recv_errors: u(&inp["recv_errors"]) as u32,
            packets_recv: u(&inp["packets_recv"]) as u32,
            packets_sent: u(&inp["packets_sent"]) as u32,
            repeat: inp["repeat"] == true,
        };
        let cap = u(&inp["cap"]) as usize;
        let mut out = vec![0u8; cap];
        let got = write_status_json(&mut out, &st);
        let raw = s(&c["expect"]["json"]);
        let exp = escape_origin(raw, origin);
        let full = i(&c["expect"]["ret"]) as usize + exp.len() - raw.len();
        if full >= cap {
            assert_eq!(got, Err(Truncated { needed: full }), "{id}");
        } else {
            let n = got.unwrap_or_else(|e| panic!("{id}: {e}"));
            let text = std::str::from_utf8(&out[..n]).unwrap();
            assert_eq!(text, exp, "{id}");
        }
        run += 1;
    }
    println!("status_json: {run} compared, {skipped} skipped (not producible by the role)");
    assert_eq!(skipped, STATUS_JSON_SKIPS, "status_json skips");
}

fn status_publish(id: &str, inp: &Value, exp: &Value) {
    let st = Setup {
        prv_pub: None,
        rtc_base: u(&inp["rtc_base"]) as u32,
        t_start: u(&inp["t_start_ms"]) as u32,
        noise: i(&inp["noise_floor"]) as i16,
        errs: u(&inp["recv_errors"]) as u32,
        wifi: false,
        mqtt: inp["mqtt_connected"] == true,
        creds: None,
        prefs: Some((
            s(&inp["name"]).into(),
            f(&inp["freq"]),
            f(&inp["bw"]),
            u(&inp["sf"]) as u8,
            u(&inp["cr"]) as u8,
            0,
            0,
        )),
    };
    let mut o = Obs::boot(&st);
    o.ms.set(u(&inp["now_ms"]) as u32);
    if s(&inp["status"]) != "online" {
        // The role only builds "online" (the network side owns "offline").
        return;
    }
    o.with(|r, sys| r.publish_status(sys));
    let got = o.published();
    let name = o.name();
    // The topics carry the role's own key (the oracle's is fixed): compare the shape only.
    let pt = o.role.packets_topic();
    assert!(
        pt.starts_with("meshcore/XXX/") && pt.ends_with("/packets"),
        "{id}"
    );
    let key = pt.split('/').nth(2).unwrap().to_string();
    let want_key = s(&exp["packets_topic"])
        .split('/')
        .nth(2)
        .unwrap()
        .to_string();
    let mut want = exp["published"].clone();
    for w in want.as_array_mut().unwrap() {
        let mut j = s(&w["json"]).replace(&want_key, &key);
        // FREQ: the role boots on the default preset instead of the saved one.
        if f(&inp["freq"]) > SX1262_MAX_MHZ as f32 {
            let at = j.find("\"radio\":\"").expect("radio") + 9;
            let end = at + j[at..].find('"').expect("closing quote");
            j.replace_range(at..end, "869.618,62.5,7,5");
        }
        w["json"] = Value::String(j);
    }
    check_published(id, &want, &got, &name, None);
}

// ---- creds.json ---------------------------------------------------------------------------------

#[test]
fn creds() {
    for c in cases("creds.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        let exp = &c["expect"];
        match s(&c["kind"]) {
            "creds_layout" => {
                assert_eq!(u(&exp["sizeof"]) as usize, CREDS_LEN, "{id}");
                // Each field marked in turn lands at the oracle's offset.
                let off = &exp["offsets"];
                let mut cr = ObserverCreds::BLANK;
                cr.wifi_ssid[0] = 1;
                cr.wifi_psk[0] = 2;
                cr.mqtt_host[0] = 3;
                cr.mqtt_port = 4;
                cr.mqtt_tls = 5;
                cr.mqtt_user[0] = 6;
                cr.mqtt_password[0] = 7;
                cr.mqtt_iata[0] = 8;
                cr.reserved = 9;
                cr.lat_e6 = 10;
                cr.lon_e6 = 11;
                let b = cr.to_bytes();
                for (k, v) in [
                    ("wifi_ssid", 1),
                    ("wifi_psk", 2),
                    ("mqtt_host", 3),
                    ("mqtt_port", 4),
                    ("mqtt_tls", 5),
                    ("mqtt_user", 6),
                    ("mqtt_password", 7),
                    ("mqtt_iata", 8),
                    ("reserved", 9),
                    ("lat_e6", 10),
                    ("lon_e6", 11),
                ] {
                    assert_eq!(b[u(&off[k]) as usize], v, "{id}: {k}");
                }
            }
            "creds_default" => {
                assert_eq!(
                    &ObserverCreds::defaults().to_bytes()[..],
                    unhex(s(&exp["image"])),
                    "{id}"
                );
            }
            "creds_image" => {
                let mut cr = ObserverCreds::BLANK;
                let put = |dst: &mut [u8], k: &str| {
                    let v = s(&inp[k]).as_bytes();
                    let n = v.len().min(dst.len() - 1);
                    dst[..n].copy_from_slice(&v[..n]);
                };
                put(&mut cr.wifi_ssid, "wifi_ssid");
                put(&mut cr.wifi_psk, "wifi_psk");
                put(&mut cr.mqtt_host, "mqtt_host");
                put(&mut cr.mqtt_user, "mqtt_user");
                put(&mut cr.mqtt_password, "mqtt_password");
                put(&mut cr.mqtt_iata, "mqtt_iata");
                cr.mqtt_port = u(&inp["mqtt_port"]) as u16;
                cr.mqtt_tls = u(&inp["mqtt_tls"]) as u8;
                cr.lat_e6 = i(&inp["lat_e6"]) as i32;
                cr.lon_e6 = i(&inp["lon_e6"]) as i32;
                assert_eq!(&cr.to_bytes()[..], unhex(s(&exp["image"])), "{id}");
            }
            "creds_load" => {
                // Through the role's boot.
                let st = Setup {
                    creds: inp["file"].as_str().map(unhex),
                    ..Setup::default()
                };
                let o = Obs::boot(&st);
                assert_eq!(
                    &o.role.creds().to_bytes()[..],
                    unhex(s(&exp["image"])),
                    "{id}"
                );
            }
            "creds_save" => {
                let img = unhex(s(&inp["image"]));
                let mut o = Obs::boot(&Setup {
                    creds: Some(img),
                    ..Setup::default()
                });
                block_on(
                    o.role
                        .save(embermesh::effects::SaveMask::UPLINK, &mut o.store),
                )
                .expect("save");
                assert_eq!(
                    o.store.get(CREDS_PATH).map(<[u8]>::to_vec),
                    exp["file"].as_str().map(unhex),
                    "{id}"
                );
                assert!(o.store.get(CA_PATH).is_none());
            }
            k => panic!("{id}: unknown kind {k}"),
        }
    }
}

// ---- rx.json, advert.json -----------------------------------------------------------------------

#[test]
fn rx() {
    for c in cases("rx.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        let exp = &c["expect"];
        let iata = s(&inp["iata"]);
        let creds = (!iata.is_empty()).then(|| {
            let mut cr = ObserverCreds::defaults();
            cr.mqtt_iata[..iata.len()].copy_from_slice(iata.as_bytes());
            cr.to_bytes().to_vec()
        });
        // The oracle's identity is the seed's; the role derives its own key from the same seed
        // only if given it, so the key is taken from the expected topic's owner: none is given,
        // so compare with the key substituted.
        let st = Setup {
            rtc_base: u(&inp["rtc_base"]) as u32,
            t_start: u(&inp["t_start_ms"]) as u32,
            creds,
            prefs: Some((s(&inp["name"]).into(), 869.618, 62.5, 7, 5, 0, 0)),
            ..Setup::default()
        };
        let mut o = Obs::boot(&st);
        let want_key = s(&exp["packets_topic"])
            .split('/')
            .nth(2)
            .unwrap()
            .to_string();
        let pt = o.role.packets_topic();
        let key = pt.split('/').nth(2).unwrap().to_string();
        assert_eq!(
            s(&exp["packets_topic"]).replace(&want_key, &key),
            pt.as_str(),
            "{id}"
        );
        assert_eq!(
            s(&exp["status_topic"]).replace(&want_key, &key),
            o.role.status_topic().as_str(),
            "{id}"
        );
        let first = u(&inp["first_rx_ms"]) as u32;
        for (k, (fr, want)) in inp["frames"]
            .as_array()
            .unwrap()
            .iter()
            .zip(exp["published"].as_array().unwrap())
            .enumerate()
        {
            o.ms.set(first + 1000 * k as u32);
            let snr = fr["snr"].as_f64().unwrap() as f32;
            let rssi = fr["rssi"].as_f64().unwrap() as f32;
            // As the oracle's radio: SNR through a quarter-dB int8, RSSI truncated.
            o.air.borrow_mut().rx.push_back((
                unhex(s(&fr["frame"])),
                (snr * 4.0) as i8,
                rssi as i16,
                fr["score"].as_f64().unwrap() as f32,
            ));
            o.step(b"");
            let got = o.published();
            let mut want = want.clone();
            for w in want.as_array_mut().unwrap() {
                w["json"] = Value::String(s(&w["json"]).replace(&want_key, &key));
            }
            let name = o.name();
            check_published(&format!("{id} frame {k}"), &want, &got, &name, None);
        }
    }
}

#[test]
fn advert() {
    for c in cases("advert.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        let exp = &c["expect"];
        let name = s(&inp["name"]);
        let mut cr = ObserverCreds::defaults();
        cr.mqtt_iata[..3].copy_from_slice(b"BUD");
        cr.lat_e6 = i(&inp["lat_e6"]) as i32;
        cr.lon_e6 = i(&inp["lon_e6"]) as i32;
        let st = Setup {
            prv_pub: Some(unhex(s(&inp["self_prv_pub"]))),
            rtc_base: u(&inp["rtc_base"]) as u32,
            t_start: u(&inp["t_start_ms"]) as u32,
            creds: Some(cr.to_bytes().to_vec()),
            prefs: Some((name.into(), 869.618, 62.5, 7, 5, 0, 0)),
            ..Setup::default()
        };
        let mut o = Obs::boot(&st);
        o.ms.set(u(&inp["now_ms"]) as u32);
        o.with(|r, sys| r.publish_self_advert(sys));
        let got = o.published();
        if name.is_empty() {
            // HARNESS: begin() alone leaves the name empty and the oracle advertises it; the
            // role names the node Observer-XXXXXXXX at boot, which is never advertised.
            assert!(o.name().starts_with("Observer-") && got.is_empty(), "{id}");
            continue;
        }
        if !embermesh::uplink::below_sign_ceiling(st.rtc_base, ORACLE_BUILD_EPOCH) {
            // CLOCK: a clock this far past the build is not trusted for signing.
            assert!(got.is_empty(), "{id}: advertised from an untrusted clock");
            continue;
        }
        assert_eq!(s(&exp["node_name"]), o.name(), "{id}");
        check_published(id, &exp["published"], &got, &o.name(), None);
    }
}

// ---- cli.json -----------------------------------------------------------------------------------

/// HELP: the role's banner lists the TLS mode 2, the CA commands and `help brokers`.
fn banner_fix(s: &str) -> String {
    s.replacen("=== ZephCore Observer ===", "=== EmberMesh Observer ===", 1)
        .replacen(
            "set mqtt.tls  <0|1>        TLS on/off (default 1)\r\n",
            "set mqtt.tls  <0|1|2>      TLS: 0 off, 1 on, 2 check the CA (default 1)\r\n\
             set mqtt.ca   <begin|clear> Paste the broker CA (PEM, ends at an empty line) or \
             clear it\r\n",
            1,
        )
        .replacen(
            "set mqtt.iata <code>       Location code (e.g. BUD BTS VIE SEA)\r\n",
            "set mqtt.iata <code>       Location code (e.g. BUD BTS VIE SEA)\r\n\
             help brokers               More brokers, WebSocket and token login\r\n",
            1,
        )
        .replacen(
            "get mqtt.iata              Location code\r\n",
            "get mqtt.iata              Location code\r\nget mqtt.ca                Broker CA size\r\n",
            1,
        )
}

/// SECRET: what the role's console echoes for a typed `line`: the value after
/// `set wifi.psk ` or `set mqtt.password ` as `*`.
fn masked_echo(line: &[u8]) -> Vec<u8> {
    let line = &line[..line.len().min(255)];
    let mut out = line.to_vec();
    for p in [&b"set wifi.psk "[..], b"set mqtt.password "] {
        if line.len() > p.len() && line.starts_with(p) {
            out[p.len()..].fill(b'*');
        }
    }
    out
}

/// Splits the console output of one line into its reply (`None` for the banner).
fn reply_of(line: &[u8], out: &[u8]) -> Option<Vec<u8>> {
    let echo = masked_echo(line);
    let rest = out.strip_prefix(&echo[..]).unwrap_or_else(|| {
        panic!(
            "echo of {:?} in {:?}",
            String::from_utf8_lossy(line),
            String::from_utf8_lossy(out)
        )
    });
    if rest == b"\r\n" {
        return Some(Vec::new());
    }
    if let Some(body) = rest
        .strip_prefix(b"\r\n  -> ")
        .and_then(|r| r.strip_suffix(b"\r\n\r\n"))
    {
        return Some(body.to_vec());
    }
    assert!(
        rest.starts_with(b"\r\n=== EmberMesh Observer ==="),
        "{rest:?}"
    );
    None
}

/// The highest frequency of the observer board's SX1262 (`FREQ`).
const SX1262_MAX_MHZ: f64 = 960.0;

/// `WIFI`: ZephCore 1.19.2's reply when it refuses a WiFi name or password `line` sets
/// (docs/differences.md). The vectors are 1.19.1's, which cut the value to the field.
fn refused_wifi(line: &str) -> Option<&'static str> {
    if let Some(v) = line.strip_prefix("set wifi.ssid ") {
        return (v.len() > 32).then_some("ERR SSID must be 1-32 characters");
    }
    let v = line.strip_prefix("set wifi.psk ")?;
    (!matches!(v.len(), 0 | 8..=63)).then_some("ERR password must be 8-63 characters")
}

/// `WIFI`: the `set wifi.*` steps of `cli.json` the replay expects the role to refuse.
const WIFI_CLI_REFUSALS: usize = 3;

/// `FREQ`: the `set freq` steps and saved presets the replay expects the role to refuse.
const FREQ_CLI_REFUSALS: usize = 2;

/// Parses `freq=%.9g bw=%.9g sf=%u cr=%u tx=%d mts=%u` and compares it with the role's prefs.
/// `held` is the frequency the role keeps while the oracle holds one it refused (`FREQ`).
fn check_prefs(id: &str, want: &str, p: &NodePrefs, held: Option<f32>) {
    let kv: Vec<(&str, &str)> = want
        .split(' ')
        .map(|t| t.split_once('=').expect("key=value"))
        .collect();
    for (k, v) in kv {
        match k {
            "freq" => {
                let want = held.unwrap_or_else(|| v.parse().unwrap());
                assert_eq!(want, p.freq, "{id}: freq");
            }
            "bw" => assert_eq!(v.parse::<f32>().unwrap(), p.bw, "{id}: bw"),
            "sf" => assert_eq!(v.parse::<u8>().unwrap(), p.sf, "{id}: sf"),
            "cr" => assert_eq!(v.parse::<u8>().unwrap(), p.cr, "{id}: cr"),
            "tx" => assert_eq!(v.parse::<i8>().unwrap(), p.tx_power_dbm, "{id}: tx"),
            "mts" => assert_eq!(v.parse::<u8>().unwrap(), p.meshtimesync, "{id}: mts"),
            _ => panic!("{id}: prefs key {k}"),
        }
    }
}

#[test]
fn cli() {
    let mut freq_refused = 0;
    let mut wifi_refused = 0;
    for c in cases("cli.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        let exp = &c["expect"];
        let mut st = Setup::from_input(inp);
        st.mqtt = inp["mqtt_connected"] == true;
        let mut o = Obs::boot(&st);
        let init = &exp["initial"];
        let default_name = s(&init["default_name"]).to_string();
        assert_eq!(
            s(&init["pubkey_hex"]),
            std::str::from_utf8(o.role.packets_topic().split('/').nth(2).unwrap().as_bytes())
                .unwrap(),
            "{id}"
        );
        // HARNESS: an unnamed oracle node; the role is named at boot.
        let mut unnamed = s(&init["name"]).is_empty();
        if unnamed {
            assert_eq!(o.name(), default_name, "{id}");
        } else {
            assert_eq!(o.name(), s(&init["name"]), "{id}");
        }
        assert_eq!(
            s(&init["packets_topic"]),
            o.role.packets_topic().as_str(),
            "{id}"
        );
        assert_eq!(
            s(&init["status_topic"]),
            o.role.status_topic().as_str(),
            "{id}"
        );
        assert_eq!(
            unhex(s(&init["creds"])),
            &o.role.creds().to_bytes()[..],
            "{id}"
        );
        let mut tls2 = false;
        let mut timer_at = st.t_start.wrapping_add(STATUS_PERIOD_MS);
        let mut iata_bad = false;
        let mut held_freq = None;
        // `WIFI`: whether the role still holds another name or password than the oracle.
        let (mut held_ssid, mut held_psk) = (false, false);
        let mut counters = [0u64; 5];
        for (k, (step, want)) in inp["steps"]
            .as_array()
            .unwrap()
            .iter()
            .zip(exp["results"].as_array().unwrap())
            .enumerate()
        {
            let sid = format!("{id} step {k} {step}");
            // TIMER: whether the role's status timer fires in this step (only steps that run
            // the role's event handler can fire it, at most once each).
            let mut timer_status = 0;
            if step.get("cli").is_some() || step.get("rx").is_some() {
                let now = o.ms.get();
                if now.wrapping_sub(timer_at) as i32 >= 0 {
                    timer_at = timer_at.wrapping_add(STATUS_PERIOD_MS);
                    if now.wrapping_sub(timer_at) as i32 >= 0 {
                        timer_at = now.wrapping_add(STATUS_PERIOD_MS);
                    }
                    timer_status = usize::from(o.net.borrow().link.mqtt_connected);
                }
            }
            let configs_before = o.net.borrow().configs.len();
            let modem_before = o.radio.modem_sets;
            let mut saves = embermesh::effects::SaveMask::NONE;
            let mut compare_counts = true;
            let freq_before = o.role.prefs().freq;
            if let Some(line) = step.get("cli") {
                let line = s(line);
                let creds_before = o.role.creds().to_bytes().to_vec();
                let (out, sv) = o.step(format!("{line}\r").as_bytes());
                saves = sv;
                let mut reply = reply_of(line.as_bytes(), &out);
                let want_reply = s(&want["reply"]);
                let want_banner = want["banner"] == true;
                if line.contains("mqtt.ca") {
                    // CA: new commands; a begun paste is ended with an empty line.
                    if line == "set mqtt.ca begin" {
                        o.step(b"\r");
                    }
                    compare_counts = false;
                } else if line == "reboot" || line == "erase" {
                    // HARNESS: main() handles these before handleCLI.
                    let r = String::from_utf8(reply.unwrap()).unwrap();
                    assert!(r.contains("rebooting"), "{sid}: {r}");
                } else if line.is_empty() {
                    // HARNESS: the console never dispatches an empty line.
                    assert_eq!(reply, Some(Vec::new()), "{sid}");
                    assert!(want_banner, "{sid}");
                } else if want_banner {
                    assert_eq!(reply, None, "{sid}");
                } else if let Some(v) = line.strip_prefix("set mqtt.iata ")
                    && !v.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    // IATA: refused; the oracle's state differs until the next valid code.
                    let r = String::from_utf8(reply.unwrap()).unwrap();
                    assert_eq!(r, "ERR iata must be letters and digits", "{sid}");
                    iata_bad = true;
                    compare_counts = false;
                } else if let Some(refusal) = refused_wifi(line) {
                    // WIFI: refused; nothing is saved or reconnected.
                    let r = String::from_utf8(reply.unwrap()).unwrap();
                    assert_eq!(r, refusal, "{sid}");
                    assert_eq!(&o.role.creds().to_bytes()[..], creds_before, "{sid}");
                    assert!(saves == embermesh::effects::SaveMask::NONE, "{sid}");
                    assert_eq!(o.net.borrow().configs.len(), configs_before, "{sid}");
                    held_ssid |= line.starts_with("set wifi.ssid ");
                    held_psk |= line.starts_with("set wifi.psk ");
                    wifi_refused += 1;
                    compare_counts = false;
                } else if let Some(mhz) = refused_freq(want_reply) {
                    // FREQ.
                    let r = String::from_utf8(reply.unwrap()).unwrap();
                    assert_eq!(r, "ERR freq must be 300-960 MHz", "{sid}: {mhz}");
                    held_freq = Some(freq_before);
                    freq_refused += 1;
                    compare_counts = false;
                } else if iata_bad && line == "get mqtt.iata" {
                    // IATA.
                } else {
                    let mut want_reply = want_reply.to_string();
                    if line.starts_with("set mqtt.tls") {
                        tls2 = line == "set mqtt.tls 2";
                        if tls2 {
                            // TLS2.
                            want_reply = want_reply.replace("mqtt.tls=1", "mqtt.tls=2");
                        }
                    }
                    if line == "get mqtt.tls" && tls2 {
                        want_reply = "2".into();
                    }
                    held_ssid &= !line.starts_with("set wifi.ssid ");
                    held_psk &= !line.starts_with("set wifi.psk ");
                    if line == "get wifi.ssid" && held_ssid {
                        let kept = embermesh::prefs::cstr_bytes(&o.role.creds().wifi_ssid);
                        want_reply = String::from_utf8_lossy(kept).into_owned();
                    }
                    if unnamed && let Some(r) = reply.as_mut() {
                        let t = String::from_utf8_lossy(r).replace(&default_name, "");
                        *r = t.into_bytes();
                    }
                    assert_eq!(
                        String::from_utf8_lossy(&reply.unwrap()),
                        want_reply,
                        "{sid}"
                    );
                }
                if want_reply.starts_with("freq=") && refused_freq(want_reply).is_none() {
                    held_freq = None;
                }
                if line.starts_with("set name ") {
                    unnamed = false;
                }
                if line.starts_with("set mqtt.iata ")
                    && line[14..].bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    iata_bad = false;
                }
            } else if let Some(t) = step.get("now_ms") {
                o.ms.set(u(t) as u32);
            } else if let Some(b) = step.get("wifi") {
                o.net.borrow_mut().link.wifi_ready = b == true;
            } else if let Some(b) = step.get("mqtt") {
                o.net.borrow_mut().link.mqtt_connected = b == true;
            } else if let Some(fr) = step.get("rx") {
                let snr = f(&step["snr"]);
                o.air.borrow_mut().rx.push_back((
                    unhex(s(fr)),
                    (snr * 4.0) as i8,
                    f(&step["rssi"]) as i16,
                    f(&step["score"]),
                ));
                o.step(b"");
            } else if step.get("publish_status").is_some() {
                o.with(|r, sys| r.publish_status(sys));
            } else if step.get("publish_self_advert").is_some() {
                o.with(|r, sys| r.publish_self_advert(sys));
            } else if step.get("time_sync_tick").is_some() {
                o.with(|r, sys| r.time_sync_tick(sys));
            } else {
                panic!("{sid}: unknown step");
            }
            // Counters: compared as "did it happen" per step.
            let ctr = &want["counters"];
            let now = [
                u(&ctr["prefs_saves"]),
                u(&ctr["creds_saves"]),
                u(&ctr["wifi_reconnects"]),
                u(&ctr["mqtt_reconnects"]),
                u(&ctr["radio_reconfigures"]),
            ];
            let delta: Vec<u64> = now.iter().zip(counters).map(|(a, b)| a - b).collect();
            counters = now;
            if compare_counts {
                use embermesh::effects::SaveMask as M;
                let net = o.net.borrow();
                let new = &net.configs[configs_before..];
                let wifi = new.iter().filter(|(_, r)| *r == Reconnect::Wifi).count() as u64;
                let mqtt = new.iter().filter(|(_, r)| *r == Reconnect::Mqtt).count() as u64;
                assert_eq!(delta[0] > 0, saves.contains(M::PREFS), "{sid}: prefs save");
                assert_eq!(delta[1] > 0, saves.contains(M::UPLINK), "{sid}: creds save");
                assert_eq!(delta[2], wifi, "{sid}: wifi reconnects");
                assert_eq!(delta[3], mqtt, "{sid}: mqtt reconnects");
                assert_eq!(
                    delta[4],
                    u64::from(o.radio.modem_sets - modem_before),
                    "{sid}: radio reconfigures"
                );
            }
            check_prefs(&sid, s(&want["prefs"]), o.role.prefs(), held_freq);
            let mut name = o.name();
            if unnamed {
                name = name.replace(&default_name, "");
            }
            assert_eq!(s(&want["name"]), name, "{sid}");
            if let Some(t) = want.get("packets_topic")
                && !iata_bad
            {
                assert_eq!(s(t), o.role.packets_topic().as_str(), "{sid}");
                assert_eq!(
                    s(&want["status_topic"]),
                    o.role.status_topic().as_str(),
                    "{sid}"
                );
            }
            if let Some(cr) = want.get("creds")
                && !iata_bad
            {
                // WIFI: a refused value writes no file, so a node may have none yet.
                let mut file = o.store.get(CREDS_PATH).map_or_else(
                    || {
                        assert!(held_ssid || held_psk, "{sid}: creds file");
                        o.role.creds().to_bytes().to_vec()
                    },
                    |f| f.to_vec(),
                );
                if tls2 {
                    file[258] = 1; // TLS2
                }
                if held_ssid {
                    file[..64].copy_from_slice(&unhex(s(cr))[..64]); // WIFI
                }
                if held_psk {
                    file[64..128].copy_from_slice(&unhex(s(cr))[64..128]); // WIFI
                }
                assert_eq!(unhex(s(cr)), file, "{sid}: creds file");
            }
            let mut got = o.published();
            for _ in 0..timer_status {
                // TIMER: the oracle runs no timers; drop the one status the role's timer sent.
                let at = got.iter().rposition(|(topic, _)| *topic == 0);
                let at = at.unwrap_or_else(|| panic!("{sid}: the status timer sent nothing"));
                got.remove(at);
            }
            let empty = Value::Array(Vec::new());
            let want_pub = want.get("published").unwrap_or(&empty);
            let unnamed_def = unnamed.then_some(default_name.as_str());
            if unnamed && step.get("publish_self_advert").is_some() {
                // HARNESS: the oracle advertises its empty name; the role's generated
                // `Observer-XXXXXXXX` is never advertised.
                assert!(got.is_empty(), "{sid}");
                continue;
            }
            check_published(&sid, want_pub, &got, &o.name(), unnamed_def);
        }
    }
    assert_eq!(freq_refused, FREQ_CLI_REFUSALS, "FREQ refusals");
    assert_eq!(wifi_refused, WIFI_CLI_REFUSALS, "WIFI refusals");
}

// ---- console.json -------------------------------------------------------------------------------

#[test]
fn console() {
    for c in cases("console.json") {
        let id = s(&c["id"]);
        let inp = &c["input"];
        let exp = &c["expect"];
        let mut st = Setup::from_input(inp);
        st.wifi = inp["wifi_connected"] == true;
        st.mqtt = inp["mqtt_connected"] == true;
        let mut o = Obs::boot(&st);
        match s(&c["kind"]) {
            "banner" => {
                let (out, _) = o.step(b"help\r");
                let banner = &out[4..out.len() - 2];
                // TITLE.
                // TITLE, HELP.
                let want = banner_fix(&String::from_utf8(unhex(s(&exp["bytes"]))).unwrap());
                assert_eq!(String::from_utf8_lossy(banner), want, "{id}");
            }
            "console" => {
                for (k, (chunk, want)) in inp["chunks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(exp["output"].as_array().unwrap())
                    .enumerate()
                {
                    let typed = unhex(s(chunk));
                    let (out, _) = o.step(&typed);
                    let mut want = banner_fix(&String::from_utf8_lossy(&unhex(s(want))));
                    // SECRET: a typed password echoes as `*`.
                    let line = typed.split(|&b| b == b'\r').next().unwrap_or_default();
                    let echo = masked_echo(line);
                    if echo != line {
                        want = want.replacen(
                            &*String::from_utf8_lossy(line),
                            &String::from_utf8_lossy(&echo),
                            1,
                        );
                    }
                    // WIFI: a password too short or long is refused.
                    if let Some(refusal) = core::str::from_utf8(line).ok().and_then(refused_wifi) {
                        want = want.replacen("wifi.psk=*** (saved, reconnecting)", refusal, 1);
                    }
                    assert_eq!(String::from_utf8_lossy(&out), want, "{id} chunk {k}");
                }
            }
            k => panic!("{id}: unknown kind {k}"),
        }
    }
}
