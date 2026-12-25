//! An app that the user has left and that goes on in the background: the rules that need no hardware.
//!
//! One app at a time is kept, whether it has the screen or not. It keeps its thread and its memory; what
//! it loses is the screen, the input, the loudspeaker and most of its time.
//!
//! - **The trackball.** What a press does goes by its length and by where it began: [`Press`], which the
//!   simulator uses too.
//! - **Leaving.** `Ui::app_leave` does it in the one order that is safe, here and in the simulator: an app
//!   that is to close is not left any more; then the app's calls are told
//!   ([`Running::set_background`](super::app_run::Running::set_background)), which can still say no; the
//!   sound stops, what the user did last is dropped, and the UI gets the screen. The permission comes from
//!   the owner's approval of this run, and `AppApi::shown` is the only place that reads it. On the way back
//!   the calls are told last, once the firmware's page is on the panel.
//! - **What it gets.** `AppApi` decides that, by the same flag. A picture is not sent anywhere, and the app
//!   is told 0 pixels.
//! - **Its time.** A callback begins at [`next_start`] at the earliest, and each call and each picture takes
//!   [`SERVE_MS`] ([`Share`]). The app's thread waits in pieces of [`WAIT_STEP_MS`] ([`rest_ms`]), so that it
//!   ends at once when it has to. The limit on one callback is the same as in front.
//! - **Its data.** `AppApi` too: at most every [`BACK_SAVE_MS`], and when the user leaves, comes back, when
//!   it ends, and before a restart.
//! - **Its end.** [`ends`] says why, and [`room`] when another app may load its data.

use em_ui::app::app_page::{AppEnd, EndCause};
use em_ui::model::AppRun;

pub use em_ui::app::app_api::BACK_SAVE_MS;
pub use em_ui::app::back_rules::{
    CALLBACK_GAP_MS, CLOSE_MS, Held, LEAVE_MS, Place, Press, REST_FACTOR, SERVE_MS, Sight,
    next_start,
};

/// The longest an app's thread waits in one piece before it looks whether it is to end, ms.
pub const WAIT_STEP_MS: u64 = 100;
/// The least time between two lines in the log about the app in the background, ms.
pub const LOG_GAP_MS: u64 = 60_000;

/// What goes on around the app in the background.
#[derive(Clone, Copy, Debug, Default)]
pub struct Around {
    /// The user wants it closed: the trackball, or `AppCmd::Close` for this run.
    pub user: bool,
    /// The WiFi wants the memory.
    pub wifi: bool,
    /// The device asks for a decision about an update, which needs the memory too.
    pub update: bool,
    /// The owner's approval of this run is gone, or does not allow the background any more.
    pub not_allowed: bool,
    /// Another app, which the user has opened, waits for its place.
    pub replaced: bool,
}

/// Whether the app in the background is to end, and what the user is told then. What the user has asked
/// for comes first, and then what they would wonder about.
pub fn ends(a: Around) -> Option<AppEnd<'static>> {
    if a.user {
        Some(AppEnd::User)
    } else if a.wifi {
        Some(AppEnd::Cause(EndCause::WifiOn))
    } else if a.update {
        Some(AppEnd::Cause(EndCause::NeededScreen))
    } else if a.not_allowed || a.replaced {
        Some(AppEnd::Quiet)
    } else {
        None
    }
}

/// Whether there is room for an app that is about to start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Room {
    /// Its data may be loaded.
    Free,
    /// The app in the background is to close first.
    CloseFirst,
    /// The last app is ending, or still saves.
    Wait,
}

/// The room for another app. `kept`: the one in the background, until it has ended; `busy`: an app
/// is still there in any way.
pub fn room(kept: Option<AppRun>, busy: bool) -> Room {
    match (kept, busy) {
        (Some(_), _) => Room::CloseFirst,
        (None, true) => Room::Wait,
        (None, false) => Room::Free,
    }
}

/// The app's part of the calls it makes in the background: one in [`SERVE_MS`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Share {
    next_ms: u64,
}

impl Share {
    /// When the call or the picture that came at `now_ms` is answered.
    pub fn take(&mut self, now_ms: u64) -> u64 {
        let at = self.next_ms.max(now_ms).saturating_add(SERVE_MS.into());
        self.next_ms = at;
        at
    }
}

/// How long the app's thread sleeps at `now_ms` before it looks again, when it rests until `until_ms`;
/// `None` when it has rested.
pub fn rest_ms(now_ms: u64, until_ms: u64) -> Option<u64> {
    let left = until_ms.saturating_sub(now_ms);
    (left > 0).then(|| left.min(WAIT_STEP_MS))
}

/// Lets a line into the log at most every [`LOG_GAP_MS`]: an app that runs for days must not fill it.
#[derive(Clone, Copy, Debug, Default)]
pub struct LogGap {
    last_ms: Option<u64>,
}

impl LogGap {
    /// Whether a line may go out now. It counts as written then.
    pub fn take(&mut self, now_ms: u64) -> bool {
        let free = self
            .last_ms
            .is_none_or(|at| now_ms.saturating_sub(at) >= LOG_GAP_MS);
        if free {
            self.last_ms = Some(now_ms);
        }
        free
    }
}

#[cfg(test)]
mod tests {
    use em_appkit::cfg::AppId;

    use super::*;

    #[test]
    fn the_first_reason_is_the_one_that_is_said() {
        assert_eq!(ends(Around::default()), None);
        let mut a = Around {
            user: true,
            wifi: true,
            update: true,
            not_allowed: true,
            replaced: true,
        };
        assert_eq!(ends(a), Some(AppEnd::User));
        a.user = false;
        assert_eq!(ends(a), Some(AppEnd::Cause(EndCause::WifiOn)));
        a.wifi = false;
        assert_eq!(ends(a), Some(AppEnd::Cause(EndCause::NeededScreen)));
        a.update = false;
        assert_eq!(ends(a), Some(AppEnd::Quiet));
        a.not_allowed = false;
        assert_eq!(ends(a), Some(AppEnd::Quiet));
        a.replaced = false;
        assert_eq!(ends(a), None);
    }

    #[test]
    fn another_app_waits_for_the_end_of_the_kept_one_and_for_its_save() {
        let id = AppId::new(b"TRACK").unwrap();
        let run = Some(AppRun { id, number: 1 });
        assert_eq!(room(run, true), Room::CloseFirst);
        assert_eq!(room(run, false), Room::CloseFirst);
        assert_eq!(room(None, true), Room::Wait);
        assert_eq!(room(None, false), Room::Free);
    }

    #[test]
    fn a_call_takes_a_tenth_of_a_second_however_many_come() {
        let mut s = Share::default();
        assert_eq!(s.take(5_000), 5_100);
        // Two at once: the second waits for the first.
        assert_eq!(s.take(5_000), 5_200);
        assert_eq!(s.take(9_000), 9_100, "nothing is saved up");
        // An app that calls without pause for a minute.
        let (mut now, mut n) = (10_000, 0);
        while now < 70_000 {
            now = s.take(now);
            n += 1;
        }
        assert_eq!(n, 600);
    }

    #[test]
    fn a_rest_is_slept_in_short_pieces() {
        let (mut now, mut n) = (1_000, 0);
        while let Some(ms) = rest_ms(now, 1_950) {
            assert!(ms > 0 && ms <= WAIT_STEP_MS);
            now += ms;
            n += 1;
        }
        assert_eq!((now, n), (1_950, 10));
        assert_eq!(rest_ms(2_000, 1_950), None);
    }

    /// The whole of a callback that never waits: it gets a tenth of the time.
    #[test]
    fn a_busy_app_leaves_nine_tenths_of_the_time() {
        for took in [1, 99, 100, 101, 1_000, 5_000] {
            let (mut now, mut ran) = (0, 0);
            while now < 1_000_000 {
                let end = now + took;
                ran += took;
                now = next_start(now, end);
            }
            assert!(ran * 10 <= now + took * 10, "{took}: {ran} of {now}");
        }
    }

    #[test]
    fn the_log_gets_a_line_a_minute() {
        let mut g = LogGap::default();
        assert!(g.take(0));
        assert!(!g.take(LOG_GAP_MS - 1));
        assert!(g.take(LOG_GAP_MS));
        assert!(!g.take(LOG_GAP_MS), "once");
        let lines = (0..86_400).filter(|s| g.take(1_000_000 + s * 1000)).count();
        assert_eq!(lines, 1440, "a day");
    }
}
