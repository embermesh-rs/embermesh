//! `prefs.json` schemas for the companion and the server roles (ZephCore `PrefsJson.cpp`).
//!
//! Keys, nesting and field order are ZephCore's, so [`companion_to_json`] and
//! [`server_to_json`] write the same bytes for the same values. Fields whose meaning matches
//! upstream MeshCore use its keys; ZephCore's own fields live under `zc`. Unknown keys are
//! ignored on load and absent keys keep the value already in the struct.

use meshcore::config::{self, ConfigError, ConfigSchema, ConfigVisitor, ConfigWrite};

use super::{
    BuildDefaults, FAN_HI_DEFAULT_C, FAN_LO_DEFAULT_C, FAN_MODE_AUTO, FLOOD_RETRY_COMPANION,
    GPS_PERIOD_NOT_IN_FILE, NodePrefs,
};

/// Upper bound for a serialised `prefs.json` (the worst case with every string at full length
/// and every character escaped is below this; a test pins it).
pub const PREFS_JSON_MAX: usize = 3072;

/// `radio{}`: the same keys in both of upstream's trees.
struct Radio<'a>(&'a mut NodePrefs);

impl ConfigSchema for Radio<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.0;
        v.def_f32("freq", &mut p.freq);
        v.def_f32("bw", &mut p.bw);
        v.def_u8("sf", &mut p.sf);
        v.def_u8("cr", &mut p.cr);
        v.def_u8("int_thr", &mut p.interference_threshold);
        v.def_u8("rxgain", &mut p.rx_boost);
        v.def_u8("fem_rxgain", &mut p.fem_rxgain);
        v.def_i8("tx", &mut p.tx_power_dbm);
        v.def_f32("af", &mut p.airtime_factor);
        v.def_f32("rxdelay", &mut p.rx_delay_base);
        v.def_f32("f_txdelay", &mut p.tx_delay_factor);
        v.def_f32("d_txdelay", &mut p.direct_tx_delay_factor);
        v.def_u8("hash_mode", &mut p.path_hash_mode);
        v.def_u8("multi_ack", &mut p.multi_acks);
    }
}

/// `gps{}`. The flag says the schema writes the file.
struct Gps<'a>(&'a mut NodePrefs, bool);

impl ConfigSchema for Gps<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let saving = self.1;
        let p = &mut *self.0;
        v.def_u8("en", &mut p.gps_enabled);
        v.def_u32("int", &mut p.gps_interval);
        // MeshCore 1.19's `gps.period` (this port keeps it beside ZephCore's `gps.int`): written
        // only when it is not simply `int` (see `NodePrefs::gps_period`), so a file without a
        // separate period is byte-identical to ZephCore's; always read.
        if !saving || p.gps_period_set != 0 {
            v.def_u32("period", &mut p.gps_period);
        }
        v.def_u8("adv_loc", &mut p.advert_loc_policy);
        v.def_i32("ffix", &mut p.gps_first_fix);
        // The GPS guard's keys, as ZephCore's guard builds write them (`CONFIG_ZEPHCORE_GPS_GUARD`,
        // upstream's `GPS_GUARD`). Written only while one is not its default (fence -1 = the
        // build's 1000 m, guard on), both together, so a file that never changed them keeps the
        // bytes of ZephCore's release builds, which have no guard; always read.
        if !saving || p.gps_fence != -1 || p.gps_guard != 1 {
            v.def_i32("fence", &mut p.gps_fence);
            v.def_u8("guard", &mut p.gps_guard);
        }
    }
}

/// Which role's `zc{}` object to describe.
#[derive(Clone, Copy)]
enum ZcKind {
    Companion,
    Server,
}

/// `zc{}`: ZephCore's own settings; a common head, then the role's tail.
struct Zc<'a>(&'a mut NodePrefs, ZcKind, bool);

impl ConfigSchema for Zc<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let (kind, saving) = (self.1, self.2);
        let p = &mut *self.0;
        v.def_u8("leds_off", &mut p.leds_disabled);
        v.def_u8("leds_radio", &mut p.leds_radio_mode);
        v.def_u8("leds_hb", &mut p.leds_hb_mode);
        v.def_u8("leds_brightness", &mut p.led_brightness);
        v.def_u8("rx_dc", &mut p.rx_duty_cycle);
        v.def_u8("mts", &mut p.meshtimesync);
        v.def_u8("cad_auto", &mut p.cad_auto);
        v.def_i8("cad_off", &mut p.cad_offset);
        v.def_u8("cad_base", &mut p.cad_base);
        v.def_u8("probe_int", &mut p.probe_interval);
        v.def_u8("busycap", &mut p.cad_busycap);
        v.def_u8("cad_ceil", &mut p.cad_ceiling);
        v.def_blob("xsf", &mut p.extra_sf);
        v.def_u8("disp_rot", &mut p.display_rotate);
        v.def_u8("in_rot", &mut p.input_rotate);
        v.def_u8("pwr_sav_set", &mut p.powersaving_set);
        v.def_u32("gps_stby", &mut p.gps_standby_max);
        match kind {
            ZcKind::Companion => {
                v.def_u8("ble_off", &mut p.ble_disabled);
                v.def_u8("bright", &mut p.display_brightness);
                v.def_u8("wake", &mut p.wake_on_msg);
                v.def_u16("scr_off", &mut p.screen_off_secs);
                v.def_u16("auto_off_mv", &mut p.auto_shutdown_mv);
                v.def_u8("aoff_set", &mut p.auto_shutdown_set);
                v.def_u8("vc_en", &mut p.v_contact_enabled);
                v.def_u8("vc_flags", &mut p.v_contact_flags);
                v.def_u16("vbat_mv", &mut p.v_battery_alert_mv);
                v.def_f32("adc_mult", &mut p.adc_multiplier);
                v.def_u8("pwr_sav_en", &mut p.powersaving_enabled);
                v.def_f32("og_home", &mut p.offgrid_home_freq);
                // This port's own key, written only while the option is on so that a file with
                // it off is byte-identical to ZephCore's; always read.
                if !saving || p.msg_light != 0 {
                    v.def_u8("msg_lt", &mut p.msg_light);
                }
                // Flood retry (this port's keys): written only when not the role default.
                if !saving || p.flood_retry != FLOOD_RETRY_COMPANION {
                    v.def_u8("f_retry", &mut p.flood_retry);
                }
                if !saving || p.flood_retry_wait != 0 {
                    v.def_u16("f_retry_w", &mut p.flood_retry_wait);
                }
                // Damaged-packet recovery (this port's key): written only while on, always read.
                if !saving || p.dmg != 0 {
                    v.def_u8("dmg", &mut p.dmg);
                }
                // Private key export over WiFi (this port's key): written only while on, always
                // read. Read as text, because the number reader takes a damaged 257, 1.5 or 1x as
                // 1 (on): only the whole value `1` is on.
                if !saving {
                    let mut text = [0u8; 3];
                    v.def_str("wifi_kx", &mut text);
                    if text[0] != 0 {
                        p.wifi_key_export = u8::from(text == *b"1\0\0");
                    }
                } else if p.wifi_key_export != 0 {
                    v.def_u8("wifi_kx", &mut p.wifi_key_export);
                }
                // Contact overflow onto the card (this port's key): written only while on,
                // always read; a file without it reads as off.
                #[cfg(any(test, feature = "ui-tap"))]
                if !saving || p.contact_overflow != 0 {
                    v.def_u8("ovf", &mut p.contact_overflow);
                }
                // The screen's named time zone (this port's key): written only while one is
                // chosen, always read; a file without it is the manual offset (0).
                #[cfg(any(test, feature = "ui-tap"))]
                if !saving || p.tz_zone != 0 {
                    v.def_u8("tzn", &mut p.tz_zone);
                }
            }
            ZcKind::Server => {
                v.def_f32("tz_offset", &mut p.tz_offset);
                v.def_f32("backoff", &mut p.backoff_multiplier);
                v.def_u32("disc_ts", &mut p.discovery_mod_timestamp);
                v.def_u8("gps_set", &mut p.gps_enabled_set);
                v.def_u8("twin", &mut p.twin_guard);
                v.def_u8("fwd_filter", &mut p.fwd_filter);
                v.def_u8("fwd_sweep", &mut p.fwd_sweep);
                // The Radiacode settings, kept for the round trip (ZephCore 1.19.1 writes both).
                v.def_u8("rad", &mut p.rad_on);
                v.def_u32("rad_int", &mut p.rad_duty);
                // The low-battery mode, always written (ZephCore 1.19.2).
                v.def_u8("lowbatt", &mut p.lowbatt_on);
                v.def_u16("lb_eco", &mut p.lowbatt_eco_mv);
                v.def_u16("lb_sleep", &mut p.lowbatt_sleep_mv);
                v.def_u16("lb_resume", &mut p.lowbatt_resume_mv);
                v.def_u8("eco", &mut p.eco_on);
                // This port's own key (the OTA hotspot's security), written only while it is on
                // so that a file with it off is byte-identical to ZephCore's; always read.
                if !saving || p.ota_ap != 0 {
                    v.def_u8("ota_ap", &mut p.ota_ap);
                }
                // Flood retry and spam rules (this port's keys): written only when non-default.
                if !saving || p.flood_retry != 0 {
                    v.def_u8("f_retry", &mut p.flood_retry);
                }
                if !saving || p.flood_retry_wait != 0 {
                    v.def_u16("f_retry_w", &mut p.flood_retry_wait);
                }
                if !saving || p.flood_advert_gap != 0 {
                    v.def_u16("f_adv_gap", &mut p.flood_advert_gap);
                }
                if !saving || p.flood_rate != 0 {
                    v.def_u8("f_rate", &mut p.flood_rate);
                }
                // The request rate limiter's switch (this port's key): written only while off.
                if !saving || p.req_limit == 0 {
                    v.def_u8("req_lim", &mut p.req_limit);
                }
            }
        }
        // The PA fan of the LilyGo T-Beam 1W (this port's keys, every role): written only when
        // not the default, so a file with the defaults is byte-identical to ZephCore's; always
        // read. Invalid values are put back to the defaults by the sanitiser.
        if !saving || p.fan_mode != FAN_MODE_AUTO {
            v.def_u8("fan", &mut p.fan_mode);
        }
        if !saving || p.fan_lo != FAN_LO_DEFAULT_C {
            v.def_u8("fan_lo", &mut p.fan_lo);
        }
        if !saving || p.fan_hi != FAN_HI_DEFAULT_C {
            v.def_u8("fan_hi", &mut p.fan_hi);
        }
    }
}

/// Upstream's `repeat{disable}` as the companion uses it (1 = not forwarding).
struct RepeatDisable<'a>(&'a mut u8);

impl ConfigSchema for RepeatDisable<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        v.def_u8("disable", self.0);
    }
}

/// Companion `comp{}`. The flag says the schema writes the file.
struct Comp<'a>(&'a mut NodePrefs, bool);

impl ConfigSchema for Comp<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.0;
        v.def_u8("auto_max", &mut p.autoadd_max_hops);
        v.def_str("defs_nm", &mut p.default_scope_name);
        v.def_blob("defs_key", &mut p.default_scope_key);
        v.def_u32("pin", &mut p.ble_pin);
        v.def_str("ble_name", &mut p.ble_name);
        v.def_u8("buzz_q", &mut p.buzzer_quiet);
        v.def_u8("auto_add", &mut p.autoadd_config);
        v.def_u8("man_add", &mut p.manual_add_contacts);
        v.def_u8("tel_base", &mut p.telemetry_mode_base);
        v.def_u8("tel_loc", &mut p.telemetry_mode_loc);
        v.def_u8("tel_env", &mut p.telemetry_mode_env);
        v.def_f32("tz_offset", &mut p.tz_offset);
        // MeshCore 1.19 keeps the ADC multiplier here; ZephCore keeps it in `zc{}`, which is
        // read after this object and wins. Read only, so the file stays ZephCore's.
        if !self.1 {
            v.def_f32("adc_mult", &mut p.adc_multiplier);
        }
    }
}

/// Companion `wifi{}`.
struct Wifi<'a>(&'a mut NodePrefs);

impl ConfigSchema for Wifi<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.0;
        v.def_str("ssid", &mut p.wifi_ssid);
        v.def_str("pwd", &mut p.wifi_pwd);
        v.def_u8("enabled", &mut p.wifi_enabled);
    }
}

/// The companion root object. `repeat_disable` mirrors `client_repeat` (inverted).
struct Companion<'a> {
    p: &'a mut NodePrefs,
    repeat_disable: u8,
    /// The schema writes the file (it reads it otherwise).
    saving: bool,
}

impl ConfigSchema for Companion<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.p;
        v.def_str("name", &mut p.node_name);
        v.def_f64("lat", &mut p.node_lat);
        v.def_f64("lon", &mut p.node_lon);
        v.def_object("radio", &mut Radio(&mut *p));
        v.def_object("gps", &mut Gps(&mut *p, self.saving));
        v.def_object("repeat", &mut RepeatDisable(&mut self.repeat_disable));
        v.def_object("comp", &mut Comp(&mut *p, self.saving));
        v.def_object("wifi", &mut Wifi(&mut *p));
        v.def_object("zc", &mut Zc(&mut *p, ZcKind::Companion, self.saving));
    }
}

/// Server `repeat{}`.
struct Repeat<'a>(&'a mut NodePrefs);

impl ConfigSchema for Repeat<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.0;
        v.def_u8("disable", &mut p.disable_fwd);
        v.def_u8("f_max", &mut p.flood_max);
        v.def_u8("f_max_uns", &mut p.flood_max_unscoped);
        v.def_u8("f_max_adv", &mut p.flood_max_advert);
        v.def_u8("loop", &mut p.loop_detect);
    }
}

/// Server `room{}`.
struct Room<'a>(&'a mut NodePrefs);

impl ConfigSchema for Room<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        v.def_u8("rd_only", &mut self.0.allow_read_only);
    }
}

/// Server `power{}`.
struct Power<'a>(&'a mut NodePrefs);

impl ConfigSchema for Power<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.0;
        v.def_f32("adc_mult", &mut p.adc_multiplier);
        v.def_u8("pwr_sav_en", &mut p.powersaving_enabled);
    }
}

/// `bridge{}` (upstream's `BridgePrefs`).
struct Bridge<'a>(&'a mut NodePrefs);

impl ConfigSchema for Bridge<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.0;
        v.def_u8("en", &mut p.bridge_enabled);
        v.def_u16("delay", &mut p.bridge_delay);
        v.def_u8("src", &mut p.bridge_pkt_src);
        v.def_u32("baud", &mut p.bridge_baud);
        v.def_u8("ch", &mut p.bridge_channel);
        v.def_str("secret", &mut p.bridge_secret);
    }
}

/// Options for [`server_to_json`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerJson {
    /// Write upstream's `bridge{}` object after `radio{}`. Only bridge images set it. Every
    /// image reads the object, but an image without a bridge drops it on its next save, so a
    /// file that moves to one loses its bridge settings.
    pub bridge: bool,
}

/// Picks the [`ServerJson`] a store writes at compile time, so a build without a bridge carries
/// none of the choice.
pub trait ServerJsonOpts {
    /// The options.
    const OPTS: ServerJson;
}

/// ZephCore's `prefs.json`: no `bridge{}` object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlainJson;

impl ServerJsonOpts for PlainJson {
    const OPTS: ServerJson = ServerJson { bridge: false };
}

/// The server root object (repeater, room server). `saving` says the schema writes the file
/// (it reads it otherwise); `bridge` adds the `bridge{}` object when saving (it is always read).
struct Server<'a> {
    p: &'a mut NodePrefs,
    saving: bool,
    bridge: bool,
}

impl ConfigSchema for Server<'_> {
    fn structure(&mut self, v: &mut dyn ConfigVisitor) {
        let p = &mut *self.p;
        v.def_str("name", &mut p.node_name);
        v.def_str("pass", &mut p.password);
        v.def_str("guest", &mut p.guest_password);
        // MeshCore 1.19 writes `ro_pass` always; EmberMesh only when it is set, so a node
        // without one keeps ZephCore's bytes. An absent key reads as no read-only password.
        if !self.saving || p.ro_password[0] != 0 {
            v.def_str("ro_pass", &mut p.ro_password);
        }
        v.def_str("owner", &mut p.owner_info);
        v.def_u8("adv_int", &mut p.advert_interval);
        v.def_u8("f_adv_int", &mut p.flood_advert_interval);
        v.def_f64("lat", &mut p.node_lat);
        v.def_f64("lon", &mut p.node_lon);
        v.def_object("radio", &mut Radio(&mut *p));
        if !self.saving || self.bridge {
            v.def_object("bridge", &mut Bridge(&mut *p));
        }
        v.def_object("gps", &mut Gps(&mut *p, self.saving));
        v.def_object("repeat", &mut Repeat(&mut *p));
        v.def_object("room", &mut Room(&mut *p));
        v.def_object("power", &mut Power(&mut *p));
        v.def_object("zc", &mut Zc(&mut *p, ZcKind::Server, self.saving));
    }
}

/// Writes the companion `prefs.json` for `p` (`companionPrefsToJson`).
///
/// # Errors
///
/// [`ConfigError::Write`] if the sink refuses a write.
pub fn companion_to_json<W: ConfigWrite + ?Sized>(
    p: &NodePrefs,
    w: &mut W,
) -> Result<(), ConfigError> {
    let mut copy = p.clone();
    let repeat_disable = u8::from(copy.client_repeat == 0);
    config::save(
        &mut Companion {
            p: &mut copy,
            repeat_disable,
            saving: true,
        },
        w,
    )
}

/// Writes the server (repeater / room server) `prefs.json` for `p` (`serverPrefsToJson`).
///
/// With `opts.bridge` false the bytes are ZephCore's; with it true the `bridge{}` object follows
/// `radio{}`.
///
/// # Errors
///
/// [`ConfigError::Write`] if the sink refuses a write.
pub fn server_to_json<W: ConfigWrite + ?Sized>(
    p: &NodePrefs,
    w: &mut W,
    opts: ServerJson,
) -> Result<(), ConfigError> {
    let mut copy = p.clone();
    config::save(
        &mut Server {
            p: &mut copy,
            saving: true,
            bridge: opts.bridge,
        },
        w,
    )
}

/// Loads a companion `prefs.json` over `p` (`companionPrefsFromJson`).
///
/// Absent keys keep `p`'s value. On success the result is upgraded, radio-checked and sanitised;
/// on error `p` is untouched.
///
/// # Errors
///
/// The [`ConfigError`] from the parser for malformed input.
pub fn companion_from_json(
    p: &mut NodePrefs,
    data: &[u8],
    build: &BuildDefaults,
) -> Result<(), ConfigError> {
    companion_load_json(p, data, build).map(|_| ())
}

/// [`companion_from_json`], returning what [`NodePrefs::fix_radio`] does.
pub(crate) fn companion_load_json(
    p: &mut NodePrefs,
    mut data: &[u8],
    build: &BuildDefaults,
) -> Result<bool, ConfigError> {
    let mut t = p.clone();
    // Clear the markers first so a file from before they existed is recognised.
    t.auto_shutdown_set = 0;
    t.powersaving_set = 0;
    t.gps_period = GPS_PERIOD_NOT_IN_FILE;
    let mut schema = Companion {
        repeat_disable: u8::from(t.client_repeat == 0),
        p: &mut t,
        saving: false,
    };
    config::load(&mut schema, &mut data)?;
    let repeat_disable = schema.repeat_disable;
    t.client_repeat = u8::from(repeat_disable == 0);
    t.settle_gps_period();
    t.auto_shutdown_upgrade(build);
    t.powersaving_upgrade(build);
    let refused = t.fix_radio(build);
    t.sanitize(build);
    *p = t;
    Ok(refused)
}

/// Loads a server `prefs.json` over `p` (`serverPrefsFromJson`).
///
/// A file without `zc.gps_set` was written when servers ran the GPS regardless of `gps.en`, so
/// it is upgraded to GPS on once. On error `p` is untouched.
///
/// # Errors
///
/// The [`ConfigError`] from the parser for malformed input.
pub fn server_from_json(
    p: &mut NodePrefs,
    data: &[u8],
    build: &BuildDefaults,
) -> Result<(), ConfigError> {
    server_load_json(p, data, build).map(|_| ())
}

/// [`server_from_json`], returning what [`NodePrefs::fix_radio`] does.
pub(crate) fn server_load_json(
    p: &mut NodePrefs,
    mut data: &[u8],
    build: &BuildDefaults,
) -> Result<bool, ConfigError> {
    let mut t = p.clone();
    t.gps_enabled_set = 0;
    t.powersaving_set = 0;
    t.gps_period = GPS_PERIOD_NOT_IN_FILE;
    config::load(
        &mut Server {
            p: &mut t,
            saving: false,
            bridge: true,
        },
        &mut data,
    )?;
    if t.gps_enabled_set == 0 {
        t.gps_enabled = 1;
        t.gps_enabled_set = 1;
    }
    t.settle_gps_period();
    t.powersaving_upgrade(build);
    let refused = t.fix_radio(build);
    t.sanitize(build);
    *p = t;
    Ok(refused)
}

#[cfg(test)]
mod tests {
    use meshcore::config::SliceWriter;
    use std::format;
    use std::string::String;

    use super::*;
    use crate::ext::low_batt::Limits;
    use crate::prefs::golden::{
        self, build, companion_text, sample, sample_with_dmg, server_sample, server_text,
    };
    use crate::prefs::{cstr_bytes, set_cstr};

    fn companion_defaults() -> NodePrefs {
        NodePrefs::companion(&build())
    }

    fn load_companion(p: &mut NodePrefs, text: &str) -> Result<(), ConfigError> {
        companion_from_json(p, text.as_bytes(), &build())
    }

    fn load_server(p: &mut NodePrefs, text: &str) -> Result<(), ConfigError> {
        server_from_json(p, text.as_bytes(), &build())
    }

    // Goldens: ZephCore's own PrefsJson.cpp compiled on the host (see golden.rs).

    #[test]
    fn golden_defaults_companion_repeater_room() {
        let b = build();
        assert_eq!(
            companion_text(&NodePrefs::companion(&b)),
            golden::COMPANION_DEFAULT
        );
        assert_eq!(
            server_text(&NodePrefs::repeater(&b)),
            golden::REPEATER_DEFAULT
        );
        assert_eq!(server_text(&NodePrefs::room(&b)), golden::ROOM_DEFAULT);
    }

    #[test]
    fn golden_every_field_off_default() {
        assert_eq!(companion_text(&sample()), golden::COMPANION_SAMPLE);
        assert_eq!(server_text(&server_sample()), golden::SERVER_SAMPLE);
    }

    #[test]
    fn golden_escapes_utf8_and_odd_floats() {
        let mut p = sample();
        set_cstr(&mut p.node_name, "A \"q\" \\b \u{1F4E1}");
        set_cstr(&mut p.owner_info, "line1\nline2\r\"x\"");
        set_cstr(&mut p.wifi_pwd, "p\"w\\d");
        p.tz_offset = 5.75;
        p.freq = 2450.12;
        p.bw = 7.8;
        p.node_lat = -33.8688;
        p.node_lon = 151.2093;
        assert_eq!(companion_text(&p), golden::COMPANION_ODD);
        p.flood_retry = 0; // the server role default
        assert_eq!(server_text(&p), golden::SERVER_ODD);
    }

    /// UNIT-PJSON-001
    #[test]
    fn pjson_001_companion_roundtrip() {
        let p = sample();
        let text = companion_text(&p);
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!(companion_text(&q), text);
        assert_eq!(q.led_brightness, 42);
        assert_eq!(q.offgrid_home_freq, 869.618);
        assert_eq!(q.client_repeat, 1);
        assert_eq!(cstr_bytes(&q.default_scope_name), b"#hu");
        assert_eq!(q.default_scope_key[15], 16);
        assert_eq!(q.auto_shutdown_mv, 3300);
    }

    #[test]
    fn msg_light_is_written_only_while_on_and_always_read() {
        let mut p = sample();
        assert_eq!(p.msg_light, 0);
        assert!(
            !companion_text(&p).contains("msg_lt"),
            "off: ZephCore's bytes"
        );
        p.msg_light = 1;
        let text = companion_text(&p);
        assert!(text.ends_with(",msg_lt:1}}"), "{text}");
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!(q.msg_light, 1);
        assert_eq!(companion_text(&q), text);
        // Back off: the key leaves the file, and a file without it reads as off.
        q.msg_light = 0;
        let off = companion_text(&q);
        assert!(!off.contains("msg_lt"));
        load_companion(&mut q, &off).unwrap();
        assert_eq!(q.msg_light, 0, "absent keeps the value in the struct (off)");
        // Servers never carry it.
        assert!(!server_text(&p).contains("msg_lt"));
    }

    #[test]
    fn fan_keys_are_written_only_when_not_default_and_always_read() {
        use crate::prefs::{FAN_MODE_OFF, FAN_MODE_ON};
        let mut p = sample();
        assert_eq!((p.fan_mode, p.fan_lo, p.fan_hi), (FAN_MODE_AUTO, 30, 36));
        for text in [companion_text(&p), server_text(&p)] {
            assert!(!text.contains("fan"), "defaults: ZephCore's bytes: {text}");
        }
        p.fan_mode = FAN_MODE_OFF;
        p.fan_lo = 25;
        p.fan_hi = 45;
        let text = companion_text(&p);
        assert!(text.ends_with(",fan:2,fan_lo:25,fan_hi:45}}"), "{text}");
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!((q.fan_mode, q.fan_lo, q.fan_hi), (FAN_MODE_OFF, 25, 45));
        assert_eq!(companion_text(&q), text);
        let stext = server_text(&p);
        assert!(stext.ends_with(",fan:2,fan_lo:25,fan_hi:45}}"), "{stext}");
        // Only the one that differs is written.
        p.fan_mode = FAN_MODE_ON;
        p.fan_lo = 30;
        p.fan_hi = 36;
        assert!(server_text(&p).ends_with(",fan:1}}"));
        // Out of range or out of order: the defaults, after the sanitiser.
        for (bad, want) in [
            ("fan:7,fan_lo:25,fan_hi:45", (FAN_MODE_AUTO, 25, 45)),
            ("fan:1,fan_lo:50,fan_hi:40", (FAN_MODE_ON, 30, 36)),
            ("fan:0,fan_lo:101,fan_hi:120", (FAN_MODE_AUTO, 30, 36)),
            ("fan:0,fan_lo:20,fan_hi:121", (FAN_MODE_AUTO, 30, 36)),
        ] {
            let t = companion_text(&sample()).replace("}}", &std::format!(",{bad}}}}}"));
            let mut q = companion_defaults();
            load_companion(&mut q, &t).unwrap();
            q.sanitize(&crate::prefs::BuildDefaults::default());
            assert_eq!((q.fan_mode, q.fan_lo, q.fan_hi), want, "{bad}");
        }
    }

    #[test]
    fn ota_ap_is_written_only_while_on_and_always_read() {
        let mut p = server_sample();
        assert_eq!(p.ota_ap, 0);
        assert!(!server_text(&p).contains("ota_ap"), "off: ZephCore's bytes");
        p.ota_ap = 1;
        let text = server_text(&p);
        assert!(text.contains(",ota_ap:1}"), "{text}");
        let mut q = NodePrefs::new(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(q.ota_ap, 1);
        assert!(server_text(&q).contains(",ota_ap:1}"));
        q.ota_ap = 0;
        let off = server_text(&q);
        assert!(!off.contains("ota_ap"));
        // Junk reads as the default, and the companion never carries it.
        load_server(&mut q, "{zc:{ota_ap:9}}").unwrap();
        assert_eq!(q.ota_ap, 0);
        assert!(!companion_text(&p).contains("ota_ap"));
    }

    fn has_flood_keys(text: &str) -> bool {
        ["f_retry", "f_adv_gap", "f_rate"]
            .iter()
            .any(|k| text.contains(k))
    }

    #[test]
    fn flood_keys_are_written_only_off_the_role_default() {
        // Companion: retry 1 is the default, so the key appears for 0, 2 and 3.
        let mut p = companion_defaults();
        let base = companion_text(&p);
        assert!(!base.contains("f_retry"), "{base}");
        for n in [0u8, 2, 3] {
            p.flood_retry = n;
            let text = companion_text(&p);
            assert!(text.contains(&format!(",f_retry:{n}")), "{text}");
            let mut q = companion_defaults();
            load_companion(&mut q, &text).unwrap();
            assert_eq!(q.flood_retry, n);
        }
        p.flood_retry = 1;
        p.flood_retry_wait = 2500;
        let text = companion_text(&p);
        assert!(text.contains(",f_retry_w:2500"), "{text}");
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!(q.flood_retry_wait, 2500);
        assert_eq!(companion_text(&q), text);
        // Companions never carry the server-only keys.
        p.flood_advert_gap = 30;
        p.flood_rate = 5;
        let text = companion_text(&p);
        assert!(
            !text.contains("f_adv_gap") && !text.contains("f_rate"),
            "{text}"
        );

        // Server: every default is 0.
        let mut s = NodePrefs::repeater(&build());
        assert!(!has_flood_keys(&server_text(&s)), "defaults add no keys");
        s.flood_retry = 2;
        s.flood_retry_wait = 30_000;
        s.flood_advert_gap = 1440;
        s.flood_rate = 255;
        let text = server_text(&s);
        for k in [
            ",f_retry:2",
            ",f_retry_w:30000",
            ",f_adv_gap:1440",
            ",f_rate:255",
        ] {
            assert!(text.contains(k), "{k} in {text}");
        }
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(
            (
                q.flood_retry,
                q.flood_retry_wait,
                q.flood_advert_gap,
                q.flood_rate
            ),
            (2, 30_000, 1440, 255)
        );
        assert_eq!(server_text(&q), text);
        // Back to defaults: the keys leave the file.
        q.flood_retry = 0;
        q.flood_retry_wait = 0;
        q.flood_advert_gap = 0;
        q.flood_rate = 0;
        assert!(!has_flood_keys(&server_text(&q)));
    }

    #[test]
    fn flood_keys_sanitise_on_load() {
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{f_retry:9,f_retry_w:100}}").unwrap();
        assert_eq!(q.flood_retry, 3, "clamped");
        assert_eq!(q.flood_retry_wait, 0, "below 500: auto");
        load_companion(&mut q, "{zc:{f_retry_w:30001}}").unwrap();
        assert_eq!(q.flood_retry_wait, 0, "above 30000: auto");
        load_companion(&mut q, "{zc:{f_retry_w:500}}").unwrap();
        assert_eq!(q.flood_retry_wait, 500);
        let mut s = NodePrefs::repeater(&build());
        load_server(&mut s, "{zc:{f_adv_gap:5000,f_rate:200,f_retry_w:60000}}").unwrap();
        assert_eq!(s.flood_advert_gap, 1440);
        assert_eq!(s.flood_rate, 200);
        assert_eq!(s.flood_retry_wait, 0);
    }

    #[test]
    fn zephcore_file_loads_with_flood_defaults() {
        // A ZephCore file has none of the keys: the role defaults stay.
        let mut c = companion_defaults();
        load_companion(&mut c, golden::COMPANION_DEFAULT).unwrap();
        assert_eq!(c.flood_retry, 1);
        assert_eq!(c.flood_retry_wait, 0);
        let mut s = NodePrefs::repeater(&build());
        load_server(&mut s, golden::REPEATER_DEFAULT).unwrap();
        assert_eq!(
            (
                s.flood_retry,
                s.flood_retry_wait,
                s.flood_advert_gap,
                s.flood_rate
            ),
            (0, 0, 0, 0)
        );
        // The same file loaded over zeroed fields keeps those zeros (absent keys are not read).
        let mut z = NodePrefs::BLANK;
        load_companion(&mut z, golden::COMPANION_DEFAULT).unwrap();
        assert_eq!(z.flood_retry, 0);
    }

    #[test]
    fn msg_light_off_sanitises_junk() {
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{msg_lt:7}}").unwrap();
        assert_eq!(q.msg_light, 0, "not a boolean: the default");
    }

    #[test]
    fn gps_guard_keys_are_written_only_when_set() {
        // Defaults (fence -1, guard 1): ZephCore release bytes, no keys.
        let mut p = NodePrefs::companion(&BuildDefaults::default());
        assert!(!companion_text(&p).contains("fence"));
        let mut s = NodePrefs::repeater(&BuildDefaults::default());
        assert!(!server_text(&s).contains("guard"));
        // A guard build's file: read, and written back as that build writes it.
        load_companion(&mut p, "{gps:{ffix:-1,fence:500,guard:0}}").unwrap();
        assert_eq!((p.gps_fence, p.gps_guard), (500, 0));
        assert!(companion_text(&p).contains(",ffix:-1,fence:500,guard:0}"));
        load_server(&mut s, "{gps:{guard:0}}").unwrap();
        assert!(server_text(&s).contains(",ffix:-1,fence:-1,guard:0}"));
        load_server(&mut s, "{gps:{fence:0,guard:1}}").unwrap();
        assert_eq!((s.gps_fence, s.gps_guard), (0, 1));
        assert!(server_text(&s).contains(",fence:0,guard:1}"));
        // Its defaults written out read back as defaults and are dropped again.
        load_server(&mut s, "{gps:{fence:-1,guard:1}}").unwrap();
        assert!(!server_text(&s).contains("fence"));
        // Out of range: sanitised as ZephCore does (guard falls back to on, fence to -1).
        for (text, want) in [
            ("{gps:{fence:20000000,guard:1}}", (20_000_000, 1)),
            ("{gps:{fence:20000001,guard:2}}", (-1, 1)),
            ("{gps:{fence:-2,guard:255}}", (-1, 1)),
        ] {
            load_server(&mut s, text).unwrap();
            assert_eq!((s.gps_fence, s.gps_guard), want, "{text}");
        }
    }

    #[test]
    fn gps_period_follows_gps_int_unless_the_file_says_otherwise() {
        // No `period`: ZephCore's file. The receiver and the period are `int`.
        let mut p = companion_defaults();
        load_companion(&mut p, "{gps:{en:1,int:600}}").unwrap();
        assert_eq!((p.gps_interval, p.gps_period_secs()), (600, 600));
        assert!(!companion_text(&p).contains("period"), "ZephCore's bytes");
        // MeshCore 1.19's file: `period` drives the receiver, `int` is not consulted.
        let mut p = companion_defaults();
        load_companion(&mut p, "{gps:{en:1,int:0,period:3600}}").unwrap();
        assert_eq!((p.gps_interval, p.gps_period_secs()), (3600, 3600));
        assert!(!companion_text(&p).contains("period"));
        load_companion(&mut p, "{gps:{period:0}}").unwrap();
        assert_eq!((p.gps_interval, p.gps_period_secs()), (0, 0));
        // A period the interval cannot hold (under 10 s) is kept, written and read back.
        let mut p = companion_defaults();
        p.set_gps_period(3);
        assert_eq!((p.gps_interval, p.gps_period_secs()), (10, 3));
        let text = companion_text(&p);
        assert!(
            text.contains("gps:{en:0,int:10,period:3,adv_loc:"),
            "{text}"
        );
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!((q.gps_interval, q.gps_period_secs()), (10, 3));
        // The servers read and write it too.
        let mut s = NodePrefs::repeater(&build());
        s.set_gps_period(0);
        assert!(!server_text(&s).contains("period"));
        s.set_gps_period(3);
        let text = server_text(&s);
        assert!(text.contains(",period:3,"), "{text}");
        let mut t = NodePrefs::repeater(&build());
        load_server(&mut t, &text).unwrap();
        assert_eq!(t.gps_period_secs(), 3);
        load_server(&mut t, "{gps:{period:7200}}").unwrap();
        assert_eq!((t.gps_interval, t.gps_period_secs()), (7200, 7200));
        // A file that fails to load leaves the period alone.
        assert!(load_server(&mut t, "{gps:{period:").is_err());
        assert_eq!(t.gps_period_secs(), 7200);
    }

    #[test]
    fn adc_multiplier_is_also_read_from_comp() {
        // MeshCore 1.19 keeps it in `comp`; ZephCore's `zc.adc_mult` is read after and wins.
        let mut p = companion_defaults();
        load_companion(&mut p, "{comp:{adc_mult:2.5000}}").unwrap();
        assert_eq!(p.adc_multiplier, 2.5);
        load_companion(&mut p, "{comp:{adc_mult:3.0000},zc:{adc_mult:1.2500}}").unwrap();
        assert_eq!(p.adc_multiplier, 1.25);
        // Written only under `zc`, as before.
        let text = companion_text(&p);
        assert_eq!(text.matches("adc_mult").count(), 1, "{text}");
    }

    #[test]
    fn contact_overflow_is_written_only_while_on_and_always_read() {
        let mut p = sample();
        assert_eq!(p.contact_overflow, 0, "off by default");
        assert_eq!(NodePrefs::BLANK.contact_overflow, 0);
        assert!(!companion_text(&p).contains("ovf"), "off: ZephCore's bytes");
        p.contact_overflow = 1;
        let text = companion_text(&p);
        assert!(text.ends_with(",ovf:1}}"), "{text}");
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!(q.contact_overflow, 1);
        assert_eq!(companion_text(&q), text);
        q.contact_overflow = 0;
        let off = companion_text(&q);
        assert!(!off.contains("ovf"));
        // Servers never carry it.
        assert!(!server_text(&p).contains("ovf"));
    }

    #[test]
    fn the_time_zone_name_is_written_only_while_chosen_and_always_read() {
        let mut p = sample();
        assert_eq!(p.tz_zone, 0, "manual offset by default");
        assert_eq!(NodePrefs::BLANK.tz_zone, 0);
        assert!(
            !companion_text(&p).contains("tzn"),
            "none: ZephCore's bytes"
        );
        p.tz_zone = 6;
        let text = companion_text(&p);
        assert!(text.ends_with(",tzn:6}}"), "{text}");
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!(q.tz_zone, 6);
        assert_eq!(companion_text(&q), text);
        // The offset is kept beside it, as before.
        assert_eq!(q.tz_offset, p.tz_offset);
        // With the overflow key too, in either order of reading.
        q.contact_overflow = 1;
        q.tz_zone = 49;
        let both = companion_text(&q);
        assert!(both.contains("ovf:1") && both.contains("tzn:49"), "{both}");
        let mut r = companion_defaults();
        load_companion(&mut r, &both).unwrap();
        assert_eq!((r.contact_overflow, r.tz_zone), (1, 49));
        // Back to the manual offset: the key goes.
        q.tz_zone = 0;
        assert!(!companion_text(&q).contains("tzn"));
        // Servers never carry it.
        assert!(!server_text(&p).contains("tzn"));
    }

    #[test]
    fn prefs_files_without_the_time_zone_name_load_as_manual() {
        for text in [golden::COMPANION_DEFAULT, golden::COMPANION_SAMPLE] {
            let mut q = companion_defaults();
            load_companion(&mut q, text).unwrap();
            assert_eq!(q.tz_zone, 0, "an old file has no zone");
        }
        // An id the screen does not know is kept as it is: the screen reads it as manual.
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{tzn:200}}").unwrap();
        assert_eq!(q.tz_zone, 200);
    }

    #[test]
    fn prefs_files_without_the_overflow_key_load_as_off() {
        // ZephCore's own files, and a file with junk in the key.
        for text in [golden::COMPANION_DEFAULT, golden::COMPANION_SAMPLE] {
            let mut q = companion_defaults();
            load_companion(&mut q, text).unwrap();
            assert_eq!(q.contact_overflow, 0);
        }
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{ovf:7}}").unwrap();
        assert_eq!(q.contact_overflow, 0, "not a boolean: off");
    }

    #[test]
    fn wifi_key_export_is_written_only_while_on_and_always_read() {
        let mut p = sample();
        assert_eq!(p.wifi_key_export, 0, "off by default");
        assert_eq!(NodePrefs::BLANK.wifi_key_export, 0);
        assert_eq!(companion_defaults().wifi_key_export, 0);
        assert!(
            !companion_text(&p).contains("wifi_kx"),
            "off: ZephCore's bytes"
        );
        p.wifi_key_export = 1;
        let text = companion_text(&p);
        assert!(text.ends_with(",wifi_kx:1}}"), "{text}");
        let mut q = companion_defaults();
        load_companion(&mut q, &text).unwrap();
        assert_eq!(q.wifi_key_export, 1);
        assert_eq!(companion_text(&q), text);
        q.wifi_key_export = 0;
        assert!(!companion_text(&q).contains("wifi_kx"));
        // Servers never carry it.
        assert!(!server_text(&p).contains("wifi_kx"));
    }

    #[test]
    fn wifi_key_export_is_off_for_a_missing_or_damaged_value() {
        for text in [
            golden::COMPANION_DEFAULT,
            golden::COMPANION_SAMPLE,
            "{zc:{wifi_kx:0}}",
            "{zc:{wifi_kx:7}}",
            "{zc:{wifi_kx:257}}",
            "{zc:{wifi_kx:-1}}",
            "{zc:{wifi_kx:-255}}",
            "{zc:{wifi_kx:x1}}",
            "{zc:{wifi_kx:1.5}}",
            "{zc:{wifi_kx:1x}}",
            "{zc:{wifi_kx:10}}",
            "{zc:{wifi_kx:4294967297}}",
            "{zc:{wifi_kx:\"\"}}",
            // Only the key in its place counts.
            "{wifi_kx:1}",
            "{wifi:{wifi_kx:1}}",
        ] {
            let mut q = companion_defaults();
            load_companion(&mut q, text).unwrap();
            assert_eq!(q.wifi_key_export, 0, "{text}");
        }
        let mut q = companion_defaults();
        q.wifi_key_export = 9;
        q.sanitize(&BuildDefaults::default());
        assert_eq!(q.wifi_key_export, 0);
    }

    /// The strings a TCP client may set cannot smuggle the key into the file.
    #[test]
    fn a_string_pref_cannot_turn_wifi_key_export_on() {
        let evil = "\"},zc:{wifi_kx:1},x:{";
        let mut p = companion_defaults();
        set_cstr(&mut p.node_name, evil);
        set_cstr(&mut p.wifi_ssid, evil);
        set_cstr(&mut p.wifi_pwd, evil);
        let mut q = companion_defaults();
        load_companion(&mut q, &companion_text(&p)).unwrap();
        assert_eq!(cstr_bytes(&q.wifi_pwd), evil.as_bytes());
        assert_eq!(q.wifi_key_export, 0);
    }

    #[test]
    fn dmg_is_written_only_while_on_and_always_read() {
        // Off: the companion file is ZephCore's bytes.
        let p = sample();
        assert_eq!(p.dmg, 0);
        assert!(!companion_text(&p).contains("dmg"), "off: ZephCore's bytes");
        // On, each bit alone and both: the key is written, and reads back.
        for n in [1u8, 2, 3] {
            let p = sample_with_dmg(n);
            let text = companion_text(&p);
            assert!(text.ends_with(&format!(",dmg:{n}}}}}")), "{text}");
            let mut q = companion_defaults();
            load_companion(&mut q, &text).unwrap();
            assert_eq!(q.dmg, n);
            assert_eq!(companion_text(&q), text);
        }
        // Back to 0: the key leaves the file, and a file without it reads as off.
        let mut q = sample_with_dmg(3);
        q.dmg = 0;
        let off = companion_text(&q);
        assert!(!off.contains("dmg"), "{off}");
        load_companion(&mut q, &off).unwrap();
        assert_eq!(q.dmg, 0);
        // The server never carries it, and its loader never reads it.
        assert!(!server_text(&sample_with_dmg(3)).contains("dmg"));
        let mut s = NodePrefs::repeater(&build());
        load_server(&mut s, "{zc:{dmg:3}}").unwrap();
        assert_eq!(s.dmg, 0, "servers do not read zc.dmg");
        assert_eq!(NodePrefs::BLANK.dmg, 0);
    }

    #[test]
    fn the_low_battery_keys_are_written_always_and_read() {
        // ZephCore 1.19.2's order, right after `rad_int` and before this port's own keys.
        let mut p = NodePrefs::repeater(&build());
        p.ota_ap = 1;
        let text = server_text(&p);
        assert!(
            text.contains(
                "rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0,ota_ap:1"
            ),
            "{text}"
        );
        // A round trip.
        p.lowbatt_on = 1;
        p.eco_on = 1;
        p.set_lowbatt_limits(Limits {
            eco: 3000,
            sleep: 2900,
            resume: 3250,
        });
        let text = server_text(&p);
        assert!(
            text.contains("lowbatt:1,lb_eco:3000,lb_sleep:2900,lb_resume:3250,eco:1"),
            "{text}"
        );
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(q, p);
        // A file without the keys keeps the defaults.
        let mut r = NodePrefs::repeater(&build());
        load_server(&mut r, "{zc:{twin:0}}").unwrap();
        assert_eq!((r.lowbatt_on, r.eco_on), (0, 0));
        assert_eq!(r.lowbatt_limits(), Limits::DEFAULT);
        // Junk switches are off, and one bad limit puts all three back.
        load_server(&mut r, "{zc:{lowbatt:7,eco:255}}").unwrap();
        assert_eq!((r.lowbatt_on, r.eco_on), (0, 0));
        for bad in [
            "lb_eco:3100",
            "lb_sleep:2099",
            "lb_resume:4201",
            "lb_eco:0,lb_sleep:0,lb_resume:0",
            "lb_sleep:3300",
        ] {
            let mut r = NodePrefs::repeater(&build());
            load_server(&mut r, &format!("{{zc:{{{bad}}}}}")).unwrap();
            assert_eq!(r.lowbatt_limits(), Limits::DEFAULT, "{bad}");
        }
        // The companion's file has none of them.
        assert!(!companion_text(&NodePrefs::companion(&build())).contains("lowbatt"));
    }

    #[test]
    fn fwd_filter_and_rad_are_written_always_and_read() {
        // ZephCore 1.19.2 writes `fwd_filter`, `fwd_sweep`, `rad` and `rad_int` after `twin`, on
        // or off.
        let mut p = NodePrefs::repeater(&build());
        assert_eq!(p.fwd_filter, 1);
        let on = server_text(&p);
        assert!(
            on.contains("twin:1,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600"),
            "{on}"
        );
        // Off: the key reads back.
        p.fwd_filter = 0;
        let text = server_text(&p);
        assert!(
            text.contains("twin:1,fwd_filter:0,fwd_sweep:1,rad:0"),
            "{text}"
        );
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(q.fwd_filter, 0);
        assert_eq!(server_text(&q), text);
        // Any non-zero value counts as on, as ZephCore's `saneBool` makes it.
        load_server(&mut q, "{zc:{fwd_filter:7}}").unwrap();
        assert_ne!(q.fwd_filter, 0, "out of range: on");
        // The sweeper switch is its own key.
        q.fwd_sweep = 0;
        let text = server_text(&q);
        assert!(text.contains(",fwd_sweep:0,rad:0"), "{text}");
        let mut s = NodePrefs::repeater(&build());
        load_server(&mut s, &text).unwrap();
        assert_eq!(s.fwd_sweep, 0);
        // A file without the keys leaves the defaults on.
        let mut r = NodePrefs::repeater(&build());
        load_server(&mut r, "{zc:{twin:0}}").unwrap();
        assert_eq!((r.fwd_filter, r.fwd_sweep), (1, 1));
        // The Radiacode settings are kept for the round trip, with ZephCore's clamps: 0 stays 0,
        // 1..29 s become 30, more than a week becomes a week, junk `rad` falls back to off.
        load_server(&mut r, "{zc:{rad:1,rad_int:900}}").unwrap();
        assert_eq!((r.rad_on, r.rad_duty), (1, 900));
        assert!(server_text(&r).contains("rad:1,rad_int:900"));
        for (given, kept) in [
            (0, 0),
            (1, 30),
            (29, 30),
            (30, 30),
            (604_800, 604_800),
            (604_801, 604_800),
        ] {
            load_server(&mut r, &format!("{{zc:{{rad_int:{given}}}}}")).unwrap();
            assert_eq!(r.rad_duty, kept, "rad_int {given}");
        }
        load_server(&mut r, "{zc:{rad:9}}").unwrap();
        assert_eq!(r.rad_on, 0);
    }

    #[test]
    fn req_lim_is_written_only_while_off_and_always_read() {
        // On (the default): the server file is the same bytes as without the limiter.
        let mut p = NodePrefs::repeater(&build());
        assert_eq!(p.req_limit, 1);
        assert!(!server_text(&p).contains("req_lim"));
        // Off: the key follows `f_rate`, and reads back.
        p.req_limit = 0;
        let text = server_text(&p);
        assert!(text.contains("req_lim:0"), "{text}");
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(q.req_limit, 0);
        assert_eq!(server_text(&q), text);
        // On reads as on, junk as the default, and a file without the key keeps it on.
        load_server(&mut q, "{zc:{req_lim:1}}").unwrap();
        assert_eq!(q.req_limit, 1);
        load_server(&mut q, "{zc:{req_lim:0}}").unwrap();
        load_server(&mut q, "{zc:{req_lim:7}}").unwrap();
        assert_ne!(q.req_limit, 0, "out of range: on");
        let mut r = NodePrefs::repeater(&build());
        load_server(&mut r, "{zc:{twin:0}}").unwrap();
        assert_eq!(r.req_limit, 1);
    }

    #[test]
    fn dmg_sanitises_to_its_two_bits_on_load() {
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{dmg:7}}").unwrap();
        assert_eq!(q.dmg, 3, "bits above 1 are cleared");
        load_companion(&mut q, "{zc:{dmg:4}}").unwrap();
        assert_eq!(q.dmg, 0, "only the cleared bits were set");
        load_companion(&mut q, "{zc:{dmg:255}}").unwrap();
        assert_eq!(q.dmg, 3);
        load_companion(&mut q, "{zc:{dmg:2}}").unwrap();
        assert_eq!(q.dmg, 2, "all without on is kept as read");
        // A junk value in the struct is cleaned by sanitize as well.
        let mut p = sample_with_dmg(0xFF);
        p.sanitize(&build());
        assert_eq!(p.dmg, 3);
    }

    /// UNIT-PJSON-002
    #[test]
    fn pjson_002_server_roundtrip() {
        let mut p = sample();
        p.gps_enabled_set = 1; // the loader upgrades a file without the marker once
        let text = server_text(&p);
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(server_text(&q), text);
        assert_eq!(q.led_brightness, 42);
        assert_eq!(cstr_bytes(&q.owner_info), b"owner info");
        assert_eq!(q.tz_offset, -5.0);
    }

    /// UNIT-PJSON-003
    #[test]
    fn pjson_003_upstream_v117_file() {
        let file = "{name:\"Up\",lat:1.5,lon:2.5,radio:{freq:869.6180,bw:62.5000,sf:8,cr:5,cad:1,\
            int_thr:0,rxgain:1,fem_rxgain:0,fem_txgain:0,tx:20,af:9.0000,rxdelay:0,\
            f_txdelay:0.5000,d_txdelay:0.3000,agc_int:0,hash_mode:1,multi_ack:0},\
            gps:{en:0,int:300,adv_loc:0},repeat:{disable:0},comp:{auto_max:3,defs_nm:\"\",\
            defs_key:\"000102030405060708090A0B0C0D0E0F\",pin:0,buzz_q:1,vibe_q:0,auto_add:0,\
            man_add:0,tel_base:0,tel_loc:0,tel_env:0,tz_offset:2},custom:{},\
            wifi:{ssid:\"x\",pwd:\"y\",enabled:1}}";
        let d = companion_defaults();
        let mut q = companion_defaults();
        load_companion(&mut q, file).unwrap();
        assert_eq!(cstr_bytes(&q.node_name), b"Up");
        assert!(q.sf == 8 && q.tx_power_dbm == 20 && q.freq == 869.618 && q.bw == 62.5);
        assert_eq!(q.client_repeat, 1);
        assert!(q.autoadd_max_hops == 3 && q.buzzer_quiet == 1 && q.tz_offset == 2.0);
        assert_eq!(q.default_scope_key[15], 0x0F);
        assert_eq!(cstr_bytes(&q.wifi_ssid), b"x");
        assert_eq!(cstr_bytes(&q.wifi_pwd), b"y");
        // No "zc" object: ZephCore's own fields keep their defaults.
        assert!(q.cad_auto == d.cad_auto && q.probe_interval == d.probe_interval);
        assert_eq!(q.wake_on_msg, d.wake_on_msg);
    }

    /// UNIT-PJSON-004
    #[test]
    fn pjson_004_broken_file_leaves_prefs_untouched() {
        for text in ["{name:\"x\"", "{radio:{sf:9}", "name:\"x\"}", "{na-me:1}"] {
            let mut q = sample();
            let before = q.clone();
            assert!(load_companion(&mut q, text).is_err(), "accepted: {text}");
            assert_eq!(q, before, "{text}");
            assert!(load_server(&mut q, text).is_err(), "accepted: {text}");
            assert_eq!(q, before, "{text}");
        }
        let mut q = sample();
        q.gps_enabled_set = 1;
        let before = server_text(&q);
        load_server(&mut q, "{}").unwrap();
        assert_eq!(server_text(&q), before);
    }

    /// UNIT-PJSON-005
    #[test]
    fn pjson_005_strings_roundtrip() {
        let mut p = sample();
        set_cstr(&mut p.node_name, "A \"q\" \\b \u{1F4E1}");
        set_cstr(&mut p.owner_info, "line1\nline2\r\"x\"");
        set_cstr(&mut p.wifi_pwd, "p\"w\\d");
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &server_text(&p)).unwrap();
        assert_eq!(cstr_bytes(&q.node_name), cstr_bytes(&p.node_name));
        assert_eq!(cstr_bytes(&q.owner_info), cstr_bytes(&p.owner_info));
        let mut r = companion_defaults();
        load_companion(&mut r, &companion_text(&p)).unwrap();
        assert_eq!(cstr_bytes(&r.wifi_pwd), cstr_bytes(&p.wifi_pwd));
    }

    /// UNIT-PJSON-006
    #[test]
    fn pjson_006_radio_floats_survive_four_decimals() {
        let freqs = [
            433.175_f32,
            433.875,
            868.1,
            869.4125,
            869.525,
            869.618,
            902.125,
            915.0,
            916.575,
            918.25,
            923.2,
        ];
        let bws = [
            7.8_f32, 10.4, 15.6, 20.8, 31.25, 41.7, 62.5, 125.0, 250.0, 500.0,
        ];
        for f in freqs {
            for bw in bws {
                let mut p = sample();
                p.freq = f;
                p.bw = bw;
                let mut q = companion_defaults();
                load_companion(&mut q, &companion_text(&p)).unwrap();
                assert!(
                    q.freq == f && q.bw == bw,
                    "freq {f} bw {bw} -> {} {}",
                    q.freq,
                    q.bw
                );
            }
        }
        // The 2.4 GHz ones, on the radio that has them.
        let b = BuildDefaults {
            radio_kind: crate::prefs::RadioKind::Lr2021,
            ..build()
        };
        for f in [2400.0_f32, 2450.12] {
            let mut p = sample();
            (p.freq, p.bw) = (f, 62.5);
            let mut q = companion_defaults();
            companion_from_json(&mut q, companion_text(&p).as_bytes(), &b).unwrap();
            assert_eq!((q.freq, q.bw), (f, 62.5));
        }
    }

    /// UNIT-PJSON-007
    #[test]
    fn pjson_007_implausible_radio_falls_back() {
        let mut q = NodePrefs::repeater(&build());
        load_server(
            &mut q,
            "{name:\"Z\",radio:{freq:5000,sf:9,tx:14},gps:{int:900}}",
        )
        .unwrap();
        assert_eq!(q.freq, crate::prefs::DEFAULT_FREQ_MHZ);
        assert_eq!(q.sf, crate::prefs::DEFAULT_SPREADING_FACTOR);
        assert_eq!(q.tx_power_dbm, build().tx_power_dbm);
        assert_eq!(cstr_bytes(&q.node_name), b"Z");
        assert_eq!(q.gps_interval, 900);
    }

    /// A bandwidth in range that is no LoRa bandwidth (100, 42 kHz) is refused by the loader
    /// as ZephCore 1.18.3 does: the radio preset falls back to the defaults.
    #[test]
    fn a_non_lora_bandwidth_falls_back() {
        for bw in ["100", "42", "203"] {
            let text = std::format!("{{name:\"Z\",radio:{{freq:915.5,bw:{bw},sf:9,cr:6}}}}");
            let mut q = NodePrefs::repeater(&build());
            load_server(&mut q, &text).unwrap();
            assert_eq!(q.freq, crate::prefs::DEFAULT_FREQ_MHZ, "server bw {bw}");
            assert_eq!(q.bw, crate::prefs::DEFAULT_BANDWIDTH_KHZ, "server bw {bw}");
            let mut q = companion_defaults();
            load_companion(&mut q, &text).unwrap();
            assert_eq!(
                q.bw,
                crate::prefs::DEFAULT_BANDWIDTH_KHZ,
                "companion bw {bw}"
            );
        }
        // A typed narrow bandwidth is kept.
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, "{radio:{freq:915.5,bw:10.4,sf:9,cr:6}}").unwrap();
        assert_eq!((q.freq, q.bw), (915.5, 10.4));
    }

    /// UNIT-PJSON-008
    #[test]
    fn pjson_008_server_gps_upgrade_once() {
        let mut q = companion_defaults();
        load_server(&mut q, "{name:\"R\",gps:{en:0,int:172800}}").unwrap();
        assert!(q.gps_enabled == 1 && q.gps_enabled_set == 1);

        // `gps off` after the upgrade is saved with the marker, so it holds.
        q.gps_enabled = 0;
        let text = server_text(&q);
        let mut r = companion_defaults();
        r.gps_enabled = 1;
        load_server(&mut r, &text).unwrap();
        assert!(r.gps_enabled == 0 && r.gps_enabled_set == 1);

        // The companion has no such history: its gps.en is taken as written.
        let mut c = companion_defaults();
        c.gps_enabled = 1;
        load_companion(&mut c, "{name:\"C\",gps:{en:0}}").unwrap();
        assert_eq!(c.gps_enabled, 0);
    }

    /// UNIT-PJSON-009
    #[test]
    fn pjson_009_quarter_hour_timezone() {
        let mut p = sample();
        p.tz_offset = 5.75;
        let mut q = companion_defaults();
        load_companion(&mut q, &companion_text(&p)).unwrap();
        assert_eq!(q.tz_offset, 5.75);
        p.tz_offset = -9.5;
        let mut q = companion_defaults();
        load_server(&mut q, &server_text(&p)).unwrap();
        assert_eq!(q.tz_offset, -9.5);
        // Upstream v1.18+ writes the float with four decimals.
        let mut q = companion_defaults();
        load_companion(&mut q, "{comp:{tz_offset:5.5000}}").unwrap();
        assert_eq!(q.tz_offset, 5.5);
        // Out of range and NaN values become 0. A value that is not a whole quarter hour is
        // kept as MeshCore 1.19 keeps it (ZephCore rounds it); the clock rounds it.
        load_companion(&mut q, "{comp:{tz_offset:20}}").unwrap();
        assert_eq!(q.tz_offset, 0.0);
        load_companion(&mut q, "{comp:{tz_offset:-12.5}}").unwrap();
        assert_eq!(q.tz_offset, 0.0);
        load_companion(&mut q, "{comp:{tz_offset:1.1}}").unwrap();
        assert_eq!(q.tz_offset, 1.1);
        assert_eq!(crate::prefs::tz_offset_minutes(q.tz_offset), 60);
        q.tz_offset = f32::NAN;
        q.sanitize(&crate::prefs::BuildDefaults::default());
        assert_eq!(q.tz_offset, 0.0);
        // `set tz.offset 5.3` on the companion survives a save and a load.
        p.tz_offset = 5.3;
        let mut q = companion_defaults();
        load_companion(&mut q, &companion_text(&p)).unwrap();
        assert_eq!(q.tz_offset, 5.3);
    }

    #[test]
    fn load_sanitises_values_off_flash() {
        let mut q = companion_defaults();
        load_companion(
            &mut q,
            "{lat:123,radio:{cr:99,tx:100,af:50},gps:{adv_loc:9,int:3},comp:{pin:1234567,\
             tel_base:7},zc:{leds_brightness:200,cad_off:50,probe_int:3,wake:7,auto_off_mv:100}}",
        )
        .unwrap();
        assert_eq!(q.node_lat, 0.0);
        assert_eq!(q.cr, 8);
        assert_eq!(q.tx_power_dbm, 30);
        assert_eq!(q.airtime_factor, 9.0);
        assert_eq!(q.advert_loc_policy, 0);
        assert_eq!(q.gps_interval, 10);
        assert_eq!(q.ble_pin, 0);
        assert_eq!(q.telemetry_mode_base, 0);
        assert_eq!(q.led_brightness, 100);
        assert_eq!(q.cad_offset, 0);
        assert_eq!(q.probe_interval, 10);
        assert_eq!(q.wake_on_msg, 1);
        assert_eq!(q.auto_shutdown_mv, 3200);
    }

    #[test]
    fn old_default_auto_shutdown_migrates_once() {
        // 3300 mV without the marker is the pre-2026-09-25 default.
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{auto_off_mv:3300}}").unwrap();
        assert_eq!((q.auto_shutdown_mv, q.auto_shutdown_set), (3200, 1));
        // With the marker it was a choice.
        let mut q = companion_defaults();
        load_companion(&mut q, "{zc:{auto_off_mv:3300,aoff_set:1}}").unwrap();
        assert_eq!(q.auto_shutdown_mv, 3300);
    }

    #[test]
    fn repeat_disable_maps_to_client_repeat() {
        let mut q = companion_defaults();
        load_companion(&mut q, "{repeat:{disable:0}}").unwrap();
        assert_eq!(q.client_repeat, 1);
        load_companion(&mut q, "{repeat:{disable:1}}").unwrap();
        assert_eq!(q.client_repeat, 0);
        // Absent key keeps the current value.
        q.client_repeat = 1;
        load_companion(&mut q, "{name:\"x\"}").unwrap();
        assert_eq!(q.client_repeat, 1);
    }

    #[test]
    fn worst_case_file_fits_the_buffer() {
        let mut p = sample();
        for f in [
            &mut p.node_name[..],
            &mut p.password,
            &mut p.guest_password,
            &mut p.ro_password,
            &mut p.owner_info,
            &mut p.default_scope_name,
            &mut p.wifi_ssid,
            &mut p.wifi_pwd,
        ] {
            let n = f.len() - 1;
            f[..n].fill(b'"');
            f[n] = 0;
        }
        p.node_lat = -89.123456;
        p.node_lon = -179.123456;
        for f in [
            &mut p.airtime_factor,
            &mut p.rx_delay_base,
            &mut p.tx_delay_factor,
            &mut p.direct_tx_delay_factor,
            &mut p.backoff_multiplier,
            &mut p.freq,
            &mut p.bw,
            &mut p.adc_multiplier,
            &mut p.tz_offset,
            &mut p.offgrid_home_freq,
        ] {
            *f = -4_294_967_000.0;
        }
        p.ble_pin = u32::MAX;
        p.gps_interval = u32::MAX;
        p.gps_standby_max = u32::MAX;
        p.discovery_mod_timestamp = u32::MAX;
        p.screen_off_secs = u16::MAX;
        p.auto_shutdown_mv = u16::MAX;
        p.v_battery_alert_mv = u16::MAX;
        for text in [companion_text(&p), server_text(&p)] {
            assert!(text.len() + 256 < PREFS_JSON_MAX, "{} bytes", text.len());
        }
    }

    /// The server text with the `bridge{}` object.
    fn bridge_text(p: &NodePrefs) -> String {
        let mut buf = [0u8; PREFS_JSON_MAX];
        let mut w = SliceWriter::new(&mut buf);
        server_to_json(p, &mut w, ServerJson { bridge: true }).unwrap();
        String::from_utf8(w.as_bytes().to_vec()).unwrap()
    }

    const BRIDGE_DEFAULT_OBJ: &str =
        "bridge:{en:1,delay:500,src:0,baud:115200,ch:1,secret:\"LVSITANOS\"},";

    /// `ro_pass` (MeshCore 1.19): written after `guest` only when set, so the defaults keep
    /// ZephCore's bytes; read back; absent reads as no read-only password.
    #[test]
    fn ro_pass_written_only_when_set_and_read_back() {
        let mut p = NodePrefs::repeater(&build());
        assert_eq!(p.ro_password, [0; 16]);
        assert!(!server_text(&p).contains("ro_pass"));
        set_cstr(&mut p.ro_password, "ro\"pw");
        let text = server_text(&p);
        assert!(
            text.contains(",guest:\"\",ro_pass:\"ro\\\"pw\",owner:"),
            "{text}"
        );
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(cstr_bytes(&q.ro_password), b"ro\"pw");
        // Stock 1.19 writes an empty one; ZephCore none: both leave it empty.
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, "{ro_pass:\"\"}").unwrap();
        assert_eq!(q.ro_password, [0; 16]);
        load_server(&mut q, golden::REPEATER_DEFAULT).unwrap();
        assert_eq!(q.ro_password, [0; 16]);
        // Longer than 15 bytes is cut and stays NUL-terminated.
        load_server(&mut q, "{ro_pass:\"0123456789abcdefXYZ\"}").unwrap();
        assert_eq!(cstr_bytes(&q.ro_password), b"0123456789abcde");
    }

    #[test]
    fn bridge_defaults_are_upstreams() {
        let p = NodePrefs::repeater(&build());
        assert_eq!(
            (p.bridge_enabled, p.bridge_delay, p.bridge_pkt_src),
            (1, 500, 0)
        );
        assert_eq!((p.bridge_baud, p.bridge_channel), (115_200, 1));
        assert_eq!(cstr_bytes(&p.bridge_secret), b"LVSITANOS");
        assert_eq!(p.bridge_secret[15], 0);
    }

    #[test]
    fn bridge_object_follows_radio_and_only_when_asked() {
        let p = NodePrefs::repeater(&build());
        let plain = server_text(&p);
        assert!(!plain.contains("bridge"), "non-bridge bytes are ZephCore's");
        assert_eq!(plain, golden::REPEATER_DEFAULT);
        let with = bridge_text(&p);
        let at = with.find("multi_ack:0},").unwrap() + "multi_ack:0},".len();
        assert_eq!(&with[at..at + BRIDGE_DEFAULT_OBJ.len()], BRIDGE_DEFAULT_OBJ);
        assert_eq!(with.replace(BRIDGE_DEFAULT_OBJ, ""), plain);
    }

    #[test]
    fn bridge_roundtrip() {
        let mut p = NodePrefs::repeater(&build());
        p.bridge_enabled = 0;
        p.bridge_delay = 1234;
        p.bridge_pkt_src = 1;
        p.bridge_baud = 38_400;
        p.bridge_channel = 11;
        set_cstr(&mut p.bridge_secret, "a\"b\\c");
        let text = bridge_text(&p);
        let mut q = NodePrefs::repeater(&build());
        load_server(&mut q, &text).unwrap();
        assert_eq!(bridge_text(&q), text);
        assert_eq!(
            (q.bridge_enabled, q.bridge_delay, q.bridge_pkt_src),
            (0, 1234, 1)
        );
        assert_eq!((q.bridge_baud, q.bridge_channel), (38_400, 11));
        assert_eq!(cstr_bytes(&q.bridge_secret), b"a\"b\\c");
    }

    #[test]
    fn bridge_object_in_upstream_layout_loads() {
        // Upstream's key order and spacing-free layout, with the object right after radio.
        let text = "{name:\"U\",radio:{freq:869.5250,bw:125.0000,sf:9,cr:5,tx:14},\
            bridge:{en:0,delay:250,src:1,baud:9600,ch:14,secret:\"abc\"},gps:{en:1}}";
        let mut p = NodePrefs::repeater(&build());
        load_server(&mut p, text).unwrap();
        assert_eq!(
            (p.bridge_enabled, p.bridge_delay, p.bridge_pkt_src),
            (0, 250, 1)
        );
        assert_eq!((p.bridge_baud, p.bridge_channel), (9600, 14));
        assert_eq!(cstr_bytes(&p.bridge_secret), b"abc");
    }

    #[test]
    fn bridge_absent_keeps_defaults_and_partial_keeps_rest() {
        let mut p = NodePrefs::repeater(&build());
        load_server(&mut p, "{name:\"x\"}").unwrap();
        assert_eq!(
            bridge_text(&p),
            bridge_text(&NodePrefs::repeater(&build())).replace("\"Repeater\"", "\"x\"")
        );
        load_server(&mut p, "{bridge:{delay:7}}").unwrap();
        assert_eq!(
            (p.bridge_delay, p.bridge_baud, p.bridge_channel),
            (7, 115_200, 1)
        );
    }

    #[test]
    fn bridge_values_are_clamped_on_load() {
        let mut p = NodePrefs::repeater(&build());
        load_server(
            &mut p,
            "{bridge:{en:7,delay:65535,src:9,baud:300,ch:200,secret:\"0123456789ABCDEFGHIJ\"}}",
        )
        .unwrap();
        assert_eq!(
            (p.bridge_enabled, p.bridge_delay, p.bridge_pkt_src),
            (1, 10_000, 1)
        );
        assert_eq!((p.bridge_baud, p.bridge_channel), (9600, 14));
        assert_eq!(cstr_bytes(&p.bridge_secret), b"0123456789ABCDE");
        assert_eq!(p.bridge_secret[15], 0);
        load_server(&mut p, "{bridge:{baud:4000000,delay:0,ch:0}}").unwrap();
        assert_eq!(
            (p.bridge_baud, p.bridge_delay, p.bridge_channel),
            (115_200, 0, 0)
        );
    }

    #[test]
    fn non_bridge_save_drops_the_object_but_keeps_loading_it() {
        let mut p = NodePrefs::repeater(&build());
        load_server(&mut p, "{bridge:{delay:9,secret:\"zz\"}}").unwrap();
        assert_eq!(p.bridge_delay, 9);
        assert!(!server_text(&p).contains("bridge"));
    }

    #[test]
    fn bridge_object_fits_the_size_bound() {
        let mut p = sample();
        p.bridge_secret = [b'"'; 16];
        p.bridge_secret[15] = 0;
        p.bridge_delay = 10_000;
        p.bridge_baud = 115_200;
        assert!(bridge_text(&p).len() + 256 < PREFS_JSON_MAX);
    }

    #[test]
    fn corrupt_input_never_panics() {
        // Deterministic xorshift garbage and byte-flipped real files.
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let seeds = [
            golden::COMPANION_SAMPLE,
            golden::SERVER_SAMPLE,
            golden::COMPANION_ODD,
        ];
        for round in 0..400 {
            let mut data: std::vec::Vec<u8> = if round % 2 == 0 {
                seeds[round % 3].as_bytes().to_vec()
            } else {
                (0..(next() % 300))
                    .map(|_| next().to_le_bytes()[0])
                    .collect()
            };
            if round % 2 == 0 && !data.is_empty() {
                for _ in 0..(next() % 6) {
                    let i = usize::try_from(next()).unwrap() % data.len();
                    data[i] = next().to_le_bytes()[1];
                }
                let cut = usize::try_from(next()).unwrap() % (data.len() + 1);
                data.truncate(cut);
            }
            let mut c = companion_defaults();
            let mut s = NodePrefs::repeater(&build());
            let _ = companion_from_json(&mut c, &data, &build());
            let _ = server_from_json(&mut s, &data, &build());
            // Whatever loaded must still serialise.
            let _: String = companion_text(&c);
            let _: String = server_text(&s);
        }
    }
}
