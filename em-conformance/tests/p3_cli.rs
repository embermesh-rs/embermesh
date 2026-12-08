//! Repeater CLI goldens. Drives `embermesh::cli::handle` with a `CliHost` fixture that mirrors
//! the oracle's board model (`oracle/src/cli_harness.cpp`) and compares, after every command of
//! every session in `vectors/cli.json`: the reply, the console output and the server `prefs.json`,
//! byte for byte. The oracle's recorded side effects (`effects`) are printed on a mismatch but not
//! compared (the Rust reports them as `Effects` flags, not callback calls).
//!
//! Fixture choices that match the oracle shell (not ZephCore behaviour under test): adaptive CAD
//! is out of scope here, so `apply_cad_prefs` is a no-op on both sides; MeshTimeSync, GPS module,
//! display, Wi-Fi and OTA are absent.
//!
//! Run: `cargo test -p em-conformance --test p3_cli -- --nocapture`

use std::fmt::Write as _;
use std::path::PathBuf;

use embermesh::cli::{
    CliCaps, CliHost, CoreStats, Neighbor, OtaStart, PacketStats, RadioStats, RegionState,
};
use embermesh::prefs::json::{ServerJson, server_to_json};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use meshcore::acl::ClientAcl;
use meshcore::identity::LocalIdentity;
use meshcore::time::{ClockError, TimeSource};
use serde_json::Value;

/// Deliberate divergences: `(case id, step index, field, the exact text EmberMesh sends,
/// reason)`. A difference is accepted only when EmberMesh's text is exactly the one given.
const ALLOW: &[(&str, usize, &str, &str, &str)] = &[
    (
        "cli/repeater/system",
        6,
        "reply",
        "(ERR: clock cannot go backwards)",
        SLEW,
    ),
    (
        "cli/repeater/system",
        7,
        "reply",
        "08:01 - 15/1/2027 UTC",
        SLEW,
    ),
    (
        "cli/repeater/system",
        24,
        "reply",
        "ERR: clock cannot go backwards",
        SLEW,
    ),
    (
        "cli/repeater/get-all",
        10,
        "reply",
        "> adaptive (est=0.0 flood=0.50)",
        LBT,
    ),
    ("cli/repeater/get-all", 13, "reply", "> 0.20", LBT),
    (
        "cli/repeater/set-routing",
        6,
        "reply",
        "> adaptive (est=0.0 flood=0.50)",
        LBT,
    ),
    (
        "cli/repeater/set-routing",
        8,
        "reply",
        "> adaptive (est=0.0 flood=0.50)",
        LBT,
    ),
    ("cli/repeater/set-routing", 13, "reply", "OK", LBT),
    ("cli/repeater/set-routing", 14, "reply", "> 0.50", LBT),
    (
        "cli/repeater/set-routing",
        15,
        "reply",
        "Error, range 0.0-2.0",
        LBT,
    ),
];
/// See [`ALLOW`].
const SLEW: &str = "Not yet ported (docs/differences.md): ZephCore 1.18.3 slews the clock back on \
                    `time` / `clock sync` to an earlier time; EmberMesh refuses a backward set";
/// See [`ALLOW`].
const LBT: &str = "Not yet ported (docs/differences.md): ZephCore 1.18.3's LBT rework retires \
                   `backoff.multiplier` and reports `get txdelay` as LBT slots; EmberMesh keeps \
                   the 1.18.2 adaptive delays and their setting";

/// `ro_pass:""` as ZephCore 1.19.0 / MeshCore 1.19 write it (always, right after `guest`).
const RO_PASS_EMPTY: &str = "ro_pass:\"\",";

/// The oracle text with an empty `ro_pass` removed when EmberMesh's text has no `ro_pass` key.
/// Deliberate difference (docs/differences.md, Prefs file: `ro_pass` is written only when set, so a
/// node without a read-only password keeps ZephCore 1.18's bytes). Nothing else is normalized: a
/// non-empty `ro_pass`, or any other byte, still has to match.
fn without_empty_ro_pass(oracle: &str, ours: &str) -> String {
    if ours.contains("ro_pass:") {
        oracle.to_string()
    } else {
        oracle.replacen(RO_PASS_EMPTY, "", 1)
    }
}

/// Cases from whose step on the saved prefs may differ only in `zc.backoff` (a
/// `set backoff.multiplier` that ZephCore 1.18.3 refuses as an unknown key; see [`LBT`]).
const PREFS_BACKOFF_FROM: &[(&str, usize)] = &[("cli/repeater/set-routing", 13)];

/// `text` without its `backoff:<value>,` key.
fn without_backoff(text: &str) -> String {
    match text.find("backoff:") {
        Some(at) => {
            let end = text[at..].find(',').map_or(text.len(), |e| at + e + 1);
            format!("{}{}", &text[..at], &text[end..])
        }
        None => text.to_string(),
    }
}

struct Host {
    caps: CliCaps,
    prefs: NodePrefs,
    id: LocalIdentity,
    staged: Option<LocalIdentity>,
    rtc: u32,
    uptime_ms: u32,
    adc_mult: f32,
    gps_poll: u32,
    neighbours: Vec<Neighbor>,
    regions: RegionState,
    acl: ClientAcl<32>,
    console: String,
    input_flipped: bool,
    /// `input.ext` (duty-cycle and shutdown sessions): duty-cycle restarts, shutdown-reason text, the cad.stats text.
    dc_restarts: u32,
    shutdown: &'static str,
    cad_text: Option<String>,
}

impl Host {
    fn new(c: &Value) -> Self {
        let i = &c["input"];
        let mut blob = unhex(i["self_prv"].as_str().unwrap());
        blob.extend(unhex(i["self_pub"].as_str().unwrap()));
        let neighbours = i["neighbours"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| Neighbor {
                pub_key: unhex(n["pub"].as_str().unwrap()).try_into().unwrap(),
                heard_timestamp: n["heard_ts"].as_u64().unwrap() as u32,
                snr: n["snr"].as_i64().unwrap() as i8,
            })
            .collect();
        Self {
            caps: CliCaps::repeater(),
            prefs: NodePrefs::repeater(&BuildDefaults::default()),
            id: LocalIdentity::import(&blob).unwrap(),
            staged: None,
            rtc: i["rtc"].as_u64().unwrap() as u32,
            uptime_ms: i["uptime_ms"].as_u64().unwrap() as u32,
            adc_mult: 0.0,
            gps_poll: 172_800,
            neighbours,
            regions: RegionState::new(),
            acl: ClientAcl::new(),
            console: String::new(),
            input_flipped: false,
            dc_restarts: i["ext"]["dc_restarts"].as_u64().unwrap_or(0) as u32,
            // zephcore_shutdown_reason_str (adapters/board/zephyr_poweroff.c)
            shutdown: match i["ext"]["shutdown_reason"].as_u64().unwrap_or(0) {
                0x00 => "None",
                0x4C => "Low Voltage",
                0x55 => "User Request",
                _ => "Unknown",
            },
            cad_text: i["ext"]["cad_text"].as_str().map(str::to_string),
        }
    }
}

impl CliHost for Host {
    fn caps(&self) -> &CliCaps {
        &self.caps
    }
    fn prefs(&self) -> &NodePrefs {
        &self.prefs
    }
    fn prefs_mut(&mut self) -> &mut NodePrefs {
        &mut self.prefs
    }
    fn firmware_version(&self) -> &str {
        "1.18.2-zephcore"
    }
    fn build_date(&self) -> &str {
        "2026 Nov 24"
    }
    fn manufacturer_name(&self) -> &str {
        "Seeed XIAO nRF52840"
    }
    fn identity(&self) -> &LocalIdentity {
        &self.id
    }
    fn stage_identity(&mut self, id: LocalIdentity) {
        self.staged = Some(id);
    }
    fn clock_now(&self) -> u32 {
        self.rtc
    }
    fn clock_set(&mut self, secs: u32, _src: TimeSource) -> Result<(), ClockError> {
        self.rtc = secs; // the oracle's RTC accepts every value
        Ok(())
    }
    fn battery_mv(&mut self) -> u16 {
        3987
    }
    fn usb_powered(&self) -> Option<bool> {
        Some(true)
    }
    fn external_powered(&mut self) -> bool {
        true
    }
    fn reset_reason(&self) -> &str {
        "Reset pin"
    }
    fn shutdown_reason(&self) -> &str {
        self.shutdown
    }
    fn duty_cycle_restarts(&self) -> u32 {
        self.dc_restarts
    }
    fn format_cad_status(&mut self, out: &mut dyn std::fmt::Write, cap: usize) -> bool {
        // The radio's contract: snprintf(buf, cap, "%s"), non-zero return = available.
        let Some(t) = &self.cad_text else {
            return false;
        };
        let _ = out.write_str(&t[..t.len().min(cap.saturating_sub(1))]);
        !t.is_empty()
    }
    fn boot_voltage_mv(&self) -> u16 {
        4012
    }
    fn bootloader_version(&self) -> Option<&str> {
        Some("UF2 Bootloader 0.9.2")
    }
    fn adc_multiplier(&self) -> f32 {
        self.adc_mult
    }
    fn set_adc_multiplier(&mut self, m: f32) -> bool {
        self.adc_mult = m;
        true
    }
    fn set_rx_boosted_gain(&mut self, _on: bool) -> bool {
        true
    }
    fn set_fem_rx_gain(&mut self, _on: bool) -> bool {
        true
    }
    fn contention_estimate(&self) -> f32 {
        0.0
    }
    fn clear_stats(&mut self) {}
    fn core_stats(&mut self) -> Option<CoreStats> {
        Some(CoreStats {
            battery_mv: 3987,
            uptime_secs: self.uptime_ms / 1000,
            errors: 0,
            queue_len: 2,
        })
    }
    fn radio_stats(&mut self) -> Option<RadioStats> {
        Some(RadioStats {
            noise_floor: -112,
            last_rssi: -97,
            last_snr: 6.25,
            tx_air_secs: 61_500 / 1000,
            rx_air_secs: 254_300 / 1000,
        })
    }
    fn packet_stats(&mut self) -> Option<PacketStats> {
        Some(PacketStats {
            recv: 1234,
            sent: 567,
            flood_tx: 11,
            direct_tx: 22,
            flood_rx: 333,
            direct_rx: 44,
            recv_errors: 89,
        })
    }
    fn neighbors(&self) -> Option<&[Neighbor]> {
        Some(&self.neighbours)
    }
    fn remove_neighbor(&mut self, key: &[u8]) {
        for n in &mut self.neighbours {
            if n.pub_key.starts_with(key) {
                *n = Neighbor::default();
            }
        }
    }
    fn regions(&mut self) -> Option<&mut RegionState> {
        Some(&mut self.regions)
    }
    fn apply_permissions(&mut self, pubkey: &[u8], perms: u8) -> bool {
        self.acl.apply_permissions(&self.id, pubkey, perms)
    }
    fn for_each_acl(&self, f: &mut dyn FnMut(u8, &[u8; 32])) {
        for c in self.acl.iter() {
            f(c.permissions, &c.id.pub_key);
        }
    }
    fn console_write(&mut self, bytes: &[u8]) {
        self.console.push_str(&String::from_utf8_lossy(bytes));
    }
    fn gps_diag_report(&mut self, out: &mut dyn std::fmt::Write, _cap: usize) {
        let _ = out.write_str("never run");
    }
    fn gps_format_diagnostics(&mut self, out: &mut dyn std::fmt::Write, _cap: usize) {
        let _ = out.write_str("off");
    }
    fn gps_set_poll_interval_sec(&mut self, sec: u32) {
        self.gps_poll = sec;
    }
    fn gps_poll_interval_sec(&self) -> u32 {
        self.gps_poll
    }
    fn default_gps_interval_sec(&self) -> u32 {
        172_800
    }
    fn input_is_flipped(&self) -> bool {
        self.input_flipped
    }
    fn set_input_flipped(&mut self, on: bool) {
        self.input_flipped = on;
    }
    fn ota_start(&mut self) -> OtaStart {
        OtaStart::RebootToDfu
    }
}

fn load(name: &str) -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../ember-meshcore/vectors")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn txt(hexs: &Value) -> String {
    String::from_utf8_lossy(&unhex(hexs.as_str().unwrap())).into_owned()
}

#[test]
fn cli_vectors() {
    let doc = load("cli.json");
    let mut fails = vec![];
    let mut allowed = vec![];
    let mut steps = 0;
    for c in doc["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let mut h = Host::new(c);
        let results = c["expect"]["results"].as_array().unwrap();
        for (k, (st, want)) in c["input"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .zip(results)
            .enumerate()
        {
            steps += 1;
            let cmd = txt(&st["cmd"]);
            let ts = st["sender_ts"].as_u64().unwrap() as u32;
            h.console.clear();
            let mut reply = heapless::String::<512>::new();
            let fx = embermesh::cli::handle(&cmd, ts, &mut reply, &mut h);
            let mut prefs: heapless::Vec<u8, 4096> = heapless::Vec::new();
            server_to_json(&h.prefs, &mut prefs, ServerJson { bridge: false }).unwrap();
            for (field, exp, act) in [
                ("reply", txt(&want["reply"]), reply.as_str().to_string()),
                ("console", txt(&want["console"]), h.console.clone()),
                {
                    let act = String::from_utf8_lossy(&prefs).into_owned();
                    (
                        "prefs",
                        without_empty_ro_pass(&txt(&want["prefs"]), &act),
                        act,
                    )
                },
            ] {
                if exp == act {
                    continue;
                }
                if let Some((.., why)) = ALLOW
                    .iter()
                    .find(|a| a.0 == id && a.1 == k && a.2 == field && a.3 == act)
                {
                    allowed.push(format!("{id}#{k} {field}: {why}"));
                    continue;
                }
                if field == "prefs"
                    && PREFS_BACKOFF_FROM
                        .iter()
                        .any(|(c, from)| *c == id && k >= *from)
                    && without_backoff(&exp) == without_backoff(&act)
                {
                    allowed.push(format!("{id}#{k} {field}: {LBT}"));
                    continue;
                }
                let mut s = format!(
                    "FAIL {id} step {k} [{field}] cmd {cmd:?} (sender_ts {ts})\n    expected: {exp:?}\n    actual:   {act:?}"
                );
                if field == "prefs" {
                    let at = exp
                        .bytes()
                        .zip(act.bytes())
                        .position(|(a, b)| a != b)
                        .unwrap_or(0);
                    let lo = at.saturating_sub(30);
                    s = format!(
                        "FAIL {id} step {k} [prefs] cmd {cmd:?}\n    expected: ...{}\n    actual:   ...{}",
                        &exp[lo..(at + 40).min(exp.len())],
                        &act[lo..(at + 40).min(act.len())]
                    );
                }
                let _ = write!(
                    s,
                    "\n    oracle effects: {} | rust effects: {fx:?}",
                    want["effects"].as_str().unwrap()
                );
                fails.push(s);
            }
        }
    }
    for a in ALLOW {
        assert!(
            allowed
                .iter()
                .any(|x| x.starts_with(&format!("{}#{} {}", a.0, a.1, a.2))),
            "stale allow-list entry {a:?}"
        );
    }
    println!(
        "== cli: steps {steps}, mismatching fields {}, allow-listed {}",
        fails.len(),
        allowed.len()
    );
    for a in &allowed {
        println!("   allow-listed {a}");
    }
    for f in &fails {
        println!("{f}");
    }
    assert!(fails.is_empty(), "{} CLI divergences", fails.len());
}

// ---- companion `autoshutdown` and the shutdown-reason strings against real C++ ----------------

/// Text of the item starting at the line holding `marker`, through its matching closing brace.
fn extract_item(src: &str, marker: &str) -> String {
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

fn build_power_harness() -> PathBuf {
    static ONCE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ONCE.get_or_init(build_power_harness_once).clone()
}

fn build_power_harness_once() -> PathBuf {
    use std::process::Command;
    let zc = std::env::var("ZEPHCORE_UPSTREAM")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../zephcore"))
        .join("zephcore");
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("p5c_power");
    std::fs::create_dir_all(&tmp).unwrap();
    let pp = std::fs::read_to_string(zc.join("app/PowerPolicy.cpp")).expect("ZephCore tree");
    std::fs::write(
        tmp.join("pp_extract.inc"),
        extract_item(&pp, "bool PowerPolicy::handleCommand"),
    )
    .unwrap();
    let po = std::fs::read_to_string(zc.join("adapters/board/zephyr_poweroff.c")).unwrap();
    std::fs::write(
        tmp.join("sd_extract.inc"),
        extract_item(&po, "const char *zephcore_shutdown_reason_str"),
    )
    .unwrap();
    let exe = tmp.join("harness");
    let st = Command::new("g++")
        .args(["-std=c++17", "-O1", "-w"])
        .arg(format!("-I{}", tmp.display()))
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../ember-meshcore/meshcore-conformance/oracle/src/p5c_power_harness.cpp"),
        )
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("g++ not available");
    assert!(st.success());
    exe
}

fn run_harness(exe: &PathBuf, input: &str) -> String {
    use std::io::Write as _;
    use std::process::{Command, Stdio};
    let mut ch = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut si = ch.stdin.take().unwrap();
    let inp = input.to_string();
    let t = std::thread::spawn(move || si.write_all(inp.as_bytes()).unwrap());
    let out = ch.wait_with_output().unwrap();
    t.join().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn autoshutdown_commands_match_power_policy_cpp() {
    let exe = build_power_harness();
    let args = [
        "",
        " ",
        "  ",
        "0",
        "1",
        "5000",
        "5001",
        "3300",
        " 3300",
        "   3300",
        "3300 ",
        "3300\t",
        "3300\r",
        "3300\r\n",
        "3300 \t\r\n",
        "3300x",
        "x",
        "-1",
        "-0",
        "+5",
        "0x10",
        "1e3",
        "3.3",
        "007",
        "0000",
        "99999999999999999999",
        "65536",
        "65535",
        "4294967296",
        "3300 4",
        "\t3300",
        "3300\u{b}",
        "٣٣",
        "3300,",
        "00005000",
        "5000 ",
        "off",
        "default",
        "on",
    ];
    let mut cmds: Vec<String> = args
        .iter()
        .map(|a| format!("set autoshutdown {a}"))
        .collect();
    for c in [
        "get autoshutdown",
        "get autoshutdown ",
        "get autoshutdown x",
        "set autoshutdown",
        "set  autoshutdown 5",
        "set autoshutdownX 5",
        "Get autoshutdown",
        "get  autoshutdown",
        "get autoshutdow",
    ] {
        cmds.push(c.to_string());
    }
    let mut input = String::new();
    let mut cases = Vec::new();
    for mv in [0u16, 1, 3200, 5000, 65535] {
        for c in &cmds {
            input.push_str(&format!(
                "P {mv} {}\n",
                c.bytes().map(|b| format!("{b:02x}")).collect::<String>()
            ));
            cases.push((mv, c.clone()));
        }
    }
    let out = run_harness(&exe, &input);
    assert_eq!(out.lines().count(), cases.len());
    for (line, (mv, cmd)) in out.lines().zip(&cases) {
        let mut f = line.splitn(5, ' ');
        let handled = f.next() == Some("1");
        let mv_after: u16 = f.next().unwrap().parse().unwrap();
        let set_after: u8 = f.next().unwrap().parse().unwrap();
        let dirty: i32 = f.next().unwrap().parse().unwrap();
        let reply = f.next().unwrap();
        let doc = load("cli.json");
        let c0 = &doc["cases"].as_array().unwrap()[0];
        let mut h = Host::new(c0);
        h.caps.auto_shutdown = true;
        h.caps.role = embermesh::cli::Role::Companion;
        h.prefs.auto_shutdown_mv = *mv;
        h.prefs.auto_shutdown_set = 0;
        let mut r = heapless::String::<512>::new();
        let _ = embermesh::cli::handle(cmd, 0, &mut r, &mut h);
        let ctx = format!("mv={mv} cmd={cmd:?}");
        if handled {
            assert_eq!(r.as_str(), reply, "reply: {ctx}");
            assert_eq!(h.prefs.auto_shutdown_mv, mv_after, "mv after: {ctx}");
            assert_eq!(
                h.prefs.auto_shutdown_set, set_after,
                "set flag after: {ctx}"
            );
            // ZephCore's `prefs_dirty()` hook is a coalesced save; EmberMesh saves via the effects mask.
            let _ = dirty;
        } else {
            assert!(
                !r.starts_with("autoshutdown")
                    && !r.starts_with("OK - autoshutdown")
                    && !r.contains("numbers only")
                    && !r.contains("must be 0 (off)"),
                "Rust handled a line ZephCore's PowerPolicy refuses: {ctx} -> {r:?}"
            );
            assert_eq!(h.prefs.auto_shutdown_mv, *mv, "prefs changed: {ctx}");
        }
    }
}

#[test]
fn shutdown_reason_strings_and_file_match_zephcore() {
    use embermesh::datastore::{SHUTDOWN_REASON, shutdown_reason_str, take_shutdown_reason};
    use embermesh::storage::ram::{RamStorage, block_on};
    let exe = build_power_harness();
    let mut input = String::new();
    for c in 0..=255u32 {
        input.push_str(&format!("S {c}\n"));
    }
    let out = run_harness(&exe, &input);
    assert_eq!(out.lines().count(), 256);
    for (c, l) in out.lines().enumerate() {
        assert_eq!(shutdown_reason_str(c as u8), l, "reason string for {c:#x}");
    }
    // The file: path `/lfs/shutdn` (Rust: `/shutdn` under the volume root), one byte, read-and-remove;
    // legacy 1 reads as 'L' (zephcore_shutdown_reason); every other byte passes through.
    assert_eq!(SHUTDOWN_REASON, "/shutdn");
    for b in 0..=255u8 {
        let mut r = RamStorage::<12, 6144>::new();
        r.put(SHUTDOWN_REASON, &[b]).unwrap();
        let got = block_on(take_shutdown_reason(&mut r)).unwrap();
        let want = if b == 1 { 0x4C } else { b };
        assert_eq!(got, want, "marker byte {b:#x}");
        assert!(
            r.get(SHUTDOWN_REASON).is_none(),
            "marker not removed for {b:#x}"
        );
    }
    // Longer marker: only the first byte counts (zephcore_fs_read_file into a 1-byte buffer).
    let mut r = RamStorage::<12, 6144>::new();
    r.put(SHUTDOWN_REASON, &[1, 0x55]).unwrap();
    assert_eq!(block_on(take_shutdown_reason(&mut r)).unwrap(), 0x4C);
}
