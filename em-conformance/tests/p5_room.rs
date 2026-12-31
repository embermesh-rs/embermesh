//! Room-server conformance against ZephCore `RoomServerMesh`. Replays every session of
//! `vectors/room.json` (recorded from the real `app/RoomServerMesh.cpp` + `helpers/CommonCLI.cpp` by
//! `oracle/src/room_harness.cpp`: login guest/admin/replay/limiter, posts and ACKs, the push engine,
//! requests, KEEP_ALIVE, remote CLI, the ACL file, local CLI) into `embermesh::roles::room::RoomServerRole`
//! and compares every radio TX (canonical frames: replies decrypted with the client's key, the random
//! bytes both sides draw differently masked, matched by content within `WINDOW_MS`), every CLI reply, and
//! the ACL file bytes. A difference is accepted only through `ALLOW` (accepted differences;
//! each check re-proves the reason from the recorded data); everything else fails.
//!
//! Oracle: ZephCore only (upstream `simple_room_server` is not harnessed; the logged room differences are
//! all against ZephCore). Run: `cargo test -p em-conformance --test p5_room -- --nocapture`

mod common;

use common::kiss::{hex, unhex};
use common::room::{Opts, Run, replay};
use meshcore::identity::LocalIdentity;
use serde_json::Value;
use std::fmt::Write as _;

/// Frames that match by content may differ in time by this much.
const WINDOW_MS: u64 = 100;
/// The same for a post push. ZephCore's push timer passes one millisecond after it is due
/// (`millisHasNowPassed`), EmberMesh's when it is due. An idle tick, every 150 ms, serves the clients
/// in turn, so the millisecond adds up until another client has its turn. Outside the `hot` ranges
/// the replay ticks once a second, and there one turn is a second.
const PUSH_WINDOW_MS: u64 = 1000;
/// Pushes matched only within `PUSH_WINDOW_MS`.
const LATE_PUSHES: usize = 8;
/// How much later than ZephCore EmberMesh sends a CLI reply that floods (a deliberate difference,
/// `docs/differences.md`, "Send queue"). A reply at ZephCore's time does not match.
/// EmberMesh also waits before a direct reply to a flooded command; these vectors have none.
const FLOOD_CLI_REPLY_WAIT_MS: u64 = 600;
/// The flooded CLI replies in the vectors.
const FLOOD_CLI_REPLIES: usize = 8;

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
    if r.len() >= 13 && r[4] == 0 && r[5] == 0 && r[12] == 2 {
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
                // A post push's attempt bits are drawn per push: the order the clients are served in decides which
                // draw each push gets (the round-robin pointer moves every 150 ms), so only the type is compared.
                if ptype == 2 && plain.len() > 5 && plain[4] >> 2 == 2 {
                    plain[4] &= !3;
                }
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

impl Frame {
    /// A post pushed to a client: a signed text.
    fn is_push(&self) -> bool {
        self.ptype == 2
            && self
                .plain
                .as_ref()
                .is_some_and(|p| p.len() > 5 && p[4] >> 2 == 2)
    }

    /// A CLI reply sent as a flood.
    fn is_flood_cli_reply(&self) -> bool {
        self.ptype == 2
            && self.raw[0] & 3 <= 1
            && self
                .plain
                .as_ref()
                .is_some_and(|p| p.len() > 5 && p[4] >> 2 == 1)
    }

    /// When EmberMesh sends this frame of ZephCore's.
    fn due(&self) -> u64 {
        if self.is_flood_cli_reply() {
            self.t + FLOOD_CLI_REPLY_WAIT_MS
        } else {
            self.t
        }
    }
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
    #[allow(dead_code)]
    fn rust_prefs(&self) -> String {
        String::from_utf8_lossy(self.rust_file("/repeater/prefs.json").expect("prefs")).to_string()
    }
}

/// `late_pushes` counts the pushes outside `WINDOW_MS`, `flood_replies` ZephCore's flooded CLI replies.
fn compare(c: &Case, late_pushes: &mut usize, flood_replies: &mut usize) -> Vec<Diff> {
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
        *flood_replies += usize::from(f.is_flood_cli_reply());
        let hit = |window: u64| {
            ro.iter().position(|x| {
                x.as_ref()
                    .is_some_and(|x| x.canon == f.canon && x.t.abs_diff(f.due()) <= window)
            })
        };
        let late = || f.is_push().then(|| hit(PUSH_WINDOW_MS)).flatten();
        match hit(WINDOW_MS).or_else(late) {
            Some(k) => {
                let r = ro[k].take().expect("a frame not matched yet");
                *late_pushes += usize::from(r.t.abs_diff(f.due()) > WINDOW_MS);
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
            .filter(|(_, x)| x.ptype == f.ptype && x.t.abs_diff(f.due()) <= WINDOW_MS)
            .min_by_key(|(_, x)| x.t.abs_diff(f.due()))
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
        .find(|f| f["path"] == "/acl")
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

const DEFAULT_ROOM_NAME: &str =
    "default name Room-XXXXXXXX from the public key (no device id on the host)";
const ADMIN_PAST_LIMIT: &str = "failed-login limit: a key that is already an admin in the access \
                                list (the request decrypted with its key) is not held by a limit \
                                others spent; ZephCore 1.18.3 refuses every password until the \
                                window ends";
const DOUBLE: &str =
    "test double: QueueRadio records no RSSI/SNR; ZephCore's uptime lags one loop pass";

const ALLOW: &[Allow] = &[
    Allow {
        case: "room/",
        kind: "advert",
        what: "",
        why: DEFAULT_ROOM_NAME,
        check: advert_match,
    },
    Allow {
        case: "room/",
        kind: "near",
        what: "",
        why: DOUBLE,
        check: status_fields,
    },
    Allow {
        case: "room/",
        kind: "near",
        what: "",
        why: DEFAULT_ROOM_NAME,
        check: owner_info_name,
    },
    Allow {
        case: "room/r1",
        kind: "r_only",
        what: "",
        why: ADMIN_PAST_LIMIT,
        check: admin_past_login_limit,
    },
    Allow {
        case: "room/",
        kind: "cli",
        what: "get name",
        why: DEFAULT_ROOM_NAME,
        check: default_name,
    },
    Allow {
        case: "room/r5",
        kind: "cli",
        what: "password  ",
        why: "a password of only spaces is refused (as an empty one is, in both)",
        check: empty_password,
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

fn sole(d: &Diff) -> (&str, &str) {
    (d.ostr.as_str(), d.rstr.as_str())
}

fn pubkey(c: &Case) -> Vec<u8> {
    unhex(&c.input()["self_pub"])
}

fn rust_name(c: &Case) -> String {
    let pk = pubkey(c);
    format!("Room-{:02X}{:02X}{:02X}{:02X}", pk[0], pk[1], pk[2], pk[3])
}

fn default_name(c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    let want = format!("> {}", rust_name(c));
    (o == "> Room" && r == want)
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?} (want {want})"))
}

fn empty_password(_c: &Case, d: &Diff) -> Result<(), String> {
    let (o, r) = sole(d);
    (o.starts_with("password now:") && r == "Error: empty admin password")
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}

/// The name in an advert's app data.
fn advert_name(f: &Frame) -> Option<String> {
    let app = f.raw.get(102..)?;
    let flags = *app.first()?;
    let mut at = 1;
    if flags & 0x10 != 0 {
        at += 8;
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    if flags & 0x40 != 0 {
        at += 2;
    }
    (flags & 0x80 != 0).then(|| String::from_utf8_lossy(&app[at.min(app.len())..]).to_string())
}

/// Own adverts: ZephCore's boot advert (10 s + 500 ms) at the same time, the same key and type; the
/// name is `Room` against `Room-XXXXXXXX`.
fn advert_match(c: &Case, d: &Diff) -> Result<(), String> {
    if d.o.len() != d.r.len() || d.o.is_empty() {
        return Err(format!("advert counts {} / {}", d.o.len(), d.r.len()));
    }
    for (o, r) in d.o.iter().zip(&d.r) {
        if o.t.abs_diff(r.t) > WINDOW_MS
            || o.raw[2..34] != r.raw[2..34]
            || o.raw[2..34] != pubkey(c)[..]
        {
            return Err("time or key differs".into());
        }
        if o.raw[102] & 0x0f != 3 || r.raw[102] & 0x0f != 3 {
            return Err("not a room advert".into());
        }
        if advert_name(o).as_deref() != Some("Room") || advert_name(r) != Some(rust_name(c)) {
            return Err(format!("names {:?} / {:?}", advert_name(o), advert_name(r)));
        }
    }
    Ok(())
}

/// GET_STATUS replies: every `ServerStats` byte equal but `last_rssi`, `last_snr` (the Rust double
/// records none) and `total_up_time_secs` (ZephCore's counter lags one loop pass: at most 1 s).
fn status_fields(_c: &Case, d: &Diff) -> Result<(), String> {
    let (_, _, po, pr) = plain_pair(d)?;
    if po.len() != pr.len() || po.len() < 56 || po[4..6] != pr[4..6] {
        return Err("not a status pair".into());
    }
    let diff: Vec<usize> = (4..po.len()).filter(|&i| po[i] != pr[i]).collect();
    let up = |p: &[u8]| u32::from_le_bytes([p[24], p[25], p[26], p[27]]);
    let in_field =
        |i: usize| (10..12).contains(&i) || (46..48).contains(&i) || (24..28).contains(&i);
    if diff.is_empty() || !diff.iter().all(|&i| in_field(i)) {
        return Err(format!("differs outside rssi/snr/uptime: {diff:?}"));
    }
    (up(po).abs_diff(up(pr)) <= 1)
        .then_some(())
        .ok_or_else(|| "uptime differs by more than 1 s".into())
}

/// OWNER_INFO / name replies: the same text but for the default name.
fn owner_info_name(c: &Case, d: &Diff) -> Result<(), String> {
    let (_, _, po, pr) = plain_pair(d)?;
    let text = |p: &[u8]| {
        String::from_utf8_lossy(&p[4..])
            .trim_end_matches('\0')
            .to_string()
    };
    let (o, r) = (text(po), text(pr));
    let want = o.replace("\nRoom\n", &format!("\n{}\n", rust_name(c)));
    // The CLI reply `> Room` (remote `get name`) is the other shape.
    let want2 = o.replace("> Room", &format!("> {}", rust_name(c)));
    (r == want || r == want2)
        .then_some(())
        .ok_or_else(|| format!("{o:?} / {r:?}"))
}

/// A sole admin login reply the oracle does not send: an admin's password login after at least
/// four other logins in the 180 s before it (the failed-login limit ZephCore holds every
/// password to).
fn admin_past_login_limit(c: &Case, d: &Diff) -> Result<(), String> {
    let r = match (d.o.as_slice(), d.r.as_slice()) {
        ([], [r]) => r,
        _ => return Err("not a sole Rust frame".into()),
    };
    let reply = r
        .plain
        .as_ref()
        .and_then(|p| p.get(r.base..))
        .ok_or("no plaintext")?;
    if !matches!(r.ptype, 1 | 8) || reply.get(4) != Some(&0) || reply.get(6) != Some(&1) {
        return Err("not an admin login reply".into());
    }
    let logins: Vec<(u64, Vec<u8>)> = c.input()["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ev"] == "rx" && e["t"].as_u64().unwrap() <= r.t)
        .map(|e| (e["t"].as_u64().unwrap(), unhex(&e["frame"])))
        .filter(|(_, f)| (f[0] >> 2) & 15 == 7)
        .collect();
    let (t, f) = logins.last().ok_or("no login before the reply")?;
    let at = 2 + usize::from(f[1] & 63);
    let sender = &f[at + 1..at + 33];
    let others = logins
        .iter()
        .filter(|(u, g)| {
            let a = 2 + usize::from(g[1] & 63);
            *u + 180_000 > *t && &g[a + 1..a + 33] != sender
        })
        .count();
    (others >= 4)
        .then_some(())
        .ok_or_else(|| format!("only {others} other logins in the 180 s before"))
}

fn vectors() -> Value {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors/room.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors/room.json")).unwrap()
}

fn matches(a: &Allow, d: &Diff) -> bool {
    d.case.starts_with(a.case) && a.kind == d.kind && (a.what.is_empty() || a.what == d.what)
}

#[test]
fn room_transcripts_against_zephcore() {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            let doc = vectors();
            let mut report = String::new();
            let (mut bad, mut cases) = (0, 0);
            let (mut late_pushes, mut flood_replies) = (0, 0);
            let mut used = vec![0usize; ALLOW.len()];
            let mut used_unlogged = vec![0usize; UNLOGGED.len()];
            for v in doc["cases"].as_array().unwrap() {
                let input = &v["input"];
                let id = v["id"].as_str().unwrap();
                let t0 = std::time::Instant::now();
                let run = replay(
                    input,
                    Opts {
                        trust_clock: id.contains("r6"),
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
                if std::env::var("ROOMDBG").is_ok_and(|v| id.contains(&v)) {
                    for (name, evs) in [
                        ("oracle", v["expect"]["out"].as_array().unwrap().clone()),
                        ("rust", case.run.out.clone()),
                    ] {
                        for f in case.frames(&evs) {
                            println!(
                                "DBG {name} {} {}",
                                f.t,
                                f.canon.chars().take(90).collect::<String>()
                            );
                        }
                    }
                }
                for d in compare(&case, &mut late_pushes, &mut flood_replies) {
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
            assert_eq!(late_pushes, LATE_PUSHES, "pushes in another turn");
            assert_eq!(flood_replies, FLOOD_CLI_REPLIES, "flooded CLI replies");
        })
        .unwrap()
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}

/// Artifacts the oracle has no counterpart for: the `/repeater/acl_ts` sidecar and the
/// default-password boot warning exist only in the Rust role, and posts are RAM-only on both sides.
#[test]
fn rust_only_artifacts_and_ram_only_posts() {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            let doc = vectors();
            let find = |id: &str| {
                doc["cases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["id"] == id)
                    .unwrap()
                    .clone()
            };
            let c = find("room/r2-posts-push");
            let run = replay(&c["input"], Opts { trust_clock: true });
            // Boot warning on the console while the admin password is the default.
            assert!(
                run.boot_console.contains("admin password is the default"),
                "{:?}",
                run.boot_console
            );
            // Per-client last timestamps persisted beside the ACL; the oracle has no such file.
            let ts = run
                .files
                .iter()
                .find(|f| f.0 == "/repeater/acl_ts")
                .unwrap_or_else(|| {
                    panic!(
                        "acl_ts not written: {:?}",
                        run.files
                            .iter()
                            .map(|f| (f.0.clone(), f.1.len()))
                            .collect::<Vec<_>>()
                    )
                });
            assert!(!ts.1.is_empty());
            assert!(
                c["expect"]["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|f| f["path"] != "/repeater/acl_ts")
            );
            // Posts are in RAM only on both sides: the only files are the ACL (and prefs / identity / sidecar).
            let oracle: Vec<&str> = c["expect"]["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["path"].as_str().unwrap())
                .collect();
            assert_eq!(oracle, ["/acl"]);
            let rust: Vec<&str> = run.files.iter().map(|f| f.0.as_str()).collect();
            assert!(
                rust.iter().all(|p| [
                    "/repeater/acl",
                    "/repeater/acl_ts",
                    "/repeater/prefs.json",
                    "/repeater/_main.id"
                ]
                .contains(p)),
                "{rust:?}"
            );
            // The empty admin password is refused: `password` with no argument is not accepted.
            let c = find("room/r5-cli-local");
            let run = replay(&c["input"], Opts { trust_clock: false });
            let cmds: Vec<&str> = c["input"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["ev"] == "cli")
                .map(|e| e["cmd"].as_str().unwrap())
                .collect();
            let k = cmds.iter().position(|c| *c == "password  ").unwrap();
            let rc: Vec<String> = run
                .out
                .iter()
                .filter(|e| e["ev"] == "cli")
                .map(|e| String::from_utf8_lossy(&unhex(&e["reply"])).to_string())
                .collect();
            let oc: Vec<String> = c["expect"]["out"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["ev"] == "cli")
                .map(|e| String::from_utf8_lossy(&unhex(&e["reply"])).to_string())
                .collect();
            println!("`password` (empty): oracle {:?}, Rust {:?}", oc[k], rc[k]);
            assert!(
                oc[k].starts_with("password now:"),
                "ZephCore sets the empty password"
            );
            assert!(
                rc[k].starts_with("Err"),
                "an empty admin password must be refused: {:?}",
                rc[k]
            );
        })
        .unwrap()
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}
