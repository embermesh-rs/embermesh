//! Small text formatting helpers: times, ages, frequencies, hex. No floats, no heap.

use core::fmt::Write;

use heapless::String;

use crate::tz::Tz;

/// Formats into a [`heapless::String`]; output that does not fit is cut.
macro_rules! fmt {
    ($n:literal, $($arg:tt)*) => {{
        let mut s: heapless::String<$n> = heapless::String::new();
        let _ = core::fmt::write(&mut s, format_args!($($arg)*));
        s
    }};
}
pub(crate) use fmt;

/// A calendar breakdown of a unix time. It reads the seconds as they are, so it gives UTC for a
/// unix time and local time for [`Tz::to_local`]'s result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Civil {
    /// Year.
    pub year: u32,
    /// Month, 1..=12.
    pub month: u8,
    /// Day of month, 1..=31.
    pub day: u8,
    /// Weekday, 0 = Sunday.
    pub weekday: u8,
    /// Hour, 0..=23.
    pub hour: u8,
    /// Minute, 0..=59.
    pub minute: u8,
    /// Second, 0..=59.
    pub second: u8,
}

/// Breaks a unix time into calendar fields.
pub fn civil(unix: u32) -> Civil {
    let days = unix / 86_400;
    let secs = unix % 86_400;
    // Days since 1970-01-01 to a civil date (proleptic Gregorian).
    let z = days as i64 + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as u32;
    Civil {
        year,
        month,
        day,
        weekday: ((days + 4) % 7) as u8,
        hour: (secs / 3600) as u8,
        minute: (secs % 3600 / 60) as u8,
        second: (secs % 60) as u8,
    }
}

/// Three-letter month name (`month` 1..=12; anything else gives "???").
pub fn month_name(month: u8) -> &'static str {
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    M.get((month as usize).wrapping_sub(1))
        .copied()
        .unwrap_or("???")
}

/// Three-letter weekday name (0 = Sunday).
pub fn weekday_name(wd: u8) -> &'static str {
    const D: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    D.get(wd as usize).copied().unwrap_or("???")
}

/// Full weekday name (0 = Sunday).
pub fn weekday_full(wd: u8) -> &'static str {
    const D: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    D.get(wd as usize).copied().unwrap_or("???")
}

/// The day number of a unix time in the zone `tz` (days since 1970-01-01 by the zone's wall
/// clock).
pub fn day_of(unix: u32, tz: Tz) -> u32 {
    tz.to_local(unix) / 86_400
}

/// Label of a chat day divider for a message sent on `t`, seen on `now` (both local seconds, from
/// [`Tz::to_local`], or day numbers from [`day_of`] times 86 400): `Today`, `Yesterday`, the weekday within the last week (`Monday`), else the date
/// (`5 Dec`), with the year when it is not this year (`5 Dec 2025`). A time in the future
/// shows its date.
pub fn day_label(now: u32, t: u32) -> String<16> {
    let (dn, dt) = (now / 86_400, t / 86_400);
    if dt == dn {
        return fmt!(16, "Today");
    }
    if dt < dn {
        if dn - dt == 1 {
            return fmt!(16, "Yesterday");
        }
        if dn - dt < 7 {
            return fmt!(16, "{}", weekday_full(civil(t).weekday));
        }
    }
    let (c, cn) = (civil(t), civil(now));
    if c.year == cn.year {
        fmt!(16, "{} {}", c.day, month_name(c.month))
    } else {
        fmt!(16, "{} {} {}", c.day, month_name(c.month), c.year)
    }
}

/// The firmware version for display: `v1.19.0.1` for a bare number, unchanged when the node
/// already names it (`EmberMesh v1.19.0.1`).
pub fn version(fw: &str) -> String<40> {
    if fw.starts_with(|c: char| c.is_ascii_digit()) {
        fmt!(40, "v{fw}")
    } else {
        fmt!(40, "{fw}")
    }
}

/// `HH:MM` in the zone `tz`.
pub fn hhmm(unix: u32, tz: Tz) -> String<8> {
    let c = civil(tz.to_local(unix));
    fmt!(8, "{:02}:{:02}", c.hour, c.minute)
}

/// Time for a list row in the zone `tz`: `12:38` today, a weekday within the last six days, else
/// `5 Dec`. Without a clock (`now` is `None`) it is always the date; a zero time gives an empty
/// string.
pub fn list_time(now: Option<u32>, t: u32, tz: Tz) -> String<12> {
    if t == 0 {
        return String::new();
    }
    let c = civil(tz.to_local(t));
    if let Some(now) = now {
        let (dn, dt) = (day_of(now, tz), day_of(t, tz));
        if dt == dn {
            return fmt!(12, "{:02}:{:02}", c.hour, c.minute);
        }
        if dt < dn && dn - dt < 7 {
            return fmt!(12, "{}", weekday_name(c.weekday));
        }
    }
    fmt!(12, "{} {}", c.day, month_name(c.month))
}

/// Full date and time for the details sheet, in the zone `tz`: `5 Dec 12:38`.
pub fn date_time(t: u32, tz: Tz) -> String<20> {
    let c = civil(tz.to_local(t));
    fmt!(
        20,
        "{} {} {:02}:{:02}",
        c.day,
        month_name(c.month),
        c.hour,
        c.minute
    )
}

/// Age: `now`, `5m`, `2h`, `3d`; `None` is `never`.
pub fn age(secs: Option<u32>) -> String<8> {
    match secs {
        None => fmt!(8, "never"),
        Some(s) if s < 60 => fmt!(8, "now"),
        Some(s) if s < 3600 => fmt!(8, "{}m", s / 60),
        Some(s) if s < 86_400 => fmt!(8, "{}h", s / 3600),
        Some(s) => fmt!(8, "{}d", s / 86_400),
    }
}

/// A size in bytes as `812 B`, `96.3 KiB`, `144 KiB`, `1.37 MiB` or `29.7 GiB`: the unit is the
/// largest one that keeps the number under 1024, and the figure has three significant digits at
/// most (two decimals below 10, one below 100, none from 100).
pub fn bytes(n: u64) -> String<16> {
    if n < 1024 {
        return fmt!(16, "{n} B");
    }
    let units = [(10, "KiB"), (20, "MiB"), (30, "GiB")];
    for (i, &(shift, name)) in units.iter().enumerate() {
        // Hundredths of the unit, rounded to nearest. Whole units and the remainder are scaled
        // apart so nothing overflows near u64::MAX; the unit is a power of two, so shifts do the
        // division (the chip has no 64-bit divide). The result fits u32 (at most about 1.8e9).
        let h =
            (n >> shift) * 100 + (((n & ((1 << shift) - 1)) * 100 + (1 << (shift - 1))) >> shift);
        let h = u32::try_from(h).unwrap_or(u32::MAX - 100);
        // 102_350 is the last value that still prints below 1024 with no decimals.
        if h < 102_350 || i == units.len() - 1 {
            // The figure's whole part, then `.` and its decimals, if it has any.
            let (whole, dec, places) = match h {
                0..1000 => (h / 100, h % 100, 2),
                1000..10_000 => ((h + 5) / 100, (h + 5) / 10 % 10, 1),
                _ => ((h + 50) / 100, 0, 0),
            };
            let (tens, ones) = (b'0' + (dec / 10) as u8, b'0' + (dec % 10) as u8);
            let digits = if places == 2 {
                [b'.', tens, ones]
            } else {
                [b'.', ones, 0]
            };
            let frac = core::str::from_utf8(&digits[..if places == 0 { 0 } else { 1 + places }])
                .unwrap_or("");
            return fmt!(16, "{whole}{frac} {name}");
        }
    }
    String::new()
}

/// Megabytes (a card's size) as bytes text: `512 MiB`, `29.7 GiB`.
pub fn megabytes(mb: u32) -> String<16> {
    bytes(u64::from(mb) << 20)
}

/// A span of time as `42s`, `5m 07s`, `3h 12m` or `2d 4h`.
pub fn uptime(secs: u32) -> String<16> {
    match secs {
        0..60 => fmt!(16, "{secs}s"),
        60..3600 => fmt!(16, "{}m {:02}s", secs / 60, secs % 60),
        3600..86_400 => fmt!(16, "{}h {:02}m", secs / 3600, secs % 3600 / 60),
        _ => fmt!(16, "{}d {}h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// `910.525` from kHz.
pub fn mhz(freq_khz: u32) -> String<16> {
    fmt!(16, "{}.{:03}", freq_khz / 1000, freq_khz % 1000)
}

/// Bandwidth in kHz without trailing zeros: 62500 -> `62.5`, 125000 -> `125`.
pub fn bw_khz(bw_hz: u32) -> String<16> {
    let (w, f) = (bw_hz / 1000, bw_hz % 1000);
    if f == 0 {
        fmt!(16, "{w}")
    } else if f % 100 == 0 {
        fmt!(16, "{w}.{}", f / 100)
    } else if f % 10 == 0 {
        fmt!(16, "{w}.{:02}", f / 10)
    } else {
        fmt!(16, "{w}.{f:03}")
    }
}

/// Quarter dB as one decimal: -9 -> `-2.2`, 30 -> `7.5` (truncating toward zero).
pub fn db_x4(v: i8) -> String<12> {
    let t = v as i32 * 10 / 4;
    let sign = if t < 0 { "-" } else { "" };
    fmt!(12, "{sign}{}.{}", t.abs() / 10, t.abs() % 10)
}

/// Micro-degrees as degrees with five decimals (about 1 m), truncated toward zero:
/// 48_117_300 -> `48.11730`, -500_000 -> `-0.50000`.
pub fn degrees(e6: i32) -> String<16> {
    let sign = if e6 < 0 { "-" } else { "" };
    let a = e6.unsigned_abs();
    fmt!(16, "{sign}{}.{:05}", a / 1_000_000, a % 1_000_000 / 10)
}

/// Uppercase hex of `b`, grouped in pairs of bytes: `A1B2 C3D4`.
pub fn hex_groups<const N: usize>(b: &[u8]) -> String<N> {
    let mut s = String::new();
    for (i, x) in b.iter().enumerate() {
        if i > 0 && i % 2 == 0 {
            let _ = s.push(' ');
        }
        let _ = write!(s, "{x:02X}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-08 12:41:07 UTC
    const T: u32 = 1_796_733_667;

    #[test]
    fn degrees_keep_the_sign_below_one_degree() {
        assert_eq!(degrees(48_117_300).as_str(), "48.11730");
        assert_eq!(degrees(-33_854_667).as_str(), "-33.85466");
        assert_eq!(degrees(-500_000).as_str(), "-0.50000");
        assert_eq!(degrees(9).as_str(), "0.00000");
        assert_eq!(degrees(0).as_str(), "0.00000");
        assert_eq!(degrees(180_000_000).as_str(), "180.00000");
        assert_eq!(degrees(i32::MIN).as_str(), "-2147.48364");
        assert_eq!(degrees(i32::MAX).as_str(), "2147.48364");
    }

    #[test]
    fn civil_known_dates() {
        let c = civil(0);
        assert_eq!(
            (c.year, c.month, c.day, c.weekday, c.hour),
            (1970, 1, 1, 4, 0)
        );
        let c = civil(951_782_400); // 2000-02-29
        assert_eq!((c.year, c.month, c.day), (2000, 2, 29));
        let c = civil(T);
        assert_eq!((c.year, c.month, c.day, c.weekday), (2026, 12, 8, 2));
        assert_eq!((c.hour, c.minute, c.second), (12, 41, 7));
        let c = civil(u32::MAX); // 2106-02-07 06:28:15
        assert_eq!((c.year, c.month, c.day, c.hour), (2106, 2, 7, 6));
    }

    const UTC: Tz = Tz::UTC;

    #[test]
    fn list_times() {
        assert_eq!(list_time(Some(T), T - 3 * 60, UTC).as_str(), "12:38");
        assert_eq!(list_time(Some(T), T - 86_400, UTC).as_str(), "Mon");
        assert_eq!(list_time(Some(T), T - 3 * 86_400, UTC).as_str(), "Sat");
        assert_eq!(list_time(Some(T), T - 20 * 86_400, UTC).as_str(), "18 Nov");
        assert_eq!(list_time(None, T, UTC).as_str(), "8 Dec");
        assert_eq!(list_time(Some(T), 0, UTC).as_str(), "");
        // A time in the future shows its date, not a weekday.
        assert_eq!(list_time(Some(T), T + 3 * 86_400, UTC).as_str(), "11 Dec");
    }

    #[test]
    fn times_in_a_zone_with_an_offset() {
        // T is Tuesday 2026-12-08 12:41:07 UTC.
        for (min, hm, day) in [
            (840, "02:41", "9 Dec"),  // +14:00, the next day
            (-720, "00:41", "8 Dec"), // -12:00, the same day, just after midnight
            (345, "18:26", "8 Dec"),  // +5:45
            (-300, "07:41", "8 Dec"), // -5:00
            (0, "12:41", "8 Dec"),
        ] {
            let tz = Tz::manual(min);
            assert_eq!(hhmm(T, tz).as_str(), hm, "{min}");
            assert_eq!(
                date_time(T, tz).as_str(),
                alloc::format!("{day} {hm}"),
                "{min}"
            );
        }
        // 2026-12-08T11:59:59Z is 23:59:59 the day before at -12:00, and a second later is
        // today: the day changes at the zone's midnight.
        let midnight = T - (12 * 3600 + 41 * 60 + 7) + 12 * 3600;
        let west = Tz::manual(-720);
        assert_eq!(day_of(midnight - 1, west) + 1, day_of(midnight, west));
        assert_eq!(day_of(midnight, UTC), day_of(midnight - 1, UTC));
        // An hour ago is today for most viewers and yesterday for one at -12:00, where it is
        // 23:41 and the clock has just passed midnight.
        let (now, then) = (T, T - 3600); // 11:41 on Tuesday UTC
        assert_eq!(list_time(Some(now), then, UTC).as_str(), "11:41");
        assert_eq!(
            list_time(Some(now), then, Tz::manual(840)).as_str(),
            "01:41"
        );
        assert_eq!(list_time(Some(now), then, Tz::manual(-720)).as_str(), "Mon");
        // Without a clock the date is the zone's date.
        assert_eq!(list_time(None, T, Tz::manual(840)).as_str(), "9 Dec");
        assert_eq!(list_time(Some(T), 0, Tz::manual(840)).as_str(), "");
    }

    #[test]
    fn daylight_saving_moves_the_clock_at_the_transition() {
        let la = Tz::new(6, 0); // US Pacific
        // 2026-03-08T09:59:59Z is 01:59:59 PST; a second later it is 03:00:00 PDT.
        assert_eq!(hhmm(1_772_963_999, la).as_str(), "01:59");
        assert_eq!(hhmm(1_772_964_000, la).as_str(), "03:00");
        // 2026-11-01T08:59:59Z is 01:59:59 PDT; a second later it is 01:00:00 PST again.
        assert_eq!(hhmm(1_793_523_599, la).as_str(), "01:59");
        assert_eq!(hhmm(1_793_523_600, la).as_str(), "01:00");
        // London: 2026-03-29T01:00:00Z is 02:00 BST, 2026-10-25T01:00:00Z is 01:00 GMT.
        let london = Tz::new(22, 0);
        assert_eq!(hhmm(1_774_746_000 - 1, london).as_str(), "00:59");
        assert_eq!(hhmm(1_774_746_000, london).as_str(), "02:00");
        assert_eq!(hhmm(1_792_890_000 - 1, london).as_str(), "01:59");
        assert_eq!(hhmm(1_792_890_000, london).as_str(), "01:00");
        // A message from before the change keeps the offset it was sent under: an hour of
        // difference between two times that are a day apart.
        let (a, b) = (1_772_964_000 - 12 * 3600, 1_772_964_000 + 12 * 3600);
        assert_eq!(hhmm(a, la).as_str(), "14:00");
        assert_eq!(hhmm(b, la).as_str(), "15:00");
    }

    #[test]
    fn versions_get_one_v() {
        assert_eq!(version("1.19.0.1").as_str(), "v1.19.0.1");
        assert_eq!(
            version("EmberMesh v1.19.0.1").as_str(),
            "EmberMesh v1.19.0.1"
        );
        assert_eq!(version("").as_str(), "");
    }

    #[test]
    fn day_labels() {
        // T is Tuesday 2026-12-08 12:41 UTC.
        assert_eq!(day_label(T, T).as_str(), "Today");
        // The day starts at 00:00 UTC, not 24 hours back.
        assert_eq!(day_label(T, T - 12 * 3600 - 41 * 60 - 7).as_str(), "Today");
        assert_eq!(
            day_label(T, T - 12 * 3600 - 41 * 60 - 8).as_str(),
            "Yesterday"
        );
        assert_eq!(day_label(T, T - 86_400).as_str(), "Yesterday");
        assert_eq!(day_label(T, T - 2 * 86_400).as_str(), "Sunday");
        assert_eq!(day_label(T, T - 6 * 86_400).as_str(), "Wednesday");
        // A week back is a date, not the same weekday name again.
        assert_eq!(day_label(T, T - 7 * 86_400).as_str(), "1 Dec");
        assert_eq!(day_label(T, T - 20 * 86_400).as_str(), "18 Nov");
        assert_eq!(day_label(T, T - 365 * 86_400).as_str(), "8 Dec 2025");
        assert_eq!(day_label(T, T + 86_400).as_str(), "9 Dec");
        assert_eq!(day_label(T, 0).as_str(), "1 Jan 1970");
        assert_eq!(weekday_full(7), "???");
    }

    #[test]
    fn ages() {
        assert_eq!(age(None).as_str(), "never");
        assert_eq!(age(Some(5)).as_str(), "now");
        assert_eq!(age(Some(125)).as_str(), "2m");
        assert_eq!(age(Some(7300)).as_str(), "2h");
        assert_eq!(age(Some(3 * 86_400)).as_str(), "3d");
    }

    #[test]
    fn radio_numbers() {
        assert_eq!(mhz(910_525).as_str(), "910.525");
        assert_eq!(mhz(869_000).as_str(), "869.000");
        assert_eq!(bw_khz(62_500).as_str(), "62.5");
        assert_eq!(bw_khz(125_000).as_str(), "125");
        assert_eq!(bw_khz(7_800).as_str(), "7.8");
        assert_eq!(bw_khz(10_420).as_str(), "10.42");
        assert_eq!(bw_khz(41_667).as_str(), "41.667");
        assert_eq!(db_x4(-32).as_str(), "-8.0");
        assert_eq!(db_x4(30).as_str(), "7.5");
        assert_eq!(db_x4(-1).as_str(), "-0.2");
        assert_eq!(db_x4(i8::MIN).as_str(), "-32.0");
        assert_eq!(
            hex_groups::<32>(&[0xA1, 0xB2, 0xC3, 0xD4]).as_str(),
            "A1B2 C3D4"
        );
    }

    #[test]
    fn names_out_of_range() {
        assert_eq!(month_name(0), "???");
        assert_eq!(month_name(13), "???");
        assert_eq!(weekday_name(9), "???");
    }

    #[test]
    fn byte_sizes_use_kib_and_mib() {
        assert_eq!(bytes(0).as_str(), "0 B");
        assert_eq!(bytes(1023).as_str(), "1023 B");
        assert_eq!(bytes(1024).as_str(), "1.00 KiB");
        assert_eq!(bytes(98_611).as_str(), "96.3 KiB");
        assert_eq!(bytes(147_456).as_str(), "144 KiB");
        assert_eq!(bytes(10 * 1024).as_str(), "10.0 KiB");
        assert_eq!(bytes(1_433_600).as_str(), "1.37 MiB");
        assert_eq!(bytes(8 << 20).as_str(), "8.00 MiB");
        // Just under a MiB reads as a MiB, never as "1024 KiB".
        assert_eq!(bytes((1 << 20) - 1).as_str(), "1.00 MiB");
        assert_eq!(bytes((1 << 20) - 1024).as_str(), "1023 KiB");
        assert_eq!(bytes(31_914_983_424).as_str(), "29.7 GiB");
        // The largest value neither overflows nor leaves its buffer (past about 40 million GiB the
        // figure stops growing).
        assert!(bytes(u64::MAX).as_str().ends_with(" GiB"));
        assert_eq!(bytes(1 << 50).as_str(), "1048576 GiB");
        assert_eq!(megabytes(512).as_str(), "512 MiB");
        assert_eq!(megabytes(30_436).as_str(), "29.7 GiB");
    }

    #[test]
    fn uptime_spans() {
        assert_eq!(uptime(0).as_str(), "0s");
        assert_eq!(uptime(59).as_str(), "59s");
        assert_eq!(uptime(60).as_str(), "1m 00s");
        assert_eq!(uptime(3599).as_str(), "59m 59s");
        assert_eq!(uptime(3600).as_str(), "1h 00m");
        assert_eq!(uptime(86_399).as_str(), "23h 59m");
        assert_eq!(uptime(86_400 * 2 + 3600 * 4).as_str(), "2d 4h");
        assert_eq!(uptime(u32::MAX).as_str(), "49710d 6h");
    }
}
