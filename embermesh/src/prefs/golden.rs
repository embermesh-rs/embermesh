//! Golden values produced by compiling ZephCore's own (1.18.3) `PrefsJson.cpp`, `PrefsCodec.cpp`
//! and `ConfigSerializer.cpp` on the host (g++ 17, `-DCONFIG_ZEPHCORE_AUTO_SHUTDOWN_MILLIVOLTS=3200
//! -DCONFIG_ZEPHCORE_GPS_POLL_INTERVAL_SEC=300 -DCONFIG_ZEPHCORE_REPEATER_GPS_INTERVAL_SEC=172800`)
//! and dumping the output for the fixtures in `tests/unit/prefs_json_tests.cpp` (`sample()`),
//! the role constructors and `initNodePrefs()`. Regenerate with the same driver; do not edit.

use std::string::String;
use std::vec::Vec;

/// Decodes a lower-case hex string.
pub(crate) fn hex(s: &str) -> Vec<u8> {
    s.as_bytes()
        .chunks(2)
        .map(|p| u8::from_str_radix(core::str::from_utf8(p).unwrap(), 16).unwrap())
        .collect()
}

/// Lossy text of a serialised prefs file.
pub(crate) fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub(crate) const COMPANION_DEFAULT: &str = r##"{name:"",lat:0,lon:0,radio:{freq:869.6180,bw:62.5000,sf:7,cr:5,int_thr:0,rxgain:1,fem_rxgain:1,tx:22,af:9.0000,rxdelay:0,f_txdelay:0.5000,d_txdelay:0.3000,hash_mode:1,multi_ack:0},gps:{en:0,int:300,adv_loc:0,ffix:-1},repeat:{disable:1},comp:{auto_max:0,defs_nm:"",defs_key:"00000000000000000000000000000000",pin:0,ble_name:"",buzz_q:0,auto_add:0,man_add:0,tel_base:0,tel_loc:0,tel_env:0,tz_offset:0},wifi:{ssid:"",pwd:"",enabled:1},zc:{leds_off:0,leds_radio:0,leds_hb:0,leds_brightness:100,rx_dc:0,mts:0,cad_auto:1,cad_off:0,cad_base:0,probe_int:15,busycap:15,cad_ceil:15,xsf:"000000",disp_rot:0,in_rot:0,pwr_sav_set:1,gps_stby:3600,ble_off:0,bright:0,wake:1,scr_off:0,auto_off_mv:3200,aoff_set:1,vc_en:1,vc_flags:0,vbat_mv:65535,adc_mult:0,pwr_sav_en:0,og_home:0}}"##;

pub(crate) const REPEATER_DEFAULT: &str = r##"{name:"Repeater",pass:"password",guest:"",owner:"",adv_int:0,f_adv_int:47,lat:0,lon:0,radio:{freq:869.6180,bw:62.5000,sf:7,cr:5,int_thr:0,rxgain:1,fem_rxgain:1,tx:22,af:9.0000,rxdelay:0,f_txdelay:0.5000,d_txdelay:0.3000,hash_mode:1,multi_ack:0},gps:{en:1,int:172800,adv_loc:2,ffix:-1},repeat:{disable:0,f_max:64,f_max_uns:64,f_max_adv:8,loop:2},room:{rd_only:0},power:{adc_mult:0,pwr_sav_en:0},zc:{leds_off:0,leds_radio:0,leds_hb:0,leds_brightness:100,rx_dc:0,mts:0,cad_auto:1,cad_off:0,cad_base:0,probe_int:15,busycap:15,cad_ceil:15,xsf:"000000",disp_rot:0,in_rot:0,pwr_sav_set:1,gps_stby:3600,tz_offset:0,backoff:0.2000,disc_ts:0,gps_set:1,twin:1,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

pub(crate) const ROOM_DEFAULT: &str = r##"{name:"Room",pass:"password",guest:"",owner:"",adv_int:0,f_adv_int:47,lat:0,lon:0,radio:{freq:869.6180,bw:62.5000,sf:7,cr:5,int_thr:0,rxgain:1,fem_rxgain:1,tx:22,af:9.0000,rxdelay:0,f_txdelay:0.5000,d_txdelay:0.3000,hash_mode:1,multi_ack:0},gps:{en:1,int:172800,adv_loc:2,ffix:-1},repeat:{disable:1,f_max:64,f_max_uns:64,f_max_adv:8,loop:0},room:{rd_only:0},power:{adc_mult:0,pwr_sav_en:0},zc:{leds_off:0,leds_radio:0,leds_hb:0,leds_brightness:100,rx_dc:0,mts:0,cad_auto:1,cad_off:0,cad_base:0,probe_int:15,busycap:15,cad_ceil:15,xsf:"000000",disp_rot:0,in_rot:0,pwr_sav_set:1,gps_stby:3600,tz_offset:0,backoff:0.2000,disc_ts:0,gps_set:1,twin:1,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

pub(crate) const COMPANION_SAMPLE: &str = r##"{name:"Node-Test",lat:47.500000,lon:19.040000,radio:{freq:869.5250,bw:125.0000,sf:9,cr:6,int_thr:7,rxgain:0,fem_rxgain:0,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.7000,d_txdelay:0.4000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:1800},repeat:{disable:0},comp:{auto_max:5,defs_nm:"#hu",defs_key:"0102030405060708090A0B0C0D0E0F10",pin:123456,ble_name:"My Radio",buzz_q:1,auto_add:30,man_add:1,tel_base:1,tel_loc:2,tel_env:1,tz_offset:-5.0000},wifi:{ssid:"MyNet",pwd:"secret",enabled:0},zc:{leds_off:1,leds_radio:1,leds_hb:2,leds_brightness:42,rx_dc:1,mts:1,cad_auto:0,cad_off:-3,cad_base:21,probe_int:30,busycap:40,cad_ceil:42,xsf:"0A0B00",disp_rot:1,in_rot:1,pwr_sav_set:1,gps_stby:3600,ble_off:1,bright:50,wake:0,scr_off:60,auto_off_mv:3300,aoff_set:1,vc_en:0,vc_flags:129,vbat_mv:3500,adc_mult:1.2500,pwr_sav_en:1,og_home:869.6180}}"##;

pub(crate) const SERVER_SAMPLE: &str = r##"{name:"Node-Test",pass:"adminpw",guest:"guestpw",owner:"owner info",adv_int:30,f_adv_int:12,lat:47.500000,lon:19.040000,radio:{freq:869.5250,bw:125.0000,sf:9,cr:6,int_thr:7,rxgain:0,fem_rxgain:0,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.7000,d_txdelay:0.4000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:1800},repeat:{disable:1,f_max:20,f_max_uns:10,f_max_adv:4,loop:3},room:{rd_only:1},power:{adc_mult:1.2500,pwr_sav_en:1},zc:{leds_off:1,leds_radio:1,leds_hb:2,leds_brightness:42,rx_dc:1,mts:1,cad_auto:0,cad_off:-3,cad_base:21,probe_int:30,busycap:40,cad_ceil:42,xsf:"0A0B00",disp_rot:1,in_rot:1,pwr_sav_set:1,gps_stby:3600,tz_offset:-5.0000,backoff:0.6000,disc_ts:123456,gps_set:0,twin:0,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

pub(crate) const COMPANION_ODD: &str = r##"{name:"A \"q\" \\b 📡",lat:-33.868800,lon:151.209300,radio:{freq:2450.1201,bw:7.8000,sf:9,cr:6,int_thr:7,rxgain:0,fem_rxgain:0,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.7000,d_txdelay:0.4000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:1800},repeat:{disable:0},comp:{auto_max:5,defs_nm:"#hu",defs_key:"0102030405060708090A0B0C0D0E0F10",pin:123456,ble_name:"My Radio",buzz_q:1,auto_add:30,man_add:1,tel_base:1,tel_loc:2,tel_env:1,tz_offset:5.7500},wifi:{ssid:"MyNet",pwd:"p\"w\\d",enabled:0},zc:{leds_off:1,leds_radio:1,leds_hb:2,leds_brightness:42,rx_dc:1,mts:1,cad_auto:0,cad_off:-3,cad_base:21,probe_int:30,busycap:40,cad_ceil:42,xsf:"0A0B00",disp_rot:1,in_rot:1,pwr_sav_set:1,gps_stby:3600,ble_off:1,bright:50,wake:0,scr_off:60,auto_off_mv:3300,aoff_set:1,vc_en:0,vc_flags:129,vbat_mv:3500,adc_mult:1.2500,pwr_sav_en:1,og_home:869.6180}}"##;

pub(crate) const SERVER_ODD: &str = r##"{name:"A \"q\" \\b 📡",pass:"adminpw",guest:"guestpw",owner:"line1\nline2\r\"x\"",adv_int:30,f_adv_int:12,lat:-33.868800,lon:151.209300,radio:{freq:2450.1201,bw:7.8000,sf:9,cr:6,int_thr:7,rxgain:0,fem_rxgain:0,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.7000,d_txdelay:0.4000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:1800},repeat:{disable:1,f_max:20,f_max_uns:10,f_max_adv:4,loop:3},room:{rd_only:1},power:{adc_mult:1.2500,pwr_sav_en:1},zc:{leds_off:1,leds_radio:1,leds_hb:2,leds_brightness:42,rx_dc:1,mts:1,cad_auto:0,cad_off:-3,cad_base:21,probe_int:30,busycap:40,cad_ceil:42,xsf:"0A0B00",disp_rot:1,in_rot:1,pwr_sav_set:1,gps_stby:3600,tz_offset:5.7500,backoff:0.6000,disc_ts:123456,gps_set:0,twin:0,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

pub(crate) const COMPANION_LEGACY_BIN: &str = "000060404e6f64652d546573740000000000000000000000000000000000000000000000000000000000000000c047400ad7a3703d0a33409a615944090601010000fa420e0102010000c03f0101020040e201000101580200001e0500010000236875000000000000000000000000000000000000000000000000000000000102030405060708090a0b0c0d0e0f100132003c00e40c010100ac0d00fd1e280000a03f0a0b008100010115fb0102004d794e65740000000000000000000000000000000000000000000000000000000073656372657400000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

pub(crate) const COMPANION_LEGACY_JSON: &str = r##"{name:"Node-Test",lat:47.500000,lon:19.040000,radio:{freq:869.5250,bw:125.0000,sf:9,cr:6,int_thr:0,rxgain:0,fem_rxgain:0,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.5000,d_txdelay:0.3000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:-1},repeat:{disable:0},comp:{auto_max:5,defs_nm:"#hu",defs_key:"0102030405060708090A0B0C0D0E0F10",pin:123456,ble_name:"",buzz_q:1,auto_add:30,man_add:1,tel_base:1,tel_loc:2,tel_env:1,tz_offset:-5.0000},wifi:{ssid:"MyNet",pwd:"secret",enabled:0},zc:{leds_off:1,leds_radio:1,leds_hb:2,leds_brightness:100,rx_dc:1,mts:1,cad_auto:0,cad_off:-3,cad_base:21,probe_int:30,busycap:40,cad_ceil:15,xsf:"0A0B00",disp_rot:1,in_rot:1,pwr_sav_set:1,gps_stby:3600,ble_off:1,bright:50,wake:0,scr_off:60,auto_off_mv:3200,aoff_set:1,vc_en:0,vc_flags:129,vbat_mv:3500,adc_mult:1.2500,pwr_sav_en:0,og_home:0}}"##;

pub(crate) const COMPANION_LEGACY_SHORT_JSON: &str = r##"{name:"Node-Test",lat:47.500000,lon:19.040000,radio:{freq:869.5250,bw:125.0000,sf:9,cr:6,int_thr:0,rxgain:0,fem_rxgain:1,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.5000,d_txdelay:0.3000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:-1},repeat:{disable:0},comp:{auto_max:5,defs_nm:"",defs_key:"00000000000000000000000000000000",pin:123456,ble_name:"",buzz_q:1,auto_add:30,man_add:1,tel_base:1,tel_loc:2,tel_env:1,tz_offset:0},wifi:{ssid:"",pwd:"",enabled:1},zc:{leds_off:1,leds_radio:0,leds_hb:0,leds_brightness:100,rx_dc:0,mts:0,cad_auto:1,cad_off:0,cad_base:0,probe_int:15,busycap:15,cad_ceil:15,xsf:"000000",disp_rot:0,in_rot:0,pwr_sav_set:1,gps_stby:3600,ble_off:0,bright:0,wake:1,scr_off:0,auto_off_mv:3200,aoff_set:1,vc_en:1,vc_flags:0,vbat_mv:65535,adc_mult:0,pwr_sav_en:0,og_home:0}}"##;

pub(crate) const SERVER_LEGACY_BIN: &str = "000060404e6f64652d546573740000000000000000000000000000000000000000000000000000000000000000c047400ad7a3703d0a334061646d696e70770000000000000000009a6159440e011e000000c03f3333333f67756573747077000000000000000000cdcccc3e9a99193f090601010000fa42a1020300140c07000000000000000000000000000000000000000000000000000100000001580200000140e201000000a03f6f776e657220696e666f0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000100000a040100fd1e280a0b0000010115fb0102";

pub(crate) const SERVER_LEGACY_JSON_311: &str = r##"{name:"Node-Test",pass:"adminpw",guest:"guestpw",owner:"owner info",adv_int:30,f_adv_int:12,lat:47.500000,lon:19.040000,radio:{freq:869.5250,bw:125.0000,sf:9,cr:6,int_thr:7,rxgain:0,fem_rxgain:0,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.7000,d_txdelay:0.4000,hash_mode:2,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:-1},repeat:{disable:1,f_max:20,f_max_uns:10,f_max_adv:4,loop:3},room:{rd_only:1},power:{adc_mult:1.2500,pwr_sav_en:1},zc:{leds_off:1,leds_radio:1,leds_hb:2,leds_brightness:100,rx_dc:1,mts:1,cad_auto:0,cad_off:-3,cad_base:21,probe_int:30,busycap:40,cad_ceil:15,xsf:"0A0B00",disp_rot:1,in_rot:1,pwr_sav_set:1,gps_stby:3600,tz_offset:-5.0000,backoff:0.6000,disc_ts:123456,gps_set:1,twin:1,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

pub(crate) const SERVER_LEGACY_JSON_200: &str = r##"{name:"Node-Test",pass:"adminpw",guest:"guestpw",owner:"owner info",adv_int:30,f_adv_int:12,lat:47.500000,lon:19.040000,radio:{freq:869.5250,bw:125.0000,sf:9,cr:6,int_thr:7,rxgain:1,fem_rxgain:1,tx:14,af:3.5000,rxdelay:1.5000,f_txdelay:0.7000,d_txdelay:0.4000,hash_mode:1,multi_ack:1},gps:{en:1,int:600,adv_loc:1,ffix:-1},repeat:{disable:1,f_max:20,f_max_uns:64,f_max_adv:8,loop:2},room:{rd_only:1},power:{adc_mult:1.2500,pwr_sav_en:1},zc:{leds_off:1,leds_radio:0,leds_hb:0,leds_brightness:100,rx_dc:0,mts:0,cad_auto:1,cad_off:0,cad_base:0,probe_int:15,busycap:15,cad_ceil:15,xsf:"000000",disp_rot:0,in_rot:0,pwr_sav_set:1,gps_stby:3600,tz_offset:0,backoff:0.6000,disc_ts:123456,gps_set:1,twin:1,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

pub(crate) const SERVER_LEGACY_JSON_60: &str = r##"{name:"Node-Test",pass:"admiword",guest:"",owner:"",adv_int:0,f_adv_int:47,lat:47.500000,lon:19.040000,radio:{freq:869.6180,bw:62.5000,sf:7,cr:5,int_thr:0,rxgain:1,fem_rxgain:1,tx:22,af:3.5000,rxdelay:0,f_txdelay:0.5000,d_txdelay:0.3000,hash_mode:1,multi_ack:0},gps:{en:1,int:172800,adv_loc:2,ffix:-1},repeat:{disable:0,f_max:64,f_max_uns:64,f_max_adv:8,loop:2},room:{rd_only:0},power:{adc_mult:0,pwr_sav_en:0},zc:{leds_off:0,leds_radio:0,leds_hb:0,leds_brightness:100,rx_dc:0,mts:0,cad_auto:1,cad_off:0,cad_base:0,probe_int:15,busycap:15,cad_ceil:15,xsf:"000000",disp_rot:0,in_rot:0,pwr_sav_set:1,gps_stby:3600,tz_offset:0,backoff:0.2000,disc_ts:0,gps_set:1,twin:1,fwd_filter:1,fwd_sweep:1,rad:0,rad_int:3600,lowbatt:0,lb_eco:3300,lb_sleep:3200,lb_resume:3600,eco:0}}"##;

use super::{BuildDefaults, NodePrefs, json, set_cstr};
use meshcore::config::SliceWriter;

/// The build the goldens were produced with.
pub(crate) fn build() -> BuildDefaults {
    BuildDefaults::default()
}

/// `sample()` of ZephCore `tests/support/prefs_layout.h`: every serialised field off its default.
pub(crate) fn sample() -> NodePrefs {
    let mut p = NodePrefs::new(&build());
    p.airtime_factor = 3.5;
    set_cstr(&mut p.node_name, "Node-Test");
    p.node_lat = 47.5;
    p.node_lon = 19.04;
    set_cstr(&mut p.password, "adminpw");
    set_cstr(&mut p.guest_password, "guestpw");
    p.freq = 869.525;
    p.sf = 9;
    p.cr = 6;
    p.bw = 125.0;
    p.tx_power_dbm = 14;
    p.disable_fwd = 1;
    p.advert_interval = 30;
    p.flood_advert_interval = 12;
    p.rx_delay_base = 1.5;
    p.tx_delay_factor = 0.7;
    p.direct_tx_delay_factor = 0.4;
    p.backoff_multiplier = 0.6;
    p.allow_read_only = 1;
    p.multi_acks = 1;
    p.flood_max = 20;
    p.flood_max_unscoped = 10;
    p.flood_max_advert = 4;
    p.interference_threshold = 7;
    p.leds_disabled = 1;
    p.leds_radio_mode = 1; // LEDS_RADIO_RX
    p.leds_hb_mode = 2; // LEDS_HB_UNREAD
    p.led_brightness = 42;
    p.powersaving_enabled = 1;
    p.gps_enabled = 1;
    p.gps_interval = 600;
    p.advert_loc_policy = 1; // ADVERT_LOC_SHARE
    p.discovery_mod_timestamp = 123_456;
    p.adc_multiplier = 1.25;
    set_cstr(&mut p.owner_info, "owner info");
    p.rx_boost = 0;
    p.fem_rxgain = 0;
    p.rx_duty_cycle = 1;
    p.meshtimesync = 1;
    p.cad_auto = 0;
    p.cad_offset = -3;
    p.probe_interval = 30;
    p.cad_busycap = 40;
    p.extra_sf = [10, 11, 0];
    p.display_rotate = 1;
    p.input_rotate = 1;
    p.tz_offset = -5.0;
    p.cad_base = 21;
    p.manual_add_contacts = 1;
    p.telemetry_mode_base = 1;
    p.telemetry_mode_loc = 2;
    p.telemetry_mode_env = 1;
    p.ble_pin = 123_456;
    p.buzzer_quiet = 1;
    p.autoadd_config = 0x1E;
    p.client_repeat = 1;
    p.path_hash_mode = 2;
    p.autoadd_max_hops = 5;
    p.loop_detect = 3;
    set_cstr(&mut p.default_scope_name, "#hu");
    for (i, b) in p.default_scope_key.iter_mut().enumerate() {
        *b = u8::try_from(i + 1).unwrap();
    }
    p.ble_disabled = 1;
    p.display_brightness = 50;
    p.wake_on_msg = 0;
    p.screen_off_secs = 60;
    p.auto_shutdown_mv = 3300;
    p.v_contact_enabled = 0;
    p.v_battery_alert_mv = 3500;
    p.v_contact_flags = 0x81;
    p.wifi_enabled = 0;
    p.offgrid_home_freq = 869.618;
    set_cstr(&mut p.wifi_ssid, "MyNet");
    set_cstr(&mut p.wifi_pwd, "secret");
    // ZephCore 1.18.3 fields (kept for the round trip).
    p.gps_first_fix = 1800;
    set_cstr(&mut p.ble_name, "My Radio");
    p.cad_ceiling = 42;
    p.twin_guard = 0;
    // The companion's role default, so the companion goldens stay byte-identical to ZephCore's
    // (a non-default value would add a `f_retry` key). Servers use `server_sample`.
    p.flood_retry = crate::prefs::FLOOD_RETRY_COMPANION;
    p
}

/// `sample()` with `zc.dmg` set to `dmg`. Not a ZephCore golden: ZephCore has no such key,
/// so this only exercises this port's key on top of the companion sample.
pub(crate) fn sample_with_dmg(dmg: u8) -> NodePrefs {
    let mut p = sample();
    p.dmg = dmg;
    p
}

/// `sample()` for the server roles, whose `flood_retry` default is 0.
pub(crate) fn server_sample() -> NodePrefs {
    let mut p = sample();
    p.flood_retry = 0;
    p
}

/// The companion `prefs.json` text for `p`.
pub(crate) fn companion_text(p: &NodePrefs) -> String {
    let mut buf = [0u8; json::PREFS_JSON_MAX];
    let mut w = SliceWriter::new(&mut buf);
    json::companion_to_json(p, &mut w).unwrap();
    text(w.as_bytes())
}

/// The server `prefs.json` text for `p`.
pub(crate) fn server_text(p: &NodePrefs) -> String {
    let mut buf = [0u8; json::PREFS_JSON_MAX];
    let mut w = SliceWriter::new(&mut buf);
    json::server_to_json(p, &mut w, json::ServerJson { bridge: false }).unwrap();
    text(w.as_bytes())
}
