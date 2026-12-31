//! Conformance against ZephCore's real C++: `get cad.stats` formatter (differential, random and
//! directed scripts through the real `CadController.cpp` + the extracted `formatCadStatus` text) and the
//! RX duty-cycle window math (extracted `startReceive` arithmetic, swept), and the listen-before-talk
//! slot width, CAD length and `get lbt.stats` radio text (extracted, swept). Host g++ only; nothing is
//! installed and the ZephCore tree is read-only. Source of the expected bytes: ZephCore C++ (independent).
#![allow(missing_docs)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use em_radio::ModemConfig;
use em_radio::cad::{CAD_STATS_DECAY_PROBES, CadState, PendingOutcome, format_cad_status};
use em_radio::lbt::{LbtCounters, format_lbt_counters};
use em_radio::timing::{dc_window, lbt_cad_symbols_for, lbt_slot_ms};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}
fn zc() -> PathBuf {
    let p = std::env::var("ZEPHCORE_UPSTREAM")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root().join("../../zephcore"));
    p.join("zephcore")
}

/// Text of the item starting at the line holding `marker`, through its matching closing brace.
fn extract(src: &str, marker: &str) -> String {
    let start = src
        .find(marker)
        .unwrap_or_else(|| panic!("ZephCore no longer contains `{marker}`"));
    let ls = src[..start].rfind('\n').map_or(0, |i| i + 1);
    let (mut depth, mut seen) = (0i32, false);
    for (i, ch) in src[ls..].char_indices() {
        match ch {
            '{' => {
                depth += 1;
                seen = true;
            }
            '}' => {
                depth -= 1;
                if seen && depth == 0 {
                    return src[ls..ls + i + 1].to_string();
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces after `{marker}`");
}

fn build(name: &str, extra: &[(&str, String)]) -> PathBuf {
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("p5c_oracle")
        .join(name);
    std::fs::create_dir_all(&tmp).unwrap();
    for (f, t) in extra {
        std::fs::write(tmp.join(f), t).unwrap();
    }
    let h = root().join("tests/oracle_p5c");
    let src =
        std::fs::read_to_string(zc().join("adapters/radio/LoRaRadio.cpp")).expect("ZephCore tree");
    let _ = &src;
    let exe = tmp.join("harness");
    let st = Command::new("g++")
        .args(["-std=c++17", "-O1", "-w", "-DINT8_MIN_=0"])
        .arg(format!("-I{}", tmp.display()))
        .arg(format!("-I{}", h.join("stub").display()))
        .arg(format!("-I{}", zc().join("adapters/radio").display()))
        .arg(format!(
            "-DCAD_CONTROLLER_CPP=\"{}\"",
            zc().join("adapters/radio/CadController.cpp").display()
        ))
        .arg(h.join(format!("{name}.cpp")))
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("g++ not available");
    assert!(st.success(), "g++ failed for {name}");
    exe
}

fn run(exe: &Path, input: &str) -> String {
    let mut ch = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut si = ch.stdin.take().unwrap();
    let inp = input.to_string();
    let t = std::thread::spawn(move || {
        si.write_all(inp.as_bytes()).unwrap();
    });
    let out = ch.wait_with_output().unwrap();
    t.join().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

struct Lcg(u64);
impl Lcg {
    fn n(&mut self, m: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % m
    }
}

fn cad_exe() -> PathBuf {
    static ONCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(cad_exe_build).clone()
}

fn cad_exe_build() -> PathBuf {
    let src =
        std::fs::read_to_string(zc().join("adapters/radio/LoRaRadio.cpp")).expect("ZephCore tree");
    let f = extract(&src, "int LoRaRadio::formatCadStatus").replace("LoRaRadio::", "R::");
    build("cad_harness", &[("fmt_extract.inc", f)])
}

/// Apply one script line to the Rust side; returns the expected oracle output line, if the op prints.
fn apply(s: &mut CadState, line: &str) -> Option<String> {
    let mut it = line.split_whitespace();
    let op = it.next().unwrap();
    let a: Vec<i64> = it.map(|x| x.parse().unwrap()).collect();
    match op {
        "hw" => {
            let h = s.ctl.hw_mut();
            h.base = a[0] as u8;
            h.pmin = a[1] as u8;
            h.pmax = a[2] as u8;
        }
        "cadrx" => s.probe_supported = a[0] != 0,
        "sym" => s.symbols = a[0] as u8,
        "cfg" => s
            .ctl
            .configure(a[0] != 0, a[1] as i8, a[2] as u8, a[3] as u8),
        "probe" => s.ctl.record_probe(a[0] as i8, a[1] != 0),
        "pend" => s.ctl.set_pending(a[0] as i8, a[1]),
        "res" => s.ctl.resolve_pending(match a[0] {
            1 => PendingOutcome::Packet,
            2 => PendingOutcome::Timeout,
            _ => PendingOutcome::Unresolved,
        }),
        "adapt" => s.ctl.adapt(),
        "relax" => {
            return Some(format!(
                "relax {}",
                i32::from(s.ctl.relax_on_tx_starvation())
            ));
        }
        "decay" => s.ctl.decay_stats(),
        "reset" => s.ctl.reset_stats(),
        "visit" => s.ctl.begin_visit(a[0] != 0),
        "endvisit" => s.ctl.end_visit(),
        "pick" => return Some(format!("pick {}", s.ctl.pick_probe_level())),
        "burst" => {
            let b = &mut s.bursts;
            b.bursts = a[0] as u32;
            b.spread_sum = a[1] as u32;
            b.degenerate = a[2] as u32;
            b.reads_ok = a[3] as u32;
            b.reads_busy = a[4] as u32;
            b.abandoned = a[5] as u32;
            b.dc_blocked = a[6] as u32;
        }
        "fmt" => {
            let cap = a[0] as usize;
            let mut o = String::new();
            assert!(format_cad_status(s, &mut o, cap));
            if zc_has_1_18_3_cad_fields() {
                // Rendered whole, so the 1.18.3 fields go in before the cap cuts the text.
                let mut full = String::new();
                assert!(format_cad_status(s, &mut full, usize::MAX));
                o = as_zc_1_18_3(&full, cap);
            }
            return Some(format!("FMT|{}", o.replace('\n', "\\n")));
        }
        _ => panic!("op {op}"),
    }
    None
}

/// The EmberMesh status text (`full`, rendered without a cap) as ZephCore 1.18.3 prints it,
/// capped as `snprintf` caps it.
///
/// Not yet ported (docs/differences.md, "Not yet ported from ZephCore 1.18.3"): 1.18.3 adds two
/// burst counters, `/c<confirm re-reads>/l<below thermal floor>`, and per level the probes that saw
/// a preamble but decoded nothing (`<n>u`, CAD outcome 3). EmberMesh keeps none of them. The oracle
/// holds the counters at 0 and the scripts never send outcome 3, so this adds exactly `/c0/l0` to
/// the burst group and ` 0u` before each level's percentage; nothing else may differ.
fn as_zc_1_18_3(full: &str, cap: usize) -> String {
    let mut lines = full.split('\n');
    let first = lines.next().expect("one line");
    let mut t = match first.find(" sp:") {
        None => first.to_string(), // "cad n/a"
        Some(sp) => {
            let open = sp + first[sp..].find('(').expect("burst group");
            let close = open + first[open..].find(')').expect("burst group end");
            if cap >= 200 {
                format!("{}/c0/l0{}", &first[..close], &first[close..])
            } else {
                // Without the cap the burst group is always printed; capped below 200 it is not.
                format!("{}{}", &first[..open], &first[close + 1..])
            }
        }
    };
    for l in lines {
        let pct = l.rfind(' ').expect("level percentage");
        t.push('\n');
        t.push_str(&l[..pct]);
        t.push_str(" 0u");
        t.push_str(&l[pct..]);
    }
    t.truncate(t.len().min(cap.saturating_sub(1)));
    t
}

/// Whether the ZephCore tree's `formatCadStatus` prints the 1.18.3 fields (an older tree, such as
/// the sibling checkout used without `ZEPHCORE_UPSTREAM`, does not).
fn zc_has_1_18_3_cad_fields() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| {
        let src = std::fs::read_to_string(zc().join("adapters/radio/LoRaRadio.cpp"))
            .expect("ZephCore tree");
        extract(&src, "int LoRaRadio::formatCadStatus").contains("_rssi_confirms")
    })
}

/// Whether the ZephCore tree halves the CAD statistics every `CAD_STATS_DECAY_PROBES` probes
/// (1.19.2), as the Rust controller does. An older tree does it by time, in `LoRaRadio`, which
/// the harness does not run.
fn zc_decays_by_probes() -> bool {
    std::fs::read_to_string(zc().join("adapters/radio/radio_tuning.h"))
        .expect("ZephCore tree")
        .contains("CAD_STATS_DECAY_PROBES")
}

/// One `probe` line. Against an older tree a `reset` goes first whenever the next probe would
/// halve the counters on the Rust side only (docs/differences.md).
fn push_probe(sc: &mut String, probes: &mut u16, by_probes: bool, level: i64, busy: u64) {
    if !by_probes && *probes >= CAD_STATS_DECAY_PROBES {
        sc.push_str("reset\n");
        *probes = 0;
    }
    *probes = probes.saturating_add(1);
    let _ = writeln!(sc, "probe {level} {busy}");
}

fn check(script: &str, exe: &Path) {
    let out = run(exe, script);
    let mut s = CadState::new();
    let mut got = out.lines();
    for (i, line) in script.lines().enumerate() {
        if let Some(exp) = apply(&mut s, line) {
            let g = got
                .next()
                .unwrap_or_else(|| panic!("oracle ended early at line {i}"));
            if let Some(rest) = exp.strip_prefix("FMT|") {
                let (_, c) = g.split_once(" |").unwrap();
                assert_eq!(
                    rest,
                    c,
                    "line {i} `{line}`\nscript so far:\n{}",
                    script.lines().take(i + 1).collect::<Vec<_>>().join("\n")
                );
            } else {
                assert_eq!(exp, g, "line {i} `{line}`");
            }
        }
    }
    assert!(got.next().is_none());
}

#[test]
fn cad_status_directed_states_match_cpp() {
    let exe = cad_exe();
    let caps = [1, 2, 5, 8, 20, 40, 60, 100, 160, 199, 200, 201, 256, 1000];
    let mut sc = String::new();
    for c in caps {
        let _ = writeln!(sc, "fmt {c}"); // n/a: base 0
    }
    // auto on/off, edge rungs, visit, bursts cap >= 200, probe:n/a vs supported.
    for (base, pmin, pmax) in [
        (20, 0, 0),
        (24, 12, 30),
        (22, 18, 25),
        (2, 0, 0),
        (255, 0, 0),
    ] {
        for cadrx in [0, 1] {
            for auto in [0, 1] {
                for off in [-8i32, -7, -4, 0, 3, 11, 12] {
                    let _ = writeln!(
                        sc,
                        "hw {base} {pmin} {pmax}\ncadrx {}\nsym {}\ncfg {auto} {off} 15 {base}",
                        cadrx * 500,
                        [4, 8, 16][off.unsigned_abs() as usize % 3]
                    );
                    let _ = writeln!(sc, "burst 7 23 3 100 4 1 2");
                    for c in caps {
                        let _ = writeln!(sc, "fmt {c}");
                    }
                    let _ = writeln!(sc, "visit 1");
                    for c in [160, 256] {
                        let _ = writeln!(sc, "fmt {c}");
                    }
                    let _ = writeln!(sc, "endvisit");
                    let _ = writeln!(sc, "visit 0\nrelax\nfmt 160\nendvisit");
                }
            }
        }
    }
    let _ = writeln!(
        sc,
        "burst 0 0 0 0 0 0 0\nfmt 256\nburst 4294967295 4294967295 4294967295 4294967295 4294967295 4294967295 4294967295\nfmt 256\nfmt 160"
    );
    check(&sc, &exe);
}

#[test]
fn cad_status_random_scripts_match_cpp() {
    let exe = cad_exe();
    let by_probes = zc_decays_by_probes();
    let mut r = Lcg(0xCAD5_7A75);
    for _ in 0..60 {
        let mut sc = String::new();
        let mut probes = 0;
        let base = [0u64, 2, 20, 22, 24, 30, 255][r.n(7) as usize];
        let _ = writeln!(
            sc,
            "hw {base} {} {}",
            [0, 10, 18][r.n(3) as usize],
            [0, 26, 40][r.n(3) as usize]
        );
        let _ = writeln!(sc, "cadrx {}", r.n(2) * 700);
        let _ = writeln!(
            sc,
            "cfg {} {} {} {}",
            r.n(2),
            r.n(26) as i64 - 12,
            [0, 5, 15, 50, 100][r.n(5) as usize],
            [0, base][r.n(2) as usize]
        );
        for _ in 0..400 {
            let lvl = r.n(21) as i64 - 8;
            match r.n(16) {
                0..=6 => {
                    let busy = r.n(2);
                    push_probe(&mut sc, &mut probes, by_probes, lvl, busy);
                }
                7 => {
                    let _ = writeln!(sc, "pend {lvl} {}", r.n(1000));
                }
                8 => {
                    let _ = writeln!(sc, "res {}", r.n(3));
                }
                9 => sc.push_str("adapt\n"),
                10 => sc.push_str("pick\n"),
                11 => {
                    let _ = writeln!(
                        sc,
                        "{}",
                        ["relax", "decay", "reset", "visit 1", "visit 0", "endvisit"]
                            [r.n(6) as usize]
                    );
                }
                12 => {
                    let _ = writeln!(
                        sc,
                        "burst {} {} {} {} {} {} {}",
                        r.n(500),
                        r.n(5000),
                        r.n(300),
                        r.n(9000),
                        r.n(99),
                        r.n(9),
                        r.n(30)
                    );
                }
                13 => {
                    let _ = writeln!(
                        sc,
                        "cfg {} {} {} {}",
                        r.n(2),
                        r.n(26) as i64 - 12,
                        r.n(100),
                        [0, 20, 22, 24][r.n(4) as usize]
                    );
                }
                _ => {
                    // heavy probing then adapt, so the staircase and safety rungs move
                    for _ in 0..130 {
                        let busy = u64::from(r.n(100) < 30);
                        push_probe(&mut sc, &mut probes, by_probes, lvl, busy);
                    }
                    sc.push_str("adapt\n");
                }
            }
            if r.n(6) == 0 {
                let _ = writeln!(
                    sc,
                    "fmt {}",
                    [1, 5, 20, 60, 160, 199, 200, 256][r.n(8) as usize]
                );
            }
        }
        sc.push_str("fmt 160\nfmt 256\n");
        check(&sc, &exe);
    }
}

#[test]
fn dc_window_matches_cpp_start_receive_sweep() {
    let src =
        std::fs::read_to_string(zc().join("adapters/radio/LoRaRadio.cpp")).expect("ZephCore tree");
    let fnsrc = extract(&src, "static uint16_t rxDutyDetectSymbols");
    let a = src
        .find("const uint8_t sf = (uint8_t)cfg.datarate;")
        .expect("startReceive math moved");
    let b = src[a..]
        .find("if (rx_us != _dc_last_rx_us")
        .expect("startReceive math moved")
        + a;
    let body = format!(
        "{}\n\tres->ok = 1; res->rx = rx_us; res->sleep = sleep_us; return;\n\t}}\n\t}}\n",
        &src[a..b]
    );
    let exe = build(
        "dc_harness",
        &[("dc_fn.inc", fnsrc), ("dc_extract.inc", body)],
    );
    let bws = [
        7812u32, 10417, 15625, 20833, 31250, 41667, 62500, 125000, 250000, 500000,
    ];
    let mut input = String::new();
    let mut cases = Vec::new();
    for sf in 5u8..=12 {
        for &bw in &bws {
            for p in 8u16..=64 {
                for tcxo_ms in [0u32, 1, 5] {
                    let wake = 1500 + tcxo_ms * 1000;
                    let _ = writeln!(input, "{sf} {bw} {p} {wake}");
                    cases.push((sf, bw, p, wake));
                }
            }
        }
    }
    // extra wake extremes around the `trans + 2000` boundary
    for wake in [0u32, 27_183, 27_184, 100_000, 4_000_000_000]
    // (wake > u32::MAX-2000 wraps `trans_us + 2000` in C and is not a real chip value; Rust says None, C a bogus window.)
    {
        let _ = writeln!(input, "7 62500 32 {wake}");
        cases.push((7, 62500, 32, wake));
    }
    let out = run(&exe, &input);
    let mut some = 0;
    for (l, (sf, bw, p, wake)) in out.lines().zip(&cases) {
        let cfg = ModemConfig {
            freq_hz: 910_525_000,
            bw_hz: *bw,
            sf: *sf,
            cr: 5,
            tx_power_dbm: 0,
            sync_word: 0x12,
            preamble_len: *p,
        };
        let exp = match dc_window(&cfg, *wake) {
            Some(w) => {
                some += 1;
                format!("{} {}", w.rx_us, w.sleep_us)
            }
            None => "none".to_string(),
        };
        assert_eq!(exp, l, "sf{sf} bw{bw} P{p} wake{wake}");
    }
    assert_eq!(out.lines().count(), cases.len());
    assert!(some > 1000);
}

/// Bandwidths as the settings give them (kHz) and as the chip runs them (Hz).
const BANDWIDTHS: [(&str, u32); 14] = [
    ("7.8", 7_812),
    ("10.4", 10_417),
    ("15.6", 15_625),
    ("20.8", 20_833),
    ("31.25", 31_250),
    ("41.7", 41_667),
    ("62.5", 62_500),
    ("125", 125_000),
    ("203", 203_000),
    ("250", 250_000),
    ("406", 406_000),
    ("500", 500_000),
    ("812", 812_000),
    ("1000", 1_000_000),
];

/// ZephCore's own `lbtCadSymbolsFor`, `getLbtSlotMs`, `getLbtCadSymbols` and `formatLbtCounters`
/// against the Rust ones: every SF (and two outside the range), every bandwidth and every CAD
/// length, with and without CAD, over counters that round, are zero and overflow.
#[test]
fn lbt_slot_symbols_and_counters_match_cpp() {
    let src =
        std::fs::read_to_string(zc().join("adapters/radio/LoRaRadio.cpp")).expect("ZephCore tree");
    let turnaround = src
        .lines()
        .find(|l| l.starts_with("#define LBT_TURNAROUND_US"))
        .expect("LBT_TURNAROUND_US");
    let mut inc = format!("{turnaround}\n");
    for f in [
        "static uint16_t preambleLengthForSF",
        "static uint8_t lbtCadSymbolsFor",
        "uint16_t LoRaRadio::getActiveBandwidthKHzX10",
        "uint32_t LoRaRadio::getLbtSlotMs",
        "uint8_t LoRaRadio::getLbtCadSymbols",
        "int LoRaRadio::formatLbtCounters",
    ] {
        inc.push_str(&extract(&src, f).replace("LoRaRadio::", "R::"));
        inc.push('\n');
    }
    let exe = build("lbt_harness", &[("lbt_extract.inc", inc)]);

    let mut r = Lcg(0x1B7_5107);
    let mut input = String::new();
    let mut want = Vec::new();
    for sf in 4u8..=13 {
        for (khz, bw_hz) in BANDWIDTHS {
            for sym in [4u8, 8, 16] {
                for has_cad in [true, false] {
                    let small = |r: &mut Lcg| r.n(200) as u32;
                    let any = |r: &mut Lcg| r.n(1 << 31) as u32 * 2 + 1;
                    for c in [
                        LbtCounters::default(),
                        LbtCounters {
                            clear: small(&mut r),
                            busy: small(&mut r),
                            busy_rx: small(&mut r),
                            err: small(&mut r),
                            gate: small(&mut r),
                        },
                        LbtCounters {
                            clear: any(&mut r),
                            busy: any(&mut r),
                            busy_rx: any(&mut r),
                            err: any(&mut r),
                            gate: any(&mut r),
                        },
                    ] {
                        let _ = writeln!(
                            input,
                            "{sf} {khz} {sym} {} {} {} {} {} {}",
                            u8::from(has_cad),
                            c.clear,
                            c.busy,
                            c.busy_rx,
                            c.err,
                            c.gate
                        );
                        let slot = lbt_slot_ms(sf, bw_hz, sym);
                        let used = lbt_cad_symbols_for(sym, sf);
                        let mut line = format!("{slot} {} |", if has_cad { used } else { 0 });
                        format_lbt_counters(&c, has_cad, slot, used, &mut line).unwrap();
                        want.push((format!("sf{sf} bw{khz} sym{sym}"), line));
                    }
                }
            }
        }
    }
    let out = run(&exe, &input);
    assert_eq!(out.lines().count(), want.len());
    for (got, (case, exp)) in out.lines().zip(&want) {
        assert_eq!(exp, got, "{case}");
    }
}
