//! The handheld hotspot's rules, apart from the radio: who may open and close it, and what
//! closing the web upload window does to it.
//!
//! The web upload window is open on one network at a time: the station (the saved network) or
//! the handheld's own hotspot, which is always WPA2 with a fresh key. The UI may open either and
//! switch between them, because the user is at the device. The CLI (`start ota`, `stop ota`,
//! from the phone app's command line) may open a hotspot only when nothing else runs, and close
//! only the hotspot it opened, while no upload runs. So the CLI never switches networks, never
//! takes over or closes a window the user opened, and never makes a new code or key for one.
//!
//! Every close of a hotspot window, whatever the reason ([`CloseWhy`]), stops the hotspot and
//! wipes its key ([`teardown`]).

/// Who opened the hotspot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenedBy {
    /// The on-device UI.
    Ui,
    /// The CLI's `start ota`.
    Cli,
}

/// The network the web upload window is open on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowNet {
    /// The station, on the saved network.
    Station,
    /// The handheld's own hotspot, opened by the UI or the CLI.
    Hotspot(OpenedBy),
}

/// What the update flow is doing, for the rules.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flow {
    /// The network of the open web window; `None` while it is closed.
    pub window: Option<WindowNet>,
    /// The update flow is idle: no session, no staged or installed image, no URL check or
    /// download, no failure waiting to be acknowledged.
    pub idle: bool,
    /// An upload session runs (receiving or checking what the flash holds), from any source.
    pub session: bool,
}

/// The CLI's `start ota`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliStart {
    /// Open a hotspot window: a new key and code.
    Open,
    /// The CLI's own hotspot is open already: nothing changes.
    Already,
    /// Something else runs (a window the user opened, a session, a staged image, a download):
    /// nothing changes.
    Busy,
}

/// The CLI's `start ota` for `f`. The CLI's own hotspot answers [`CliStart::Already`] whatever
/// runs in it; anything else that is open or running answers [`CliStart::Busy`].
pub const fn cli_start(f: &Flow) -> CliStart {
    match f.window {
        Some(WindowNet::Hotspot(OpenedBy::Cli)) => CliStart::Already,
        Some(_) => CliStart::Busy,
        None if f.idle && !f.session => CliStart::Open,
        None => CliStart::Busy,
    }
}

/// The CLI's `stop ota`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliStop {
    /// Close the CLI's hotspot window.
    Close,
    /// Nothing the CLI may close: no window, a window the user opened, or an upload runs.
    NotActive,
}

/// The CLI's `stop ota` for `f`: only the CLI's own hotspot, and only while no session runs
/// (an upload is never cut short from the command line).
pub const fn cli_stop(f: &Flow) -> CliStop {
    match f.window {
        Some(WindowNet::Hotspot(OpenedBy::Cli)) if !f.session => CliStop::Close,
        _ => CliStop::NotActive,
    }
}

/// The UI's hotspot switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiHotspot {
    /// Open a hotspot window (a station window closes first): a new key and code.
    Open,
    /// Close the hotspot window (an upload running stops at its next write, as when the user
    /// closes the web window).
    Close,
    /// The CLI's hotspot is on (asked on): the UI takes it over. The window reopens under a new
    /// key and a new code ([`Takeover::PLAN`]), because the CLI's reply carried the old key to
    /// a client that may keep it; `stop ota` no longer closes it.
    TakeOver,
    /// Nothing to do: the UI's hotspot is already on (asked on), or no hotspot window is open
    /// (asked off).
    Unchanged,
    /// Not while the update flow is busy (it holds the network or the slot).
    Busy,
}

/// The UI's hotspot switch set to `on`, for `f`. The UI may take over the CLI's hotspot (the
/// user is at the device) and may switch a station window to the hotspot.
pub const fn ui_hotspot(on: bool, f: &Flow) -> UiHotspot {
    let hotspot = matches!(f.window, Some(WindowNet::Hotspot(_)));
    match (on, hotspot) {
        (true, true) if matches!(f.window, Some(WindowNet::Hotspot(OpenedBy::Cli))) => {
            UiHotspot::TakeOver
        }
        (true, true) | (false, false) => UiHotspot::Unchanged,
        (false, true) => UiHotspot::Close,
        (true, false) if f.idle && !f.session => UiHotspot::Open,
        (true, false) => UiHotspot::Busy,
    }
}

/// What a takeover of the CLI's hotspot does to the window's secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Takeover {
    /// Make a new WPA2 key (the old one went to the CLI client and is wiped).
    pub new_key: bool,
    /// Make a new upload code.
    pub new_code: bool,
    /// The owner of the reopened window.
    pub owner: OpenedBy,
}

impl Takeover {
    /// The one plan: the user at the device gets a window of their own, with secrets that no
    /// CLI client has seen.
    pub const PLAN: Self = Self {
        new_key: true,
        new_code: true,
        owner: OpenedBy::Ui,
    };
}

/// Whether the CLI's `start ota` may answer with the hotspot's key. `app_link` is a command from
/// the phone app's link (Bluetooth or TCP); the USB console is physical access and always
/// allowed. While the Bluetooth PIN is still the default (the one the stack runs with, or the
/// saved one), anyone in range can pair, so the app link gets no key.
pub const fn cli_start_allowed(
    app_link: bool,
    live_pin_default: bool,
    saved_pin_default: bool,
) -> bool {
    !app_link || !(live_pin_default || saved_pin_default)
}

/// Whether a fetch from the update URL may start with the window open on `window`: not while
/// it is on the hotspot, since the download needs the station and would take the WiFi off the
/// hotspot under the open window.
pub const fn fetch_allowed(window: Option<WindowNet>) -> bool {
    !matches!(window, Some(WindowNet::Hotspot(_)))
}

/// Why the web upload window closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseWhy {
    /// The user closed it on the device.
    User,
    /// The CLI's `stop ota`.
    Cli,
    /// No upload progress for the idle limit.
    Idle,
    /// The window's overall time limit.
    Limit,
    /// Too many wrong codes from the network.
    WrongCodes,
}

impl CloseWhy {
    /// Every reason, for tests that walk them all.
    pub const ALL: [Self; 5] = [
        Self::User,
        Self::Cli,
        Self::Idle,
        Self::Limit,
        Self::WrongCodes,
    ];

    /// The log's words for it.
    pub const fn text(self) -> &'static str {
        match self {
            Self::User => "closed on the device",
            Self::Cli => "closed by stop ota",
            Self::Idle => "closed: no upload progress",
            Self::Limit => "closed: time limit",
            Self::WrongCodes => "closed: too many wrong codes",
        }
    }
}

/// What closing a window must do to the WiFi.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Teardown {
    /// Stop the hotspot (drop the WiFi driver, which deauthenticates every station) and wipe
    /// its key everywhere it is kept.
    pub stop_hotspot: bool,
}

/// What closing the window open on `net` must do, for any reason (`_why` is logged by the
/// caller): a hotspot always stops and loses its key; a station window only drops its hold.
pub const fn teardown(net: Option<WindowNet>, _why: CloseWhy) -> Teardown {
    Teardown {
        stop_hotspot: matches!(net, Some(WindowNet::Hotspot(_))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLI: Option<WindowNet> = Some(WindowNet::Hotspot(OpenedBy::Cli));
    const UI: Option<WindowNet> = Some(WindowNet::Hotspot(OpenedBy::Ui));
    const STA: Option<WindowNet> = Some(WindowNet::Station);

    fn flow(window: Option<WindowNet>, idle: bool, session: bool) -> Flow {
        Flow {
            window,
            idle,
            session,
        }
    }

    /// Every combination of the facts.
    fn all_flows() -> impl Iterator<Item = Flow> {
        [None, STA, UI, CLI].into_iter().flat_map(|w| {
            [(true, false), (false, false), (false, true), (true, true)]
                .into_iter()
                .map(move |(i, s)| flow(w, i, s))
        })
    }

    #[test]
    fn the_cli_opens_only_when_nothing_runs() {
        assert_eq!(cli_start(&flow(None, true, false)), CliStart::Open);
        // A staged image, a download, a failure to acknowledge: the flow is not idle.
        assert_eq!(cli_start(&flow(None, false, false)), CliStart::Busy);
        // A session (a Bluetooth upload, say) with no window.
        assert_eq!(cli_start(&flow(None, false, true)), CliStart::Busy);
        assert_eq!(cli_start(&flow(None, true, true)), CliStart::Busy);
    }

    #[test]
    fn the_cli_never_takes_over_a_window_the_user_opened() {
        for f in all_flows().filter(|f| f.window == STA || f.window == UI) {
            assert_eq!(cli_start(&f), CliStart::Busy, "{f:?}");
            assert_eq!(cli_stop(&f), CliStop::NotActive, "{f:?}");
        }
    }

    #[test]
    fn the_cli_hotspot_is_already_active_whatever_runs_in_it() {
        for f in all_flows().filter(|f| f.window == CLI) {
            assert_eq!(cli_start(&f), CliStart::Already, "{f:?}");
        }
    }

    #[test]
    fn the_cli_closes_its_own_hotspot_but_never_during_an_upload() {
        assert_eq!(cli_stop(&flow(CLI, true, false)), CliStop::Close);
        assert_eq!(cli_stop(&flow(CLI, false, false)), CliStop::Close);
        assert_eq!(cli_stop(&flow(CLI, false, true)), CliStop::NotActive);
        assert_eq!(cli_stop(&flow(None, true, false)), CliStop::NotActive);
    }

    #[test]
    fn the_ui_switches_networks_and_takes_over() {
        assert_eq!(ui_hotspot(true, &flow(None, true, false)), UiHotspot::Open);
        assert_eq!(ui_hotspot(true, &flow(STA, true, false)), UiHotspot::Open);
        assert_eq!(ui_hotspot(true, &flow(STA, false, true)), UiHotspot::Busy);
        assert_eq!(ui_hotspot(true, &flow(None, false, false)), UiHotspot::Busy);
        assert_eq!(
            ui_hotspot(true, &flow(UI, true, false)),
            UiHotspot::Unchanged
        );
        assert_eq!(
            ui_hotspot(true, &flow(CLI, true, false)),
            UiHotspot::TakeOver
        );
        // Also during an upload: only the owner changes.
        assert_eq!(
            ui_hotspot(true, &flow(CLI, false, true)),
            UiHotspot::TakeOver
        );
        for w in [UI, CLI] {
            // The user may stop it even during an upload, as with the web window.
            assert_eq!(ui_hotspot(false, &flow(w, false, true)), UiHotspot::Close);
            assert_eq!(ui_hotspot(false, &flow(w, true, false)), UiHotspot::Close);
        }
        assert_eq!(
            ui_hotspot(false, &flow(STA, true, false)),
            UiHotspot::Unchanged
        );
        assert_eq!(
            ui_hotspot(false, &flow(None, true, false)),
            UiHotspot::Unchanged
        );
    }

    #[test]
    fn after_the_ui_takes_over_the_cli_cannot_stop_or_reopen_it() {
        for (idle, session) in [(true, false), (false, true), (false, false)] {
            let mut f = flow(CLI, idle, session);
            if idle && !session {
                assert_eq!(cli_stop(&f), CliStop::Close);
            }
            assert_eq!(ui_hotspot(true, &f), UiHotspot::TakeOver);
            // What the takeover does: the owner becomes the UI.
            f.window = UI;
            assert_eq!(cli_stop(&f), CliStop::NotActive);
            assert_eq!(cli_start(&f), CliStart::Busy);
            assert_eq!(ui_hotspot(true, &f), UiHotspot::Unchanged);
            assert_eq!(ui_hotspot(false, &f), UiHotspot::Close);
        }
    }

    #[test]
    fn a_takeover_rotates_the_key_and_the_code() {
        let t = Takeover::PLAN;
        assert!(t.new_key);
        assert!(t.new_code);
        assert_eq!(t.owner, OpenedBy::Ui);
        // After it the window is the UI's, so the CLI cannot stop or reopen it.
        let f = flow(Some(WindowNet::Hotspot(t.owner)), false, false);
        assert_eq!(cli_stop(&f), CliStop::NotActive);
        assert_eq!(cli_start(&f), CliStart::Busy);
    }

    #[test]
    fn the_app_link_gets_no_key_under_the_default_pin() {
        for live in [false, true] {
            for saved in [false, true] {
                // The console is always allowed.
                assert!(cli_start_allowed(false, live, saved), "{live} {saved}");
                assert_eq!(cli_start_allowed(true, live, saved), !live && !saved);
            }
        }
    }

    #[test]
    fn no_download_takes_the_wifi_off_an_open_hotspot() {
        assert!(!fetch_allowed(UI));
        assert!(!fetch_allowed(CLI));
        assert!(fetch_allowed(STA));
        assert!(fetch_allowed(None));
    }

    #[test]
    fn every_close_of_a_hotspot_stops_it_and_wipes_its_key() {
        for why in CloseWhy::ALL {
            for net in [UI, CLI] {
                assert!(teardown(net, why).stop_hotspot, "{why:?} {net:?}");
            }
            assert!(!teardown(STA, why).stop_hotspot, "{why:?}");
            assert!(!teardown(None, why).stop_hotspot, "{why:?}");
        }
    }

    #[test]
    fn close_reasons_are_distinct_in_the_log() {
        for (i, a) in CloseWhy::ALL.iter().enumerate() {
            for b in &CloseWhy::ALL[i + 1..] {
                assert_ne!(a.text(), b.text());
            }
        }
    }
}
