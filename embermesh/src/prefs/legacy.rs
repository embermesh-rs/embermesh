//! Readers for the frozen binary prefs files (ZephCore `PrefsCodec.cpp`), kept so a node that
//! upgrades in place keeps its settings.
//!
//! Companion `new_prefs` (272 bytes, sharing upstream's offsets up to 92) and server
//! `repeater/prefs` (311 bytes, upstream `CommonCLI` order to 290). Only decoding is ported:
//! ZephCore never rewrites these files, so neither do we, and they stay for downgrades.

use super::{BuildDefaults, LOOP_DETECT_MODERATE, NodePrefs, radio_out_of_range};

/// Size of a current companion `new_prefs` file.
pub const COMPANION_PREFS_SIZE: usize = 272;
/// Size of a current server `repeater/prefs` file.
pub const SERVER_PREFS_SIZE: usize = 311;
/// Smallest companion file that is taken as a prefs file (`gps_interval` ends at 90).
pub const COMPANION_PREFS_MIN: usize = 90;

/// `leds_disabled` magic in server byte 120 (formerly the AGC reset interval): on.
const LEDS_PREF_OFF: u8 = 0xA1;

/// Why a legacy companion file was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyError {
    /// Shorter than [`COMPANION_PREFS_MIN`]: not a prefs file.
    TooShort,
    /// freq, sf or bw outside the accepted ranges: a file in some other layout.
    RadioOutOfRange,
}

/// Sequential reader over a byte buffer; a field that does not fit keeps its value.
struct Rd<'a> {
    b: &'a [u8],
    off: usize,
}

impl Rd<'_> {
    fn skip(&mut self, n: usize) {
        self.off = self.off.saturating_add(n);
    }

    /// Whole fields only: one that does not fit (even partly) keeps its value.
    fn take_bytes(&mut self, dst: &mut [u8]) {
        let end = self.off.saturating_add(dst.len());
        if let Some(src) = self.b.get(self.off..end) {
            dst.copy_from_slice(src);
        }
        self.off = end;
    }

    /// Mirrors `fs_read` on a short file: a field that straddles the end gets the bytes that
    /// exist and keeps the rest of its previous value.
    fn get_bytes(&mut self, dst: &mut [u8]) {
        let avail = self.b.get(self.off..).unwrap_or_default();
        let k = avail.len().min(dst.len());
        dst[..k].copy_from_slice(&avail[..k]);
        self.off = self.off.saturating_add(dst.len());
    }
}

/// One numeric field read in either style; implemented by composing the byte readers.
macro_rules! num_readers {
    ($($name:ident, $name_get:ident, $t:ty);* $(;)?) => {
        impl Rd<'_> {
            $(
                fn $name(&mut self, v: &mut $t) {
                    let mut b = v.to_le_bytes();
                    self.take_bytes(&mut b);
                    *v = <$t>::from_le_bytes(b);
                }
                fn $name_get(&mut self, v: &mut $t) {
                    let mut b = v.to_le_bytes();
                    self.get_bytes(&mut b);
                    *v = <$t>::from_le_bytes(b);
                }
            )*
        }
    };
}

num_readers! {
    take_u8, get_u8, u8;
    take_i8, get_i8, i8;
    take_u32, get_u32, u32;
    take_f32, get_f32, f32;
    take_f64, get_f64, f64;
}

impl Rd<'_> {
    fn take_u16(&mut self, v: &mut u16) {
        let mut b = v.to_le_bytes();
        self.take_bytes(&mut b);
        *v = u16::from_le_bytes(b);
    }

    /// The one-byte whole-hours `tz_offset` into the float field.
    fn tz(&mut self, hours: &mut f32) {
        if let Some(&b) = self.b.get(self.off) {
            *hours = f32::from(i8::from_le_bytes([b]));
        }
        self.off = self.off.saturating_add(1);
    }
}

/// Decodes a companion `new_prefs` file over `prefs` (`companionPrefsDecode`).
///
/// Fields past the end of a short file keep the caller's value (fill `prefs` with
/// [`NodePrefs::companion`] first). `prefs` is only changed on success.
///
/// # Errors
///
/// [`LegacyError::TooShort`] under 90 bytes, [`LegacyError::RadioOutOfRange`] when the radio
/// preset is implausible.
pub fn companion_decode(
    prefs: &mut NodePrefs,
    buf: &[u8],
    build: &BuildDefaults,
) -> Result<(), LegacyError> {
    if buf.len() < COMPANION_PREFS_MIN {
        return Err(LegacyError::TooShort);
    }
    let mut p = prefs.clone();
    let mut r = Rd { b: buf, off: 0 };

    r.take_f32(&mut p.airtime_factor);
    r.take_bytes(&mut p.node_name);
    r.skip(4);
    r.take_f64(&mut p.node_lat);
    r.take_f64(&mut p.node_lon);
    r.take_f32(&mut p.freq);
    r.take_u8(&mut p.sf);
    r.take_u8(&mut p.cr);
    r.take_u8(&mut p.client_repeat);
    r.take_u8(&mut p.manual_add_contacts);
    r.take_f32(&mut p.bw);
    // A frequency only this radio lacks does not make the file another format: the caller's
    // `fix_radio` replaces the preset and keeps the other settings.
    if radio_out_of_range(p.freq, p.sf, p.bw, build) {
        return Err(LegacyError::RadioOutOfRange);
    }
    r.take_i8(&mut p.tx_power_dbm);
    r.take_u8(&mut p.telemetry_mode_base);
    r.take_u8(&mut p.telemetry_mode_loc);
    r.take_u8(&mut p.telemetry_mode_env);
    r.take_f32(&mut p.rx_delay_base);
    r.take_u8(&mut p.advert_loc_policy);
    r.take_u8(&mut p.multi_acks);
    r.take_u8(&mut p.path_hash_mode);
    r.skip(1);
    r.take_u32(&mut p.ble_pin);
    r.take_u8(&mut p.buzzer_quiet);
    r.take_u8(&mut p.gps_enabled);
    r.take_u32(&mut p.gps_interval);
    r.take_u8(&mut p.autoadd_config);
    r.take_u8(&mut p.autoadd_max_hops);
    // Each field below is newer than some deployed files: one past the end keeps the default.
    r.take_u8(&mut p.rx_boost);
    r.take_u8(&mut p.leds_disabled);
    r.skip(2); // reserved: APC enabled and margin (removed in 1.16.6)
    r.take_bytes(&mut p.default_scope_name);
    r.take_bytes(&mut p.default_scope_key);
    r.take_u8(&mut p.ble_disabled);
    r.take_u8(&mut p.display_brightness);
    r.take_u8(&mut p.wake_on_msg);
    r.take_u16(&mut p.screen_off_secs);
    r.take_u16(&mut p.auto_shutdown_mv);
    r.take_u8(&mut p.rx_duty_cycle);
    r.take_u8(&mut p.meshtimesync);
    r.take_u8(&mut p.v_contact_enabled);
    r.take_u16(&mut p.v_battery_alert_mv);
    r.take_u8(&mut p.cad_auto);
    r.take_i8(&mut p.cad_offset);
    r.take_u8(&mut p.probe_interval);
    r.take_u8(&mut p.cad_busycap);
    r.take_f32(&mut p.adc_multiplier);
    r.take_bytes(&mut p.extra_sf);
    r.take_u8(&mut p.v_contact_flags);
    r.take_u8(&mut p.fem_rxgain);
    r.take_u8(&mut p.display_rotate);
    r.take_u8(&mut p.input_rotate);
    r.take_u8(&mut p.cad_base);
    r.tz(&mut p.tz_offset);
    r.take_u8(&mut p.leds_radio_mode);
    r.take_u8(&mut p.leds_hb_mode);
    r.take_u8(&mut p.wifi_enabled);
    r.take_bytes(&mut p.wifi_ssid);
    r.take_bytes(&mut p.wifi_pwd);

    p.sanitize(build);
    *prefs = p;
    Ok(())
}

/// Post-processing ZephCore applies to a migrated companion file (`loadLegacyPrefs`): the
/// 3300 mV default moved to 3200, and a stored 0 without the marker takes the build default.
pub fn companion_upgrade(p: &mut NodePrefs, build: &BuildDefaults) {
    p.auto_shutdown_set = 0;
    p.auto_shutdown_upgrade(build);
    p.powersaving_set = 0;
    p.powersaving_upgrade(build);
}

/// Decodes a server `repeater/prefs` file over `prefs` (`serverPrefsDecode`), then applies the
/// upgrades of `RepeaterDataStore::loadLegacyPrefs`.
///
/// Fields past the end of a short file keep the caller's value (fill `prefs` with
/// [`NodePrefs::repeater`] or [`NodePrefs::room`] first). Never fails: an implausible radio
/// preset is replaced by the defaults, as ZephCore does. Returns what [`NodePrefs::fix_radio`]
/// does.
pub fn server_decode(prefs: &mut NodePrefs, buf: &[u8], build: &BuildDefaults) -> bool {
    let p = prefs;
    let mut r = Rd { b: buf, off: 0 };

    r.get_f32(&mut p.airtime_factor);
    r.get_bytes(&mut p.node_name);
    r.skip(4);
    r.get_f64(&mut p.node_lat);
    r.get_f64(&mut p.node_lon);
    r.get_bytes(&mut p.password);
    r.get_f32(&mut p.freq);
    r.get_i8(&mut p.tx_power_dbm);
    r.get_u8(&mut p.disable_fwd);
    r.get_u8(&mut p.advert_interval);
    r.skip(1);
    r.get_f32(&mut p.rx_delay_base);
    r.get_f32(&mut p.tx_delay_factor);
    r.get_bytes(&mut p.guest_password);
    r.get_f32(&mut p.direct_tx_delay_factor);
    r.get_f32(&mut p.backoff_multiplier);
    r.get_u8(&mut p.sf);
    r.get_u8(&mut p.cr);
    r.get_u8(&mut p.allow_read_only);
    r.get_u8(&mut p.multi_acks);
    r.get_f32(&mut p.bw);
    // Byte 120: magic-encoded `leds_disabled` (formerly the AGC interval); 0 if the file is short.
    let mut leds_byte = 0u8;
    r.get_u8(&mut leds_byte);
    r.get_u8(&mut p.path_hash_mode);
    r.get_u8(&mut p.loop_detect);
    r.skip(1);
    r.get_u8(&mut p.flood_max);
    r.get_u8(&mut p.flood_advert_interval);
    r.get_u8(&mut p.interference_threshold);
    r.skip(25); // bridge settings
    r.get_u8(&mut p.powersaving_enabled);
    r.skip(3);
    r.get_u8(&mut p.gps_enabled);
    r.get_u32(&mut p.gps_interval);
    r.get_u8(&mut p.advert_loc_policy);
    r.get_u32(&mut p.discovery_mod_timestamp);
    r.get_f32(&mut p.adc_multiplier);
    r.get_bytes(&mut p.owner_info);
    // ZephCore extensions: absent in old files.
    r.get_u8(&mut p.rx_boost);
    r.get_u8(&mut p.rx_duty_cycle);
    r.skip(2); // reserved: APC enabled and margin
    r.get_u8(&mut p.flood_max_unscoped);
    r.get_u8(&mut p.flood_max_advert);
    r.get_u8(&mut p.meshtimesync);
    r.get_u8(&mut p.cad_auto);
    r.get_i8(&mut p.cad_offset);
    r.get_u8(&mut p.probe_interval);
    r.get_u8(&mut p.cad_busycap);
    for slot in &mut p.extra_sf {
        r.get_u8(slot);
    }
    r.get_u8(&mut p.fem_rxgain);
    r.get_u8(&mut p.display_rotate);
    r.get_u8(&mut p.input_rotate);
    r.get_u8(&mut p.cad_base);
    r.tz(&mut p.tz_offset);
    r.get_u8(&mut p.leds_radio_mode);
    r.get_u8(&mut p.leds_hb_mode);

    p.leds_disabled = u8::from(leds_byte == LEDS_PREF_OFF);
    let refused = p.fix_radio(build);
    p.sanitize(build);

    // Old files never saved the ZephCore extensions and stored these as zero padding.
    if buf.len() < 294 {
        p.rx_boost = build.rx_boost_default;
        p.path_hash_mode = 1;
        p.loop_detect = LOOP_DETECT_MODERATE;
    }
    // Before the repeater honoured gps_interval it ran a fixed 48 h: the companion default
    // stored there was never a choice.
    if p.gps_interval == build.gps_poll_interval_sec {
        p.gps_interval = build.repeater_gps_interval_sec;
    }
    // That firmware ran the GPS whatever the file said, and stored but ignored powersaving.
    p.gps_enabled = 1;
    p.gps_enabled_set = 1;
    p.powersaving_set = 0;
    p.powersaving_upgrade(build);
    refused
}

/// True when the companion file's radio preset (freq/sf/bw at our offsets) is outside the
/// accepted ranges, i.e. the file is not ours (`prefsRadioImplausible`). Needs 68 bytes.
pub fn companion_radio_implausible(buf: &[u8], build: &BuildDefaults) -> bool {
    let Some(b) = buf.get(..68) else {
        return false;
    };
    let freq = f32::from_le_bytes([b[56], b[57], b[58], b[59]]);
    let sf = b[60];
    let bw = f32::from_le_bytes([b[64], b[65], b[66], b[67]]);
    radio_out_of_range(freq, sf, bw, build)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::golden::{self, build, companion_text, hex, server_text};

    fn companion_from(bin: &[u8]) -> Result<NodePrefs, LegacyError> {
        let b = build();
        let mut p = NodePrefs::companion(&b);
        companion_decode(&mut p, bin, &b)?;
        companion_upgrade(&mut p, &b);
        Ok(p)
    }

    fn server_from(bin: &[u8]) -> NodePrefs {
        let b = build();
        let mut p = NodePrefs::repeater(&b);
        server_decode(&mut p, bin, &b);
        p
    }

    #[test]
    fn companion_file_is_272_bytes_and_decodes_like_zephcore() {
        let bin = hex(golden::COMPANION_LEGACY_BIN);
        assert_eq!(bin.len(), COMPANION_PREFS_SIZE);
        let p = companion_from(&bin).unwrap();
        assert_eq!(companion_text(&p), golden::COMPANION_LEGACY_JSON);
    }

    #[test]
    fn short_companion_file_keeps_defaults_for_the_tail() {
        let bin = hex(golden::COMPANION_LEGACY_BIN);
        let p = companion_from(&bin[..100]).unwrap();
        assert_eq!(companion_text(&p), golden::COMPANION_LEGACY_SHORT_JSON);
        // Exactly the minimum is accepted, one less is not.
        assert!(companion_from(&bin[..COMPANION_PREFS_MIN]).is_ok());
        assert_eq!(
            companion_from(&bin[..COMPANION_PREFS_MIN - 1]).unwrap_err(),
            LegacyError::TooShort
        );
        assert_eq!(companion_from(&[]).unwrap_err(), LegacyError::TooShort);
    }

    #[test]
    fn a_legacy_file_with_a_non_lora_bandwidth_is_refused() {
        let b = build();
        for bw in [100.0f32, 42.0] {
            let mut bin = hex(golden::COMPANION_LEGACY_BIN);
            bin[64..68].copy_from_slice(&bw.to_le_bytes());
            let mut p = NodePrefs::companion(&b);
            assert_eq!(
                companion_decode(&mut p, &bin, &b),
                Err(LegacyError::RadioOutOfRange),
                "bw {bw}"
            );
            assert!(companion_radio_implausible(&bin, &b));
        }
    }

    #[test]
    fn foreign_radio_preset_is_rejected_and_prefs_untouched() {
        let mut bin = hex(golden::COMPANION_LEGACY_BIN);
        bin[56..60].fill(0); // freq = 0.0
        let b = build();
        let mut p = NodePrefs::companion(&b);
        let before = p.clone();
        assert_eq!(
            companion_decode(&mut p, &bin, &b),
            Err(LegacyError::RadioOutOfRange)
        );
        assert_eq!(p, before);
        assert!(companion_radio_implausible(&bin, &b));
        assert!(!companion_radio_implausible(
            &hex(golden::COMPANION_LEGACY_BIN),
            &b
        ));
        assert!(!companion_radio_implausible(&bin[..60], &b));
    }

    #[test]
    fn old_3300_mv_default_becomes_3200() {
        // The fixture was written with 3300 mV, the default before 2026-09-25.
        let bin = hex(golden::COMPANION_LEGACY_BIN);
        assert!(bin.windows(2).any(|w| w == 3300u16.to_le_bytes()));
        let p = companion_from(&bin).unwrap();
        assert_eq!((p.auto_shutdown_mv, p.auto_shutdown_set), (3200, 1));
    }

    #[test]
    fn server_file_is_311_bytes_and_decodes_like_zephcore() {
        let bin = hex(golden::SERVER_LEGACY_BIN);
        assert_eq!(bin.len(), SERVER_PREFS_SIZE);
        assert_eq!(
            server_text(&server_from(&bin)),
            golden::SERVER_LEGACY_JSON_311
        );
    }

    #[test]
    fn old_server_files_get_the_repeater_defaults_for_missing_tails() {
        let bin = hex(golden::SERVER_LEGACY_BIN);
        assert_eq!(
            server_text(&server_from(&bin[..200])),
            golden::SERVER_LEGACY_JSON_200
        );
        // A field straddling the end gets the bytes that exist ("admi" over "pass").
        assert_eq!(
            server_text(&server_from(&bin[..60])),
            golden::SERVER_LEGACY_JSON_60
        );
    }

    #[test]
    fn empty_and_garbage_server_files_never_panic() {
        let b = build();
        let mut p = NodePrefs::repeater(&b);
        server_decode(&mut p, &[], &b);
        assert_eq!(p.gps_enabled, 1);
        let mut x = 0x1234_5678_9ABC_DEF0_u64;
        for len in 0..400 {
            let junk: std::vec::Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x.to_le_bytes()[0]
                })
                .collect();
            let mut p = NodePrefs::room(&b);
            server_decode(&mut p, &junk, &b);
            let mut c = NodePrefs::companion(&b);
            let _ = companion_decode(&mut c, &junk, &b);
        }
    }
}
