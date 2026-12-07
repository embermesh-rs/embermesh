//! Telemetry shared by the sensor and the repeater: the reading both build, the subscriber
//! delta test of their pushes (`telemHasChanged`), and the MeshCore 1.19 location rules for
//! shared (read-only) logins.

use meshcore::acl::SensorExtra;
use meshcore::lpp::{LPP_GPS, LppData};

use crate::board::{Board, TelemetryLpp};
use crate::roles::sensor::{TELEM_CHANNEL_SELF, put_rounded};

/// The telemetry of `SensorMesh::handleRequest` and `loop` (and of the repeater pushes): the battery voltage on channel 1
/// (when the board can measure it), the board's sensors allowed by `perm_mask`, then the MCU
/// temperature on channel 1. A full buffer drops what does not fit.
pub(crate) fn build_telemetry(board: &mut dyn Board, perm_mask: u8, out: &mut TelemetryLpp) {
    out.reset();
    if let Some(mv) = board.battery_mv() {
        let _ = out.add_voltage(TELEM_CHANNEL_SELF, f32::from(mv) / 1000.0);
    }
    board.query_sensors(perm_mask, out);
    // The MCU temperature is overridden by an external sensor on the same channel (the app
    // reads the first value).
    if let Some(t) = board.mcu_temperature_c().filter(|t| !t.is_nan()) {
        let _ = out.add_temperature(TELEM_CHANNEL_SELF, t);
    }
}

/// `copyTelemWithoutGPS` (MeshCore 1.19): copies the LPP records of `lpp` but the `LPP_GPS`
/// ones into `dest`; returns the bytes written. A truncated last record ends the copy.
pub(crate) fn copy_telem_without_gps(dest: &mut [u8], lpp: &[u8]) -> usize {
    let (mut i, mut n) = (0, 0);
    while i + 2 < lpp.len() {
        let sz = 2 + LppData::data_size(lpp[i + 1]);
        if i + sz > lpp.len() || n + sz > dest.len() {
            break; // truncated record (or no room, which a packet-sized buffer never hits)
        }
        if lpp[i + 1] != LPP_GPS {
            dest[n..n + sz].copy_from_slice(&lpp[i..i + sz]);
            n += sz;
        }
        i += sz;
    }
    n
}

/// `hasGPSDelta` (MeshCore 1.19): whether a subscription's min-delta list watches `LPP_GPS`.
pub(crate) fn has_gps_delta(deltas: &[u8]) -> bool {
    let mut i = 0;
    while i + 2 < deltas.len() {
        if deltas[i + 1] == LPP_GPS {
            return true;
        }
        i += 2 + LppData::data_size(deltas[i + 1]);
    }
    false
}

/// `findTelemValue`: the first value of `channel` and `ty` in an LPP buffer.
pub(crate) fn find_telem_value(buf: &[u8], channel: u8, ty: u8) -> Option<f32> {
    let mut i = 0;
    while i + 2 < buf.len() {
        let (ch, t) = (buf[i], buf[i + 1]);
        i += 2;
        let sz = LppData::data_size(t);
        if ch == channel && t == ty {
            return LppData::get_float(
                buf.get(i..).unwrap_or_default(),
                sz,
                LppData::multiplier(t),
                LppData::is_signed(t),
            );
        }
        i += sz;
    }
    None
}

/// `telemHasChanged`: whether any value a subscriber watches moved by more than its minimum
/// delta since the snapshot. When one did, the snapshot is replaced by the current values of
/// all watched channels.
///
/// `min_deltas` is a list of `[channel][type][delta]` records, the delta in the type's own
/// encoding. A record that does not fit in `min_deltas_len` ends the list (upstream would read
/// past it).
pub(crate) fn telem_has_changed(s: &mut SensorExtra, lpp: &[u8]) -> bool {
    let len = usize::from(s.min_deltas_len).min(s.min_deltas.len());
    let mut changed = false;
    let mut i = 0;
    while i + 2 < len {
        let (ch, t) = (s.min_deltas[i], s.min_deltas[i + 1]);
        let sz = LppData::data_size(t);
        if i + 2 + sz > len {
            break;
        }
        let (mult, signed) = (LppData::multiplier(t), LppData::is_signed(t));
        let min_delta = LppData::get_float(&s.min_deltas[i + 2..len], sz, mult, signed);
        let prev = LppData::get_float(&s.prev_telem[i + 2..len], sz, mult, signed);
        if let (Some(min_delta), Some(pv)) = (min_delta, prev) {
            let v = find_telem_value(lpp, ch, t).unwrap_or(0.0);
            if (v - pv).abs() > min_delta {
                changed = true;
            }
        }
        i += 2 + sz;
    }
    if changed {
        // Snapshot the watched values for the next reading.
        let mut i = 0;
        while i + 2 < len {
            let (ch, t) = (s.min_deltas[i], s.min_deltas[i + 1]);
            let sz = LppData::data_size(t);
            if i + 2 + sz > len {
                break;
            }
            s.prev_telem[i] = ch;
            s.prev_telem[i + 1] = t;
            let v = find_telem_value(lpp, ch, t).unwrap_or(0.0);
            // The same rounding as the telemetry itself.
            put_rounded(&mut s.prev_telem[i + 2..len], v, t);
            i += 2 + sz;
        }
    }
    changed
}
