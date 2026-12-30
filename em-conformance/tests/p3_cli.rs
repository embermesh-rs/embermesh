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
//! The GPS guard sessions (`input.gps`) run on a board with a GPS: the host holds EmberMesh's
//! [`GpsGuard`], set at boot from the prefs as `embermesh::gps::apply_boot_prefs` does, and the
//! `#` steps drive it as the oracle harness drives ZephCore's (`#fix`, `#nofix`, `#time`, `#wait`,
//! `#manual`).
//!
//! What these sessions check against ZephCore is `embermesh::gps::guard` (`GpsGuard`: the fix and
//! time verdicts and the status text) and the CLI (`gps guard`, `gps fence`, `gps ref`, the
//! reference from `set lat`/`set lon`/`gps setloc`, the prefs). The receiver glue is NOT checked
//! here: `Host::receiver_step` and `Host::gps_guard_accept` below are this test's own model of
//! it, written after the oracle harness, not calls into `em_app::gps` (`on_solution`,
//! `accept_alert`, crate-private and driven by NMEA bytes) or `embermesh::gps::poll` (which
//! needs a role). Those are covered by their own unit tests in `em-app` and `embermesh`.
//!
//! Run: `cargo test -p em-conformance --test p3_cli -- --nocapture`

use std::fmt::Write as _;
use std::path::PathBuf;

use embermesh::cli::{
    CliCaps, CliHost, CoreStats, Neighbor, OtaStart, PacketStats, RadioStats, RegionState,
};
use embermesh::gps::guard::{AlertAccept, DEFAULT_FENCE_M, GpsGuard, HDOP_UNKNOWN, Verdict};
use embermesh::prefs::json::{ServerJson, server_to_json};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use meshcore::acl::ClientAcl;
use meshcore::identity::LocalIdentity;
use meshcore::time::{ClockError, TimeSource};
use serde_json::Value;

/// The oracle text with `fwd_sweep:1` added after `fwd_filter`, where a ZephCore older than 1.19.2
/// wrote it: 1.19.2 always writes the key, and these vectors are from 1.19.1. Every other byte still
/// has to match.
fn with_fwd_sweep(oracle: &str) -> String {
    if oracle.contains("fwd_sweep:") {
        return oracle.to_string();
    }
    let after = oracle
        .find(",fwd_filter:")
        .and_then(|i| oracle[i + 1..].find(',').map(|j| i + 1 + j));
    match after {
        Some(at) => format!("{},fwd_sweep:1{}", &oracle[..at], &oracle[at..]),
        None => oracle.to_string(),
    }
}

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

/// `gps.fence` and `gps.guard` at their defaults, as a ZephCore GPS guard build writes them
/// (always, right after `ffix`).
const GUARD_DEFAULTS: &str = ",fence:-1,guard:1}";

/// A guard session's oracle text with the default `fence` and `guard` removed when EmberMesh's
/// text has no `fence` key. Deliberate difference (docs/differences.md, GPS guard: the two keys are
/// written only when one is set, so an untouched node keeps a ZephCore release's bytes). Any
/// other value still has to match.
fn without_default_guard_keys(oracle: &str, ours: &str) -> String {
    if ours.contains(",fence:") {
        oracle.to_string()
    } else {
        oracle.replacen(GUARD_DEFAULTS, "}", 1)
    }
}

/// A board with a GPS and its guard (the guard sessions).
struct Gps {
    /// The receiver answered (`isGPSDetected`).
    found: bool,
    guard: GpsGuard,
    /// The last trusted fix: its GPS time and when it came (ms), as `current_pos`.
    pos: Option<(u32, u32)>,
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
    /// `input.ext` (listen-before-talk sessions): the contention estimate and window of
    /// `get txdelay`, and the lbt.stats text (null: not available).
    contention_est: f32,
    lbt_win: u32,
    lbt_text: Option<String>,
    shutdown: &'static str,
    cad_text: Option<String>,
    /// `input.ext.bootloader`: the bootloader version the board reports (absent: the harness
    /// default; null: none).
    bootloader: Option<String>,
    /// `input.gps`: a board with a GPS and the guard.
    gps: Option<Gps>,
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
            contention_est: i["ext"]["contention_est"].as_f64().unwrap_or(0.0) as f32,
            lbt_win: i["ext"]["lbt_win"].as_u64().unwrap_or(0) as u32,
            lbt_text: i["ext"]["lbt_text"].as_str().map(str::to_string),
            cad_text: i["ext"]["cad_text"].as_str().map(str::to_string),
            bootloader: match i["ext"].get("bootloader") {
                None => Some("UF2 Bootloader 0.9.2".to_string()),
                Some(v) => v.as_str().map(str::to_string),
            },
            gps: i.get("gps").map(|g| {
                let epoch = g["guard_build_epoch"].as_u64().unwrap() as u32;
                let fence = g["fence_default_m"].as_u64().unwrap() as u32;
                assert_eq!(fence, DEFAULT_FENCE_M, "the build's default fence");
                Gps {
                    found: g["found"].as_bool().unwrap(),
                    guard: GpsGuard::new(epoch, fence),
                    pos: None,
                }
            }),
        }
    }

    /// The boot settings of the guard (`embermesh::gps::apply_boot_prefs` for a server).
    fn boot_guard(&mut self) {
        let p = &self.prefs;
        if let Some(g) = self.gps.as_mut().filter(|g| g.found) {
            g.guard.set_enabled(p.gps_guard != 0);
            if let Ok(f) = u32::try_from(p.gps_fence) {
                g.guard.set_fence(f);
            }
            g.guard.set_reference(p.node_lat, p.node_lon);
        }
    }

    /// A `#` step of a guard session (see `oracle/src/cli_harness.cpp`): what happened.
    fn receiver_step(&mut self, cmd: &str) -> Option<String> {
        let rtc = self.rtc;
        let now = self.uptime_ms;
        let g = self.gps.as_mut().filter(|g| g.found)?;
        let mut a = cmd.split(' ');
        let op = a.next()?;
        let mut num = || a.next().unwrap().parse::<i64>().unwrap();
        Some(match op {
            "#fix" => {
                let (lat, lon) = (num(), num());
                let (sats, hdop10, t) = (num() as u32, num(), num() as u32);
                // `em_app::gps`: (0, 0) never reaches the guard; HDOP below "unknown".
                if lat == 0 && lon == 0 {
                    return Some("ignored".into());
                }
                let hdop10 = hdop10.min(i64::from(HDOP_UNKNOWN) - 1) as u8;
                let v = g
                    .guard
                    .check_fix(lat as f64 / 1e9, lon as f64 / 1e9, sats, hdop10, t, now);
                if v == Verdict::Trusted {
                    g.pos = Some((t, now));
                }
                match v {
                    Verdict::Reject => "REJECT",
                    Verdict::Settle => "SETTLE",
                    Verdict::Trusted => "TRUSTED",
                }
                .into()
            }
            "#nofix" => {
                g.guard.no_fix(num() as u32);
                String::new()
            }
            "#time" => {
                // `embermesh::gps::poll`: the guard judges the time against the clock.
                let t = num() as u32;
                let ok = g.guard.accept_time(t, rtc, now);
                if ok {
                    self.rtc = t;
                }
                if ok { "taken" } else { "refused" }.into()
            }
            "#wait" => {
                self.uptime_ms = self.uptime_ms.wrapping_add(num() as u32);
                String::new()
            }
            "#manual" => {
                // `embermesh::gps::note_clock_set` for a source other than the GPS.
                g.guard.clock_set_manually();
                String::new()
            }
            _ => return None,
        })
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
    fn build_epoch(&self) -> u32 {
        0 // the oracle shell does not define FIRMWARE_BUILD_EPOCH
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
        self.bootloader.as_deref()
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
        self.contention_est
    }
    fn lbt_window_slots(&self) -> u32 {
        self.lbt_win
    }
    fn format_lbt_stats(&mut self, out: &mut dyn std::fmt::Write, _cap: usize) -> bool {
        // The CLI's writer does the cutting.
        self.lbt_text
            .as_ref()
            .is_some_and(|t| out.write_str(t).is_ok())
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
    fn gps_detected(&self) -> bool {
        self.gps.as_ref().is_some_and(|g| g.found)
    }
    fn gps_guard(&mut self, f: &mut dyn FnMut(&mut GpsGuard)) -> bool {
        self.gps.as_mut().map(|g| f(&mut g.guard)).is_some()
    }
    fn gps_guard_status(&mut self, out: &mut dyn std::fmt::Write) {
        if let Some(g) = &self.gps {
            let _ = g.guard.format_status(out, self.uptime_ms);
        }
    }
    fn gps_guard_accept(&mut self) -> AlertAccept {
        // `em_app::gps`'s accept: the trusted fix's time aged to now, then the clock is set.
        let (rtc, now) = (self.rtc, self.uptime_ms);
        let Some(g) = self.gps.as_mut() else {
            return AlertAccept::NoAlert;
        };
        if !g.guard.is_time_alert() {
            return AlertAccept::NoAlert;
        }
        let gps_time = g
            .pos
            .filter(|p| p.0 != 0)
            .map_or(0, |(t, at)| t.saturating_add(now.wrapping_sub(at) / 1000));
        let offset = gps_time.wrapping_sub(rtc) as i32;
        if gps_time == 0 || !g.guard.accept_alerted_time(offset, gps_time, now) {
            return AlertAccept::NoFix;
        }
        self.rtc = gps_time;
        AlertAccept::Accepted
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
        // The shim's FICR DEVICEADDR[0] (oracle/cshim/nrfx.h).
        embermesh::bootloader::nrf52_ota_start(self.bootloader.as_deref(), 0xC0FF_EE01)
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

/// ZephCore 1.19.2 refuses a position out of range (docs/differences.md); the vectors are
/// 1.19.1's, which stores it. The commands of theirs that do so, with the reply now given and
/// the prefs field the oracle changed.
const REFUSED_POSITIONS: [(&str, &str, &str); 2] = [
    (
        "set lat 95",
        "Error: range -90 to 90, or default",
        "lat:95.000000,",
    ),
    (
        "set lon -190",
        "Error: range -180 to 180, or default",
        "lon:-190.000000,",
    ),
];

/// The steps of `cli.json` the replay expects to be refused that way.
const POSITION_REFUSALS: usize = 2;

#[test]
fn cli_vectors() {
    let doc = load("cli.json");
    let mut fails = vec![];
    let mut steps = 0;
    let mut positions_refused = 0;
    for c in doc["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let mut h = Host::new(c);
        h.boot_guard();
        let guard_session = h.gps.is_some();
        // The latitude and longitude the node had when it refused one the oracle stored.
        let mut kept: [Option<f64>; 2] = [None, None];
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
            let before = [h.prefs.node_lat, h.prefs.node_lon];
            let fx = if let Some(r) = cmd
                .starts_with('#')
                .then(|| h.receiver_step(&cmd))
                .flatten()
            {
                reply.push_str(&r).unwrap();
                embermesh::effects::Effects::default()
            } else {
                embermesh::cli::handle(&cmd, ts, &mut reply, &mut h)
            };
            let mut prefs: heapless::Vec<u8, 4096> = heapless::Vec::new();
            server_to_json(&h.prefs, &mut prefs, ServerJson { bridge: false }).unwrap();
            let refused = REFUSED_POSITIONS.iter().position(|r| r.0 == cmd);
            if let Some(i) = refused {
                let now = [h.prefs.node_lat, h.prefs.node_lon];
                assert_eq!(
                    now[i], before[i],
                    "{id} step {k}: {cmd} changed the position"
                );
                kept[i] = Some(before[i]);
                positions_refused += 1;
            } else if cmd.starts_with("set lat ") {
                kept[0] = None;
            } else if cmd.starts_with("set lon ") {
                kept[1] = None;
            }
            let want_reply = refused.map_or_else(
                || txt(&want["reply"]),
                |i| REFUSED_POSITIONS[i].1.to_string(),
            );
            for (field, exp, act) in [
                ("reply", want_reply, reply.as_str().to_string()),
                ("console", txt(&want["console"]), h.console.clone()),
                {
                    let act = String::from_utf8_lossy(&prefs).into_owned();
                    let mut exp =
                        without_empty_ro_pass(&with_fwd_sweep(&txt(&want["prefs"])), &act);
                    if guard_session {
                        exp = without_default_guard_keys(&exp, &act);
                    }
                    // The position the node kept, where the oracle holds the refused one.
                    for ((_, _, held), value) in REFUSED_POSITIONS.iter().zip(kept) {
                        if let Some(value) = value {
                            exp = exp.replace(held, &format!("{}{value:.6},", &held[..4]));
                        }
                    }
                    ("prefs", exp, act)
                },
            ] {
                if exp == act {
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
    println!("== cli: steps {steps}, mismatching fields {}", fails.len());
    for f in &fails {
        println!("{f}");
    }
    assert!(fails.is_empty(), "{} CLI divergences", fails.len());
    assert_eq!(positions_refused, POSITION_REFUSALS, "position refusals");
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
