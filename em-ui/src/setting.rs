//! The UI's side of the generic settings ([`crate::model::SettingId`]): row labels, help-strip
//! texts, how values read on a row, how the numeric stepper walks a range, and the PIN entry
//! buffer. What a setting is (kind, range, restart, confirm class, dependency) is the node's to
//! say ([`crate::model::UiNode::setting`]); nothing here decides validity, only what can be
//! typed.
//!
//! Nothing here prints a PIN: [`Pin`] wipes itself and its `Debug` says only whether it is set.

use heapless::String as HString;
use zeroize::Zeroize;

use crate::format::fmt;
use crate::model::{IntSpec, SettingId, SettingKind, SettingValue};

/// A bandwidth LoRa supports, in Hz, lowest first.
pub const BANDWIDTHS: [u32; 10] = [
    7_800, 10_400, 15_600, 20_800, 31_250, 41_700, 62_500, 125_000, 250_000, 500_000,
];
/// Lowest frequency the custom radio editor takes, kHz.
pub const FREQ_MIN_KHZ: u32 = 150_000;
/// Highest frequency the custom radio editor takes, kHz.
pub const FREQ_MAX_KHZ: u32 = 2_500_000;
/// The PIN rule, as the editor says it.
pub const PIN_RULE: &str = "PIN must be 6 digits, not starting with 0, or 0";
/// The PIN the node uses when 0 is set.
pub const DEFAULT_PIN: u32 = 123_456;

/// Why a new volume of apps was not saved, which holds all the same until the restart.
pub const VOLUME_HELD: &str = "flash error. It holds until the restart.";
/// Why a new volume of apps was not saved, and does not hold either.
pub const VOLUME_LOST: &str = "flash error. Try again.";

/// Row label.
pub fn label(id: SettingId) -> &'static str {
    use SettingId::*;
    match id {
        Name => "Name",
        BatteryAlert => "Low battery alert",
        Radio => "Preset",
        TxPower => "TX power",
        AirtimeFactor => "Airtime factor",
        PathHashMode => "Path hash size",
        MultiAcks => "Multi-acks",
        RxGainBoost => "RX gain boost",
        FemRxGain => "FEM RX gain",
        RxDutyCycle => "RX duty cycle",
        CadAuto => "CAD auto",
        CadOffset => "CAD offset",
        CadProbeInterval => "CAD probe",
        CadBusyCap => "CAD busy cap",
        ClientRepeat => "Client repeat",
        Bluetooth => "Bluetooth",
        BleName => "Name",
        BlePin => "PIN",
        ManualAdd => "Add by hand",
        AutoAddTypes => "Auto-add types",
        OverwriteOldest => "Overwrite oldest",
        AutoAddMaxHops => "Auto-add max hops",
        FindAllow => "Find allow list",
        ContactNotices => "New-contact notices",
        FloodRetries => "Flood retries",
        FloodRetryWait => "Retry wait",
        DefaultFloodScope => "Default flood scope",
        DataMessages => "Data messages",
        MeshTimeSync => "Mesh time sync",
        TimeZoneName => "Time zone",
        TimeZone => "Manual offset",
        AdvertLocation => "Advert location",
        FixedLat => "Fixed latitude",
        FixedLon => "Fixed longitude",
        SetLocationFromGps => "Set fixed from GPS",
        TelemetryBase => "Telemetry: base",
        TelemetryLocation => "Telemetry: location",
        TelemetryEnvironment => "Telemetry: sensors",
        Gps => "GPS",
        GpsInterval => "Update every",
        GpsFirstFix => "First-fix timeout",
        GpsStandby => "GPS standby",
        ScreenTimeout => "Screen timeout",
        Brightness => "Brightness",
        WakeOnMessage => "Wake on message",
        AppVolume => "App volume",
        ContactOverflow => "Keep extra contacts",
        Restart => "Restart",
        PowerOff => "Power off",
        FactoryReset => "Factory reset",
    }
}

/// The editor's header title (the row label, or a longer name where the label is short).
pub fn title(id: SettingId) -> &'static str {
    match id {
        SettingId::Name => "Node name",
        SettingId::BleName => "Bluetooth name",
        SettingId::BlePin => "Pairing PIN",
        SettingId::Radio => "Radio preset",
        _ => label(id),
    }
}

const CAD_HELP: &str =
    "Listen before sending. Offset: how sensitive. Probe: how often. Busy cap: when to give up.";
const FIND_HELP: &str = "Contacts that may, or may not, use this node's find feature.";
const TELEMETRY_HELP: &str = "Who may ask this node for these readings.";

/// The help strip text for a focused row, if the row has one.
pub fn help(id: SettingId) -> Option<&'static str> {
    use SettingId::*;
    Some(match id {
        Name => "Up to 31 characters. Adverts carry it.",
        BatteryAlert => "Tell the phone app when the battery falls below this voltage.",
        Radio => "Applies after a restart; the node does not transmit until then.",
        TxPower => "Applies after a restart.",
        AirtimeFactor => {
            "Limits how often this node sends. Leave at the default unless you know why."
        }
        PathHashMode => "Bytes of each repeater ID kept in a route. Larger is safer in big meshes.",
        MultiAcks => "Send extra acknowledgements for direct messages.",
        RxGainBoost => "Hear weaker signals. Uses a little more battery.",
        FemRxGain => "Use the front end's receive amplifier. Hears weaker signals.",
        RxDutyCycle => {
            "Sleep between listens to save power. May miss short packets. Restart needed."
        }
        CadAuto | CadOffset | CadProbeInterval | CadBusyCap => CAD_HELP,
        ClientRepeat => "This node will also relay other people's packets. For off-grid use.",
        Bluetooth => "Off: the phone app cannot connect.",
        BleName => "The name phones see when they pair. Restart needed.",
        BlePin => "Phones type this PIN to pair. 0 sets the default, 123456. Restart needed.",
        ManualAdd => "On: new contacts wait for you. Off: types below are added automatically.",
        AutoAddTypes => "Contact types added on their own when Add by hand is off.",
        OverwriteOldest => "When the contact table is full, replace the oldest contact.",
        AutoAddMaxHops => "Only add contacts heard within this many hops.",
        FindAllow => FIND_HELP,
        ContactNotices => "Tell the phone app about node events, such as new contacts.",
        FloodRetries => "Resend an unanswered direct message as a flood this many times.",
        FloodRetryWait => "How long to wait before a flood retry. Needs flood retries on.",
        DefaultFloodScope => "The phone app sets the scope of flooded messages.",
        DataMessages => "Try to recover damaged messages.",
        MeshTimeSync => "Set this node's clock from mesh traffic.",
        TimeZoneName => "Times show in this zone, with daylight saving.",
        TimeZone => "Used when Time zone is Manual offset. The phone app sets it too.",
        AdvertLocation => "What location this node's adverts carry.",
        FixedLat | FixedLon => "Decimal degrees; adverts carry it when Advert location is Fixed.",
        SetLocationFromGps => "Copy the current GPS position to the fixed location.",
        TelemetryBase | TelemetryLocation | TelemetryEnvironment => TELEMETRY_HELP,
        Gps => "The GPS receiver. Off saves battery.",
        GpsInterval => "How often the GPS wakes for a fix. Longer saves battery.",
        GpsFirstFix => "How long the GPS searches for a first fix before it rests.",
        GpsStandby => "How long the GPS may stand by between fixes for faster ones.",
        ScreenTimeout => "How long the screen stays lit with no input.",
        Brightness => "Dimmer saves battery. Lowest is 10 %.",
        WakeOnMessage => "Light the screen when a message arrives and no phone is connected.",
        AppVolume => "How loud apps play sounds. Off mutes them.",
        ContactOverflow | Restart | PowerOff | FactoryReset => return None,
    })
}

/// True for the settings whose values are seconds (shown as `45 s`, `5 min`, `1 h`, `2 d`).
fn is_seconds(id: SettingId) -> bool {
    matches!(
        id,
        SettingId::GpsInterval | SettingId::GpsFirstFix | SettingId::GpsStandby
    )
}

/// The special of `spec` that `v` is, if any.
pub fn special(spec: &IntSpec, v: i32) -> Option<&'static str> {
    spec.special.iter().find(|&&(s, _)| s == v).map(|&(_, l)| l)
}

/// The specials below the range, nearest first (Up from the first goes to `min`).
fn specials_below(spec: &IntSpec) -> heapless::Vec<i32, 4> {
    let mut v: heapless::Vec<i32, 4> = spec
        .special
        .iter()
        .map(|&(s, _)| s)
        .filter(|&s| s < spec.min)
        .take(4)
        .collect();
    // Largest first, by insertion: there are at most four, and the library sort is almost 2 KiB
    // of code in the image.
    for i in 1..v.len() {
        let mut j = i;
        while j > 0 && v[j - 1] < v[j] {
            v.swap(j - 1, j);
            j -= 1;
        }
    }
    v
}

/// The number of Up/Down steps from the lowest to the highest value.
pub fn steps(spec: &IntSpec) -> i32 {
    if spec.log_steps.is_empty() {
        (spec.max.saturating_sub(spec.min)) / spec.step.max(1)
    } else {
        spec.log_steps.len() as i32
    }
}

/// The value `d` steps from `v` (positive: up). From a special, Up goes to the next special
/// nearer the range, then to the lowest value; Down from the lowest value goes to the nearest
/// special. Out-of-range values come back into range first. Log-step mode walks
/// [`IntSpec::log_steps`] (an odd value goes to the next step in the direction of travel).
pub fn step_from(spec: &IntSpec, v: i32, d: i32) -> i32 {
    if d == 0 {
        return v;
    }
    let below = specials_below(spec);
    if let Some(i) = below.iter().position(|&s| s == v) {
        return if d > 0 {
            if i == 0 { spec.min } else { below[i - 1] }
        } else {
            below.get(i + 1).copied().unwrap_or(v)
        };
    }
    if v < spec.min {
        return spec.min;
    }
    if v > spec.max {
        return spec.max;
    }
    let down_from_min = || below.first().copied().unwrap_or(spec.min);
    if !spec.log_steps.is_empty() {
        return if d > 0 {
            spec.log_steps
                .iter()
                .copied()
                .find(|&l| l > v)
                .unwrap_or(spec.max)
                .clamp(spec.min, spec.max)
        } else {
            match spec.log_steps.iter().copied().rev().find(|&l| l < v) {
                Some(l) => l.max(spec.min),
                None if v > spec.min => spec.min,
                None => down_from_min(),
            }
        };
    }
    let n = v.saturating_add(d.saturating_mul(spec.step.max(1)));
    if n < spec.min {
        if v > spec.min {
            spec.min
        } else {
            down_from_min()
        }
    } else {
        n.min(spec.max)
    }
}

/// Formats an integer of `id`: the special's label, or the value and unit.
pub fn format_int(id: SettingId, spec: &IntSpec, v: i32) -> HString<24> {
    if let Some(s) = special(spec, v) {
        return fmt!(24, "{s}");
    }
    if is_seconds(id) {
        return duration(v);
    }
    if id == SettingId::TimeZone {
        return tz(v);
    }
    let u = spec.unit;
    if u.is_empty() {
        fmt!(24, "{v}")
    } else {
        fmt!(24, "{v} {u}")
    }
}

/// A time zone offset in minutes as `UTC+5:30`, `UTC-8`, `UTC`.
pub fn tz(min: i32) -> HString<24> {
    let sign = if min < 0 { '-' } else { '+' };
    let a = min.unsigned_abs();
    match (a / 60, a % 60) {
        (0, 0) => fmt!(24, "UTC"),
        (h, 0) => fmt!(24, "UTC{sign}{h}"),
        (h, m) => fmt!(24, "UTC{sign}{h}:{m:02}"),
    }
}

/// Seconds in the largest whole unit: `45 s`, `5 min`, `1 h`, `2 d`; mixed values keep the
/// smaller unit (`90 s`, `150 min`).
pub fn duration(s: i32) -> HString<24> {
    let a = s.unsigned_abs();
    if a == 0 {
        fmt!(24, "0 s")
    } else if a.is_multiple_of(86_400) {
        fmt!(24, "{} d", s / 86_400)
    } else if a.is_multiple_of(3600) {
        fmt!(24, "{} h", s / 3600)
    } else if a.is_multiple_of(60) {
        fmt!(24, "{} min", s / 60)
    } else {
        fmt!(24, "{s} s")
    }
}

/// The rule line of a numeric editor: `Must be 5 to 300 s`, `Must be Off, or 10 to 255 s`.
pub fn rule(id: SettingId, spec: &IntSpec) -> HString<64> {
    let (lo, hi) = if is_seconds(id) || id == SettingId::TimeZone || spec.unit.is_empty() {
        (
            format_int(id, spec, spec.min),
            format_int(id, spec, spec.max),
        )
    } else {
        // Same unit at both ends: say it once.
        (fmt!(24, "{}", spec.min), format_int(id, spec, spec.max))
    };
    let mut sp = spec.special.iter().map(|&(_, l)| l);
    match (sp.next(), sp.next()) {
        (None, _) => fmt!(64, "Must be {lo} to {hi}"),
        (Some(a), None) => fmt!(64, "Must be {a}, or {lo} to {hi}"),
        (Some(a), Some(b)) => fmt!(64, "Must be {a} or {b}, or {lo} to {hi}"),
    }
}

/// Parses a decimal typed as text (`-33.85`, `.5`, `12`) into a value scaled by
/// 10^`decimals`. `None` for anything else, for too many decimals, or on overflow.
pub fn parse_decimal(s: &str, decimals: u8) -> Option<i64> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    if (int.is_empty() && frac.is_empty())
        || frac.len() > decimals as usize
        || !int.bytes().chain(frac.bytes()).all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut v: i64 = 0;
    for b in int.bytes() {
        v = v.checked_mul(10)?.checked_add(i64::from(b - b'0'))?;
        if v > i64::from(i32::MAX) {
            return None;
        }
    }
    for i in 0..decimals as usize {
        let d = frac.as_bytes().get(i).map_or(0, |b| i64::from(b - b'0'));
        v = v.checked_mul(10)?.checked_add(d)?;
        if v > i64::from(i32::MAX) * 1000 {
            return None;
        }
    }
    Some(if neg { -v } else { v })
}

/// `Chat, Room`, `None`, or `All` when every bit is set.
pub fn bits_summary(names: &[(u8, &str)], b: u8) -> HString<40> {
    let all = names.iter().fold(0u8, |a, &(m, _)| a | m);
    if b & all == 0 {
        return fmt!(40, "None");
    }
    if b & all == all {
        return fmt!(40, "All");
    }
    let mut s = HString::<40>::new();
    for &(m, name) in names {
        if b & m != 0 {
            if !s.is_empty() {
                let _ = s.push_str(", ");
            }
            let _ = s.push_str(name);
        }
    }
    s
}

/// The text a row shows for a value of `id`.
pub fn format_value(id: SettingId, kind: &SettingKind, v: &SettingValue) -> HString<40> {
    match (kind, v) {
        (_, SettingValue::Bool(b)) => fmt!(40, "{}", if *b { "On" } else { "Off" }),
        (SettingKind::Int(spec), SettingValue::Int(x)) => fmt!(40, "{}", format_int(id, spec, *x)),
        (SettingKind::Enum(opts), SettingValue::Int(x)) => {
            match opts.iter().find(|o| o.value == *x) {
                Some(o) => fmt!(40, "{}", o.label),
                None => fmt!(40, "{x}"),
            }
        }
        (_, SettingValue::Int(x)) => fmt!(40, "{x}"),
        (SettingKind::Bits(names), SettingValue::Bits(b)) => bits_summary(names, *b),
        (_, SettingValue::Bits(b)) => fmt!(40, "{b:#04x}"),
        (_, SettingValue::Text(t)) if t.is_empty() => fmt!(40, "Not set"),
        (_, SettingValue::Text(t)) => fmt!(40, "{t}"),
        // Never the digits: the PIN is shown only by Show PIN, for a few seconds.
        (_, SettingValue::Pin(_)) => fmt!(40, "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"),
        (_, SettingValue::List(k)) if k.is_empty() => fmt!(40, "Empty"),
        (SettingKind::List { max }, SettingValue::List(k)) => fmt!(40, "{} of {max}", k.len()),
        (_, SettingValue::List(k)) => fmt!(40, "{}", k.len()),
        (_, SettingValue::Radio(r)) => match crate::presets::label(r) {
            Some(n) => fmt!(40, "{n}"),
            None => fmt!(40, "Custom"),
        },
        (_, SettingValue::Action) => HString::new(),
    }
}

/// A PIN being typed: digits in a fixed buffer, wiped on drop. Not `Clone`, so no copy is made
/// by accident; `Debug` never shows the digits.
#[derive(Default)]
pub struct Pin {
    digits: [u8; 6],
    len: u8,
}

impl Pin {
    /// Most digits.
    pub const MAX: usize = 6;

    /// Adds a digit. Returns false when it is not a digit or the PIN is full.
    pub fn push(&mut self, b: u8) -> bool {
        if !b.is_ascii_digit() || self.len as usize >= Self::MAX {
            return false;
        }
        self.digits[self.len as usize] = b;
        self.len += 1;
        true
    }

    /// Removes the last digit. Returns false when empty.
    pub fn pop(&mut self) -> bool {
        if self.len == 0 {
            return false;
        }
        self.len -= 1;
        self.digits[self.len as usize] = 0;
        true
    }

    /// Number of digits.
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// True with no digits.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The digits.
    pub fn as_bytes(&self) -> &[u8] {
        &self.digits[..self.len as usize]
    }

    /// The PIN as the node takes it, when it follows the rule: 6 digits not starting with 0, or
    /// 0 alone (the default PIN).
    pub fn value(&self) -> Option<u32> {
        match self.as_bytes() {
            [b'0'] => Some(0),
            d if d.len() == 6 && d[0] != b'0' => {
                Some(d.iter().fold(0u32, |v, &c| v * 10 + u32::from(c - b'0')))
            }
            _ => None,
        }
    }

    /// Wipes the digits.
    pub fn wipe(&mut self) {
        self.digits.zeroize();
        self.len = 0;
    }

    /// Test hook: every byte is zero.
    #[cfg(test)]
    pub(crate) fn is_wiped(&self) -> bool {
        self.len == 0 && self.digits.iter().all(|&b| b == 0)
    }
}

impl PartialEq for Pin {
    fn eq(&self, o: &Pin) -> bool {
        self.as_bytes() == o.as_bytes()
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl core::fmt::Debug for Pin {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Pin(<{} digits>)", self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    fn spec(id: SettingId) -> IntSpec {
        match id.base_desc().kind {
            SettingKind::Int(s) => s,
            k => panic!("{id:?} is {k:?}"),
        }
    }

    #[test]
    fn steps_walk_the_range_and_the_specials() {
        let s = spec(SettingId::ScreenTimeout);
        assert_eq!(step_from(&s, 60, 1), 65);
        assert_eq!(step_from(&s, 300, 1), 300, "stops at the top");
        assert_eq!(step_from(&s, 5, -1), 5, "no special below");
        assert_eq!(step_from(&s, 7, -1), 5, "never below the lowest");
        assert_eq!(step_from(&s, 400, -1), 300, "out of range comes back first");
        assert_eq!(step_from(&s, 1, 1), 5);
        assert_eq!(step_from(&s, 60, 6), 90, "coarse");
        let r = spec(SettingId::FloodRetryWait);
        assert_eq!(step_from(&r, 500, -1), 0, "down from the lowest: Auto");
        assert_eq!(step_from(&r, 0, 1), 500, "up from Auto: the lowest");
        assert_eq!(step_from(&r, 0, -1), 0, "nothing below Auto");
        let b = spec(SettingId::BatteryAlert);
        assert_eq!(step_from(&b, 1, -1), 0, "the nearest special first");
        assert_eq!(step_from(&b, 0, -1), -1);
        assert_eq!(step_from(&b, -1, 1), 0);
        assert_eq!(step_from(&b, 0, 1), 1);
        assert_eq!(steps(&spec(SettingId::ScreenTimeout)), 59);
    }

    #[test]
    fn log_steps_jump_between_round_durations() {
        let id = SettingId::GpsInterval;
        let s = spec(id);
        assert_eq!(step_from(&s, 10, 1), 30);
        assert_eq!(
            step_from(&s, 45, 1),
            60,
            "an odd value goes to the next step"
        );
        assert_eq!(step_from(&s, 45, -1), 30);
        assert_eq!(step_from(&s, 10, -1), 0, "below the lowest: the special");
        assert_eq!(step_from(&s, 604_800, 1), 604_800);
        assert_eq!(format_int(id, &s, 45).as_str(), "45 s");
        assert_eq!(format_int(id, &s, 300).as_str(), "5 min");
        assert_eq!(format_int(id, &s, 3600).as_str(), "1 h");
        assert_eq!(format_int(id, &s, 172_800).as_str(), "2 d");
        assert_eq!(format_int(id, &s, 90).as_str(), "90 s");
        assert_eq!(format_int(id, &s, 0).as_str(), "Always on");
    }

    #[test]
    fn rules_name_the_range_and_specials() {
        let r = |id| rule(id, &spec(id));
        assert_eq!(r(SettingId::ScreenTimeout).as_str(), "Must be 5 to 300 s");
        assert_eq!(
            r(SettingId::CadProbeInterval).as_str(),
            "Must be Off, or 10 to 255 s"
        );
        assert_eq!(
            r(SettingId::GpsInterval).as_str(),
            "Must be Always on, or 10 s to 7 d"
        );
        assert_eq!(
            r(SettingId::BatteryAlert).as_str(),
            "Must be Off or Default, or 1 to 5000 mV"
        );
        assert_eq!(r(SettingId::TimeZone).as_str(), "Must be UTC-12 to UTC+14");
        assert_eq!(tz(330).as_str(), "UTC+5:30");
        assert_eq!(tz(-480).as_str(), "UTC-8");
        assert_eq!(tz(0).as_str(), "UTC");
    }

    #[test]
    fn decimals_parse_strictly() {
        assert_eq!(parse_decimal("915.8", 3), Some(915_800));
        assert_eq!(parse_decimal("-33.854667", 6), Some(-33_854_667));
        assert_eq!(parse_decimal(".5", 3), Some(500));
        assert_eq!(parse_decimal("1.2345", 3), None, "too many decimals");
        for bad in ["", "-", ".", "1-2", "1.2.3", "a"] {
            assert_eq!(parse_decimal(bad, 3), None, "{bad}");
        }
        assert_eq!(parse_decimal("99999999999", 0), None, "overflow");
    }

    #[test]
    fn pins_follow_the_rule_and_never_print() {
        let mut p = Pin::default();
        for b in *b"123456" {
            assert!(p.push(b));
        }
        assert!(!p.push(b'7'), "six digits at most");
        assert_eq!(p.value(), Some(123_456));
        let s = format!("{p:?}");
        assert!(!s.contains("123"), "{s}");
        let mut z = Pin::default();
        for b in *b"012345" {
            z.push(b);
        }
        assert_eq!(z.value(), None, "a leading zero is refused");
        assert!(!z.push(b'x'));
        let mut zero = Pin::default();
        zero.push(b'0');
        assert_eq!(zero.value(), Some(0));
        let mut short = Pin::default();
        short.push(b'5');
        assert_eq!(short.value(), None);
        p.wipe();
        assert!(p.is_wiped());
    }

    #[test]
    fn values_read_well_on_rows() {
        let k = SettingId::AutoAddTypes.base_desc().kind;
        let f = |v| format_value(SettingId::AutoAddTypes, &k, &v);
        assert_eq!(f(SettingValue::Bits(0)).as_str(), "None");
        assert_eq!(
            f(SettingValue::Bits(
                crate::model::AUTO_ADD_CHAT | crate::model::AUTO_ADD_ROOM
            ))
            .as_str(),
            "Chat, Room"
        );
        assert_eq!(f(SettingValue::Bits(0x1E)).as_str(), "All");
        let k = SettingId::DataMessages.base_desc().kind;
        assert_eq!(
            format_value(SettingId::DataMessages, &k, &SettingValue::Int(2)).as_str(),
            "All"
        );
        let s = format_value(
            SettingId::BlePin,
            &SettingKind::Pin,
            &SettingValue::Pin(654_321),
        );
        assert!(!s.contains('6'));
        assert!(help(SettingId::ScreenTimeout).is_some());
    }
}
