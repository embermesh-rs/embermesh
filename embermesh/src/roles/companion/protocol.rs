//! Companion-protocol dispatch (`CompanionMesh::handleCmdFrame` and its `handleCmd*` handlers,
//! in upstream order). Every length check, error code and reply layout follows ZephCore.

use zeroize::Zeroizing;

use crate::prefs::sane_bool;
use meshcore::advert::ADV_TYPE_NONE;
use meshcore::chat::contact::CONTACT_FLAG_REMOTE_CLI;
use meshcore::chat::{
    ChatHandler, ContactInfo, MAX_TEXT_LEN, OUT_PATH_UNKNOWN, REQ_TYPE_GET_STATUS, SendRoute, Sent,
};
use meshcore::companion::*;
use meshcore::consts::{
    MAX_GROUP_DATA_LENGTH, MAX_PACKET_PAYLOAD, MAX_PATH_SIZE, MAX_TRANS_UNIT, PRV_KEY_SIZE,
    PUB_KEY_SIZE, ROUTE_TYPE_FLOOD,
};
use meshcore::dispatcher::try_parse_packet;
use meshcore::identity::{GroupChannel, Identity, LocalIdentity};
use meshcore::packet::Packet;
use meshcore::radio::Radio;
use meshcore::time::TimeSource;
use meshcore::txt::{
    DATA_TYPE_RESERVED, TXT_TYPE_CLI_COMMAND, TXT_TYPE_CLI_DATA, TXT_TYPE_PLAIN, c_str,
};

use super::blobs::BlobOp;
use super::handler::{
    AckRoute, CompanionHandler, REQ_TYPE_GET_TELEMETRY_DATA, TELEM_PERM_BASE,
    TELEM_PERM_ENVIRONMENT, TELEM_PERM_LOCATION, contact_frame,
};
use super::route_hold::route_fingerprint;
use super::vcontact::{VC_SENT_TIMEOUT_MS, VContact};
use super::{
    CliSource, CompanionRole, DEFAULT_BLE_PIN, FIRMWARE_VER_CODE, MAX_LORA_TX_POWER,
    MAX_SIGN_DATA_LEN, MSGWAIT_HOLD_MAX_MS, apply_radio, duplicate_identity, fixed,
};
use crate::cli::offgrid::{
    OFFGRID_FREQ_RANGES, is_offgrid_freq_khz, offgrid_active, offgrid_freq_edited,
};
use crate::effects::{Effects, RebootKind, SaveMask};
use crate::prefs::{
    AIRTIME_FACTOR_MAX, RADIO_FREQ_MAX_MHZ, RADIO_FREQ_MIN_MHZ, clamp_gps_interval, radio_bw_valid,
    radio_freq_valid,
};
use crate::role::Sys;
use crate::sign_guard;

fn le32(d: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]])
}

fn key_at(d: &[u8], at: usize) -> [u8; PUB_KEY_SIZE] {
    let mut k = [0u8; PUB_KEY_SIZE];
    k.copy_from_slice(&d[at..at + PUB_KEY_SIZE]);
    k
}

/// The full key of the contact whose key starts with `prefix`.
fn find_key(c: &mut meshcore::chat::ChatCtx<'_, '_>, prefix: &[u8]) -> Option<[u8; PUB_KEY_SIZE]> {
    let i = c.tables().contact_index(prefix, prefix.len())?;
    Some(c.contacts()[i].id.pub_key)
}

/// `sendPacketSent`.
fn sent(h: &mut CompanionHandler, s: &Sent, tag: u32) {
    let mut b = [0u8; SentFrame::LEN];
    let f = SentFrame {
        is_flood: u8::from(s.route == SendRoute::Flood),
        tag,
        est_timeout_ms: s.est_timeout_ms,
    };
    if let Some(n) = f.encode(&mut b) {
        h.reply(&b[..n]);
    }
}

/// C `atoi`: optional blanks and sign, then digits.
fn atoi(s: &[u8]) -> i64 {
    let mut i = s.iter().take_while(|b| b.is_ascii_whitespace()).count();
    let neg = match s.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let mut v: i64 = 0;
    while let Some(d) = s.get(i).filter(|b| b.is_ascii_digit()) {
        v = (v * 10 + i64::from(d - b'0')).min(i64::from(i32::MAX) + 1);
        i += 1;
    }
    if neg { -v } else { v }
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// One frame from the app; false for an opcode this firmware does not know (the caller
    /// answers `ERR_CODE_UNSUPPORTED_CMD`).
    pub(super) fn handle_frame(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) -> bool {
        let Some(&op) = d.first() else {
            return false;
        };
        // First, before any contact lookup: a frame addressed to the v-contact must never reach
        // a send path that could create a radio packet.
        if self.vc_handle_frame(d, sys, fx) {
            return true;
        }
        match op {
            CMD_DEVICE_QUERY => self.cmd_device_query(d),
            CMD_APP_START => self.cmd_app_start(d, sys),
            CMD_RUN_CLI_COMMAND => self.cmd_run_cli(d, sys, fx),
            CMD_SEND_TXT_MSG => self.cmd_send_txt_msg(d, sys),
            CMD_SEND_CHANNEL_TXT_MSG => self.cmd_send_channel_txt(d, sys),
            CMD_SEND_CHANNEL_DATA => self.cmd_send_channel_data(d, sys),
            CMD_GET_CONTACTS => self.cmd_get_contacts(d),
            CMD_SET_ADVERT_NAME => {
                if d.len() >= 2 {
                    let p = &mut self.h().prefs;
                    let n = (d.len() - 1).min(p.node_name.len() - 1);
                    p.node_name[..n].copy_from_slice(&d[1..1 + n]);
                    p.node_name[n] = 0;
                    fx.save |= SaveMask::PREFS;
                    // The v-contact's name follows the node name: update the app's copy.
                    let now = sys.env.rtc.now();
                    self.vc_push_advert(now);
                }
                self.h().ok();
            }
            CMD_SET_ADVERT_LATLON => {
                let h = self.h();
                if d.len() >= 9 {
                    let lat = le32(d, 1) as i32;
                    let lon = le32(d, 5) as i32;
                    if (-90_000_000..=90_000_000).contains(&lat)
                        && (-180_000_000..=180_000_000).contains(&lon)
                    {
                        h.prefs.node_lat = f64::from(lat) / 1_000_000.0;
                        h.prefs.node_lon = f64::from(lon) / 1_000_000.0;
                        fx.save |= SaveMask::PREFS;
                        h.ok();
                    } else {
                        h.err(ERR_CODE_ILLEGAL_ARG);
                    }
                } else {
                    h.err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_GET_DEVICE_TIME => {
                let mut b = [0u8; CurrTime::LEN];
                let n = CurrTime {
                    time: sys.env.rtc.now(),
                }
                .encode(&mut b)
                .unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            CMD_SET_DEVICE_TIME => {
                if d.len() >= 5 {
                    let secs = le32(d, 1);
                    // GPS time is better than a phone's: ignored, but answered OK (`gps_has_time_sync`).
                    if sys
                        .board
                        .gps()
                        .is_some_and(|g| g.time_synced(sys.env.ms.millis()))
                    {
                        self.h().ok();
                        // GPS time counts as a valid clock too.
                        self.vc_clock_synced(sys);
                    // A later time steps the clock; an earlier one is slewed to (the clock never
                    // goes back), unless it is before the firmware's build day.
                    } else if secs >= sys.env.rtc.now() || secs >= self.h().timesync.build_epoch() {
                        if sys.env.rtc.set(secs, TimeSource::Manual).is_ok() {
                            crate::gps::note_clock_set(&*sys.board, TimeSource::Manual);
                            let at = sys.env.rtc.now();
                            self.h().note_time_source(crate::ui::TimeTag::App, at);
                            // `_timesync.noteManualSync`: arms the 7-day suppression.
                            let now = sys.env.ms.millis();
                            self.h().timesync.note_manual_sync(now);
                        }
                        self.h().ok();
                        // Wall time from the app: activate a waiting v-contact, flush notices.
                        self.vc_clock_synced(sys);
                    } else {
                        self.h().err(ERR_CODE_ILLEGAL_ARG);
                    }
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_SEND_SELF_ADVERT => {
                let flood = d.len() >= 2 && d[1] == 1;
                if self.send_self_advert(flood, sys) {
                    self.h().ok();
                } else {
                    self.h().err(ERR_CODE_TABLE_FULL);
                }
            }
            CMD_RESET_PATH => self.cmd_reset_path(d, sys),
            CMD_ADD_UPDATE_CONTACT => self.cmd_add_update_contact(d, sys),
            CMD_REMOVE_CONTACT => self.cmd_remove_contact(d, sys),
            CMD_SHARE_CONTACT => self.cmd_share_contact(d, sys, fx),
            CMD_GET_CONTACT_BY_KEY => self.cmd_get_contact_by_key(d),
            CMD_EXPORT_CONTACT => self.cmd_export_contact(d, sys, fx),
            CMD_IMPORT_CONTACT => self.cmd_import_contact(d, sys),
            CMD_SYNC_NEXT_MESSAGE => self.cmd_sync_next(sys),
            CMD_SET_RADIO_PARAMS => self.cmd_set_radio_params(d, sys, fx),
            CMD_SET_RADIO_TX_POWER => {
                if d.len() >= 2 && (-9..=MAX_LORA_TX_POWER).contains(&(d[1] as i8)) {
                    self.h().prefs.tx_power_dbm = d[1] as i8;
                    fx.save |= SaveMask::PREFS;
                    sys.radio.set_tx_power(d[1] as i8);
                    self.h().ok();
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_SET_TUNING_PARAMS => {
                // The same airtime-factor range as `set af`: a larger factor would not survive
                // a reload (the loader clamps it to 9).
                if d.len() < 9 || le32(d, 5) as f32 / 1000.0 > AIRTIME_FACTOR_MAX {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                } else {
                    let p = &mut self.h().prefs;
                    p.rx_delay_base = le32(d, 1) as f32 / 1000.0;
                    p.airtime_factor = le32(d, 5) as f32 / 1000.0;
                    fx.save |= SaveMask::PREFS;
                    self.h().ok();
                }
            }
            CMD_GET_TUNING_PARAMS => {
                let p = &self.h().prefs;
                let f = TuningParams {
                    rx_delay_base_x1000: (p.rx_delay_base * 1000.0) as u32,
                    airtime_factor_x1000: (p.airtime_factor * 1000.0) as u32,
                };
                let mut b = [0u8; TuningParams::LEN];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            CMD_SET_OTHER_PARAMS => {
                if d.len() >= 2 {
                    let p = &mut self.h().prefs;
                    p.manual_add_contacts = d[1];
                    if d.len() >= 3 {
                        p.telemetry_mode_base = d[2] & 0x03;
                        p.telemetry_mode_loc = (d[2] >> 2) & 0x03;
                        p.telemetry_mode_env = (d[2] >> 4) & 0x03;
                        if d.len() >= 4 {
                            p.advert_loc_policy = d[3];
                            if d.len() >= 5 {
                                p.multi_acks = sane_bool(d[4], 0);
                            }
                        }
                    }
                    fx.save |= SaveMask::PREFS;
                }
                self.h().ok();
            }
            CMD_SET_PATH_HASH_MODE => {
                if d.len() >= 3 && d[1] == 0 && d[2] < 3 {
                    self.h().prefs.path_hash_mode = d[2];
                    fx.save |= SaveMask::PREFS;
                    self.h().ok();
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_REBOOT => {
                if d.len() >= 7 && &d[1..7] == b"reboot" {
                    fx.save |= self.take_dirty();
                    fx.reboot = Some(RebootKind::Normal);
                    self.h().ok();
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_GET_BATT_AND_STORAGE => {
                let mv = self.h().battery_mv;
                // The platform's cached figures (`getStorageUsedKb`/`getStorageTotalKb`); 0
                // when it has none.
                let (used_kb, total_kb) = sys
                    .board
                    .storage_kb()
                    .map_or((0, 0), |u| (u.used_kb, u.total_kb));
                let f = BattAndStorage {
                    battery_mv: mv,
                    used_kb,
                    total_kb,
                };
                let mut b = [0u8; BattAndStorage::LEN];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            // Over an untrusted link (TCP) both key commands answer as if compiled out
            // (`RESP_CODE_DISABLED`, upstream's reply without `ENABLE_PRIVATE_KEY_EXPORT`); the
            // owner can open the export alone (`set wifi.keyexport 1`, off by default).
            CMD_EXPORT_PRIVATE_KEY => {
                let untrusted = self.rx_untrusted;
                if self.key_export && (!untrusted || self.h().prefs.wifi_key_export == 1) {
                    let blob = self.mesh.self_id().export();
                    let mut rsp = Zeroizing::new([0u8; 1 + PRV_KEY_SIZE]);
                    rsp[0] = RESP_CODE_PRIVATE_KEY;
                    rsp[1..].copy_from_slice(&blob[..PRV_KEY_SIZE]);
                    if untrusted {
                        // To the TCP client that asked, never a copy to another app.
                        self.h().reply_private(&rsp[..]);
                    } else {
                        // Asked over Bluetooth or USB: never to a TCP client, whatever the
                        // setting.
                        self.h().reply_secret(&rsp[..]);
                    }
                } else {
                    self.h().reply(&[RESP_CODE_DISABLED]);
                }
            }
            CMD_IMPORT_PRIVATE_KEY => self.cmd_import_private_key(d, sys, fx),
            CMD_SEND_RAW_DATA => self.cmd_send_raw_data(d, sys),
            CMD_SEND_LOGIN => self.cmd_send_login(d, sys),
            CMD_SEND_ANON_REQ => self.cmd_send_anon_req(d, sys),
            CMD_SEND_STATUS_REQ => self.cmd_send_status_req(d, sys),
            CMD_SEND_PATH_DISCOVERY_REQ => self.cmd_send_path_discovery(d, sys),
            CMD_SEND_TELEMETRY_REQ => self.cmd_send_telemetry_req(d, sys),
            CMD_SEND_BINARY_REQ => self.cmd_send_binary_req(d, sys),
            CMD_HAS_CONNECTION => {
                if d.len() > PUB_KEY_SIZE {
                    let k = key_at(d, 1);
                    if self.chat(sys, |_, c| c.has_connection_to(&k)) {
                        self.h().ok();
                    } else {
                        self.h().err(ERR_CODE_NOT_FOUND);
                    }
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_LOGOUT => {
                if d.len() > PUB_KEY_SIZE {
                    let k = key_at(d, 1);
                    self.chat(sys, |_, c| c.stop_connection(&k));
                }
                self.h().ok();
            }
            CMD_GET_CHANNEL => self.cmd_get_channel(d),
            CMD_SET_CHANNEL => self.cmd_set_channel(d, sys),
            // No signing over an untrusted link (TCP): the node's key would sign for anyone on
            // the LAN, and the sign buffer is shared with the other links.
            CMD_SIGN_START | CMD_SIGN_DATA | CMD_SIGN_FINISH if self.rx_untrusted => {
                self.h().reply(&[RESP_CODE_DISABLED]);
            }
            // Signing replies go to the asking (trusted) app only: another app, a TCP client
            // above all, never sees a signature or the signing session's progress.
            CMD_SIGN_START => {
                self.sign.clear();
                self.sign.active = true;
                let f = SignStart {
                    reserved: 0,
                    max_len: MAX_SIGN_DATA_LEN as u32,
                };
                let mut b = [0u8; SignStart::LEN];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply_secret(&b[..n]);
            }
            CMD_SIGN_DATA => {
                if self.sign.active && d.len() > 1 {
                    let chunk = &d[1..];
                    let at = self.sign.len;
                    if at + chunk.len() <= MAX_SIGN_DATA_LEN {
                        self.sign.buf[at..at + chunk.len()].copy_from_slice(chunk);
                        self.sign.len += chunk.len();
                        self.h().reply_secret(&[RESP_CODE_OK]);
                    } else {
                        self.h().reply_secret(&[RESP_CODE_ERR, ERR_CODE_TABLE_FULL]);
                    }
                } else {
                    self.h().reply_secret(&[RESP_CODE_ERR, ERR_CODE_BAD_STATE]);
                }
            }
            CMD_SIGN_FINISH => {
                if self.sign.active && self.sign.len > 0 {
                    // The whole collected message: the prefix can be split over chunks.
                    if sign_guard::is_reserved(&self.sign.buf[..self.sign.len]) {
                        self.h()
                            .reply_secret(&[RESP_CODE_ERR, ERR_CODE_ILLEGAL_ARG]);
                    } else {
                        let sig = self.mesh.self_id().sign(&self.sign.buf[..self.sign.len]);
                        let mut rsp = [0u8; 65];
                        rsp[0] = RESP_CODE_SIGNATURE;
                        rsp[1..].copy_from_slice(&sig);
                        self.h().reply_secret(&rsp);
                    }
                    self.sign.clear();
                } else {
                    self.h().reply_secret(&[RESP_CODE_ERR, ERR_CODE_BAD_STATE]);
                }
            }
            CMD_SEND_TRACE_PATH => self.cmd_send_trace(d, sys),
            // On the handheld the PIN is set on its own screen only: a peer that could change it
            // could also make its own pairing look like one made under a PIN of the user's.
            #[cfg(feature = "handheld-pin")]
            CMD_SET_DEVICE_PIN => {
                self.h().reply(&[RESP_CODE_DISABLED]);
            }
            // The Bluetooth PIN is not changed over an untrusted link (TCP): it would let someone
            // on the LAN pair a trusted link.
            #[cfg(not(feature = "handheld-pin"))]
            CMD_SET_DEVICE_PIN if self.rx_untrusted => {
                self.h().reply(&[RESP_CODE_DISABLED]);
            }
            #[cfg(not(feature = "handheld-pin"))]
            CMD_SET_DEVICE_PIN => {
                if d.len() >= 5 {
                    let pin = le32(d, 1);
                    if pin == 0 || (100_000..=999_999).contains(&pin) {
                        self.h().prefs.ble_pin = pin;
                        fx.save |= SaveMask::PREFS;
                        self.h().ok();
                    } else {
                        self.h().err(ERR_CODE_ILLEGAL_ARG);
                    }
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_GET_CUSTOM_VARS => self.cmd_get_custom_vars(sys),
            CMD_SET_CUSTOM_VAR => self.cmd_set_custom_var(d, sys, fx),
            CMD_GET_ADVERT_PATH => {
                let h = self.h();
                if d.len() >= 2 + 7 {
                    match h.find_advert_path(&d[2..9]).copied() {
                        Some(ap) => {
                            let n = path_byte_len(ap.path_len).unwrap_or(0);
                            let f = AdvertPath {
                                recv_timestamp: ap.recv_timestamp,
                                path_len: ap.path_len,
                                path: &ap.path[..n],
                            };
                            let mut b = [0u8; 6 + MAX_PATH_SIZE];
                            let n = f.encode(&mut b).unwrap_or(0);
                            h.reply(&b[..n]);
                        }
                        None => h.err(ERR_CODE_NOT_FOUND),
                    }
                } else {
                    h.err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_GET_STATS => self.cmd_get_stats(d, sys),
            // Not over an untrusted link (TCP): the reset brings back the default Bluetooth PIN
            // and erases the bonds.
            CMD_FACTORY_RESET if self.rx_untrusted => {
                self.h().reply(&[RESP_CODE_DISABLED]);
            }
            CMD_FACTORY_RESET => {
                if d.len() >= 6 && &d[1..6] == b"reset" {
                    fx.factory_reset = true;
                    fx.reboot = Some(RebootKind::Normal);
                    self.h().ok();
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_SET_FLOOD_SCOPE_KEY => {
                let h = self.h();
                if d.len() >= 2 && d[1] == 0 {
                    h.send_scope.key = [0; 16];
                    if d.len() >= 2 + 16 {
                        h.send_scope.key.copy_from_slice(&d[2..18]);
                    }
                    h.send_scope_force_unscoped = false;
                    h.ok();
                } else if d.len() == 2 && d[1] == 1 {
                    h.send_scope_force_unscoped = true;
                    h.send_scope.key = [0; 16];
                    h.ok();
                } else {
                    h.err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_SET_DEFAULT_FLOOD_SCOPE => {
                let h = self.h();
                if d.len() >= 1 + 31 + 16 {
                    let n = c_str(&d[1..32]).len();
                    if n > 0 && n < 31 {
                        h.prefs.default_scope_name = [0; 31];
                        h.prefs.default_scope_name[..n].copy_from_slice(&d[1..1 + n]);
                        h.prefs.default_scope_key.copy_from_slice(&d[32..48]);
                        fx.save |= SaveMask::PREFS;
                        h.ok();
                    } else {
                        h.err(ERR_CODE_ILLEGAL_ARG);
                    }
                } else {
                    h.prefs.default_scope_name = [0; 31];
                    h.prefs.default_scope_key = [0; 16];
                    fx.save |= SaveMask::PREFS;
                    h.ok();
                }
            }
            CMD_GET_DEFAULT_FLOOD_SCOPE => {
                let h = self.h();
                let mut rsp = [0u8; 1 + 31 + 16];
                rsp[0] = RESP_CODE_DEFAULT_FLOOD_SCOPE;
                if h.prefs.default_scope_name[0] != 0 {
                    rsp[1..32].copy_from_slice(&h.prefs.default_scope_name);
                    rsp[32..].copy_from_slice(&h.prefs.default_scope_key);
                    h.reply(&rsp);
                } else {
                    h.reply(&rsp[..1]);
                }
            }
            CMD_SEND_CONTROL_DATA => {
                if d.len() >= 2 && d[1] & 0x80 != 0 {
                    let ok = self.chat(sys, |_, c| {
                        let m = c.mesh();
                        match m.create_control_data(&d[1..]) {
                            Some(p) => {
                                m.send_zero_hop(p, None, 0);
                                true
                            }
                            None => false,
                        }
                    });
                    if ok {
                        self.h().ok();
                    } else {
                        self.h().err(ERR_CODE_TABLE_FULL);
                    }
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            CMD_SET_AUTOADD_CONFIG => {
                if d.len() >= 2 {
                    let p = &mut self.h().prefs;
                    p.autoadd_config = d[1];
                    if d.len() >= 3 {
                        p.autoadd_max_hops = d[2].min(64);
                    }
                    fx.save |= SaveMask::PREFS;
                }
                self.h().ok();
            }
            CMD_GET_AUTOADD_CONFIG => {
                let p = &self.h().prefs;
                let f = AutoAddConfig {
                    config: p.autoadd_config,
                    max_hops: p.autoadd_max_hops,
                };
                let mut b = [0u8; AutoAddConfig::LEN];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            CMD_GET_ALLOWED_REPEAT_FREQ => {
                let mut b = [0u8; MAX_FRAME_SIZE];
                let n = encode_allowed_repeat_freq(&OFFGRID_FREQ_RANGES, &mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            CMD_SEND_RAW_PACKET => {
                if d.len() >= 4 {
                    let r = self.chat(sys, |_, c| {
                        let m = c.mesh();
                        let h = m.obtain_new_packet()?;
                        if try_parse_packet(m.packet_mut(&h), &d[2..]) {
                            m.send_packet(h, d[1], 0);
                            Some(true)
                        } else {
                            m.release(h);
                            Some(false)
                        }
                    });
                    match r {
                        Some(true) => self.h().ok(),
                        Some(false) => self.h().err(ERR_CODE_ILLEGAL_ARG),
                        None => self.h().err(ERR_CODE_TABLE_FULL),
                    }
                } else {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            _ => return false,
        }
        true
    }

    fn cmd_device_query(&mut self, d: &[u8]) {
        let cfg = *self.cfg.get();
        let untrusted = self.rx_untrusted;
        let h = self.h();
        if d.len() < 2 {
            h.err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        h.app_target_ver = d[1];
        let real = C.saturating_sub(meshcore::chat::MAX_ANON_CONTACTS);
        let f = DeviceInfo {
            firmware_ver_code: FIRMWARE_VER_CODE,
            max_contacts_div2: (real / 2).min(255) as u8,
            max_group_channels: CH.min(255) as u8,
            // Not over an untrusted link (TCP): with the PIN, someone on the LAN could pair.
            ble_pin: if untrusted {
                0
            } else if h.prefs.ble_pin != 0 {
                h.prefs.ble_pin
            } else {
                DEFAULT_BLE_PIN
            },
            build_date: fixed(cfg.build_date),
            manufacturer: fixed(cfg.manufacturer),
            version: fixed(crate::version::device_info_text(cfg.firmware_version)),
            repeat_enabled: u8::from(offgrid_active(&h.prefs)),
            path_hash_mode: h.prefs.path_hash_mode,
        };
        // The handheld reports the PIN on no link: it shows it on its own screen.
        #[cfg(feature = "handheld-pin")]
        let f = DeviceInfo { ble_pin: 0, ..f };
        let mut b = [0u8; DeviceInfo::LEN];
        let n = f.encode(&mut b).unwrap_or(0);
        if untrusted {
            // The PIN is zeroed: a copy to the other apps gives nothing away.
            h.reply(&b[..n]);
        } else {
            // It holds the PIN: to the asking (trusted) app only, never a copy to another app
            // (a TCP client on the LAN could pair with it). Each app gets its own answer when it
            // sends `CMD_DEVICE_QUERY`, so the others lose nothing.
            h.reply_secret(&b[..n]);
        }
        zeroize::Zeroize::zeroize(&mut b);
    }

    fn cmd_app_start(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 8 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        // The session reset for a transport with no disconnect event. The contact dump, the
        // message sync and the signing state are shared with the other links: a TCP client
        // (which cannot sign) ends only a dump it asked for itself, and must not abort a
        // Bluetooth app's dump, sync or signing session, nor drop its held v-contact confirm.
        let untrusted = self.rx_untrusted;
        if !untrusted || self.iter.client == sys.link.reply_target() {
            self.end_iteration();
        }
        if !untrusted {
            self.sign.clear();
            let now = sys.env.ms.millis();
            let h = self.h();
            h.sync_pending = false;
            h.hold_msgwait = true;
            h.hold_expiry = Some(now.wrapping_add(MSGWAIT_HOLD_MAX_MS));
        }
        let pub_key = self.mesh.self_id().identity().pub_key;
        // A held confirm belongs to the previous session: the new app never sent its message.
        if !self.rx_untrusted {
            self.vc.drop_confirm();
        }
        // An app-side delete hides the v-contact for its session only; this is the boundary.
        self.vc.hidden = false;
        // A time source may already have run: activate and flush for this session.
        self.vc_clock_synced(sys);
        // Re-stamped once per session, before the contact sync that follows. No push.
        let rtc_now = sys.env.rtc.now();
        if self.vc.ready(self.vc_enabled()) && self.clock_valid(rtc_now) {
            self.vc.lastmod = rtc_now;
        }
        let h = self.h();
        let p = &h.prefs;
        let f = SelfInfo {
            adv_type: meshcore::advert::ADV_TYPE_CHAT,
            tx_power_dbm: p.tx_power_dbm as u8,
            max_tx_power: MAX_LORA_TX_POWER as u8,
            pub_key,
            lat: (p.node_lat * 1_000_000.0) as i32,
            lon: (p.node_lon * 1_000_000.0) as i32,
            multi_acks: p.multi_acks,
            advert_loc_policy: p.advert_loc_policy,
            telemetry_modes: (p.telemetry_mode_env << 4)
                | (p.telemetry_mode_loc << 2)
                | p.telemetry_mode_base,
            manual_add_contacts: p.manual_add_contacts,
            freq_khz: (p.freq * 1000.0) as u32,
            bw_hz: (p.bw * 1000.0) as u32,
            sf: p.sf,
            cr: p.cr,
            name: c_str(&p.node_name[..p.node_name.len() - 1]),
        };
        let mut b = [0u8; MAX_FRAME_SIZE];
        let n = f.encode(&mut b).unwrap_or(0);
        h.reply(&b[..n]);
    }

    fn cmd_run_cli(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        if d.len() < 2 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let line = c_str(&d[1..]);
        let mut reply = self.run_cli(line, 0, CliSource::App, sys, fx);
        let secret = self.cli_secret;
        // `handleCommand` is false for an empty reply; the request tag stays in front.
        let trimmed = &line[line.iter().take_while(|&&b| b == b' ').count()..];
        let tag = if trimmed.len() > 4 && trimmed[2] == b'|' {
            3
        } else {
            0
        };
        if reply.len() <= tag {
            let _ = reply.0.push_str("Unknown command");
        }
        let mut rsp = Zeroizing::new([0u8; MAX_FRAME_SIZE]);
        rsp[0] = RESP_CODE_CLI_REPLY;
        let n = reply.len().min(MAX_FRAME_SIZE - 1);
        rsp[1..1 + n].copy_from_slice(&reply.as_bytes()[..n]);
        if secret {
            self.h().reply_secret(&rsp[..1 + n]);
        } else {
            self.h().reply(&rsp[..1 + n]);
        }
    }

    fn cmd_send_txt_msg(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 14 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let txt_type = d[1];
        let attempt = d[2];
        let msg_ts = le32(d, 3);
        let prefix = &d[7..13];
        let text = c_str(&d[13..d.len().min(13 + MAX_TEXT_LEN)]);
        let now = sys.env.ms.millis();
        self.chat(sys, |h, c| {
            let Some(key) = find_key(c, prefix) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            #[cfg(any(test, feature = "ui-tap"))]
            h.ui_sent.take_last();
            let r = match txt_type {
                TXT_TYPE_PLAIN => c.send_message(h, &key, msg_ts, attempt, text),
                TXT_TYPE_CLI_DATA | TXT_TYPE_CLI_COMMAND => {
                    // The node's clock, not the app's timestamp.
                    let ts = c.unique_time();
                    c.send_command_data(h, &key, ts, attempt, txt_type, text)
                }
                _ => {
                    h.err(ERR_CODE_UNSUPPORTED_CMD);
                    return;
                }
            };
            match r {
                Ok(s) => {
                    if s.token != 0 {
                        // A direct text records the route it went over (the contact's stored
                        // one, as it is now), so its ACK or its miss counts for that route.
                        let route = match s.route {
                            SendRoute::Direct => c
                                .tables()
                                .lookup_contact_by_pub_key(&key, PUB_KEY_SIZE)
                                .map_or(AckRoute::Flood, |ct| AckRoute::Direct {
                                    route_fp: route_fingerprint(&ct.out_path, ct.out_path_len),
                                    wait_ms: s.est_timeout_ms,
                                }),
                            SendRoute::Flood => AckRoute::Flood,
                        };
                        h.add_pending_ack(s.token, key, route, now);
                    }
                    #[cfg(any(test, feature = "ui-tap"))]
                    let hash = h.ui_sent.take_last();
                    // Plain text only: a CLI exchange is not a chat message.
                    #[cfg(any(test, feature = "ui-tap"))]
                    if txt_type == TXT_TYPE_PLAIN {
                        let mut to = [0u8; 6];
                        to.copy_from_slice(&key[..6]);
                        h.ui_tap.push_sent(&crate::ui_tap::TapSent {
                            to: crate::ui_tap::TapFrom::Contact(to),
                            origin: crate::ui_tap::TapOrigin::App,
                            ts: msg_ts,
                            attempt,
                            ack: s.token,
                            timeout_ms: s.est_timeout_ms,
                            flood: s.route == SendRoute::Flood,
                            hash,
                            text,
                        });
                    }
                    sent(h, &s, s.token);
                }
                Err(_) => h.err(ERR_CODE_TABLE_FULL),
            }
        });
    }

    fn cmd_send_channel_txt(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        // MeshCore 1.19: 7 bytes is code, type, channel and timestamp with an empty text, which
        // is sent; a shorter frame is no command of this kind at all.
        if d.len() < 7 {
            self.h().err(ERR_CODE_UNSUPPORTED_CMD);
            return;
        }
        let (txt_type, idx, ts, text) = (d[1], usize::from(d[2]), le32(d, 3), &d[7..]);
        if txt_type != TXT_TYPE_PLAIN {
            self.h().err(ERR_CODE_UNSUPPORTED_CMD);
            return;
        }
        self.chat(sys, |h, c| {
            let Some(ch) = c.tables().channel(idx).map(|x| x.channel.clone()) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            let name = h.prefs.node_name;
            #[cfg(any(test, feature = "ui-tap"))]
            let used = c.tables().channel(idx).is_some_and(|x| !x.is_empty_slot());
            #[cfg(any(test, feature = "ui-tap"))]
            h.ui_sent.take_last();
            if c.send_group_message(h, ts, &ch, &name, text).is_ok() {
                // A send to an unused slot (the radio takes it, as upstream) is no chat message.
                #[cfg(any(test, feature = "ui-tap"))]
                if used {
                    h.ui_tap.push_sent(&crate::ui_tap::TapSent {
                        to: crate::ui_tap::TapFrom::Channel(d[2]),
                        origin: crate::ui_tap::TapOrigin::App,
                        ts,
                        attempt: 0,
                        ack: 0,
                        timeout_ms: 0,
                        flood: false,
                        hash: h.ui_sent.take_last(),
                        text,
                    });
                }
                h.ok();
            } else {
                // As upstream: a bad channel and a failed send answer alike.
                h.err(ERR_CODE_NOT_FOUND);
            }
        });
    }

    fn cmd_send_channel_data(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 5 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let idx = usize::from(d[1]);
        let path_len = d[2];
        let path_bytes = if path_len == OUT_PATH_UNKNOWN {
            0
        } else {
            match path_byte_len(path_len) {
                Some(n) => n,
                None => {
                    self.h().err(ERR_CODE_ILLEGAL_ARG);
                    return;
                }
            }
        };
        let mut i = 3;
        if i + path_bytes + 2 > d.len() {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let mut path = [0u8; MAX_PATH_SIZE];
        path[..path_bytes].copy_from_slice(&d[i..i + path_bytes]);
        i += path_bytes;
        let data_type = u16::from_le_bytes([d[i], d[i + 1]]);
        let payload = &d[i + 2..];
        self.chat(sys, |h, c| {
            let Some(ch) = c.tables().channel(idx).map(|x| x.channel.clone()) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            if data_type == DATA_TYPE_RESERVED || payload.len() > MAX_GROUP_DATA_LENGTH {
                h.err(ERR_CODE_ILLEGAL_ARG);
            } else if c
                .send_group_data(h, &ch, &path, path_len, data_type, payload)
                .is_ok()
            {
                h.ok();
            } else {
                h.err(ERR_CODE_TABLE_FULL);
            }
        });
    }

    fn cmd_get_contacts(&mut self, d: &[u8]) {
        if self.iter.active {
            self.h().err(ERR_CODE_BAD_STATE);
            return;
        }
        let since = if d.len() >= 5 { le32(d, 1) } else { 0 };
        let (num, mut total) = {
            let t = self.zc.inner_mut().tables();
            let c = t.contacts();
            (
                c.len(),
                c.iter().filter(|c| c.adv_type != ADV_TYPE_NONE).count(),
            )
        };
        // The v-contact follows the table as a virtual last entry, once activated.
        let vc = self.vc.ready(self.vc_enabled());
        total += usize::from(vc);
        let mut b = [0u8; ContactsStart::LEN];
        let n = ContactsStart {
            count: total as u32,
        }
        .encode(&mut b)
        .unwrap_or(0);
        // The dump is for the asking app alone: another app never sees part of it.
        self.h().reply_private(&b[..n]);
        self.iter = super::ContactIter {
            active: true,
            idx: 0,
            num,
            lastmod: 0,
            since,
            vc,
            // Set by the receive loop, which knows the link.
            client: None,
        };
        self.h().iter_active = true;
    }

    fn cmd_reset_path(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 1 + PUB_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let k = key_at(d, 1);
        let now = sys.env.ms.millis();
        let t = &mut self.zc.inner_mut().tables();
        if t.reset_path(&k) {
            // The app gave up on the route: it is no longer held (ZephCore 1.19.0).
            self.h().route_hold.release(&k);
            self.h().mark_contacts_dirty(now, true);
            self.h().ok();
        } else {
            self.h().err(ERR_CODE_NOT_FOUND);
        }
    }

    fn cmd_add_update_contact(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        const MIN: usize = 1 + PUB_KEY_SIZE + 3 + MAX_PATH_SIZE + 32 + 4;
        // A small-order key (the all-zero one among them) gives an all-zero ECDH secret.
        if d.len() < MIN || Identity::new(key_at(d, 1)).is_small_order() {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let mut c = ContactInfo::new(Identity::new(key_at(d, 1)));
        let mut i = 1 + PUB_KEY_SIZE;
        c.adv_type = d[i];
        c.flags = d[i + 1];
        // Over an untrusted link (TCP) the remote-CLI permission cannot be granted: the flag
        // keeps its stored value (off for a new contact).
        let keep_remote_cli = self.rx_untrusted;
        c.out_path_len = d[i + 2];
        i += 3;
        c.out_path.copy_from_slice(&d[i..i + MAX_PATH_SIZE]);
        i += MAX_PATH_SIZE;
        c.name.copy_from_slice(&d[i..i + 32]);
        c.name[31] = 0;
        i += 32;
        c.last_advert_timestamp = le32(d, i);
        i += 4;
        c.lastmod = sys.env.rtc.now();
        if d.len() >= i + 8 {
            c.gps_lat = le32(d, i) as i32;
            c.gps_lon = le32(d, i + 4) as i32;
            i += 8;
            if d.len() >= i + 4 {
                c.lastmod = le32(d, i);
            }
        }
        let now = sys.env.ms.millis();
        let mut skipped = false;
        let ok = self.chat(sys, |h, x| {
            let n = x.tables().num_contacts();
            let full = !h.contacts_room(n)
                || n >= x
                    .tables()
                    .capacity()
                    .saturating_sub(meshcore::chat::MAX_ANON_CONTACTS);
            if let Some(e) = x
                .tables()
                .lookup_contact_by_pub_key(&c.id.pub_key, PUB_KEY_SIZE)
            {
                // The stored advert timestamp is the replay guard of adverts: the app may raise
                // it, never lower it.
                c.last_advert_timestamp = c.last_advert_timestamp.max(e.last_advert_timestamp);
                if keep_remote_cli {
                    c.flags =
                        (c.flags & !CONTACT_FLAG_REMOTE_CLI) | (e.flags & CONTACT_FLAG_REMOTE_CLI);
                }
                // How far the room server's posts have been read is not in the app's frame. With 0
                // the room would send its old posts again.
                c.sync_since = e.sync_since;
                *e = c;
                true
            } else if full && VContact::looks_like(&c) {
                // Another node's v-contact from a restored backup: the MeshCore app exports
                // it as a contact, and a full node's backup has one entry more than the
                // table holds. The app stops a restore at the first refusal, so a contact
                // that is never useful here is accepted without being stored (and without
                // overwriting the oldest contact).
                skipped = true;
                true
            } else if !h.contacts_room(n) {
                false // the file could no longer be saved
            } else {
                if keep_remote_cli {
                    c.flags &= !CONTACT_FLAG_REMOTE_CLI;
                }
                let added = x.add_contact(h, c);
                h.known_contacts = x.tables().num_contacts();
                added
            }
        });
        if ok {
            if !skipped {
                self.h().mark_contacts_dirty(now, true);
            }
            self.h().ok();
        } else {
            self.h().err(ERR_CODE_TABLE_FULL);
        }
    }

    /// `CMD_IMPORT_CONTACT`: the argument length first, then the room check only for a key
    /// that is not a contact yet (as `cmd_add_update_contact`).
    fn cmd_import_contact(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() <= 2 + 32 + 64 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        // The advert's public key is its first payload bytes; a packet that does not parse is
        // refused by `import_contact` below.
        let mut pkt = Packet::new();
        let key = pkt
            .read_from(&d[1..])
            .ok()
            .and_then(|()| pkt.payload.first_chunk::<PUB_KEY_SIZE>().copied());
        let ok = self.chat(sys, |h, x| {
            let known = key.is_some_and(|k| {
                x.tables()
                    .lookup_contact_by_pub_key(&k, PUB_KEY_SIZE)
                    .is_some()
            });
            if !known && !h.contacts_room(x.tables().num_contacts()) {
                return Err(ERR_CODE_TABLE_FULL);
            }
            if x.import_contact(&d[1..]) {
                Ok(())
            } else {
                Err(ERR_CODE_ILLEGAL_ARG)
            }
        });
        match ok {
            Ok(()) => {
                let now = sys.env.ms.millis();
                self.h().mark_contacts_dirty(now, true);
                self.h().ok();
            }
            Err(code) => self.h().err(code),
        }
    }

    fn cmd_remove_contact(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 1 + PUB_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let k = key_at(d, 1);
        let now = sys.env.ms.millis();
        if self
            .zc
            .inner_mut()
            .tables()
            .remove_contact(&Identity::new(k))
        {
            let h = self.h();
            // `deleteBlobByKey` is a stub in ZephCore: the slot is reused by a later advert.
            h.mark_contacts_dirty(now, true);
            // Its crypto policy goes with it, so the slot is free for another peer.
            #[cfg(feature = "crypto-v2")]
            h.crypto.remove(
                super::crypto_pol::PeerKind::Contact,
                &super::crypto_pol::contact_key(&k),
            );
            h.ok();
        } else {
            self.h().err(ERR_CODE_NOT_FOUND);
        }
    }

    /// `CMD_SHARE_CONTACT`: needs the stored advert, which lives in flash. The command is
    /// completed by [`finish_blob_op`](Self::finish_blob_op) on the step after the driver read it.
    fn cmd_share_contact(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        if d.len() < 1 + PUB_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let k = key_at(d, 1);
        if self
            .zc
            .inner_mut()
            .tables()
            .contact_index(&k, PUB_KEY_SIZE)
            .is_none()
        {
            self.h().err(ERR_CODE_NOT_FOUND);
            return;
        }
        let now = sys.env.ms.millis();
        fx.blob_read = Some(self.h().blob_io.begin(BlobOp::Share, &k, now));
    }

    fn cmd_get_contact_by_key(&mut self, d: &[u8]) {
        if d.len() < 1 + PUB_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let f = {
            let mut t = self.zc.inner_mut().tables();
            t.lookup_contact_by_pub_key(&d[1..33], PUB_KEY_SIZE)
                .map(|c| contact_frame(RESP_CODE_CONTACT, c))
        };
        match f {
            Some(f) => {
                let mut b = [0u8; ContactFrame::LEN];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            None => self.h().err(ERR_CODE_NOT_FOUND),
        }
    }

    fn cmd_export_contact(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        let mut rsp = [0u8; MAX_TRANS_UNIT + 1];
        rsp[0] = RESP_CODE_EXPORT_CONTACT;
        if d.len() < 1 + PUB_KEY_SIZE {
            // This node's own advert.
            let n = self.chat(sys, |h, c| {
                let name = h.prefs.node_name;
                let loc = (h.prefs.advert_loc_policy != 0)
                    .then_some((h.prefs.node_lat, h.prefs.node_lon));
                let pkt = c.create_self_advert(&name, loc)?;
                let m = c.mesh();
                m.packet_mut(&pkt).header |= ROUTE_TYPE_FLOOD;
                let mut raw = [0u8; MAX_TRANS_UNIT];
                let n = m.packet(&pkt).write_to(&mut raw);
                m.release(pkt);
                rsp[1..1 + n].copy_from_slice(&raw[..n]);
                Some(n)
            });
            match n {
                Some(n) => {
                    let n = (n + 1).min(MAX_FRAME_SIZE);
                    self.h().reply(&rsp[..n]);
                }
                None => self.h().err(ERR_CODE_TABLE_FULL),
            }
            return;
        }
        let k = key_at(d, 1);
        if self
            .zc
            .inner_mut()
            .tables()
            .contact_index(&k, PUB_KEY_SIZE)
            .is_none()
        {
            self.h().err(ERR_CODE_NOT_FOUND);
            return;
        }
        let now = sys.env.ms.millis();
        fx.blob_read = Some(self.h().blob_io.begin(BlobOp::Export, &k, now));
    }

    /// Completes the pending share or export once the driver has read the advert (or the wait
    /// timed out): the replies are those of the all-RAM version, `ERR_CODE_NOT_FOUND` for a
    /// share and `ERR_CODE_BAD_STATE` for an export when no advert is stored.
    pub(super) fn finish_blob_op(&mut self, sys: &mut Sys<'_>) {
        let op = self.h().blob_io.op();
        let k = *self.h().blob_io.key();
        match op {
            BlobOp::None => return,
            BlobOp::Share => {
                let ok = self.mesh.with_ctx(&mut self.zc, &mut sys.env, |zc, m| {
                    let chat = zc.inner_mut();
                    chat.tables().contact_index(&k, PUB_KEY_SIZE).is_some()
                        && chat.share_contact_zero_hop(m, &k)
                });
                if ok {
                    self.h().ok();
                } else {
                    self.h().err(ERR_CODE_NOT_FOUND);
                }
            }
            BlobOp::Export => {
                let mut rsp = [0u8; MAX_TRANS_UNIT + 1];
                rsp[0] = RESP_CODE_EXPORT_CONTACT;
                let chat = self.zc.inner_mut();
                let n = if chat.tables().contact_index(&k, PUB_KEY_SIZE).is_some() {
                    chat.export_contact(&k, &mut rsp[1..MAX_FRAME_SIZE])
                } else {
                    0
                };
                if n > 0 {
                    self.h().reply(&rsp[..1 + n]);
                } else {
                    self.h().err(ERR_CODE_BAD_STATE);
                }
            }
        }
        self.h().blob_io.clear();
    }

    fn cmd_sync_next(&mut self, sys: &mut Sys<'_>) {
        let now = sys.env.ms.millis();
        let client = sys.link.reply_target();
        // The reply is the next frame the link gets: commands are read only with no reply waiting.
        let would_drop = sys.link.would_drop_reply();
        let h = self.h();
        h.last_sync_req_ms = now;
        // Asking for the next one acknowledges the previous one, unless the client that got it
        // has left: nobody can say that it arrived, so this client gets it again. The TCP link
        // hands a repeated request over only once the previous answer is in the socket.
        if h.sync_pending {
            if crate::link::has_client(&mut *sys.link, h.sync_client) {
                h.offline.confirm();
            }
            h.sync_pending = false;
        }
        let mut buf = [0u8; MAX_FRAME_SIZE];
        let peeked = h.offline.peek().map(|m| {
            buf[..m.len()].copy_from_slice(m);
            m.len()
        });
        match peeked {
            // The asking app would never see it, and its next request would delete it. Nothing is
            // sent, not even the copies to the other apps, which would get it again when this app
            // asks again.
            Some(_) if would_drop => {}
            Some(n) => {
                if h.reply(&buf[..n]) {
                    h.sync_pending = true; // confirmed by the next request, kept on disconnect
                    h.sync_client = client;
                }
            }
            None => {
                if !h.reply(&[RESP_CODE_NO_MORE_MESSAGES]) {
                    return;
                }
                h.hold_msgwait = false;
                h.hold_expiry = None;
                if !h.offline.is_empty() {
                    h.push_msg_waiting(now);
                }
                // ZephCore: zephcore_ble_conn_params_ready() after PACKET_NO_MORE_MSGS.
                sys.link.sync_finished();
            }
        }
    }

    fn cmd_set_radio_params(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        if d.len() < 11 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let freq = le32(d, 1); // kHz
        let bw = le32(d, 5); // Hz
        let (sf, cr) = (d[9], d[10]);
        let repeat = d.get(11).copied().unwrap_or(0);
        let (bw_max, radio) = {
            let b = &self.cfg.get().build;
            (b.bw_max_khz, b.radio_kind)
        };
        let h = self.h();
        if repeat != 0 && !is_offgrid_freq_khz(freq) {
            h.err(ERR_CODE_ILLEGAL_ARG);
        } else if freq >= (RADIO_FREQ_MIN_MHZ * 1000.0) as u32
            && freq <= (RADIO_FREQ_MAX_MHZ * 1000.0) as u32
            && radio_freq_valid(freq as f32 / 1000.0, radio)
            && radio_bw_valid(bw as f32 / 1000.0, bw_max, radio)
            && (5..=12).contains(&sf)
            && (5..=8).contains(&cr)
        {
            let p = &mut h.prefs;
            p.freq = freq as f32 / 1000.0;
            p.bw = bw as f32 / 1000.0;
            p.sf = sf;
            p.cr = cr;
            p.client_repeat = repeat;
            offgrid_freq_edited(p);
            fx.save |= SaveMask::PREFS;
            let p = p.clone();
            apply_radio(&p, sys);
            // An app preset is deliberate and applied live: transmit is on from here.
            self.tx.mark_configured();
            self.publish_tx_gate(sys);
            self.h().ok();
        } else {
            h.err(ERR_CODE_ILLEGAL_ARG);
        }
    }

    fn cmd_import_private_key(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        if !self.key_import || self.rx_untrusted {
            self.h().reply(&[RESP_CODE_DISABLED]);
            return;
        }
        if d.len() < 1 + PRV_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let mut prv = Zeroizing::new([0u8; PRV_KEY_SIZE]);
        prv.copy_from_slice(&d[1..1 + PRV_KEY_SIZE]);
        if !LocalIdentity::validate_private_key(&prv) {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        match LocalIdentity::import(&prv[..]) {
            Ok(id) => {
                // The v-contact key derives from the identity: the app drops the old one (its
                // key, so before the switch), then gets the new one.
                let vc_was_on = self.vc_enabled();
                if vc_was_on {
                    self.vc_push_deleted();
                }
                // Contact secrets belong to the old key; ChatMesh drops them when the mesh
                // identity changes.
                self.staged_identity = Some(duplicate_identity(&id));
                #[cfg(any(test, feature = "ui-tap"))]
                self.zc
                    .inner_mut()
                    .handler_mut()
                    .note_identity(self.mesh.self_id(), &id);
                self.mesh.set_self_id(id);
                fx.save |= SaveMask::IDENTITY;
                // Not activated: stamped and pushed now with a valid clock, else at the next
                // time source.
                self.vc.rekey(self.mesh.self_id());
                // A different contact for the app: the old flags do not carry over.
                if self.prefs().v_contact_flags != 0 {
                    self.h().prefs.v_contact_flags = 0;
                    fx.save |= SaveMask::PREFS;
                }
                if vc_was_on {
                    let now = sys.env.rtc.now();
                    self.vc_push_advert(now);
                }
                self.h().ok();
            }
            Err(_) => self.h().err(ERR_CODE_ILLEGAL_ARG),
        }
    }

    fn cmd_send_raw_data(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 6 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let path_len = d[1];
        let Some(bytes) = path_byte_len(path_len) else {
            self.h().err(ERR_CODE_UNSUPPORTED_CMD); // flood mode not supported
            return;
        };
        let i = 2;
        if i + bytes > d.len() || i + bytes + 4 > d.len() {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let path = &d[i..i + bytes];
        let payload = &d[i + bytes..];
        let ok = self.chat(sys, |_, c| {
            let m = c.mesh();
            match m.create_raw_data(payload) {
                Some(p) => {
                    m.send_direct(p, path, path_len, 0);
                    true
                }
                None => false,
            }
        });
        if ok {
            self.h().ok();
        } else {
            self.h().err(ERR_CODE_TABLE_FULL);
        }
    }

    fn cmd_send_login(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 1 + PUB_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let pw = &d[33..d.len().min(33 + 63)];
        self.chat(sys, |h, c| {
            let Some(key) = find_key(c, &d[1..33]) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            match c.send_login(h, &key, pw) {
                Ok(s) => {
                    h.pending = Default::default();
                    h.pending.login = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
                    let tag = h.pending.login;
                    sent(h, &s, tag);
                }
                Err(_) => h.err(ERR_CODE_TABLE_FULL),
            }
        });
    }

    fn cmd_send_anon_req(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        // A small-order key: an all-zero ECDH secret, and the all-zero key would take an anon
        // slot.
        if d.len() < 1 + PUB_KEY_SIZE + 1 || Identity::new(key_at(d, 1)).is_small_order() {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let k = key_at(d, 1);
        self.chat(sys, |h, c| {
            let mut key = find_key(c, &k);
            if key.is_none() {
                // A transient contact for a key not in the table (v13+); never saved or synced.
                let mut anon = ContactInfo::new(Identity::new(k));
                anon.out_path_len = 0;
                anon.adv_type = ADV_TYPE_NONE;
                anon.lastmod = c.mesh().rtc().now();
                if c.add_contact(h, anon) {
                    key = find_key(c, &k);
                }
            }
            let Some(key) = key else {
                h.err(ERR_CODE_TABLE_FULL);
                return;
            };
            match c.send_anon_req(h, &key, &d[33..]) {
                Ok(s) => {
                    h.pending = Default::default();
                    h.pending.req = s.token;
                    sent(h, &s, s.token);
                }
                Err(_) => h.err(ERR_CODE_BAD_STATE),
            }
        });
    }

    fn cmd_send_status_req(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 1 + PUB_KEY_SIZE {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        self.chat(sys, |h, c| {
            let Some(key) = find_key(c, &d[1..33]) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            match c.send_request(h, &key, REQ_TYPE_GET_STATUS) {
                Ok(s) => {
                    h.pending = Default::default();
                    h.pending.status = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
                    sent(h, &s, s.token);
                }
                Err(_) => h.err(ERR_CODE_BAD_STATE),
            }
        });
    }

    fn cmd_send_path_discovery(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 2 + PUB_KEY_SIZE || d[1] != 0 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        self.chat(sys, |h, c| {
            let Some(key) = find_key(c, &d[2..34]) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            // A telemetry request with only the base permission, flooded.
            let mut req = [0u8; 9];
            req[0] = REQ_TYPE_GET_TELEMETRY_DATA;
            req[1] = !TELEM_PERM_BASE;
            c.mesh().rng().fill_bytes(&mut req[5..]);
            let saved = c
                .tables()
                .lookup_contact_by_pub_key(&key, PUB_KEY_SIZE)
                .map(|x| core::mem::replace(&mut x.out_path_len, OUT_PATH_UNKNOWN));
            let r = c.send_request_data(h, &key, &req);
            if let (Some(s), Some(x)) = (
                saved,
                c.tables().lookup_contact_by_pub_key(&key, PUB_KEY_SIZE),
            ) {
                x.out_path_len = s;
            }
            match r {
                Ok(s) => {
                    h.pending = Default::default();
                    h.pending.discovery = s.token;
                    sent(h, &s, s.token);
                }
                Err(_) => h.err(ERR_CODE_BAD_STATE),
            }
        });
    }

    fn cmd_send_telemetry_req(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() == 4 {
            // Self telemetry, every permission.
            let pk = self.mesh.self_id().identity().pub_key;
            let h = self.h();
            let mut rsp = [0u8; 8 + MAX_PACKET_PAYLOAD - 4];
            rsp[0] = PUSH_CODE_TELEMETRY_RESPONSE;
            rsp[2..8].copy_from_slice(&pk[..6]);
            let n = h.self_telemetry(
                TELEM_PERM_BASE | TELEM_PERM_LOCATION | TELEM_PERM_ENVIRONMENT,
                &mut rsp[8..],
            );
            h.reply(&rsp[..(8 + n).min(MAX_FRAME_SIZE)]);
        } else if d.len() >= 4 + PUB_KEY_SIZE {
            self.chat(sys, |h, c| {
                let Some(key) = find_key(c, &d[4..36]) else {
                    h.err(ERR_CODE_NOT_FOUND);
                    return;
                };
                match c.send_request(h, &key, REQ_TYPE_GET_TELEMETRY_DATA) {
                    Ok(s) => {
                        h.pending = Default::default();
                        h.pending.telemetry = s.token;
                        sent(h, &s, s.token);
                    }
                    Err(_) => h.err(ERR_CODE_BAD_STATE),
                }
            });
        } else {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
        }
    }

    fn cmd_send_binary_req(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 1 + PUB_KEY_SIZE + 1 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        self.chat(sys, |h, c| {
            let Some(key) = find_key(c, &d[1..33]) else {
                h.err(ERR_CODE_NOT_FOUND);
                return;
            };
            match c.send_request_data(h, &key, &d[33..]) {
                Ok(s) => {
                    h.pending = Default::default();
                    h.pending.req = s.token;
                    sent(h, &s, s.token);
                }
                Err(_) => h.err(ERR_CODE_BAD_STATE),
            }
        });
    }

    fn cmd_get_channel(&mut self, d: &[u8]) {
        if d.len() < 2 || usize::from(d[1]) >= CH {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let f = {
            let t = self.zc.inner_mut().tables();
            t.channel(usize::from(d[1])).map(|c| {
                let mut secret = [0u8; CHANNEL_SECRET_SIZE];
                secret.copy_from_slice(&c.channel.secret[..CHANNEL_SECRET_SIZE]);
                ChannelInfo {
                    idx: d[1],
                    name: c.name,
                    secret,
                }
            })
        };
        if let Some(mut f) = f {
            let mut b = Zeroizing::new([0u8; ChannelInfo::LEN]);
            let n = f.encode(&mut b[..]).unwrap_or(0);
            zeroize::Zeroize::zeroize(&mut f.secret);
            self.h().reply(&b[..n]);
        }
    }

    fn cmd_set_channel(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 2 || usize::from(d[1]) >= CH {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        if d.len() >= 2 + 32 + 32 {
            self.h().err(ERR_CODE_UNSUPPORTED_CMD); // 256-bit secrets, as upstream
            return;
        }
        if d.len() < 2 + 32 + 16 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let mut cd = meshcore::chat::ChannelDetails {
            channel: GroupChannel::default(),
            name: [0; 32],
        };
        cd.name.copy_from_slice(&d[2..34]);
        cd.name[31] = 0;
        cd.channel.secret[..16].copy_from_slice(&d[34..50]);
        let now = sys.env.ms.millis();
        if self
            .zc
            .inner_mut()
            .tables()
            .set_channel(usize::from(d[1]), &cd)
        {
            self.h().mark_channels_dirty(now);
            self.h().ok();
        } else {
            self.h().err(ERR_CODE_NOT_FOUND);
        }
    }

    fn cmd_send_trace(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        let len = d.len();
        if len > 10 && (len - 10) < MAX_PACKET_PAYLOAD - 5 {
            let path_len = len - 10;
            let flags = d[9];
            let sz = flags & 0x03;
            if (path_len >> sz) > MAX_PATH_SIZE || !path_len.is_multiple_of(1usize << sz) {
                self.h().err(ERR_CODE_ILLEGAL_ARG);
                return;
            }
            let (tag, auth) = (le32(d, 1), le32(d, 5));
            let est = self.chat(sys, |h, c| {
                let m = c.mesh();
                let t = m.create_trace(tag, auth, flags)?;
                m.send_direct(t, &d[10..], path_len as u8, 0);
                // The path rides in the payload: 9 header bytes plus the path, no path field.
                let airtime = m.airtime_ms(9 + path_len + 2);
                Some(h.calc_direct_timeout_millis_for(airtime, (path_len >> sz) as u8))
            });
            match est {
                Some(est) => {
                    let mut b = [0u8; SentFrame::LEN];
                    let n = SentFrame {
                        is_flood: 0,
                        tag,
                        est_timeout_ms: est,
                    }
                    .encode(&mut b)
                    .unwrap_or(0);
                    self.h().reply(&b[..n]);
                }
                None => self.h().err(ERR_CODE_TABLE_FULL),
            }
        } else if len >= 9 {
            // Legacy zero-hop trace.
            let (tag, auth) = (le32(d, 1), le32(d, 5));
            let ok = self.chat(sys, |_, c| {
                let m = c.mesh();
                match m.create_trace(tag, auth, 0) {
                    Some(t) => {
                        m.send_zero_hop(t, None, 0);
                        true
                    }
                    None => false,
                }
            });
            if ok {
                self.h().ok();
            } else {
                self.h().err(ERR_CODE_BAD_STATE);
            }
        } else {
            self.h().ok(); // backwards compatibility
        }
    }

    fn cmd_get_custom_vars(&mut self, sys: &mut Sys<'_>) {
        use core::fmt::Write;
        // `gps:` only with a GPS that is available; the interval is the build's without one, as
        // ZephCore reports without GNSS.
        let gps = sys.board.gps();
        let interval = gps.map_or(self.cfg.get().build.gps_poll_interval_sec, |g| {
            g.poll_interval_s()
        });
        let h = self.h();
        let mut s: heapless::String<63> = heapless::String::new();
        if let Some(g) = gps.filter(|g| g.available()) {
            let _ = write!(s, "gps:{},", u8::from(g.enabled()));
        }
        if interval > 0 {
            let _ = write!(s, "gps_interval:{interval},");
        }
        let _ = write!(s, "meshtimesync:{}", u8::from(h.prefs.meshtimesync != 0));
        let mut rsp = [0u8; 64];
        rsp[0] = RESP_CODE_CUSTOM_VARS;
        rsp[1..1 + s.len()].copy_from_slice(s.as_bytes());
        h.reply(&rsp[..1 + s.len()]);
    }

    fn cmd_set_custom_var(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        let gps = sys.board.gps();
        let h = self.h();
        if d.len() < 4 {
            h.err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let buf = c_str(&d[1..d.len().min(64)]);
        let Some(sep) = buf.iter().position(|&b| b == b':') else {
            h.err(ERR_CODE_ILLEGAL_ARG);
            return;
        };
        let (key, val) = (&buf[..sep], &buf[sep + 1..]);
        match key {
            b"gps" => {
                let on = val.first() == Some(&b'1');
                if let Some(g) = gps {
                    g.set_enabled(on);
                }
                h.prefs.gps_enabled = u8::from(on);
                fx.save |= SaveMask::PREFS;
                h.ok();
            }
            b"gps_interval" => {
                let v = atoi(val) as i32 as u32;
                if v > 0 && v <= 86_400 {
                    h.prefs.set_gps_period(clamp_gps_interval(v));
                    if let Some(g) = gps {
                        g.set_poll_interval_s(h.prefs.gps_interval);
                    }
                    fx.save |= SaveMask::PREFS;
                    h.ok();
                } else {
                    h.err(ERR_CODE_ILLEGAL_ARG);
                }
            }
            b"meshtimesync" => {
                h.prefs.meshtimesync = u8::from(val.first() == Some(&b'1'));
                fx.save |= SaveMask::PREFS;
                h.ok();
            }
            _ => h.err(ERR_CODE_ILLEGAL_ARG),
        }
    }

    /// `vcontactHandleFrame`: answers the frames addressed to the v-contact; false for any other
    /// frame (the normal handler then runs). Every other key-addressed opcode looks the key up in
    /// the table, misses, and fails with `ERR_CODE_NOT_FOUND` before any packet exists.
    fn vc_handle_frame(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) -> bool {
        let on = self.vc_enabled();
        if !on {
            return false;
        }
        let len = d.len();
        match d[0] {
            // cmd | txt_type | attempt | timestamp(4) | key prefix(6) | text
            CMD_SEND_TXT_MSG if len >= 14 && self.vc.is_key(on, &d[7..13]) => {
                self.vc_chat(d, sys, fx);
            }
            CMD_GET_CONTACT_BY_KEY if len > PUB_KEY_SIZE && self.vc.is_key(on, &d[1..33]) => {
                let f = contact_frame(RESP_CODE_CONTACT, &self.vc.contact(self.prefs()));
                let mut b = [0u8; ContactFrame::LEN];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            // cmd | reserved | key prefix(7). It has no advert heard over the air and the app
            // treats NOT_FOUND here as fatal: it is this node, so the path is direct.
            CMD_GET_ADVERT_PATH if len >= 2 + 7 && self.vc.is_key(on, &d[2..9]) => {
                let ts = match self.vc.lastmod {
                    0 => sys.env.rtc.now(),
                    t => t,
                };
                let f = AdvertPath {
                    recv_timestamp: ts,
                    path_len: 0,
                    path: &[],
                };
                let mut b = [0u8; 6];
                let n = f.encode(&mut b).unwrap_or(0);
                self.h().reply(&b[..n]);
            }
            // cmd | key(32) | type | flags | ...: never into the table; only the flags byte,
            // which the app owns, is kept (in the prefs).
            CMD_ADD_UPDATE_CONTACT if len > PUB_KEY_SIZE && self.vc.is_key(on, &d[1..33]) => {
                if let Some(&flags) = d.get(1 + PUB_KEY_SIZE + 1)
                    && flags != self.prefs().v_contact_flags
                {
                    self.h().prefs.v_contact_flags = flags;
                    fx.save |= SaveMask::PREFS;
                }
                self.h().ok();
            }
            // Meaningless for a contact that is this node: accepted.
            CMD_RESET_PATH if len > PUB_KEY_SIZE && self.vc.is_key(on, &d[1..33]) => {
                self.h().ok();
            }
            // Hidden for this session; the flags stay, so a favourite comes back with it.
            CMD_REMOVE_CONTACT if len > PUB_KEY_SIZE && self.vc.is_key(on, &d[1..33]) => {
                self.vc.hidden = true;
                self.h().ok();
            }
            // cmd | reserved(3) | key(32): its telemetry is this node's. The `SENT` the app waits
            // for, then the response under the v-contact's key.
            CMD_SEND_TELEMETRY_REQ if len >= 4 + PUB_KEY_SIZE && self.vc.is_key(on, &d[4..36]) => {
                let mut t = [0u8; 4];
                sys.env.rng.fill_bytes(&mut t);
                let tag = u32::from_le_bytes(t).max(1);
                self.vc_sent(tag);
                let mut prefix = [0u8; 6];
                prefix.copy_from_slice(&self.vc.pubkey[..6]);
                let h = self.h();
                let mut rsp = [0u8; 8 + MAX_PACKET_PAYLOAD - 4];
                rsp[0] = PUSH_CODE_TELEMETRY_RESPONSE;
                rsp[2..8].copy_from_slice(&prefix);
                let n = h.self_telemetry(
                    TELEM_PERM_BASE | TELEM_PERM_LOCATION | TELEM_PERM_ENVIRONMENT,
                    &mut rsp[8..],
                );
                h.push(&rsp[..8 + n]);
            }
            _ => return false,
        }
        true
    }

    /// `PACKET_SENT` for a v-contact frame: direct, `tag`, the fixed timeout.
    fn vc_sent(&mut self, tag: u32) {
        let mut b = [0u8; SentFrame::LEN];
        let f = SentFrame {
            is_flood: 0,
            tag,
            est_timeout_ms: VC_SENT_TIMEOUT_MS,
        };
        if let Some(n) = f.encode(&mut b) {
            self.h().reply(&b[..n]);
        }
    }

    /// A message to the v-contact: a CLI line. Plain, CLI-data and CLI-command texts are taken
    /// (any other type is `ERR_CODE_UNSUPPORTED_CMD`). Answered `SENT` with the ack the app
    /// derives, confirmed [`VC_CONFIRM_DELAY_MS`](super::vcontact::VC_CONFIRM_DELAY_MS) later;
    /// a resend (same timestamp) is acked again without running the line twice. The reply comes
    /// back as v-contact messages.
    fn vc_chat(&mut self, d: &[u8], sys: &mut Sys<'_>, fx: &mut Effects) {
        let txt_type = d[1];
        if !matches!(
            txt_type,
            TXT_TYPE_PLAIN | TXT_TYPE_CLI_DATA | TXT_TYPE_CLI_COMMAND
        ) {
            self.h().err(ERR_CODE_UNSUPPORTED_CMD);
            return;
        }
        let ts = le32(d, 3);
        let n = (d.len() - 13).min(MAX_TEXT_LEN);
        // The line can hold a password (`password ...`, `set prv.key ...`): wiped on drop.
        let mut line = Zeroizing::new([0u8; MAX_TEXT_LEN]);
        line[..n].copy_from_slice(&d[13..13 + n]);
        let self_pub = self.mesh.self_id().identity().pub_key;
        let ack = VContact::delivery_ack([d[3], d[4], d[5], d[6]], d[2], &line[..n], &self_pub);
        self.vc_sent(ack);
        let now = sys.env.ms.millis();
        self.vc_arm_confirm(ack, now);
        if self.vc.note_ts(ts) {
            return; // a resend: acked again above, not run again
        }
        // Undo a phone keyboard's capital on the first character only, which is always inside
        // the command verb (folding more would change passwords). After the ack, which covers
        // the text as sent.
        line[0] = line[0].to_ascii_lowercase();
        let text = c_str(&line[..n]);
        let reply = self.run_cli(text, 0, CliSource::App, sys, fx);
        // The reply becomes a message any connected app can sync: with a TCP port in this image,
        // one carrying a secret is withheld.
        if self.cli_secret && self.caps.get().companion_wifi {
            self.vc_queue_text(crate::cli::REFUSED_OVER_WIFI, sys);
        } else if !reply.is_empty() {
            self.vc_queue_text(reply.as_str(), sys);
        }
    }

    fn cmd_get_stats(&mut self, d: &[u8], sys: &mut Sys<'_>) {
        if d.len() < 2 {
            self.h().err(ERR_CODE_ILLEGAL_ARG);
            return;
        }
        let now = sys.env.ms.millis();
        let s = self.mesh.stats();
        let f = match d[1] {
            STATS_TYPE_CORE => Stats::Core {
                battery_mv: self.h().battery_mv,
                uptime_secs: now / 1000,
                err_flags: s.err_flags,
                queue_len: self.mesh.dispatcher().pool().outbound_count(now) as u8,
            },
            STATS_TYPE_RADIO => {
                let r = self.mesh.radio();
                Stats::Radio {
                    noise_floor: r.noise_floor(),
                    last_rssi: r.last_rssi() as i8,
                    last_snr_x4: (r.last_snr() * 4.0) as i8,
                    tx_air_secs: s.total_air_ms / 1000,
                    rx_air_secs: s.rx_air_ms / 1000,
                }
            }
            STATS_TYPE_PACKETS => Stats::Packets {
                recv: s.recv_flood.wrapping_add(s.recv_direct),
                sent: s.sent_flood.wrapping_add(s.sent_direct),
                sent_flood: s.sent_flood,
                sent_direct: s.sent_direct,
                recv_flood: s.recv_flood,
                recv_direct: s.recv_direct,
                recv_errors: self.mesh.radio().stats().recv_errors,
            },
            _ => {
                self.h().err(ERR_CODE_ILLEGAL_ARG);
                return;
            }
        };
        let mut b = [0u8; 32];
        let n = f.encode(&mut b).unwrap_or(0);
        self.h().reply(&b[..n]);
    }
}
