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
//!   [`SERVE_MS`] ([`Share`]). What the firmware makes it wait for that is a rest, not work of the callback
//!   ([`Pace::rested`]). The app's thread waits in pieces of [`WAIT_STEP_MS`] ([`rest_ms`]), so that it
//!   ends at once when it has to. The limit on one callback is the same as in front.
//! - **Its data.** `AppApi` too: at most every [`BACK_SAVE_MS`], and when the user leaves, comes back, when
//!   it ends, and before a restart.
//! - **Its end.** [`ends`] says why, and [`room`] when another app may load its data.
//! - **Between the tasks.** [`Ball`] is what the task that watches the trackball asks of the UI's, and
//!   [`Slot`] what the UI asks for the app in the background. Both go by the run of the app, so nothing that
//!   was meant for one app reaches the next.

use em_lua::vm::End;
use em_ui::app::app_page::{AppEnd, EndCause};
use em_ui::model::{AppCmdErr, AppRun};

pub use em_ui::app::app_api::BACK_SAVE_MS;
pub use em_ui::app::back_rules::{
    CALLBACK_GAP_MS, CLOSE_MS, Held, LEAVE_MS, Place, Press, REST_FACTOR, SERVE_MS, Sight,
    next_start,
};

/// The longest an app's thread waits in one piece before it looks whether it is to end, ms.
pub const WAIT_STEP_MS: u64 = 100;
/// The least time between two lines in the log about the app in the background, ms.
pub const LOG_GAP_MS: u64 = 60_000;

/// Why an app is closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// It has ended.
    Ended,
    /// The user held the trackball, or pressed one of the keys that do the same.
    Held,
    /// `main.lua` or a handler ran for too long ([`crate::pure::app_limit`]).
    TimeLimit,
    /// The WiFi needs the memory.
    Wifi,
    /// The UI has something to ask that cannot wait.
    Ui,
    /// A phone is being paired.
    Pairing,
    /// Another app takes its place in the background, or the owner does not allow it any more.
    Replaced,
}

/// What the user is told about an app that was closed for `why`. `end` is how it ended; `None` when its
/// thread was deleted before it did.
pub fn end_page(why: Why, end: Option<&End>) -> AppEnd<'_> {
    AppEnd::Cause(match (why, end) {
        (Why::Ended, Some(End::Error(text))) => return AppEnd::Error(text),
        (Why::Ended, Some(End::NoMemory)) => EndCause::NoMemory,
        (Why::Ended, Some(End::Finished)) => return AppEnd::Finished,
        // It did not end by itself, and nobody has said why it was stopped.
        (Why::Ended, Some(End::Stopped) | None) => return AppEnd::Quiet,
        (Why::TimeLimit, _) => EndCause::TooLong,
        (Why::Wifi, _) => EndCause::WifiOn,
        (Why::Ui, _) => EndCause::NeededScreen,
        (Why::Pairing, _) => EndCause::Pairing,
        (Why::Held, _) => return AppEnd::User,
        (Why::Replaced, _) => return AppEnd::Quiet,
    })
}

/// What goes on around the app in the background.
#[derive(Clone, Copy, Debug, Default)]
pub struct Around {
    /// The user wants it closed: the trackball, or `AppCmd::Close` for this run.
    pub user: bool,
    /// It has ended.
    pub ended: bool,
    /// The WiFi wants the memory.
    pub wifi: bool,
    /// The device asks for a decision about an update, which needs the memory too.
    pub update: bool,
    /// The owner's approval of this run is gone, or does not allow the background any more.
    pub not_allowed: bool,
    /// Another app, which the user has opened, waits for its place.
    pub replaced: bool,
}

/// Whether the app in the background is to end, and what the user is told then. Without the approval, as
/// after a factory reset, nothing is said, whatever else has happened. Then comes what the user has asked for:
/// an app that was stopped for that has ended too. `Finished` stands for every end of its own
/// ([`end_page`]).
pub fn ends(a: Around) -> Option<AppEnd<'static>> {
    if a.not_allowed {
        Some(AppEnd::Quiet)
    } else if a.user {
        Some(AppEnd::User)
    } else if a.ended {
        Some(AppEnd::Finished)
    } else if a.wifi {
        Some(AppEnd::Cause(EndCause::WifiOn))
    } else if a.update {
        Some(AppEnd::Cause(EndCause::NeededScreen))
    } else if a.replaced {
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

/// When the callbacks and calls of an app take place. The app's thread keeps it, in front too: so the first
/// callback after the user has left is as far from the last one as any other.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    /// When the app's last stretch of work began.
    began: u64,
    /// When it ended; `None` while the app works.
    ended: Option<u64>,
    /// So much of the time since `began` the firmware has made it rest.
    rested: u64,
    /// The app has just come back from waiting: the callback it does now belongs to the same work.
    fresh: bool,
    share: Share,
}

impl Pace {
    /// The app starts.
    pub fn new(now_ms: u64) -> Self {
        Self {
            began: now_ms,
            ended: None,
            rested: 0,
            fresh: false,
            share: Share::default(),
        }
    }

    /// The app has nothing to do, at `now_ms`.
    pub fn waits(&mut self, now_ms: u64) {
        self.ended.get_or_insert(now_ms);
    }

    /// Until when an app in the background rests before it works again.
    pub fn next_ms(&self) -> u64 {
        self.ended
            .map_or(0, |ended| next_start(self.began, ended, self.rested))
    }

    /// The firmware has made it rest for so long since the work began, ms: for calls and pictures, which have
    /// paid with that already.
    pub fn rested(&mut self, ms: u64) {
        self.rested = self.rested.saturating_add(ms);
    }

    /// It has something to do after a wait, and has rested. A callback follows.
    pub fn works(&mut self, now_ms: u64) {
        self.begins(now_ms);
        self.fresh = true;
    }

    /// The callback for which [`Pace::another`] was true begins, after its rest.
    pub fn begins(&mut self, now_ms: u64) {
        self.began = now_ms;
        self.ended = None;
        self.rested = 0;
    }

    /// A callback is about to begin. Whether it is another one without a wait since the last, which has ended
    /// then: the app rests until [`Pace::next_ms`], and [`Pace::begins`] follows.
    pub fn another(&mut self, now_ms: u64) -> bool {
        let another = !core::mem::take(&mut self.fresh);
        if another {
            self.waits(now_ms);
        }
        another
    }

    /// When the call or the picture that comes now is served, in the background.
    pub fn serve(&mut self, now_ms: u64) -> u64 {
        self.share.take(now_ms)
    }
}

/// What the held trackball asks of the task that has the screen. It is kept until that looks.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ball {
    /// The page about it is to come over this run.
    page: Option<(AppRun, bool)>,
    /// It is held long enough for that page, and still down.
    held: bool,
    /// It was let go to leave this run.
    leave: Option<AppRun>,
}

impl Ball {
    /// Nothing is asked.
    pub const fn new() -> Self {
        Self {
            page: None,
            held: false,
            leave: None,
        }
    }

    /// It is held in `run`: the page is to say what letting go does.
    pub fn notice(&mut self, run: AppRun, leaves: bool) {
        self.page = Some((run, leaves));
        self.held = true;
    }

    /// It is up again. `leave`: the user leaves this run with that.
    pub fn up(&mut self, leave: Option<AppRun>) {
        *self = Self {
            leave,
            ..Self::new()
        };
    }

    /// Whether the page is to come over `run`, once for each press, and whether it says that letting go
    /// leaves the app.
    pub fn take_page(&mut self, run: AppRun) -> Option<bool> {
        self.page.take().filter(|p| p.0 == run).map(|p| p.1)
    }

    /// Whether the page may stay.
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// Whether the user leaves `run`, once.
    pub fn take_leave(&mut self, run: AppRun) -> bool {
        self.leave.take() == Some(run)
    }
}

/// The app in the background, as the UI's commands see it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Slot {
    run: Option<AppRun>,
    show: bool,
    close: bool,
}

impl Slot {
    /// The user has left this run.
    pub fn left(&mut self, run: AppRun) {
        *self = Self {
            run: Some(run),
            ..Self::default()
        };
    }

    /// It is in front again, or has ended.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The run in the background, until it has ended.
    pub fn run(&self) -> Option<AppRun> {
        self.run
    }

    /// It is to end now: it cannot come back any more.
    pub fn closing(&mut self) {
        self.close = true;
        self.show = false;
    }

    /// The user wants this run in front.
    ///
    /// # Errors
    ///
    /// [`AppCmdErr::NotFound`] when it is not in the background, or is to end already.
    pub fn show(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        if self.run != Some(run) || self.close {
            return Err(AppCmdErr::NotFound);
        }
        self.show = true;
        Ok(())
    }

    /// The user wants this run closed.
    ///
    /// # Errors
    ///
    /// [`AppCmdErr::NotFound`] when it is not in the background.
    pub fn close(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        if self.run != Some(run) {
            return Err(AppCmdErr::NotFound);
        }
        self.closing();
        Ok(())
    }

    /// Whether the user wants it in front, once.
    pub fn take_show(&mut self) -> bool {
        core::mem::take(&mut self.show)
    }

    /// Whether the user wants it closed.
    pub fn wants_close(&self) -> bool {
        self.close
    }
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
            ended: true,
            wifi: true,
            update: true,
            not_allowed: true,
            replaced: true,
        };
        assert_eq!(ends(a), Some(AppEnd::Quiet), "after a factory reset");
        a.not_allowed = false;
        assert_eq!(ends(a), Some(AppEnd::User));
        a.user = false;
        assert_eq!(ends(a), Some(AppEnd::Finished));
        a.ended = false;
        assert_eq!(ends(a), Some(AppEnd::Cause(EndCause::WifiOn)));
        a.wifi = false;
        assert_eq!(ends(a), Some(AppEnd::Cause(EndCause::NeededScreen)));
        a.update = false;
        assert_eq!(ends(a), Some(AppEnd::Quiet));
        a.replaced = false;
        assert_eq!(ends(a), None);
    }

    #[test]
    fn an_app_that_was_stopped_has_not_ended_by_itself() {
        assert_eq!(end_page(Why::Ended, Some(&End::Finished)), AppEnd::Finished);
        let error = End::Error(heapless::String::try_from("no").unwrap());
        assert_eq!(end_page(Why::Ended, Some(&error)), AppEnd::Error("no"));
        assert_eq!(
            end_page(Why::Ended, Some(&End::NoMemory)),
            AppEnd::Cause(EndCause::NoMemory)
        );
        for end in [Some(&End::Stopped), None] {
            assert_eq!(end_page(Why::Ended, end), AppEnd::Quiet);
        }
        // Whatever it did in the end, the reason to close it is what is said.
        for end in [Some(&End::Finished), Some(&error), None] {
            assert_eq!(end_page(Why::Held, end), AppEnd::User);
            assert_eq!(end_page(Why::Replaced, end), AppEnd::Quiet);
            let long = AppEnd::Cause(EndCause::TooLong);
            assert_eq!(end_page(Why::TimeLimit, end), long);
        }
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

    fn run(number: u32) -> AppRun {
        let id = AppId::new(b"TRACK").unwrap();
        AppRun { id, number }
    }

    #[test]
    fn what_the_trackball_asks_is_for_one_run_and_once() {
        let mut b = Ball::new();
        assert!(!b.is_held() && b.take_page(run(1)).is_none() && !b.take_leave(run(1)));
        b.notice(run(1), true);
        assert!(b.is_held());
        assert_eq!(
            (b.take_page(run(1)), b.take_page(run(1))),
            (Some(true), None)
        );
        assert!(b.is_held(), "until it is let go");
        b.up(Some(run(1)));
        assert!(!b.is_held() && b.take_leave(run(1)) && !b.take_leave(run(1)));
        // The app has gone meanwhile, and another one runs.
        b.notice(run(1), false);
        assert_eq!(b.take_page(run(2)), None);
        b.up(Some(run(1)));
        assert!(!b.take_leave(run(2)));
        // Let go before anybody looked: no page comes.
        b.notice(run(3), false);
        b.up(None);
        assert_eq!((b.take_page(run(3)), b.is_held()), (None, false));
    }

    #[test]
    fn the_user_can_have_only_the_run_that_is_there() {
        let gone = Err(AppCmdErr::NotFound);
        let mut s = Slot::default();
        assert_eq!((s.show(run(1)), s.close(run(1))), (gone, gone));
        s.left(run(1));
        assert_eq!(s.run(), Some(run(1)));
        assert_eq!((s.show(run(2)), s.close(run(2))), (gone, gone));
        assert!(!s.take_show() && !s.wants_close());
        assert_eq!(s.show(run(1)), Ok(()));
        assert!(s.take_show() && !s.take_show());
        // To close wins, and there is no way back from it.
        assert_eq!((s.show(run(1)), s.close(run(1))), (Ok(()), Ok(())));
        assert!(!s.take_show() && s.wants_close());
        assert_eq!((s.show(run(1)), s.close(run(1))), (gone, Ok(())));
        assert_eq!(s.run(), Some(run(1)), "until it has ended");
        s.clear();
        assert_eq!((s.run(), s.wants_close()), (None, false));
        s.left(run(2));
        s.closing();
        assert_eq!(s.show(run(2)), gone);
        s.left(run(3));
        assert_eq!(s.show(run(3)), Ok(()), "nothing is left of the last one");
    }

    #[test]
    fn callbacks_without_a_wait_between_them_are_as_far_apart_as_others() {
        let mut p = Pace::new(4_000);
        assert_eq!(p.next_ms(), 0);
        // main.lua begins without a wait, and works for 50 ms.
        assert!(p.another(4_000));
        assert_eq!(p.next_ms(), 5_000);
        p.begins(5_000);
        p.waits(5_050);
        p.waits(5_400);
        assert_eq!(p.next_ms(), 6_000);
        // A handler; tidying up before it counts as its time.
        p.works(6_000);
        assert!(!p.another(6_150));
        // The next one follows at once.
        assert!(p.another(6_200));
        assert_eq!(p.next_ms(), 6_200 + 9 * 200);
        p.begins(8_000);
        assert_eq!(p.next_ms(), 0, "it works");
        assert!(p.another(8_100), "and one more");
        assert_eq!(p.next_ms(), 9_000);
        assert_eq!((p.serve(8_010), p.serve(8_010)), (8_110, 8_210));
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

    /// A callback with `calls` calls and `own` ms of work, again and again for an hour, with a timer that is
    /// always due: callbacks, calls and work.
    fn an_hour(calls: u64, own: u64) -> (u64, u64, u64) {
        let mut p = Pace::new(0);
        let (mut now, mut n) = (0, 0);
        p.works(now);
        while now < 3_600_000 {
            assert!(!p.another(now));
            for _ in 0..calls {
                let at = p.serve(now);
                p.rested(at - now);
                now = at;
            }
            now += own;
            n += 1;
            p.waits(now);
            now = p.next_ms();
            p.works(now);
        }
        (n, n * calls, n * own)
    }

    #[test]
    fn calls_are_not_paid_for_twice() {
        // The figures in docs/develop/lua-apps.md.
        assert_eq!(an_hour(1, 20).0, 3600, "every second");
        assert_eq!(an_hour(10, 20).0, 3000, "every 1.2 seconds");
        assert_eq!(an_hour(100, 20).0, 353, "every 10.2 seconds");
        assert_eq!(an_hour(0, 500).0, 720, "every 5 seconds");
        for calls in [0, 1, 5, 9, 10, 11, 100, 500] {
            for own in [0, 1, 20, 100, 1_000, 4_000] {
                let (n, calls, own) = an_hour(calls, own);
                // The last one may end after the hour.
                let most = 3_600_000 + 3_600_000 / n;
                assert!(own * 10 <= most, "{n} {calls} {own}");
                assert!(calls * 100 <= most, "{n} {calls} {own}");
            }
        }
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
                now = next_start(now, end, 0);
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
