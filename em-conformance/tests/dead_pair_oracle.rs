//! The Rust request filter against ZephCore's own `helpers/FwdFilter.cpp` (1.19.2), compiled
//! with the host `g++` and driven with the same pseudo-random operation sequence: requests,
//! replies, hourly ticks, `filter` commands, saves and loads. Every result, counter, reply text,
//! stored byte and final slot must match.
//!
//! The ZephCore tree is `ZEPHCORE_UPSTREAM` (as for `p3_cli`). A tree older than 1.19.2 has
//! another `FwdFilter`: the test then says so and passes without comparing.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use embermesh::ext::dead_pair::{BLOB_MAX, DeadPairFilter, REPLY_CAP, SLOTS};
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

fn zephcore_helpers() -> Option<PathBuf> {
    let zc = std::env::var("ZEPHCORE_UPSTREAM")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../zephcore"))
        .join("zephcore");
    let h = std::fs::read_to_string(zc.join("helpers/FwdFilter.h")).ok()?;
    h.contains("RQ_SLOTS").then_some(zc)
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
                want.push(format!(
                    "S 1 {}",
                    if b.is_empty() { String::new() } else { hex(&b) }
                ));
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
    let Some(zc) = zephcore_helpers() else {
        eprintln!(
            "ZEPHCORE_UPSTREAM is older than 1.19.2 (no sweeper rule in FwdFilter): not compared"
        );
        return;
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
        let mut ch = Command::new(&exe)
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
        let got = String::from_utf8(out.stdout).unwrap();
        let got: Vec<&str> = got.lines().collect();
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
