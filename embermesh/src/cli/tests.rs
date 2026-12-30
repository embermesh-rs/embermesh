//! Golden replies for every command in `docs/CLI_commands.md`.
//!
//! Each expected string is read off ZephCore's source, not produced by this implementation:
//! the `snprintf`/`strcpy` text in `helpers/CommonCLI.cpp` (`CC`), `app/RepeaterMesh.cpp` (`RM`),
//! `app/RoomServerMesh.cpp` (`RS`), `src/main_companion.cpp` (`MC`), `app/PowerPolicy.cpp` (`PP`),
//! `app/CompanionWifi.cpp` (`CW`), `app/CompanionMesh.cpp` (`CM`). Numbers (dates, `%.3f` text)
//! were evaluated with Python's `time.gmtime` and `'%.3f' %` (the same exact conversion as
//! glibc). A comment names the C++ site for the less obvious ones. The catalog has no CLI case;
//! UNIT-OFFGRID-001..003 (in `offgrid.rs`) and UNIT-PREFS-012 (here) are the catalog tests that
//! touch the CLI.

use std::cell::Cell;
use std::format;
use std::string::{String as Str, ToString};
use std::vec::Vec;

use meshcore::identity::LocalIdentity;
use meshcore::time::{ClockError, TimeSource};

use super::host::*;
use super::offgrid::OffgridResult;
use super::region::RegionState;
use super::*;
use crate::bootloader::GdfuBootloader;
use crate::effects::{AdvertRequest, ModemConfig, RadioChange, RebootKind, SaveMask};
use crate::prefs::{BATTERY_ALERT_BOARD_DEFAULT, NodePrefs, cstr_bytes, set_cstr};

struct Mock {
    caps: CliCaps,
    version: &'static str,
    prefs: NodePrefs,
    id: LocalIdentity,
    staged: Option<LocalIdentity>,
    now: Cell<u32>,
    build_epoch: u32,
    clock_sets: Vec<(u32, TimeSource)>,
    console: Vec<Str>,
    neighbors: Option<Vec<Neighbor>>,
    removed: Vec<Vec<u8>>,
    regions: Option<RegionState>,
    acl: Vec<(u8, [u8; 32])>,
    sensors: Vec<(Str, Str)>,
    gps_detected: bool,
    gps_on: bool,
    gps: Option<GpsInfo>,
    gps_once_ok: bool,
    gps_once: u32,
    gps_first_fix: Option<u32>,
    gps_fresh: u32,
    gps_stats: GpsFixStats,
    /// The GPS guard of a board with a GPS.
    guard: Option<crate::gps::guard::GpsGuard>,
    /// What `gps guard accept` reports.
    guard_accept: crate::gps::guard::AlertAccept,
    gpio: u32,
    gpio_writes: Vec<u32>,
    battery: u16,
    adc: f32,
    adc_ok: bool,
    ota: Option<OtaStart>,
    gdfu: GdfuBootloader,
    /// The low battery holds the node in eco.
    auto_eco: bool,
    /// `ota_start` and `ota_stop` calls.
    ota_calls: u32,
    /// The reply was marked secret (`note_secret_reply`).
    secret: bool,
    calls: Vec<Str>,
    side_ok: bool,
    offgrid: bool,
    offgrid_active: bool,
    rotate: Result<(), RotateError>,
    vibrate: bool,
    time_sync: bool,
    wifi_ip: Option<&'static str>,
    pm_text: Option<&'static str>,
    cad_text: Option<&'static str>,
    lbt_text: Option<&'static str>,
    freq_text: Option<&'static str>,
    ota_stop: OtaStop,
    key_export: bool,
    key_import: bool,
    retry_stats: Option<crate::ext::flood_retry::FloodRetryStats>,
    drop_stats: Option<crate::roles::repeater::flood_filter::FloodDropStats>,
    /// The repeater's dead-pair filter and its clock.
    dead: Option<std::boxed::Box<crate::ext::dead_pair::DeadPairFilter>>,
    /// The repeater's request rate limiter.
    limit: Option<std::boxed::Box<crate::ext::req_limit::ReqLimit>>,
    /// The PA fan the board reports (the LilyGo T-Beam 1W), `None` for a board without one.
    fan: Option<crate::board::FanStatus>,
}

fn seed_id() -> LocalIdentity {
    LocalIdentity::from_seed(&[7u8; 32])
}

impl Mock {
    fn new(role: Role) -> Self {
        Self::with_id(role, seed_id())
    }
    fn with_id(role: Role, id: LocalIdentity) -> Self {
        let mut caps = CliCaps::repeater();
        caps.role = role;
        let mut prefs = match role {
            Role::Repeater => NodePrefs::repeater(&caps.build),
            Role::RoomServer => NodePrefs::room(&caps.build),
            Role::Companion => NodePrefs::companion(&caps.build),
            Role::Sensor => NodePrefs::sensor(&caps.build),
        };
        prefs.tx_power_dbm = 22;
        Self {
            caps,
            version: "v1.17.4",
            prefs,
            id,
            staged: None,
            now: Cell::new(1_715_770_351),
            build_epoch: 0,
            clock_sets: Vec::new(),
            console: Vec::new(),
            neighbors: None,
            removed: Vec::new(),
            regions: None,
            acl: Vec::new(),
            sensors: Vec::new(),
            gps_detected: false,
            gps_on: false,
            gps: None,
            gps_once_ok: false,
            gps_once: 0,
            gps_first_fix: None,
            gps_fresh: 0,
            guard: None,
            guard_accept: crate::gps::guard::AlertAccept::NoAlert,
            gps_stats: GpsFixStats::default(),
            gpio: 0,
            gpio_writes: Vec::new(),
            battery: 3900,
            adc: 0.0,
            adc_ok: false,
            ota: None,
            gdfu: GdfuBootloader::None,
            auto_eco: false,
            ota_calls: 0,
            secret: false,
            calls: Vec::new(),
            side_ok: false,
            offgrid: false,
            offgrid_active: false,
            rotate: Err(RotateError::NotSupported),
            vibrate: false,
            time_sync: false,
            wifi_ip: None,
            pm_text: None,
            cad_text: None,
            lbt_text: None,
            freq_text: None,
            ota_stop: OtaStop::NotSupported,
            key_export: true,
            key_import: true,
            retry_stats: None,
            drop_stats: None,
            dead: None,
            limit: None,
            fan: None,
        }
    }
    fn repeater() -> Self {
        let mut m = Self::new(Role::Repeater);
        m.dead = Some(std::boxed::Box::default());
        m.limit = Some(std::boxed::Box::default());
        m.regions = Some(RegionState::new());
        m.neighbors = Some(Vec::new());
        m
    }
    fn room() -> Self {
        let mut m = Self::new(Role::RoomServer);
        m.regions = Some(RegionState::new());
        m
    }
    fn companion() -> Self {
        Self::new(Role::Companion)
    }
}

impl CliHost for Mock {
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
        self.version
    }
    fn build_date(&self) -> &str {
        "24 Nov 2026"
    }
    fn manufacturer_name(&self) -> &str {
        "XIAO nRF52840"
    }
    fn identity(&self) -> &LocalIdentity {
        &self.id
    }
    fn private_key_export_allowed(&self) -> bool {
        self.key_export
    }
    fn private_key_import_allowed(&self) -> bool {
        self.key_import
    }
    fn stage_identity(&mut self, id: LocalIdentity) {
        self.staged = Some(id);
    }
    fn clock_now(&self) -> u32 {
        self.now.get()
    }
    fn clock_set(&mut self, secs: u32, src: TimeSource) -> Result<(), ClockError> {
        self.clock_sets.push((secs, src));
        // The real clock slews to an earlier time; the mock shows it at once.
        self.now.set(secs);
        Ok(())
    }
    fn build_epoch(&self) -> u32 {
        self.build_epoch
    }
    fn battery_mv(&mut self) -> u16 {
        self.battery
    }
    fn usb_powered(&self) -> Option<bool> {
        Some(false)
    }
    fn gdfu_bootloader(&mut self) -> GdfuBootloader {
        self.gdfu
    }
    fn low_battery_auto_eco(&self) -> bool {
        self.auto_eco
    }
    fn adc_multiplier(&self) -> f32 {
        self.adc
    }
    fn set_adc_multiplier(&mut self, m: f32) -> bool {
        if !self.adc_ok {
            return false;
        }
        self.adc = m;
        true
    }
    fn set_rx_boosted_gain(&mut self, _on: bool) -> bool {
        self.side_ok
    }
    fn set_fem_rx_gain(&mut self, on: bool) -> bool {
        self.calls.push(std::format!("fem {on}"));
        self.side_ok
    }
    fn fan_status(&mut self) -> Option<crate::board::FanStatus> {
        self.fan
    }
    fn config_side_detectors(&mut self, sfs: &[u8]) -> bool {
        self.calls.push(std::format!("side {sfs:?}"));
        self.side_ok
    }
    fn apply_cad_prefs(&mut self) {
        self.calls.push("apply_cad".to_string());
    }
    fn reset_cad_stats(&mut self) {
        self.calls.push("reset_cad_stats".to_string());
    }
    fn clear_stats(&mut self) {
        self.calls.push("clear_stats".to_string());
    }
    fn filter_command(
        &mut self,
        line: &[u8],
        base: usize,
    ) -> Option<(crate::effects::SaveMask, &str)> {
        let cap = REMOTE_REPLY_MAX + 1 - base.min(REMOTE_REPLY_MAX);
        let limit = self.limit.as_deref_mut()?;
        self.dead
            .as_deref_mut()?
            .run_cli(line, cap, 0, &mut self.prefs, limit)
    }
    fn core_stats(&mut self) -> Option<CoreStats> {
        Some(CoreStats {
            battery_mv: 3900,
            uptime_secs: 125,
            errors: 0,
            queue_len: 2,
        })
    }
    fn radio_stats(&mut self) -> Option<RadioStats> {
        Some(RadioStats {
            noise_floor: -110,
            last_rssi: -90,
            last_snr: 5.25,
            tx_air_secs: 12,
            rx_air_secs: 34,
        })
    }
    fn packet_stats(&mut self) -> Option<PacketStats> {
        Some(PacketStats {
            recv: 10,
            sent: 9,
            flood_tx: 4,
            direct_tx: 5,
            flood_rx: 6,
            direct_rx: 7,
            recv_errors: 1,
        })
    }
    fn flood_retry_stats(&self) -> Option<crate::ext::flood_retry::FloodRetryStats> {
        self.retry_stats
    }
    fn flood_drop_stats(&self) -> Option<crate::roles::repeater::flood_filter::FloodDropStats> {
        self.drop_stats
    }
    fn neighbors(&self) -> Option<&[Neighbor]> {
        self.neighbors.as_deref()
    }
    fn remove_neighbor(&mut self, key: &[u8]) {
        self.removed.push(key.to_vec());
    }
    fn regions(&mut self) -> Option<&mut RegionState> {
        self.regions.as_mut()
    }
    fn default_region_changed(&mut self) {
        self.calls.push("default_region_changed".to_string());
    }
    fn apply_permissions(&mut self, pubkey: &[u8], perms: u8) -> bool {
        self.calls
            .push(std::format!("perm {} {perms}", pubkey.len()));
        perms != 0xEE
    }
    fn for_each_acl(&self, f: &mut dyn FnMut(u8, &[u8; 32])) {
        for (p, k) in &self.acl {
            f(*p, k);
        }
    }
    fn console_write(&mut self, bytes: &[u8]) {
        self.console.push(Str::from_utf8_lossy(bytes).into_owned());
    }
    fn room_post(&mut self, msg: &str) {
        self.calls.push(std::format!("post {msg}"));
    }
    fn sensor_num_settings(&self) -> usize {
        self.sensors.len()
    }
    fn sensor_setting_name(&self, i: usize) -> Option<&str> {
        self.sensors.get(i).map(|s| s.0.as_str())
    }
    fn sensor_setting_value(&self, i: usize) -> Option<SettingValue> {
        self.sensors
            .get(i)
            .and_then(|s| SettingValue::try_from(s.1.as_str()).ok())
    }
    fn sensor_setting_by_key(&self, key: &str) -> Option<SettingValue> {
        self.sensors
            .iter()
            .find(|s| s.0 == key)
            .and_then(|s| SettingValue::try_from(s.1.as_str()).ok())
    }
    fn sensor_set_setting(&mut self, key: &str, value: &str) -> bool {
        match self.sensors.iter_mut().find(|s| s.0 == key) {
            Some(s) => {
                s.1 = value.to_string();
                true
            }
            None => false,
        }
    }
    fn gps_detected(&self) -> bool {
        self.gps_detected
    }
    fn gps_guard(&mut self, f: &mut dyn FnMut(&mut crate::gps::guard::GpsGuard)) -> bool {
        self.guard.as_mut().map(f).is_some()
    }
    fn gps_guard_status(&mut self, out: &mut dyn core::fmt::Write) {
        if let Some(g) = &self.guard {
            let _ = g.format_status(out, 0);
        }
    }
    fn gps_guard_accept(&mut self) -> crate::gps::guard::AlertAccept {
        self.guard_accept
    }
    fn gps_enabled(&self) -> bool {
        self.gps_on
    }
    fn gps_info(&self) -> Option<GpsInfo> {
        self.gps
    }
    fn sensor_position(&self) -> (f64, f64) {
        (47.5, -122.25)
    }
    fn gps_format_diagnostics(&mut self, out: &mut dyn core::fmt::Write, _cap: usize) {
        let _ = out.write_str("en:1 ok:5");
    }
    fn gps_diag_report(&mut self, out: &mut dyn core::fmt::Write, _cap: usize) {
        let _ = out.write_str("diag=on cfg=uart");
    }
    fn gps_poll_interval_sec(&self) -> u32 {
        self.prefs.gps_interval
    }
    fn gps_start_once(&mut self) -> bool {
        self.gps_once += 1;
        self.gps_once_ok
    }
    fn gps_set_first_fix_timeout_sec(&mut self, sec: u32) {
        self.gps_first_fix = Some(sec);
    }
    fn gps_request_fresh_fix(&mut self) {
        self.gps_fresh += 1;
    }
    fn gps_fix_stats(&self) -> GpsFixStats {
        self.gps_stats
    }
    fn gpio(&mut self) -> u32 {
        self.gpio
    }
    fn set_gpio(&mut self, v: u32) {
        self.gpio = v;
        self.gpio_writes.push(v);
    }
    fn ota_start(&mut self) -> OtaStart {
        self.ota_calls += 1;
        self.ota.clone().unwrap_or(OtaStart::Unavailable)
    }
    fn note_secret_reply(&mut self) {
        self.secret = true;
    }
    fn buzzer_has_vibrate(&self) -> bool {
        self.vibrate
    }
    fn set_display_rotated(&mut self, _on: bool) -> Result<(), RotateError> {
        self.rotate
    }
    fn mesh_time_sync_available(&self) -> bool {
        self.time_sync
    }
    fn format_mesh_time_sync(
        &mut self,
        out: &mut dyn core::fmt::Write,
        _cap: usize,
        now: u32,
        enabled: bool,
    ) {
        let _ = write!(out, "sync {now} {enabled}");
    }
    fn has_offgrid_mode(&self) -> bool {
        self.offgrid
    }
    fn is_offgrid_active(&self) -> bool {
        self.offgrid_active
    }
    fn set_offgrid_mode(&mut self, on: bool) -> OffgridResult {
        if self.prefs.freq > 2000.0 {
            return OffgridResult::NoBand;
        }
        self.offgrid_active = on;
        if on {
            self.prefs.freq = 869.495;
        }
        OffgridResult::Retuned
    }
    fn format_pm_stats(&mut self, out: &mut dyn core::fmt::Write, _cap: usize) -> bool {
        self.pm_text.is_some_and(|t| out.write_str(t).is_ok())
    }
    fn format_cad_status(&mut self, out: &mut dyn core::fmt::Write, _cap: usize) -> bool {
        self.cad_text.is_some_and(|t| out.write_str(t).is_ok())
    }
    fn format_lbt_stats(&mut self, out: &mut dyn core::fmt::Write, _cap: usize) -> bool {
        self.lbt_text.is_some_and(|t| out.write_str(t).is_ok())
    }
    fn format_freq_error(&mut self, out: &mut dyn core::fmt::Write, _cap: usize) -> bool {
        self.freq_text.is_some_and(|t| out.write_str(t).is_ok())
    }
    fn ota_stop(&mut self) -> OtaStop {
        self.ota_calls += 1;
        self.ota_stop
    }
    fn pm_console_window_remaining_s(&self) -> u32 {
        90
    }
    fn vcontact_changed(&mut self, en: bool) {
        self.calls.push(std::format!("vcontact {en}"));
    }
    fn wifi_ip(&self, out: &mut dyn core::fmt::Write) -> bool {
        match self.wifi_ip {
            Some(ip) => out.write_str(ip).is_ok(),
            None => false,
        }
    }
}

use core::fmt::Write as _;

fn run(m: &mut Mock, cmd: &str, ts: u32) -> (Str, Effects) {
    let mut r = heapless::String::<160>::new();
    let fx = handle(cmd, ts, &mut r, m);
    (r.as_str().to_string(), fx)
}

/// Reply only.
fn say(m: &mut Mock, cmd: &str) -> Str {
    run(m, cmd, 0).0
}

fn remote(m: &mut Mock, cmd: &str) -> Str {
    run(m, cmd, 1_715_770_400).0
}

#[track_caller]
fn eq(m: &mut Mock, cmd: &str, want: &str) {
    assert_eq!(say(m, cmd), want, "local `{cmd}`");
}

#[track_caller]
fn eq_remote(m: &mut Mock, cmd: &str, want: &str) {
    assert_eq!(remote(m, cmd), want, "remote `{cmd}`");
}

fn saved(fx: &Effects) -> bool {
    fx.save.contains(SaveMask::PREFS)
}

fn hex(b: &[u8]) -> Str {
    let mut s = Str::new();
    for x in b {
        let _ = write!(s, "{x:02X}");
    }
    s
}

// ---- System ----------------------------------------------------------------------------

/// `ver` shows the whole number of a candidate, and a final's reply is as ever. The flasher and
/// scripts read it.
#[test]
fn ver_shows_the_number_of_a_final_and_of_a_candidate() {
    let mut m = Mock::repeater();
    for (version, reply) in [
        (
            "EmberMesh v1.19.0.1",
            "EmberMesh v1.19.0.1 (Build: 24 Nov 2026)",
        ),
        (
            "EmberMesh v1.19.0.1-rc.8",
            "EmberMesh v1.19.0.1-rc.8 (Build: 24 Nov 2026)",
        ),
        (
            "EmberMesh v1.19.0.1-rc.99",
            "EmberMesh v1.19.0.1-rc.99 (Build: 24 Nov 2026)",
        ),
    ] {
        m.version = version;
        eq(&mut m, "ver", reply);
    }
}

#[test]
fn system_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "ver", "v1.17.4 (Build: 24 Nov 2026)"); // CC:522
    eq(&mut m, "version", "v1.17.4 (Build: 24 Nov 2026)"); // memcmp(command, "ver", 3)
    eq(&mut m, "board", "XIAO nRF52840");
    eq(
        &mut m,
        "power",
        "batt:3900 mV usb:no solar_chg:n/a ext:no charger:no",
    ); // CC:533
    eq(&mut m, "powerx", "Unknown command"); // strcmp(command, "power")

    let (r, fx) = run(&mut m, "reboot", 0);
    assert_eq!(r, "OK - rebooting");
    assert_eq!(fx.reboot, Some(RebootKind::Normal));
    let (r, fx) = run(&mut m, "reboot soon", 0);
    assert_eq!(
        (r.as_str(), fx.reboot),
        ("OK - rebooting", Some(RebootKind::Normal))
    );
    for c in ["poweroff", "shutdown"] {
        let (r, fx) = run(&mut m, c, 0);
        assert_eq!(r, "OK - powering off");
        assert!(fx.power_off && fx.reboot.is_none());
    }
    let (r, fx) = run(&mut m, "clkreboot", 0);
    assert_eq!(r, "OK - clock reset, rebooting");
    assert_eq!(fx.reboot, Some(RebootKind::Normal));
    assert_eq!(m.clock_sets, [(1_715_770_351, TimeSource::ClockReboot)]);
    let (r, fx) = run(&mut m, "erase", 0);
    assert_eq!(r, "File system erase: OK - rebooting");
    assert!(fx.factory_reset && fx.reboot == Some(RebootKind::Normal));
    // `erase` needs sender_timestamp == 0.
    let (r, fx) = run(&mut m, "erase", 5);
    assert_eq!((r.as_str(), fx.factory_reset), ("Unknown command", false));
}

/// Every reply of the low-battery commands (`CC` 1.19.2), on each server role, local and remote.
#[cfg(any(feature = "low-battery", not(feature = "eco")))]
#[test]
fn low_battery_commands() {
    const RANGE: &str = "Error: <eco> <sleep> <resume> mV, 2100-4200, sleep < eco < resume";
    for role in [Role::Repeater, Role::RoomServer, Role::Sensor] {
        let mut m = Mock::new(role);
        for ts in [0, 1_715_770_400] {
            let say = |m: &mut Mock, cmd: &str| {
                let (r, fx) = run(m, cmd, ts);
                (r, saved(&fx))
            };
            let ok = |s: &str| (s.to_string(), true);
            let no = |s: &str| (s.to_string(), false);
            assert_eq!(
                say(&mut m, "get lowbatt"),
                no("> off, eco 3300 sleep 3200 resume 3600 mV, now 3900 mV")
            );
            assert_eq!(say(&mut m, "set lowbatt on"), ok("OK - lowbatt is now ON"));
            assert_eq!(m.prefs.lowbatt_on, 1);
            m.auto_eco = true;
            assert_eq!(
                say(&mut m, "get lowbatt"),
                no("> on, eco 3300 sleep 3200 resume 3600 mV, now 3900 mV, eco")
            );
            assert_eq!(say(&mut m, "get eco"), no("> on (low battery)"));
            assert_eq!(say(&mut m, "set eco on"), ok("OK - eco is now ON"));
            assert_eq!(say(&mut m, "get eco"), no("> on"));
            assert_eq!(
                say(&mut m, "set eco off"),
                ok("OK - eco stays on: low battery")
            );
            m.auto_eco = false;
            assert_eq!(say(&mut m, "set eco default"), ok("OK - eco is now OFF"));
            assert_eq!(say(&mut m, "get eco"), no("> off"));
            for bad in [
                "set lowbatt maybe",
                "set lowbatt ",
                "set eco 2",
                "set eco onn",
            ] {
                assert_eq!(say(&mut m, bad), no("Error: must be on or off"), "{bad}");
            }
            assert_eq!(
                say(&mut m, "set lowbatt.mv 3000 2900 3250"),
                ok("OK - eco 3000 sleep 2900 resume 3250 mV")
            );
            assert_eq!(m.prefs.lowbatt_limits().sleep, 2900);
            // The edges of the range.
            assert_eq!(
                say(&mut m, "set lowbatt.mv 2101 2100 4200 "),
                ok("OK - eco 2101 sleep 2100 resume 4200 mV")
            );
            for bad in [
                "",
                "3300",
                "3300 3200",
                "3300 3200 3600 1",
                "3300 3200 3600x",
                "3300,3200,3600",
                "3200 3200 3600",
                "3600 3200 3600",
                "3300 2099 3600",
                "3300 3200 4201",
                "-3300 3200 3600",
                "68836 3200 3600",
                "99999999999 3200 3600",
                "eco sleep resume",
                "defaults",
            ] {
                let cmd = std::format!("set lowbatt.mv {bad}");
                assert_eq!(say(&mut m, &cmd), no(RANGE), "{cmd}");
            }
            assert_eq!(m.prefs.lowbatt_limits().resume, 4200, "unchanged");
            assert_eq!(
                say(&mut m, "set lowbatt.mv default"),
                ok("OK - eco 3300 sleep 3200 resume 3600 mV")
            );
            // No battery reading: it cannot be switched on, but off.
            m.battery = 0;
            assert_eq!(
                say(&mut m, "set lowbatt on"),
                no("Error: this board has no battery reading")
            );
            assert_eq!(
                say(&mut m, "set lowbatt off"),
                ok("OK - lowbatt is now OFF")
            );
            assert_eq!(
                say(&mut m, "get lowbatt"),
                no("> off, eco 3300 sleep 3200 resume 3600 mV, now 0 mV")
            );
            m.battery = 3900;
        }
        // Only these exact names.
        eq(&mut m, "get lowbatty", "??: lowbatty");
        eq(&mut m, "get ecox", "??: ecox");
        eq(&mut m, "set lowbatt", "unknown config: lowbatt");
        eq(&mut m, "set eco", "unknown config: eco");
    }
}

#[cfg(any(feature = "low-battery", not(feature = "eco")))]
#[test]
fn low_battery_limits_are_per_cell() {
    let mut m = Mock::repeater();
    m.caps.battery_full_mv = 8400;
    m.battery = 7800;
    eq(
        &mut m,
        "get lowbatt",
        "> off, eco 3300 sleep 3200 resume 3600 mV, now 3900 mV",
    );
}

/// The build for a board that cannot read its battery: the same replies as with a reading of 0,
/// whatever the host says.
#[cfg(all(feature = "eco", not(feature = "low-battery")))]
#[test]
fn low_battery_commands_without_a_battery_reading() {
    for role in [Role::Repeater, Role::RoomServer, Role::Sensor] {
        let mut m = Mock::new(role);
        assert_eq!(m.battery, 3900);
        for (cmd, want) in [
            (
                "get lowbatt",
                "> off, eco 3300 sleep 3200 resume 3600 mV, now 0 mV",
            ),
            ("set lowbatt on", "Error: this board has no battery reading"),
            ("set lowbatt x", "Error: must be on or off"),
            ("set lowbatt off", "OK - lowbatt is now OFF"),
            (
                "set lowbatt.mv 3000 2900 3250",
                "OK - eco 3000 sleep 2900 resume 3250 mV",
            ),
            (
                "set lowbatt.mv default",
                "OK - eco 3300 sleep 3200 resume 3600 mV",
            ),
            ("get eco", "> off"),
            ("set eco on", "OK - eco is now ON"),
            ("get eco", "> on"),
            ("set eco off", "OK - eco is now OFF"),
        ] {
            eq(&mut m, cmd, want);
        }
        assert_eq!((m.prefs.lowbatt_on, m.prefs.eco_on), (0, 0));
    }
}

#[test]
fn the_companion_has_no_low_battery_mode() {
    let mut m = Mock::companion();
    eq(&mut m, "get lowbatt", "??: lowbatt");
    eq(&mut m, "get eco", "??: eco");
    eq(&mut m, "set lowbatt on", "unknown config: lowbatt on");
    eq(&mut m, "set eco on", "unknown config: eco on");
    assert_eq!((m.prefs.lowbatt_on, m.prefs.eco_on), (0, 0));
}

#[test]
fn start_gdfu_proxy() {
    for mut m in [Mock::companion(), Mock::repeater()] {
        for (gdfu, want, reboot) in [
            (
                GdfuBootloader::Proxy,
                "OK - rebooting to GDFU proxy",
                Some(RebootKind::BleOta),
            ),
            (
                GdfuBootloader::Target,
                "Err: GDFU target bootloader - use start ota",
                None,
            ),
            (
                GdfuBootloader::None,
                "Err: no GDFU Companion Bootloader",
                None,
            ),
        ] {
            m.gdfu = gdfu;
            let (r, fx) = run(&mut m, "start gdfu.proxy", 0);
            assert_eq!((r.as_str(), fx.reboot), (want, reboot));
        }
        // The whole line only.
        m.gdfu = GdfuBootloader::Proxy;
        for line in ["start gdfu.proxy now", "start gdfu.prox", "start gdfu"] {
            let (r, fx) = run(&mut m, line, 0);
            assert_eq!((r.as_str(), fx.reboot), ("Unknown command", None), "{line}");
        }
    }
    // Never over the mesh, in any role: the reply of an unknown command.
    let mut room = Mock::repeater();
    room.caps.role = Role::RoomServer;
    let mut sensor = Mock::repeater();
    sensor.caps.role = Role::Sensor;
    for mut m in [Mock::companion(), Mock::repeater(), room, sensor] {
        m.gdfu = GdfuBootloader::Proxy;
        let (r, fx) = run(&mut m, "start gdfu.proxy", 5);
        assert_eq!((r.as_str(), fx.reboot), ("Unknown command", None));
        let (r, fx) = run(&mut m, "start gdfu.proxy", 0);
        assert_eq!(r.as_str(), "OK - rebooting to GDFU proxy");
        assert_eq!(fx.reboot, Some(RebootKind::BleOta));
    }
}

#[test]
fn dfu_and_ota() {
    let mut m = Mock::repeater();
    for (dfu, want, reboots) in [
        (DfuSupport::Nrf52, "OK - rebooting to UF2 DFU", true),
        (
            DfuSupport::Esp32S3,
            "OK - rebooting to ESP32 download mode",
            true,
        ),
        (
            DfuSupport::EspOther,
            "Err: no DFU mode here - esptool resets this chip itself",
            false,
        ),
        (
            DfuSupport::None,
            "Err: no DFU bootloader on this chip - flash over SWD",
            false,
        ),
    ] {
        m.caps.dfu = dfu;
        let (r, fx) = run(&mut m, "start dfu", 0);
        assert_eq!(r, want);
        assert_eq!(fx.reboot.is_some(), reboots);
    }
    for (ota, want, kind) in [
        (None, "Err: no OTA in this build - flash over USB", None),
        (
            Some(OtaStart::RebootToDfu),
            "OK - rebooting to BLE OTA DFU",
            Some(RebootKind::BleOta),
        ),
        (
            Some(OtaStart::RebootToGdfu { target_id: 0xAB }),
            "OK: 0x000000ab",
            Some(RebootKind::BleOta),
        ),
        (
            Some(OtaStart::RebootToGdfu {
                target_id: 0xFFFF_FFFF,
            }),
            "OK: 0xffffffff",
            Some(RebootKind::BleOta),
        ),
        (
            Some(OtaStart::RebootToGdfu { target_id: 0 }),
            "OK: 0x00000000",
            Some(RebootKind::BleOta),
        ),
        (
            Some(OtaStart::WifiStarted {
                addr: [192, 168, 100, 1],
                reboot: false,
                wpa2_key: None,
                unsigned: false,
            }),
            "Started: http://192.168.100.1/update",
            None,
        ),
        (
            Some(OtaStart::WifiStarted {
                addr: [192, 168, 100, 1],
                reboot: true,
                wpa2_key: None,
                unsigned: false,
            }),
            "Started: http://192.168.100.1/update",
            Some(RebootKind::WifiOta),
        ),
        // This port's additions after ZephCore's text: the hotspot key, the dev-build warning.
        (
            Some(OtaStart::WifiStarted {
                addr: [192, 168, 100, 1],
                reboot: true,
                wpa2_key: Some(OtaApKey(*b"ABCDEFGHJKMNPQRS")),
                unsigned: false,
            }),
            "Started: http://192.168.100.1/update (WPA2 key ABCDEFGHJKMNPQRS)",
            Some(RebootKind::WifiOta),
        ),
        (
            Some(OtaStart::WifiStarted {
                addr: [192, 168, 100, 1],
                reboot: true,
                wpa2_key: None,
                unsigned: true,
            }),
            "Started: http://192.168.100.1/update (WARNING: dev build, unsigned updates accepted)",
            Some(RebootKind::WifiOta),
        ),
        (
            Some(OtaStart::WifiStarted {
                addr: [192, 168, 100, 1],
                reboot: true,
                wpa2_key: Some(OtaApKey(*b"0123456789ABCDEF")),
                unsigned: true,
            }),
            "Started: http://192.168.100.1/update (WPA2 key 0123456789ABCDEF; WARNING: dev \
             build, unsigned updates accepted)",
            Some(RebootKind::WifiOta),
        ),
        (Some(OtaStart::WifiAlready), "OTA already active", None),
        (
            Some(OtaStart::WifiError(-5)),
            "Error starting OTA: -5",
            None,
        ),
        // The uplink images (station only): the reply names the settings it needs.
        (
            Some(OtaStart::WifiStationOff),
            "Error starting OTA: WiFi is off - set uplink.wifi.ssid, uplink.wifi.psk, \
             uplink.enable on, then reboot",
            None,
        ),
        (
            Some(OtaStart::WifiNoAddress),
            "Error starting OTA: WiFi not connected - check uplink.wifi.ssid, uplink.wifi.psk \
             and get uplink.status",
            None,
        ),
        (
            Some(OtaStart::WifiStarted {
                addr: [192, 168, 1, 23],
                reboot: false,
                wpa2_key: None,
                unsigned: false,
            }),
            "Started: http://192.168.1.23/update",
            None,
        ),
        (
            Some(OtaStart::BleOpened(600)),
            "BLE OTA open for 600 s",
            None,
        ),
        (
            Some(OtaStart::BleAlready(42)),
            "BLE OTA already open (42 s left)",
            None,
        ),
        (
            Some(OtaStart::BleError(-1)),
            "Error starting BLE OTA: -1",
            None,
        ),
    ] {
        m.ota = ota;
        let (r, fx) = run(&mut m, "start ota", 0);
        assert_eq!(r, want);
        assert_eq!(fx.reboot, kind);
    }
    eq(&mut m, "stop ota", "Not supported");
    for (stop, want, kind) in [
        (OtaStop::WifiStopped { reboot: false }, "OTA stopped", None),
        (
            OtaStop::WifiStopped { reboot: true },
            "OTA stopped",
            Some(RebootKind::Normal),
        ),
        (OtaStop::BleClosed, "BLE OTA closed", None),
        (OtaStop::NotActive, "OTA not active", None),
        (OtaStop::NotSupported, "Not supported", None),
    ] {
        m.ota_stop = stop;
        let (r, fx) = run(&mut m, "stop ota", 0);
        assert_eq!(r, want);
        assert_eq!(fx.reboot, kind);
    }
}

/// The hotspot key reaches the reply only: `Debug` (logs, panics) hides it.
#[test]
fn ota_key_is_hidden_from_debug() {
    let start = OtaStart::WifiStarted {
        addr: [192, 168, 100, 1],
        reboot: true,
        wpa2_key: Some(OtaApKey(*b"SECRETKEY0123456")),
        unsigned: false,
    };
    let text = std::format!("{start:?}");
    assert!(!text.contains("SECRET"), "{text}");
    assert!(text.contains("OtaApKey(..)"), "{text}");
}

/// `ota.ap`, this port's own pref: the ESP32-S3 repeater and room server with the hotspot only.
#[test]
fn ota_ap_pref() {
    for mk in [Mock::repeater as fn() -> Mock, Mock::room] {
        let mut m = mk();
        m.caps.dfu = DfuSupport::Esp32S3;
        m.caps.ota_hotspot = true;
        eq(&mut m, "get ota.ap", "> open");
        eq(&mut m, "set ota.ap wpa", "Error: must be open or password");
        eq(&mut m, "set ota.ap ", "Error: must be open or password");
        eq(
            &mut m,
            "set ota.ap Password",
            "Error: must be open or password",
        );
        assert_eq!(m.prefs.ota_ap, 0);
        // The admin password plays no part: any admin password allows WPA2 (a fresh key per
        // `start ota`).
        crate::prefs::set_cstr(&mut m.prefs.password, "x");
        let (r, fx) = run(&mut m, "set ota.ap password", 0);
        assert_eq!(r, "OK - ota.ap=password");
        assert!(saved(&fx));
        assert_eq!(m.prefs.ota_ap, 1);
        eq(&mut m, "get ota.ap", "> password");
        let (r, fx) = run(&mut m, "set ota.ap open", 0);
        assert_eq!(r, "OK - ota.ap=open");
        assert!(saved(&fx));
        assert_eq!(m.prefs.ota_ap, 0);
    }
    // Elsewhere the key is unknown, as in ZephCore.
    let mut nrf = Mock::repeater();
    eq(&mut nrf, "get ota.ap", "??: ota.ap");
    eq(&mut nrf, "set ota.ap open", "unknown config: ota.ap open");
    // The uplink images update over their WiFi station: no hotspot, no `ota.ap`, as on the
    // observer. The stored pref is left alone.
    for mk in [Mock::repeater as fn() -> Mock, Mock::room] {
        let mut up = mk();
        up.caps.dfu = DfuSupport::Esp32S3;
        up.prefs.ota_ap = 1;
        eq(&mut up, "get ota.ap", "??: ota.ap");
        eq(&mut up, "set ota.ap open", "unknown config: ota.ap open");
        eq(
            &mut up,
            "set ota.ap password",
            "unknown config: ota.ap password",
        );
        assert_eq!(up.prefs.ota_ap, 1);
    }
    let mut comp = Mock::companion();
    comp.caps.dfu = DfuSupport::Esp32S3;
    comp.caps.ota_hotspot = true;
    eq(&mut comp, "get ota.ap", "??: ota.ap");
    eq(&mut comp, "set ota.ap open", "unknown config: ota.ap open");
    let mut sensor = Mock::new(Role::Sensor);
    sensor.caps.dfu = DfuSupport::Esp32S3;
    eq(
        &mut sensor,
        "set ota.ap password",
        "unknown config: ota.ap password",
    );
}

#[test]
fn host_formatted_replies() {
    let mut m = Mock::repeater();
    m.pm_text = Some("> on asleep 12%");
    eq(&mut m, "get pm", "> on asleep 12%");
    m.cad_text = Some("a:on o:0");
    eq(&mut m, "get cad.stats", "> a:on o:0");
    m.freq_text = Some("mean 12 Hz, min -3, max 20, 9 pkts");
    eq(
        &mut m,
        "get freqerr",
        "> mean 12 Hz, min -3, max 20, 9 pkts",
    );
    // The text is cut to the reply limit.
    m.cad_text = Some(&"c".repeat(200).leak()[..]);
    assert_eq!(remote(&mut m, "get cad.stats").len(), 160);
    m.lbt_text = Some("streak:0ms max:0ms ref:0 ceil:0");
    eq(&mut m, "get lbt.stats", "> streak:0ms max:0ms ref:0 ceil:0");
    m.lbt_text = Some(&"l".repeat(200).leak()[..]);
    assert_eq!(remote(&mut m, "get lbt.stats").len(), 160);
}

#[test]
fn powersaving() {
    let mut m = Mock::repeater();
    m.caps.power_saving = PowerSaving::Stored;
    eq(&mut m, "powersaving", "off");
    let (r, fx) = run(&mut m, "powersaving on", 0);
    assert_eq!(r, "on - Immediate effect");
    assert!(saved(&fx) && m.prefs.powersaving_enabled == 1);
    eq(&mut m, "powersaving", "on");
    eq(&mut m, "powersaving off", "off");
    assert_eq!(m.prefs.powersaving_enabled, 0);
    m.caps.power_saving = PowerSaving::LightSleep;
    eq(&mut m, "powersaving on", "on - After 90 s (console window)"); // CC:691
    m.prefs.powersaving_enabled = 0;
    m.caps.power_saving = PowerSaving::Unsupported;
    eq(&mut m, "powersaving on", "Board not supported");
    assert_eq!(m.prefs.powersaving_enabled, 0);
}

// ---- Clock -----------------------------------------------------------------------------

#[test]
fn clock_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "clock", "10:52 - 15/5/2024 UTC"); // CC:443
    // Local: sender_timestamp 0 gives the target 1, which the oracle (build epoch 0) slews to.
    eq(&mut m, "clock sync", "OK - clock slewing back 1715770350 s");
    m.now.set(1_715_770_351);
    // Remote: a newer sender time sets sender + 1 (CC:427).
    let (r, _) = run(&mut m, "clock sync", 1_800_000_000);
    assert_eq!(r, "OK - clock set: 08:00 - 15/1/2027 UTC");
    assert_eq!(
        m.clock_sets.last(),
        Some(&(1_800_000_001, TimeSource::Manual))
    );
    // An earlier sender time is set too; the clock slews to it.
    let (r, _) = run(&mut m, "clock sync", 1_700_000_000);
    assert_eq!(r, "OK - clock slewing back 100000000 s");
    assert_eq!(
        m.clock_sets.last(),
        Some(&(1_700_000_001, TimeSource::Manual))
    );
    m.now.set(1_800_000_001);
    eq(
        &mut m,
        "time 1700000000",
        "OK - clock slewing back 100000001 s",
    ); // CC:458
    eq(
        &mut m,
        "time 2000000000",
        "OK - clock set: 03:33 - 18/5/2033 UTC",
    );
    // The current second is a step, not a slew.
    m.now.set(2_000_000_000);
    eq(
        &mut m,
        "time 2000000000",
        "OK - clock set: 03:33 - 18/5/2033 UTC",
    );
    // `time` takes digits only and wraps like `_atoi`.
    eq(
        &mut m,
        "time 4294967297",
        "OK - clock slewing back 1999999999 s",
    );
    m.now.set(2_000_000_000);
    eq(&mut m, "time abc", "OK - clock slewing back 2000000000 s");
    m.now.set(2_000_000_000);
    eq(&mut m, "clockwork", "03:33 - 18/5/2033 UTC"); // prefix match, as ZephCore
}

#[test]
fn an_earlier_time_than_the_build_day_is_refused() {
    let mut m = Mock::repeater();
    m.build_epoch = 1_790_000_000;
    m.now.set(1_800_000_000);
    let sets = m.clock_sets.len();
    // Before the build day, and not after the clock: refused as before, the clock untouched.
    eq(
        &mut m,
        "time 1700000000",
        "(ERR: clock cannot go before the build day)",
    );
    eq(
        &mut m,
        "time abc",
        "(ERR: clock cannot go before the build day)",
    );
    eq(
        &mut m,
        "clock sync",
        "ERR: clock cannot go before the build day",
    ); // local: target 1
    let (r, _) = run(&mut m, "clock sync", 1_700_000_000);
    assert_eq!(r, "ERR: clock cannot go before the build day");
    // A sender time of u32::MAX would wrap to 0: refused, not slewed to the epoch.
    m.build_epoch = 0;
    let (r, _) = run(&mut m, "clock sync", u32::MAX);
    assert_eq!(r, "ERR: clock cannot go before the build day");
    assert_eq!((m.clock_sets.len(), m.now.get()), (sets, 1_800_000_000));
    m.build_epoch = 1_790_000_000;
    assert_eq!((m.clock_sets.len(), m.now.get()), (sets, 1_800_000_000));
    // From the build day on, an earlier time is slewed to (the day itself and the second after).
    eq(
        &mut m,
        "time 1790000000",
        "OK - clock slewing back 10000000 s",
    );
    m.now.set(1_800_000_000);
    let (r, _) = run(&mut m, "clock sync", 1_795_000_000);
    assert_eq!(r, "OK - clock slewing back 4999999 s");
    m.now.set(1_800_000_000);
    // A time after the clock is never refused, even before the build day.
    m.build_epoch = 1_900_000_000;
    eq(
        &mut m,
        "time 1800000100",
        "OK - clock set: 08:01 - 15/1/2027 UTC",
    );
}

// ---- Advertisement, neighbours ------------------------------------------------------------

#[test]
fn advert_and_neighbors() {
    let mut m = Mock::repeater();
    let (r, fx) = run(&mut m, "advert", 0);
    assert_eq!(r, "OK - Advert sent");
    assert_eq!(
        fx.advert,
        Some(AdvertRequest {
            flood: true,
            delay_ms: 1500
        })
    );
    let (r, fx) = run(&mut m, "advert.zerohop", 0);
    assert_eq!(r, "OK - zerohop advert sent");
    assert_eq!(
        fx.advert,
        Some(AdvertRequest {
            flood: false,
            delay_ms: 1500
        })
    );

    eq(&mut m, "neighbors", "-none-"); // RM:1245
    let n = |k: u8, heard: u32, snr: i8| Neighbor {
        pub_key: [k; 32],
        heard_timestamp: heard,
        snr,
    };
    m.neighbors = Some(std::vec![
        n(0xAA, 1_715_770_341, -12),
        n(0xBB, 1_715_770_350, 20),
        n(0xCC, 0, 3),
        n(0xDD, 1_715_770_341, 8),
    ]);
    // Newest first; the tie keeps table order; heard_timestamp 0 is an empty slot.
    eq(
        &mut m,
        "neighbors",
        "BBBBBBBB:1:20\nAAAAAAAA:10:-12\nDDDDDDDD:10:8",
    ); // RM:1236-1241
    m.neighbors = None;
    eq(&mut m, "neighbors", "not available"); // CommonCLICallbacks default

    eq(&mut m, "neighbor.remove AABBCCDD", "OK");
    assert_eq!(m.removed, [std::vec![0xAA, 0xBB, 0xCC, 0xDD]]);
    eq(&mut m, "neighbor.remove AABBC", "ERR: bad pubkey"); // fromHex: odd length
    eq(&mut m, "neighbor.remove ", "OK"); // an empty key matches every neighbour
    assert_eq!(m.removed.last(), Some(&Vec::new()));
    let long = std::format!("neighbor.remove {}", "AB".repeat(33));
    eq(&mut m, &long, "ERR: bad pubkey"); // clamped to 64 hex digits, but fromHex checks strlen
    // A companion has no neighbour table (but still routes the command).
    let mut c = Mock::companion();
    eq(&mut c, "neighbors", "not available");
    // A room server and a sensor keep none: ZephCore RoomServerMesh.cpp:1123 / SensorMesh.
    let mut room = Mock::room();
    eq(&mut room, "neighbors", "not supported");
    let mut sensor = Mock::new(Role::Sensor);
    eq(&mut sensor, "neighbors", "not supported");
    // No such key anywhere: CommonCLI.cpp:1275 "??: %s".
    for m in [&mut room, &mut sensor, &mut c, &mut Mock::repeater()] {
        eq(m, "get neighbors", "??: neighbors");
    }
}

#[test]
fn discover_neighbors() {
    let mut m = Mock::repeater();
    let (r, fx) = run(&mut m, "discover.neighbors", 0);
    assert_eq!(
        (r.as_str(), fx.discover_neighbors),
        ("OK - Discover sent", true)
    );
    eq(&mut m, "discover.neighbors   ", "OK - Discover sent");
    let (r, fx) = run(&mut m, "discover.neighbors now", 0);
    assert_eq!(r, "Err - discover.neighbors has no options"); // RM:1406
    assert!(!fx.discover_neighbors);
    // Not implemented on room servers.
    let mut room = Mock::room();
    eq(&mut room, "discover.neighbors", "Unknown command");
}

// ---- Dead-pair filter ---------------------------------------------------------------------

#[test]
fn filter_command_of_the_repeater() {
    let mut m = Mock::repeater();
    assert!(m.prefs.fwd_filter == 0 || m.prefs.fwd_filter == 1);
    m.prefs.fwd_filter = 1;
    let status = "> on, pairs 0/128, dead 0, refused req:0 anon:0, probes 0, timed out 0, sweepers \
                  on 0, refused 0";
    eq(&mut m, "filter", status);
    eq(&mut m, "filter status", status);
    eq_remote(&mut m, "filter", status);
    eq(&mut m, "  filter   dead  ", "> (none)");
    eq(&mut m, "filter top", "> (none)");
    eq(
        &mut m,
        "filter bogus",
        "Err - filter [on|off|status|dead|top|clear|sweepers on|off]",
    );
    // The request tag leads the reply, and the reply has the room of a remote one less the tag.
    eq_remote(&mut m, "ab|filter dead", "ab|> (none)");
    // `filter` followed by something else is some other command.
    eq(&mut m, "filters", "Unknown command");
    eq(&mut m, "get filter", "??: filter");

    let (r, fx) = run(&mut m, "filter off", 0);
    assert_eq!(r, "OK - filter off");
    assert!(saved(&fx) && m.prefs.fwd_filter == 0);
    assert!(say(&mut m, "filter").starts_with("> off, "));
    // Already off: the reply is the same, and nothing is saved.
    let (r, fx) = run(&mut m, "filter off", 0);
    assert_eq!(r, "OK - filter off");
    assert!(!saved(&fx));
    let (r, fx) = run(&mut m, "filter on", 0);
    assert_eq!(r, "OK - filter on");
    assert!(saved(&fx) && m.prefs.fwd_filter == 1);

    // The sweeper switch: its own pref, saved only when it changes.
    m.prefs.fwd_sweep = 1;
    let (r, fx) = run(&mut m, "filter sweepers off", 0);
    assert_eq!(r, "OK - sweepers off");
    assert!(saved(&fx) && m.prefs.fwd_sweep == 0 && m.prefs.fwd_filter == 1);
    assert!(say(&mut m, "filter").ends_with("sweepers off 0, refused 0"));
    let (_, fx) = run(&mut m, "filter sweepers off", 0);
    assert!(!saved(&fx));
    eq_remote(&mut m, "ab|filter sweepers on", "ab|OK - sweepers on");
    assert_eq!(m.prefs.fwd_sweep, 1);

    let (r, fx) = run(&mut m, "filter clear", 0);
    assert_eq!(r, "OK");
    assert!(fx.save.contains(SaveMask::FILTER) && !saved(&fx));
}

#[test]
fn filter_rate_of_the_repeater() {
    let mut m = Mock::repeater();
    assert_eq!(m.prefs.req_limit, 1);
    let status = "> on, keys 0/32, refused req:0 anon:0";
    eq(&mut m, "filter rate", status);
    eq(&mut m, "filter rate status", status);
    eq(&mut m, "  filter   rate   ", status);
    eq_remote(&mut m, "filter rate", status);
    eq_remote(
        &mut m,
        "ab|filter rate",
        "ab|> on, keys 0/32, refused req:0 anon:0",
    );
    eq(
        &mut m,
        "filter rate top",
        "Err - filter rate [on|off|status]",
    );
    eq(
        &mut m,
        "filter rate bogus",
        "Err - filter rate [on|off|status]",
    );
    // Already on: the same reply and nothing saved.
    let (r, fx) = run(&mut m, "filter rate on", 0);
    assert_eq!(r, "OK - rate limit on");
    assert!(!saved(&fx) && m.prefs.req_limit == 1);
    let (r, fx) = run(&mut m, "filter rate off", 0);
    assert_eq!(r, "OK - rate limit off");
    assert!(saved(&fx) && m.prefs.req_limit == 0);
    eq(
        &mut m,
        "filter rate",
        "> off, keys 0/32, refused req:0 anon:0",
    );
    let (r, fx) = run(&mut m, "filter rate off", 0);
    assert_eq!(r, "OK - rate limit off");
    assert!(!saved(&fx));
    let (r, fx) = run(&mut m, "filter rate on", 0);
    assert_eq!(r, "OK - rate limit on");
    assert!(saved(&fx) && m.prefs.req_limit == 1);
    // The switch is its own: the dead-pair filter and its replies are untouched.
    assert_eq!(m.prefs.fwd_filter, 1);
    eq(
        &mut m,
        "filter",
        "> on, pairs 0/128, dead 0, refused req:0 anon:0, probes 0, timed out 0, sweepers on 0, \
         refused 0",
    );
    eq(&mut m, "filter dead", "> (none)");
    eq(
        &mut m,
        "filter ratex",
        "Err - filter [on|off|status|dead|top|clear|sweepers on|off]",
    );
    eq(
        &mut m,
        "filter rat",
        "Err - filter [on|off|status|dead|top|clear|sweepers on|off]",
    );
    eq(&mut m, "filters", "Unknown command");
    eq(&mut m, "filters rate", "Unknown command");
    eq(&mut m, "get filter rate", "??: filter rate");
}

#[test]
fn filter_is_a_repeater_command_only() {
    for mut m in [Mock::room(), Mock::companion(), Mock::new(Role::Sensor)] {
        eq(&mut m, "filter", "Unknown command");
        eq(&mut m, "filter dead", "Unknown command");
        eq(&mut m, "filter rate", "Unknown command");
        eq(&mut m, "filter rate off", "Unknown command");
    }
    // A repeater host without a filter (none is built here) answers as any unknown command.
    let mut m = Mock::repeater();
    m.dead = None;
    m.limit = None;
    eq(&mut m, "filter", "Unknown command");
    eq(&mut m, "filter rate", "Unknown command");
}

#[test]
fn filter_lists_fit_a_local_reply_buffer_of_160_characters() {
    use crate::ext::dead_pair::DeadPairFilter;
    use meshcore::consts::*;
    let mut m = Mock::repeater();
    let f: &mut DeadPairFilter = m.dead.as_deref_mut().unwrap();
    for dst in 0..40u8 {
        for k in 0..10u16 {
            let mut p = meshcore::packet::Packet::new();
            p.header = ROUTE_TYPE_FLOOD | (PAYLOAD_TYPE_REQ << PH_TYPE_SHIFT);
            p.payload[0] = dst;
            p.payload[1] = 0x55;
            p.payload_len = 20;
            // The sweeper rule off, so that every pair dies; the requester is listed all the same.
            f.on_request(&p, k * 15, true, 0xEE, false);
        }
    }
    let r = say(&mut m, "filter dead");
    assert!(r.len() <= 160 && r.ends_with('+'), "{r}");
    let r = remote(&mut m, "ab|filter top");
    assert!(
        r.len() <= 160 && r.starts_with("ab|> ") && r.ends_with('+'),
        "{r}"
    );
}

// ---- Security --------------------------------------------------------------------------

/// MeshCore 1.19 `CommonCLI`: `get/set ro.password` and the rule that the admin, guest and
/// read-only passwords differ (replies from `CommonCLI.cpp` 1.19).
#[test]
fn ro_password_and_distinct_passwords() {
    for mut m in [Mock::repeater(), Mock::room(), Mock::new(Role::Sensor)] {
        eq(&mut m, "get ro.password", "> ");
        let (r, fx) = run(&mut m, "set ro.password reader", 0);
        assert_eq!(r, "OK");
        assert!(saved(&fx));
        eq(&mut m, "get ro.password", "> reader");
        assert_eq!(cstr_bytes(&m.prefs.ro_password), b"reader");
        // Prefix match, as `memcmp(config, "ro.password", 11)`.
        eq(&mut m, "get ro.passwordX", "> reader");

        // The admin password must differ from the guest and a set read-only password.
        set_cstr(&mut m.prefs.password, "admin1");
        let (r, fx) = run(&mut m, "password reader", 0);
        assert_eq!(r, "Error, must differ from guest and ro passwords");
        assert!(fx.save.is_empty());
        assert_eq!(cstr_bytes(&m.prefs.password), b"admin1");
        eq(&mut m, "set guest.password guest1", "OK");
        eq(
            &mut m,
            "password guest1",
            "Error, must differ from guest and ro passwords",
        );
        // Compared after the cut to 15 bytes, as the stored copy.
        eq(&mut m, "set guest.password 0123456789abcde", "OK");
        eq(
            &mut m,
            "password 0123456789abcdeXYZ",
            "Error, must differ from guest and ro passwords",
        );
        eq(&mut m, "password admin2", "password now: admin2");

        // A set guest password must differ from the admin and read-only ones; empty is legal.
        let (r, fx) = run(&mut m, "set guest.password admin2", 0);
        assert_eq!(r, "Error, must differ from admin and ro passwords");
        assert!(fx.save.is_empty());
        eq(
            &mut m,
            "set guest.password reader",
            "Error, must differ from admin and ro passwords",
        );
        eq(&mut m, "get guest.password", "> 0123456789abcde");
        eq(&mut m, "set guest.password ", "OK");
        eq(&mut m, "get guest.password", "> ");

        // A set read-only password must differ from the admin and guest ones.
        eq(
            &mut m,
            "set ro.password admin2",
            "Error, must differ from admin and guest passwords",
        );
        eq(&mut m, "set guest.password g", "OK");
        eq(
            &mut m,
            "set ro.password g",
            "Error, must differ from admin and guest passwords",
        );
        eq(&mut m, "get ro.password", "> reader");
        // No value (with or without the space) clears it: read-only logins off.
        let (r, fx) = run(&mut m, "set ro.password", 0);
        assert_eq!(r, "OK");
        assert!(saved(&fx));
        assert_eq!(m.prefs.ro_password, [0; 16]);
        eq(&mut m, "set ro.password x", "OK");
        eq(&mut m, "set ro.password ", "OK");
        eq(&mut m, "get ro.password", "> ");
        // With no read-only password the admin password may be anything but the guest one.
        eq(&mut m, "password reader", "password now: reader");
        // `ro.passwordX` is not the key.
        eq(
            &mut m,
            "set ro.passwordX y",
            "unknown config: ro.passwordX y",
        );
    }
    // With an empty guest password, an empty admin password is still refused first
    // (EmberMesh's own check, ahead of 1.19's guest comparison).
    let mut m = Mock::repeater();
    eq(&mut m, "password ", "Error: empty admin password");
}

#[test]
fn password_and_setperm() {
    let mut m = Mock::repeater();
    let (r, fx) = run(&mut m, "password hunter2", 0);
    assert_eq!(r, "password now: hunter2"); // CC:497
    assert!(saved(&fx));
    // An empty or blank admin password is refused and the old one kept.
    for c in ["password ", "password    "] {
        let (r, fx) = run(&mut m, c, 0);
        assert_eq!(r, "Error: empty admin password");
        assert!(fx.save.is_empty());
    }
    eq(&mut m, "password  x", "password now:  x");
    eq(&mut m, "password hunter2", "password now: hunter2");
    // An empty guest password stays legal: it means open guest (repeater) or no guest (room).
    eq(&mut m, "set guest.password ", "OK");
    // 16-byte storage: 15 characters at most.
    eq(
        &mut m,
        "password 0123456789ABCDEFGHI",
        "password now: 0123456789ABCDE",
    );

    let key = hex(&[0x11; 32]);
    // App format: permissions (hex) first.
    let (r, fx) = run(&mut m, &std::format!("setperm 03 {key}"), 0);
    assert_eq!(r, "OK");
    assert!(fx.save.contains(SaveMask::ACL));
    // Arduino format: key first, decimal permissions.
    eq(&mut m, &std::format!("setperm {key} 2"), "OK");
    assert_eq!(&m.calls[..2], ["perm 32 3", "perm 32 2"]);
    eq(&mut m, "setperm 03", "Err - bad params"); // RM:1356
    eq(&mut m, "setperm 03 zz", "OK"); // fromHex reads a non-hex digit as 0
    eq(&mut m, "setperm 03 AAB", "Err - bad pubkey");
    eq(&mut m, "setperm 03 AABB", "OK");
    eq(
        &mut m,
        &std::format!("setperm {key} 238"),
        "Err - invalid params",
    ); // host refuses
    eq(
        &mut m,
        &std::format!("setperm {key}0 2"),
        "Err - bad pubkey",
    ); // odd length
    // Remote admins may run both; room servers share them.
    let mut room = Mock::room();
    assert_eq!(remote(&mut room, &std::format!("setperm 02 {key}")), "OK");
}

#[test]
fn get_acl_local_only() {
    let mut m = Mock::repeater();
    m.acl = std::vec![(3, [0x01; 32]), (0, [0x02; 32]), (2, [0x03; 32])];
    let (r, _) = run(&mut m, "get acl", 0);
    assert_eq!(r, ""); // the reply line is empty; the list goes to the console
    assert_eq!(
        m.console,
        [
            "ACL:\r\n".to_string(), // println; entries are printf lines ending in \n only
            std::format!("03 {}\n", hex(&[1; 32])),
            std::format!("02 {}\n", hex(&[3; 32]))
        ]
    );
    // Remote: falls through to the common `get` and is unknown.
    eq_remote(&mut m, "get acl", "??: acl");
}

// ---- Room server ----------------------------------------------------------------------

#[test]
fn room_server() {
    let mut m = Mock::room();
    eq(&mut m, "room.post hello room", "OK");
    assert_eq!(m.calls, ["post hello room"]);
    eq(&mut m, "room.post   ", "Err - empty message");
    eq(&mut m, "room.post", "Err - empty message");
    eq(&mut m, "set repeat on", "ERR - repeat now deprecated"); // RS:1007
    eq(&mut m, "set repeat online", "ERR - repeat now deprecated"); // memcmp 13
    let (r, fx) = run(&mut m, "set repeat off", 0);
    assert_eq!(r, "OK - repeat is now OFF");
    assert!(saved(&fx) && m.prefs.disable_fwd == 1);
    eq(&mut m, "get repeat", "> off");
    eq(&mut m, "get role", "> room_server");
    eq(&mut m, "get allow.read.only", "> off");
    eq(&mut m, "set allow.read.only on", "OK");
    eq(&mut m, "get allow.read.only", "> on");
    eq(
        &mut m,
        "set allow.read.only maybe",
        "Error: must be on, off or default",
    );
    // `room.post` is not a repeater command.
    let mut r = Mock::repeater();
    eq(&mut r, "room.post hi", "Unknown command");
    // allow.read.only is room-server only.
    eq(&mut r, "get allow.read.only", "??: allow.read.only");
    eq(
        &mut r,
        "set allow.read.only on",
        "unknown config: allow.read.only on",
    );
}

// ---- Region -----------------------------------------------------------------------------

#[test]
fn region_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "region", "*^ F\n"); // exportTo: a lone wildcard; `^` because home_id 0 is the wildcard
    let (r, fx) = run(&mut m, "region put west", 0);
    assert_eq!(r, "OK - (flood allowed)");
    assert!(fx.save.is_empty());
    eq(&mut m, "region put pnw west", "OK - (flood allowed)");
    eq(&mut m, "region put oops nowhere", "Err - unknown parent");
    eq(&mut m, "region", "*^ F\n west F\n  pnw F\n");
    eq(&mut m, "region get pnw", " pnw (west) F");
    eq(&mut m, "region get west", " west F");
    eq(&mut m, "region get nope", "Err - unknown region");
    eq(&mut m, "region denyf pnw", "OK");
    eq(&mut m, "region get pnw", " pnw (west) ");
    eq(&mut m, "region allowf pnw", "OK");
    eq(&mut m, "region allowf nope", "Err - unknown region");
    eq(&mut m, "region list allowed", "*,west,pnw");
    eq(&mut m, "region list denied", "-none-");
    eq(
        &mut m,
        "region list bogus",
        "Err - use 'allowed' or 'denied'",
    );
    eq(&mut m, "region home", " home is *");
    eq(&mut m, "region home pnw", " home is now pnw");
    eq(&mut m, "region home", " home is pnw");
    eq(&mut m, "region default", " default scope is <null>");
    let (r, fx) = run(&mut m, "region default pnw", 0);
    assert_eq!(r, " default scope is now pnw");
    assert!(fx.save.contains(SaveMask::REGIONS));
    eq(&mut m, "region default", " default scope is pnw");
    eq(
        &mut m,
        "region default <null>",
        " default scope is now <null>",
    );
    eq(
        &mut m,
        "region default brandnew",
        " default scope is now brandnew",
    ); // auto-created
    assert_eq!(
        m.calls
            .iter()
            .filter(|c| *c == "default_region_changed")
            .count(),
        3
    );
    eq(&mut m, "region remove west", "Err - not empty");
    eq(&mut m, "region remove pnw", "OK");
    eq(&mut m, "region remove pnw", "Err - not found");
    let (r, fx) = run(&mut m, "region save", 0);
    assert_eq!(r, "OK");
    assert!(fx.save.contains(SaveMask::REGIONS) && fx.save.contains(SaveMask::PREFS));
    assert_eq!(m.prefs.discovery_mod_timestamp, 1_715_770_351);
    eq(&mut m, "region zzz", "Err - ??");
    eq(&mut m, "region put", "Err - ??");
    // A companion has no region map: `region` is an unknown command there.
    let mut c = Mock::companion();
    eq(&mut c, "region", "Unknown command");
}

#[test]
fn region_def_and_load() {
    let mut m = Mock::repeater();
    eq(&mut m, "region def", "Err - empty def");
    eq(
        &mut m,
        "region def west pnw or pdx|pnw wa sw-wa",
        "*^ F\n west F\n  pnw F\n   or F\n    pdx F\n   wa F\n    sw-wa F\n",
    );
    eq(&mut m, "region def a|", "Err - empty jump");
    eq(&mut m, "region def |x", "Err - empty name");
    eq(
        &mut m,
        "region def b|nothere",
        "Err - unknown jump: nothere",
    );
    eq(&mut m, "region def bad!name", "Err - put failed: bad!name"); // `[` would pass: is_name_char takes every byte >= 'A'

    // region load: rows until a blank line commits; an unindented command aborts.
    let mut m = Mock::repeater();
    eq(&mut m, "region load", "");
    eq(&mut m, " alpha F", "");
    eq(&mut m, "  beta", "");
    eq(&mut m, "", "OK - loaded 2 regions");
    eq(&mut m, "region", "*^ F\n alpha F\n  beta\n");
    eq(&mut m, "region load", "");
    eq(&mut m, " gamma F", "");
    eq(&mut m, "ver", "v1.17.4 (Build: 24 Nov 2026)"); // abort: the command runs
    eq(&mut m, "region", "*^ F\n alpha F\n  beta\n"); // nothing committed
    // A blank line outside a load does nothing.
    eq(&mut m, "   ", "");
}

// ---- Stats and logging ----------------------------------------------------------------------

#[test]
fn stats_and_log() {
    let mut m = Mock::repeater();
    eq(&mut m, "clear stats", "(OK - stats reset)");
    assert_eq!(m.calls, ["clear_stats"]);
    eq(
        &mut m,
        "stats-core",
        r#"{"battery_mv":3900,"uptime_secs":125,"errors":0,"queue_len":2}"#,
    );
    eq(
        &mut m,
        "stats-radio",
        r#"{"noise_floor":-110,"last_rssi":-90,"last_snr":5.25,"tx_air_secs":12,"rx_air_secs":34}"#,
    );
    eq(
        &mut m,
        "stats-packets",
        r#"{"recv":10,"sent":9,"flood_tx":4,"direct_tx":5,"flood_rx":6,"direct_rx":7,"recv_errors":1}"#,
    );
    eq(
        &mut m,
        "stats-core extra",
        r#"{"battery_mv":3900,"uptime_secs":125,"errors":0,"queue_len":2}"#,
    );
    eq(&mut m, "stats-corex", "Unknown command"); // needs end or space after the name
    for c in ["stats-core", "stats-radio", "stats-packets"] {
        eq_remote(&mut m, c, "Unknown command"); // USB only
    }
    eq(&mut m, "log start", "   logging on");
    eq(&mut m, "log stop", "   logging off");
    eq(&mut m, "log erase", "   log erased");
    eq(&mut m, "log", "   EOF");
    eq_remote(&mut m, "log", "Unknown command");
    eq_remote(&mut m, "log start", "   logging on");
}

// ---- GPS and sensors -------------------------------------------------------------------------

#[test]
fn gps_commands() {
    let mut m = Mock::repeater();
    m.prefs.gps_interval = 300;
    // MeshCore 1.18's forms (ZephCore 1.18.3).
    eq(&mut m, "gps", "Error, gps provider not found");
    eq(&mut m, "gps fix", "Error, gps provider not found");
    eq(&mut m, "gps on", "Error, gps toggle not found");
    eq(&mut m, "gps sync", "Error, gps provider not found");
    eq(&mut m, "gps diag", "Error, gps provider not found");
    eq(&mut m, "gps period 5m", "Error, gps provider not found");
    eq(&mut m, "get gps", "> not found");
    m.gps_detected = true;
    m.sensors = std::vec![("gps".to_string(), "0".to_string())];
    eq(&mut m, "gps", "> off, periodic (300s)");
    // MeshCore 1.19: `gps sync` says OK with the GPS off, and does not wake it.
    eq(&mut m, "gps sync", "OK");
    assert_eq!(m.gps_fresh, 0);
    eq(&mut m, "get gps", "> off");
    // `gps once` is its own command, never taken for `gps on`.
    eq(&mut m, "gps once", "Error, gps once not supported");
    assert_eq!((m.gps_once, m.sensors[0].1.as_str()), (1, "0"));
    m.gps_once_ok = true;
    eq(&mut m, "gps once", "OK - turning on and acquiring");
    eq(&mut m, "gps once -s", "OK - turning on and acquiring");
    assert_eq!((m.gps_once, m.sensors[0].1.as_str()), (3, "0"));
    let (r, fx) = run(&mut m, "gps on", 0);
    assert_eq!(r, "OK");
    assert!(saved(&fx) && m.prefs.gps_enabled == 1);
    assert_eq!(m.sensors[0].1, "1");
    m.gps_on = true;
    m.gps = Some(GpsInfo {
        state: GpsState::Acquiring,
        satellites: 7,
        last_fix_age_s: 30,
        next_search_s: 0,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: Some((47_500_000_000, -122_250_000_000)),
    });
    eq(
        &mut m,
        "gps",
        "> on, active, 7 sats 30s ago, periodic (300s)",
    );
    eq(
        &mut m,
        "gps fix",
        "> Fix 30s ago (7 sat), acq 0s: 47.500000, -122.250000",
    );
    // Live: the receiver says the fix is at most 2000 ms old while acquiring.
    m.gps.as_mut().unwrap().last_fix_age_s = 1;
    m.gps.as_mut().unwrap().acquiring_s = 75;
    m.gps.as_mut().unwrap().fix_live = true;
    eq(&mut m, "gps fix", "> Fix (7 sat): 47.500000, -122.250000");
    // One second old by the seconds count but older than 2000 ms: not live.
    m.gps.as_mut().unwrap().fix_live = false;
    eq(
        &mut m,
        "gps fix",
        "> Fix 1s ago (7 sat), acq 1m: 47.500000, -122.250000",
    );
    // A position without a validated fix (no fix age) is no fix.
    m.gps.as_mut().unwrap().last_fix_age_s = u32::MAX;
    eq(&mut m, "gps fix", "> No fix, acq 1m");
    eq(&mut m, "gps", "> on, active, no fix, periodic (300s)");
    m.gps.as_mut().unwrap().last_fix_age_s = 30;
    eq(
        &mut m,
        "get gps",
        "> on state=acquiring sats=7 fix=30s ago lat=47.500000 lon=-122.250000",
    );
    m.gps = Some(GpsInfo {
        state: GpsState::Standby,
        satellites: 0,
        last_fix_age_s: 0,
        next_search_s: 3600,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: None,
    });
    eq(&mut m, "gps", "> on, waiting, no fix, periodic (300s)");
    eq(&mut m, "gps fix", "> No fix");
    m.gps.as_mut().unwrap().last_fix_age_s = 7_300;
    m.gps.as_mut().unwrap().position_ndeg = Some((1_000_000_000, 2_000_000_000));
    eq(
        &mut m,
        "gps fix",
        "> Fix 2h ago (0 sat): 1.000000, 2.000000",
    );
    m.gps.as_mut().unwrap().position_ndeg = None;
    eq(
        &mut m,
        "get gps",
        "> on state=standby sats=0 no fix next=3600s",
    );
    m.gps.as_mut().unwrap().next_search_s = 0;
    eq(&mut m, "get gps", "> on state=standby sats=0 no fix");
    eq(&mut m, "gps diag", "> req:1 en:1 ok:5");
    eq(&mut m, "get gps diag", "> diag=on cfg=uart");
    eq(&mut m, "gps sync", "OK");
    assert_eq!(m.gps_fresh, 1);
    // `gps period`: its own pref, driving the duty interval.
    eq(&mut m, "gps period", "> 300");
    let (r, fx) = run(&mut m, "gps period 2h", 0);
    assert_eq!(r, "OK");
    assert!(saved(&fx) && m.prefs.gps_interval == 7200 && m.prefs.gps_enabled == 1);
    assert_eq!(m.prefs.gps_period_secs(), 7200);
    eq(&mut m, "gps period", "> 7200");
    eq(&mut m, "gps period 0", "OK");
    eq(&mut m, "gps period", "> 0 (continuous)");
    for bad in [
        "gps period x",
        "gps period 5w",
        "gps period -1",
        "gps period 1.5",
    ] {
        eq(&mut m, bad, "Error, invalid gps period");
    }
    m.gps.as_mut().unwrap().state = GpsState::Acquiring;
    m.gps.as_mut().unwrap().acquiring_s = 20;
    eq(&mut m, "gps", "> on, active, no fix, continuous");
    eq(&mut m, "gps fix", "> No fix, acq 20s");
    eq(&mut m, "gps period 300", "OK");
    eq(&mut m, "gps off", "OK");
    assert_eq!(m.prefs.gps_enabled, 0);
    eq(&mut m, "gps setloc", "OK");
    assert_eq!((m.prefs.node_lat, m.prefs.node_lon), (47.5, -122.25));
    eq(&mut m, "gps advert", "> prefs"); // the repeater default is ADVERT_LOC_PREFS
    eq(&mut m, "get advert.loc", "> prefs");
    eq(&mut m, "gps advert none", "OK");
    eq(&mut m, "gps advert", "> none");
    eq(&mut m, "gps advert share", "OK");
    eq(&mut m, "gps advert", "> share");
    eq(&mut m, "gps advert prefs", "OK");
    eq(&mut m, "gps advert bogus", "Error, invalid policy");
    eq(&mut m, "gps advert ", "Error, invalid policy");
    // `get/set advert.loc` is the same setting.
    eq(&mut m, "set advert.loc share", "OK");
    eq(&mut m, "gps advert", "> share");
    eq(&mut m, "get advert.loc", "> share");
    eq(&mut m, "set advert.loc bogus", "Error, invalid policy");
    eq(&mut m, "set advert.loc prefs", "OK");
    // set gps ...
    eq(
        &mut m,
        "set gps diag 1",
        "OK - gps diag on; run 'gps off' then 'gps on', then 'get gps diag'",
    );
    eq(&mut m, "set gps diag off", "OK - gps diag off");
    eq(
        &mut m,
        "set gps diag maybe",
        "usage: set gps diag <0|1|on|off>",
    );
    eq(&mut m, "set gps standby 600", "OK - gps standby=600 s");
    assert_eq!(m.prefs.gps_standby_max, 600);
    eq(&mut m, "get gps standby", "> 600");
    eq(&mut m, "set gps standby default", "OK - gps standby=3600 s");
    eq(&mut m, "set gps standby 0", "OK - gps standby=0 s");
    for bad in [
        "set gps standby",
        "set gps standby abc",
        "set gps standby 604801",
        "set gps standby 5 ",
        "set gps standby -1",
    ] {
        eq(
            &mut m,
            bad,
            "usage: set gps standby <seconds> | default  (0 = always power off)",
        );
    }
    eq(&mut m, "set gps duty 600", "OK - gps duty=600 s");
    eq(&mut m, "get gps duty", "> 600");
    eq(&mut m, "set gps duty 5", "OK - gps duty=10 s"); // clamped to the floor
    eq(&mut m, "set gps duty 9999999", "OK - gps duty=604800 s");
    eq(&mut m, "set gps duty 0", "OK - gps duty=0 (always on)");
    eq(&mut m, "get gps duty", "> always on (0)");
    eq(&mut m, "set gps duty default", "OK - gps duty=300 s");
    for bad in ["set gps duty", "set gps duty x", "set gps duty 1.5"] {
        eq(
            &mut m,
            bad,
            "usage: set gps duty <seconds> | default  (0 = always on)",
        );
    }
}

#[test]
fn sensor_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "sensor list", "no custom var");
    eq(&mut m, "sensor get gps", "null");
    eq(&mut m, "sensor set gps 1", "can't find custom var");
    m.sensors = std::vec![
        ("gps".to_string(), "0".to_string()),
        ("gps_interval".to_string(), "300".to_string())
    ];
    eq(&mut m, "sensor list", "2 vars\ngps=0\ngps_interval=300");
    eq(&mut m, "sensor list 1", "2 vars\ngps_interval=300");
    eq(&mut m, "sensor list 5", "no custom var");
    eq(&mut m, "sensor get gps", "> 0");
    eq(&mut m, "sensor set gps 1", "ok");
    eq(&mut m, "sensor get gps", "> 1");
    eq(&mut m, "sensor set nothing 1", "can't find custom var");
    eq(&mut m, "sensor set gps", "ok"); // the value is "null"
    // A reply that fills up pages with `... next:N`.
    m.sensors = (0..40)
        .map(|i| (std::format!("var{i}"), "1".to_string()))
        .collect();
    let r = remote(&mut m, "sensor list");
    assert!(
        r.starts_with("40 vars\nvar0=1\n") && r.contains("... next:"),
        "{r}"
    );
    assert!(r.len() <= 160, "{}", r.len());
    let next: usize = r.rsplit("next:").next().unwrap().parse().unwrap();
    let r2 = remote(&mut m, &std::format!("sensor list {next}"));
    assert!(
        r2.starts_with(&std::format!("40 vars\nvar{next}=1")),
        "{r2}"
    );
}

// ---- Radio ----------------------------------------------------------------------------------

#[test]
fn get_radio_values() {
    let mut m = Mock::repeater();
    m.prefs.freq = 869.618;
    m.prefs.bw = 62.5;
    eq(&mut m, "get radio", "> 869.618,62.5,7,5"); // CC:766, trailing zeros stripped
    m.prefs.bw = 250.0;
    m.prefs.freq = 915.0;
    eq(&mut m, "get radio", "> 915.000,250,7,5");
    eq(&mut m, "get freq", "> 915.000");
    // A host without a radio view has no active preset to show; `get radio` is unaffected.
    eq(&mut m, "get radio.active", "not available");
    eq(&mut m, "get radio", "> 915.000,250,7,5");
    eq(&mut m, "get tx", "> 22");
    eq(&mut m, "get af", "> 9.00");
    eq(&mut m, "get dutycycle", "> 10.0%");
    m.prefs.airtime_factor = 3.0;
    eq(&mut m, "get dutycycle", "> 25.0%");
    eq(&mut m, "get int.thresh", "> 0");
    eq(&mut m, "get multi.acks", "> 0");
    eq(&mut m, "get path.hash.mode", "> 1");
    eq(&mut m, "get radio.rxgain", "> on");
    eq(&mut m, "get radio.fem.rxgain", "> on");
    eq(&mut m, "get rxdelay", "> adaptive (rxdelay deprecated)");
    eq(
        &mut m,
        "get direct.txdelay",
        "> adaptive (direct.txdelay deprecated)",
    );
    eq(&mut m, "get txdelay", "> slots (est=-1.0 win=0)");
    eq(
        &mut m,
        "get agc.reset.interval",
        "Removed - Automatic AGC reset is on",
    );
    eq(&mut m, "get freqerr", "not available");
    eq(&mut m, "get cad", "> on");
    eq(&mut m, "get cad.auto", "> on");
    eq(&mut m, "get cad.offset", "> 0");
    eq(&mut m, "get cad.busycap", "> 15");
    eq(&mut m, "get cad.stats", "not available");
    eq(&mut m, "get lbt.stats", "not available");
    eq(&mut m, "get probe.interval", "> 15");
    eq(&mut m, "get dc.restarts", "> 0");
    eq(&mut m, "get extra.sf", "No extra SF configured");
    m.prefs.extra_sf = [8, 9, 0];
    eq(&mut m, "get extra.sf", "8,9");
    eq(&mut m, "get rxduty", "> 0");
}

#[test]
fn set_radio_commands() {
    let mut m = Mock::repeater();
    // set radio: new preset saved for the next boot, the radio keeps the old one.
    let (r, fx) = run(&mut m, "set radio 915.0,250,9,6", 0);
    assert_eq!(r, "OK - reboot to apply (CAD reset)"); // CC:900
    assert!(saved(&fx));
    assert_eq!(
        (m.prefs.freq, m.prefs.bw, m.prefs.sf, m.prefs.cr),
        (915.0, 250.0, 9, 6)
    );
    assert_eq!(
        fx.radio_reconfigure,
        Some(RadioChange::KeepRunning(ModemConfig {
            freq_mhz: 869.618,
            bw_khz: 62.5,
            sf: 7,
            cr: 5
        }))
    );
    assert_eq!(m.calls, ["reset_cad_stats", "apply_cad"]);
    // A coding-rate change alone keeps the CAD state.
    m.calls.clear();
    let (r, _) = run(&mut m, "set radio 915.0,250,9,7", 0);
    assert_eq!(r, "OK - reboot to apply");
    assert!(m.calls.is_empty());
    // Out of range, wrong separator.
    for bad in [
        "set radio 915.0 250 9 6",
        "set radio 100,250,9,6",
        "set radio 915,250,13,6",
        "set radio 915,600,9,6",
        "set radio 915,250,9,9",
        "set radio 915,250,9",
        // In range but no LoRa bandwidth.
        "set radio 915,100,9,6",
        "set radio 915,42,9,6",
        "set radio 915,6.9,9,6",
    ] {
        eq(
            &mut m,
            bad,
            "Error: freq 150-2500, bw 7-500 (a LoRa bandwidth), sf 5-12, cr 5-8, or default",
        );
    }
    eq(&mut m, "set radio", "unknown config: radio"); // no argument: the `radio ` prefix needs its space
    eq(
        &mut m,
        "set radio default",
        "OK - reboot to apply (CAD reset)",
    );
    assert_eq!(
        (m.prefs.freq, m.prefs.bw, m.prefs.sf, m.prefs.cr),
        (869.618, 62.5, 7, 5)
    );
    // set freq: local only.
    let (r, fx) = run(&mut m, "set freq 868.1", 0);
    assert_eq!(r, "OK - reboot to apply (CAD reset)");
    assert!(fx.radio_reconfigure.is_some());
    eq(&mut m, "set freq 868.1", "OK - reboot to apply");
    eq(
        &mut m,
        "set freq 3000",
        "Error: range 150-2500 MHz, or default",
    );
    eq(
        &mut m,
        "set freq abc",
        "Error: range 150-2500 MHz, or default",
    );
    eq_remote(&mut m, "set freq 868.1", "unknown config: freq 868.1");
    // set tx
    let (r, fx) = run(&mut m, "set tx 14", 0);
    assert_eq!(r, "OK - tx power=14 dBm");
    assert_eq!(fx.radio_reconfigure, Some(RadioChange::TxPower(14)));
    eq(&mut m, "set tx -9", "OK - tx power=-9 dBm");
    eq(&mut m, "set tx 31", "Error: range -9 to 30 dBm, or default");
    eq(
        &mut m,
        "set tx -10",
        "Error: range -9 to 30 dBm, or default",
    );
    eq(
        &mut m,
        "set tx 5abc",
        "Error: range -9 to 30 dBm, or default",
    );
    eq(&mut m, "set tx default", "OK - tx power=22 dBm");
    m.caps.build.max_tx_power_dbm = Some(20);
    eq(&mut m, "set tx 21", "Error: range -9 to 20 dBm, or default");
    // The B&Q Station G2: its PA is damaged above 19 dBm.
    m.caps.build.max_tx_power_dbm = Some(19);
    for over in ["set tx 20", "set tx 22"] {
        eq(&mut m, over, "Error: range -9 to 19 dBm, or default");
    }
    eq(&mut m, "set tx 19", "OK - tx power=19 dBm");
    // dutycycle, af
    eq(&mut m, "set dutycycle 50", "OK - 50.0%");
    assert_eq!(m.prefs.airtime_factor, 1.0);
    eq(&mut m, "set dutycycle 33.3", "OK - 33.3%");
    eq(&mut m, "set dutycycle 5", "ERROR: dutycycle must be 10-100");
    eq(
        &mut m,
        "set dutycycle 101",
        "ERROR: dutycycle must be 10-100",
    );
    eq(
        &mut m,
        "set dutycycle x",
        "ERROR: dutycycle must be 10-100, or default",
    );
    eq(&mut m, "set dutycycle default", "OK - 10.0%");
    eq(&mut m, "set af 2.5", "OK");
    assert_eq!(m.prefs.airtime_factor, 2.5);
    eq(&mut m, "set af -1", "Error: af must be 0-9");
    eq(&mut m, "set af 9.5", "Error: af must be 0-9");
    eq(&mut m, "set af nan", "Error: expected a number or default");
    eq(&mut m, "set af default", "OK");
    assert_eq!(m.prefs.airtime_factor, 9.0);
    // ignored delays
    eq(
        &mut m,
        "set rxdelay 1",
        "OK (ignored: rxdelay is now adaptive)",
    );
    eq(
        &mut m,
        "set txdelay 1",
        "OK (ignored: txdelay is now adaptive)",
    );
    eq(
        &mut m,
        "set direct.txdelay 1",
        "OK (ignored: direct.txdelay is now adaptive)",
    );
    eq(
        &mut m,
        "set agc.reset.interval 5",
        "Removed - Automatic AGC reset is on",
    );
    // knobs
    eq(&mut m, "set multi.acks 1", "OK");
    eq(&mut m, "set multi.acks 2", "Error: must be 0, 1 or default");
    eq(&mut m, "set path.hash.mode 2", "OK");
    eq(
        &mut m,
        "set path.hash.mode 3",
        "Error, must be 0, 1, 2 or default",
    );
    eq(&mut m, "set int.thresh 12", "OK");
    assert_eq!(m.prefs.interference_threshold, 12);
    for bad in [
        "set int.thresh 256",
        "set int.thresh 300",
        "set int.thresh -1",
        "set int.thresh x",
        "set int.thresh 12x",
        "set int.thresh ",
    ] {
        let (r, fx) = run(&mut m, bad, 0);
        assert_eq!(r.as_str(), "Error: range 0-255, or default", "{bad}");
        assert!(!saved(&fx) && m.prefs.interference_threshold == 12, "{bad}");
    }
    eq(&mut m, "set int.thresh 255", "OK");
    eq(&mut m, "set int.thresh 0", "OK");
    eq(&mut m, "set int.thresh default", "OK");
    eq(&mut m, "set rxduty on", "OK - rxduty=1 (reboot to apply)");
    eq(
        &mut m,
        "set rxduty maybe",
        "Error: must be 0, 1, on, or off",
    );
    // radio.rxgain without radio support still saves
    let (r, fx) = run(&mut m, "set radio.rxgain off", 0);
    assert_eq!(r, "Error: unsupported");
    assert!(saved(&fx) && m.prefs.rx_boost == 0);
    m.side_ok = true;
    eq(&mut m, "set radio.rxgain on", "OK - radio.rxgain=1");
}

#[test]
fn fem_unsupported_reply() {
    let mut m = Mock::repeater();
    eq(&mut m, "set radio.fem.rxgain 0", "Error: unsupported");
    eq(
        &mut m,
        "set radio.fem.rxgain x",
        "Error: must be 0, 1, on, or off",
    );
    assert_eq!(m.prefs.fem_rxgain, 0);
}

#[test]
fn fem_rx_gain_where_the_board_can() {
    let mut m = Mock::repeater();
    m.side_ok = true;
    eq(&mut m, "get radio.fem.rxgain", "> on");
    let (r, fx) = run(&mut m, "set radio.fem.rxgain off", 0);
    assert_eq!(r.as_str(), "OK - radio.fem.rxgain=0");
    assert!(saved(&fx) && m.prefs.fem_rxgain == 0);
    eq(&mut m, "get radio.fem.rxgain", "> off");
    eq(&mut m, "set radio.fem.rxgain 1", "OK - radio.fem.rxgain=1");
    eq(&mut m, "get radio.fem.rxgain", "> on");
    eq(&mut m, "set radio.fem.rxgain 0", "OK - radio.fem.rxgain=0");
    eq(&mut m, "set radio.fem.rxgain on", "OK - radio.fem.rxgain=1");
    // Applied live, in order; a refused argument applies nothing.
    eq(
        &mut m,
        "set radio.fem.rxgain 2",
        "Error: must be 0, 1, on, or off",
    );
    let fem: Vec<&str> = m
        .calls
        .iter()
        .map(|c| c.as_str())
        .filter(|c| c.starts_with("fem "))
        .collect();
    assert_eq!(fem, ["fem false", "fem true", "fem false", "fem true"]);
    assert_eq!(m.prefs.fem_rxgain, 1);
}

#[test]
fn tempradio() {
    let mut m = Mock::repeater();
    let (r, fx) = run(&mut m, "tempradio 869.525,125,8,5,30", 0);
    assert_eq!(r, "OK - temp params for 30 mins"); // CC:490
    assert_eq!(
        fx.radio_reconfigure,
        Some(RadioChange::Temporary {
            config: ModemConfig {
                freq_mhz: 869.525,
                bw_khz: 125.0,
                sf: 8,
                cr: 5
            },
            timeout_mins: 30
        })
    );
    let err = "Error: freq 150-2500, bw 7-500 (a LoRa bandwidth), sf 5-12, cr 5-8, timeout 1-35000";
    // The narrow bandwidths as typed, and the longest timeout.
    for ok in [
        "tempradio 869.525,7.8,8,5,5",
        "tempradio 869.525,10.4,8,5,5",
        "tempradio 869.525,15.6,8,5,5",
        "tempradio 869.525,20.8,8,5,5",
        "tempradio 869.525,31.25,8,5,5",
        "tempradio 869.525,41.7,8,5,5",
    ] {
        eq(&mut m, ok, "OK - temp params for 5 mins");
    }
    eq(
        &mut m,
        "tempradio 869.525,62.5,8,5,35000",
        "OK - temp params for 35000 mins",
    );
    for bad in [
        "tempradio 869.525,125,8,5,35001",
        "tempradio 869.525,125,8,5,-5",
        "tempradio 869.525,100,8,5,5",
        "tempradio 869.525,125,8,5,0",
        "tempradio 869.525,125,8,5",
        "tempradio 100,125,8,5,5",
        "tempradio 869,600,8,5,5",
        "tempradio 869,125,4,5,5",
    ] {
        eq(&mut m, bad, err);
    }
    m.caps.build.bw_max_khz = 1000.0;
    m.caps.build.radio_kind = crate::prefs::RadioKind::Lr2021;
    eq(
        &mut m,
        "tempradio 2445,812,8,5,5",
        "OK - temp params for 5 mins",
    );
    eq(
        &mut m,
        "tempradio 2445,1200,8,5,5",
        "Error: freq 150-2500, bw 7-1000 (a LoRa bandwidth), sf 5-12, cr 5-8, timeout 1-35000",
    );
    // An LR2021 starts at 31.25 kHz.
    eq(
        &mut m,
        "tempradio 869.5,7.8,8,5,5",
        "Error: freq 150-2500, bw 7-1000 (a LoRa bandwidth), sf 5-12, cr 5-8, timeout 1-35000",
    );
    assert!(
        m.prefs.freq < 1000.0,
        "tempradio never touches the saved prefs"
    );
}

/// An LR1110 has no 7.8 kHz: `set radio` and `tempradio` refuse it, with a range that is true for
/// it. An SX126x takes it.
#[test]
fn an_lr1110_refuses_7_8_khz() {
    let mut m = Mock::repeater();
    assert!(say(&mut m, "set radio 915,7.8,8,5").starts_with("OK"));
    eq(
        &mut m,
        "tempradio 915,7.8,8,5,5",
        "OK - temp params for 5 mins",
    );
    let mut m = Mock::repeater();
    m.caps.build.radio_kind = crate::prefs::RadioKind::Lr1110;
    let before = (m.prefs.freq, m.prefs.bw);
    let (reply, fx) = run(&mut m, "set radio 915,7.8,8,5", 0);
    assert_eq!(
        reply,
        "Error: freq 150-2500, bw 10-500 (a LoRa bandwidth), sf 5-12, cr 5-8, or default"
    );
    assert!(fx.radio_reconfigure.is_none());
    let (reply, fx) = run(&mut m, "tempradio 915,7.8,8,5,5", 0);
    assert_eq!(
        reply,
        "Error: freq 150-2500, bw 10-500 (a LoRa bandwidth), sf 5-12, cr 5-8, timeout 1-35000"
    );
    assert!(fx.radio_reconfigure.is_none());
    assert_eq!((m.prefs.freq, m.prefs.bw), before);
    assert!(say(&mut m, "set radio 915,10.4,8,5").starts_with("OK"));
}

/// A frequency the radio lacks gets the usual error with the radio's own range; a value refused
/// for anything else keeps ZephCore's text.
#[test]
fn a_frequency_the_radio_lacks_is_refused() {
    let tail = "(a LoRa bandwidth), sf 5-12, cr 5-8";
    let mut m = Mock::repeater();
    let before = m.prefs.freq;
    for (cmd, want) in [
        (
            "set radio 1000,62.5,7,5",
            std::format!("Error: freq 150-960, bw 7-500 {tail}, or default"),
        ),
        (
            "tempradio 2400,62.5,7,5,5",
            std::format!("Error: freq 150-960, bw 7-500 {tail}, timeout 1-35000"),
        ),
        (
            "set freq 1000",
            "Error: range 150-960 MHz, or default".into(),
        ),
        (
            "set radio 1000,62.5,13,5",
            std::format!("Error: freq 150-2500, bw 7-500 {tail}, or default"),
        ),
        (
            "set freq 2501",
            "Error: range 150-2500 MHz, or default".into(),
        ),
    ] {
        let (reply, fx) = run(&mut m, cmd, 0);
        assert_eq!(reply, want, "{cmd}");
        assert!(fx.radio_reconfigure.is_none(), "{cmd}");
        assert_eq!(m.prefs.freq, before, "{cmd}");
    }
    assert!(say(&mut m, "set freq 960").starts_with("OK"));

    m.caps.build.radio_kind = crate::prefs::RadioKind::Lr2021;
    m.caps.build.bw_max_khz = 1000.0;
    eq(
        &mut m,
        "set radio 1000,62.5,7,5",
        "Error: freq 150-960 or 1900-2500, bw 7-500 (a LoRa bandwidth), sf 5-12, cr 5-8, or default",
    );
    eq(
        &mut m,
        "set freq 1000",
        "Error: range 150-960 or 1900-2500 MHz, or default",
    );
    assert!(say(&mut m, "set radio 2400,812,7,5").starts_with("OK"));
    assert!(say(&mut m, "set freq 2450").starts_with("OK"));
}

// ---- Identity and naming ----------------------------------------------------------------------------

#[test]
fn name_keys_and_owner() {
    let mut m = Mock::repeater();
    eq(&mut m, "get name", "> Repeater");
    let (r, fx) = run(&mut m, "set name Hill Top", 0);
    assert_eq!(r, "OK");
    assert!(saved(&fx));
    eq(&mut m, "get name", "> Hill Top");
    for c in [
        "set name a[b",
        "set name a]b",
        "set name a\\b",
        "set name a:b",
        "set name a,b",
        "set name a?b",
        "set name a*b",
    ] {
        eq(&mut m, c, "Error: name cannot contain [ ] \\ : , ? *");
    }
    let long = std::format!("set name {}", "n".repeat(60));
    eq(&mut m, &long, "OK");
    eq(&mut m, "get name", &std::format!("> {}", "n".repeat(31)));

    let pub_hex = hex(&m.id.identity().pub_key);
    eq(&mut m, "get public.key", &std::format!("> {pub_hex}"));
    eq_remote(&mut m, "get public.key", &std::format!("> {pub_hex}")); // not USB-only
    let prv = hex(&m.id.export()[..64]);
    eq(&mut m, "get prv.key", &std::format!("> {prv}"));
    eq_remote(&mut m, "get prv.key", "??: prv.key"); // USB only
    m.key_export = false;
    eq(&mut m, "get prv.key", "??: prv.key"); // switched off: as if compiled out
    m.key_export = true;

    // set prv.key replaces the identity; not USB-gated.
    let other = LocalIdentity::from_seed(&[9u8; 32]);
    let new_prv = hex(&other.export()[..64]);
    let want_pub = hex(&other.identity().pub_key);
    let (r, fx) = run(&mut m, &std::format!("set prv.key {new_prv}"), 0);
    assert_eq!(
        r,
        std::format!("OK, reboot to apply! New pubkey: {want_pub}")
    );
    assert!(fx.save.contains(SaveMask::IDENTITY));
    assert_eq!(
        m.staged.as_ref().unwrap().identity().pub_key,
        other.identity().pub_key
    );
    m.staged = None;
    m.key_import = false;
    eq(
        &mut m,
        &std::format!("set prv.key {new_prv}"),
        &std::format!("unknown config: prv.key {new_prv}"),
    );
    assert!(m.staged.is_none());
    m.key_import = true;
    eq(&mut m, "set prv.key 00", "Error, bad key");
    eq(
        &mut m,
        &std::format!("set prv.key {}", "00".repeat(64)),
        "Error, bad key",
    );
    assert!(m.staged.is_none());
    let (r, _) = run(&mut m, &std::format!("set prv.key {new_prv}"), 77);
    assert!(r.starts_with("OK, reboot to apply!"), "{r}");

    eq(&mut m, "get owner.info", "> ");
    eq(&mut m, "set owner.info Line one|Line two", "OK");
    eq(&mut m, "get owner.info", "> Line one|Line two");
    assert_eq!(&m.prefs.owner_info[..8], b"Line one");
    assert_eq!(m.prefs.owner_info[8], b'\n');
    eq(&mut m, "set guest.password open", "OK");
    eq(&mut m, "get guest.password", "> open");
    eq(&mut m, "set lat 47.123456789", "OK");
    eq(&mut m, "get lat", "> 47.123457");
    eq(&mut m, "set lon -122.5", "OK");
    eq(&mut m, "get lon", "> -122.500000");
}

#[test]
fn set_lat_and_lon_refuse_what_is_not_a_position() {
    let mut m = Mock::repeater();
    eq(&mut m, "set lat  47.5 ", "OK");
    eq(&mut m, "set lon -122.25", "OK");
    for (name, limit, bad) in [
        ("lat", "90", "bogus"),
        ("lat", "90", ""),
        ("lat", "90", "47.5N"),
        ("lat", "90", "47,5"),
        ("lat", "90", "90.000001"),
        ("lat", "90", "-91"),
        ("lat", "90", "nan"),
        ("lat", "90", "inf"),
        ("lat", "90", "defaults"),
        ("lon", "180", "east"),
        ("lon", "180", "180.000001"),
        ("lon", "180", "-181"),
        ("lon", "180", "1e308"),
    ] {
        let (r, fx) = run(&mut m, &format!("set {name} {bad}"), 0);
        assert_eq!(
            r.as_str(),
            format!("Error: range -{limit} to {limit}, or default"),
            "{name} {bad:?}"
        );
        assert!(!saved(&fx), "{name} {bad:?}");
    }
    assert_eq!((m.prefs.node_lat, m.prefs.node_lon), (47.5, -122.25));
    for edge in [
        "set lat 90",
        "set lat -90",
        "set lon 180",
        "set lon -180",
        "set lat 4.75e1",
    ] {
        eq(&mut m, edge, "OK");
    }
    m.prefs.node_lat = 1.0;
    eq(&mut m, "set lat  default ", "OK");
    eq(&mut m, "get lat", "> 0.000000");
}

// ---- Advert and flood limits ---------------------------------------------------------------------

#[test]
fn advert_and_flood_settings() {
    let mut m = Mock::repeater();
    eq(&mut m, "get flood.advert.interval", "> 47");
    eq(&mut m, "get advert.interval", "> 0");
    eq(&mut m, "set advert.interval 120", "OK");
    eq(&mut m, "get advert.interval", "> 120");
    eq(
        &mut m,
        "set advert.interval 59",
        "Error: interval range is 60-240 minutes",
    );
    eq(
        &mut m,
        "set advert.interval 241",
        "Error: interval range is 60-240 minutes",
    );
    eq(
        &mut m,
        "set advert.interval x",
        "Error: expected 0, 60-240 minutes, or default",
    );
    eq(&mut m, "set advert.interval 61", "OK"); // stored halved: 30
    eq(&mut m, "get advert.interval", "> 60");
    eq(&mut m, "set advert.interval 0", "OK");
    eq(&mut m, "set flood.advert.interval 12", "OK");
    eq(
        &mut m,
        "set flood.advert.interval 2",
        "Error: interval range is 3-168 hours",
    );
    eq(
        &mut m,
        "set flood.advert.interval 169",
        "Error: interval range is 3-168 hours",
    );
    eq(
        &mut m,
        "set flood.advert.interval x",
        "Error: expected 0, 3-168 hours, or default",
    );
    eq(&mut m, "set flood.advert.interval 0", "OK");
    eq(&mut m, "set flood.advert.interval default", "OK");
    eq(&mut m, "get flood.advert.interval", "> 47");
    eq(&mut m, "get flood.max", "> 64");
    eq(&mut m, "get flood.max.unscoped", "> 64");
    eq(&mut m, "get flood.max.advert", "> 8");
    eq(&mut m, "set flood.max 10", "OK");
    eq(&mut m, "set flood.max.unscoped 11", "OK");
    eq(&mut m, "set flood.max.advert 12", "OK");
    assert_eq!(
        (
            m.prefs.flood_max,
            m.prefs.flood_max_unscoped,
            m.prefs.flood_max_advert
        ),
        (10, 11, 12)
    );
    eq(&mut m, "set flood.max 65", "Error: range 0-64, or default");
    eq(&mut m, "set flood.max -1", "Error: range 0-64, or default");
    eq(&mut m, "set flood.max default", "OK");
    assert_eq!(m.prefs.flood_max, 64);
    eq(&mut m, "get loop.detect", "> moderate");
    for (arg, want) in [
        ("off", "> off"),
        ("minimal", "> minimal"),
        ("strict", "> strict"),
        ("moderate", "> moderate"),
    ] {
        eq(&mut m, &std::format!("set loop.detect {arg}"), "OK");
        eq(&mut m, "get loop.detect", want);
    }
    eq(
        &mut m,
        "set loop.detect none",
        "Error, must be: off, minimal, moderate, strict, or default",
    );
    // Retired by ZephCore: an unknown setting, and the stored value stays.
    eq(&mut m, "get backoff.multiplier", "??: backoff.multiplier");
    eq(
        &mut m,
        "set backoff.multiplier 0.5",
        "unknown config: backoff.multiplier 0.5",
    );
    assert_eq!(m.prefs.backoff_multiplier, 0.2);
    eq(&mut m, "get repeat", "> on");
    eq(&mut m, "set repeat off", "OK - repeat is now OFF");
    eq(&mut m, "set repeat on", "OK - repeat is now ON");
    eq(&mut m, "set repeat maybe", "Error: must be on or off");
    eq(&mut m, "get role", "> repeater");
}

// ---- LEDs, buzzer, display, tz ---------------------------------------------------------------------

#[test]
fn leds_and_display() {
    let mut m = Mock::repeater();
    eq(&mut m, "get leds", "> on");
    eq(&mut m, "set leds off", "OK");
    eq(&mut m, "get leds", "> off");
    eq(&mut m, "set leds default", "OK");
    eq(
        &mut m,
        "set leds maybe",
        "Error: must be on, off or default",
    );
    eq(&mut m, "get leds.radio", "> tx");
    eq(&mut m, "set leds.radio rx", "OK");
    eq(&mut m, "get leds.radio", "> rx");
    eq(
        &mut m,
        "set leds.radio loud",
        "Error: must be tx, rx, all, off or default",
    );
    eq(&mut m, "get leds.hb", "> all");
    eq(&mut m, "set leds.hb unread", "OK");
    eq(&mut m, "get leds.hb", "> unread");
    eq(
        &mut m,
        "set leds.hb x",
        "Error: must be hb, unread, all, off or default",
    );
    m.caps.radio_led = false;
    m.caps.hb_led = false;
    eq(
        &mut m,
        "get leds.radio",
        "> rx (no radio LED on this board)",
    );
    eq(
        &mut m,
        "get leds.hb",
        "> unread (no heartbeat LED on this board)",
    );
    eq(
        &mut m,
        "set leds.radio all",
        "OK (no radio LED on this board)",
    );
    eq(
        &mut m,
        "set leds.hb off",
        "OK (no heartbeat LED on this board)",
    );
    eq(&mut m, "get leds.brightness", "> 100%");
    eq(
        &mut m,
        "set leds.brightness 40%",
        "OK - leds.brightness=40%",
    );
    eq(&mut m, "set leds.brightness 0", "OK - leds.brightness=0%");
    eq(&mut m, "set leds.brightness 101", "Error: must be 0-100");
    eq(&mut m, "set leds.brightness x", "Error: must be 0-100");
    eq(&mut m, "set leds.brightness 5%x", "Error: must be 0-100");
    // The buzzer is compiled out on a repeater and exists on the other roles.
    eq(&mut m, "get buzzer", "??: buzzer");
    eq(&mut m, "set buzzer 1", "unknown config: buzzer 1");
    let mut r = Mock::room();
    r.caps.buzzer = true;
    eq(&mut r, "get buzzer", "> 1 (sound+vib)");
    eq(&mut r, "set buzzer off", "OK");
    eq(&mut r, "get buzzer", "> 0 (silent)");
    eq(
        &mut r,
        "set buzzer 2",
        "Error: no vibration motor on this board - use 0 or 1",
    );
    r.vibrate = true;
    eq(&mut r, "set buzzer vibrate", "OK");
    eq(&mut r, "get buzzer", "> 2 (vibrate)");
    eq(&mut r, "set buzzer sound", "OK");
    eq(&mut r, "get buzzer", "> 3 (sound)");
    eq(&mut r, "set buzzer loud", "Error: state must be on or off");
    // display.rotate
    eq(
        &mut m,
        "get display.rotate",
        "> unsupported (panel cannot rotate)",
    );
    eq(&mut m, "set display.rotate 1", "Error: no display");
    m.caps.display = true;
    eq(
        &mut m,
        "set display.rotate 1",
        "Error: this panel cannot rotate",
    );
    m.rotate = Err(RotateError::Failed(-5));
    eq(&mut m, "set display.rotate 1", "Error: rotate failed (-5)");
    m.rotate = Ok(());
    eq(&mut m, "set display.rotate on", "OK - display.rotate=1");
    assert_eq!(m.prefs.display_rotate, 1);
    eq(
        &mut m,
        "set display.rotate x",
        "Error: must be 0, 1, on, or off",
    );
    eq(&mut m, "set input.rotate 1", "OK - input.rotate=1");
    eq(&mut m, "get input.rotate", "> 0");
    eq(
        &mut m,
        "set input.rotate x",
        "Error: must be 0, 1, on, or off",
    );
}

/// UNIT-PREFS-012 (the CLI half: `tz_offset_format_hours` and the 8-character label).
#[test]
fn unit_prefs_012_tz_text() {
    let cases: [(i16, &str, &str); 12] = [
        (0, "0.0", "UTC"),
        (120, "2.0", "UTC+2"),
        (-300, "-5.0", "UTC-5"),
        (330, "5.5", "UTC+5:30"),
        (345, "5.75", "UTC+5:45"),
        (-210, "-3.5", "UTC-3:30"),
        (-30, "-0.5", "UTC-0:30"),
        (765, "12.75", "UTC+1245"),
        (630, "10.5", "UTC+1030"),
        (840, "14.0", "UTC+14"),
        (-720, "-12.0", "UTC-12"),
        (525, "8.75", "UTC+8:45"),
    ];
    for (min, hours, label) in cases {
        let mut h = Str::new();
        let mut l = Str::new();
        super::common::tz_offset_format_hours(min, &mut h);
        super::common::tz_offset_format_label(min, &mut l);
        assert_eq!((h.as_str(), l.as_str()), (hours, label), "{min}");
        assert!(l.len() <= 8);
    }
}

/// The companion's `set tz.offset` (the phone app's, the USB console's, the screen's) switches
/// the screen's named zone back to the manual offset, so the offset that was set takes effect.
/// A refused value changes nothing.
#[test]
fn set_tz_offset_on_a_companion_switches_the_zone_to_manual() {
    let mut m = Mock::companion();
    m.prefs.tz_zone = 6;
    m.prefs.tz_offset = -7.0;
    eq(&mut m, "get tz.offset", "> -7.0");
    eq(&mut m, "set tz.offset x9", "OK");
    assert_eq!(m.prefs.tz_zone, 0, "text that is no number is 0, as before");
    m.prefs.tz_zone = 6;
    eq(&mut m, "set tz.offset 15", "Error, must be from -12 to +14");
    assert_eq!(m.prefs.tz_zone, 6, "a refusal keeps the zone");
    m.prefs.tz_zone = 6;
    m.prefs.tz_offset = -7.0;
    eq(
        &mut m,
        "set tz.offset -13",
        "Error, must be from -12 to +14",
    );
    assert_eq!((m.prefs.tz_zone, m.prefs.tz_offset), (6, -7.0));
    let (r, fx) = run(&mut m, "set tz.offset 2", 0);
    assert_eq!(r, "OK");
    assert!(saved(&fx));
    assert_eq!((m.prefs.tz_zone, m.prefs.tz_offset), (0, 2.0));
    eq(&mut m, "get tz.offset", "> 2.0");
    // The same value again, from a named zone, still switches.
    m.prefs.tz_zone = 49;
    eq(&mut m, "set tz.offset 2", "OK");
    assert_eq!(m.prefs.tz_zone, 0);
    eq(&mut m, "set tz.offset 5.75", "OK");
    eq(&mut m, "get tz.offset", "> 5.75");
}

#[test]
fn tz_offset_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "get tz.offset", "> 0.0");
    eq(&mut m, "set tz.offset 5.75", "OK - tz.offset=5.75");
    eq(&mut m, "get tz.offset", "> 5.75");
    eq(&mut m, "set tz.offset -3.5", "OK - tz.offset=-3.5");
    eq(&mut m, "set tz.offset 2", "OK - tz.offset=2.0");
    eq(
        &mut m,
        "set tz.offset 5.8",
        "Error: offset must be whole quarter hours (e.g. 5.5, 5.75)",
    );
    eq(&mut m, "set tz.offset 15", "Error: offset range is -12..14");
    eq(
        &mut m,
        "set tz.offset -13",
        "Error: offset range is -12..14",
    );
    eq(
        &mut m,
        "set tz.offset x",
        "Error: expected -12..14 or default",
    );
    eq(&mut m, "set tz.offset default", "OK - tz.offset=0.0");
}

// ---- Power, adc, bootloader ------------------------------------------------------------------------

#[test]
fn power_and_adc() {
    let mut m = Mock::repeater();
    eq(&mut m, "get pwrmgt.support", "> supported");
    eq(&mut m, "get pwrmgt.source", "> battery");
    eq(&mut m, "get pwrmgt.bootmv", "> 0 mV");
    eq(
        &mut m,
        "get pwrmgt.bootreason",
        "> Reset: ?; Shutdown: None",
    );
    m.caps.pwrmgt = false;
    eq(&mut m, "get pwrmgt.support", "> unsupported");
    eq(
        &mut m,
        "get pwrmgt.source",
        "ERROR: Power management not supported",
    );
    eq(
        &mut m,
        "get pwrmgt.bootmv",
        "ERROR: Power management not supported",
    );
    eq(&mut m, "get bootloader.ver", "> unknown");
    // No battery ADC.
    eq(
        &mut m,
        "get adc.multiplier",
        "Error: unsupported by this board",
    );
    eq(
        &mut m,
        "set adc.multiplier 1500",
        "Error: unsupported by this board",
    );
    eq(
        &mut m,
        "set adc.multiplier target 4000",
        "Error: unsupported by this board",
    );
    m.adc = 2000.0;
    m.adc_ok = true;
    eq(
        &mut m,
        "get adc.multiplier",
        "> 2000.000  (3900 mV, target >= 4190 mV for 100%)",
    );
    m.battery = 0;
    eq(&mut m, "get adc.multiplier", "> 2000.000  (no ADC reading)");
    eq(
        &mut m,
        "set adc.multiplier target 4000",
        "Error: no ADC reading on this board",
    );
    eq(
        &mut m,
        "set adc.multiplier full",
        "Error: no ADC reading on this board",
    );
    m.battery = 3900;
    eq(
        &mut m,
        "set adc.multiplier target",
        "Error: need mV target  (e.g. set adc.multiplier target 4173)",
    );
    eq(
        &mut m,
        "set adc.multiplier target 2000",
        "Error: target out of range (3000-4400 mV)",
    );
    eq(
        &mut m,
        "set adc.multiplier target 4000",
        "OK - multiplier 2000.000 -> 2051.282  (3900 -> 4000 mV)",
    );
    eq(
        &mut m,
        "set adc.multiplier full",
        "OK - multiplier 2051.282 -> 2203.813  (3900 -> 4190 mV)",
    );
    eq(
        &mut m,
        "set adc.multiplier 1500",
        "OK - multiplier set to 1500.000",
    );
    eq(
        &mut m,
        "set adc.multiplier 0",
        "OK - using default board multiplier",
    );
    eq(
        &mut m,
        "set adc.multiplier 50",
        "Error: invalid multiplier (0 to reset, 100-30000, or default)",
    );
    eq(
        &mut m,
        "set adc.multiplier x",
        "Error: invalid multiplier (0 to reset, 100-30000, or default)",
    );
    eq(
        &mut m,
        "set adc.multiplier -5",
        "Error: invalid multiplier (0 to reset, 100-30000, or default)",
    );
}

// ---- CAD, extra SF, time sync ---------------------------------------------------------------------

#[test]
fn cad_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "set cad.auto off", "OK");
    eq(&mut m, "get cad.auto", "> off");
    eq(
        &mut m,
        "set cad.auto x",
        "Error: must be on, off or default",
    );
    eq(&mut m, "set cad.offset 5", "OK");
    eq(&mut m, "get cad.offset", "> 5");
    eq(&mut m, "set cad.offset 13", "Error: offset range is -8..12");
    eq(&mut m, "set cad.offset -9", "Error: offset range is -8..12");
    eq(
        &mut m,
        "set cad.offset x",
        "Error: expected -8..12 or default",
    );
    eq(&mut m, "set probe.interval 0", "OK");
    eq(
        &mut m,
        "set probe.interval 9",
        "Error: interval is 0 (probing off) or 10-255 seconds",
    );
    eq(
        &mut m,
        "set probe.interval x",
        "Error: interval is 0 (probing off), 10-255 seconds, or default",
    );
    eq(
        &mut m,
        "set probe.interval 256",
        "Error: interval is 0 (probing off) or 10-255 seconds",
    );
    eq(&mut m, "get cad.ceiling", "> 15");
    eq(&mut m, "set cad.ceiling 5", "OK");
    eq(&mut m, "get cad.ceiling", "> 5");
    eq(&mut m, "set cad.ceiling 59", "OK");
    for bad in ["4", "60", "0", "-1", "256", "x", ""] {
        eq(
            &mut m,
            &std::format!("set cad.ceiling {bad}"),
            "Error: ceiling is 5-59 seconds, or default",
        );
    }
    assert_eq!(m.prefs.cad_ceiling, 59);
    eq(&mut m, "set cad.ceiling default", "OK");
    assert_eq!(m.prefs.cad_ceiling, 15);
    eq(&mut m, "set cad.busycap 0", "OK");
    eq(&mut m, "get cad.busycap", "> 0 (off)");
    eq(
        &mut m,
        "set cad.busycap 5",
        "Error: busycap is 0 (off) or 10-90 percent",
    );
    eq(
        &mut m,
        "set cad.busycap x",
        "Error: busycap is 0 (off), 10-90 percent, or default",
    );
    m.calls.clear();
    eq(
        &mut m,
        "set cad.reset",
        "OK - CAD probe stats cleared, detPeak offset reset to 0",
    );
    assert_eq!(m.prefs.cad_offset, 0);
    assert_eq!(m.calls, ["reset_cad_stats", "apply_cad"]);
}

#[test]
fn extra_sf_and_timesync() {
    let mut m = Mock::repeater();
    eq(
        &mut m,
        "set extra.sf 8 9",
        "Error: unsupported or invalid extra SF config",
    );
    m.side_ok = true;
    eq(&mut m, "set extra.sf 8 9", "OK - extra SFs set");
    assert_eq!(m.prefs.extra_sf, [8, 9, 0]);
    eq(&mut m, "set extra.sf off", "OK - extra SFs cleared");
    assert_eq!(m.prefs.extra_sf, [0, 0, 0]);
    eq(
        &mut m,
        "set extra.sf 8 9 10 11",
        "Error: at most 3 extra SFs",
    );
    eq(&mut m, "get meshtimesync", "not available");
    eq(&mut m, "set meshtimesync on", "not available");
    m.time_sync = true;
    eq(&mut m, "get meshtimesync", "sync 1715770351 false");
    eq(&mut m, "set meshtimesync on", "OK - meshtimesync on");
    eq(&mut m, "get meshtimesync", "sync 1715770351 true");
    eq(
        &mut m,
        "set meshtimesync x",
        "Error: must be on, off or default",
    );
}

// ---- Fall-through texts ---------------------------------------------------------------------------

#[test]
fn unknown_commands() {
    let mut m = Mock::repeater();
    eq(&mut m, "frobnicate", "Unknown command");
    eq(&mut m, "get frobnicate", "??: frobnicate");
    eq(&mut m, "set frobnicate 1", "unknown config: frobnicate 1");
    eq(&mut m, "get", "Unknown command");
    eq(&mut m, "get ", "??: ");
    // Features compiled out answer with the generic texts: uplink/mem/wifi on a repeater.
    eq(&mut m, "get uplink.status", "??: uplink.status");
    eq(
        &mut m,
        "set uplink.enable on",
        "unknown config: uplink.enable on",
    );
    eq(&mut m, "get mem", "??: mem");
    eq(&mut m, "get loop.wakes", "??: loop.wakes");
    eq(&mut m, "get wifi.ssid", "??: wifi.ssid");
    eq(&mut m, "help", "Unknown command");
    eq(&mut m, "get pm", "Error: no light sleep on this build");
    // Commands are case sensitive.
    eq(&mut m, "VER", "Unknown command");
    eq(&mut m, "Reboot", "Unknown command");
    // Leading spaces are skipped; a request tag is reflected.
    eq(&mut m, "   ver", "v1.17.4 (Build: 24 Nov 2026)");
    eq(&mut m, "a7|ver", "a7|v1.17.4 (Build: 24 Nov 2026)");
    eq(&mut m, "a7|reboot", "a7|OK - rebooting");
    eq(&mut m, "ab|c", "Unknown command"); // too short for a tag: length must exceed 4
    eq(&mut m, "a|bcdef", "Unknown command");
    eq(&mut m, "", "");
}

// ---- Reply limits ---------------------------------------------------------------------------------

#[test]
fn replies_are_bounded() {
    let mut m = Mock::repeater();
    // An unknown config echoes up to 230 characters; a remote reply holds at most 160.
    let long = std::format!("set {}", "x".repeat(200));
    let (r, _) = run(&mut m, &long, 5);
    assert_eq!(r.len(), 160);
    assert!(r.starts_with("unknown config: xxx"));
    // A local caller with a bigger buffer gets all of it (255 at most).
    let mut big = heapless::String::<255>::new();
    handle(&long, 0, &mut big, &mut m);
    assert_eq!(big.len(), 16 + 200);
    // The tag counts against the 160 bytes.
    let tagged = std::format!("ab|{long}");
    let (r, _) = run(&mut m, &tagged, 5);
    assert_eq!(r.len(), 160);
    assert!(r.starts_with("ab|unknown config: "));
    // Multi-byte text is cut on a character boundary.
    let wide = std::format!("set {}", "é".repeat(100));
    let (r, _) = run(&mut m, &wide, 5);
    assert!(r.len() <= 160 && r.is_char_boundary(r.len()));
    // A NUL ends the command.
    eq(&mut m, "ver\0junk", "v1.17.4 (Build: 24 Nov 2026)");
}

#[test]
fn hostile_input_never_panics() {
    let mut m = Mock::repeater();
    m.neighbors = Some(Vec::new());
    m.gps_detected = true;
    let seeds = [
        "set radio ,,,",
        "set radio 1e999,1e999,99999999999,-1",
        "set tx 99999999999999999999",
        "setperm ",
        "setperm  ",
        "setperm ff ",
        "neighbor.remove \u{0}",
        "region def |||",
        "region def ,",
        "region put \u{ff}\u{ff} x",
        "region load",
        " ",
        "region",
        "sensor list 99999999999",
        "sensor list -1",
        "sensor set",
        "time ",
        "get dutycycle",
        "set dutycycle 1e-45",
        "set af 1e-45",
        "tempradio ,,,,",
        "set lat 1e308",
        "set tz.offset 1e30",
        "set owner.info |||||",
        "set gps duty 99999999999999",
        "set prv.key zz",
        "set name ",
        "password ",
        "set extra.sf 1 2 3 4 5 6",
        "x|",
        "\u{7f}|\u{7f}|\u{7f}",
    ];
    for s in seeds {
        for ts in [0u32, 1, u32::MAX] {
            let mut r = heapless::String::<160>::new();
            handle(s, ts, &mut r, &mut m);
            assert!(r.len() <= 160);
        }
    }
    // A pseudo-random sweep over short strings of CLI-ish bytes.
    let alphabet = b"gets radiouf0123456789.,-| \x00\xc3\xa9%";
    let mut x = 0x1234_5678u32;
    for _ in 0..3000 {
        let mut buf = [0u8; 24];
        let n = (x % 24) as usize;
        for b in buf.iter_mut().take(n) {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *b = alphabet[(x >> 16) as usize % alphabet.len()];
        }
        let mut r = heapless::String::<160>::new();
        handle_bytes(&buf[..n], x & 1, &mut r, &mut m);
    }
}

// ---- Companion ------------------------------------------------------------------------------------

/// A board with two cells in series (the LilyGo T-Beam 1W, no auto-shutdown): the default and the
/// limit are the pack's.
#[test]
fn battery_alert_scales_with_the_cells_in_series() {
    let mut m = Mock::companion();
    m.caps.auto_shutdown = false;
    m.prefs.v_battery_alert_mv = BATTERY_ALERT_BOARD_DEFAULT;
    // Every one-cell board: its full voltage is 4160 to 4200 mV.
    for full in [4160, 4190, 4200] {
        m.caps.battery_full_mv = full;
        assert_eq!(m.caps.battery_cells(), 1, "{full}");
        eq(
            &mut m,
            "get v.batteryalert",
            "v.batteryalert: default (3500 mV)",
        );
    }
    m.caps.battery_full_mv = 0;
    assert_eq!(m.caps.battery_cells(), 1, "no reading");
    m.caps.battery_full_mv = u16::MAX;
    assert_eq!(m.caps.battery_cells(), 15);

    m.caps.battery_full_mv = 8400;
    eq(
        &mut m,
        "get v.batteryalert",
        "v.batteryalert: default (7000 mV)",
    );
    for mv in [6800, 10_000] {
        let (r, fx) = run(&mut m, &std::format!("set v.batteryalert {mv}"), 0);
        assert_eq!(r, std::format!("OK - v.batteryalert {mv} mV"));
        assert!(fx.rearm_battery_alert && saved(&fx));
        assert_eq!(m.prefs.v_battery_alert_mv, mv);
    }
    for bad in ["10001", "-5", "12x"] {
        eq(
            &mut m,
            &std::format!("set v.batteryalert {bad}"),
            "ERROR: use 0 (off), 1-10000 mV, or default",
        );
    }
    assert_eq!(
        m.prefs.v_battery_alert_mv, 10_000,
        "a bad value changes nothing"
    );
    eq(
        &mut m,
        "set v.batteryalert default",
        "OK - v.batteryalert default (7000 mV)",
    );
}

#[test]
fn screen_wake_get_and_set() {
    let mut m = Mock::companion();
    m.caps.screen_wake = true;
    m.prefs.wake_on_msg = 1;
    eq(&mut m, "get screen.wake", "screen.wake: on");
    for (arg, want, value) in [
        ("off", "OK - screen.wake off", 0),
        ("on", "OK - screen.wake on", 1),
        ("0", "OK - screen.wake off", 0),
        ("1", "OK - screen.wake on", 1),
    ] {
        let (r, fx) = run(&mut m, &std::format!("set screen.wake {arg}"), 0);
        assert_eq!(r, want);
        assert!(saved(&fx));
        assert_eq!(m.prefs.wake_on_msg, value);
    }
    eq(&mut m, "set screen.wake off", "OK - screen.wake off");
    eq(&mut m, "get screen.wake", "screen.wake: off");
    for bad in ["maybe", "2", "onx"] {
        let (r, fx) = run(&mut m, &std::format!("set screen.wake {bad}"), 0);
        assert_eq!(r, "ERROR: use on|off|1|0");
        assert!(!saved(&fx));
        assert_eq!(m.prefs.wake_on_msg, 0, "a bad value changes nothing");
    }
    eq(
        &mut m,
        "help",
        "Companion extras (get|set):\r\n autoshutdown <mV>, 0 = off\r\n v.contact on|off\r\n v.batteryalert <mV>|0|default\r\n screen.wake on|off",
    );
}

#[test]
fn screen_wake_is_local_and_needs_the_capability() {
    let mut m = Mock::companion();
    m.caps.screen_wake = true;
    m.prefs.wake_on_msg = 1;
    eq_remote(&mut m, "get screen.wake", "Unknown command");
    eq_remote(&mut m, "set screen.wake off", "Unknown command");
    assert_eq!(m.prefs.wake_on_msg, 1);

    m.caps.screen_wake = false;
    eq(&mut m, "get screen.wake", "??: screen.wake");
    let (r, fx) = run(&mut m, "set screen.wake off", 0);
    assert!(r.starts_with("unknown config: "), "{r}");
    assert!(!saved(&fx));
    assert_eq!(m.prefs.wake_on_msg, 1);
}

#[test]
fn companion_wifi_refuses_a_name_or_password_that_cannot_work() {
    let mut m = Mock::companion();
    m.caps.companion_wifi = true;
    let ssid = "s".repeat(32);
    let psk = "p".repeat(63);
    let (_, fx) = run(&mut m, &format!("set wifi.ssid {ssid}"), 0);
    assert!(saved(&fx));
    let (_, fx) = run(&mut m, &format!("set wifi.pwd {psk}"), 0);
    assert!(saved(&fx));
    let kept = (m.prefs.wifi_ssid, m.prefs.wifi_pwd);
    for (line, want) in [
        (
            format!("set wifi.ssid {ssid}s"),
            "Error: SSID must be 1-32 characters",
        ),
        (
            "set wifi.pwd 1234567".into(),
            "Error: password must be 8-63 characters",
        ),
        (
            format!("set wifi.pwd {psk}p"),
            "Error: password must be 8-63 characters",
        ),
    ] {
        let (r, fx) = run(&mut m, &line, 0);
        assert_eq!(r.as_str(), want, "{line}");
        assert!(!saved(&fx), "{line}");
    }
    assert_eq!((m.prefs.wifi_ssid, m.prefs.wifi_pwd), kept);
    eq(
        &mut m,
        "set wifi.pwd 12345678",
        "> wifi.pwd updated (reboot to apply)",
    );
    // An empty value still clears the field (an empty password: an open network).
    eq(
        &mut m,
        "set wifi.pwd ",
        "> wifi.pwd updated (reboot to apply)",
    );
    eq(
        &mut m,
        "set wifi.ssid ",
        "> wifi.ssid is now  (set wifi.pwd too, then reboot)",
    );
    assert_eq!((m.prefs.wifi_ssid[0], m.prefs.wifi_pwd[0]), (0, 0));
}

#[test]
fn companion_local() {
    let mut m = Mock::companion();
    m.caps.companion_wifi = true;
    eq(&mut m, "get role", "> companion");
    eq(&mut m, "ver", "v1.17.4 (Build: 24 Nov 2026)");
    eq(
        &mut m,
        "help",
        "Companion extras (get|set):\r\n autoshutdown <mV>, 0 = off\r\n v.contact on|off\r\n v.batteryalert <mV>|0|default",
    );
    eq(
        &mut m,
        "?",
        "Companion extras (get|set):\r\n autoshutdown <mV>, 0 = off\r\n v.contact on|off\r\n v.batteryalert <mV>|0|default",
    );
    m.caps.auto_shutdown = false;
    eq(
        &mut m,
        "help",
        "Companion extras (get|set):\r\n v.contact on|off\r\n v.batteryalert <mV>|0|default",
    );
    eq(&mut m, "get autoshutdown", "??: autoshutdown");
    m.caps.auto_shutdown = true;
    // v.contact
    eq(&mut m, "get v.contact", "v.contact: on");
    eq(&mut m, "set v.contact off", "OK - v.contact off");
    assert_eq!(m.calls, ["vcontact false"]);
    eq(&mut m, "get v.contact", "v.contact: off");
    eq(&mut m, "set v.contact off", "OK - v.contact off");
    assert_eq!(m.calls.len(), 1, "no change, no notification");
    eq(&mut m, "set v.contact 1", "OK - v.contact on");
    eq(&mut m, "set v.contact maybe", "ERROR: use on|off|1|0");
    // contacts.overflow (off by default)
    eq(&mut m, "get contacts.overflow", "contacts.overflow: off");
    let (r, fx) = run(&mut m, "set contacts.overflow on", 0);
    assert_eq!(r, "OK - contacts.overflow on");
    assert!(saved(&fx));
    assert_eq!(m.prefs.contact_overflow, 1);
    eq(&mut m, "get contacts.overflow", "contacts.overflow: on");
    eq(
        &mut m,
        "set contacts.overflow maybe",
        "ERROR: use on|off|1|0",
    );
    assert_eq!(m.prefs.contact_overflow, 1, "a bad value changes nothing");
    eq(
        &mut m,
        "set contacts.overflow 0",
        "OK - contacts.overflow off",
    );
    assert_eq!(m.prefs.contact_overflow, 0);
    // v.batteryalert
    eq(
        &mut m,
        "get v.batteryalert",
        "v.batteryalert: default (3400 mV)",
    );
    let (r, fx) = run(&mut m, "set v.batteryalert 3600", 0);
    assert_eq!(r, "OK - v.batteryalert 3600 mV");
    assert!(fx.rearm_battery_alert && saved(&fx));
    eq(&mut m, "get v.batteryalert", "v.batteryalert: 3600 mV");
    eq(&mut m, "set v.batteryalert 0", "OK - v.batteryalert off");
    eq(&mut m, "get v.batteryalert", "v.batteryalert: off");
    eq(
        &mut m,
        "set v.batteryalert default",
        "OK - v.batteryalert default (3400 mV)",
    );
    eq(
        &mut m,
        "set v.batteryalert 5001",
        "ERROR: use 0 (off), 1-5000 mV, or default",
    );
    eq(
        &mut m,
        "set v.batteryalert -5",
        "ERROR: use 0 (off), 1-5000 mV, or default",
    );
    eq(
        &mut m,
        "set v.batteryalert 12x",
        "ERROR: use 0 (off), 1-5000 mV, or default",
    );
    eq(
        &mut m,
        "set v.batteryalert 5000",
        "OK - v.batteryalert 5000 mV",
    );
    // autoshutdown
    eq(&mut m, "get autoshutdown", "autoshutdown: 3200 mV");
    let (r, fx) = run(&mut m, "set autoshutdown 3300", 0);
    assert_eq!(r, "OK - autoshutdown 3300 mV");
    assert!(fx.reset_shutdown_count && saved(&fx) && m.prefs.auto_shutdown_set == 1);
    eq(&mut m, "set autoshutdown 0", "OK - autoshutdown off");
    eq(&mut m, "get autoshutdown", "autoshutdown: off");
    eq(
        &mut m,
        "set autoshutdown abc",
        "ERROR: numbers only (0 = off, 1-5000 mV)",
    );
    eq(
        &mut m,
        "set autoshutdown 9999",
        "ERROR: must be 0 (off) or 1-5000 mV",
    );
    // the repeater-only commands are absent
    eq(&mut m, "setperm 03 AABB", "Unknown command");
    eq(&mut m, "get acl", "??: acl");
    eq(&mut m, "room.post hi", "Unknown command");
    // companion-only rejections
    eq(
        &mut m,
        "set int.thresh 1",
        "Error: not supported on companion",
    );
    eq(
        &mut m,
        "set backoff.multiplier 1",
        "unknown config: backoff.multiplier 1",
    );
    eq(
        &mut m,
        "set loop.detect off",
        "Error: not supported on companion",
    );
    // wifi
    eq(&mut m, "get wifi.ssid", "> (not set)");
    eq(
        &mut m,
        "set wifi.ssid Home Net",
        "> wifi.ssid is now Home Net (set wifi.pwd too, then reboot)",
    );
    eq(&mut m, "get wifi.ssid", "> Home Net");
    eq(
        &mut m,
        "set wifi.pwd s3cretpw",
        "> wifi.pwd updated (reboot to apply)",
    );
    eq(&mut m, "get wifi.pwd", "> s3cretpw");
    // A remote contact never reads it (upstream lets one): not among its commands.
    let (r, _) = run(&mut m, "get wifi.pwd", 1_715_770_400);
    assert!(!r.contains("s3cretpw"), "{r}");
    let (r, _) = run(&mut m, "01|get wifi.pwd", 1_715_770_400);
    assert!(!r.contains("s3cretpw"), "{r}");
    eq(&mut m, "get wifi.enabled", "> 1");
    eq(
        &mut m,
        "set wifi.enabled 0",
        "> wifi.enabled is now 0 (reboot to apply)",
    );
    eq(&mut m, "get wifi.status", "> disconnected");
    eq(&mut m, "get wifi.ip", "> (not connected)");
    m.wifi_ip = Some("192.168.1.9");
    eq(&mut m, "get wifi.ip", "> 192.168.1.9");
    eq(
        &mut m,
        "set wifi.clear",
        "> wifi config cleared (reboot to apply)",
    );
    eq(&mut m, "get wifi.ssid", "> (not set)");
    // off-grid repeat
    m.offgrid = true;
    eq(&mut m, "get repeat", "> off");
    eq(
        &mut m,
        "set repeat on",
        "OK - repeat is now ON (869.495 MHz)",
    );
    eq(&mut m, "get repeat", "> on");
    eq(&mut m, "set repeat maybe", "Error: must be on or off");
    m.prefs.freq = 2445.0;
    eq(
        &mut m,
        "set repeat on",
        "Error: no off-grid frequency for this band",
    );
    eq_remote(&mut m, "set repeat on", "Unknown command"); // not in the upstream set
}

#[test]
fn companion_wifi_compiled_out() {
    let mut m = Mock::companion();
    eq(&mut m, "get wifi.ssid", "??: wifi.ssid");
    eq(&mut m, "set wifi.ssid x", "unknown config: wifi.ssid x");
}

#[test]
fn companion_remote_filter() {
    let mut m = Mock::companion();
    // Upstream's companion commands pass...
    for (c, want) in [
        ("get radio", "> 869.618,62.5,7,5"),
        ("get freq", "> 869.618"),
        ("get name", "> "),
        ("board", "XIAO nRF52840"),
        ("ver", "v1.17.4 (Build: 24 Nov 2026)"),
        ("get tz.offset", "> 0.0"),
        ("reboot", "OK - rebooting"),
        ("set name Boat", "OK"),
        ("get tx", "> 22"),
    ] {
        eq_remote(&mut m, c, want);
    }
    // ...and ZephCore's own stay local, answered `Unknown command` (with the tag reflected).
    for c in [
        "start ota",
        "erase",
        "get prv.key",
        "set prv.key 00",
        "clkreboot",
        "help",
        "get v.contact",
        "set v.contact off",
        "get autoshutdown",
        "get public.key",
        "get role",
        "advert",
        "set freq 868",
        "clock",
        "get leds",
        "set cad.auto on",
        "get cad.stats",
    ] {
        eq_remote(&mut m, c, "Unknown command");
    }
    assert_eq!(run(&mut m, "ab|advert", 9).0, "ab|Unknown command");
    assert_eq!(
        run(&mut m, "ab|ver", 9).0,
        "ab|v1.17.4 (Build: 24 Nov 2026)"
    );
    // Exact entries do not take arguments; prefix entries need the trailing space.
    eq_remote(&mut m, "get radio x", "Unknown command");
    eq_remote(&mut m, "set cad.auto on", "Unknown command");
    assert_eq!(m.prefs.cad_auto, 1);
    // A blank line is `Unknown command` on a companion (the reply is otherwise empty).
    eq_remote(&mut m, "", "Unknown command");
    eq(&mut m, "", "Unknown command"); // ZephCore: the common CLI answers an empty line
}

#[test]
fn companion_tag_is_stripped_locally_too() {
    let mut m = Mock::companion();
    assert_eq!(run(&mut m, "x1|get role", 0).0, "x1|> companion");
}

// ---- Misc units -----------------------------------------------------------------------------------

#[test]
fn effects_are_empty_for_reads() {
    let mut m = Mock::repeater();
    for c in [
        "get name",
        "get radio",
        "ver",
        "clock",
        "neighbors",
        "region",
        "get tz.offset",
        "stats-core",
    ] {
        let (_, fx) = run(&mut m, c, 0);
        assert!(fx.is_none(), "{c}: {fx:?}");
    }
}

#[test]
fn save_prefs_clears_stray_advert_interval() {
    // CommonCLI::savePrefs: an advert interval under 60 minutes means off.
    let mut m = Mock::repeater();
    m.prefs.advert_interval = 20; // 40 minutes
    run(&mut m, "set name x", 0);
    assert_eq!(m.prefs.advert_interval, 0);
    m.prefs.advert_interval = 45; // 90 minutes
    run(&mut m, "set name y", 0);
    assert_eq!(m.prefs.advert_interval, 45);
}

#[test]
fn uptime_free_of_host_state() {
    // `ModemConfig` and `Effects` are plain data.
    let a = ModemConfig {
        freq_mhz: 1.0,
        bw_khz: 2.0,
        sf: 7,
        cr: 5,
    };
    assert_eq!(a, a);
    let _ = (
        RebootKind::Normal,
        AdvertRequest {
            flood: true,
            delay_ms: 0,
        },
    );
    let _ = set_cstr;
}

// ---- nRF54L15 board facts (XIAO nRF54L15 build) ----------------------------------------------------
//
// Conformance against ZephCore 1.18.2 (zephcore/zephcore), the reference for the board-specific CLI
// strings. The XIAO build has no BLE or WiFi OTA (nRF54 targets do not use sysbuild, so
// CONFIG_ZEPHCORE_BLE_OTA and CONFIG_ZEPHCORE_WIFI_OTA stay off; CMakeLists.txt puts both OTA
// blocks inside `if(ZEPHCORE_PLATFORM STREQUAL "esp32")`). The mock below stands for the nRF54L
// build: `DfuSupport::None` and the caps of fw-nrf's `cli_caps` (fw-nrf/src/lib.rs).
//
// Tests marked #[ignore] are divergences: they state ZephCore's reply and fail on the current code.
// Run them with: cargo test --offline -p embermesh nrf54 -- --ignored

mod nrf54_board {
    use super::*;

    fn nrf54_mock() -> Mock {
        // fw-nrf/src/lib.rs `cli_caps` for the nRF54L15 build: dfu and pwrmgt from chip::soc, the
        // rest from the repeater base.
        let mut m = Mock::repeater();
        m.caps = CliCaps {
            dfu: DfuSupport::None,
            pwrmgt: false,
            radio_led: false,
            hb_led: true,
            ..CliCaps::repeater()
        };
        m
    }

    #[test]
    fn dfu_ota_and_stop_ota_match_zephcore_nrf54() {
        // ZephCore helpers/CommonCLI.cpp:343-356 (start dfu, no bootloader: no reboot scheduled),
        // :358-388 (start ota: no OTA in this build, never reboots), :390-399 (stop ota).
        let mut m = nrf54_mock();
        let (r, fx) = run(&mut m, "start dfu", 0);
        assert_eq!(r, "Err: no DFU bootloader on this chip - flash over SWD");
        assert!(fx.reboot.is_none());
        let (r, fx) = run(&mut m, "start ota", 0);
        assert_eq!(r, "Err: no OTA in this build - flash over USB");
        assert!(fx.reboot.is_none());
        eq(&mut m, "stop ota", "Not supported");
        eq(&mut m, "dfu", "Unknown command");
    }

    #[test]
    fn board_and_power_source_text_nrf54() {
        // The shared CLI is the reference's shape; the nRF54L facts come from its source files.
        let spec = include_str!("../../../fw-nrf/src/boards/xiao_nrf54l15.rs");
        // ZephCore boards/nrf54l/xiao_nrf54l15/board.conf:5 CONFIG_ZEPHCORE_BOARD_NAME.
        assert!(spec.contains("manufacturer: \"XIAO nRF54L15\","));
        let soc = include_str!("../../../fw-nrf/src/chip/nrf54l/soc.rs");
        // ZephCore adapters/board/ZephyrBoard.cpp:628-637 isExternalPowered: false off the nRF52.
        assert!(soc.contains("pub fn external_power() -> Option<bool> {\n    Some(false)"));
        // ZephCore adapters/board/ZephyrBoard.cpp:479-520 rebootToBootloader: no GPREGRET off the
        // nRF52, so a plain reboot. The DFU and OTA constants say the same.
        assert!(soc.contains("pub const DFU: DfuSupport = DfuSupport::None;"));
        assert!(soc.contains("pub const OTA_REBOOT: bool = false;"));
        // `power` shows usb:n/a (ZephCore hasUsbPowerDetect() is false off the nRF52). The board
        // does not override usb_powered, so the trait default (None, printed n/a) applies.
        let board = include_str!("../../../fw-nrf/src/board.rs");
        assert!(!board.contains("fn usb_powered"));
    }

    #[test]
    fn fault_console_dfu_text_nrf54() {
        // ZephCore helpers/CommonCLI.cpp:356 (same text as the CLI reply, no reboot).
        let lib = include_str!("../../../fw-nrf/src/lib.rs");
        assert!(lib.contains("b\"Err: no DFU bootloader on this chip - flash over SWD\\r\\n> \""));
    }

    #[test]
    fn pwrmgt_is_unsupported_nrf54() {
        // ZephCore helpers/CommonCLI.cpp:1099-1123: on a non-nRF52 build pwrmgt.support is
        // unsupported, pwrmgt.source and pwrmgt.bootmv are the ERROR line. bootreason still answers.
        let mut m = nrf54_mock();
        eq(&mut m, "get pwrmgt.support", "> unsupported");
        eq(
            &mut m,
            "get pwrmgt.source",
            "ERROR: Power management not supported",
        );
        eq(
            &mut m,
            "get pwrmgt.bootmv",
            "ERROR: Power management not supported",
        );
    }
}

// ---- Replies sent back as commands ------------------------------------------------------------

/// The string literals of a Rust source: commands and golden replies of the tests above.
fn string_literals(src: &str) -> Vec<Str> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            // A char literal (`'x'`, `'\n'`), so a quote inside one starts no string.
            b'\'' if b.get(i + 2) == Some(&b'\'') => i += 3,
            b'\'' if b.get(i + 1) == Some(&b'\\') && b.get(i + 3) == Some(&b'\'') => i += 4,
            b'"' => {
                let mut s = Vec::new();
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' && i + 1 < b.len() {
                        i += 1;
                        match b[i] {
                            b'n' => s.push(b'\n'),
                            b'r' => s.push(b'\r'),
                            b't' => s.push(b'\t'),
                            b'0' => s.push(0),
                            b'x' => {
                                let h = src.get(i + 1..i + 3).unwrap_or("00");
                                s.push(u8::from_str_radix(h, 16).unwrap_or(0));
                                i += 2;
                            }
                            b'\n' => {
                                while i + 1 < b.len() && b[i + 1].is_ascii_whitespace() {
                                    i += 1;
                                }
                            }
                            c => s.push(c),
                        }
                    } else {
                        s.push(b[i]);
                    }
                    i += 1;
                }
                out.push(Str::from_utf8_lossy(&s).into_owned());
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// A fresh server-role mock built around `id` (deriving a key per mock would make the test
/// slow); `regions` names regions an admin defined, which deny flood, so they start a
/// `region list denied` reply.
fn reflect_mock(role: Role, id: LocalIdentity, regions: &[&str]) -> Mock {
    let mut m = Mock::with_id(role, id);
    if matches!(role, Role::Repeater | Role::RoomServer) {
        m.regions = Some(RegionState::new());
    }
    if role == Role::Repeater {
        m.neighbors = Some(std::vec![Neighbor {
            pub_key: [0xAB; 32],
            heard_timestamp: 1_715_770_000,
            snr: 20,
        }]);
    }
    m.sensors.push(("gain".to_string(), "2".to_string()));
    if let Some(st) = m.regions.as_mut() {
        for r in regions {
            assert!(st.map.put_region(r.as_bytes(), 0, 0).is_some(), "{r}");
        }
    }
    m
}

/// What a command can change on the mock.
fn mock_state(m: &Mock) -> Str {
    std::format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{:?}",
        m.prefs,
        m.calls,
        m.clock_sets,
        m.removed,
        m.sensors,
        m.staged.is_some(),
        m.offgrid_active,
        m.adc,
        m.regions,
    )
}

/// Whether `text`, run as a remote admin command on a fresh mock, changes anything. Takes and
/// hands back the key the mocks share.
fn runs_as_state_change(
    role: Role,
    id: LocalIdentity,
    regions: &[&str],
    text: &str,
) -> (bool, LocalIdentity) {
    let mut m = reflect_mock(role, id, regions);
    let before = mock_state(&m);
    let (_, fx) = run(&mut m, text, 1_715_770_400);
    let changed = !fx.is_none() || mock_state(&m) != before;
    (changed, m.id)
}

/// A CLI reply comes back to the server encrypted with the same secret as a command, so one
/// swapped hash byte turns it into a command. Every reply the server roles produce (every
/// command and golden reply in this file, run remotely on each role) is fed back through the
/// parser; any reply that would change state must be one the roles write to flash at once
/// (`reply_reads_as_command`). Apart from replies that start with a region name an admin chose,
/// `password now: <pw>` (also behind a request tag) is the only such reply.
#[test]
fn every_reply_that_would_run_as_a_state_change_is_flagged() {
    use crate::roles::server::reply_reads_as_command;

    let mut commands: std::collections::BTreeSet<Str> = string_literals(include_str!("tests.rs"))
        .into_iter()
        .collect();
    commands.extend(
        [
            "password abc",
            "password reboot",
            "ab|password x",
            "  password  spaced",
            "set name reboot",
            "get name",
            "region",
            "region list allowed",
            "region list denied",
            "sensor list",
            "neighbors",
            "clock",
        ]
        .map(ToString::to_string),
    );
    commands.remove("");
    let mut id = seed_id();
    let mut changing = std::collections::BTreeSet::new();
    for role in [Role::Repeater, Role::RoomServer, Role::Sensor] {
        let mut replies = std::collections::BTreeMap::new();
        for cmd in &commands {
            let mut m = reflect_mock(role, id, &[]);
            let (reply, _) = run(&mut m, cmd, 1_715_770_400);
            id = m.id;
            if !reply.is_empty() {
                replies.entry(reply).or_insert(cmd);
            }
        }
        // Every reply produced, then the literals themselves (the golden replies among them):
        // whatever runs as a state change must be flagged.
        for (text, cmd) in replies.iter().map(|(r, c)| (r, Some(*c))).chain(
            commands
                .iter()
                .filter(|c| !replies.contains_key(*c))
                .map(|c| (c, None)),
        ) {
            let (changed, back) = runs_as_state_change(role, id, &[], text);
            id = back;
            if !changed {
                continue;
            }
            assert!(
                reply_reads_as_command(text.as_bytes()),
                "{role:?}: {text:?} (the reply to {cmd:?}) runs as a state change"
            );
            if cmd.is_some() {
                changing.insert(text.clone());
            }
        }
    }
    assert!(!changing.is_empty(), "the password reply is in the corpus");

    // While a `region load` runs, every line goes to the load first: a reply that would add a
    // row (or commit the load) must be marked as a command too. A line that only ends the load
    // and runs as a command is covered above.
    let region_data = |m: &Mock| {
        std::format!("{:?}", m.regions)
            .replace("active: true", "")
            .replace("active: false", "")
    };
    for role in [Role::Repeater, Role::RoomServer] {
        let mut replies = std::collections::BTreeSet::new();
        for cmd in &commands {
            let mut m = reflect_mock(role, id, &["west"]);
            let (reply, _) = run(&mut m, cmd, 1_715_770_400);
            id = m.id;
            replies.insert(reply);
        }
        replies.insert(Str::new());
        for text in replies.iter().filter(|r| !r.is_empty()) {
            let mut m = reflect_mock(role, id, &["west"]);
            let _ = run(&mut m, "region load", 0);
            let before = region_data(&m);
            let _ = run(&mut m, text, 1_715_770_400);
            let row = region_data(&m) != before;
            id = m.id;
            assert!(
                !row || reply_reads_as_command(text.as_bytes())
                    || crate::roles::server::replay::reads_as_region_row(text.as_bytes()),
                "{role:?}: {text:?} becomes region data during a load"
            );
        }
    }
    for r in &changing {
        let line = r.trim_start_matches(' ');
        let line = if line.len() > 4 && line.as_bytes()[2] == b'|' {
            &line[3..]
        } else {
            line
        };
        assert!(
            line.starts_with("password now: "),
            "a reply other than `password now:` runs as a state change: {r:?}"
        );
    }

    // Region names are the admin's: a `region list` reply can start with one that reads as a
    // command. Those replies are flagged too.
    for role in [Role::Repeater, Role::RoomServer] {
        for name in ["reboot", "advert", "poweroff", "clkreboot", "gps", "setx"] {
            let mut m = reflect_mock(role, id, &[name]);
            let (reply, _) = run(&mut m, "region list denied", 1_715_770_400);
            id = m.id;
            assert!(reply.starts_with(name), "{reply:?}");
            let (changed, back) = runs_as_state_change(role, id, &[name], &reply);
            id = back;
            assert!(
                !changed || reply_reads_as_command(reply.as_bytes()),
                "{reply:?}"
            );
        }
    }
}

// ---- Flood resend and spam filter ----------------------------------------------------------

#[test]
fn flood_retry_get_set_and_errors() {
    use crate::ext::flood_retry::FloodRetryStats;
    let mut m = Mock::repeater();
    eq(&mut m, "get flood.retry", "> off");
    eq(&mut m, "get flood.retry.wait", "> auto");
    // No counters from the host: an unknown key, never the `flood.retry` value.
    eq(&mut m, "get flood.retry.stats", "??: flood.retry.stats");
    m.retry_stats = Some(FloodRetryStats {
        tracked: 5,
        echoed: 3,
        resent: 2,
        rescued: 1,
        skipped: 4,
    });
    eq(
        &mut m,
        "get flood.retry.stats",
        "> tracked=5 echoed=3 resent=2 rescued=1 skipped=4",
    );
    for (arg, want, v) in [
        ("2", "> 2", 2),
        ("3", "> 3", 3),
        ("off", "> off", 0),
        ("1", "> 1", 1),
        ("0", "> off", 0),
        ("default", "> off", 0),
    ] {
        let (r, fx) = run(&mut m, &std::format!("set flood.retry {arg}"), 0);
        assert_eq!(r, "OK", "{arg}");
        assert!(saved(&fx));
        assert_eq!(m.prefs.flood_retry, v);
        eq(&mut m, "get flood.retry", want);
    }
    for bad in ["4", "-1", "x", "", "1 2", "offx"] {
        let (r, fx) = run(&mut m, &std::format!("set flood.retry {bad}"), 0);
        assert_eq!(r, "Error: range 0-3, off, or default", "{bad}");
        assert!(!saved(&fx));
    }
    // `flood.retry.wait` is matched before `flood.retry`.
    for (arg, want, v) in [
        ("500", "> 500", 500),
        ("30000", "> 30000", 30_000),
        ("auto", "> auto", 0),
        ("1200", "> 1200", 1200),
        ("default", "> auto", 0),
    ] {
        eq(&mut m, &std::format!("set flood.retry.wait {arg}"), "OK");
        assert_eq!(m.prefs.flood_retry_wait, v);
        eq(&mut m, "get flood.retry.wait", want);
    }
    for bad in ["499", "30001", "0", "-5", "x", "off"] {
        eq(
            &mut m,
            &std::format!("set flood.retry.wait {bad}"),
            "Error: range 500-30000, auto, or default",
        );
    }
    assert_eq!(m.prefs.flood_retry, 0, "the wait never touches the count");
    // The stats key has no setter.
    eq(
        &mut m,
        "set flood.retry.stats 1",
        "unknown config: flood.retry.stats 1",
    );
}

#[test]
fn flood_spam_filter_get_set_and_errors() {
    use crate::roles::repeater::flood_filter::FloodDropStats;
    let mut m = Mock::repeater();
    eq(&mut m, "get flood.advert.gap", "> off");
    eq(&mut m, "get flood.rate", "> off");
    eq(&mut m, "get flood.drop.stats", "??: flood.drop.stats");
    m.drop_stats = Some(FloodDropStats {
        hops: 1,
        loops: 2,
        advert: 3,
        rate: 4,
    });
    eq(
        &mut m,
        "get flood.drop.stats",
        "> hops=1 loop=2 advert=3 rate=4",
    );
    eq(&mut m, "set flood.advert.gap 10", "OK");
    assert_eq!(m.prefs.flood_advert_gap, 10);
    eq(&mut m, "get flood.advert.gap", "> 10");
    eq(&mut m, "set flood.advert.gap 1440", "OK");
    eq(&mut m, "get flood.advert.gap", "> 1440");
    eq(&mut m, "set flood.advert.gap off", "OK");
    eq(&mut m, "get flood.advert.gap", "> off");
    eq(&mut m, "set flood.advert.gap 5", "OK");
    eq(&mut m, "set flood.advert.gap default", "OK");
    eq(&mut m, "get flood.advert.gap", "> off");
    for bad in ["1441", "-1", "x"] {
        eq(
            &mut m,
            &std::format!("set flood.advert.gap {bad}"),
            "Error: range 0-1440, off, or default",
        );
    }
    eq(&mut m, "set flood.rate 3", "OK");
    assert_eq!(m.prefs.flood_rate, 3);
    eq(&mut m, "get flood.rate", "> 3");
    eq(&mut m, "set flood.rate 255", "OK");
    eq(&mut m, "get flood.rate", "> 255");
    eq(&mut m, "set flood.rate off", "OK");
    eq(&mut m, "get flood.rate", "> off");
    eq(&mut m, "set flood.rate 0", "OK");
    eq(&mut m, "set flood.rate default", "OK");
    for bad in ["256", "-1", "x"] {
        eq(
            &mut m,
            &std::format!("set flood.rate {bad}"),
            "Error: range 0-255, off, or default",
        );
    }
    // The older keys are unchanged.
    eq(&mut m, "get flood.max", "> 64");
    let want = std::format!("> {}", m.prefs.flood_advert_interval);
    eq(&mut m, "get flood.advert.interval", &want);
}

#[test]
fn twin_guard_is_a_repeater_key() {
    // Only the repeater forwards, so only it has the key (the repeater's own tests cover it).
    let mut m = Mock::companion();
    eq(&mut m, "get twin.guard", "??: twin.guard");
    let (r, fx) = run(&mut m, "set twin.guard off", 0);
    assert!(!r.starts_with("OK"), "{r}");
    assert!(!saved(&fx));
    assert_eq!(m.prefs.twin_guard, 1);
}

#[test]
fn flood_keys_on_a_companion() {
    let mut m = Mock::companion();
    eq(&mut m, "get flood.retry", "> 1");
    eq(&mut m, "set flood.retry off", "OK");
    eq(&mut m, "get flood.retry", "> off");
    eq(&mut m, "set flood.retry default", "OK");
    eq(&mut m, "get flood.retry", "> 1");
    eq(&mut m, "set flood.retry.wait 2000", "OK");
    eq(&mut m, "get flood.retry.wait", "> 2000");
    for cmd in ["set flood.advert.gap 10", "set flood.rate 3"] {
        let (r, fx) = run(&mut m, cmd, 0);
        assert_eq!(r, "Error: not supported on companion", "{cmd}");
        assert!(!saved(&fx));
    }
    assert_eq!((m.prefs.flood_advert_gap, m.prefs.flood_rate), (0, 0));
    eq(
        &mut m,
        "get flood.advert.gap",
        "Error: not supported on companion",
    );
    eq(
        &mut m,
        "get flood.rate",
        "Error: not supported on companion",
    );
    eq(&mut m, "get flood.drop.stats", "??: flood.drop.stats");
}

#[test]
fn flood_spam_rules_are_repeater_only() {
    for (mut m, name) in [
        (Mock::room(), "room_server"),
        (Mock::new(Role::Sensor), "sensor"),
    ] {
        let want = std::format!("Error: not supported on {name}");
        for cmd in [
            "get flood.advert.gap",
            "get flood.rate",
            "set flood.advert.gap 10",
            "set flood.rate 3",
            "set flood.rate x",
        ] {
            let (r, fx) = run(&mut m, cmd, 0);
            assert_eq!(r, want, "{name} `{cmd}`");
            assert!(!saved(&fx));
        }
        assert_eq!((m.prefs.flood_advert_gap, m.prefs.flood_rate), (0, 0));
        // The resend works in every role.
        eq(&mut m, "set flood.retry 2", "OK");
        eq(&mut m, "get flood.retry", "> 2");
    }
}

// --- The OTA replies of the uplink images (no hotspot) -------------------------------------

/// Every `start ota` / `stop ota` outcome the ESP32-S3 images can produce, with the worst-case
/// payloads (longest IPv4 text, widest error code, key and warning together).
fn worst_case_ota_replies() -> Vec<OtaReply> {
    let mut v = Vec::new();
    for addr in [[255, 255, 255, 255], [0, 0, 0, 0], [192, 168, 100, 1]] {
        for (key, unsigned) in [
            (None, false),
            (None, true),
            (Some(OtaApKey(*b"ABCDEFGHJKMNPQRS")), false),
            (Some(OtaApKey(*b"ABCDEFGHJKMNPQRS")), true),
        ] {
            for reboot in [false, true] {
                v.push(OtaReply::Start(OtaStart::WifiStarted {
                    addr,
                    reboot,
                    wpa2_key: key.clone(),
                    unsigned,
                }));
            }
        }
    }
    for e in [i32::MIN, i32::MAX, -115, -5, -1, 0] {
        v.push(OtaReply::Start(OtaStart::WifiError(e)));
    }
    v.extend([
        OtaReply::Start(OtaStart::WifiAlready),
        OtaReply::Start(OtaStart::WifiStationOff),
        OtaReply::Start(OtaStart::WifiNoAddress),
        OtaReply::Start(OtaStart::Unavailable),
        OtaReply::Stop(OtaStop::WifiStopped { reboot: false }),
        OtaReply::Stop(OtaStop::WifiStopped { reboot: true }),
        OtaReply::Stop(OtaStop::NotActive),
        OtaReply::Stop(OtaStop::NotSupported),
    ]);
    v
}

#[test]
fn ota_replies_are_under_160_bytes_untruncated() {
    use core::fmt::Write as _;
    for r in worst_case_ota_replies() {
        let mut full = Str::new();
        write!(full, "{r}").unwrap();
        assert!(full.len() < 160, "{} bytes: {full}", full.len());
    }
}

// The handheld rule (`handheld-cli`, a companion-only image) refuses remote `start ota` in every
// role; `the_handheld_refuses_remote_update_commands_in_every_role` covers that build.
#[cfg(not(feature = "handheld-cli"))]
#[test]
fn ota_replies_survive_the_remote_path_with_a_request_tag() {
    use core::fmt::Write as _;
    for mk in [Mock::repeater as fn() -> Mock, Mock::room] {
        for r in worst_case_ota_replies() {
            let mut full = Str::new();
            write!(full, "{r}").unwrap();
            for (cmd, ts) in [
                ("start ota", 0u32),
                ("start ota", 1_715_770_400),
                ("ab|start ota", 1_715_770_400),
            ] {
                let (start, stop) = match &r {
                    OtaReply::Start(s) => (Some(s.clone()), OtaStop::NotSupported),
                    OtaReply::Stop(s) => (None, s.clone()),
                };
                let is_start = start.is_some();
                let mut m = mk();
                m.caps.dfu = DfuSupport::Esp32S3;
                m.ota = start;
                m.ota_stop = stop;
                let cmd = if !is_start {
                    cmd.replace("start", "stop")
                } else {
                    cmd.to_string()
                };
                let (got, _) = run(&mut m, &cmd, ts);
                let want = if cmd.starts_with("ab|") {
                    std::format!("ab|{full}")
                } else {
                    full.clone()
                };
                assert_eq!(got, want, "`{cmd}` ts={ts}");
                assert!(got.len() < 160, "{} bytes: {got}", got.len());
            }
        }
    }
}

/// The station path never reboots into a hotspot/OTA boot mode: whichever station outcome the
/// board reports, an uplink image (no hotspot) schedules no reboot.
#[test]
fn uplink_station_outcomes_never_reboot() {
    for mk in [Mock::repeater as fn() -> Mock, Mock::room] {
        for (ota, want) in [
            (
                OtaStart::WifiStarted {
                    addr: [10, 0, 0, 2],
                    reboot: false,
                    wpa2_key: None,
                    unsigned: false,
                },
                "Started: http://10.0.0.2/update",
            ),
            (
                OtaStart::WifiStarted {
                    addr: [255, 255, 255, 255],
                    reboot: false,
                    wpa2_key: None,
                    unsigned: false,
                },
                "Started: http://255.255.255.255/update",
            ),
            (OtaStart::WifiAlready, "OTA already active"),
        ] {
            for ts in [0, 1_715_770_400] {
                // The handheld rule refuses the remote form (its own test covers that).
                if cfg!(feature = "handheld-cli") && ts != 0 {
                    continue;
                }
                let mut m = mk();
                m.caps.dfu = DfuSupport::Esp32S3;
                m.ota = Some(ota.clone());
                let (r, fx) = run(&mut m, "start ota", ts);
                assert_eq!(r, want);
                assert_eq!(fx.reboot, None);
            }
        }
        for ota in [
            OtaStart::WifiStationOff,
            OtaStart::WifiNoAddress,
            OtaStart::WifiError(-5),
        ] {
            let mut m = mk();
            m.caps.dfu = DfuSupport::Esp32S3;
            m.ota = Some(ota);
            let (r, fx) = run(&mut m, "start ota", 0);
            assert!(r.starts_with("Error starting OTA: "), "{r}");
            assert!(!r.starts_with("Started"), "{r}");
            assert_eq!(fx.reboot, None);
        }
        let mut m = mk();
        m.caps.dfu = DfuSupport::Esp32S3;
        m.ota_stop = OtaStop::WifiStopped { reboot: false };
        let (r, fx) = run(&mut m, "stop ota", 0);
        assert_eq!((r.as_str(), fx.reboot), ("OTA stopped", None));
    }
}

/// `ota.ap` is an unknown key on every no-hotspot configuration, local and remote, in every
/// role, whatever the stored pref; and `ota.ap` does not leak into `get`/`set` of other keys.
#[test]
fn ota_ap_is_unknown_without_the_hotspot_everywhere() {
    for role in [
        Role::Repeater,
        Role::RoomServer,
        Role::Companion,
        Role::Sensor,
    ] {
        for dfu in [
            DfuSupport::Esp32S3,
            DfuSupport::EspOther,
            DfuSupport::Nrf52,
            DfuSupport::None,
        ] {
            for ts in [0, 1_715_770_400] {
                let mut m = Mock::new(role);
                m.caps.dfu = dfu;
                m.caps.ota_hotspot = false;
                m.prefs.ota_ap = 1;
                for cmd in [
                    "get ota.ap",
                    "set ota.ap open",
                    "set ota.ap password",
                    "set ota.ap",
                    "set ota.ap  ",
                ] {
                    let (r, fx) = run(&mut m, cmd, ts);
                    assert!(
                        r.starts_with("??: ota.ap")
                            || r.starts_with("unknown config: ota.ap")
                            || r == "Unknown command",
                        "{role:?} {dfu:?} ts={ts} `{cmd}` -> {r}"
                    );
                    assert!(fx.save.is_empty(), "{cmd}");
                }
                assert_eq!(m.prefs.ota_ap, 1);
            }
        }
    }
}

/// With the hotspot flag set on a role that must not have it (hotspot on a companion/sensor,
/// or on a non-ESP32-S3 target) `ota.ap` stays unknown.
#[test]
fn ota_ap_needs_hotspot_role_and_esp32s3() {
    for (role, dfu) in [
        (Role::Companion, DfuSupport::Esp32S3),
        (Role::Sensor, DfuSupport::Esp32S3),
        (Role::Repeater, DfuSupport::Nrf52),
        (Role::RoomServer, DfuSupport::EspOther),
    ] {
        let mut m = Mock::new(role);
        m.caps.dfu = dfu;
        m.caps.ota_hotspot = true;
        eq(&mut m, "get ota.ap", "??: ota.ap");
        eq(
            &mut m,
            "set ota.ap password",
            "unknown config: ota.ap password",
        );
    }
}

/// Hotspot images: `ota.ap` works as before, remote too, and `start ota` then reboots.
#[test]
fn hotspot_image_keeps_ota_ap_and_reboot() {
    for mk in [Mock::repeater as fn() -> Mock, Mock::room] {
        let mut m = mk();
        m.caps.dfu = DfuSupport::Esp32S3;
        m.caps.ota_hotspot = true;
        eq_remote(&mut m, "get ota.ap", "> open");
        m.ota = Some(OtaStart::WifiStarted {
            addr: [192, 168, 100, 1],
            reboot: true,
            wpa2_key: None,
            unsigned: false,
        });
        let (r, fx) = run(&mut m, "start ota", 0);
        assert_eq!(r, "Started: http://192.168.100.1/update");
        assert_eq!(fx.reboot, Some(RebootKind::WifiOta));
    }
}

// ---- MeshCore 1.19 companion and GPS commands -----------------------------------------------------

fn gps_mock(role: Role) -> Mock {
    let mut m = Mock::new(role);
    m.gps_detected = true;
    m.sensors = std::vec![("gps".to_string(), "0".to_string())];
    m
}

#[test]
fn gps_once_replies_by_state() {
    let mut m = gps_mock(Role::Companion);
    m.gps_once_ok = true;
    eq(&mut m, "gps once", "OK - turning on and acquiring");
    eq(&mut m, "gps once -s", "OK - turning on and acquiring");
    assert_eq!(m.gps_once, 2);
    // On and acquiring: already on. Periodic and asleep between windows: wake it.
    m.gps_on = true;
    m.gps = Some(GpsInfo {
        state: GpsState::Acquiring,
        satellites: 0,
        last_fix_age_s: u32::MAX,
        next_search_s: 0,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: None,
    });
    m.prefs.set_gps_period(0);
    eq(&mut m, "gps once", "OK - gps already on");
    m.prefs.set_gps_period(300);
    eq(&mut m, "gps once", "OK - gps already on");
    m.gps.as_mut().unwrap().state = GpsState::Standby;
    eq(&mut m, "gps once", "OK - waking gps");
    m.prefs.set_gps_period(0);
    eq(&mut m, "gps once", "OK - gps already on");
    // No provider, then a GPS that cannot do it.
    m.gps_once_ok = false;
    eq(&mut m, "gps once", "Error, gps once not supported");
    m.gps_detected = false;
    eq(&mut m, "gps once", "Error, gps provider not found");
}

#[test]
fn gps_firstfix_reads_and_sets_the_window() {
    let mut m = gps_mock(Role::Companion);
    // The pref -1 is the build default, 300 s.
    eq(&mut m, "gps firstfix", "> 300");
    let (r, fx) = run(&mut m, "gps firstfix 90", 0);
    assert_eq!(r, "OK");
    assert!(saved(&fx));
    assert_eq!((m.prefs.gps_first_fix, m.gps_first_fix), (90, Some(90)));
    eq(&mut m, "gps firstfix", "> 90");
    eq(&mut m, "gps firstfix 5m", "OK");
    eq(&mut m, "gps firstfix", "> 300");
    eq(&mut m, "gps firstfix 0", "OK");
    eq(&mut m, "gps firstfix", "> 0 (no limit)");
    eq(&mut m, "gps firstfix 1d", "OK");
    assert_eq!(m.prefs.gps_first_fix, 86_400);
    for bad in [
        "gps firstfix 86401",
        "gps firstfix 2d",
        "gps firstfix x",
        "gps firstfix -1",
    ] {
        eq(&mut m, bad, "Error, invalid first fix timeout");
    }
    assert_eq!(m.prefs.gps_first_fix, 86_400);
    m.gps_detected = false;
    eq(&mut m, "gps firstfix", "Error, gps provider not found");
    eq(&mut m, "gps firstfix 10", "Error, gps provider not found");
}

#[test]
fn gps_fix_stats_text() {
    let mut m = gps_mock(Role::Companion);
    eq(&mut m, "gps fix_stats", "> ttf:-/- ok:0 miss:0");
    m.gps_stats = GpsFixStats {
        last_ttff_ms: 44_400,
        max_ttff_ms: 150_000,
        consecutive_fixes: 3,
        consecutive_misses: 0,
    };
    // Rounded to the second, one unit rounded down.
    eq(&mut m, "gps fix_stats", "> ttf:44s/2m ok:3 miss:0");
    m.gps_stats = GpsFixStats {
        last_ttff_ms: 3_599_600,
        max_ttff_ms: 7_300_000,
        consecutive_fixes: 0,
        consecutive_misses: 12,
    };
    eq(&mut m, "gps fix_stats", "> ttf:1h/2h ok:0 miss:12");
    m.gps_detected = false;
    eq(&mut m, "gps fix_stats", "Error, gps provider not found");
}

#[test]
fn gps_sync_is_ok_with_the_gps_off() {
    let mut m = gps_mock(Role::Companion);
    eq(&mut m, "gps sync", "OK");
    assert_eq!(m.gps_fresh, 0);
    m.gps_on = true;
    eq(&mut m, "gps sync", "OK");
    assert_eq!(m.gps_fresh, 1);
    m.gps_detected = false;
    eq(&mut m, "gps sync", "Error, gps provider not found");
}

#[test]
fn gps_period_is_its_own_pref() {
    let mut m = gps_mock(Role::Companion);
    eq(&mut m, "gps period 3s", "OK");
    // Kept as given; the receiver runs on the clamped interval.
    assert_eq!((m.prefs.gps_period, m.prefs.gps_interval), (3, 10));
    eq(&mut m, "gps period", "> 3");
    eq(&mut m, "gps period 1h", "OK");
    assert_eq!(m.prefs.gps_interval, 3600);
    // `gps duty` sets the same interval and the period follows it.
    eq(&mut m, "set gps duty 120", "OK - gps duty=120 s");
    eq(&mut m, "gps period", "> 120");
    eq(&mut m, "gps period 0", "OK");
    eq(&mut m, "gps period", "> 0 (continuous)");
    assert_eq!(m.prefs.gps_interval, 0);
}

#[test]
fn companion_ble_name() {
    let mut m = Mock::companion();
    set_cstr(&mut m.prefs.node_name, "Alice");
    eq(&mut m, "get ble.name", "> MeshCore-Alice");
    let (r, fx) = run(&mut m, "set ble.name My Radio", 0);
    assert_eq!(r, "> BLE name is now My Radio (reboot to apply)");
    assert!(saved(&fx));
    eq(&mut m, "get ble.name", "> My Radio");
    eq(
        &mut m,
        "set ble.name",
        "> BLE name reset to MeshCore-Alice (reboot to apply)",
    );
    assert_eq!(m.prefs.ble_name[0], 0);
    eq(&mut m, "get ble.name", "> MeshCore-Alice");
    for bad in [
        "set ble.name a:b",
        "set ble.name [x]",
        "set ble.name a,b",
        "set ble.name a?",
        "set ble.name a*",
        "set ble.name a\\b",
    ] {
        eq(&mut m, bad, "Error, bad chars");
    }
    assert_eq!(m.prefs.ble_name[0], 0);
    // 31 characters fit, the rest is cut.
    let long = "n".repeat(40);
    let (r, _) = run(&mut m, &std::format!("set ble.name {long}"), 0);
    assert_eq!(
        r,
        std::format!("> BLE name is now {} (reboot to apply)", "n".repeat(31))
    );
    // Servers have no Bluetooth.
    let mut r = Mock::repeater();
    assert_eq!(say(&mut r, "get ble.name"), "??: ble.name");
}

#[test]
fn companion_tz_offset_follows_1_19() {
    let mut m = Mock::companion();
    eq(&mut m, "get tz.offset", "> 0.0");
    // Any float in range is accepted with a bare OK, quarter hour or not.
    for (set, get) in [
        ("5.3", "> 5.3"),
        ("5.75", "> 5.75"),
        ("-3.5", "> -3.5"),
        ("2", "> 2.0"),
        ("-12", "> -12.0"),
        ("14", "> 14.0"),
        ("-5.25", "> -5.25"),
        ("0.25", "> 0.25"),
        ("5.5", "> 5.5"),
    ] {
        let (r, fx) = run(&mut m, &std::format!("set tz.offset {set}"), 0);
        assert_eq!(r, "OK", "{set}");
        assert!(saved(&fx));
        eq(&mut m, "get tz.offset", get);
    }
    for bad in ["14.5", "-12.5", "15", "-13", "1e30", "-1e30"] {
        eq(
            &mut m,
            &std::format!("set tz.offset {bad}"),
            "Error, must be from -12 to +14",
        );
    }
    eq(&mut m, "get tz.offset", "> 5.5");
    // Text that is no number reads as 0, as `atof` does.
    eq(&mut m, "set tz.offset x", "OK");
    eq(&mut m, "get tz.offset", "> 0.0");
    // The clock uses the nearest quarter hour of what was set.
    eq(&mut m, "set tz.offset 5.3", "OK");
    assert_eq!(crate::prefs::tz_offset_minutes(m.prefs.tz_offset), 315);
    // This port's `default` stays.
    eq(&mut m, "set tz.offset default", "OK");
    eq(&mut m, "get tz.offset", "> 0.0");
}

#[test]
fn companion_buzzer_follows_1_19() {
    let mut m = Mock::companion();
    m.caps.buzzer = true;
    eq(&mut m, "get buzzer", "> on");
    let (r, fx) = run(&mut m, "set buzzer off", 0);
    assert_eq!(r, "OK");
    assert!(saved(&fx));
    eq(&mut m, "get buzzer", "> off");
    assert_eq!(m.prefs.buzzer_quiet, 1);
    eq(&mut m, "set buzzer on", "OK");
    eq(&mut m, "get buzzer", "> on");
    assert_eq!(m.prefs.buzzer_quiet, 0);
    for bad in [
        "set buzzer onx",
        "set buzzer offf",
        "set buzzer ON",
        "set buzzer loud",
    ] {
        eq(&mut m, bad, "Error: state must be on or off");
    }
    eq(&mut m, "get buzzer", "> on");
    // The four-mode extras still work; only sound counts as on.
    m.vibrate = true;
    eq(&mut m, "set buzzer vibrate", "OK");
    eq(&mut m, "get buzzer", "> off");
    eq(&mut m, "get buzzer mode", "> 2 (vibrate)");
    eq(&mut m, "set buzzer sound", "OK");
    eq(&mut m, "get buzzer", "> on");
    eq(&mut m, "get buzzer mode", "> 3 (sound)");
    // A board without a buzzer has neither command.
    let mut n = Mock::companion();
    assert_eq!(say(&mut n, "get buzzer"), "??: buzzer");
}

#[test]
fn companion_adc_multiplier_follows_1_19() {
    let mut m = Mock::companion();
    eq(&mut m, "get adc.multiplier", "Error: unsupported");
    eq(&mut m, "set adc.multiplier 2", "Error: unsupported");
    assert_eq!(m.prefs.adc_multiplier, 0.0);
    for bad in ["-0.5", "10.5", "100", "1500"] {
        eq(
            &mut m,
            &std::format!("set adc.multiplier {bad}"),
            "Error, must be from 0 to 10",
        );
    }
    m.adc_ok = true;
    let (r, fx) = run(&mut m, "set adc.multiplier 2.5", 0);
    assert_eq!(r, "OK - multiplier set to 2.500");
    assert!(saved(&fx));
    assert_eq!(m.prefs.adc_multiplier, 2.5);
    eq(&mut m, "get adc.multiplier", "> 2.500");
    eq(
        &mut m,
        "set adc.multiplier 10",
        "OK - multiplier set to 10.000",
    );
    eq(
        &mut m,
        "set adc.multiplier 0",
        "OK - using default board multiplier",
    );
    assert_eq!(m.prefs.adc_multiplier, 0.0);
}

#[test]
fn sensor_io_reads_and_writes_whole_words_only() {
    let mut m = Mock::new(Role::Sensor);
    m.gpio = 0x1f;
    eq(&mut m, "io", "1f");
    assert!(m.gpio_writes.is_empty());
    eq(&mut m, "io 5", "5");
    eq(&mut m, "io 0xA0", "a0");
    eq(&mut m, "io r a0", "0");
    eq(&mut m, "io s 81", "81");
    eq(&mut m, "io t 3", "82");
    eq(&mut m, "io r 0", "82");
    assert_eq!(m.gpio_writes, [5, 0xa0, 0, 0x81, 0x82, 0x82]);
    // A whole 32-bit word; more digits saturate, as `strtoul` does.
    eq(&mut m, "io ffffffff", "ffffffff");
    eq(&mut m, "io 123456789", "ffffffff");
    eq(&mut m, "io r 0xf0", "ffffff0f");
    m.gpio_writes.truncate(6);
    // Unreadable hex is refused and writes nothing.
    for bad in ["io zz", "io ", "io r", "io s zz", "io t", "io x"] {
        eq(&mut m, bad, "Err - bad params");
    }
    assert_eq!(m.gpio_writes.len(), 6);
    // Not the whole word: the common CLI answers.
    eq(&mut m, "iox", "Unknown command");
    eq(&mut m, "io5", "Unknown command");
    assert_eq!(m.gpio_writes.len(), 6);
}

#[test]
fn remote_companion_reaches_the_1_19_commands() {
    let mut m = Mock::companion();
    m.caps.buzzer = true;
    set_cstr(&mut m.prefs.node_name, "Bob");
    eq_remote(&mut m, "get ble.name", "> MeshCore-Bob");
    eq_remote(
        &mut m,
        "set ble.name Zed",
        "> BLE name is now Zed (reboot to apply)",
    );
    eq_remote(&mut m, "get buzzer", "> on");
    eq_remote(&mut m, "set buzzer off", "OK");
    eq_remote(&mut m, "get adc.multiplier", "Error: unsupported");
    eq_remote(&mut m, "set adc.multiplier 2", "Error: unsupported");
    eq_remote(&mut m, "get tz.offset", "> 0.0");
    eq_remote(&mut m, "set tz.offset 5.3", "OK");
    m.gps_detected = true;
    m.sensors = std::vec![("gps".to_string(), "0".to_string())];
    m.gps_once_ok = true;
    eq_remote(&mut m, "gps", "> off, periodic (300s)");
    eq_remote(&mut m, "gps once", "OK - turning on and acquiring");
    eq_remote(&mut m, "gps sync", "OK");
    eq_remote(&mut m, "gps firstfix", "> 300");
    eq_remote(&mut m, "gps firstfix 60", "OK");
    eq_remote(&mut m, "gps fix_stats", "> ttf:-/- ok:0 miss:0");
    eq_remote(&mut m, "gps period 10m", "OK");
    eq_remote(&mut m, "gps off", "OK");
    // Still not reachable remotely: other commands.
    eq_remote(&mut m, "gps setloc", "Unknown command");
    eq_remote(&mut m, "set gps duty 100", "Unknown command");
}

#[test]
fn remote_companion_reaches_only_the_upstream_buzzer_and_adc_forms() {
    let mut m = Mock::companion();
    m.caps.buzzer = true;
    m.vibrate = true;
    m.adc_ok = true;
    // The buzzer: `on` and `off` only; this port's modes get upstream's error and change
    // nothing.
    eq_remote(&mut m, "set buzzer off", "OK");
    for c in [
        "set buzzer vibrate",
        "set buzzer sound",
        "set buzzer 1",
        "set buzzer default",
        "set buzzer onx",
    ] {
        eq_remote(&mut m, c, "Error: state must be on or off");
        assert_eq!(m.prefs.buzzer_quiet, 1, "{c}");
    }
    eq(&mut m, "set buzzer vibrate", "OK"); // locally they stay
    // A board without a buzzer has no `set buzzer` at all, as upstream.
    let mut n = Mock::companion();
    eq_remote(&mut n, "set buzzer vibrate", "Unknown command");
    // The ADC multiplier: a number, not this port's calibration forms.
    eq_remote(
        &mut m,
        "set adc.multiplier 2.5",
        "OK - multiplier set to 2.500",
    );
    for c in ["set adc.multiplier target 4.1", "set adc.multiplier full"] {
        eq_remote(&mut m, c, "Unknown command");
        assert_eq!(m.prefs.adc_multiplier, 2.5, "{c}");
    }
}

/// The handheld's hotspot `start ota` reply, with its one-session key.
fn hotspot_started() -> OtaStart {
    OtaStart::WifiStarted {
        addr: [192, 168, 100, 1],
        reboot: false,
        wpa2_key: Some(OtaApKey(*b"ABCDEFGHJKMNPQRS")),
        unsigned: false,
    }
}

/// A mesh contact (even one with remote-CLI permission) never reaches the board's `start ota` or
/// `stop ota` on a companion: it is outside upstream's remote companion set, so no hotspot opens
/// and no key goes out on the air.
#[test]
fn a_remote_contact_never_starts_or_stops_ota_on_a_companion() {
    for cmd in ["start ota", "ab|start ota", "stop ota", "ab|stop ota"] {
        let mut m = Mock::companion();
        m.caps.dfu = DfuSupport::Esp32S3;
        m.ota = Some(hotspot_started());
        m.ota_stop = OtaStop::WifiStopped { reboot: false };
        let r = remote(&mut m, cmd);
        assert!(r.ends_with("Unknown command"), "`{cmd}`: {r}");
        assert!(
            !r.contains("Started") && !r.contains("ABCDEF"),
            "`{cmd}`: {r}"
        );
        assert_eq!(m.ota_calls, 0, "`{cmd}`");
    }
}

/// The handheld build refuses remote `start ota` and `stop ota` itself too (not only through the
/// companion's remote set), in every role, and the board is never asked.
#[cfg(feature = "handheld-cli")]
#[test]
fn the_handheld_refuses_remote_update_commands_in_every_role() {
    for mk in [Mock::companion as fn() -> Mock, Mock::repeater, Mock::room] {
        for cmd in ["start ota", "stop ota"] {
            let mut m = mk();
            m.caps.dfu = DfuSupport::Esp32S3;
            m.ota = Some(hotspot_started());
            m.ota_stop = OtaStop::WifiStopped { reboot: false };
            let r = remote(&mut m, cmd);
            assert!(
                !r.contains("Started") && !r.contains("ABCDEF"),
                "`{cmd}`: {r}"
            );
            assert!(!r.contains("OTA stopped"), "`{cmd}`: {r}");
            assert_eq!(m.ota_calls, 0, "`{cmd}`");
        }
    }
}

/// The handheld: a local `start ota` still works, and its reply with the key is marked secret;
/// replies without a key are not.
#[cfg(feature = "handheld-cli")]
#[test]
fn the_handheld_marks_the_key_reply_secret() {
    let mut m = Mock::companion();
    m.caps.dfu = DfuSupport::Esp32S3;
    m.ota = Some(hotspot_started());
    let (r, fx) = run(&mut m, "start ota", 0);
    assert_eq!(
        r,
        "Started: http://192.168.100.1/update (WPA2 key ABCDEFGHJKMNPQRS)"
    );
    assert_eq!(fx.reboot, None);
    assert!(m.secret);
    assert_eq!(m.ota_calls, 1);
    for ota in [OtaStart::WifiAlready, OtaStart::WifiError(-5)] {
        let mut m = Mock::companion();
        m.caps.dfu = DfuSupport::Esp32S3;
        m.ota = Some(ota.clone());
        let _ = run(&mut m, "start ota", 0);
        assert!(!m.secret, "{ota:?}");
    }
    let mut m = Mock::companion();
    m.ota_stop = OtaStop::WifiStopped { reboot: false };
    eq(&mut m, "stop ota", "OTA stopped");
    assert!(!m.secret);
}

/// Without the handheld's rule the reply routing is unchanged (no image that never returns a key
/// is affected, and the hotspot nodes keep theirs).
#[cfg(not(feature = "handheld-cli"))]
#[test]
fn without_the_handheld_rule_the_key_reply_is_not_marked() {
    let mut m = Mock::companion();
    m.caps.dfu = DfuSupport::Esp32S3;
    m.ota = Some(hotspot_started());
    let _ = run(&mut m, "start ota", 0);
    assert!(!m.secret);
}

// ---- the PA fan (MeshCore's T-Beam 1W variant, `TBeam1WBoard::handleCommand`) ----

/// A board without a fan answers the fan commands as any unknown setting.
#[test]
fn fan_commands_fall_through_without_a_fan() {
    for role in [
        Role::Repeater,
        Role::RoomServer,
        Role::Sensor,
        Role::Companion,
    ] {
        let mut m = Mock::new(role);
        let mut plain = Mock::new(role);
        for cmd in [
            "get fan",
            "set fan on",
            "set fan.lo 20",
            "set fan.hi 50",
            "set fan x",
        ] {
            // `plain` never had the hook called with a fan: the same reply as a board without it.
            assert_eq!(say(&mut m, cmd), say(&mut plain, cmd), "{role:?} `{cmd}`");
        }
        assert_eq!(m.prefs.fan_mode, crate::prefs::FAN_MODE_AUTO);
        assert_ne!(say(&mut m, "get fan"), "> auto n/a fan=on cd=0s");
    }
}

fn fan_mock(role: Role) -> Mock {
    let mut m = Mock::new(role);
    m.fan = Some(crate::board::FanStatus {
        temp_dc: Some(312),
        on: false,
        cooldown_s: 0,
    });
    m
}

#[test]
fn get_fan_shows_mode_temperature_fan_and_cooldown() {
    for role in [
        Role::Repeater,
        Role::RoomServer,
        Role::Sensor,
        Role::Companion,
    ] {
        let mut m = fan_mock(role);
        eq(&mut m, "get fan", "> auto 31.2C fan=off cd=0s");
        m.fan = Some(crate::board::FanStatus {
            temp_dc: None,
            on: true,
            cooldown_s: 15,
        });
        eq(&mut m, "get fan", "> auto n/a fan=on cd=15s");
        m.fan = Some(crate::board::FanStatus {
            temp_dc: Some(-15),
            on: false,
            cooldown_s: 3,
        });
        m.prefs.fan_mode = crate::prefs::FAN_MODE_OFF;
        eq(&mut m, "get fan", "> off -1.5C fan=off cd=3s");
        m.prefs.fan_mode = crate::prefs::FAN_MODE_ON;
        m.fan = Some(crate::board::FanStatus {
            temp_dc: Some(5),
            on: true,
            cooldown_s: 0,
        });
        eq(&mut m, "get fan", "> on 0.5C fan=on cd=0s");
    }
}

#[test]
fn set_fan_mode_is_saved() {
    let mut m = fan_mock(Role::Repeater);
    for (arg, mode) in [
        ("on", crate::prefs::FAN_MODE_ON),
        ("off", crate::prefs::FAN_MODE_OFF),
        ("auto", crate::prefs::FAN_MODE_AUTO),
    ] {
        let (r, fx) = run(&mut m, &std::format!("set fan {arg}"), 0);
        assert_eq!(r, std::format!("OK - fan {arg}"));
        assert!(saved(&fx));
        assert_eq!(m.prefs.fan_mode, mode);
    }
    m.prefs.fan_mode = crate::prefs::FAN_MODE_ON;
    for bad in ["set fan ", "set fan x", "set fan On", "set fan auto2"] {
        let (r, fx) = run(&mut m, bad, 0);
        assert_eq!(r, "Error: fan must be on, off, or auto", "`{bad}`");
        assert!(!saved(&fx));
    }
    assert_eq!(m.prefs.fan_mode, crate::prefs::FAN_MODE_ON);
}

#[test]
fn set_fan_thresholds_keep_lo_below_hi() {
    let mut m = fan_mock(Role::Companion);
    assert_eq!((m.prefs.fan_lo, m.prefs.fan_hi), (30, 36));
    let (r, fx) = run(&mut m, "set fan.lo 25", 0);
    assert_eq!(r, "OK - fan.lo 25");
    assert!(saved(&fx));
    eq(&mut m, "set fan.hi 40", "OK - fan.hi 40");
    assert_eq!((m.prefs.fan_lo, m.prefs.fan_hi), (25, 40));
    // The bounds and the order, as MeshCore checks them.
    for bad in ["40", "41", "-1", "101", "x", "", "25x", " ", "99999999999"] {
        let (r, fx) = run(&mut m, &std::format!("set fan.lo {bad}"), 0);
        assert_eq!(r, "Error: fan.lo must be 0..100 and < fan.hi", "lo `{bad}`");
        assert!(!saved(&fx));
    }
    for bad in ["25", "24", "121", "x", "", "50.5"] {
        let (r, fx) = run(&mut m, &std::format!("set fan.hi {bad}"), 0);
        assert_eq!(r, "Error: fan.hi must be > fan.lo and <= 120", "hi `{bad}`");
        assert!(!saved(&fx));
    }
    assert_eq!((m.prefs.fan_lo, m.prefs.fan_hi), (25, 40));
    eq(&mut m, "set fan.lo 0", "OK - fan.lo 0");
    eq(&mut m, "set fan.hi 120", "OK - fan.hi 120");
    eq(&mut m, "set fan.lo 100", "OK - fan.lo 100");
    eq(&mut m, "set fan.hi 101", "OK - fan.hi 101");
    assert_eq!((m.prefs.fan_lo, m.prefs.fan_hi), (100, 101));
}

// ---- ZephCore 1.18.3's GPS guard ------------------------------------------------------------------

fn guard_mock(role: Role) -> Mock {
    let mut m = gps_mock(role);
    m.guard = Some(crate::gps::guard::GpsGuard::new(1_790_000_000, 1000));
    m
}

#[test]
fn gps_guard_commands_are_unknown_without_a_gps() {
    let mut m = Mock::new(Role::Repeater);
    for c in [
        "gps guard",
        "gps guard on",
        "gps fence",
        "gps fence 5",
        "gps ref",
    ] {
        eq(&mut m, c, "Unknown command");
    }
    assert_eq!(m.prefs.gps_guard, 1);
}

#[test]
fn gps_guard_commands_need_a_receiver_that_answered() {
    let mut m = guard_mock(Role::Repeater);
    m.gps_detected = false;
    for c in [
        "gps guard",
        "gps guard on",
        "gps guard accept",
        "gps guard bogus",
        "gps guardian",
        "gps fence",
        "gps fence 5",
        "gps fencex",
        "gps ref",
    ] {
        eq(&mut m, c, "Error, gps guard not supported");
    }
    // `gps ref` is exact: a tail is another command.
    eq(&mut m, "gps ref x", "Unknown command");
}

#[test]
fn gps_guard_status_switch_and_accept() {
    use crate::gps::guard::AlertAccept;
    let mut m = guard_mock(Role::Repeater);
    eq(&mut m, "gps guard", "> no fix time -");
    let (r, fx) = run(&mut m, "gps guard off", 0);
    assert_eq!(r, "OK");
    assert!(fx.save.contains(crate::effects::SaveMask::PREFS));
    assert_eq!(m.prefs.gps_guard, 0);
    eq(&mut m, "gps guard", "> off");
    eq(&mut m, "gps guard on", "OK");
    assert_eq!(m.prefs.gps_guard, 1);
    // Exact forms only; any other tail goes on to the other commands.
    eq(&mut m, "gps guard  on", "Unknown command");
    eq(&mut m, "gps guard onx", "Unknown command");
    eq(&mut m, "gps guardx", "Unknown command");
    eq(&mut m, "gps guard accept", "Error, no time alert");
    m.guard_accept = AlertAccept::NoFix;
    eq(
        &mut m,
        "gps guard accept",
        "Error, no current trusted fix with the alerted time",
    );
    m.guard_accept = AlertAccept::Accepted;
    eq(&mut m, "gps guard accept", "OK - clock set from GPS");
}

#[test]
fn gps_fence_reads_and_sets() {
    let mut m = guard_mock(Role::Repeater);
    eq(&mut m, "gps fence", "> 1000");
    eq(&mut m, "gps fence 0", "OK");
    eq(&mut m, "gps fence", "> 0");
    assert_eq!(m.prefs.gps_fence, 0);
    eq(&mut m, "gps fence 007", "OK");
    eq(&mut m, "gps fence", "> 7");
    eq(&mut m, "gps fence 20000000", "OK");
    assert_eq!(m.prefs.gps_fence, 20_000_000);
    for bad in [
        "gps fence ",
        "gps fence 20000001",
        "gps fence -1",
        "gps fence +5",
        "gps fence 5 ",
        "gps fence 5m",
        "gps fence abc",
        "gps fence  5",
        "gps fence 4294967296",
        "gps fence 99999999999999999999",
    ] {
        eq(&mut m, bad, "Error, invalid fence");
    }
    assert_eq!(m.prefs.gps_fence, 20_000_000);
    eq(&mut m, "gps fence", "> 20000000");
}

#[test]
fn gps_ref_follows_the_configured_position_on_a_server_only() {
    let mut m = guard_mock(Role::Repeater);
    eq(&mut m, "gps ref", "> 0.000000, 0.000000");
    eq(&mut m, "set lat 47.5", "OK");
    eq(&mut m, "gps ref", "> 47.500000, 0.000000");
    eq(&mut m, "set lon -19.0512345", "OK");
    eq(&mut m, "gps ref", "> 47.500000, -19.051234");
    let mut c = guard_mock(Role::Companion);
    eq(&mut c, "set lat 47.5", "OK");
    eq(&mut c, "gps ref", "> 0.000000, 0.000000");
}

#[test]
fn gps_guard_read_forms_reach_a_companion_over_the_mesh() {
    let mut m = guard_mock(Role::Companion);
    assert_eq!(remote(&mut m, "gps guard"), "> no fix time -");
    assert_eq!(remote(&mut m, "gps fence"), "> 1000");
    assert_eq!(remote(&mut m, "gps ref"), "> 0.000000, 0.000000");
    assert_ne!(remote(&mut m, "gps fence 5"), "OK");
    assert_eq!(m.prefs.gps_fence, -1);
}
