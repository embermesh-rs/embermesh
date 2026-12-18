//! The heartbeat blink phase.

/// Heartbeat period, as ZephCore `ui_common.c` (`LED_CYCLE_MS`); the design said 2 s.
pub const HEARTBEAT_PERIOD_MS: u32 = 4000;
/// Heartbeat pulse width (ZephCore `LED_ON_MS`).
pub const HEARTBEAT_ON_MS: u32 = 20;

/// Whether the heartbeat LED is lit at `now_ms`.
pub const fn heartbeat_lit(now_ms: u32) -> bool {
    now_ms % HEARTBEAT_PERIOD_MS < HEARTBEAT_ON_MS
}

/// Find-me LED period: 150 ms on, 350 ms off, a quick strobe a person can pick out of a dark room.
pub const FIND_PERIOD_MS: u32 = 500;
/// Find-me LED on time.
pub const FIND_ON_MS: u32 = 150;

/// Whether the find-me LED is lit at `now_ms`. The alert overrides the heartbeat, a message flash
/// and the LEDs-off setting.
pub const fn find_lit(now_ms: u32) -> bool {
    now_ms % FIND_PERIOD_MS < FIND_ON_MS
}

/// Milliseconds from `now_ms` until [`find_lit`] next changes (at least 1).
pub const fn find_next_change_ms(now_ms: u32) -> u32 {
    let phase = now_ms % FIND_PERIOD_MS;
    if phase < FIND_ON_MS {
        FIND_ON_MS - phase
    } else {
        FIND_PERIOD_MS - phase
    }
}

/// How long the LED flashes for a new message (ZephCore `LED_ON_MSG_MS`).
pub const MSG_FLASH_MS: u32 = 200;

/// `leds.hb` modes that show message activity: `all` and `unread` (ZephCore `LEDS_HB_ALL` and
/// `LEDS_HB_UNREAD`; `hb` and `off` never do).
const HB_ALL: u8 = 0;
const HB_UNREAD: u8 = 2;

/// Whether a new message flashes the LED: the LEDs are on, the heartbeat mode shows message
/// activity and no app is connected to receive it (ZephCore `ui_led_flash_msg` and `ui_notify`).
pub const fn msg_flash_allowed(hb_mode: u8, leds_off: bool, app_connected: bool) -> bool {
    !leds_off && !app_connected && (hb_mode == HB_ALL || hb_mode == HB_UNREAD)
}

/// The end of a message flash that starts at `now_ms`, never 0 (0 means no flash).
pub const fn flash_end(now_ms: u32) -> u32 {
    now_ms.wrapping_add(MSG_FLASH_MS) | 1
}

/// Milliseconds of a message flash left at `now_ms` (0 when over or none; `end_ms` as from
/// [`flash_end`]). Wrap-safe: the end counts as past once the clock is within half the range
/// beyond it.
pub const fn flash_left_ms(now_ms: u32, end_ms: u32) -> u32 {
    if end_ms == 0 {
        return 0;
    }
    let left = end_ms.wrapping_sub(now_ms) as i32;
    if left > 0 { left as u32 } else { 0 }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn message_flash_follows_the_led_mode_and_the_link() {
        // all (0) and unread (2) flash; hb (1) and off (3) never do; unknown modes do not.
        assert!(msg_flash_allowed(0, false, false));
        assert!(msg_flash_allowed(2, false, false));
        assert!(!msg_flash_allowed(1, false, false));
        assert!(!msg_flash_allowed(3, false, false));
        assert!(!msg_flash_allowed(9, false, false));
        // LEDs disabled, or an app there to take the message: dark.
        assert!(!msg_flash_allowed(0, true, false));
        assert!(!msg_flash_allowed(0, false, true));
    }

    #[test]
    fn message_flash_runs_its_length_and_ends() {
        assert_eq!(flash_left_ms(1000, 0), 0, "none");
        let end = flash_end(1000);
        assert_ne!(end, 0);
        assert_eq!(flash_left_ms(1000, end), 201); // 1200 | 1, the end is odd
        assert_eq!(flash_left_ms(1100, end), 101);
        assert_eq!(flash_left_ms(end, end), 0);
        assert_eq!(flash_left_ms(end + 5000, end), 0);
    }

    #[test]
    fn message_flash_survives_the_clock_wrap() {
        let now = u32::MAX - 50;
        let end = flash_end(now);
        assert!(flash_left_ms(now, end) > 0);
        assert!(
            flash_left_ms(now.wrapping_add(100), end) > 0,
            "wrapped, still on"
        );
        assert_eq!(flash_left_ms(now.wrapping_add(300), end), 0);
        // A flash that would end exactly at 0 is stored as 1, not as "none".
        assert_eq!(flash_end(u32::MAX - MSG_FLASH_MS + 1), 1);
        assert!(flash_left_ms(u32::MAX - 5, 1) > 0);
    }

    #[test]
    fn find_led_strobes_150_on_350_off() {
        assert!(find_lit(0));
        assert!(find_lit(FIND_ON_MS - 1));
        assert!(!find_lit(FIND_ON_MS));
        assert!(!find_lit(FIND_PERIOD_MS - 1));
        assert!(find_lit(FIND_PERIOD_MS));
        // Over a second the LED is on 300 ms.
        assert_eq!((0..1000).filter(|&t| find_lit(t)).count(), 300);
    }

    #[test]
    fn find_led_sleeps_to_the_next_change() {
        for t in 0..2 * FIND_PERIOD_MS {
            let wait = find_next_change_ms(t);
            assert!((1..=FIND_PERIOD_MS - FIND_ON_MS).contains(&wait), "t={t}");
            assert_ne!(find_lit(t), find_lit(t + wait), "t={t}");
            assert_eq!(find_lit(t), find_lit(t + wait - 1), "t={t}");
        }
    }

    #[test]
    fn heartbeat_is_one_short_pulse_per_period() {
        assert!(heartbeat_lit(0));
        assert!(heartbeat_lit(HEARTBEAT_ON_MS - 1));
        assert!(!heartbeat_lit(HEARTBEAT_ON_MS));
        assert!(!heartbeat_lit(HEARTBEAT_PERIOD_MS - 1));
        assert!(heartbeat_lit(HEARTBEAT_PERIOD_MS));
        assert!(heartbeat_lit(10 * HEARTBEAT_PERIOD_MS + 5));
    }
}
