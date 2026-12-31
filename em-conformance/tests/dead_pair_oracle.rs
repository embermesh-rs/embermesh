//! The Rust request filter against ZephCore's own `helpers/FwdFilter.cpp` (1.19.2), compiled
//! with the host `g++` and driven with the same pseudo-random operation sequence: requests,
//! replies, hourly ticks, `filter` commands, saves and loads. Every result, counter, reply text,
//! stored byte and final slot must match. The one accepted difference is the stored streak age of
//! a live pair that is older than the minute clock can hold ([`zephcore_blob`]).
//!
//! The ZephCore tree is `ZEPHCORE_UPSTREAM`, else `zephcore` beside this repository. It has to be
//! 1.19.2 or later: with an older tree, or a `ZEPHCORE_UPSTREAM` that is not one, the tests fail.
//! They are skipped only when the variable is not set and there is no tree beside the repository.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use embermesh::ext::dead_pair::{
    ANSWERED_SPAN_MIN, BLOB_MAX, DeadPairFilter, F_ANSWERED, F_DEAD, F_SPAN, F_USED, HDR_SIZE,
    REC_SIZE, REPLY_CAP, SLOTS, SPAN_MIN,
};
use meshcore::packet::Packet;

const SELF: u8 = 0x42;
/// Targets of the runs made for sweepers: few requesters, many targets.
const SWEEP_NDST: u64 = 40;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

/// The ZephCore sources in `named` (`ZEPHCORE_UPSTREAM`), else in `beside`; `None` without a tree.
/// Panics on a tree without the sweeper rule.
fn zephcore_in(named: Option<PathBuf>, beside: PathBuf) -> Option<PathBuf> {
    let tree = match named {
        Some(p) => p,
        None if beside.exists() => beside,
        None => return None,
    };
    let zc = tree.join("zephcore");
    let h = std::fs::read_to_string(zc.join("helpers/FwdFilter.h")).unwrap_or_else(|e| {
        panic!(
            "no helpers/FwdFilter.h in the ZephCore tree {}: {e}",
            tree.display()
        )
    });
    assert!(
        h.contains("RQ_SLOTS"),
        "the ZephCore tree {} is older than 1.19.2 (no sweeper rule in FwdFilter): set \
         ZEPHCORE_UPSTREAM to a newer one",
        tree.display()
    );
    Some(zc)
}

/// The harness built from the ZephCore tree; `None`, with a note, without a tree.
fn harness() -> Option<&'static Path> {
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    EXE.get_or_init(|| {
        let beside = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../zephcore");
        let named = std::env::var_os("ZEPHCORE_UPSTREAM").map(PathBuf::from);
        let Some(zc) = zephcore_in(named, beside) else {
            eprintln!("no ZephCore tree (ZEPHCORE_UPSTREAM): not compared");
            return None;
        };
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dead_pair_oracle");
        std::fs::create_dir_all(&tmp).unwrap();
        let exe = tmp.join("harness");
        let harness =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/dead_pair_harness.cpp");
        let st = Command::new("g++")
            .args(["-std=c++17", "-O1", "-w"])
            .arg(format!("-I{}", zc.display()))
            .arg(format!("-I{}", zc.join("include").display()))
            .arg(format!("-I{}", zc.join("helpers").display()))
            .arg(&harness)
            .arg(zc.join("helpers/FwdFilter.cpp"))
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("g++ not available");
        assert!(st.success(), "the harness did not build");
        Some(exe)
    })
    .as_deref()
}

/// Runs `input` through ZephCore's filter; the lines it prints.
fn run_zephcore(exe: &Path, input: String) -> Vec<String> {
    let mut ch = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut si = ch.stdin.take().unwrap();
    let t = std::thread::spawn(move || {
        use std::io::Write as _;
        si.write_all(input.as_bytes()).unwrap();
    });
    let out = ch.wait_with_output().unwrap();
    t.join().unwrap();
    assert!(out.status.success());
    let out = String::from_utf8(out.stdout).unwrap();
    out.lines().map(String::from).collect()
}

/// What ZephCore stores for the table that `f` stored as `ours` at `now`. ZephCore stores every
/// streak age as the clock has it. EmberMesh stores the span instead (docs/differences.md) for a live
/// pair with a latched span whose age has wrapped, and for a live pair, latched or not, whose age is
/// within two hours of the wrap. Nothing else may differ, and nothing else is changed here.
fn zephcore_blob(f: &DeadPairFilter, ours: &[u8], now: u16) -> Vec<u8> {
    let mut b = ours.to_vec();
    let used = (0..SLOTS)
        .map(|i| f.slot(i))
        .filter(|s| s.flags & F_USED != 0);
    for (k, s) in used.enumerate() {
        let span = if s.flags & F_ANSWERED != 0 {
            ANSWERED_SPAN_MIN
        } else {
            SPAN_MIN
        };
        let age = now.wrapping_sub(s.t_streak);
        let latched = s.flags & F_SPAN != 0;
        let near_wrap = age >= u16::MAX - 120 && (latched || s.streak > 0);
        if s.flags & F_DEAD == 0 && ((latched && age < span) || near_wrap) {
            let at = HDR_SIZE + k * REC_SIZE + 9;
            assert_eq!(b[at..at + 2], span.to_le_bytes(), "pair {k}");
            b[at..at + 2].copy_from_slice(&age.to_le_bytes());
        }
    }
    b
}

fn hex(b: &[u8]) -> String {
    if b.is_empty() {
        return "-".into();
    }
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

fn packet(route: u8, ty: u8, len: u8, payload: &[u8]) -> Packet {
    let mut p = Packet::new();
    p.header = route | (ty << meshcore::consts::PH_TYPE_SHIFT);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = len;
    p
}

fn state(f: &DeadPairFilter) -> String {
    let last = f.last_slot().map_or(-1, |s| {
        (0..SLOTS).find(|&i| std::ptr::eq(f.slot(i), s)).unwrap() as i32
    });
    format!(
        "= {} {} {} {} {} {} {} {} {} {} {}",
        f.num_used(),
        f.num_dead(),
        i32::from(f.dirty()),
        i32::from(f.urgent()),
        f.refused_req(),
        f.refused_anon(),
        f.probes(),
        f.timed_out(),
        last,
        f.refused_sweep(),
        i32::from(f.last_swept())
    )
}

/// Builds the operations (as the harness reads them) and replays them into the Rust filter,
/// returning both.
fn script(seed: u64, ops: usize, nreq: u64, ndst: u64, reply_pct: u64) -> (String, Vec<String>) {
    let mut rng = Rng(seed);
    let mut f = DeadPairFilter::new();
    let mut input = String::new();
    let mut want = Vec::new();
    let mut now: u16 = if rng.chance(2) { 0xFF00 } else { 0 };
    let wide = nreq > 10;
    let mut enabled = true;
    let mut sweep = true;
    let mut snapshot: Vec<u8> = Vec::new();
    let lines = [
        "filter",
        "filter status",
        "filter dead",
        "filter top",
        "filter on",
        "filter off",
        "filter  dead ",
        "filter bogus",
        "filters",
        "get filter",
        "filter",
        "filter dead",
        "filter top",
        "filter sweepers on",
        "filter sweepers off",
        "filter sweepers",
    ];
    for _ in 0..ops {
        let step = match rng.below(600) {
            0..=149 => rng.below(4) as u16,
            150..=580 => 5 + rng.below(25) as u16,
            581..=596 => rng.below(400) as u16,
            _ => rng.below(12_000) as u16,
        };
        // A sweeper is only held when it asks again within the hour.
        now = now.wrapping_add(if ndst == SWEEP_NDST { step / 5 } else { step });
        let route = [1u8, 1, 1, 0, 2, 3][rng.below(6) as usize];
        let pick = |rng: &mut Rng, n: u64| -> u8 {
            if rng.chance(12) {
                SELF
            } else {
                (rng.below(n) * 3) as u8
            }
        };
        match rng.below(100) {
            0..=54 => {
                // A request.
                let ty = [0u8, 0, 7, 7, 7][rng.below(5) as usize]; // REQ or ANON_REQ
                let len = match rng.below(12) {
                    0 => 0u8,
                    1 => 1,
                    2 => 2,
                    3 => 32,
                    4 => 33,
                    5 => 34,
                    _ => 40,
                };
                let mut pl = [0u8; 40];
                for b in pl.iter_mut() {
                    *b = rng.next() as u8;
                }
                pl[0] = pick(&mut rng, ndst);
                pl[1] = pick(&mut rng, nreq);
                if ty == 7 && !wide {
                    pl[2] = 0;
                    pl[3] = rng.below(2) as u8;
                    pl[4] = 0;
                }
                let enforce = !rng.chance(8);
                let p = packet(route, ty, len, &pl);
                let r = f.on_request(&p, now, enforce, SELF, sweep);
                input += &format!(
                    "Q {route} {ty} {len} {} {now} {} {}\n",
                    hex(&pl),
                    u8::from(enforce),
                    u8::from(sweep)
                );
                want.push(format!("Q {}", u8::from(r)));
            }
            r if r >= 55 && r < 55 + reply_pct => {
                // A packet that may be a reply.
                let ty = [1u8, 8, 2, 3, 0, 4, 5][rng.below(7) as usize]; // RESPONSE PATH TXT ACK REQ ADVERT GRP
                let len = [0u8, 1, 2, 20][rng.below(4) as usize];
                let mut pl = [0u8; 8];
                pl[0] = pick(&mut rng, nreq);
                pl[1] = pick(&mut rng, ndst);
                let p = packet(route, ty, len, &pl);
                f.note_reply(&p, now);
                input += &format!("P {route} {ty} {len} {} {now}\n", hex(&pl));
                want.push("P".into());
            }
            r if r < 55 + reply_pct + 7 => {
                f.hourly(now);
                input += &format!("H {now}\n");
                want.push("H".into());
            }
            r if r < 55 + reply_pct + 7 + 8 => {
                let line = lines[rng.below(lines.len() as u64) as usize];
                if rng.chance(30) {
                    enabled = !enabled;
                }
                if rng.chance(30) {
                    sweep = !sweep;
                }
                let mut out = heapless::String::<REPLY_CAP>::new();
                let c = f.command(line.as_bytes(), &mut out, REPLY_CAP, now, enabled, sweep);
                input += &format!("C {now} {} {} {line}\n", u8::from(enabled), u8::from(sweep));
                want.push(format!("C {} {}", c as u8, out.as_str()));
            }
            r if r < 55 + reply_pct + 7 + 8 + 2 => {
                let b = f.save_to_vec::<BLOB_MAX>(now);
                snapshot = b.to_vec();
                input += &format!("S {now}\n");
                want.push(format!("S 1 {}", hex(&zephcore_blob(&f, &b, now))));
            }
            r if r < 55 + reply_pct + 7 + 8 + 4 && !snapshot.is_empty() && rng.chance(12) => {
                let mut b = snapshot.clone();
                match rng.below(5) {
                    0 if !b.is_empty() => {
                        let i = rng.below(b.len() as u64) as usize;
                        b[i] ^= 1 << rng.below(8);
                    }
                    1 if !b.is_empty() => {
                        b.pop();
                    }
                    2 => b.push(0),
                    _ => {}
                }
                let ok = f.load_from_slice(&b, now);
                input += &format!("L {now} {}\n", hex(&b));
                want.push(format!("L {}", u8::from(ok)));
            }
            _ => {
                f.clear_counters();
                f.mark_saved();
                input += "Z\n";
                want.push("Z".into());
            }
        }
        let s = state(&f);
        want.push(s);
    }
    for i in 0..SLOTS {
        let s = f.slot(i);
        want.push(format!(
            "slot {i} {:02x}{:02x}{:02x}{:02x} {} {} {} {} {} {} {} {}",
            s.key[0],
            s.key[1],
            s.key[2],
            s.key[3],
            s.dst,
            s.flags,
            s.streak,
            s.rate,
            s.refused,
            s.t_streak,
            s.t_fwd,
            s.t_use
        ));
    }
    (input, want)
}

#[test]
fn matches_zephcores_fwdfilter() {
    let Some(exe) = harness() else {
        return;
    };
    let mut total_refused = 0;
    let mut total_swept = 0;
    // Few pairs asking often (so holds happen), a handful, many (so the table fills), and few
    // requesters with many targets (so there are sweepers).
    for (seed, nreq, ndst, reply_pct) in (1..=48u64).map(|s| {
        let (nreq, ndst) = [(2, 2), (5, 4), (60, 60), (3, SWEEP_NDST)][((s + s / 4) % 4) as usize];
        (
            s.wrapping_mul(0x9E37_79B9_7F4A_7C15),
            nreq,
            ndst,
            // Replies clear sweepers, so those runs have few.
            if ndst == SWEEP_NDST {
                1
            } else {
                [1, 4, 12, 25][(s % 4) as usize]
            },
        )
    }) {
        let (input, want) = script(seed, 6_000, nreq, ndst, reply_pct);
        let refused = want.iter().filter(|l| *l == "Q 1").count();
        total_refused += refused;
        // A request the sweeper rule refused: its result, then a state with `last_swept` set.
        total_swept += want
            .windows(2)
            .filter(|w| w[0] == "Q 1" && w[1].ends_with(" 1"))
            .count();
        let got = run_zephcore(exe, input);
        assert_eq!(got.len(), want.len(), "seed {seed:x}: line count");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "seed {seed:x}, line {i}");
        }
    }
    assert!(
        total_refused > 150,
        "the script must reach dead pairs ({total_refused})"
    );
    assert!(
        total_swept > 150,
        "the script must reach sweepers ({total_swept})"
    );
}

/// The accepted difference, on ZephCore itself, for a pair that was never answered and for one that
/// was: asked every 6.5 days, it has its eighth request 45 days after the first. Saved once the clock
/// has wrapped past the first one and loaded again, ZephCore takes the pair for a young one, and
/// EmberMesh does not.
#[test]
fn zephcore_forgets_a_wrapped_streak_at_a_restart() {
    let Some(exe) = harness() else {
        return;
    };
    let mut pl = [0u8; 20];
    pl[..2].copy_from_slice(&[0x80, 0xB1]);
    let request = packet(1, 0, 20, &pl);
    let mut reply_pl = [0u8; 20];
    reply_pl[..2].copy_from_slice(&[0xB1, 0x80]);
    let ask = |t: u16| format!("Q 1 0 20 {} {t} 1 1\n", hex(&pl));
    // What each of the two stores at `now`, checked against ZephCore after the same `input`. They
    // must differ: the accepted difference is reached.
    let stored = |f: &DeadPairFilter, input: &str, now: u16| {
        let ours = f.save_to_vec::<BLOB_MAX>(now).to_vec();
        let theirs = zephcore_blob(f, &ours, now);
        assert_ne!(ours, theirs, "at {now}");
        let out = run_zephcore(exe, format!("{input}S {now}\n"));
        assert!(out.contains(&format!("S 1 {}", hex(&theirs))), "at {now}");
        (ours, theirs)
    };
    // The dead pairs in ZephCore after a restart with `blob` and the next request.
    let dead_after_load = |blob: &[u8]| {
        let out = run_zephcore(exe, format!("L 0 {}\n", hex(blob)) + &ask(5));
        assert_eq!(out[0], "L 1");
        out[3].split(' ').nth(2).unwrap().to_string()
    };
    for answered in [false, true] {
        let mut f = DeadPairFilter::new();
        let mut input = String::new();
        if answered {
            f.on_request(&request, 0, true, SELF, true);
            f.note_reply(&packet(1, 1, 20, &reply_pl), 0);
            input += &ask(0);
            input += &format!("P 1 1 20 {} 0\n", hex(&reply_pl));
        }
        for k in 0..8u16 {
            let t = k * 9_360;
            assert!(!f.on_request(&request, t, true, SELF, true));
            input += &ask(t);
        }
        assert_eq!(f.slot(0).flags & F_ANSWERED != 0, answered);

        // 100 minutes after the last request: 84 minutes on the clock.
        let (ours, theirs) = stored(&f, &input, 84);
        assert_eq!(dead_after_load(&theirs), "0", "answered {answered}");
        assert_eq!(dead_after_load(&ours), "1", "answered {answered}");
        let mut g = DeadPairFilter::new();
        assert!(g.load_from_slice(&ours, 0));
        g.on_request(&request, 5, true, SELF, true);
        assert_eq!(g.num_dead(), 1, "answered {answered}");

        // At the last request, 15 minutes before the wrap; then a run of 10 minutes from what
        // ZephCore stored, which has no latched span.
        let (_, near) = stored(&f, &input, 65_520);
        let mut g = DeadPairFilter::new();
        assert!(g.load_from_slice(&near, 0));
        assert_eq!(g.slot(0).flags & F_SPAN, 0);
        stored(&g, &format!("L 0 {}\n", hex(&near)), 10);
    }
}

/// Only a machine without any ZephCore tree skips the comparison.
#[test]
fn a_tree_without_the_sweeper_rule_fails() {
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dead_pair_trees");
    let none = tmp.join("none");
    let (empty, old, new) = (tmp.join("empty"), tmp.join("old"), tmp.join("new"));
    std::fs::create_dir_all(&empty).unwrap();
    for (tree, text) in [(&old, "class FwdFilter {"), (&new, "int RQ_SLOTS = 16;")] {
        std::fs::create_dir_all(tree.join("zephcore/helpers")).unwrap();
        std::fs::write(tree.join("zephcore/helpers/FwdFilter.h"), text).unwrap();
    }
    let fails = |named: Option<&PathBuf>, beside: &PathBuf| {
        std::panic::catch_unwind(|| zephcore_in(named.cloned(), beside.clone())).is_err()
    };
    assert_eq!(zephcore_in(None, none.clone()), None);
    assert_eq!(zephcore_in(None, new.clone()), Some(new.join("zephcore")));
    assert_eq!(
        zephcore_in(Some(new.clone()), old.clone()),
        Some(new.join("zephcore"))
    );
    for tree in [&empty, &old] {
        assert!(fails(None, tree), "{}", tree.display());
    }
    for tree in [&none, &empty, &old] {
        assert!(fails(Some(tree), &none), "{}", tree.display());
        assert!(fails(Some(tree), &new), "{}", tree.display());
    }
}
