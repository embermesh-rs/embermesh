//! Sensor conformance against upstream `examples/simple_sensor`. Replays every session of
//! `vectors/sensor.json` (recorded from the real `SensorMesh` + `MyMesh` by
//! `oracle/src/sensor_harness.cpp`: telemetry, AVG_MIN_MAX, alerts with ACK and retries,
//! subscriptions, login/ACL, local CLI) into `embermesh::roles::sensor::SensorRole`, and compares:
//!
//! * every radio TX, as a canonical frame (replies decrypted with the client's key; the random
//!   bytes both sides draw differently masked), matched by content within `WINDOW_MS` of each other
//!   (the two sides run different delay policies, ZcPolicy against upstream's; exact times are not
//!   compared, the bound is);
//! * every CLI reply;
//! * the ACL file bytes.
//!
//! A difference is accepted only through `ALLOW` (accepted differences, each check re-proves the
//! reason from the recorded data) or `UNLOGGED` (found by this test, not accepted: printed and
//! pinned so that logging or fixing it is noticed). Everything else fails.
//!
//! The oracle is upstream only (the harness compiles `examples/simple_sensor`). The CayenneLPP
//! class under it is a TRANSCRIPTION of the electroniccats library (not on the machine): the
//! truncating LPP bytes are the author's reading of it, to be confirmed independently.
//!
//! Run: `cargo test -p em-conformance --test p5_sensor -- --nocapture`

mod common;

use common::kiss::{hex, unhex};
use common::sensor::{Opts, Run, replay};
use meshcore::identity::LocalIdentity;
use serde_json::Value;
use std::fmt::Write as _;

/// Frames that match by content may differ in time by this much.
const WINDOW_MS: u64 = 3000;

#[derive(Clone, Debug)]
struct Frame {
    t: u64,
    /// Header, transport codes (zeroed when random bytes were masked), path, `dec:` plaintext.
    canon: String,
    raw: Vec<u8>,
    ptype: u8,
    /// Decrypted plaintext (masked), if the frame is a datagram for a known client.
    plain: Option<Vec<u8>>,
    /// Offset of `reply_data` inside `plain` (0, or after the path of a PATH return).
    base: usize,
}

fn mask_random(ptype: u8, plain: &mut [u8]) -> (usize, bool) {
    let base = match ptype {
        1 => 0,
        8 => {
            let pb = usize::from(plain[0] & 63) * (usize::from(plain[0] >> 6) + 1);
            if plain.get(1 + pb) != Some(&1) {
                return (0, false);
            }
            2 + pb
        }
        _ => return (0, false),
    };
    let r = &mut plain[base..];
    if r.len() >= 13 && r[4] == 0 && r[5] == 0 && r[12] == 1 {
        r[8..12].fill(0xee);
        return (base, true);
    }
    if r.len() >= 14 && r[4..12].iter().all(|&b| b == 0) && r[0] != 0 {
        r[12..14].fill(0xee);
        return (base, true);
    }
    (base, false)
}

fn frame(t: u64, f: &[u8], me: &LocalIdentity, peers: &[[u8; 32]]) -> Frame {
    let route = f[0] & 3;
    let ptype = (f[0] >> 2) & 15;
    let has_codes = route == 0 || route == 3;
    let mut i = 1 + if has_codes { 4 } else { 0 };
    let pl = f[i];
    i += 1 + usize::from(pl & 63) * (usize::from(pl >> 6) + 1);
    let (head, payload) = f.split_at(i.min(f.len()));
    let mut out = Frame {
        t,
        canon: hex(f),
        raw: f.to_vec(),
        ptype,
        plain: None,
        base: 0,
    };
    let peer = peers.iter().find(|p| payload.first() == Some(&p[0]));
    if matches!(ptype, 0 | 1 | 2 | 8)
        && payload.len() > 4
        && let Some(peer) = peer
    {
        {
            let secret = me.shared_secret(peer).expect("secret");
            let mut plain = vec![0u8; payload.len()];
            if let Some(n) =
                meshcore::crypto::mac_then_decrypt(secret.as_bytes(), &mut plain, &payload[2..])
            {
                plain.truncate(n);
                let (base, masked) = mask_random(ptype, &mut plain);
                let mut head = head.to_vec();
                if masked && has_codes {
                    head[1..5].fill(0);
                }
                out.canon = format!("{}{}:dec:{}", hex(&head), hex(&payload[..2]), hex(&plain));
                out.plain = Some(plain);
                out.base = base;
            }
        }
    }
    out
}

/// A difference found by the comparison.
#[derive(Debug)]
struct Diff {
    case: String,
    kind: &'static str,
    /// CLI command / `advert` / `acl` / frame description.
    what: String,
    o: Vec<Frame>,
    r: Vec<Frame>,
    ostr: String,
    rstr: String,
}

struct Case<'a> {
    v: &'a Value,
    run: Run,
    me: LocalIdentity,
    peers: Vec<[u8; 32]>,
}

impl Case<'_> {
    fn id(&self) -> &str {
        self.v["id"].as_str().unwrap()
    }
    fn input(&self) -> &Value {
        &self.v["input"]
    }
    fn frames(&self, evs: &[Value]) -> Vec<Frame> {
        evs.iter()
            .filter(|e| e["ev"] == "tx")
            .map(|e| {
                frame(
                    e["t"].as_u64().unwrap(),
                    &unhex(&e["bytes"]),
                    &self.me,
                    &self.peers,
                )
            })
            .collect()
    }
    fn rust_file(&self, p: &str) -> Option<&Vec<u8>> {
        self.run.files.iter().find(|f| f.0 == p).map(|f| &f.1)
    }
    fn rust_prefs(&self) -> String {
        String::from_utf8_lossy(self.rust_file("/repeater/prefs.json").expect("prefs")).to_string()
    }
}

fn compare(c: &Case) -> Vec<Diff> {
    let id = c.id().to_string();
    let oev = c.v["expect"]["out"].as_array().unwrap();
    let (of, rf) = (c.frames(oev), c.frames(&c.run.out));
    let is_adv = |f: &Frame| f.ptype == 4 && f.raw[1] == 0;
    // Own adverts are zero-hop floods with an empty path; a forwarded advert has a path.
    let (oa, ob): (Vec<Frame>, Vec<Frame>) = of.into_iter().partition(is_adv);
    let (ra, rb): (Vec<Frame>, Vec<Frame>) = rf.into_iter().partition(is_adv);
    let mut d = Vec::new();
    if oa.len() != ra.len()
        || oa
            .iter()
            .zip(&ra)
            .any(|(a, b)| (a.t as i64 - b.t as i64).unsigned_abs() > WINDOW_MS || a.raw != b.raw)
    {
        d.push(Diff {
            case: id.clone(),
            kind: "advert",
            what: "own adverts".into(),
            o: oa,
            r: ra,
            ostr: String::new(),
            rstr: String::new(),
        });
    }
    // Content matching within the window.
    let mut ro: Vec<Option<Frame>> = rb.into_iter().map(Some).collect();
    let mut o_left = Vec::new();
    for f in ob {
        let hit = ro.iter().position(|x| {
            x.as_ref()
                .is_some_and(|x| x.canon == f.canon && x.t.abs_diff(f.t) <= WINDOW_MS)
        });
        match hit {
            Some(k) => {
                ro[k] = None;
            }
            None => o_left.push(f),
        }
    }
    let mut r_left: Vec<Frame> = ro.into_iter().flatten().collect();
    // Near pairs: same type and addressing, closest in time.
    let key = |f: &Frame| {
        (
            f.ptype,
            f.raw.get(f.raw.len().min(2)..).map(|_| ()).is_some(),
        )
    };
    let _ = key;
    let mut pairs = Vec::new();
    for f in o_left {
        let k = r_left
            .iter()
            .enumerate()
            .filter(|(_, x)| x.ptype == f.ptype && x.t.abs_diff(f.t) <= WINDOW_MS)
            .min_by_key(|(_, x)| x.t.abs_diff(f.t))
            .map(|(k, _)| k);
        match k {
            Some(k) => pairs.push((Some(f), Some(r_left.remove(k)))),
            None => pairs.push((Some(f), None)),
        }
    }
    pairs.extend(r_left.into_iter().map(|x| (None, Some(x))));
    for (o, r) in pairs {
        let kind = match (&o, &r) {
            (Some(_), Some(_)) => "near",
            (Some(_), None) => "o_only",
            _ => "r_only",
        };
        d.push(Diff {
            case: id.clone(),
            kind,
            what: format!(
                "t={:?}/{:?}",
                o.as_ref().map(|f| f.t),
                r.as_ref().map(|f| f.t)
            ),
            o: o.into_iter().collect(),
            r: r.into_iter().collect(),
            ostr: String::new(),
            rstr: String::new(),
        });
    }
    // CLI replies, in order.
    let oc: Vec<String> = oev
        .iter()
        .filter(|e| e["ev"] == "cli")
        .map(|e| {
            String::from_utf8_lossy(&unhex(&e["reply"]))
                .trim_end_matches('\n')
                .to_string()
        })
        .collect();
    let rc: Vec<String> = c
        .run
        .out
        .iter()
        .filter(|e| e["ev"] == "cli")
        .map(|e| {
            String::from_utf8_lossy(&unhex(&e["reply"]))
                .trim_end_matches('\n')
                .to_string()
        })
        .collect();
    let cmds: Vec<&str> = c.input()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ev"] == "cli")
        .map(|e| e["cmd"].as_str().unwrap())
        .collect();
    for (k, cmd) in cmds.iter().enumerate() {
        let (o, r) = (
            oc.get(k).cloned().unwrap_or_default(),
            rc.get(k).cloned().unwrap_or_else(|| "<none>".into()),
        );
        if o != r {
            d.push(Diff {
                case: id.clone(),
                kind: "cli",
                what: (*cmd).to_string(),
                o: vec![],
                r: vec![],
                ostr: o,
                rstr: r,
            });
        }
    }
    // ACL file.
    let of = c.v["expect"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "/s_contacts")
        .map(|f| unhex(&f["bytes"]));
    let rf = c.rust_file("/repeater/acl").cloned();
    if of != rf {
        d.push(Diff {
            case: id,
            kind: "acl",
            what: "ACL file".into(),
            o: vec![],
            r: vec![],
            ostr: of.map_or("<none>".into(), |b| hex(&b)),
            rstr: rf.map_or("<none>".into(), |b| hex(&b)),
        });
    }
    d
}

// ---- checks -------------------------------------------------------------------------------------

type Check = fn(&Case, &Diff) -> Result<(), String>;

struct Allow {
    /// Case id prefix.
    case: &'static str,
    kind: &'static str,
    /// For `cli`: the command; otherwise empty (any).
    what: &'static str,
    /// The accepted reason.
    why: &'static str,
    check: Check,
}

const PREFS: &str = "sensor role basis: ZephCore prefs and CLI front end";

const ALLOW: &[Allow] = &[
    Allow {
        case: "sensor/s1",
        kind: "r_only",
        what: "",
        why: "requests keep their own replay mark (ZephCore 1.18.3): a login newer than the last \
              login but older than the last request is accepted (upstream refuses it)",
        check: login_after_request,
    },
    Allow {
        case: "sensor/",
        kind: "advert",
        what: "",
        why: "boot advert at 10.5 s after boot (upstream 16 s); periodic 2 min local adverts as upstream (adv_int 1)",
        check: advert_match,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "setperm zz 3",
        why: "non-hex or short setperm key: `Err - bad pubkey` (Rust) against `Err - invalid params` (upstream accepts non-hex digits as 0)",
        check: setperm_text,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "setperm 00 3",
        why: "non-hex or short setperm key: `Err - bad pubkey` (Rust) against `Err - invalid params` (upstream accepts non-hex digits as 0)",
        check: setperm_text,
    },
    Allow {
        case: "sensor/",
        kind: "near",
        what: "",
        why: "LPP rounding (voltage rounds to nearest, upstream truncates)",
        check: lpp_rounding,
    },
    Allow {
        case: "sensor/",
        kind: "near",
        what: "",
        why: "AVG_MIN_MAX values rounded (upstream truncates)",
        check: avg_rounding,
    },
    Allow {
        case: "sensor/",
        kind: "near",
        what: "",
        why: "ZephCore default path_hash_mode 1 (2-byte hashes) in prefs (sensor role basis)",
        check: hash_mode,
    },
    Allow {
        case: "sensor/s5",
        kind: "near",
        what: "",
        why: "no battery reading: the voltage field is omitted",
        check: no_voltage_field,
    },
    Allow {
        case: "sensor/s5",
        kind: "o_only",
        what: "",
        why: "no battery reading: no voltage, series or alerts",
        check: no_battery_alerts,
    },
    Allow {
        case: "sensor/s6",
        kind: "o_only",
        what: "",
        why: "the sensor never forwards, and refuses `set repeat on`",
        check: never_forwards,
    },
    Allow {
        case: "sensor/s6",
        kind: "cli",
        what: "set repeat on",
        why: "refused, as ZephCore's sensor does (SensorMesh.cpp:656); upstream takes it and forwards",
        check: repeat_refused,
    },
    Allow {
        case: "sensor/s6",
        kind: "cli",
        what: "get repeat",
        why: "`set repeat on` was refused, so the setting stays off",
        check: repeat_stays_off,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get name",
        why: "default name Sensor-XXXXXXXX",
        check: default_name,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get path.hash.mode",
        why: PREFS,
        check: prefs_hash_mode,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get radio",
        why: PREFS,
        check: prefs_radio,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get tx",
        why: PREFS,
        check: prefs_tx,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get freq",
        why: PREFS,
        check: prefs_freq,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get af",
        why: PREFS,
        check: prefs_af,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "get lat",
        why: PREFS,
        check: float_format,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "magic",
        why: "no `magic` custom command",
        check: no_magic,
    },
    Allow {
        case: "sensor/cli-local",
        kind: "cli",
        what: "stats-radio",
        why: "test double: QueueRadio reports 0 ms airtime (not an implementation difference)",
        check: queue_radio_airtime,
    },
];

/// Differences this test found that are not accepted differences. Pinned: logging or fixing one changes this list.
const UNLOGGED: &[Allow] = &[];

type Pair<'a> = (&'a Frame, &'a Frame, &'a [u8], &'a [u8]);

fn plain_pair(d: &Diff) -> Result<Pair<'_>, String> {
    let (Some(o), Some(r)) = (d.o.first(), d.r.first()) else {
        return Err("not a pair".into());
    };
    let (Some(po), Some(pr)) = (&o.plain, &r.plain) else {
        return Err("a frame is not a decryptable datagram".into());
    };
    Ok((o, r, po, pr))
}

/// The battery reading (mV) in force at oracle time `t`: the latest `battery` input at or before it.
fn battery_at(c: &Case, t: u64) -> u64 {
    c.input()["events"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|e| e["ev"] == "battery" && e["t"].as_u64().unwrap() <= t)
        .map_or_else(
            || c.input()["battery_mv"].as_u64().unwrap(),
            |e| e["mv"].as_u64().unwrap(),
        )
}

/// Same frame except the LPP voltage value (`01 74 hh ll`): oracle floor(mv/10), Rust round(mv/10).
fn lpp_rounding(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r, po, pr) = plain_pair(d)?;
    if po.len() != pr.len() || o.raw.len() != r.raw.len() {
        return Err("lengths differ".into());
    }
    let at = (0..po.len().saturating_sub(3))
        .find(|&i| {
            po[i] == 1
                && po[i + 1] == 0x74
                && po[i..i + 2] == pr[i..i + 2]
                && po[i + 2..i + 4] != pr[i + 2..i + 4]
        })
        .ok_or("no differing voltage record")?;
    let mut a = po.to_vec();
    a[at + 2..at + 4].copy_from_slice(&pr[at + 2..at + 4]);
    if a != pr {
        return Err("differs beyond the voltage value".into());
    }
    let mv = battery_at(c, o.t);
    let (ov, rv) = (
        u16::from_be_bytes([po[at + 2], po[at + 3]]),
        u16::from_be_bytes([pr[at + 2], pr[at + 3]]),
    );
    // Telemetry is read at the sensor's last read; the battery may change in between: accept the value of
    // either neighbouring reading only when floor/round are consistent with each other.
    if rv == ov + 1 && u64::from(ov) == mv / 10 && u64::from(rv) == (mv + 5) / 10 {
        Ok(())
    } else {
        Err(format!(
            "oracle {ov}, Rust {rv}, battery {mv} mV: not floor/round of mv/10"
        ))
    }
}

/// AVG_MIN_MAX response: every (min, max, avg) value of the Rust response is the oracle's or one more.
fn avg_rounding(_c: &Case, d: &Diff) -> Result<(), String> {
    let (_, _, po, pr) = plain_pair(d)?;
    if po.len() != pr.len() || po[..8] != pr[..8] || po.len() < 14 {
        return Err("not an AVG_MIN_MAX response of equal length".into());
    }
    let mut at = 8;
    let mut changed = 0;
    while at + 8 <= po.len() && po[at] == 1 && po[at + 1] == 0x74 {
        for k in 0..3 {
            let i = at + 2 + 2 * k;
            let (a, b) = (
                u16::from_be_bytes([po[i], po[i + 1]]),
                u16::from_be_bytes([pr[i], pr[i + 1]]),
            );
            if b != a && b != a + 1 {
                return Err(format!("value {k}: oracle {a}, Rust {b}"));
            }
            changed += u32::from(b != a);
        }
        at += 8;
    }
    (changed > 0 && po[at..].iter().all(|&b| b == 0) && po[at..] == pr[at..])
        .then_some(())
        .ok_or_else(|| "no rounded value / trailing bytes differ".into())
}

/// Identical but for the path-length byte's hash-size bits: Rust 2-byte hashes (prefs `hash_mode:1`),
/// upstream 1-byte (default `path_hash_mode` 0, proved by `get path.hash.mode` in `sensor/cli-local`).
fn hash_mode(c: &Case, d: &Diff) -> Result<(), String> {
    let (Some(o), Some(r)) = (d.o.first(), d.r.first()) else {
        return Err("not a pair".into());
    };
    let at = 1 + if o.raw[0] & 3 == 0 || o.raw[0] & 3 == 3 {
        4
    } else {
        0
    };
    if o.raw.len() != r.raw.len() || o.raw[at] != 0 || r.raw[at] != 0x40 {
        return Err("path_len bytes are not 0x00 / 0x40 with an empty path".into());
    }
    let (mut a, mut b) = (o.canon.clone(), r.canon.clone());
    let pos = at * 2;
    if a.len() < pos + 2 || b.len() < pos + 2 {
        return Err("short".into());
    }
    a.replace_range(pos..pos + 2, "xx");
    b.replace_range(pos..pos + 2, "xx");
    // The transport code covers the payload, which is equal: it must be equal too unless masked.
    if a != b {
        return Err("differs beyond the hash-size bits".into());
    }
    c.rust_prefs()
        .contains("hash_mode:1")
        .then_some(())
        .ok_or_else(|| "Rust prefs do not have hash_mode:1".into())
}

fn texts(d: &Diff) -> Vec<String> {
    d.o.iter()
        .map(|f| {
            f.plain
                .as_ref()
                .map(|p| {
                    String::from_utf8_lossy(&p[5..])
                        .trim_end_matches('\0')
                        .to_string()
                })
                .unwrap_or_default()
        })
        .collect()
}

/// Telemetry reply: the oracle's has `01 74 00 00` (0 V) first, the Rust one omits that record; the
/// rest (MCU temperature) is identical, shifted.
fn no_voltage_field(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, _, po, pr) = plain_pair(d)?;
    let zero = battery_at(c, o.t) == 0;
    let mut want = po[..4].to_vec();
    want.extend_from_slice(&po[8..]);
    want.extend_from_slice(&[0, 0, 0, 0]);
    (zero && po[4..8] == [1, 0x74, 0, 0] && want == pr)
        .then_some(())
        .ok_or_else(|| "not just the voltage record removed".into())
}

/// The Rust sensor has no battery reading: the oracle's extra frames are all battery alerts (TXT to a
/// client with `Battery is ...`), triggered by the 0 mV the inputs set.
fn no_battery_alerts(c: &Case, d: &Diff) -> Result<(), String> {
    let zero = c.input()["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["ev"] == "battery" && e["mv"] == 0);
    let ok = zero && d.o.len() == 1 && d.o[0].ptype == 2 && texts(d)[0].starts_with("Battery is ");
    ok.then_some(())
        .ok_or_else(|| format!("not a battery alert after a 0 mV reading: {:?}", texts(d)))
}

/// The oracle re-broadcasts the second flood advert (path grown by its own hash); the Rust sensor does
/// not: it refused `set repeat on`, and `get repeat` answers `off`.
fn never_forwards(c: &Case, d: &Diff) -> Result<(), String> {
    let f = d.o.first().ok_or("no oracle frame")?;
    let rx: Vec<Vec<u8>> = c.input()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ev"] == "rx")
        .map(|e| unhex(&e["frame"]))
        .collect();
    let fwd = rx.iter().any(|x| {
        x[0] == f.raw[0]
            && x[1] == 1
            && f.raw[1] == 2
            && f.raw[2..3] == x[2..3]
            && f.raw[4..] == x[3..]
    });
    let repeat_off = c
        .run
        .out
        .iter()
        .filter(|e| e["ev"] == "cli")
        .any(|e| unhex(&e["reply"]) == b"> off");
    (f.ptype == 4 && fwd && repeat_off)
        .then_some(())
        .ok_or_else(|| "not a forwarded advert, or `get repeat` is not off".into())
}

/// Own adverts: the same number on both sides; Rust's first is 10.5 s after boot (the oracle's 16 s), the
/// later ones every 2 minutes as upstream's (within the tick grid); same key and type. The Rust prefs
/// carry `adv_int:1`.
fn advert_match(c: &Case, d: &Diff) -> Result<(), String> {
    let grid = c.input()["grid"].as_u64().unwrap_or(1000);
    let t_end = c.input()["t_end"].as_u64().unwrap();
    if d.o.is_empty() || d.r.is_empty() {
        return Err(format!("advert counts {} / {}", d.o.len(), d.r.len()));
    }
    if !(10_000..=d.o[0].t).contains(&d.r[0].t) {
        return Err(format!("Rust boot advert at {} ms", d.r[0].t));
    }
    // After the boot advert one every 2 minutes (the oracle's drift by up to one tick each).
    // Periodic adverts count from boot (the boot advert is separate).
    let expect = |first: u64, period: u64| 1 + t_end.saturating_sub(first) / period;
    let (lo_o, hi_o) = (expect(0, 120_000 + grid + 100), expect(0, 120_000));
    let (lo_r, hi_r) = (expect(0, 120_000 + grid + 100), expect(0, 120_000));
    let (no, nr) = (d.o.len() as u64, d.r.len() as u64);
    if !(lo_o..=hi_o).contains(&no) || !(lo_r..=hi_r).contains(&nr) {
        return Err(format!(
            "advert counts {no} (want {lo_o}..={hi_o}) / {nr} (want {lo_r}..={hi_r})"
        ));
    }
    let pubk = unhex(&c.input()["self_pub"]);
    let app = |f: &Frame| (f.raw[2..34].to_vec(), f.raw[102] & 0x0f);
    for (k, (o, r)) in d.o.iter().zip(&d.r).enumerate() {
        let (a, b) = (app(o), app(r));
        if a.0 != pubk || a != b || a.1 != 4 {
            return Err("key or type differs".into());
        }
        if k > 0 && grid == 1000 && o.t.abs_diff(r.t) > WINDOW_MS {
            return Err(format!("advert {k}: {} / {} ms", o.t, r.t));
        }
    }
    Ok(())
}

/// A sole login reply (`RESP_SERVER_LOGIN_OK`, in a RESPONSE or a PATH return) that the oracle
/// does not send.
/// Narrowly: the reply answers a password login whose timestamp is above every earlier login
/// of that sender (the login mark) and at or below one of its earlier requests (the request
/// mark upstream folds into the same mark), and the event before the login is a request.
fn login_after_request(c: &Case, d: &Diff) -> Result<(), String> {
    let sole_login_ok = d.o.is_empty()
        && d.r.len() == 1
        && matches!(d.r[0].ptype, 1 | 8)
        && d.r[0].plain.as_ref().and_then(|p| p.get(d.r[0].base + 4)) == Some(&0);
    if !sole_login_ok {
        return Err(format!("not a sole login reply: {}", d.rstr));
    }
    let at = d.r[0].t;
    let rx: Vec<(u64, Vec<u8>)> = c.input()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ev"] == "rx")
        .map(|e| (e["t"].as_u64().unwrap(), unhex(&e["frame"])))
        .collect();
    let ty = |f: &[u8]| (f[0] >> 2) & 15;
    let body = |f: &[u8]| -> Vec<u8> { f[2 + usize::from(f[1] & 63)..].to_vec() };
    // The login answered: the last ANON_REQ before the reply.
    let li = rx
        .iter()
        .rposition(|(t, f)| *t <= at && ty(f) == 7)
        .ok_or("no login before the reply")?;
    let login = body(&rx[li].1);
    let sender: [u8; 32] = login[1..33].try_into().unwrap();
    let secret = *c.me.shared_secret(&sender).ok_or("secret")?.as_bytes();
    let ts = |ct: &[u8]| -> Option<u32> {
        let mut plain = vec![0u8; ct.len()];
        let n = meshcore::crypto::mac_then_decrypt(&secret, &mut plain, ct)?;
        (n >= 4).then(|| u32::from_le_bytes([plain[0], plain[1], plain[2], plain[3]]))
    };
    let login_ts = ts(&login[33..]).ok_or("login does not decrypt")?;
    if li == 0 || ty(&rx[li - 1].1) != 0 {
        return Err("the event before the login is no request".into());
    }
    let mut login_mark = 0;
    let mut req_mark = 0;
    for (_, f) in &rx[..li] {
        let p = body(f);
        match ty(f) {
            7 if p.get(1..33) == Some(&sender[..]) => {
                login_mark = login_mark.max(ts(&p[33..]).unwrap_or(0));
            }
            0 if p.get(1) == Some(&sender[0]) => {
                req_mark = req_mark.max(ts(&p[2..]).unwrap_or(0));
            }
            _ => {}
        }
    }
    (login_ts > login_mark && login_ts <= req_mark)
        .then_some(())
        .ok_or_else(|| {
            format!("login {login_ts}: login mark {login_mark}, request mark {req_mark}")
        })
}

fn sole(d: &Diff) -> (&str, &str) {
    (d.ostr.as_str(), d.rstr.as_str())
}

fn default_name(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    let pk = unhex(&c.input()["self_pub"]);
    let want = format!(
        "> Sensor-{:02X}{:02X}{:02X}{:02X}",
        pk[0], pk[1], pk[2], pk[3]
    );
    (o == "> sensor" && r == want)
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?} (want {want})"))
}
fn prefs_hash_mode(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "> 0" && r == "> 1" && c.rust_prefs().contains("hash_mode:1"))
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn prefs_radio(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    let p = c.rust_prefs();
    (o == "> 915.0,250,10,5"
        && r == "> 869.618,62.5,7,5"
        && p.contains("freq:869.6180,bw:62.5000,sf:7,cr:5"))
    .then_some(())
    .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn prefs_freq(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "> 915.0" && r == "> 869.618" && c.rust_prefs().contains("freq:869.6180"))
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn prefs_tx(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "> 20" && r == "> 22" && c.rust_prefs().contains("tx:22"))
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn prefs_af(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    // ZephCore's default airtime factor is 9; the command that follows (`set af 2`) changes it, so
    // the stored prefs cannot prove it: the reply is the first read, before any set.
    (o == "> 1.0" && r == "> 9.00")
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
/// The same number, printed with 6 decimals (ZephCore CLI) against shortest form (upstream).
fn float_format(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    let f = |s: &str| s.strip_prefix("> ").and_then(|x| x.parse::<f64>().ok());
    (f(o).is_some()
        && f(o) == f(r)
        && r.contains('.')
        && r.split('.').nth(1).is_some_and(|x| x.len() == 6))
    .then_some(())
    .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn no_magic(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "**Magic now done**" && r == "Unknown command")
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn repeat_refused(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "OK - repeat is now ON" && r == "ERR - repeat now deprecated")
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn repeat_stays_off(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "> on" && r == "> off")
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn queue_radio_airtime(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    let strip = |s: &str| s.replace("\"tx_air_secs\":1,", "\"tx_air_secs\":0,");
    (strip(o) == r)
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}
fn setperm_text(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o == "Err - invalid params" && r == "Err - bad pubkey")
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}

fn vectors() -> Value {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors/sensor.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors/sensor.json")).unwrap()
}

fn matches(a: &Allow, d: &Diff) -> bool {
    d.case.starts_with(a.case) && a.kind == d.kind && (a.what.is_empty() || a.what == d.what)
}

#[test]
fn sensor_transcripts_against_upstream() {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            let doc = vectors();
            let mut report = String::new();
            let (mut bad, mut cases) = (0, 0);
            let mut used = vec![0usize; ALLOW.len()];
            let mut used_unlogged = vec![0usize; UNLOGGED.len()];
            for v in doc["cases"].as_array().unwrap() {
                let input = &v["input"];
                let id = v["id"].as_str().unwrap();
                let t0 = std::time::Instant::now();
                let run = replay(
                    input,
                    Opts {
                        no_battery: id.contains("no-battery"),
                    },
                );
                let mut prv = unhex(&input["self_prv"]);
                prv.extend(unhex(&input["self_pub"]));
                let me = LocalIdentity::import(&prv).unwrap();
                let peers: Vec<[u8; 32]> = input["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|e| e["ev"] == "rx")
                    .map(|e| unhex(&e["frame"]))
                    .filter(|f| (f[0] >> 2) & 15 == 7)
                    .map(|f| {
                        let at = 2 + usize::from(f[1] & 63);
                        f[at + 1..at + 33].try_into().unwrap()
                    })
                    .collect();
                println!("{id}: replay {:?}", t0.elapsed());
                let case = Case { v, run, me, peers };
                cases += 1;
                for d in compare(&case) {
                    // Every allow entry that matches is tried; the first whose check passes accepts the difference.
                    let mut verdict = None;
                    let mut errs = Vec::new();
                    for (k, a) in ALLOW.iter().enumerate().filter(|(_, a)| matches(a, &d)) {
                        match (a.check)(&case, &d) {
                            Ok(()) => {
                                used[k] += 1;
                                verdict = Some(format!("allowed ({})", a.why));
                                break;
                            }
                            Err(e) => errs.push(format!("{}: {e}", a.why)),
                        }
                    }
                    if verdict.is_none() {
                        for (k, a) in UNLOGGED.iter().enumerate().filter(|(_, a)| matches(a, &d)) {
                            if (a.check)(&case, &d).is_ok() {
                                used_unlogged[k] += 1;
                                verdict = Some(format!("UNLOGGED divergence pinned ({})", a.why));
                                break;
                            }
                        }
                    }
                    let verdict = verdict.unwrap_or_else(|| {
                        bad += 1;
                        format!("FAIL {errs:?}")
                    });
                    let _ = writeln!(
                        report,
                        "{} [{}] {} {verdict}\n   oracle {:?} {:?}\n   rust   {:?} {:?}",
                        d.case,
                        d.kind,
                        d.what,
                        d.o.iter()
                            .map(|f| (f.t, f.canon.chars().take(120).collect::<String>()))
                            .collect::<Vec<_>>(),
                        d.ostr,
                        d.r.iter()
                            .map(|f| (f.t, f.canon.chars().take(120).collect::<String>()))
                            .collect::<Vec<_>>(),
                        d.rstr
                    );
                }
            }
            print!("{report}");
            println!("{cases} sessions");
            for (k, u) in used.iter().enumerate() {
                assert!(
                    *u > 0,
                    "stale allow-list entry [{}] {} {}",
                    ALLOW[k].kind,
                    ALLOW[k].case,
                    ALLOW[k].what
                );
            }
            for (k, u) in used_unlogged.iter().enumerate() {
                assert!(
                    *u > 0,
                    "stale UNLOGGED entry {} {}",
                    UNLOGGED[k].case,
                    UNLOGGED[k].what
                );
            }
            assert_eq!(bad, 0, "{bad} differences outside the allow-lists");
        })
        .unwrap()
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}
