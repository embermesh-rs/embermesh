//! The repeater's [`CliHost`]: the CLI's view of the handler, the mesh and the board.

use core::fmt;

use meshcore::identity::LocalIdentity;
use meshcore::mesh::Mesh;
use meshcore::radio::Radio;
use meshcore::time::{ClockError, TimeSource};

use super::flood_filter::FloodDropStats;
use super::handler::RepeaterMesh;
use crate::bootloader::GdfuBootloader;
use crate::bridge::BridgeHook;
use crate::cli::{
    CliCaps, CliHost, CoreStats, Neighbor, OtaStart, OtaStop, PacketStats, RadioActive, RadioStats,
    RegionState,
};
use crate::ext::flood_retry::FloodRetryStats;
use crate::extension::RepeaterExt;
use crate::policy::ZcPolicy;
use crate::prefs::NodePrefs;
use crate::role::RoleKind;
use crate::role::Sys;
use crate::roles::radio_glue::{apply_cad_prefs, dc_state, format_lbt_stats};
use crate::roles::server::{gather_stats, set_permissions};
use crate::tx_guard::TxGate;
use crate::uplink::addon::UplinkHook;

/// Borrows what one CLI command may touch.
pub(super) struct Host<'a, 'e, R: Radio, A, B, X: RepeaterExt> {
    pub(super) mesh: &'a mut Mesh<R>,
    pub(super) zc: &'a mut ZcPolicy<RepeaterMesh<A, B, X>>,
    pub(super) sys: &'a mut Sys<'e>,
    pub(super) uptime_secs: u32,
    usb_power: Option<bool>,
    /// The remote admin's own timestamp; 0 for the local console.
    sender_ts: u32,
}

impl<'a, 'e, R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt> Host<'a, 'e, R, A, B, X> {
    pub(super) fn new(
        mesh: &'a mut Mesh<R>,
        zc: &'a mut ZcPolicy<RepeaterMesh<A, B, X>>,
        sys: &'a mut Sys<'e>,
        uptime_secs: u32,
        sender_ts: u32,
    ) -> Self {
        let usb_power = sys.board.external_powered();
        Self {
            mesh,
            zc,
            sys,
            uptime_secs,
            usb_power,
            sender_ts,
        }
    }

    fn inner(&self) -> &RepeaterMesh<A, B, X> {
        self.zc.inner()
    }
}

impl<R: Radio, A: UplinkHook, B: BridgeHook, X: RepeaterExt> CliHost for Host<'_, '_, R, A, B, X> {
    crate::gps::gps_cli_host!();
    fn caps(&self) -> &CliCaps {
        self.inner().caps()
    }
    fn prefs(&self) -> &NodePrefs {
        &self.inner().prefs
    }
    fn prefs_mut(&mut self) -> &mut NodePrefs {
        &mut self.zc.inner_mut().prefs
    }
    fn firmware_version(&self) -> &str {
        self.inner().fw_version()
    }
    fn build_date(&self) -> &str {
        self.inner().build_date()
    }
    fn manufacturer_name(&self) -> &str {
        self.inner().manufacturer()
    }
    fn identity(&self) -> &LocalIdentity {
        self.mesh.self_id()
    }
    fn stage_identity(&mut self, id: LocalIdentity) {
        self.zc.inner_mut().staged_identity = Some(id);
    }

    fn ota_start(&mut self) -> OtaStart {
        self.sys.board.ota_start()
    }
    fn bootloader_version(&self) -> Option<&str> {
        self.sys.board.bootloader_version()
    }
    fn gdfu_bootloader(&mut self) -> GdfuBootloader {
        self.sys.board.gdfu_bootloader()
    }
    fn ota_stop(&mut self) -> OtaStop {
        self.sys.board.ota_stop()
    }

    fn clock_now(&self) -> u32 {
        self.sys.env.rtc.now()
    }
    /// A manual set arms the sync's 7-day suppression (`MeshTimeSync::noteManualSync`).
    fn clock_set(&mut self, secs: u32, src: TimeSource) -> Result<(), ClockError> {
        let before = self.sys.env.rtc.now();
        self.sys.env.rtc.set(secs, src)?;
        crate::gps::note_clock_set(&*self.sys.board, src);
        // A manual or admin set, a companion sync, GPS or a retained clock are trusted; the mesh
        // time sync never goes through here. What the uplink signs with follows only the local
        // ones: a remote admin's `time` or `clock sync` must not date its login tokens.
        if matches!(
            src,
            TimeSource::Manual | TimeSource::Gps | TimeSource::ClockReboot
        ) {
            let now_ms = self.sys.env.ms.millis();
            let h = self.zc.inner_mut();
            h.anchor.set_by_command(secs, self.sender_ts, now_ms);
            if self.sender_ts == 0 {
                // An earlier time is slewed to: what is signed never goes back with it.
                h.sign_anchor.set_slewed(secs, now_ms, secs < before);
            }
        }
        if src == TimeSource::Manual {
            let now = self.sys.env.ms.millis();
            self.zc.inner_mut().timesync.note_manual_sync(now);
        }
        Ok(())
    }

    fn build_epoch(&self) -> u32 {
        self.inner().timesync.build_epoch()
    }

    fn mesh_time_sync_available(&self) -> bool {
        true
    }
    fn format_mesh_time_sync(
        &mut self,
        out: &mut dyn fmt::Write,
        cap: usize,
        now: u32,
        enabled: bool,
    ) {
        let mut buf = [0u8; crate::cli::LOCAL_REPLY_MAX + 1];
        let cap = cap.min(buf.len());
        let ms = self.sys.env.ms.millis();
        let n = self
            .inner()
            .timesync
            .format_status(ms, now, enabled, &mut buf[..cap]);
        // The text is ASCII.
        if let Ok(text) = core::str::from_utf8(&buf[..n]) {
            let _ = out.write_str(text);
        }
    }

    fn battery_mv(&mut self) -> u16 {
        self.sys.board.battery_mv().unwrap_or(0)
    }
    #[cfg(any(test, feature = "pa-fan"))]
    fn fan_status(&mut self) -> Option<crate::board::FanStatus> {
        self.sys.board.fan_status()
    }
    fn low_battery_auto_eco(&self) -> bool {
        self.zc.inner().low_batt.auto_eco()
    }
    fn usb_powered(&self) -> Option<bool> {
        self.usb_power
    }
    fn external_powered(&mut self) -> bool {
        self.usb_power.unwrap_or(false)
    }
    fn format_pm_stats(&mut self, out: &mut dyn fmt::Write, _cap: usize) -> bool {
        self.sys.board.pm_stats(out)
    }
    fn pm_set_powersaving(&mut self, on: bool) {
        self.sys.board.pm_set_powersaving(on);
    }
    fn pm_console_window_remaining_s(&self) -> u32 {
        self.sys.board.pm_window_remaining_s()
    }
    fn reset_reason(&self) -> &str {
        self.sys.board.reset_reason()
    }
    fn shutdown_reason(&self) -> &str {
        self.sys.board.shutdown_reason()
    }
    fn boot_voltage_mv(&self) -> u16 {
        self.sys.board.boot_voltage_mv()
    }

    fn set_rx_boosted_gain(&mut self, on: bool) -> bool {
        self.sys.radio.set_rx_boosted_gain(on)
    }
    fn set_fem_rx_gain(&mut self, on: bool) -> bool {
        self.sys.radio.set_fem_rx_gain(on)
    }
    fn contention_estimate(&self) -> f32 {
        self.zc.contention().contention_estimate()
    }
    fn lbt_window_slots(&self) -> u32 {
        self.zc.contention().window_slots()
    }
    fn format_cad_status(&mut self, out: &mut dyn fmt::Write, cap: usize) -> bool {
        self.sys.radio.format_cad_status(out, cap)
    }
    fn format_lbt_stats(&mut self, out: &mut dyn fmt::Write, _cap: usize) -> bool {
        let stats = self.mesh.lbt_stats(self.sys.env.ms.millis());
        format_lbt_stats(&stats, &mut *self.sys.radio, out)
    }
    fn apply_cad_prefs(&mut self) {
        apply_cad_prefs(&mut self.zc.inner_mut().prefs, &mut *self.sys.radio);
    }
    fn reset_cad_stats(&mut self) {
        self.sys.radio.cad_reset_stats();
    }
    fn duty_cycle_restarts(&self) -> u32 {
        self.sys.radio.dc_restarts()
    }

    fn clear_stats(&mut self) {
        self.mesh.reset_stats();
        self.sys.radio.reset_lbt_counters();
        self.mesh.tables_mut().reset_stats();
        self.zc.flood_retry_mut().reset_stats();
        self.zc.inner_mut().flood_filter.reset_stats();
        self.zc.inner_mut().dead_pair.clear_counters();
        self.zc.inner_mut().req_limit.clear_counters();
        self.zc.inner_mut().twins_refused = 0;
    }
    fn filter_command(
        &mut self,
        line: &[u8],
        base: usize,
    ) -> Option<(crate::effects::SaveMask, &str)> {
        let cap = crate::cli::REMOTE_REPLY_MAX + 1 - base.min(crate::cli::REMOTE_REPLY_MAX);
        let h = self.zc.inner_mut();
        if super::handler::is_twin_cmd(line) {
            return Some(h.twin_cli(line));
        }
        h.dead_pair
            .run_cli(line, cap, h.dead_pair_min, &mut h.prefs, &mut h.req_limit)
    }
    fn flood_retry_stats(&self) -> Option<FloodRetryStats> {
        Some(self.zc.flood_retry().stats())
    }
    fn flood_drop_stats(&self) -> Option<FloodDropStats> {
        Some(self.zc.inner().flood_filter.stats())
    }
    fn core_stats(&mut self) -> Option<CoreStats> {
        let s = gather_stats(self.mesh, self.sys, self.uptime_secs);
        Some(CoreStats {
            battery_mv: s.battery_mv,
            uptime_secs: s.uptime_secs,
            errors: s.err_flags,
            queue_len: u32::from(s.queue_len),
        })
    }
    fn tx_gate(&self) -> TxGate {
        self.sys.radio.tx_gate()
    }
    fn mac_throttled(&self) -> Option<u32> {
        Some(self.mesh.mac_throttled())
    }

    fn radio_active(&mut self) -> Option<RadioActive> {
        let (modem, gate) = self.sys.radio.active();
        Some(RadioActive {
            modem,
            gate,
            blocked: self.sys.radio.tx_blocked(),
            diag: self.sys.radio.rx_diag(),
            restarts: self.sys.radio.restarts(),
            dc: dc_state(&self.inner().prefs, RoleKind::Repeater, &*self.sys.radio),
        })
    }
    fn radio_stats(&mut self) -> Option<RadioStats> {
        let s = gather_stats(self.mesh, self.sys, self.uptime_secs);
        Some(RadioStats {
            noise_floor: s.noise_floor,
            last_rssi: s.last_rssi,
            last_snr: f32::from(s.last_snr_q4) / 4.0,
            tx_air_secs: s.air_secs,
            rx_air_secs: s.rx_air_secs,
        })
    }
    fn packet_stats(&mut self) -> Option<PacketStats> {
        let s = gather_stats(self.mesh, self.sys, self.uptime_secs);
        Some(PacketStats {
            recv: s.recv,
            sent: s.sent,
            flood_tx: s.sent_flood,
            direct_tx: s.sent_direct,
            flood_rx: s.recv_flood,
            direct_rx: s.recv_direct,
            recv_errors: s.recv_errors,
        })
    }

    fn neighbors(&self) -> Option<&[Neighbor]> {
        Some(&self.inner().neighbours)
    }
    fn remove_neighbor(&mut self, key: &[u8]) {
        self.zc.inner_mut().remove_neighbor(key);
    }

    fn regions(&mut self) -> Option<&mut RegionState> {
        Some(&mut self.zc.inner_mut().regions)
    }
    fn default_region_changed(&mut self) {
        self.zc.inner_mut().refresh_default_scope();
    }

    /// Refuses a key that is not a curve point (`ClientAcl::apply_permissions`). The CLI adds
    /// [`SaveMask::ACL`](crate::effects::SaveMask::ACL) to its effects.
    fn apply_permissions(&mut self, pubkey: &[u8], perms: u8) -> bool {
        let (rtc_now, now_ms) = (self.sys.env.rtc.now(), self.sys.env.ms.millis());
        let h = self.zc.inner_mut();
        let trusted = h.anchor.trusted_peek(rtc_now, now_ms);
        let me = self.mesh.self_id();
        set_permissions(&mut h.acl, me, pubkey, perms, self.sender_ts, trusted)
    }
    fn end_shared_logins(&mut self, role: u8) {
        // Shared logins are never saved, so no ACL write is needed.
        self.zc.inner_mut().acl.remove_shared(role);
    }
    fn for_each_acl(&self, f: &mut dyn FnMut(u8, &[u8; 32])) {
        for c in self.inner().acl.iter() {
            f(c.permissions, &c.id.pub_key);
        }
    }
    fn set_logging(&mut self, on: bool) {
        self.zc.inner_mut().pktlog.set_on(on);
    }
    fn erase_log(&mut self) {
        self.zc.inner_mut().pktlog.request_erase();
    }
    fn dump_log(&mut self) {
        self.zc.inner_mut().pktlog.request_dump();
    }
    fn console_write(&mut self, bytes: &[u8]) {
        self.sys.console.write(bytes);
    }

    fn update_advert_timer(&mut self) {
        let now = self.sys.env.ms.millis();
        self.zc.inner_mut().update_advert_timer(now);
    }
    fn update_flood_advert_timer(&mut self) {
        let now = self.sys.env.ms.millis();
        self.zc.inner_mut().update_flood_advert_timer(now);
    }
}
