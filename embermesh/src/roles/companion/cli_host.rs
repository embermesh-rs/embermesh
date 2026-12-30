//! [`CliHost`] for the companion (`CompanionCLICallbacks` plus the board and radio hooks the
//! common CLI reaches for).

use core::fmt;

use meshcore::identity::LocalIdentity;
use meshcore::mesh::Mesh;
use meshcore::radio::Radio;
use meshcore::time::{ClockError, TimeSource};

use super::vcontact::VContact;
use super::{Chat, apply_radio, duplicate_identity, vc_push_advert, vc_push_deleted};
use crate::bootloader::GdfuBootloader;
use crate::cli::offgrid::{OffgridResult, offgrid_set};
use crate::cli::{
    CliCaps, CliHost, CoreStats, OtaStart, OtaStop, PacketStats, RadioActive, RadioStats,
};
use crate::effects::SaveMask;
use crate::ext::flood_retry::FloodRetryStats;
use crate::policy::ZcPolicy;
use crate::prefs::NodePrefs;
use crate::role::{BootCfg, RoleKind, Sys};
use crate::roles::radio_glue::{apply_cad_prefs, dc_state, format_lbt_stats};
use crate::tx_guard::TxGate;

/// The CLI's view of a companion for one command.
pub(super) struct Host<'a, 's, 'e, R: Radio, const C: usize, const CH: usize> {
    pub(super) mesh: &'a mut Mesh<R>,
    pub(super) zc: &'a mut ZcPolicy<Chat<C, CH>>,
    pub(super) sys: &'s mut Sys<'e>,
    pub(super) cfg: &'a BootCfg,
    pub(super) caps: &'a CliCaps,
    pub(super) staged: &'a mut Option<LocalIdentity>,
    /// Stores a host callback changed on its own (`setOffgridMode` saves the prefs).
    pub(super) save: SaveMask,
    /// `get prv.key` / `set prv.key` allowed for this caller.
    pub(super) key_export: bool,
    pub(super) key_import: bool,
    /// `get wifi.pwd` may answer (false for the app's CLI over TCP and for remote contacts).
    pub(super) wifi_pwd_readable: bool,
    /// `start dfu`, `poweroff` and `shutdown` allowed for this caller (false for the app's CLI
    /// over TCP).
    pub(super) halt_ok: bool,
    /// `erase` allowed for this caller (false for the app's CLI over TCP).
    pub(super) factory_reset_ok: bool,
    /// Set by the CLI when the reply carries a secret (trusted links only).
    pub(super) secret: bool,
    /// The command came from the USB console, which receives console output. App-link and
    /// remote callers do not (ZephCore prints such output on its serial console).
    pub(super) to_console: bool,
    /// The command came from the app link (Bluetooth or TCP), not the USB console or a contact.
    pub(super) app_link: bool,
    /// The v-contact, for `set v.contact` (its advert or deletion goes to the app).
    pub(super) vc: &'a mut VContact,
}

impl<R: Radio, const C: usize, const CH: usize> CliHost for Host<'_, '_, '_, R, C, CH> {
    crate::gps::gps_cli_host!();
    fn caps(&self) -> &CliCaps {
        self.caps
    }
    fn prefs(&self) -> &NodePrefs {
        &self.zc.inner().handler().prefs
    }
    fn prefs_mut(&mut self) -> &mut NodePrefs {
        &mut self.zc.inner_mut().handler_mut().prefs
    }
    fn firmware_version(&self) -> &str {
        self.cfg.firmware_version
    }
    fn build_date(&self) -> &str {
        self.cfg.build_date
    }
    fn manufacturer_name(&self) -> &str {
        self.cfg.manufacturer
    }
    fn console_write(&mut self, bytes: &[u8]) {
        if self.to_console {
            self.sys.console.write(bytes);
        }
    }
    fn private_key_export_allowed(&self) -> bool {
        self.key_export
    }
    fn private_key_import_allowed(&self) -> bool {
        self.key_import
    }
    fn wifi_password_readable(&self) -> bool {
        self.wifi_pwd_readable
    }
    fn halt_allowed(&self) -> bool {
        self.halt_ok
    }
    fn factory_reset_allowed(&self) -> bool {
        self.factory_reset_ok
    }
    fn note_secret_reply(&mut self) {
        self.secret = true;
    }
    fn identity(&self) -> &LocalIdentity {
        self.mesh.self_id()
    }
    /// ZephCore's companion adopts the new identity at once and saves it.
    fn stage_identity(&mut self, id: LocalIdentity) {
        *self.staged = Some(duplicate_identity(&id));
        #[cfg(any(test, feature = "ui-tap"))]
        self.zc
            .inner_mut()
            .handler_mut()
            .note_identity(self.mesh.self_id(), &id);
        self.mesh.set_self_id(id);
    }
    /// `set v.contact on|off` changed the setting: the app gets the contact, or drops it.
    fn vcontact_changed(&mut self, enabled: bool) {
        let rtc_now = self.sys.env.rtc.now();
        let epoch = self.cfg.build_epoch;
        let h = self.zc.inner_mut().handler_mut();
        if enabled {
            vc_push_advert(self.vc, h, rtc_now, epoch);
        } else {
            vc_push_deleted(self.vc, h);
        }
    }
    fn ota_start(&mut self) -> OtaStart {
        self.sys.board.ota_start_from(self.app_link)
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
    fn wifi_connected(&self) -> bool {
        self.sys.board.wifi_connected()
    }
    fn wifi_ip(&self, out: &mut dyn fmt::Write) -> bool {
        self.sys.board.wifi_ip(out)
    }

    fn clock_now(&self) -> u32 {
        self.sys.env.rtc.now()
    }
    /// A manual set arms the sync's 7-day suppression (`MeshTimeSync::noteManualSync`).
    fn clock_set(&mut self, secs: u32, src: TimeSource) -> Result<(), ClockError> {
        self.sys.env.rtc.set(secs, src)?;
        crate::gps::note_clock_set(&*self.sys.board, src);
        if src == TimeSource::Manual {
            let at = self.sys.env.rtc.now();
            self.zc
                .inner_mut()
                .handler_mut()
                .note_time_source(crate::ui::TimeTag::Local, at);
            let now = self.sys.env.ms.millis();
            self.zc
                .inner_mut()
                .handler_mut()
                .timesync
                .note_manual_sync(now);
        }
        Ok(())
    }
    fn build_epoch(&self) -> u32 {
        self.cfg.build_epoch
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
            .zc
            .inner()
            .handler()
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
    fn external_powered(&mut self) -> bool {
        self.sys.board.external_powered().unwrap_or(false)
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
    fn format_cad_status(&mut self, out: &mut dyn fmt::Write, cap: usize) -> bool {
        self.sys.radio.format_cad_status(out, cap)
    }
    fn format_lbt_stats(&mut self, out: &mut dyn fmt::Write, _cap: usize) -> bool {
        let stats = self.mesh.lbt_stats(self.sys.env.ms.millis());
        format_lbt_stats(&stats, &mut *self.sys.radio, out)
    }
    fn apply_cad_prefs(&mut self) {
        apply_cad_prefs(
            &mut self.zc.inner_mut().handler_mut().prefs,
            &mut *self.sys.radio,
        );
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
        self.zc.flood_retry_mut().reset_stats();
    }
    fn flood_retry_stats(&self) -> Option<FloodRetryStats> {
        Some(self.zc.flood_retry().stats())
    }
    fn core_stats(&mut self) -> Option<CoreStats> {
        let now = self.sys.env.ms.millis();
        Some(CoreStats {
            battery_mv: self.sys.board.battery_mv().unwrap_or(0),
            uptime_secs: now / 1000,
            errors: self.mesh.stats().err_flags,
            queue_len: self.mesh.dispatcher().pool().outbound_count(now) as u32,
        })
    }
    fn tx_gate(&self) -> TxGate {
        self.sys.radio.tx_gate()
    }
    fn radio_active(&mut self) -> Option<RadioActive> {
        let (modem, gate) = self.sys.radio.active();
        Some(RadioActive {
            modem,
            gate,
            blocked: self.sys.radio.tx_blocked(),
            diag: self.sys.radio.rx_diag(),
            restarts: self.sys.radio.restarts(),
            dc: dc_state(
                &self.zc.inner().handler().prefs,
                RoleKind::Companion,
                &*self.sys.radio,
            ),
        })
    }
    fn radio_stats(&mut self) -> Option<RadioStats> {
        let s = self.mesh.stats();
        let r = self.mesh.radio();
        Some(RadioStats {
            noise_floor: r.noise_floor(),
            last_rssi: r.last_rssi() as i16,
            last_snr: r.last_snr(),
            tx_air_secs: s.total_air_ms / 1000,
            rx_air_secs: s.rx_air_ms / 1000,
        })
    }
    fn packet_stats(&mut self) -> Option<PacketStats> {
        let s = self.mesh.stats();
        let r = self.mesh.radio().stats();
        Some(PacketStats {
            recv: r.recv,
            sent: r.sent,
            flood_tx: s.sent_flood,
            direct_tx: s.sent_direct,
            flood_rx: s.recv_flood,
            direct_rx: s.recv_direct,
            recv_errors: r.recv_errors,
        })
    }
    fn has_offgrid_mode(&self) -> bool {
        true
    }
    fn is_offgrid_active(&self) -> bool {
        crate::cli::offgrid::offgrid_active(self.prefs())
    }
    /// `CompanionMesh::setOffgridMode`: saves on a change and retunes the radio live.
    fn set_offgrid_mode(&mut self, on: bool) -> OffgridResult {
        let p = &mut self.zc.inner_mut().handler_mut().prefs;
        let r = offgrid_set(p, on);
        if matches!(r, OffgridResult::Set | OffgridResult::Retuned) {
            self.save |= SaveMask::PREFS;
        }
        if r == OffgridResult::Retuned {
            let p = self.zc.inner().handler().prefs.clone();
            apply_radio(&p, self.sys);
        }
        r
    }
}
