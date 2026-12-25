//! What a role tells the on-screen UI: a small, plain snapshot the platform pulls after a
//! step, and the wake bits the UI uses to ask the companion for an advert.
//!
//! The UI never reaches into a role. [`crate::role::Role::ui_snapshot`] fills a [`UiSnap`] (the
//! default fills nothing); the platform calls it at most about once a second. No message text is
//! kept here: only counts, the kind of the newest message and the names of recent contacts.

use crate::prefs::NodePrefs;
use crate::role::MeshEvent;

/// How many recently heard contacts the snapshot carries (ZephCore `recent[4]`).
pub const RECENT_N: usize = 4;
/// Bytes of a contact name in the snapshot, NUL padded (ZephCore truncates to 15 characters).
pub const RECENT_NAME: usize = 16;

/// Asks the companion for a zero-hop advert (the UI's single press on the advert page).
pub const EV_ADVERT_ZERO_HOP: MeshEvent = MeshEvent::role(4);
/// Asks the companion for a flood advert (the UI's double press / five taps).
pub const EV_ADVERT_FLOOD: MeshEvent = MeshEvent::role(5);

/// Switch the LEDs off (the LEDs page; ZephCore `mesh_set_leds_disabled(true)`).
pub const EV_LEDS_OFF: MeshEvent = MeshEvent::role(6);
/// Switch the LEDs on.
pub const EV_LEDS_ON: MeshEvent = MeshEvent::role(7);
/// Silence the buzzer.
pub const EV_BUZZER_OFF: MeshEvent = MeshEvent::role(8);
/// Make the buzzer audible.
pub const EV_BUZZER_ON: MeshEvent = MeshEvent::role(9);
/// Turn BLE off (persisted as `ble_off`; the platform stops advertising itself).
pub const EV_BLE_OFF: MeshEvent = MeshEvent::role(10);
/// Turn BLE on.
pub const EV_BLE_ON: MeshEvent = MeshEvent::role(11);
/// Record that the GPS was switched off.
pub const EV_GPS_OFF: MeshEvent = MeshEvent::role(12);
/// Record that the GPS was switched on.
pub const EV_GPS_ON: MeshEvent = MeshEvent::role(13);
/// Leave off-grid mode (client repeat).
pub const EV_OFFGRID_OFF: MeshEvent = MeshEvent::role(14);
/// Enter off-grid mode (client repeat).
pub const EV_OFFGRID_ON: MeshEvent = MeshEvent::role(15);
/// Light the front light for an incoming message too (an e-paper board; persisted as `msg_lt`).
pub const EV_MSG_LIGHT_ON: MeshEvent = MeshEvent::role(16);
/// Leave the front light to the touch pad alone.
pub const EV_MSG_LIGHT_OFF: MeshEvent = MeshEvent::role(17);
/// Stop the find-me alert (any press on the device).
pub const EV_FIND_STOP: MeshEvent = MeshEvent::role(18);
/// Let an incoming message turn the screen on, or redraw an e-paper (persisted as `wake`).
pub const EV_MSG_WAKE_ON: MeshEvent = MeshEvent::role(19);
/// Leave a dark screen as it is for an incoming message.
pub const EV_MSG_WAKE_OFF: MeshEvent = MeshEvent::role(20);

/// How long a time source tag stays shown after the sync (ZephCore
/// `CONFIG_ZEPHCORE_UI_TIME_SOURCE_FRESH_HOURS`, 12).
pub const TIME_TAG_FRESH_S: u32 = 12 * 3600;

/// Where the clock was last set from (ZephCore `time_sync_source`), as the top bar tag letter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum TimeTag {
    /// Set by the CLI, never set, or the last outside sync is stale.
    #[default]
    Local,
    /// The companion app.
    App,
    /// The mesh time sync.
    Mesh,
    /// A GPS fix.
    Gps,
}

impl TimeTag {
    /// The tag letter: `L`, `A`, `M` or `G` (`N`, network time, has no source here).
    pub const fn letter(self) -> char {
        match self {
            Self::Local => 'L',
            Self::App => 'A',
            Self::Mesh => 'M',
            Self::Gps => 'G',
        }
    }
}

/// Applies the persisted switches of a UI request (`ev`) to `p`: LEDs, buzzer, BLE and GPS.
/// When one switch has both its on and off bit set, off wins. Off-grid is not here: it retunes
/// the radio, which only the role can do. True if a pref changed (the caller saves).
pub fn apply_prefs_events(ev: MeshEvent, p: &mut NodePrefs) -> bool {
    // `Some(true)` when the "off" bit is set, `Some(false)` for "on" alone.
    fn pick(ev: MeshEvent, off: MeshEvent, on: MeshEvent) -> Option<bool> {
        if ev.contains(off) {
            Some(true)
        } else if ev.contains(on) {
            Some(false)
        } else {
            None
        }
    }
    fn put(field: &mut u8, v: Option<bool>, changed: &mut bool) {
        if let Some(v) = v {
            let v = u8::from(v);
            *changed |= *field != v;
            *field = v;
        }
    }
    let mut changed = false;
    put(
        &mut p.leds_disabled,
        pick(ev, EV_LEDS_OFF, EV_LEDS_ON),
        &mut changed,
    );
    // `buzzer_quiet`: 0 sound, 1 silent (2 and 3, the vibration modes, only the CLI sets; a
    // request for sound over them writes 0).
    put(
        &mut p.buzzer_quiet,
        pick(ev, EV_BUZZER_OFF, EV_BUZZER_ON),
        &mut changed,
    );
    put(
        &mut p.ble_disabled,
        pick(ev, EV_BLE_OFF, EV_BLE_ON),
        &mut changed,
    );
    // `gps_enabled` is "on": the opposite polarity, so the sides swap.
    put(
        &mut p.gps_enabled,
        pick(ev, EV_GPS_ON, EV_GPS_OFF),
        &mut changed,
    );
    // `msg_light` is "on": the opposite polarity, so the sides swap.
    put(
        &mut p.msg_light,
        pick(ev, EV_MSG_LIGHT_ON, EV_MSG_LIGHT_OFF),
        &mut changed,
    );
    // `wake_on_msg` is "on" too; the pick is inverted so that off still wins.
    put(
        &mut p.wake_on_msg,
        pick(ev, EV_MSG_WAKE_OFF, EV_MSG_WAKE_ON).map(|off| !off),
        &mut changed,
    );
    changed
}

/// The kind of the newest queued message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MsgKind {
    /// Nothing queued.
    #[default]
    None,
    /// A contact (direct) message.
    Contact,
    /// A channel message.
    Channel,
}

/// Latin-1 letters U+00C0..=U+00FF folded to a base ASCII letter (the 5x7 font has no accents).
const LATIN1_FOLD: &[u8; 64] = b"AAAAAAACEEEEIIIIDNOOOOOxOUUUUYTsaaaaaaaceeeeiiiidnooooo/ouuuuyty";
/// Latin Extended-A, U+0100..=U+017F, folded to a base ASCII letter (ZephCore's table).
const LATIN_EXT_A_FOLD: &[u8; 128] = b"AaAaAaCcCcCcCcDdDdEeEeEeEeEeGgGgGgGgHhHhIiIiIiIiIiIiJjKkkLlLlLlLlLlNnNnNnnNnOoOoOoOoRrRrRrSsSsSsSsTtTtTtUuUuUuUuUuUuWwYyYZzZzZzs";

/// The ASCII a code point shows as, or `None` to drop it (emoji, other scripts, controls).
fn display_char(cp: u32) -> Option<u8> {
    match cp {
        0x20..=0x7E => u8::try_from(cp).ok(),
        0xA0 => Some(b' '),
        0xC0..=0xFF => LATIN1_FOLD.get((cp - 0xC0) as usize).copied(),
        0x100..=0x17F => LATIN_EXT_A_FOLD.get((cp - 0x100) as usize).copied(),
        0x218 => Some(b'S'),
        0x219 => Some(b's'),
        0x21A => Some(b'T'),
        0x21B => Some(b't'),
        _ => None,
    }
}

/// Turns a UTF-8 name (NUL terminated or not) into what the 5x7 font can draw, like ZephCore's
/// `utf8_to_latin1`: ASCII stays, accented Latin letters fold to their base letter, everything
/// else (emoji, other scripts, control bytes, invalid UTF-8) is dropped, leading spaces are
/// trimmed. Writes at most `out.len()` bytes and returns the count. Truncation is on the
/// output, which is ASCII, so it never cuts a character; a dropped character costs no room.
pub fn display_name(src: &[u8], out: &mut [u8]) -> usize {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    let src = &src[..end];
    let mut n = 0;
    let mut i = 0;
    while let Some(&b) = src.get(i) {
        let (cp, len) = match b {
            0..=0x7F => (u32::from(b), 1),
            0xC2..=0xDF => (u32::from(b & 0x1F), 2),
            0xE0..=0xEF => (u32::from(b & 0x0F), 3),
            0xF0..=0xF4 => (u32::from(b & 0x07), 4),
            // A stray continuation or an invalid lead byte.
            _ => {
                i += 1;
                continue;
            }
        };
        let Some(tail) = src.get(i + 1..i + len) else {
            // A character cut short by the end of the name.
            break;
        };
        if tail.iter().any(|&t| t & 0xC0 != 0x80) {
            i += 1;
            continue;
        }
        let cp = tail.iter().fold(cp, |a, &t| a << 6 | u32::from(t & 0x3F));
        i += len;
        if let Some(c) = display_char(cp) {
            if n == 0 && c == b' ' {
                continue;
            }
            let Some(slot) = out.get_mut(n) else { break };
            *slot = c;
            n += 1;
        }
    }
    n
}

/// One recently heard contact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Recent {
    /// The name, NUL padded.
    pub name: [u8; RECENT_NAME],
    /// Seconds since it was heard, on our clock.
    pub age_s: u32,
}

/// The snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiSnap {
    /// Messages waiting for the app (ZephCore `ui_set_msg_count`).
    pub unread: u16,
    /// Messages ever queued since boot; a change means a new message arrived.
    pub queued_total: u32,
    /// Kind of the newest waiting message.
    pub newest: MsgKind,
    /// An app session is open on the companion link (any transport).
    pub app_connected: bool,
    /// The most recently heard contacts, newest first.
    pub recent: [Recent; RECENT_N],
    /// How many of `recent` are filled.
    pub recent_count: u8,
    /// The radio's transmit gate is closed (no preset configured, or a change waits for a
    /// reboot). Filled by the platform from the radio, whatever the role.
    pub tx_off: bool,
    /// The radio counters below are filled (a server role leaves them zero).
    pub has_radio_stats: bool,
    /// Frames received.
    pub rx: u32,
    /// Frames sent.
    pub tx: u32,
    /// Receive errors.
    pub rx_err: u32,
    /// Noise floor, dBm.
    pub noise_floor: i16,
    /// Where the clock was last set from.
    pub time_tag: TimeTag,
}

impl UiSnap {
    /// The name of recent contact `i` as text (up to the NUL; invalid UTF-8 cut at the error).
    pub fn recent_name(&self, i: usize) -> &str {
        let n = &self.recent[i].name;
        let end = n.iter().position(|&b| b == 0).unwrap_or(n.len());
        match core::str::from_utf8(&n[..end]) {
            Ok(s) => s,
            Err(e) => core::str::from_utf8(&n[..e.valid_up_to()]).unwrap_or(""),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(src: &[u8], room: usize) -> std::string::String {
        let mut out = [0u8; 32];
        let n = display_name(src, &mut out[..room]);
        std::string::String::from_utf8(out[..n].to_vec()).unwrap()
    }

    #[test]
    fn fold_tables_have_their_full_length() {
        assert_eq!(LATIN1_FOLD.len(), 64);
        assert_eq!(LATIN_EXT_A_FOLD.len(), 128);
    }

    #[test]
    fn display_name_drops_emoji_and_keeps_text() {
        assert_eq!(
            shown("\u{1F98A} AS Contractor".as_bytes(), 15),
            "AS Contractor"
        );
        assert_eq!(shown(b"Plain", 15), "Plain");
        assert_eq!(shown("\u{1F98A}\u{1F98A}".as_bytes(), 15), "");
        assert_eq!(shown(b"", 15), "");
    }

    #[test]
    fn display_name_folds_accents() {
        assert_eq!(
            shown("Caf\u{E9} \u{C5}ngstr\u{F6}m".as_bytes(), 31),
            "Cafe Angstrom"
        );
        assert_eq!(shown("\u{141}\u{F3}d\u{17A}".as_bytes(), 15), "Lodz");
        assert_eq!(shown("\u{218}\u{21B}".as_bytes(), 15), "St");
    }

    #[test]
    fn display_name_truncates_on_output_and_stops_at_nul() {
        assert_eq!(shown(b"abcdef", 4), "abcd");
        // The emoji are dropped, so the room goes to the text after them.
        assert_eq!(shown("\u{1F98A}\u{1F98A}abcdefghij".as_bytes(), 5), "abcde");
        assert_eq!(shown(b"ab\0cd", 15), "ab");
        // A character cut short at the end of the source is dropped whole.
        assert_eq!(shown(&"ab\u{1F98A}".as_bytes()[..4], 15), "ab");
    }

    #[test]
    fn display_name_survives_invalid_utf8_and_leading_spaces() {
        assert_eq!(shown(&[b'a', 0xFF, b'b', 0x80, b'c'], 15), "abc");
        assert_eq!(shown(&[0xE2, b'x', b'y'], 15), "xy");
        assert_eq!(shown(b"   pad  ", 15), "pad  ");
        assert_eq!(shown(b"a\x07b", 15), "ab");
        assert_eq!(shown(b"abc", 0), "");
    }

    #[test]
    fn recent_name_stops_at_nul_and_bad_utf8() {
        let mut s = UiSnap::default();
        s.recent[0].name[..3].copy_from_slice(b"abc");
        assert_eq!(s.recent_name(0), "abc");
        s.recent[1].name[..3].copy_from_slice(&[b'x', 0xFF, b'y']);
        assert_eq!(s.recent_name(1), "x");
        s.recent[2].name = [b'q'; RECENT_NAME];
        assert_eq!(s.recent_name(2).len(), RECENT_NAME);
        assert_eq!(s.recent_name(3), "");
    }

    fn prefs() -> NodePrefs {
        NodePrefs::new(&crate::prefs::BuildDefaults::default())
    }

    #[test]
    fn prefs_events_set_each_switch_and_report_changes() {
        let mut p = prefs();
        assert!(!apply_prefs_events(MeshEvent::NONE, &mut p));
        assert!(apply_prefs_events(EV_LEDS_OFF, &mut p));
        assert_eq!(p.leds_disabled, 1);
        assert!(!apply_prefs_events(EV_LEDS_OFF, &mut p), "already off");
        assert!(apply_prefs_events(EV_LEDS_ON, &mut p));
        assert_eq!(p.leds_disabled, 0);

        assert!(apply_prefs_events(EV_BUZZER_OFF, &mut p));
        assert_eq!(p.buzzer_quiet, 1);
        assert!(apply_prefs_events(EV_BUZZER_ON, &mut p));
        assert_eq!(p.buzzer_quiet, 0);
        // Vibrate-only (2) is quiet: asking for sound writes 0.
        p.buzzer_quiet = 2;
        assert!(apply_prefs_events(EV_BUZZER_ON, &mut p));
        assert_eq!(p.buzzer_quiet, 0);

        assert!(apply_prefs_events(EV_BLE_OFF, &mut p));
        assert_eq!(p.ble_disabled, 1);
        assert!(apply_prefs_events(EV_BLE_ON, &mut p));
        assert_eq!(p.ble_disabled, 0);

        assert!(apply_prefs_events(EV_GPS_ON, &mut p));
        assert_eq!(p.gps_enabled, 1);
        assert!(apply_prefs_events(EV_GPS_OFF, &mut p));
        assert_eq!(p.gps_enabled, 0);

        assert_eq!(p.msg_light, 0, "off by default");
        assert!(apply_prefs_events(EV_MSG_LIGHT_ON, &mut p));
        assert_eq!(p.msg_light, 1);
        assert!(!apply_prefs_events(EV_MSG_LIGHT_ON, &mut p), "already on");
        assert!(apply_prefs_events(EV_MSG_LIGHT_OFF, &mut p));
        assert_eq!(p.msg_light, 0);

        assert_eq!(p.wake_on_msg, 1, "on by default");
        assert!(apply_prefs_events(EV_MSG_WAKE_OFF, &mut p));
        assert_eq!(p.wake_on_msg, 0);
        assert!(!apply_prefs_events(EV_MSG_WAKE_OFF, &mut p), "already off");
        assert!(apply_prefs_events(EV_MSG_WAKE_ON, &mut p));
        assert_eq!(p.wake_on_msg, 1);
        assert!(apply_prefs_events(EV_MSG_WAKE_ON | EV_MSG_WAKE_OFF, &mut p));
        assert_eq!(p.wake_on_msg, 0, "off wins");
    }

    #[test]
    fn prefs_events_off_wins_over_on_and_ignore_other_bits() {
        let mut p = prefs();
        let both = EV_LEDS_ON | EV_LEDS_OFF | EV_BUZZER_ON | EV_BUZZER_OFF | EV_BLE_ON | EV_BLE_OFF;
        assert!(apply_prefs_events(both, &mut p));
        assert_eq!((p.leds_disabled, p.buzzer_quiet, p.ble_disabled), (1, 1, 1));
        let mut q = prefs();
        let before = q.clone();
        assert!(!apply_prefs_events(
            MeshEvent::TIMER | EV_ADVERT_FLOOD | EV_OFFGRID_ON,
            &mut q
        ));
        assert_eq!(q, before, "adverts and off-grid are not pref switches");
    }

    #[test]
    fn time_tag_letters() {
        assert_eq!(TimeTag::default().letter(), 'L');
        assert_eq!(
            [TimeTag::App, TimeTag::Mesh, TimeTag::Gps].map(TimeTag::letter),
            ['A', 'M', 'G']
        );
    }

    #[test]
    fn ui_wake_bits_are_distinct_role_bits() {
        let all = [
            EV_ADVERT_ZERO_HOP,
            EV_ADVERT_FLOOD,
            EV_LEDS_OFF,
            EV_LEDS_ON,
            EV_BUZZER_OFF,
            EV_BUZZER_ON,
            EV_BLE_OFF,
            EV_BLE_ON,
            EV_GPS_OFF,
            EV_GPS_ON,
            EV_OFFGRID_OFF,
            EV_OFFGRID_ON,
            EV_MSG_LIGHT_ON,
            EV_MSG_LIGHT_OFF,
            EV_FIND_STOP,
            EV_MSG_WAKE_ON,
            EV_MSG_WAKE_OFF,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_eq!(a.bits() & b.bits(), 0);
            }
        }
        assert!(!EV_ADVERT_FLOOD.contains(EV_ADVERT_ZERO_HOP));
    }
}
