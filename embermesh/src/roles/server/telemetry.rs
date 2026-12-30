//! Telemetry shared by the sensor and the repeater: the reading both build, the telemetry
//! request mask, the subscriptions (`REQ_TYPE_SUBSCRIBE` and the pushes of `loop`), the
//! subscriber delta test of the pushes (`telemHasChanged`), and the MeshCore 1.19 location rules
//! for shared (read-only) logins.

use meshcore::acl::{
    ClientAcl, ClientInfo, OUT_PATH_UNKNOWN, PERM_ACL_GUEST, PERM_ACL_ROLE_MASK, SensorExtra,
};
use meshcore::consts::{MAX_PACKET_PAYLOAD, PAYLOAD_TYPE_RESPONSE};
use meshcore::envelope::Envelope;
use meshcore::identity::Identity;
use meshcore::lpp::{LPP_DISTANCE, LPP_GPS, LppData};
use meshcore::mesh::MeshCtx;
use meshcore::region::{MAX_REGION_ENTRIES, RegionEntry, RegionMap};
use meshcore::time::UniqueTime;
use meshcore::transport_key::{TransportKey, TransportKeyStore};

use super::login::{Secret, read_u32};
use super::scope::send_flood_scoped;
use crate::board::{Board, TelemetryLpp};
use crate::gps::TELEM_PERM_LOCATION;
use crate::roles::sensor::{TELEM_CHANNEL_SELF, put_rounded};

/// Longest subscription a SUBSCRIBE is granted, seconds (`TELEM_SUBSCRIBE_MAX_SECS` of the
/// MeshCore 1.19 repeater; the sensor is held to it too).
pub const TELEM_SUBSCRIBE_MAX_SECS: u16 = 3600;

/// Most active subscriptions that shared (read-only) logins may hold at once. Every push to a
/// client without a known path is a flood, so the shared password must not let any number of
/// keys subscribe.
pub(crate) const MAX_SHARED_SUBSCRIPTIONS: usize = 4;

/// The telemetry mask of a `REQ_TYPE_GET_TELEMETRY_DATA` request `req` (the type byte, then the
/// inverse permission mask) from `c` (MeshCore 1.19 `SensorMesh::handleRequest`): a guest gets
/// the base telemetry only (mask 0), a shared (read-only) login no location.
pub(crate) fn telemetry_mask(c: &ClientInfo, req: &[u8]) -> u8 {
    let perms = if c.is_admin() { 0xFF } else { c.permissions };
    let mask = !req.get(1).copied().unwrap_or(0);
    if perms & PERM_ACL_ROLE_MASK == PERM_ACL_GUEST {
        0
    } else if c.shared_login {
        mask & !TELEM_PERM_LOCATION
    } else {
        mask
    }
}

/// Whether `c` holds a subscription that has not expired at `curr`.
pub(crate) fn is_subscribed(c: &ClientInfo, curr: u32) -> bool {
    c.permissions != 0
        && c.extra.sensor.scope_region_id != 0
        && c.extra.sensor.min_deltas_len != 0
        && curr <= c.sensor_expiry()
}

/// Whether any client holds a subscription that has not expired at `curr`.
pub(crate) fn has_subscribers(acl: &ClientAcl, curr: u32) -> bool {
    acl.iter().any(|c| is_subscribed(c, curr))
}

/// `REQ_TYPE_SUBSCRIBE` (MeshCore 1.19): `payload` is
/// `[push_tag u32][timeout u16][res][min_deltas_len][min_deltas..]` from `client`, `region` the
/// request's region, else the default region. The timeout is capped at `max_timeout`. The reply
/// (into `reply[4..]`) is `[timeout u16][0 0][scope name]`, or `[0 0 0 0]` when refused: no
/// scope, a delta list outside 3..=14 bytes, a shared read-only login that watches `LPP_GPS`
/// (such a login gets no location), or, unlike upstream, a shared login while
/// [`MAX_SHARED_SUBSCRIPTIONS`] other shared logins hold one. A delta list shorter than
/// `min_deltas_len` is padded with zeros, and the `LPP_GPS` test reads the padded list. The
/// snapshot of the last push is kept, as upstream. Returns the reply length, 0 for an unknown
/// client.
pub(crate) fn subscribe(
    acl: &mut ClientAcl,
    client: &Identity,
    region: Option<RegionEntry>,
    rtc_now: u32,
    payload: &[u8],
    max_timeout: u16,
    reply: &mut [u8; MAX_PACKET_PAYLOAD],
) -> usize {
    let at = |i: usize| payload.get(i).copied().unwrap_or(0);
    let push_tag = read_u32(payload);
    let timeout = u16::from_le_bytes([at(4), at(5)]).min(max_timeout);
    let n = usize::from(at(7));
    let others_shared = acl
        .iter()
        .filter(|c| c.shared_login && c.id != *client && is_subscribed(c, rtc_now))
        .count();
    let Some(c) = acl.get_client_mut(&client.pub_key) else {
        return 0;
    };
    c.extra.sensor.push_tag = push_tag;
    // A short request keeps zeros for what it left out.
    let mut deltas = [0u8; 14];
    let given = payload.get(8..).unwrap_or_default();
    let k = given.len().min(n).min(deltas.len());
    deltas[..k].copy_from_slice(&given[..k]);
    let valid = (3..=deltas.len()).contains(&n);
    // No movement alerts without location access (MeshCore 1.19), judged on the list stored.
    let refused = c.shared_login
        && (has_gps_delta(&deltas[..n.min(deltas.len())])
            || others_shared >= MAX_SHARED_SUBSCRIPTIONS);
    match region {
        Some(r) if valid && !refused => {
            let s = &mut c.extra.sensor;
            s.scope_region_id = r.id;
            s.min_deltas_len = n as u8;
            s.min_deltas = deltas;
            c.set_sensor_expiry(rtc_now.wrapping_add(u32::from(timeout)));
            reply[4..6].copy_from_slice(&timeout.to_le_bytes());
            reply[6..8].fill(0);
            let name = r.name_bytes();
            reply[8..8 + name.len()].copy_from_slice(name);
            8 + name.len()
        }
        _ => {
            reply[4..8].fill(0); // expiry seconds, 0 for an error
            8
        }
    }
}

/// What [`push_subscriptions`] reads and updates of a server role.
pub(crate) struct Subscribers<'a> {
    pub(crate) acl: &'a mut ClientAcl,
    pub(crate) regions: &'a RegionMap,
    pub(crate) key_store: &'a mut TransportKeyStore,
    pub(crate) unique: &'a mut UniqueTime,
}

/// The pushes of `loop` (MeshCore 1.19): to every subscriber whose watched values in
/// `telemetry` moved by more than their minimum delta since its last push, a RESPONSE
/// `[push_tag][timestamp][telemetry]`, direct when a path is known, else a flood in the
/// subscription's scope with hash size `flood_hash_size`. A shared read-only subscriber gets the
/// telemetry without its `LPP_GPS` records.
pub(crate) fn push_subscriptions(
    ctx: &mut MeshCtx<'_>,
    s: Subscribers<'_>,
    telemetry: &[u8],
    flood_hash_size: u8,
    curr: u32,
) {
    for i in 0..s.acl.len() {
        let Some(c) = s.acl.get_by_idx_mut(i) else {
            break;
        };
        if !is_subscribed(c, curr) {
            continue; // deleted, not subscribed to deltas, or expired
        }
        let Some(r) = s
            .regions
            .find_by_id(c.extra.sensor.scope_region_id)
            .copied()
        else {
            continue; // unknown region scope
        };
        if !telem_has_changed(&mut c.extra.sensor, telemetry) {
            continue;
        }
        let (id, push_tag, shared) = (c.id, c.extra.sensor.push_tag, c.shared_login);
        let secret = Secret(c.shared_secret);
        let out = (c.out_path_len != OUT_PATH_UNKNOWN).then_some((c.out_path, c.out_path_len));
        let mut k = [TransportKey::default(); 1];
        if RegionMap::<MAX_REGION_ENTRIES>::transport_keys_for(s.key_store, &r, &mut k) == 0 {
            continue;
        }
        let mut buf = [0u8; 8 + MAX_PACKET_PAYLOAD];
        buf[..4].copy_from_slice(&push_tag.to_le_bytes());
        let ts = s.unique.next(&*ctx.rtc());
        buf[4..8].copy_from_slice(&ts.to_le_bytes());
        let tlen = if shared {
            copy_telem_without_gps(&mut buf[8..], telemetry)
        } else {
            let n = telemetry.len().min(MAX_PACKET_PAYLOAD);
            buf[8..8 + n].copy_from_slice(&telemetry[..n]);
            n
        };
        if let Some(h) = ctx.create_datagram(
            PAYLOAD_TYPE_RESPONSE,
            &id,
            &secret.0,
            &buf[..8 + tlen],
            Envelope::V1,
        ) {
            match out {
                Some((path, len)) => ctx.send_direct(h, &path, len, 0),
                None => send_flood_scoped(ctx, &k[0], h, 0, flood_hash_size),
            }
        }
    }
}

/// The telemetry of `SensorMesh::handleRequest` and `loop` (and of the repeater pushes): the battery voltage on channel 1
/// (when the board can measure it), the board's sensors allowed by `perm_mask`, then the MCU
/// temperature on channel 1. `out` is emptied and holds at most `max` bytes (and never more than
/// [`TelemetryLpp`] does): a record that does not fit is left out whole.
pub(crate) fn build_telemetry(
    board: &mut dyn Board,
    perm_mask: u8,
    max: usize,
    out: &mut TelemetryLpp,
) {
    *out = TelemetryLpp::with_max(max);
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

/// The raw data bytes of the first `channel` / `ty` record of an LPP buffer
/// (`findTelemValueRaw`), if it is there whole.
fn find_telem_raw(buf: &[u8], channel: u8, ty: u8) -> Option<&[u8]> {
    let mut i = 0;
    while i + 2 < buf.len() {
        let (ch, t) = (buf[i], buf[i + 1]);
        i += 2;
        let sz = LppData::data_size(t);
        if ch == channel && t == ty {
            return buf.get(i..i + sz);
        }
        i += sz;
    }
    None
}

/// `LPPData::readGPS`: latitude and longitude in degrees of a 9-byte `LPP_GPS` value (the
/// altitude is not needed); 0, 0 when it is short.
fn read_gps(b: &[u8]) -> (f32, f32) {
    let get = |o: usize| {
        b.get(o..o + 3)
            .and_then(|v| LppData::get_float(v, 3, 10_000, true))
            .unwrap_or(0.0)
    };
    (get(0), get(3))
}

/// Earth radius of `GPSLocHelper::calcGreatArcMeters`, metres.
const EARTH_RADIUS_M: f32 = 6_371e3;

/// `sin` for any `x` (radians), without `libm`: reduced to `[-pi/2, pi/2]`, then the Taylor
/// series to `x^11` (error below 1e-7 there, under the `f32` step). `f32`, as the hardware FPUs
/// of the boards (and upstream's `float` inputs). Only the movement test below uses it.
fn sin(x: f32) -> f32 {
    use core::f32::consts::{FRAC_PI_2, PI, TAU};
    let k = x / TAU;
    // Nearest whole turn (`as` truncates toward zero and saturates; inputs here are small).
    let k = if k >= 0.0 {
        (k + 0.5) as i32
    } else {
        (k - 0.5) as i32
    };
    let mut r = x - k as f32 * TAU; // now in [-pi, pi]
    if r > FRAC_PI_2 {
        r = PI - r;
    } else if r < -FRAC_PI_2 {
        r = -PI - r;
    }
    let r2 = r * r;
    r * (1.0
        - r2 / 6.0 * (1.0 - r2 / 20.0 * (1.0 - r2 / 42.0 * (1.0 - r2 / 72.0 * (1.0 - r2 / 110.0)))))
}

/// Whether the great-circle distance between two positions (degrees) is more than `min_m`
/// metres (`GPSLocHelper::calcGreatArcMeters(...) > min_distance`). The haversine term is
/// compared with the one of `min_m` instead of taking `asin` and `sqrt`, which `core` lacks:
/// both are increasing, so the result is the same up to rounding. The differences are taken in
/// degrees first, as upstream, so close positions keep their precision.
pub(crate) fn moved_more_than(prev: (f32, f32), curr: (f32, f32), min_m: f32) -> bool {
    let half_dlat = sin((prev.0 - curr.0).to_radians() / 2.0);
    let half_dlon = sin((prev.1 - curr.1).to_radians() / 2.0);
    let cos = |deg: f32| sin(deg.to_radians() + core::f32::consts::FRAC_PI_2);
    let a = half_dlat * half_dlat + half_dlon * half_dlon * cos(prev.0) * cos(curr.0);
    // The longest arc is half the circumference: no larger minimum is ever exceeded.
    let half_angle = min_m / (2.0 * EARTH_RADIUS_M);
    if half_angle.is_nan() || half_angle >= core::f32::consts::FRAC_PI_2 {
        return false;
    }
    if half_angle < 0.0 {
        return true; // a negative minimum (none comes from an unsigned field)
    }
    let s = sin(half_angle);
    a > s * s
}

/// `telemHasChanged`: whether any value a subscriber watches moved by more than its minimum
/// delta since the snapshot. When one did, the snapshot is replaced by the current values of
/// all watched channels.
///
/// `min_deltas` is a list of `[channel][type][delta]` records, the delta in the type's own
/// encoding. A record that does not fit in `min_deltas_len` ends the list (upstream would read
/// past it).
///
/// An `LPP_GPS` record watches movement (MeshCore 1.19): its delta is a distance in the
/// `LPP_DISTANCE` encoding (4 bytes, unsigned, 0.001 m) at the start of the record's 9 bytes, and
/// it fires when the great-circle distance from the snapshot's position to the current one is
/// more than that; the snapshot keeps the 9 raw `LPP_GPS` bytes (zeros without a position).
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
        if t == LPP_GPS {
            let dist_sz = LppData::data_size(LPP_DISTANCE);
            let min_m = LppData::get_float(
                &s.min_deltas[i + 2..i + 2 + dist_sz],
                dist_sz,
                LppData::multiplier(LPP_DISTANCE),
                false,
            )
            .unwrap_or(0.0);
            let prev = read_gps(&s.prev_telem[i + 2..i + 2 + sz]);
            let curr = find_telem_raw(lpp, ch, t).map_or((0.0, 0.0), read_gps);
            if moved_more_than(prev, curr, min_m) {
                changed = true;
            }
            i += 2 + sz;
            continue;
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
            if t == LPP_GPS {
                let dst = &mut s.prev_telem[i + 2..i + 2 + sz];
                match find_telem_raw(lpp, ch, t) {
                    Some(raw) => dst.copy_from_slice(raw),
                    None => dst.fill(0),
                }
                i += 2 + sz;
                continue;
            }
            let v = find_telem_value(lpp, ch, t).unwrap_or(0.0);
            // The same rounding as the telemetry itself.
            put_rounded(&mut s.prev_telem[i + 2..len], v, t);
            i += 2 + sz;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    #[test]
    fn sin_matches_std_over_several_turns() {
        let mut x = -20.0f32;
        while x < 20.0 {
            assert!((sin(x) - x.sin()).abs() < 1e-5, "{x}");
            x += 0.0137;
        }
        assert_eq!(sin(0.0), 0.0);
    }

    /// The great-arc distance of upstream's `GPSLocHelper` (std math), for comparison.
    fn arc_m(a: (f32, f32), b: (f32, f32)) -> f64 {
        let r = |d: f32| f64::from(d).to_radians();
        let (dl, dn) = (r(a.0 - b.0), r(a.1 - b.1));
        let h = (dl / 2.0).sin().powi(2) + (dn / 2.0).sin().powi(2) * r(b.0).cos() * r(a.0).cos();
        f64::from(EARTH_RADIUS_M) * 2.0 * h.sqrt().asin()
    }

    #[test]
    fn movement_threshold_agrees_with_the_great_arc() {
        let cases = [
            ((47.5, 19.04), (47.5009, 19.04)), // about 100 m north
            ((0.0, 0.0), (0.0, 0.001)),        // about 111 m on the equator
            ((51.5, -0.12), (40.71, -74.0)),   // London to New York
            ((-33.86, 151.2), (-33.86, 151.2)),
            ((89.9, 0.0), (89.9, 180.0)),    // over the pole
            ((0.0, 179.99), (0.0, -179.99)), // across the date line
        ];
        for (a, b) in cases {
            let d = arc_m(a, b);
            // Within 1 % of the arc the f32 rounding may decide either way, as upstream's.
            for f in [0.5, 0.9, 0.99, 1.01, 1.1, 2.0] {
                let min = (d * f) as f32;
                assert_eq!(
                    moved_more_than(a, b, min),
                    d > f64::from(min),
                    "{a:?} {b:?} x{f}"
                );
            }
        }
        assert!(!moved_more_than((1.0, 2.0), (1.0, 2.0), 0.0), "no movement");
        assert!(moved_more_than((1.0, 2.0), (1.0, 2.00001), 0.0));
        // Farther than half the circumference is never exceeded.
        assert!(!moved_more_than((0.0, 0.0), (0.0, 180.0), 2.1e7));
        assert!(!moved_more_than((0.0, 0.0), (0.0, 180.0), f32::NAN));
    }

    fn gps_record(ch: u8, lat: f32, lon: f32) -> Vec<u8> {
        let mut l = TelemetryLpp::new();
        let _ = l.add_voltage(1, 4.0);
        let _ = l.add_gps(ch, lat, lon, 100.0);
        l.as_bytes().to_vec()
    }

    #[test]
    fn a_gps_delta_fires_on_movement_and_snapshots_the_raw_position() {
        // Channel 1 GPS, minimum 50 m (50 000 in 0.001 m), padded to the record's 9 bytes.
        let mut s = SensorExtra {
            min_deltas_len: 11,
            ..SensorExtra::default()
        };
        s.min_deltas[..11].copy_from_slice(&[1, LPP_GPS, 0, 0, 0xC3, 0x50, 0, 0, 0, 0, 0]);
        // The first reading moves from 0, 0: it fires, and the snapshot is the raw record.
        let here = gps_record(1, 47.5, 19.04);
        assert!(telem_has_changed(&mut s, &here));
        assert_eq!(&s.prev_telem[..2], &[1, LPP_GPS]);
        assert_eq!(&s.prev_telem[2..11], &here[6..15]);
        // About 33 m: under the minimum, no push and no new snapshot.
        assert!(!telem_has_changed(&mut s, &gps_record(1, 47.5003, 19.04)));
        assert_eq!(&s.prev_telem[2..11], &here[6..15]);
        // About 67 m from the snapshot: fires.
        assert!(telem_has_changed(&mut s, &gps_record(1, 47.5006, 19.04)));
        // A position on another channel is not this one: back to 0, 0 is a movement, and the
        // snapshot becomes zeros.
        assert!(telem_has_changed(&mut s, &gps_record(2, 47.5006, 19.04)));
        assert_eq!(&s.prev_telem[2..11], &[0; 9]);
        // No position and a zero snapshot: no movement.
        assert!(!telem_has_changed(&mut s, &gps_record(2, 1.0, 1.0)));
    }
}
