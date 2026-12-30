//! Companion protocol transcripts. Replays every session of `vectors/companion.json` (recorded
//! from ZephCore's real `CompanionMesh` through `oracle/src/companion_harness.cpp`) into
//! `embermesh::roles::companion::CompanionRole<_, 358, 40>` and compares, for every step, the
//! frames written to the app byte for byte, the reboot / factory-reset effects, and the frames
//! started on the radio (as a multiset per step, with ZephCore's RNG bytes masked: see `canon`).
//! Differences are accepted only through `ALLOW`, whose checks re-prove each reason from the data.
//!
//! Fixture (mirrors the oracle; see vectors/README.md, companion.json): identity stored before
//! boot, a prefs.json of the role defaults (nRF52 build) with the flood resend off (the oracle
//! has none) and, for a session with `vcontact: false`, the v-contact off (the oracle forces
//! `v_contact_enabled` the same way), build epoch 1795478400, XIAO nRF52840 (`BootCfg.manufacturer` = the
//! ZephCore board name), version `1.18.2-zephcore`, build date `2026 Nov 24`, battery 3987 mV,
//! MCU 23.5 C, RTC = `rtc_base` + ms / 1000 (settable), airtime `base + per_byte * len` ms, one
//! `on_event` per scripted millisecond. The radio RNG is not the oracle's (Rust and C++ draw
//! different amounts for the same jitter), so radio timing within a step window is not compared.
//!
//! Run: `cargo test -p em-conformance --test p3_companion -- --nocapture`

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use embermesh::cli::CliCaps;
use embermesh::datastore::{CompanionStore, ContactRecord};
use embermesh::link::{CompanionLink, Frame, LinkBusy, LinkEvent, NullConsole};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::role::{BootCfg, MeshEvent, Role, Step, Sys, perform};
use embermesh::roles::companion::CompanionRole;
use embermesh::roles::companion::vcontact::VContact;
use embermesh::storage::ram::{RamStorage, block_on};
use embermesh::testkit::{FakeBoard, RecordingRadioCtl, XorShiftRng};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::dispatcher::Env;
use meshcore::identity::LocalIdentity;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};
use meshcore::rng::{CryptoRng, Rng};
use meshcore::time::{ClockError, MillisClock, RtcClock, TimeSource};
use serde_json::Value;

type Store = RamStorage<12, 65536>;
/// The oracle's 250 contacts and the 8 transient slots. The firmware's own number is larger
/// (docs/differences.md, Taken from ZephCore 1.19.2).
type Comp = CompanionRole<HostRadio, 258, 40>;

// ---- doubles mirroring the oracle -------------------------------------------------------------

struct Ms(Rc<Cell<u32>>);
impl MillisClock for Ms {
    fn millis(&self) -> u32 {
        self.0.get()
    }
}

/// `McxRtc`: base + ms / 1000; setting moves the base.
struct HostRtc {
    base: u32,
    ms: Rc<Cell<u32>>,
}
impl RtcClock for HostRtc {
    fn now(&self) -> u32 {
        self.base.wrapping_add(self.ms.get() / 1000)
    }
    fn set(&mut self, t: u32, _src: TimeSource) -> Result<(), ClockError> {
        self.base = t.wrapping_sub(self.ms.get() / 1000);
        Ok(())
    }
}

#[derive(Default)]
struct RadioState {
    now: u32,
    air_base: u32,
    air_per_byte: u32,
    rx: VecDeque<(Vec<u8>, RxMeta)>,
    tx: Vec<Vec<u8>>,
    tx_active: bool,
    tx_end: u32,
    tx_airtime: u32,
    last_snr: f32,
    last_rssi: f32,
}

/// `ScriptRadio`: airtime `base + per_byte * len`; a transmit ends `airtime` ms after it starts.
struct HostRadio(Rc<RefCell<RadioState>>);
impl Radio for HostRadio {
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let mut s = self.0.borrow_mut();
        let (f, m) = s.rx.pop_front()?;
        buf[..f.len()].copy_from_slice(&f);
        s.last_snr = f32::from(m.snr_q4) / 4.0;
        s.last_rssi = f32::from(m.rssi_dbm);
        Some(m)
    }
    fn est_airtime_ms(&self, len: usize) -> u32 {
        let s = self.0.borrow();
        s.air_base + s.air_per_byte * len as u32
    }
    fn packet_score(&self, _snr: f32, _len: usize) -> f32 {
        1.0
    }
    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        let mut s = self.0.borrow_mut();
        if s.tx_active {
            return Err(TxStartError::Busy);
        }
        let air = s.air_base + s.air_per_byte * frame.len() as u32;
        s.tx.push(frame.to_vec());
        s.tx_active = true;
        s.tx_end = s.now + air;
        s.tx_airtime = air;
        Ok(())
    }
    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        let mut s = self.0.borrow_mut();
        if s.tx_active && s.now >= s.tx_end {
            s.tx_active = false;
            return Some(TxOutcome::Sent {
                airtime_ms: s.tx_airtime,
            });
        }
        None
    }
    fn is_tx_active(&self) -> bool {
        self.0.borrow().tx_active
    }
    fn on_send_finished(&mut self) {
        self.0.borrow_mut().tx_active = false;
    }
    fn is_in_recv_mode(&self) -> bool {
        !self.0.borrow().tx_active
    }
    fn is_receiving(&mut self) -> bool {
        false
    }
    fn last_rssi(&self) -> f32 {
        self.0.borrow().last_rssi
    }
    fn last_snr(&self) -> f32 {
        self.0.borrow().last_snr
    }
    fn stats(&self) -> RadioStats {
        RadioStats::default()
    }
}

/// An unbounded link (the oracle's serial accepts every frame).
#[derive(Default)]
struct VecLink {
    connected: bool,
    rx: VecDeque<Frame>,
    tx: Vec<Vec<u8>>,
    events: VecDeque<LinkEvent>,
}
impl CompanionLink for VecLink {
    fn is_connected(&self) -> bool {
        self.connected
    }
    fn is_write_busy(&self) -> bool {
        !self.connected
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if !self.connected {
            return Err(LinkBusy);
        }
        self.tx.push(frame.to_vec());
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Frame> {
        self.rx.pop_front()
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.events.pop_front()
    }
}

struct IdRng(XorShiftRng);
impl Rng for IdRng {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for IdRng {}

fn cfg() -> BootCfg {
    BootCfg {
        firmware_version: "1.18.2-zephcore",
        build_date: "2026 Nov 24",
        manufacturer: "XIAO nRF52840",
        build: BuildDefaults::default(),
        cli_caps: CliCaps::repeater(),
        // The oracle's `FIRMWARE_BUILD_EPOCH` (the v-contact's valid-clock threshold).
        build_epoch: 1_795_478_400,
        // The oracle models a board with /ext: 100 adv_blobs slots.
        adv_blob_slots: 100,
    }
}

// ---- replay -----------------------------------------------------------------------------------

/// Per step: (app frames, radio frames).
type Buckets = Vec<(Vec<Vec<u8>>, Vec<Vec<u8>>)>;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Per step: the effects the role reported, in the oracle's names.
type Fx = Vec<Vec<&'static str>>;

fn replay(c: &Value) -> (Buckets, Fx) {
    let i = &c["input"];
    let u = |k: &str| i[k].as_u64().unwrap() as u32;
    let (t_start, t_end) = (u("t_start"), u("t_end"));
    let ms = Rc::new(Cell::new(t_start));
    let rs = Rc::new(RefCell::new(RadioState {
        now: t_start,
        air_base: u("airtime_base_ms"),
        air_per_byte: u("airtime_per_byte_ms"),
        ..RadioState::default()
    }));
    let clock = Ms(ms.clone());
    let mut rtc = HostRtc {
        base: u("rtc_base").wrapping_sub(t_start / 1000),
        ms: ms.clone(),
    };
    let mut rng = XorShiftRng(0x5EED_0000_0000_0001);
    let mut link = VecLink {
        connected: i["connected"].as_bool().unwrap(),
        ..VecLink::default()
    };
    let mut console = NullConsole;
    let mut board = FakeBoard {
        manufacturer: "XIAO nRF52840",
        battery_mv: Some(3987),
        temperature_c: Some(23.5),
        ..FakeBoard::default()
    };
    let mut radio_ctl = RecordingRadioCtl {
        supports_boost: true,
        ..RecordingRadioCtl::default()
    };

    // The store before boot: identity, contacts3 records.
    let mut storage = Store::new();
    {
        let mut prv = unhex(i["self_prv"].as_str().unwrap());
        let id = LocalIdentity::import(&prv).expect("fixture key");
        prv.fill(0);
        let mut st = CompanionStore::new(&mut storage, BuildDefaults::default());
        block_on(st.save_identity(&id)).expect("identity");
        let recs: Vec<ContactRecord> = i["boot_contacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| ContactRecord::from_bytes(&unhex(r.as_str().unwrap()).try_into().unwrap()))
            .collect();
        if !recs.is_empty() {
            block_on(st.save_contacts(|k| recs.get(k as usize).cloned())).expect("contacts");
        }
        // The companion default has the v-contact on; the oracle forces `input.vcontact`.
        // Flood resend is off: the oracle has no such feature, and a resend is an extra TX.
        let mut p = NodePrefs::companion(&BuildDefaults::default());
        p.flood_retry = 0;
        if i["vcontact"] == false {
            p.v_contact_enabled = 0;
        }
        block_on(st.save_prefs(&p)).expect("prefs");
    }
    // adv_blobs before boot, as the oracle's store holds them (ZephyrDataStore `BlobRec`: 100
    // slots, timestamp = the RTC when put, 7-byte key, len, raw advert; 180 bytes a slot).
    let blobs = i["boot_blobs"].as_array().unwrap();
    if !blobs.is_empty() {
        let mut file = vec![0u8; 100 * 180];
        for (k, b) in blobs.iter().enumerate() {
            let b = unhex(b.as_str().unwrap());
            let r = &mut file[k * 180..(k + 1) * 180];
            r[..4].copy_from_slice(&u("rtc_base").to_le_bytes());
            r[4..11].copy_from_slice(&b[2..9]);
            r[11] = b.len() as u8;
            r[12..12 + b.len()].copy_from_slice(&b);
        }
        storage.put("/adv_blobs", &file).expect("adv_blobs");
    }

    let mut role: Box<Comp> = {
        let mut sys = Sys {
            env: Env {
                ms: &clock,
                rtc: &mut rtc,
                rng: &mut rng,
            },
            link: &mut link,
            console: &mut console,
            board: &mut board,
            radio: &mut radio_ctl,
        };
        let (r, _) = block_on(Comp::boot(
            HostRadio(rs.clone()),
            &mut storage,
            &cfg(),
            &mut sys,
            &mut IdRng(XorShiftRng(7)),
        ))
        .expect("boot");
        Box::new(r)
    };
    assert_eq!(
        hex(&role.identity().pub_key),
        i["self_pub"].as_str().unwrap(),
        "booted with the stored identity"
    );

    let steps = i["steps"].as_array().unwrap();
    let mut out: Buckets = vec![(Vec::new(), Vec::new()); steps.len() + 1];
    let mut fxs: Fx = vec![Vec::new(); steps.len() + 1];
    let mut cur = 0usize;
    let mut si = 0usize;
    for t in t_start..=t_end {
        ms.set(t);
        rs.borrow_mut().now = t;
        while si < steps.len() && steps[si]["t"].as_u64().unwrap() as u32 == t {
            let st = &steps[si];
            si += 1;
            cur = si;
            match st["ev"].as_str().unwrap() {
                "app" => {
                    let f = unhex(st["frame"].as_str().unwrap());
                    link.rx
                        .push_back(Frame::from_slice(&f).expect("frame fits"));
                }
                "rx" => {
                    let f = unhex(st["frame"].as_str().unwrap());
                    let snr = st["snr"].as_f64().unwrap() as f32;
                    let rssi = st["rssi"].as_f64().unwrap() as f32;
                    let meta = RxMeta {
                        len: f.len() as u8,
                        snr_q4: (snr * 4.0) as i8,
                        rssi_dbm: rssi as i16,
                    };
                    rs.borrow_mut().rx.push_back((f, meta));
                }
                "connect" => {
                    link.connected = true;
                    link.events.push_back(LinkEvent::Connected);
                }
                "disconnect" => {
                    link.connected = false;
                    link.events.push_back(LinkEvent::Disconnected);
                }
                e => panic!("unknown event {e}"),
            }
            // Frames of several steps in one millisecond are filed under the last of them; the
            // comparison merges same-millisecond steps on both sides.
        }
        // What the firmware does after each step (`embermesh::role::perform`): saves, then an
        // adv_blobs read, then a format; a blob read completes on one more step.
        for _ in 0..2 {
            let mut sys = Sys {
                env: Env {
                    ms: &clock,
                    rtc: &mut rtc,
                    rng: &mut rng,
                },
                link: &mut link,
                console: &mut console,
                board: &mut board,
                radio: &mut radio_ctl,
            };
            let fx = role.on_event(MeshEvent::TIMER, &mut sys);
            // `CMD_FACTORY_RESET` then `sys_reboot`, as the harness records them.
            if fx.factory_reset {
                fxs[cur].push("factory_reset");
            }
            if fx.reboot.is_some() {
                fxs[cur].push("sys_reboot");
            }
            let step = Step {
                save: fx.save,
                factory_reset: fx.factory_reset,
                halt: None,
                blob_read: fx.blob_read,
                dump_log: false,
            };
            if !fx.save.is_empty() || fx.blob_read.is_some() || fx.factory_reset {
                block_on(perform(&mut *role, &step, &mut storage));
            }
            if fx.blob_read.is_none() {
                break;
            }
        }
        out[cur].0.append(&mut link.tx);
        out[cur].1.append(&mut rs.borrow_mut().tx);
    }
    (out, fxs)
}

/// Merges the buckets of steps that share a millisecond (index 0 = boot is never merged).
/// Merged step indexes with their app and radio frames.
type Merged = Vec<(Vec<usize>, Vec<Vec<u8>>, Vec<Vec<u8>>)>;

fn merge_same_ms(steps: &[Value], b: Buckets) -> Merged {
    let mut out: Merged = Vec::new();
    let mut last_t = None;
    for (k, (app, tx)) in b.into_iter().enumerate() {
        let t = (k > 0).then(|| steps[k - 1]["t"].as_u64().unwrap());
        if k > 0 && t == last_t {
            let e = out.last_mut().unwrap();
            e.0.push(k);
            e.1.extend(app);
            e.2.extend(tx);
        } else {
            out.push((vec![k], app, tx));
        }
        last_t = t;
    }
    out
}

fn oracle_buckets(c: &Value) -> Buckets {
    let e = &c["expect"];
    let conv = |r: &Value| {
        let f = |k: &str| {
            r[k].as_array()
                .unwrap()
                .iter()
                .map(|x| unhex(x.as_str().unwrap()))
                .collect::<Vec<_>>()
        };
        (f("app"), f("tx"))
    };
    let mut v = vec![conv(&e["boot"])];
    v.extend(e["results"].as_array().unwrap().iter().map(conv));
    v
}

/// A radio frame in comparable form. Bytes ZephCore draws from the RNG are masked (`**`), and
/// only those: the 6th byte of a TXT ACK hash (`BaseChatMesh.cpp`, `getRNG()->random(&ack_hash[5],
/// 1)`), sent bare in an ACK or encrypted inside a PATH return; the 4 random bytes after the
/// request type in `sendRequest(req_type)` / path discovery (plaintext bytes 9..13); the 4 random
/// bytes after the 0xFF dummy type of a PATH return without extra (`Mesh::createPathReturn`). Encrypted
/// payloads are decrypted with ECDH(self, peer) so the rest of the plaintext is still compared.
fn canon(f: &[u8], me: &LocalIdentity, peers: &[[u8; 32]]) -> String {
    let h = |b: &[u8]| hex(b);
    let header = f[0];
    let route = header & 3;
    let ptype = (header >> 2) & 15;
    let mut i = 1 + if route == 0 || route == 3 { 4 } else { 0 };
    let pl = f[i];
    i += 1 + usize::from(pl & 63) * (usize::from(pl >> 6) + 1);
    let (head, payload) = f.split_at(i.min(f.len()));
    match ptype {
        // ACK: crc(4) | attempt | random.
        3 if payload.len() == 6 => format!("{}{}**", h(head), h(&payload[..5])),
        // REQ / PATH: dest | src | MAC | cipher.
        0 | 8 if payload.len() > 4 => {
            let Some(peer) = peers.iter().find(|p| p[0] == payload[0]) else {
                return h(f);
            };
            let secret = me.shared_secret(peer).expect("peer secret");
            let mut plain = vec![0u8; payload.len()];
            let Some(n) =
                meshcore::crypto::mac_then_decrypt(secret.as_bytes(), &mut plain, &payload[2..])
            else {
                return h(f);
            };
            plain.truncate(n);
            let mut m: Vec<String> = plain.iter().map(|b| format!("{b:02x}")).collect();
            if ptype == 0 && n >= 13 && (1..=3).contains(&plain[4]) {
                for x in &mut m[9..13] {
                    *x = "**".into();
                }
            }
            if ptype == 8 {
                let pb = usize::from(plain[0] & 63) * (usize::from(plain[0] >> 6) + 1);
                let et = 1 + pb;
                match plain.get(et) {
                    Some(&t) if t & 15 == 3 && n > et + 6 => m[et + 6] = "**".into(),
                    // No extra: `createPathReturn` appends 0xFF and 4 random bytes.
                    Some(0xFF) if n >= et + 5 => {
                        for x in &mut m[et + 1..et + 5] {
                            *x = "**".into();
                        }
                    }
                    _ => {}
                }
            }
            format!("{}{}:dec:{}", h(head), h(&payload[..2]), m.concat())
        }
        _ => h(f),
    }
}

/// App frames in comparable form. The one app-side byte run ZephCore draws from the RNG is masked
/// (zeroed), and only it: the tag of the `PACKET_SENT` that answers a v-contact
/// `SEND_TELEMETRY_REQ` (`VContact.cpp`, `getRNG()->random(&tag, 4)`). For each step of `ks`
/// whose input is a telemetry request addressed to the v-contact (its key at bytes 4..36, derived
/// from the session identity), the first not yet masked `PACKET_SENT` is masked; the Rust tag must
/// not be 0 (`tag == 0` becomes 1).
fn canon_app(c: &Value, ks: &[usize], frames: Vec<Vec<u8>>, rust: bool) -> Vec<Vec<u8>> {
    if c["input"]["vcontact"] != true {
        return frames;
    }
    let steps = c["input"]["steps"].as_array().unwrap();
    let me = LocalIdentity::import(&unhex(c["input"]["self_prv"].as_str().unwrap())).unwrap();
    let vkey = VContact::derive_key(&me);
    let mut to_mask = ks
        .iter()
        .filter(|&&k| k > 0 && steps[k - 1]["ev"] == "app")
        .filter_map(|&k| steps[k - 1]["frame"].as_str().map(unhex))
        .filter(|f| f.len() >= 36 && f[0] == 0x27 && f[4..36] == vkey)
        .count();
    frames
        .into_iter()
        .map(|mut f| {
            if to_mask > 0 && f.len() == 10 && f[0] == 0x06 {
                to_mask -= 1;
                if rust {
                    assert_ne!(&f[2..6], &[0; 4], "v-contact telemetry tag 0");
                }
                f[2..6].fill(0);
            }
            f
        })
        .collect()
}

/// One difference: (case, merged step indexes, what, oracle, rust).
struct Diff {
    case: String,
    steps: Vec<usize>,
    what: &'static str,
    oracle: Vec<String>,
    rust: Vec<String>,
}

fn compare(c: &Value) -> Vec<Diff> {
    let steps = c["input"]["steps"].as_array().unwrap();
    let id = c["id"].as_str().unwrap().to_string();
    let me = LocalIdentity::import(&unhex(c["input"]["self_prv"].as_str().unwrap())).unwrap();
    // Peers: every key the app added (ADD_UPDATE_CONTACT) and the boot contacts.
    let mut peers: Vec<[u8; 32]> = steps
        .iter()
        .filter_map(|s| s["frame"].as_str())
        .map(unhex)
        .filter(|f| f.len() >= 33 && f[0] == 0x09 && s_is_app(steps, f))
        .map(|f| f[1..33].try_into().unwrap())
        .collect();
    for r in c["input"]["boot_contacts"].as_array().unwrap() {
        peers.push(unhex(r.as_str().unwrap())[..32].try_into().unwrap());
    }
    let (rb, rfx) = replay(c);
    let o = merge_same_ms(steps, oracle_buckets(c));
    let r = merge_same_ms(steps, rb);
    // Effects, merged per millisecond like the frames.
    let ofx: Vec<String> = std::iter::once(&c["expect"]["boot"])
        .chain(c["expect"]["results"].as_array().unwrap())
        .map(|x| x["effects"].as_str().unwrap().to_string())
        .collect();
    let mut d = Vec::new();
    for (ks, ..) in &o {
        let of: Vec<String> = ks
            .iter()
            .flat_map(|&k| {
                ofx[k]
                    .split(',')
                    .filter(|e| !e.is_empty())
                    .map(String::from)
            })
            .collect();
        let rf: Vec<String> = ks
            .iter()
            .flat_map(|&k| rfx[k].iter().map(|e| e.to_string()))
            .collect();
        if of != rf {
            d.push(Diff {
                case: id.clone(),
                steps: ks.clone(),
                what: "effects",
                oracle: of,
                rust: rf,
            });
        }
    }
    for ((ks, oa, ot), (_, ra, rt)) in o.into_iter().zip(r) {
        let oa = canon_app(c, &ks, oa, false);
        let ra = canon_app(c, &ks, ra, true);
        if oa != ra {
            d.push(Diff {
                case: id.clone(),
                steps: ks.clone(),
                what: "app",
                oracle: oa.iter().map(|f| hex(f)).collect(),
                rust: ra.iter().map(|f| hex(f)).collect(),
            });
        }
        let mut ot: Vec<String> = ot.iter().map(|f| canon(f, &me, &peers)).collect();
        let mut rt: Vec<String> = rt.iter().map(|f| canon(f, &me, &peers)).collect();
        ot.sort();
        rt.sort();
        if ot != rt {
            d.push(Diff {
                case: id.clone(),
                steps: ks,
                what: "tx",
                oracle: ot,
                rust: rt,
            });
        }
    }
    d
}

/// True when `f` is the frame of an app step (radio frames can start with 0x09 too).
fn s_is_app(steps: &[Value], f: &[u8]) -> bool {
    let x = hex(f);
    steps
        .iter()
        .any(|s| s["ev"] == "app" && s["frame"].as_str() == Some(x.as_str()))
}

fn vectors() -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors/companion.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors/companion.json")).unwrap()
}

/// Booting a companion needs a large stack (roles are built by value): run on a 256 MB thread.
fn big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

// ---- accepted divergences, each re-proved from the data ---------------------------------------

/// `(case id, merged steps, what, reason, check)`: a difference is accepted only when its case,
/// steps and kind match an entry *and* the entry's check passes on the recorded frames.
type Check = fn(&Value, &Diff) -> Result<(), String>;
const ALLOW: &[(&str, &[usize], &str, &str, Check)] = &[
    (
        "companion/session/short",
        &[4],
        "app",
        "channel text frame under 7 bytes: ERR_CODE_UNSUPPORTED_CMD (MeshCore 1.19)",
        short_channel_text,
    ),
    (
        "companion/session/short",
        &[71],
        "app",
        "channel text frame under 7 bytes: ERR_CODE_UNSUPPORTED_CMD (MeshCore 1.19)",
        short_channel_text,
    ),
    (
        "companion/session/send",
        &[18],
        "app",
        "channel text frame under 7 bytes: ERR_CODE_UNSUPPORTED_CMD (MeshCore 1.19)",
        short_channel_text,
    ),
    (
        "companion/session/info",
        &[10],
        "app",
        "storage figures 0",
        storage_zero,
    ),
    (
        "companion/session/short",
        &[21],
        "app",
        "storage figures 0",
        storage_zero,
    ),
    (
        "companion/session/short",
        &[88],
        "app",
        "storage figures 0",
        storage_zero,
    ),
    (
        "companion/session/messages",
        &[25],
        "app",
        "176-byte offline-queue entries (upstream; ZephCore uses 172)",
        full_v3_message,
    ),
    (
        "companion/session/messages",
        &[47],
        "tx",
        "remote CLI replay refused",
        cli_reply_refused,
    ),
    (
        "companion/session/messages",
        &[48],
        "tx",
        "remote CLI ts=0 dropped",
        cli_reply_refused,
    ),
    (
        "companion/session/boot_store",
        &[6],
        "app",
        "adv_blobs rewrite cap: older copy of the same advert",
        older_same_advert,
    ),
    (
        "companion/session/boot_store",
        &[7],
        "tx",
        "adv_blobs rewrite cap: older copy of the same advert",
        older_same_advert,
    ),
    (
        "companion/session/queue_full",
        &[267],
        "app",
        "the offline queue holds 256 messages of any length (ZephCore 1.19.2 counts bytes)",
        queue_of_256,
    ),
    (
        "companion/session/queue_full",
        &[268],
        "app",
        "the offline queue holds 256 messages of any length (ZephCore 1.19.2 counts bytes)",
        queue_of_256,
    ),
    (
        "companion/session/queue_full",
        &[525],
        "app",
        "the offline queue holds 256 messages of any length (ZephCore 1.19.2 counts bytes)",
        queue_of_256,
    ),
    (
        "companion/session/queue_full",
        &[526],
        "app",
        "the offline queue holds 256 messages of any length (ZephCore 1.19.2 counts bytes)",
        queue_of_256,
    ),
    (
        "companion/session/queue_full",
        &[527],
        "app",
        "the offline queue holds 256 messages of any length (ZephCore 1.19.2 counts bytes)",
        queue_of_256,
    ),
];

fn one(v: &[String]) -> Result<Vec<u8>, String> {
    match v {
        [f] => Ok(unhex(f)),
        _ => Err(format!("expected one frame, got {}", v.len())),
    }
}

/// `CMD_SEND_CHANNEL_TXT_MSG` under 7 bytes: ZephCore 1.18.3 answers `ERR_CODE_ILLEGAL_ARG` (6),
/// MeshCore 1.19 lets the frame fall through to `ERR_CODE_UNSUPPORTED_CMD` (1), which EmberMesh
/// follows. Accepted only for that command byte and those two answers.
fn short_channel_text(c: &Value, d: &Diff) -> Result<(), String> {
    let (o, r) = (one(&d.oracle)?, one(&d.rust)?);
    let steps = c["input"]["steps"].as_array().ok_or("no steps")?;
    let input = unhex(
        steps[d.steps[0] - 1]["frame"]
            .as_str()
            .ok_or("no input frame")?,
    );
    (input.first() == Some(&0x03) && input.len() < 7 && o == [0x01, 0x06] && r == [0x01, 0x01])
        .then_some(())
        .ok_or_else(|| format!("not a short channel text: {input:02x?} {o:02x?} / {r:02x?}"))
}

/// `RESP_CODE_BATT_AND_STORAGE`: battery equal, the Rust storage used/total both 0, ZephCore's not.
fn storage_zero(_c: &Value, d: &Diff) -> Result<(), String> {
    let (o, r) = (one(&d.oracle)?, one(&d.rust)?);
    let ok = o.len() == 11
        && r.len() == 11
        && o[0] == 0x0c
        && o[..3] == r[..3]
        && r[3..].iter().all(|&b| b == 0)
        && o[3..].iter().any(|&b| b != 0);
    ok.then_some(())
        .ok_or_else(|| "not a storage-only difference".into())
}

/// A v3 contact message whose text is 160 bytes: ZephCore's 172-byte queue entry cuts the last 4,
/// the Rust 176-byte entry keeps them; everything ZephCore kept is identical.
fn full_v3_message(_c: &Value, d: &Diff) -> Result<(), String> {
    let (o, r) = (one(&d.oracle)?, one(&d.rust)?);
    let ok = o[0] == 0x10
        && o.len() == 172
        && r.len() == 176
        && r.starts_with(&o)
        && r.len() - 16 == 160;
    ok.then_some(())
        .ok_or_else(|| "not the 172-byte cut of a 160-byte v3 message".into())
}

/// 262 short messages overflow EmberMesh's 256 places and not ZephCore's ring of 256 x 173 bytes, so
/// the oldest channel messages are gone: `(step, ZephCore's message, EmberMesh's)`. The full-length
/// messages of `queue_full_frames` fit 256 times in both, and match without an entry.
const QUEUE_FULL: [(usize, &str, &str); 5] = [
    (267, "Alice: ch 0", "Alice: ch 6"),
    (268, "Alice: ch 1", "Alice: ch 7"),
    // 256 direct messages later no channel message is left here.
    (525, "Alice: ch 2", "dm 0"),
    (526, "Alice: ch 3", "dm 1"),
    (527, "Alice: ch 4", "dm 2"),
];

fn queue_of_256(_c: &Value, d: &Diff) -> Result<(), String> {
    let (o, r) = (one(&d.oracle)?, one(&d.rust)?);
    // The text follows 11 bytes in a channel message and 16 in a contact message.
    let text = |f: &[u8]| -> Option<String> {
        let at = match f.first()? {
            0x11 => 11,
            0x10 => 16,
            _ => return None,
        };
        String::from_utf8(f.get(at..)?.to_vec()).ok()
    };
    let got = (text(&o), text(&r));
    QUEUE_FULL
        .iter()
        .any(|&(k, eo, er)| {
            d.steps == [k] && got.0.as_deref() == Some(eo) && got.1.as_deref() == Some(er)
        })
        .then_some(())
        .ok_or_else(|| format!("not the expected messages: {got:?}"))
}

/// The inbound frame of step `k` (1-based) decrypted as a datagram from a contact to us:
/// `(peer, plaintext)`.
fn decrypt_in(c: &Value, k: usize, peers: &[[u8; 32]]) -> Option<([u8; 32], Vec<u8>)> {
    let me = LocalIdentity::import(&unhex(c["input"]["self_prv"].as_str()?)).ok()?;
    let f = unhex(c["input"]["steps"][k - 1]["frame"].as_str()?);
    let pl = f[1];
    let at = 2 + usize::from(pl & 63) * (usize::from(pl >> 6) + 1);
    let p = &f[at..];
    let peer = *peers.iter().find(|q| q[0] == p[1])?;
    let secret = me.shared_secret(&peer)?;
    let mut plain = vec![0u8; p.len()];
    let n = meshcore::crypto::mac_then_decrypt(secret.as_bytes(), &mut plain, &p[2..])?;
    plain.truncate(n);
    Some((peer, plain))
}

fn session_peers(c: &Value) -> Vec<[u8; 32]> {
    c["input"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["ev"] == "app")
        .map(|s| unhex(s["frame"].as_str().unwrap()))
        .filter(|f| f.len() >= 33 && f[0] == 0x09)
        .map(|f| f[1..33].try_into().unwrap())
        .collect()
}

/// ZephCore sends a CLI reply (a TXT_MSG datagram) that the Rust does not, and the command it
/// answers (the same step: replies have no delay) is a remote CLI_COMMAND with
/// timestamp 0 or with a timestamp not newer than an earlier command from the same contact.
fn cli_reply_refused(c: &Value, d: &Diff) -> Result<(), String> {
    if !d.rust.is_empty() || d.oracle.len() != 1 {
        return Err("expected one ZephCore-only frame".into());
    }
    let o = unhex(&d.oracle[0]);
    if (o[0] >> 2) & 15 != 2 {
        return Err("not a TXT_MSG".into());
    }
    let k = d.steps[0];
    let peers = session_peers(c);
    let (peer, plain) = decrypt_in(c, k, &peers).ok_or("the step does not decrypt")?;
    if plain[4] >> 2 != 3 {
        return Err("the step is not a CLI_COMMAND".into());
    }
    let ts = u32::from_le_bytes(plain[..4].try_into().unwrap());
    let earlier = (1..k)
        .filter(|&j| c["input"]["steps"][j - 1]["ev"] == "rx")
        .filter_map(|j| decrypt_in(c, j, &peers))
        .filter(|(p, pl)| *p == peer && pl[4] >> 2 == 3)
        .map(|(_, pl)| u32::from_le_bytes(pl[..4].try_into().unwrap()))
        .max();
    let replay = earlier.is_some_and(|e| ts <= e);
    (ts == 0 || replay)
        .then_some(())
        .ok_or_else(|| format!("CLI ts {ts} is neither 0 nor a replay (earlier {earlier:?})"))
}

#[test]
fn companion_transcripts() {
    big_stack(|| {
        let v = vectors();
        let mut report = String::new();
        let mut bad = 0;
        let mut used = vec![false; ALLOW.len()];
        for c in v["cases"].as_array().unwrap() {
            for d in compare(c) {
                let hit = ALLOW.iter().position(|(id, st, what, _, _)| {
                    *id == d.case && *st == d.steps.as_slice() && *what == d.what
                });
                let verdict = match hit {
                    Some(h) => match (ALLOW[h].4)(c, &d) {
                        Ok(()) => {
                            used[h] = true;
                            format!("allowed ({})", ALLOW[h].3)
                        }
                        Err(e) => {
                            bad += 1;
                            format!("FAIL: allow-list check failed: {e}")
                        }
                    },
                    None => {
                        bad += 1;
                        "FAIL".to_string()
                    }
                };
                let steps = &c["input"]["steps"];
                let _ = writeln!(
                    report,
                    "{} steps {:?} [{}] {verdict} in={}",
                    d.case,
                    d.steps,
                    d.what,
                    d.steps
                        .iter()
                        .filter(|&&k| k > 0)
                        .map(|&k| steps[k - 1]["frame"].as_str().unwrap_or("-").to_string())
                        .collect::<Vec<_>>()
                        .join("+")
                );
                let _ = writeln!(report, "   oracle {:?}", d.oracle);
                let _ = writeln!(report, "   rust   {:?}", d.rust);
            }
        }
        print!("{report}");
        for (k, u) in used.iter().enumerate() {
            assert!(
                u,
                "stale allow-list entry {:?} {:?}",
                ALLOW[k].0, ALLOW[k].1
            );
        }
        assert_eq!(bad, 0, "{bad} differences outside the allow-list");
    });
}

/// Within an hour, a second advert from the same contact with unchanged app data is not
/// rewritten to `adv_blobs`, so export/share hand out the earlier stored copy. Accepted only when
/// both frames carry an advert for the same public key, the Rust one is older, and the app data
/// (name, flags, location) after timestamp and signature is byte-identical.
fn older_same_advert(c: &Value, d: &Diff) -> Result<(), String> {
    let (o, r) = (one(&d.oracle)?, one(&d.rust)?);
    // The public key is the 32 bytes after the command byte of the step's input frame.
    let steps = c["input"]["steps"].as_array().ok_or("no steps")?;
    let input = unhex(
        steps[d.steps[0] - 1]["frame"]
            .as_str()
            .ok_or("no input frame")?,
    );
    let pk = input.get(1..33).ok_or("short input frame")?.to_vec();
    let find = |f: &[u8]| f.windows(32).position(|w| w == pk.as_slice());
    let (po, pr) = (
        find(&o).ok_or("key not in oracle frame")?,
        find(&r).ok_or("key not in rust frame")?,
    );

    let ts = |f: &[u8], at: usize| -> Result<u32, String> {
        f.get(at + 32..at + 36)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .ok_or_else(|| "short advert".to_string())
    };
    let (to, tr) = (ts(&o, po)?, ts(&r, pr)?);
    if tr >= to {
        return Err(format!("rust advert not older ({tr} >= {to})"));
    }
    let app = |f: &[u8], at: usize| f.get(at + 32 + 4 + 64..).map(<[u8]>::to_vec);
    if app(&o, po) != app(&r, pr) || app(&o, po).is_none() {
        return Err("app data differs".into());
    }
    Ok(())
}
