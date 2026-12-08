//! Small text formatting helpers: times, ages, frequencies, hex. No floats, no heap.

use core::fmt::Write;

use heapless::String;

/// Formats into a [`heapless::String`]; output that does not fit is cut.
macro_rules! fmt {
    ($n:literal, $($arg:tt)*) => {{
        let mut s: heapless::String<$n> = heapless::String::new();
        let _ = core::fmt::write(&mut s, format_args!($($arg)*));
        s
    }};
}
pub(crate) use fmt;

/// A calendar breakdown of a unix time (UTC; the node has no time zone).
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

/// `HH:MM`.
pub fn hhmm(unix: u32) -> String<8> {
    let c = civil(unix);
    fmt!(8, "{:02}:{:02}", c.hour, c.minute)
}

/// Time for a list row: `12:38` today, a weekday within the last six days, else `5 Dec`.
/// Without a clock (`now` is `None`) it is always the date; a zero time gives an empty string.
pub fn list_time(now: Option<u32>, t: u32) -> String<12> {
    if t == 0 {
        return String::new();
    }
    let c = civil(t);
    if let Some(now) = now {
        let (dn, dt) = (now / 86_400, t / 86_400);
        if dt == dn {
            return fmt!(12, "{:02}:{:02}", c.hour, c.minute);
        }
        if dt < dn && dn - dt < 7 {
            return fmt!(12, "{}", weekday_name(c.weekday));
        }
    }
    fmt!(12, "{} {}", c.day, month_name(c.month))
}

/// Full date and time for the details sheet: `5 Dec 12:38`.
pub fn date_time(t: u32) -> String<20> {
    let c = civil(t);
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

    #[test]
    fn list_times() {
        assert_eq!(list_time(Some(T), T - 3 * 60).as_str(), "12:38");
        assert_eq!(list_time(Some(T), T - 86_400).as_str(), "Mon");
        assert_eq!(list_time(Some(T), T - 3 * 86_400).as_str(), "Sat");
        assert_eq!(list_time(Some(T), T - 20 * 86_400).as_str(), "18 Nov");
        assert_eq!(list_time(None, T).as_str(), "8 Dec");
        assert_eq!(list_time(Some(T), 0).as_str(), "");
        // A time in the future shows its date, not a weekday.
        assert_eq!(list_time(Some(T), T + 3 * 86_400).as_str(), "11 Dec");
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
}
