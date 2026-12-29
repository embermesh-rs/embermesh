//! `location.get()`: the permission, a device without a GPS, a receiver that is off, one without a
//! position, the age of the position on a clock that wraps, and what `node.info` still leaves out.

use super::*;
use crate::model::GpsStatus;

const LAT: i32 = 48_117_300;
const LON: i32 = -11_516_667;

fn bench() -> Bench {
    Bench::with(Perms::LOCATION, DataState::loaded(None))
}

/// A receiver with a fix, measured at `at`.
fn fix(at: u32) -> GpsStatus {
    GpsStatus {
        found: true,
        on: true,
        fix: true,
        sats: 9,
        position_e6: Some((LAT, LON)),
        alt_m: Some(545),
        pos_at_ms: Some(at),
    }
}

/// The reply to `location.get()` as (key, value) pairs.
fn get(b: &mut Bench) -> Vec<(String, String)> {
    let (status, reply) = b.call(call::LOCATION_GET, &[]);
    assert_eq!(status, Status::Ok);
    entries(&reply)
}

fn pairs(want: &[(&str, &str)]) -> Vec<(String, String)> {
    want.iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

#[test]
fn an_app_with_a_fix_gets_the_position_and_its_age() {
    let mut b = bench();
    b.node.status.gps = Some(fix(b.now as u32 - 12_345));
    assert_eq!(
        get(&mut b),
        pairs(&[
            ("on", "Bool(true)"),
            ("fix", "Bool(true)"),
            ("sats", "Int(9)"),
            ("lat", "Int(48117300)"),
            ("lon", "Int(-11516667)"),
            ("age", "Int(12)"),
        ])
    );
}

#[test]
fn the_permission_is_asked_before_anything() {
    for given in [
        Perms::NONE,
        Perms::ALL.added(Perms::LOCATION),
        Perms::BACKGROUND,
    ] {
        let mut b = Bench::with(given, DataState::loaded(None));
        b.node.status.gps = Some(fix(0));
        let denied = Served::Done(Answer::without_reply(Status::Denied));
        assert_eq!(b.raw(call::LOCATION_GET, &[0xFF; 9]), denied, "{given:?}");
        assert_eq!(b.raw(call::LOCATION_GET, &array(&[])), denied, "{given:?}");
    }
}

#[test]
fn a_device_without_a_receiver_is_not_found() {
    let mut b = bench();
    b.node.status.gps = None;
    let (status, reply) = b.call(call::LOCATION_GET, &[]);
    assert_eq!((status, reply.len()), (Status::NotFound, 0));
}

#[test]
fn with_the_receiver_off_there_is_no_position_not_even_the_last_one() {
    for gps in [
        // Switched off after a fix: the receiver still holds the position and its time.
        GpsStatus {
            on: false,
            ..fix(1)
        },
        // Not found, whatever else the status says.
        GpsStatus {
            found: false,
            ..fix(1)
        },
        GpsStatus::default(),
    ] {
        let mut b = bench();
        b.node.status.gps = Some(gps);
        assert_eq!(
            get(&mut b),
            pairs(&[
                ("on", "Bool(false)"),
                ("fix", "Bool(false)"),
                ("sats", "Int(0)"),
                ("lat", "Nil"),
                ("lon", "Nil"),
                ("age", "Nil"),
            ]),
            "{gps:?}"
        );
    }
}

#[test]
fn on_without_a_position_all_three_are_nil() {
    let mut b = bench();
    b.node.status.gps = Some(GpsStatus {
        fix: false,
        sats: 2,
        position_e6: None,
        alt_m: None,
        pos_at_ms: None,
        ..fix(0)
    });
    assert_eq!(
        get(&mut b),
        pairs(&[
            ("on", "Bool(true)"),
            ("fix", "Bool(false)"),
            ("sats", "Int(2)"),
            ("lat", "Nil"),
            ("lon", "Nil"),
            ("age", "Nil"),
        ])
    );
    // A position without its time, or a time without a position, is not given half.
    for (position_e6, pos_at_ms) in [(Some((LAT, LON)), None), (None, Some(5))] {
        b.node.status.gps = Some(GpsStatus {
            position_e6,
            pos_at_ms,
            ..fix(0)
        });
        let got = get(&mut b);
        assert_eq!(
            got[3..],
            pairs(&[("lat", "Nil"), ("lon", "Nil"), ("age", "Nil")])
        );
    }
}

#[test]
fn on_and_searching_again_gives_the_last_position_with_its_growing_age() {
    let mut b = bench();
    let at = b.now as u32 - 4_000;
    b.node.status.gps = Some(GpsStatus {
        fix: false,
        sats: 3,
        ..fix(at)
    });
    let age = |b: &mut Bench| get(b)[5].1.clone();
    assert_eq!(get(&mut b)[1].1, "Bool(false)");
    assert_eq!(age(&mut b), "Int(4)");
    b.now += 59_999;
    assert_eq!(age(&mut b), "Int(63)");
    b.now += 1;
    assert_eq!(age(&mut b), "Int(64)");
}

#[test]
fn the_age_is_right_on_a_clock_that_wraps_and_never_negative() {
    let age = |now: u64, at: u32| {
        let mut b = bench();
        b.now = now;
        b.node.status.gps = Some(fix(at));
        get(&mut b)[5].1.clone()
    };
    assert_eq!(age(10_000, 10_000), "Int(0)");
    assert_eq!(age(10_999, 10_000), "Int(0)");
    assert_eq!(age(11_000, 10_000), "Int(1)");
    // The clock of the app is 64 bits, that of the position 32: they meet at the wrap.
    assert_eq!(age((1 << 32) + 500, u32::MAX - 999), "Int(1)");
    assert_eq!(age((1 << 32) + 500, 500), "Int(0)");
    assert_eq!(age(5 << 32, 0), "Int(0)");
    // A position a little newer than the clock the app was served with is not 49 days old.
    assert_eq!(age(10_000, 10_005), "Int(0)");
    assert_eq!(age(0, 1), "Int(0)");
    // Old ages are ages, also those of more than 24.9 days (more than `i32::MAX` ms).
    assert_eq!(age(u64::from(i32::MAX as u32), 0), "Int(2147483)");
    assert_eq!(age(u64::from(i32::MAX as u32) + 1, 0), "Int(2147483)");
    let days30 = 30 * 24 * 3600 * 1000;
    assert_eq!(age(days30, 0), "Int(2592000)");
    assert_eq!(age(days30 + 5_000, 5_000), "Int(2592000)");
    // The limit: one minute newer than the clock is 0, one millisecond more is a huge age.
    let newest = u64::from(u32::MAX - 60_000);
    assert_eq!(age(10_000, 10_000 + 59_999), "Int(0)");
    assert_eq!(age(10_000, 10_000 + 60_000), "Int(0)");
    assert_eq!(age(10_000, 10_000 + 60_001), "Int(4294907)");
    assert_eq!(age(newest, 0), "Int(4294907)");
    assert_eq!(age(newest + 1, 0), "Int(0)");
}

#[test]
fn the_sats_and_fix_of_a_receiver_that_is_off_are_not_given() {
    let mut b = bench();
    b.node.status.gps = Some(GpsStatus {
        on: false,
        ..fix(0)
    });
    let got = get(&mut b);
    assert_eq!(
        (got[1].1.as_str(), got[2].1.as_str()),
        ("Bool(false)", "Int(0)")
    );
}

#[test]
fn a_request_with_arguments_is_a_bad_argument() {
    let mut b = bench();
    b.node.status.gps = Some(fix(0));
    for values in [&[Value::Nil][..], &[Value::Int(1), Value::Int(2)]] {
        assert_eq!(b.call(call::LOCATION_GET, values).0, Status::BadArgument);
    }
    // And nothing but the permission limits how often: it costs a copy of a status.
    for _ in 0..100 {
        assert_eq!(b.call(call::LOCATION_GET, &[]).0, Status::Ok);
    }
}

#[test]
fn node_info_still_has_no_position_and_does_not_change() {
    let mut b = Bench::with(Perms::ALL, DataState::loaded(None));
    b.node.status.gps = None;
    let (_, without) = b.call(call::NODE_INFO, &[]);
    b.node.status.gps = Some(fix(0));
    let (_, with) = b.call(call::NODE_INFO, &[]);
    assert_eq!(with, without, "the receiver is not in it");
    let keys: Vec<String> = entries(&with).into_iter().map(|e| e.0).collect();
    for key in ["lat", "lon", "position", "gps", "age", "alt", "sats", "fix"] {
        assert!(!keys.iter().any(|k| k == key), "{key}");
    }
    // The number itself is not in the bytes either.
    for number in [LAT, LON] {
        for bytes in [
            i64::from(number).to_le_bytes(),
            i64::from(number).to_be_bytes(),
        ] {
            assert!(!with.windows(8).any(|w| w == bytes), "{number}");
        }
    }
}
