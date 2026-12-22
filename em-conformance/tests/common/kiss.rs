//! KISS session replay: one `kiss_session` vector input into the Rust `KissModem`, and the
//! comparison of its events with both oracles' recorded events.
//!
//! The Rust side mirrors the oracle's scripted environment (`oracle/src/kiss_harness.cpp`,
//! `script_radio.hpp`): millisecond clock, `ScriptRadio`, host serial with constant
//! `availableForWrite()`, board name `mcx-oracle`, callbacks that log. One `service()` per ms.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use embermesh::effects::ModemConfig;
use embermesh::link::Console;
use embermesh::prefs::{BuildDefaults, NodePrefs, RadioBandwidths};
use embermesh::radio_ctl::RadioCtl;
use embermesh::roles::kiss::{KissIo, KissModem};
use embermesh::testkit::FakeBoard;
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::identity::LocalIdentity;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::Rng;
use serde_json::{Value, json};

pub fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

pub fn unhex(v: &Value) -> Vec<u8> {
    let s = v.as_str().expect("hex string");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex digit"))
        .collect()
}

type Log = Rc<RefCell<Vec<Value>>>;

struct Host {
    input: VecDeque<u8>,
    out: Vec<u8>,
    room: usize,
}

impl Console for Host {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        for slot in buf.iter_mut() {
            let Some(b) = self.input.pop_front() else {
                break;
            };
            *slot = b;
            n += 1;
        }
        n
    }
    fn write(&mut self, data: &[u8]) {
        assert!(data.len() <= self.room, "wrote more than write_room");
        self.out.extend_from_slice(data);
    }
    fn write_room(&self) -> usize {
        self.room
    }
}

struct SeqRng {
    bytes: Vec<u8>,
    pos: usize,
}
impl Rng for SeqRng {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for d in dest {
            *d = self.bytes.get(self.pos).copied().unwrap_or(0);
            self.pos += 1;
        }
    }
}

struct ScriptRadio {
    now: Rc<Cell<u32>>,
    log: Log,
    air_base: u32,
    air_per_byte: u32,
    busy: bool,
    refuse: i64,
    fail_next: i64,
    tx_active: bool,
    tx_latched: bool,
    tx_failing: bool,
    tx_end: u32,
}

impl ScriptRadio {
    fn event(&self, ev: &str, bytes: &[u8]) {
        self.log
            .borrow_mut()
            .push(json!({"bytes": hex(bytes), "ev": ev, "t": self.now.get()}));
    }
    fn isr(&mut self) {
        if self.tx_active && (self.now.get().wrapping_sub(self.tx_end) as i32) >= 0 {
            self.tx_active = false;
            if !self.tx_failing {
                self.tx_latched = true;
            }
        }
    }
}

impl Radio for ScriptRadio {
    fn recv_raw(&mut self, _buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        None
    }
    fn est_airtime_ms(&self, len: usize) -> u32 {
        self.air_base + self.air_per_byte * len as u32
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        0.0
    }
    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        if self.refuse > 0 {
            self.refuse -= 1;
            self.event("tx_refused", frame);
            return Err(TxStartError::Busy);
        }
        self.event("tx", frame);
        self.tx_active = true;
        self.tx_latched = false;
        self.tx_failing = self.fail_next > 0;
        if self.fail_next > 0 {
            self.fail_next -= 1;
        }
        self.tx_end = self.now.get() + self.est_airtime_ms(frame.len());
        Ok(())
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        if self.tx_latched {
            self.tx_latched = false;
            return Some(TxOutcome::Sent { airtime_ms: 0 });
        }
        None
    }
    fn is_tx_active(&self) -> bool {
        self.tx_active
    }
    fn on_send_finished(&mut self) {
        self.tx_active = false;
        self.tx_latched = false;
    }
    fn is_in_recv_mode(&self) -> bool {
        !self.tx_active
    }
    fn is_receiving(&mut self) -> bool {
        self.busy
    }
    fn stats(&self) -> RadioStats {
        RadioStats {
            recv: 0x0102_0304,
            sent: 0x0506_0708,
            recv_errors: 0x090A_0B0C,
        }
    }
}

/// The oracle's callbacks: they log. `rssi` is the radio service's last sample; the
/// oracle's callback reads -97.5, so `Some(-97)` is what the truncating cast gives.
struct ScriptCtl {
    now: Rc<Cell<u32>>,
    log: Log,
    rssi: Option<i16>,
}

impl RadioCtl for ScriptCtl {
    fn set_modem(&mut self, cfg: ModemConfig) {
        self.log.borrow_mut().push(json!({
            "bw_bits": cfg.bw_khz.to_bits(), "cr": cfg.cr, "ev": "set_radio",
            "freq_bits": cfg.freq_mhz.to_bits(), "sf": cfg.sf, "t": self.now.get(),
        }));
    }
    fn set_tx_power(&mut self, dbm: i8) {
        self.log
            .borrow_mut()
            .push(json!({"dbm": dbm, "ev": "set_tx_power", "t": self.now.get()}));
    }
    fn modem(&self) -> Option<(ModemConfig, i8)> {
        None
    }
    fn current_rssi(&mut self) -> Option<i16> {
        self.rssi
    }
}

/// Replay options.
#[derive(Clone, Copy)]
pub struct Opts {
    /// The radio service's last RSSI sample (`None`: no sample yet).
    pub rssi: Option<i16>,
}

impl Default for Opts {
    fn default() -> Self {
        Self { rssi: Some(-97) }
    }
}

/// Replays one `kiss_session` input and returns the events, in the oracle's format.
pub fn replay(input: &Value, opts: Opts) -> Vec<Value> {
    let now = Rc::new(Cell::new(0u32));
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let u = |k: &str| input[k].as_u64().unwrap_or_else(|| panic!("{k}"));
    let mut radio = ScriptRadio {
        now: now.clone(),
        log: log.clone(),
        air_base: u("airtime_base_ms") as u32,
        air_per_byte: u("airtime_per_byte_ms") as u32,
        busy: false,
        refuse: 0,
        fail_next: 0,
        tx_active: false,
        tx_latched: false,
        tx_failing: false,
        tx_end: 0,
    };
    let mut ctl = ScriptCtl {
        now: now.clone(),
        log: log.clone(),
        rssi: opts.rssi,
    };
    let mut host = Host {
        input: VecDeque::new(),
        out: Vec::new(),
        room: u("write_cap") as usize,
    };
    let mut board = FakeBoard {
        manufacturer: "mcx-oracle",
        battery_mv: Some(u("battery_mv") as u16),
        temperature_c: input["mcu_temp_c"].as_f64().map(|t| t as f32),
        ..FakeBoard::default()
    };
    let mut rng = SeqRng {
        bytes: unhex(&input["rng"]),
        pos: 0,
    };
    let mut prv = unhex(&input["self_prv"]);
    prv.extend(unhex(&input["self_pub"]));
    let id = LocalIdentity::import(&prv).expect("self identity");
    let mut prefs = NodePrefs::new(&BuildDefaults::default());
    let mut modem = KissModem::new();
    modem.init_defaults(500.0, RadioBandwidths::Sx126x);

    let flush = |host: &mut Host, t: u32| {
        if !host.out.is_empty() {
            let bytes = core::mem::take(&mut host.out);
            log.borrow_mut()
                .push(json!({"bytes": hex(&bytes), "ev": "serial", "t": t}));
        }
    };
    let events = input["events"].as_array().expect("events");
    for t in 0..=u("t_end") as u32 {
        now.set(t);
        radio.isr();
        for e in events.iter().filter(|e| e["t"] == t) {
            match e["ev"].as_str().expect("ev") {
                "in" => host.input.extend(unhex(&e["bytes"])),
                "rx" => {
                    let snr = e["snr"].as_i64().unwrap() as i8;
                    let rssi = e["rssi"].as_i64().unwrap() as i8;
                    let pkt = unhex(&e["bytes"]);
                    let mut io = KissIo {
                        radio: &mut radio,
                        host: &mut host,
                        ctl: &mut ctl,
                        board: &mut board,
                        rng: &mut rng,
                        id: &id,
                        prefs: &mut prefs,
                        now_ms: t,
                    };
                    modem.on_packet_received(snr, rssi, &pkt, &mut io);
                    flush(&mut host, t);
                }
                "busy" => radio.busy = e["value"].as_i64().unwrap() != 0,
                "refuse" => radio.refuse = e["value"].as_i64().unwrap(),
                "fail_next" => radio.fail_next = e["value"].as_i64().unwrap(),
                "write_cap" => host.room = e["value"].as_u64().unwrap() as usize,
                other => panic!("unknown event {other}"),
            }
        }
        {
            let mut io = KissIo {
                radio: &mut radio,
                host: &mut host,
                ctl: &mut ctl,
                board: &mut board,
                rng: &mut rng,
                id: &id,
                prefs: &mut prefs,
                now_ms: t,
            };
            modem.service(&mut io);
        }
        if modem.take_reboot() {
            log.borrow_mut().push(json!({"ev": "reboot", "t": t}));
        }
        flush(&mut host, t);
    }
    log.take()
}

// ---- vectors -----------------------------------------------------------------------------------

/// One session with each oracle's recorded events (`None`: that oracle has no result).
pub struct Session {
    pub id: String,
    pub input: Value,
    pub up: Option<Vec<Value>>,
    pub zc: Option<Vec<Value>>,
    pub both: bool,
}

/// Loads every `kiss_session` case of a vector file; `@upstream` / `@zephcore` pairs are joined.
pub fn load(file: &str) -> Vec<Session> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors")
        .join(file);
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&p).expect("vector file"))
        .expect("valid JSON");
    let mut out: Vec<Session> = Vec::new();
    for c in doc["cases"].as_array().expect("cases") {
        if c["kind"] != "kiss_session" {
            continue;
        }
        let id = c["id"].as_str().unwrap();
        let base = id.split('@').next().unwrap().to_string();
        let ev = c["expect"]["out"].as_array().unwrap().clone();
        let oracle = c["oracle"].as_str().unwrap();
        let pair = (oracle == "zephcore" || oracle == "upstream")
            .then(|| out.iter_mut().find(|s| s.id == base))
            .flatten();
        if let Some(s) = pair {
            if oracle == "zephcore" {
                s.zc = Some(ev);
            } else {
                s.up = Some(ev);
            }
            continue;
        }
        out.push(Session {
            id: base,
            input: c["input"].clone(),
            up: (oracle == "both" || oracle == "upstream").then(|| ev.clone()),
            zc: (oracle == "both" || oracle == "zephcore").then_some(ev),
            both: oracle == "both",
        });
    }
    out
}

/// Events grouped by millisecond, without the `t` field.
pub fn by_ms(ev: &[Value]) -> BTreeMap<u64, Vec<Value>> {
    let mut m: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    for e in ev {
        let mut e = e.clone();
        let t = e["t"].as_u64().unwrap();
        e.as_object_mut().unwrap().remove("t");
        m.entry(t).or_default().push(e);
    }
    m
}

/// One millisecond where the Rust events differ from an oracle's.
pub struct Diff {
    pub case: String,
    /// `"zephcore"` or `"upstream"` (a `both` session is reported for each).
    pub oracle: &'static str,
    pub t: u64,
    pub expect: Vec<Value>,
    pub rust: Vec<Value>,
}

/// Compares `rust` with one oracle's events, millisecond by millisecond.
pub fn diff_against(case: &str, oracle: &'static str, want: &[Value], rust: &[Value]) -> Vec<Diff> {
    let (w, r) = (by_ms(want), by_ms(rust));
    let mut ts: Vec<u64> = w.keys().chain(r.keys()).copied().collect();
    ts.sort_unstable();
    ts.dedup();
    ts.into_iter()
        .filter(|t| w.get(t) != r.get(t))
        .map(|t| Diff {
            case: case.into(),
            oracle,
            t,
            expect: w.get(&t).cloned().unwrap_or_default(),
            rust: r.get(&t).cloned().unwrap_or_default(),
        })
        .collect()
}

/// All differences of a replay against every oracle result the session has.
pub fn diffs(s: &Session, rust: &[Value]) -> Vec<Diff> {
    let mut v = Vec::new();
    if let Some(z) = &s.zc {
        v.extend(diff_against(&s.id, "zephcore", z, rust));
    }
    if let Some(u) = &s.up {
        v.extend(diff_against(&s.id, "upstream", u, rust));
    }
    v
}

/// The serial bytes of a millisecond's events.
pub fn serial_bytes(evs: &[Value]) -> Vec<u8> {
    evs.iter()
        .filter(|e| e["ev"] == "serial")
        .flat_map(|e| unhex(&e["bytes"]))
        .collect()
}

/// Host KISS frames in a session input, by millisecond: `(t, type, data)`.
pub fn host_frames(input: &Value) -> Vec<(u64, u8, Vec<u8>)> {
    let mut v = Vec::new();
    for e in input["events"].as_array().unwrap() {
        if e["ev"] == "in" {
            let mut d = meshcore::kiss::KissDecoder::new();
            for b in unhex(&e["bytes"]) {
                if let Some(f) = d.push(b) {
                    v.push((e["t"].as_u64().unwrap(), f.type_byte, f.data.to_vec()));
                }
            }
        }
    }
    v
}

/// The session's identity.
pub fn self_identity(input: &Value) -> LocalIdentity {
    let mut prv = unhex(&input["self_prv"]);
    prv.extend(unhex(&input["self_pub"]));
    LocalIdentity::import(&prv).expect("identity")
}
