//! Who has the internal memory: an app or the WiFi. The chip cannot hold both an app's thread and
//! the WiFi driver, so an app closes before the WiFi driver starts, and none opens while the WiFi
//! is on.
//!
//! The firmware keeps one [`Gate`] in a critical section and does what the methods' results say.
//! Two parties use it: the UI task, which opens and closes apps, and the WiFi manager, on another
//! thread. Every method is one step, so whatever order they come in, the states below hold:
//!
//! | state | an app's memory | the WiFi driver |
//! |---|---|---|
//! | [`State::Free`] | none | none |
//! | [`State::App`] | taken (from the start of the opening) | none |
//! | [`State::Closing`] | taken; the WiFi waits for it | none |
//! | [`State::Wifi`] | none | may run |

/// Who has the memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// Nobody.
    #[default]
    Free,
    /// An app: it is opening, running or closing.
    App,
    /// An app that must close, because the WiFi is wanted.
    Closing,
    /// The WiFi.
    Wifi,
}

/// The arbiter (see the module documentation).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gate {
    state: State,
}

impl Gate {
    /// Nobody has the memory.
    pub const fn new() -> Self {
        Self { state: State::Free }
    }

    /// Who has it.
    pub fn state(&self) -> State {
        self.state
    }

    /// The WiFi wants the memory. `true`: it has it. `false`: an app has it and is now asked to
    /// close; ask again once [`Gate::app_closed`] was called.
    ///
    /// Both a request for the WiFi and the manager, right before it starts the driver, call this.
    pub fn wifi_request(&mut self) -> bool {
        self.state = match self.state {
            State::Free | State::Wifi => State::Wifi,
            State::App | State::Closing => State::Closing,
        };
        self.state == State::Wifi
    }

    /// The WiFi driver is gone, or did not start. Without effect when the WiFi has not got the
    /// memory: a waiting request stays.
    pub fn wifi_release(&mut self) {
        if self.state == State::Wifi {
            self.state = State::Free;
        }
    }

    /// An app wants to open. `true`: it has the memory, until [`Gate::app_closed`].
    #[must_use]
    pub fn app_open(&mut self) -> bool {
        let free = self.state == State::Free;
        if free {
            self.state = State::App;
        }
        free
    }

    /// The app's memory is given back, or its opening failed. `true`: the WiFi was waiting for it
    /// and must ask again.
    #[must_use]
    pub fn app_closed(&mut self) -> bool {
        let waits = self.state == State::Closing;
        if matches!(self.state, State::App | State::Closing) {
            self.state = State::Free;
        }
        waits
    }
}

/// The WiFi's side of the firmware, for the functions below.
pub trait Wifi {
    /// [`Gate::wifi_request`] on the firmware's gate.
    fn request(&self) -> bool;
    /// [`Gate::wifi_release`] on the firmware's gate.
    fn release(&self);
    /// The WiFi is wanted now.
    fn wanted(&self) -> bool;
    /// Starts the manager, if it was not started yet.
    fn start_manager(&self);
    /// The manager runs and gives the memory back when it does not need it.
    fn manager_runs(&self) -> bool;
    /// The manager ends for good.
    fn manager_ended(&self);
}

/// The WiFi is wanted: starts it, or has a running app closed first. Then [`resume`] goes on. Whether
/// it could start.
pub fn start(wifi: &impl Wifi) -> bool {
    if !wifi.request() {
        return false;
    }
    wifi.start_manager();
    // Without a manager nobody else gives the memory back.
    if !wifi.manager_runs() {
        wifi.release();
    }
    true
}

/// The app that the WiFi was waiting for is closed: starts the WiFi if it is still wanted.
pub fn resume(wifi: &impl Wifi) {
    if wifi.wanted() {
        start(wifi);
    }
}

/// Completes when the driver may start. `gone` completes each time an app was closed that the WiFi
/// was waiting for.
pub async fn claim(wifi: &impl Wifi, mut gone: impl AsyncFnMut()) {
    while !wifi.request() {
        gone().await;
    }
}

/// Held by the manager: when it ends, whatever the reason, apps may run.
#[derive(Debug)]
pub struct ManagerEnds<W: Wifi>(pub W);

impl<W: Wifi> Drop for ManagerEnds<W> {
    fn drop(&mut self) {
        // First: a start that comes in between sees that nobody else gives the memory back.
        self.0.manager_ended();
        self.0.release();
    }
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    use super::*;

    /// The firmware's WiFi side, with a manager that can fail to start.
    #[derive(Default)]
    struct Fake {
        gate: RefCell<Gate>,
        wanted: Cell<bool>,
        started: Cell<u32>,
        runs: Cell<bool>,
        fails: Cell<bool>,
        gone: Cell<bool>,
    }

    impl Wifi for &Fake {
        fn request(&self) -> bool {
            self.gate.borrow_mut().wifi_request()
        }
        fn release(&self) {
            self.gate.borrow_mut().wifi_release();
        }
        fn wanted(&self) -> bool {
            self.wanted.get()
        }
        fn start_manager(&self) {
            self.started.set(self.started.get() + 1);
            self.runs.set(!self.fails.get());
        }
        fn manager_runs(&self) -> bool {
            self.runs.get()
        }
        fn manager_ended(&self) {
            assert_ne!(self.state(), State::Free, "not before it is noted");
            self.runs.set(false);
            self.gone.set(true);
        }
    }

    impl Fake {
        fn state(&self) -> State {
            self.gate.borrow().state()
        }
        fn open(&self) -> bool {
            self.gate.borrow_mut().app_open()
        }
        fn close(&self) -> bool {
            self.gate.borrow_mut().app_closed()
        }
    }

    #[test]
    fn a_start_under_an_app_goes_on_after_it() {
        let f = &Fake::default();
        f.wanted.set(true);
        assert!(f.open());
        assert!(!start(&f));
        assert_eq!((f.started.get(), f.state()), (0, State::Closing));
        assert!(f.close());
        resume(&f);
        assert_eq!((f.started.get(), f.state()), (1, State::Wifi));
    }

    #[test]
    fn nothing_starts_that_is_not_wanted_any_more() {
        let f = &Fake::default();
        assert!(f.open());
        assert!(!start(&f));
        assert!(f.close());
        resume(&f);
        assert_eq!((f.started.get(), f.state()), (0, State::Free));
    }

    #[test]
    fn without_a_manager_the_memory_is_given_back() {
        let f = &Fake::default();
        f.fails.set(true);
        assert!(start(&f));
        assert_eq!(f.state(), State::Free);
        assert!(f.open());
    }

    #[test]
    fn the_end_of_the_manager_lets_apps_run() {
        let f = &Fake::default();
        assert!(start(&f));
        let ends = ManagerEnds(f);
        assert!(!f.open());
        drop(ends);
        assert!(f.gone.get() && f.open());
    }

    #[test]
    fn the_driver_waits_for_the_app() {
        let f = &Fake::default();
        assert!(f.open());
        // Completes once per call that finds the signal set.
        let signal = Cell::new(false);
        let gone = async || {
            core::future::poll_fn(|_| {
                if signal.take() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        };
        let mut claimed = pin!(claim(&f, gone));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(claimed.as_mut().poll(&mut cx).is_pending());
        assert_eq!(f.state(), State::Closing);
        // A signal from an app before this one does not start the driver.
        signal.set(true);
        assert!(claimed.as_mut().poll(&mut cx).is_pending());
        assert!(f.close());
        signal.set(true);
        assert!(claimed.as_mut().poll(&mut cx).is_ready());
        assert_eq!(f.state(), State::Wifi);
        // Without an app it does not wait at all.
        let mut claimed = pin!(claim(&f, async || unreachable!()));
        assert!(claimed.as_mut().poll(&mut cx).is_ready());
    }

    const ALL: [State; 4] = [State::Free, State::App, State::Closing, State::Wifi];

    fn gate(state: State) -> Gate {
        Gate { state }
    }

    /// Every method in every state: what it returns and where it leads.
    #[test]
    fn every_transition() {
        use State::{App, Closing, Free, Wifi};
        type Step = fn(&mut Gate) -> bool;
        let release: Step = |g| {
            g.wifi_release();
            true
        };
        #[rustfmt::skip]
        let table: [(&str, Step, [(bool, State); 4]); 4] = [
            // from:                        Free           App              Closing          Wifi
            ("request", Gate::wifi_request, [(true, Wifi), (false, Closing), (false, Closing), (true, Wifi)]),
            ("release", release,            [(true, Free), (true, App),      (true, Closing),  (true, Free)]),
            ("open",    Gate::app_open,     [(true, App),  (false, App),     (false, Closing), (false, Wifi)]),
            ("closed",  Gate::app_closed,   [(false, Free), (false, Free),   (true, Free),     (false, Wifi)]),
        ];
        for (name, step, want) in table {
            for (from, want) in ALL.into_iter().zip(want) {
                let mut g = gate(from);
                assert_eq!((step(&mut g), g.state()), want, "{name} in {from:?}");
            }
        }
        assert_eq!(Gate::new(), Gate::default());
    }

    /// The request comes between the gate's yes to the opening and the app's first instruction.
    #[test]
    fn wifi_asked_for_while_an_app_opens() {
        let mut g = Gate::new();
        assert!(g.app_open());
        assert!(!g.wifi_request(), "the app has the memory already");
        assert_eq!(g.state(), State::Closing, "it closes at its first turn");
        assert!(!g.wifi_request(), "the manager asks too, and waits");
        assert!(g.app_closed(), "whoever closes it resumes the WiFi");
        assert!(g.wifi_request());
        assert!(!g.app_open(), "none opens while the WiFi is on");
    }

    /// An opening that fails (no memory, bad source) gives way as a closed app does.
    #[test]
    fn wifi_asked_for_while_an_opening_fails() {
        let mut g = Gate::new();
        assert!(g.app_open());
        assert!(!g.wifi_request());
        assert!(g.app_closed());
        assert!(!g.app_closed(), "said once");
    }

    /// The request comes while an app closes for a reason of its own.
    #[test]
    fn wifi_asked_for_while_an_app_closes() {
        let mut g = Gate::new();
        assert!(g.app_open());
        // Its thread is being stopped: the memory is still in use.
        assert!(!g.wifi_request());
        assert!(!g.app_open(), "no second app slips in between");
        assert!(g.app_closed());
        assert_eq!(g.state(), State::Free);
        assert!(g.wifi_request());
    }

    /// The WiFi is not wanted any more by the time the app is gone.
    #[test]
    fn wifi_that_changed_its_mind() {
        let mut g = Gate::new();
        assert!(g.app_open());
        assert!(!g.wifi_request());
        // The manager sees "off" and releases what it never had: the app still closes.
        g.wifi_release();
        assert_eq!(g.state(), State::Closing);
        assert!(g.app_closed());
        assert!(g.app_open(), "nobody asked again");
    }

    /// An app that opens between two uses of the WiFi makes the manager wait before the next one.
    #[test]
    fn an_app_between_two_uses_of_the_wifi() {
        let mut g = Gate::new();
        assert!(g.wifi_request() && g.wifi_request(), "request, then driver");
        assert!(!g.app_open());
        g.wifi_release();
        assert!(g.app_open());
        assert!(!g.wifi_request());
        assert!(g.app_closed());
        assert!(g.wifi_request());
    }

    /// Every sequence of up to seven steps: an app's memory and the driver never exist together,
    /// and a waiting WiFi is always told.
    #[test]
    fn never_both_in_any_order() {
        fn walk(g: &Gate, app: bool, driver: bool, told: bool, left: u32) {
            assert!(!(app && driver), "{g:?}");
            assert_eq!(app, matches!(g.state(), State::App | State::Closing));
            assert!(!driver || g.state() == State::Wifi);
            assert_eq!(told, g.state() != State::Closing);
            if left == 0 {
                return;
            }
            let step = |f: &dyn Fn(&mut Gate) -> bool| {
                let mut g = g.clone();
                let r = f(&mut g);
                (g, r)
            };
            // A request from the UI, then the manager's own, which starts the driver.
            let (n, ok) = step(&|g| g.wifi_request());
            walk(&n, app, driver, ok, left - 1);
            walk(&n, app, driver || ok, ok, left - 1);
            // The driver stopped.
            let (n, _) = step(&|g| {
                g.wifi_release();
                true
            });
            walk(&n, app, false, told, left - 1);
            // The UI task opens only when it has no app, and closes only when it has one.
            if app {
                let (n, waits) = step(&|g| g.app_closed());
                assert_eq!(waits, !told);
                walk(&n, false, driver, true, left - 1);
            } else {
                let (n, ok) = step(&|g| g.app_open());
                walk(&n, ok, driver, told, left - 1);
            }
        }
        walk(&Gate::new(), false, false, true, 7);
    }
}
