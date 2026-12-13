//! Time zones for the screen: a list of named zones with their daylight saving rules, and an
//! allocation-free rule engine that maps a unix time (UTC) to the zone's offset in minutes.
//!
//! Every time the node keeps, sends or stores is UTC. Only what the screen draws is converted,
//! with [`Tz::to_local`], at the moment it is drawn.
//!
//! A zone is chosen by its id, which is the index in [`ZONES`] and is saved in the prefs: **only
//! ever append zones, never reorder or remove one.** Id 0 is [`MANUAL`], the offset the user (or
//! the phone app's `set tz.offset`) sets by hand.
//!
//! The rules are today's: they are applied to every year, so a past date before a law changed
//! may show an hour off. The clock a node shows is from this decade, and the tests check every
//! transition from 2026 to 2030 against the IANA time zone database.

use crate::format::civil;
use crate::model::EnumOption;

/// The zone id of "Manual offset": the offset set by hand applies.
pub const MANUAL: u8 = 0;

/// When a transition happens, in minutes after the local midnight of its day, read on one of
/// three clocks.
#[derive(Clone, Copy, Debug)]
enum At {
    /// UTC.
    Utc(i16),
    /// The zone's standard time (daylight saving off).
    Std(i16),
    /// The zone's daylight saving time (the clock as it reads while daylight saving is on).
    Dst(i16),
}

/// Which day of the month a transition falls on.
#[derive(Clone, Copy, Debug)]
enum On {
    /// The first of the weekday on or after this day of the month (`Sun>=8` is the second
    /// Sunday).
    OnOrAfter(u8),
    /// The last of the weekday in the month.
    Last,
}

/// One transition: the month, the day and the time.
#[derive(Clone, Copy, Debug)]
struct Point {
    month: u8,
    on: On,
    /// 0 = Sunday.
    weekday: u8,
    at: At,
}

/// A daylight saving rule: it starts at `start` and ends at `end` of every year, and moves the
/// clock one hour. Whether it starts before it ends in the calendar year tells the hemisphere.
#[derive(Clone, Copy, Debug)]
struct Rule {
    start: Point,
    end: Point,
}

const SUN: u8 = 0;
const THU: u8 = 4;
const FRI: u8 = 5;
/// Daylight saving moves the clock this many minutes in every rule here.
const SAVE_MIN: i32 = 60;

/// United States and Canada: second Sunday of March to first Sunday of November, 02:00 local.
const US: Rule = Rule {
    start: Point {
        month: 3,
        on: On::OnOrAfter(8),
        weekday: SUN,
        at: At::Std(120),
    },
    end: Point {
        month: 11,
        on: On::OnOrAfter(1),
        weekday: SUN,
        at: At::Dst(120),
    },
};
/// European Union, the United Kingdom and the zones that follow them: last Sunday of March to
/// last Sunday of October, 01:00 UTC.
const EU: Rule = Rule {
    start: Point {
        month: 3,
        on: On::Last,
        weekday: SUN,
        at: At::Utc(60),
    },
    end: Point {
        month: 10,
        on: On::Last,
        weekday: SUN,
        at: At::Utc(60),
    },
};
/// South-east Australia: first Sunday of October to first Sunday of April, 02:00 standard time.
const AU: Rule = Rule {
    start: Point {
        month: 10,
        on: On::OnOrAfter(1),
        weekday: SUN,
        at: At::Std(120),
    },
    end: Point {
        month: 4,
        on: On::OnOrAfter(1),
        weekday: SUN,
        at: At::Std(120),
    },
};
/// New Zealand: last Sunday of September to first Sunday of April, 02:00 standard time.
const NZ: Rule = Rule {
    start: Point {
        month: 9,
        on: On::Last,
        weekday: SUN,
        at: At::Std(120),
    },
    end: Point {
        month: 4,
        on: On::OnOrAfter(1),
        weekday: SUN,
        at: At::Std(120),
    },
};
/// Chile: first Sunday on or after 2 September at 04:00 UTC to first Sunday on or after 2 April
/// at 03:00 UTC.
const CHILE: Rule = Rule {
    start: Point {
        month: 9,
        on: On::OnOrAfter(2),
        weekday: SUN,
        at: At::Utc(240),
    },
    end: Point {
        month: 4,
        on: On::OnOrAfter(2),
        weekday: SUN,
        at: At::Utc(180),
    },
};
/// Egypt: last Friday of April at 00:00 to last Thursday of October at 24:00 (midnight at the
/// end of the day), local time.
const EGYPT: Rule = Rule {
    start: Point {
        month: 4,
        on: On::Last,
        weekday: FRI,
        at: At::Std(0),
    },
    end: Point {
        month: 10,
        on: On::Last,
        weekday: THU,
        at: At::Dst(1440),
    },
};

/// A named zone.
#[derive(Clone, Copy, Debug)]
pub struct Zone {
    /// The name in the picker and on the Settings row: `US Pacific (Los Angeles)`.
    pub label: &'static str,
    /// One line under the name in the picker: the offset, and the summer one if there is one.
    pub desc: &'static str,
    /// Offset from UTC in standard time, minutes.
    pub std_min: i16,
    /// Daylight saving, if the zone keeps it.
    rule: Option<&'static Rule>,
}

impl Zone {
    /// Whether the zone moves its clock in summer.
    pub fn has_dst(&self) -> bool {
        self.rule.is_some()
    }
}

const fn zone(
    label: &'static str,
    desc: &'static str,
    std_min: i16,
    rule: Option<&'static Rule>,
) -> Zone {
    Zone {
        label,
        desc,
        std_min,
        rule,
    }
}

/// The zones, west to east. The index is the zone id: append only.
///
/// The names in the comments are the IANA time zone database zones the tests check against.
pub static ZONES: [Zone; 50] = [
    // 0: no zone: the manual offset.
    zone(
        "Manual offset",
        "The offset below, or the phone app's",
        0,
        None,
    ),
    zone("UTC", "UTC+0, no daylight saving", 0, None), // Etc/UTC
    zone("Samoa (Pago Pago)", "UTC-11", -660, None),   // Pacific/Pago_Pago
    zone("Hawaii (Honolulu)", "UTC-10", -600, None),   // Pacific/Honolulu
    zone("Marquesas", "UTC-9:30", -570, None),         // Pacific/Marquesas
    zone(
        "US Alaska (Anchorage)",
        "UTC-9, summer UTC-8",
        -540,
        Some(&US),
    ), // America/Anchorage
    zone(
        "US Pacific (Los Angeles)",
        "UTC-8, summer UTC-7",
        -480,
        Some(&US),
    ), // America/Los_Angeles
    zone(
        "US Mountain (Denver)",
        "UTC-7, summer UTC-6",
        -420,
        Some(&US),
    ), // America/Denver
    zone(
        "US Arizona (Phoenix)",
        "UTC-7, no daylight saving",
        -420,
        None,
    ), // America/Phoenix
    zone(
        "US Central (Chicago)",
        "UTC-6, summer UTC-5",
        -360,
        Some(&US),
    ), // America/Chicago
    zone(
        "Mexico (Mexico City)",
        "UTC-6, no daylight saving",
        -360,
        None,
    ), // America/Mexico_City
    zone(
        "US Eastern (New York)",
        "UTC-5, summer UTC-4",
        -300,
        Some(&US),
    ), // America/New_York
    zone("Colombia (Bogota)", "UTC-5, also Peru", -300, None), // America/Bogota
    zone(
        "Canada Atlantic (Halifax)",
        "UTC-4, summer UTC-3",
        -240,
        Some(&US),
    ), // America/Halifax
    zone("Bolivia (La Paz)", "UTC-4, also Venezuela", -240, None), // America/La_Paz
    zone(
        "Chile (Santiago)",
        "UTC-4, summer UTC-3",
        -240,
        Some(&CHILE),
    ), // America/Santiago
    zone(
        "Newfoundland (St John's)",
        "UTC-3:30, summer UTC-2:30",
        -210,
        Some(&US),
    ), // America/St_Johns
    zone("Brazil (Sao Paulo)", "UTC-3, also Argentina", -180, None), // America/Sao_Paulo
    zone("Fernando de Noronha", "UTC-2", -120, None),  // America/Noronha
    zone("Greenland (Nuuk)", "UTC-2, summer UTC-1", -120, Some(&EU)), // America/Nuuk
    zone("Azores", "UTC-1, summer UTC+0", -60, Some(&EU)), // Atlantic/Azores
    zone("Cape Verde", "UTC-1", -60, None),            // Atlantic/Cape_Verde
    zone(
        "UK and Ireland (London)",
        "UTC+0, summer UTC+1",
        0,
        Some(&EU),
    ), // Europe/London
    zone("Portugal (Lisbon)", "UTC+0, summer UTC+1", 0, Some(&EU)), // Europe/Lisbon
    zone("Iceland (Reykjavik)", "UTC+0, no daylight saving", 0, None), // Atlantic/Reykjavik
    zone(
        "Central Europe (Berlin)",
        "UTC+1, summer UTC+2",
        60,
        Some(&EU),
    ), // Europe/Berlin
    zone("West Africa (Lagos)", "UTC+1", 60, None),    // Africa/Lagos
    zone(
        "Eastern Europe (Athens)",
        "UTC+2, summer UTC+3",
        120,
        Some(&EU),
    ), // Europe/Athens
    zone("Egypt (Cairo)", "UTC+2, summer UTC+3", 120, Some(&EGYPT)), // Africa/Cairo
    zone("South Africa (Pretoria)", "UTC+2", 120, None), // Africa/Johannesburg
    zone("Moscow, Istanbul, Riyadh", "UTC+3", 180, None), // Europe/Moscow
    zone("Iran (Tehran)", "UTC+3:30", 210, None),      // Asia/Tehran
    zone("Gulf (Dubai)", "UTC+4", 240, None),          // Asia/Dubai
    zone("Afghanistan (Kabul)", "UTC+4:30", 270, None), // Asia/Kabul
    zone("Pakistan (Karachi)", "UTC+5", 300, None),    // Asia/Karachi
    zone("India (Kolkata)", "UTC+5:30", 330, None),    // Asia/Kolkata
    zone("Nepal (Kathmandu)", "UTC+5:45", 345, None),  // Asia/Kathmandu
    zone("Bangladesh (Dhaka)", "UTC+6", 360, None),    // Asia/Dhaka
    zone("Myanmar (Yangon)", "UTC+6:30", 390, None),   // Asia/Yangon
    zone("Thailand (Bangkok)", "UTC+7, also Vietnam", 420, None), // Asia/Bangkok
    zone("China (Shanghai)", "UTC+8, also Singapore", 480, None), // Asia/Shanghai
    zone("Japan (Tokyo)", "UTC+9, also Korea", 540, None), // Asia/Tokyo
    zone(
        "Australia SA (Adelaide)",
        "UTC+9:30, summer UTC+10:30",
        570,
        Some(&AU),
    ), // Australia/Adelaide
    zone("Australia NT (Darwin)", "UTC+9:30", 570, None), // Australia/Darwin
    zone(
        "Australia East (Sydney)",
        "UTC+10, summer UTC+11",
        600,
        Some(&AU),
    ), // Australia/Sydney
    zone("Queensland (Brisbane)", "UTC+10", 600, None), // Australia/Brisbane
    zone("New Caledonia (Noumea)", "UTC+11", 660, None), // Pacific/Noumea
    zone(
        "New Zealand (Auckland)",
        "UTC+12, summer UTC+13",
        720,
        Some(&NZ),
    ), // Pacific/Auckland
    zone("Tonga, Samoa (Apia)", "UTC+13", 780, None),  // Pacific/Tongatapu
    zone("Kiribati (Kiritimati)", "UTC+14", 840, None), // Pacific/Kiritimati
];

/// How many zones there are, "Manual offset" included.
pub const ZONE_COUNT: usize = ZONES.len();

const fn options() -> [EnumOption; ZONE_COUNT] {
    let mut o = [EnumOption {
        value: 0,
        label: "",
        desc: "",
    }; ZONE_COUNT];
    let mut i = 0;
    while i < ZONE_COUNT {
        o[i] = EnumOption {
            value: i as i32,
            label: ZONES[i].label,
            desc: ZONES[i].desc,
        };
        i += 1;
    }
    o
}

/// The zones as the choices of the Time zone setting: the value is the zone id.
pub static OPTIONS: [EnumOption; ZONE_COUNT] = options();

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The instant of `p` in `year`, unix seconds (UTC). `std_min` is the zone's standard offset.
fn instant(p: &Point, year: i32, std_min: i32) -> i64 {
    let weekday_of = |day: u8| (days_from_civil(year, p.month, day) + 4).rem_euclid(7) as u8;
    let day = match p.on {
        On::OnOrAfter(d) => d + (p.weekday + 7 - weekday_of(d)) % 7,
        On::Last => {
            let last = days_in_month(year, p.month);
            last - (weekday_of(last) + 7 - p.weekday) % 7
        }
    };
    let (minutes, offset) = match p.at {
        At::Utc(m) => (i32::from(m), 0),
        At::Std(m) => (i32::from(m), std_min),
        At::Dst(m) => (i32::from(m), std_min + SAVE_MIN),
    };
    days_from_civil(year, p.month, day) * 86_400 + i64::from(minutes - offset) * 60
}

/// Whether daylight saving is on at `unix` under `rule` in a zone at `std_min`.
fn is_dst(rule: &Rule, std_min: i32, unix: u32) -> bool {
    let year = civil(unix).year as i32;
    let start = instant(&rule.start, year, std_min);
    let end = instant(&rule.end, year, std_min);
    let t = i64::from(unix);
    if start < end {
        (start..end).contains(&t)
    } else {
        // Southern hemisphere: on from the start in spring to the end in autumn, over the
        // new year.
        t >= start || t < end
    }
}

/// The zone shown on the screen: a named zone, or the manual offset.
///
/// An id that names no zone (a file written by a newer build) counts as manual.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tz {
    zone: u8,
    manual_min: i16,
}

impl Default for Tz {
    fn default() -> Self {
        Self::UTC
    }
}

impl Tz {
    /// UTC: no offset.
    pub const UTC: Tz = Tz {
        zone: MANUAL,
        manual_min: 0,
    };

    /// A zone by id with the manual offset (minutes) that applies when the id is [`MANUAL`].
    /// The offset is cut to -12 to +14 hours, the range `set tz.offset` takes.
    pub fn new(zone: u8, manual_min: i32) -> Self {
        Tz {
            zone,
            manual_min: manual_min.clamp(-12 * 60, 14 * 60) as i16,
        }
    }

    /// The manual offset `min` (minutes), as [`Tz::new`] with [`MANUAL`].
    pub fn manual(min: i32) -> Self {
        Self::new(MANUAL, min)
    }

    /// The zone id.
    pub fn zone_id(&self) -> u8 {
        self.zone
    }

    /// The named zone, `None` for the manual offset.
    pub fn named(&self) -> Option<&'static Zone> {
        if self.zone == MANUAL {
            None
        } else {
            ZONES.get(usize::from(self.zone))
        }
    }

    /// Offset from UTC at `unix`, minutes.
    pub fn offset_min(&self, unix: u32) -> i32 {
        match self.named() {
            None => i32::from(self.manual_min),
            Some(z) => {
                let std = i32::from(z.std_min);
                match z.rule {
                    Some(r) if is_dst(r, std, unix) => std + SAVE_MIN,
                    _ => std,
                }
            }
        }
    }

    /// `unix` (UTC) as local seconds: the time on the wall clock of the zone, counted from the
    /// epoch as if it were UTC, so [`civil`] reads the local date and time off it. Cut to the
    /// range of `u32`.
    pub fn to_local(&self, unix: u32) -> u32 {
        let t = i64::from(unix) + i64::from(self.offset_min(unix)) * 60;
        t.clamp(0, i64::from(u32::MAX)) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setting;

    include!("tz_data.rs");

    fn offset(id: u8, t: u32) -> i32 {
        Tz::new(id, 0).offset_min(t)
    }

    #[test]
    fn the_table_is_in_order_and_describes_itself() {
        assert_eq!(ZONES[0].label, "Manual offset");
        assert_eq!(ZONES[1].label, "UTC");
        let mut last = i16::MIN;
        for (i, z) in ZONES.iter().enumerate().skip(2) {
            assert!(z.std_min >= last, "{} is out of order", z.label);
            last = z.std_min;
            assert!(z.label.len() <= 26, "{} is too long", z.label);
            assert!(
                (-720..=840).contains(&z.std_min) && z.std_min % 15 == 0,
                "{}",
                z.label
            );
            // The description starts with the standard offset the engine uses.
            let std = setting::tz(i32::from(z.std_min));
            let std = if std.as_str() == "UTC" {
                "UTC+0"
            } else {
                std.as_str()
            };
            assert!(z.desc.starts_with(std), "{}: {}", z.label, z.desc);
            // A zone with daylight saving says its summer offset, and no other does.
            assert_eq!(z.desc.contains("summer"), z.has_dst(), "{}", z.label);
            if z.has_dst() {
                let summer = setting::tz(i32::from(z.std_min) + 60);
                let summer = if summer.as_str() == "UTC" {
                    "UTC+0"
                } else {
                    summer.as_str()
                };
                assert!(z.desc.ends_with(summer), "{}: {}", z.label, z.desc);
            }
            assert_eq!(OPTIONS[i].value, i as i32);
            assert_eq!(OPTIONS[i].label, z.label);
            assert_eq!(OPTIONS[i].desc, z.desc);
        }
        for (i, a) in ZONES.iter().enumerate() {
            assert!(ZONES[i + 1..].iter().all(|b| b.label != a.label));
        }
        // Every whole and half hour of UTC-11 to UTC+14 that people live on has a zone.
        for min in [
            -660, -600, -570, -540, -480, -420, -360, -300, -240, -210, -180, -120, -60,
        ]
        .into_iter()
        .chain([
            0, 60, 120, 180, 210, 240, 270, 300, 330, 345, 360, 390, 420, 480, 540,
        ])
        .chain([570, 600, 660, 720, 780, 840])
        {
            assert!(
                ZONES.iter().skip(1).any(|z| z.std_min == min),
                "no zone at {min}"
            );
        }
    }

    #[test]
    fn calendar_helpers_agree_with_the_formatter() {
        for (y, m, d, days) in [
            (1970, 1, 1, 0),
            (2000, 2, 29, 11_016),
            (2026, 12, 13, 20_800),
            (2100, 3, 1, 47_541),
        ] {
            assert_eq!(days_from_civil(y, m, d), days, "{y}-{m}-{d}");
            let c = civil(days as u32 * 86_400);
            assert_eq!((c.year as i32, c.month, c.day), (y, m, d));
        }
        assert_eq!(days_in_month(2028, 2), 29);
        assert_eq!(days_in_month(2100, 2), 28);
        assert_eq!(days_in_month(2000, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2026, 4), 30);
        assert_eq!(days_in_month(2026, 12), 31);
    }

    /// Every transition of 2026 to 2030, the second before and the second of it, against the
    /// IANA tz database (tzdata 2026f, read with `zdump`): see `tz_data.rs`.
    #[test]
    fn every_transition_from_2026_to_2030_is_on_the_second() {
        let mut n = 0;
        for &(id, t, before, after) in TRANSITIONS {
            assert_eq!(
                offset(id, t - 1),
                before,
                "{} just before {t}",
                ZONES[usize::from(id)].label
            );
            assert_eq!(
                offset(id, t),
                after,
                "{} at {t}",
                ZONES[usize::from(id)].label
            );
            n += 1;
        }
        // 20 zones with daylight saving, two transitions a year, five years.
        assert_eq!(n, ZONES.iter().filter(|z| z.has_dst()).count() * 10);
    }

    /// Between the transitions the offset holds: a sample every 7 hours across the five years
    /// agrees with the tz database's offset of the moment, for every zone.
    #[test]
    fn the_offset_holds_between_transitions() {
        let from = 1_767_225_600; // 2026-01-01T00:00:00Z
        let to = 1_924_992_000; // 2031-01-01T00:00:00Z
        for id in 1..ZONE_COUNT as u8 {
            let mut t = from + u32::from(id); // staggered, so no zone is always sampled on the hour
            while t < to {
                let want = expected_offset(id, t);
                assert_eq!(
                    offset(id, t),
                    want,
                    "{} at {t}",
                    ZONES[usize::from(id)].label
                );
                t += 7 * 3600 + 1_234;
            }
        }
    }

    #[test]
    fn known_instants() {
        // 2026-03-08T09:59:59Z is the last second of PST; 10:00:00Z is 03:00 PDT.
        assert_eq!(offset(6, 1_772_963_999), -480);
        assert_eq!(offset(6, 1_772_964_000), -420);
        // Northern winter: standard time in the north, summer time in the south.
        let t = 1_796_000_000; // 2026-11-30
        assert_eq!(offset(6, t), -480);
        assert_eq!(offset(25, t), 60);
        assert_eq!(offset(44, t), 660, "Sydney is on summer time in December");
        assert_eq!(offset(47, t), 780, "and so is Auckland");
        assert_eq!(offset(15, t), -180, "and Santiago");
        assert_eq!(offset(35, t), 330);
        assert_eq!(offset(36, t), 345);
    }

    #[test]
    fn manual_unknown_and_the_ends_of_time() {
        let t = 1_796_000_000;
        assert_eq!(Tz::UTC.offset_min(t), 0);
        assert_eq!(Tz::default(), Tz::UTC);
        assert_eq!(Tz::manual(-420).offset_min(t), -420);
        assert_eq!(Tz::new(MANUAL, 345).offset_min(t), 345);
        // The range of `set tz.offset`, and no wider.
        assert_eq!(Tz::manual(9999).offset_min(t), 840);
        assert_eq!(Tz::manual(-9999).offset_min(t), -720);
        // An id past the table is the manual offset.
        let z = Tz::new(ZONE_COUNT as u8, 90);
        assert_eq!(z.offset_min(t), 90);
        assert!(z.named().is_none());
        assert_eq!(Tz::new(255, -30).offset_min(t), -30);
        // The epoch and the last second of u32, in a zone behind and ahead of UTC.
        assert_eq!(
            Tz::manual(-720).to_local(0),
            0,
            "before 1970 is cut to 1970"
        );
        assert_eq!(Tz::manual(-720).to_local(100), 0);
        assert_eq!(Tz::manual(840).to_local(0), 840 * 60);
        assert_eq!(Tz::manual(840).to_local(u32::MAX), u32::MAX);
        assert_eq!(Tz::manual(-720).to_local(u32::MAX), u32::MAX - 720 * 60);
        assert_eq!(offset(6, 0), -480);
        let _ = offset(6, u32::MAX);
        assert_eq!(offset(6, u32::MAX - 1_000_000_000) % 60, 0);
    }

    #[test]
    fn to_local_reads_the_wall_clock() {
        let t = 1_796_000_000; // 2026-11-30T00:53:20Z, northern winter
        assert_eq!(hm(Tz::UTC.to_local(t)), (0, 53));
        assert_eq!(hm(Tz::manual(840).to_local(t)), (14, 53));
        assert_eq!(hm(Tz::manual(-720).to_local(t)), (12, 53));
        assert_eq!(hm(Tz::manual(345).to_local(t)), (6, 38));
        assert_eq!(hm(Tz::new(35, 0).to_local(t)), (6, 23), "India");
        assert_eq!(hm(Tz::new(36, 0).to_local(t)), (6, 38), "Nepal");
        assert_eq!(
            hm(Tz::new(6, 0).to_local(t)),
            (16, 53),
            "Los Angeles, the day before"
        );
        assert_eq!(civil(Tz::new(6, 0).to_local(t)).day, 29);
        assert_eq!(civil(Tz::manual(840).to_local(t)).day, 30);
    }

    fn hm(local: u32) -> (u8, u8) {
        let c = civil(local);
        (c.hour, c.minute)
    }
}
