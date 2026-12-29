//! Tests of the UI around an app that the user has left: what it shows, what it asks the node for, and
//! that every word fits its place.

use std::string::String;
use std::vec::Vec;

use crate::app::app_page::{
    AppEnd, EndCause, HINT_HOLD, HINT_LEAVE, HINT_LEAVE_BALL, NOTICE, NOTICE_LEAVE, NOTICE_MS,
    held_text,
};
use crate::app::back::BackEnd;
use crate::app::back_rules::{LEAVE_MS, Place};
use crate::app::fw::FAIL_TOAST_MS;
use crate::app::{SCREEN_TIMEOUT_MS, Section, Ui};
use crate::input::{InputEvent, TouchPhase};
use crate::model::*;
use crate::screens::apps::Row;
use crate::screens::card_apps::{self, Page};
use crate::screens::overlay::TOAST_MS;
use crate::sim::*;
use crate::sim_shelf::*;
use crate::text::{Face, width};
use crate::update::{UpdateView, WifiView};

const T: u32 = 4000;
/// Input counts again after an app had the screen, and no toast is up any more.
const LATER: u32 = T + 6000;
const ENTER: u8 = 13;
const BKSP: u8 = 8;
/// The widest name an app can have.
const WIDE: &str = "WWWWWWWWWWWWWWWWWWWWWWWW";

/// Something the user does.
type Way<'a> = &'a dyn Fn(&mut Ui, &mut FakeNode);

fn track() -> AppRun {
    app_run("TRACK")
}

/// Tracker was left at [`T`], and it is [`LATER`] now.
fn left() -> (FakeNode, Ui) {
    let mut n = back_node();
    let mut ui = left_app(&mut n, T);
    ui.tick(&mut n, LATER);
    n.shelf.cmds.clear();
    (n, ui)
}

fn toast(ui: &Ui) -> Option<(String, String)> {
    let t = ui.toast.as_ref()?;
    Some((t.title.as_str().into(), t.text.as_str().into()))
}

fn says(ui: &Ui, title: &str, text: &str) {
    assert_eq!(toast(ui), Some((title.into(), text.into())));
}

/// What the UI has asked the node for since the last time, without the looks at the card.
fn asked(n: &mut FakeNode) -> Vec<AppCmd> {
    let mut all = core::mem::take(&mut n.shelf.cmds);
    all.retain(|c| !matches!(c, AppCmd::DataSize(_) | AppCmd::Rescan));
    all
}

#[test]
fn the_app_that_was_left_is_the_first_row_and_focused() {
    let (_, ui) = left();
    assert_eq!(ui.apps.row(0), Some(Row::Kept));
    assert_eq!(ui.apps.sel, 0);
    // Not a second time further down.
    let ids = (0..20).filter_map(|i| match ui.apps.row(i) {
        Some(Row::Card(c)) => Some(ui.apps.card.apps[c].id.as_str()),
        _ => None,
    });
    let ids: Vec<&str> = ids.collect();
    assert!(ids.contains(&"DICE") && !ids.contains(&"TRACK"), "{ids:?}");
}

#[test]
fn leaving_says_so_and_input_waits() {
    let mut n = back_node();
    let mut ui = left_app(&mut n, T);
    says(&ui, "Left \"Tracker\"", "Still running. Return from Apps.");
    // What the user did last was for the app.
    key(&mut ui, &mut n, b'x', T + 100);
    ui.tick(&mut n, T + 200);
    assert_eq!(asked(&mut n), []);
    ui.tick(&mut n, T + TOAST_MS);
    assert_eq!(toast(&ui), None);
}

#[test]
fn enter_click_tap_and_the_mark_bring_it_back() {
    let ways: [Way; 5] = [
        &|ui, n| key(ui, n, ENTER, LATER),
        &|ui, n| ui.input(InputEvent::Click, n, LATER),
        &|ui, n| tap(ui, n, 60, 60, LATER),
        &|ui, n| tap(ui, n, 112, 8, LATER),
        // The mark is there on every screen.
        &|ui, n| {
            ui.open_section(Section::Radio);
            tap(ui, n, 112, 8, LATER);
        },
    ];
    for (i, way) in ways.iter().enumerate() {
        let (mut n, mut ui) = left();
        way(&mut ui, &mut n);
        ui.tick(&mut n, LATER + 100);
        assert_eq!(asked(&mut n), [AppCmd::Show(track())], "{i}");
        // Nothing changes before the firmware says so.
        assert!(ui.app_kept().is_some());
        assert!(ui.app_returned(track(), LATER + 200));
        assert!(ui.app_kept().is_none());
    }
}

#[test]
fn x_and_the_box_close_it() {
    let row = crate::screens::apps::row_rect(0);
    let b = card_apps::close_rect(row);
    let (x, y) = (b.x + b.w / 2, b.y + b.h / 2);
    let ways: [Way; 2] = [&|ui, n| key(ui, n, b'x', LATER), &|ui, n| {
        tap(ui, n, x, y, LATER)
    }];
    for way in ways {
        let (mut n, mut ui) = left();
        way(&mut ui, &mut n);
        ui.tick(&mut n, LATER + 100);
        assert_eq!(asked(&mut n), [AppCmd::Close(track())]);
        ui.app_ended(track(), AppEnd::User, LATER + 200);
        says(&ui, "\"Tracker\" closed", "You closed it.");
        assert_ne!(ui.apps.row(0), Some(Row::Kept));
        // The focus stays with the app, which says nothing more: the user knows.
        assert!(matches!(ui.apps.focused(), Some(Row::Card(_))));
        assert!(ui.apps.card.ends.is_empty());
    }
}

#[test]
fn a_swipe_from_the_mark_opens_the_shade() {
    let (mut n, mut ui) = left();
    drag(&mut ui, &mut n, (112, 8), (112, 120), LATER, 200);
    ui.tick(&mut n, LATER + 300);
    assert!(ui.shade_open());
    assert_eq!(asked(&mut n), []);
}

#[test]
fn details_offer_only_what_works_while_it_runs() {
    let (mut n, mut ui) = left();
    n.shelf.save_bytes("TRACK", 4096);
    key(&mut ui, &mut n, b'd', LATER);
    ui.sync(&mut n, LATER);
    let acts = card_apps::actions(&ui.apps.card, "TRACK");
    let acts: Vec<&str> = acts.iter().map(|a| a.1).collect();
    assert_eq!(acts, ["Return to it", "Close it"]);
    key(&mut ui, &mut n, ENTER, LATER + 10);
    ui.tick(&mut n, LATER + 20);
    assert_eq!(asked(&mut n), [AppCmd::Show(track())]);
    ball(&mut ui, &mut n, 0, 1, LATER + 30);
    key(&mut ui, &mut n, ENTER, LATER + 40);
    ui.tick(&mut n, LATER + 50);
    assert_eq!(asked(&mut n), [AppCmd::Close(track())]);
    // Closed: the page offers the rest again.
    n.shelf.set_kept(None);
    ui.app_ended(track(), AppEnd::User, LATER + 60);
    ui.sync(&mut n, LATER + 70);
    let acts = card_apps::actions(&ui.apps.card, "TRACK");
    assert!(acts.iter().any(|a| a.1 == "Stop allowing"));
}

#[test]
fn the_node_refuses_to_change_the_app_that_runs() {
    let (mut n, _) = left();
    let id = app_id("TRACK");
    for cmd in [AppCmd::Open(id), AppCmd::Revoke(id), AppCmd::DeleteData(id)] {
        assert_eq!(n.app_cmd(cmd), Err(AppCmdErr::Busy), "{cmd:?}");
    }
    let other = AppRun {
        number: 8,
        ..track()
    };
    for cmd in [AppCmd::Show(other), AppCmd::Close(other)] {
        assert_eq!(n.app_cmd(cmd), Err(AppCmdErr::NotFound), "{cmd:?}");
    }
    assert_eq!(n.shelf.take_asked(), None);
}

#[test]
fn another_app_is_opened_only_after_the_question() {
    for yes in [false, true] {
        let (mut n, mut ui) = left();
        focus_app(&mut ui, &mut n, "DICE", LATER);
        key(&mut ui, &mut n, ENTER, LATER);
        ui.tick(&mut n, LATER + 10);
        assert_eq!(asked(&mut n), [], "first the question");
        if yes {
            ball(&mut ui, &mut n, 0, -1, LATER + 20);
        }
        // Cancel is lit.
        key(&mut ui, &mut n, ENTER, LATER + 30);
        ui.tick(&mut n, LATER + 40);
        let want = [AppCmd::Open(app_id("DICE"))];
        assert_eq!(asked(&mut n), want[..usize::from(yes)]);
        // The first one is still there, and is to be closed now.
        assert_eq!(n.shelf.wants_slot(), yes);
        assert!(n.shelf.started.is_empty());
        if yes {
            n.shelf.set_kept(None);
            assert_eq!(n.shelf.started.len(), 1);
        }
    }
}

#[test]
fn a_second_app_that_is_refused_leaves_the_first_alone() {
    let (mut n, mut ui) = left();
    focus_app(&mut ui, &mut n, "SNAKE", LATER);
    key(&mut ui, &mut n, ENTER, LATER);
    ball(&mut ui, &mut n, 0, -1, LATER + 20);
    key(&mut ui, &mut n, ENTER, LATER + 30);
    ui.tick(&mut n, LATER + 40);
    assert!(matches!(ui.apps.card.page, Page::Ask(_)));
    key(&mut ui, &mut n, BKSP, LATER + 100);
    ui.tick(&mut n, LATER + 110);
    assert!(!n.shelf.wants_slot());
    assert_eq!(ui.apps.row(0), Some(Row::Kept));
}

#[test]
fn opening_its_own_row_returns_also_when_the_card_has_other_code() {
    let (mut n, mut ui) = left();
    n.shelf.add("TRACK", "Other", "9", "", "-- new");
    ui.sync(&mut n, LATER);
    assert_eq!(ui.apps.row(0), Some(Row::Kept));
    assert_eq!(ui.app_kept().map(|k| k.name.as_str()), Some("Tracker"));
    key(&mut ui, &mut n, ENTER, LATER);
    ui.tick(&mut n, LATER + 10);
    assert_eq!(asked(&mut n), [AppCmd::Show(track())]);
}

#[test]
fn a_text_that_is_being_written_is_not_covered() {
    let (mut n, mut ui) = left();
    ui.open_section(Section::Chats);
    key(&mut ui, &mut n, ENTER, LATER);
    type_str(&mut ui, &mut n, "Hello", LATER);
    assert!(!ui.app_may_open());
    tap(&mut ui, &mut n, 112, 8, LATER + 3000);
    ui.tick(&mut n, LATER + 3100);
    assert_eq!(asked(&mut n), []);
    says(&ui, "App not opened", "Finish or close this first.");
}

#[test]
fn every_end_has_its_words_and_its_row() {
    let ends = [
        (AppEnd::Error("a secret"), "It had an error."),
        (AppEnd::Finished, "It ended by itself."),
        (
            AppEnd::Cause(EndCause::TooLong),
            "It took too long to answer.",
        ),
        (AppEnd::Cause(EndCause::NoMemory), "It ran out of memory."),
        (AppEnd::Cause(EndCause::WifiOn), "WiFi was turned on."),
        (
            AppEnd::Cause(EndCause::NeededScreen),
            "The screen was needed.",
        ),
    ];
    for (end, text) in ends {
        let (mut n, mut ui) = left();
        ui.app_ended(track(), end, LATER);
        says(&ui, "\"Tracker\" closed", text);
        assert!(ui.toast.as_ref().is_some_and(|t| t.error) == (end != AppEnd::Finished));
        ui.tick(&mut n, LATER + FAIL_TOAST_MS - 1);
        assert!(toast(&ui).is_some());
        ui.tick(&mut n, LATER + FAIL_TOAST_MS);
        assert_eq!(toast(&ui), None);
        // The row says it until the app is opened again.
        let with = render_full(&ui);
        ui.apps.card.ends.clear();
        assert!(render_full(&ui) != with, "{end:?}");
    }
    let (_, mut ui) = left();
    ui.app_ended(track(), AppEnd::Quiet, LATER);
    assert_eq!((toast(&ui), ui.app_kept()), (None, None));
}

#[test]
fn the_reason_goes_when_the_app_is_opened_again() {
    let (mut n, mut ui) = left();
    n.shelf.set_kept(None);
    ui.app_ended(track(), AppEnd::Error("x"), LATER);
    assert_eq!(ui.apps.card.ends.len(), 1);
    ui.tick(&mut n, LATER + 9000);
    focus_app(&mut ui, &mut n, "TRACK", LATER + 9000);
    key(&mut ui, &mut n, ENTER, LATER + 9000);
    ui.tick(&mut n, LATER + 9100);
    assert_eq!(n.shelf.started.len(), 1);
    assert!(ui.apps.card.ends.is_empty());
}

#[test]
fn another_run_ends_nothing() {
    let (_, mut ui) = left();
    let other = AppRun {
        number: 8,
        ..track()
    };
    ui.app_ended(other, AppEnd::Error("x"), LATER);
    assert!(ui.app_kept().is_some() && toast(&ui).is_none());
}

#[test]
fn an_end_on_a_dark_screen_waits_for_the_user_and_lights_nothing() {
    let (mut n, mut ui) = left();
    let dark = LATER + SCREEN_TIMEOUT_MS;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on());
    ui.app_ended(track(), AppEnd::Error("x"), dark + 1000);
    ui.tick(&mut n, dark + 600_000);
    assert!(!ui.screen_on() && toast(&ui).is_none());
    // The time of the toast starts when it can be seen.
    let lit = dark + 700_000;
    ui.input(InputEvent::Click, &mut n, lit);
    ui.tick(&mut n, lit);
    says(&ui, "\"Tracker\" closed", "It had an error.");
    ui.tick(&mut n, lit + FAIL_TOAST_MS - 1);
    assert!(toast(&ui).is_some());
}

#[test]
fn an_end_waits_for_another_toast_and_replaces_that_it_was_left() {
    let mut n = back_node();
    let mut ui = left_app(&mut n, T);
    ui.app_ended(track(), AppEnd::Error("x"), T + 100);
    ui.tick(&mut n, T + TOAST_MS);
    ui.tick(&mut n, T + TOAST_MS + 10);
    says(&ui, "\"Tracker\" closed", "It had an error.");

    // Back before the user could read that it was left: not said later.
    let mut ui = left_app(&mut n, T);
    assert!(ui.app_returned(track(), T + 100));
    assert_eq!(toast(&ui), None);
    ui.app_ended(track(), AppEnd::User, T + 200);
    says(&ui, "\"Tracker\" closed", "You closed it.");
}

#[test]
fn wifi_does_not_hide_the_app_that_runs() {
    let (mut n, mut ui) = left();
    n.update = Some(UpdateView::idle("0.9.2"));
    let ip = [192, 0, 2, 50];
    n.set_update(|v| v.wifi = WifiView::Station { ip });
    ui.sync(&mut n, LATER);
    assert_eq!(ui.apps.row(0), Some(Row::Kept));
}

// ---- the held trackball -----------------------------------------------------------------------

fn started(perms: Perms) -> (FakeNode, Ui) {
    let mut n = back_node();
    let mut ui = on_apps(&mut n, T);
    ui.app_started("Tracker", shown("TRACK", perms), T);
    (n, ui)
}

#[test]
fn the_page_about_the_held_trackball_comes_and_goes() {
    for perms in [Perms::NONE, Perms::BACKGROUND] {
        let (_, mut ui) = started(perms);
        let before = render_full(&ui);
        assert!(!ui.app_hold_shown() && !ui.app_hold_over());
        assert!(ui.app_held(true, T + LEAVE_MS));
        assert!(ui.app_hold_shown() && render_full(&ui) != before);
        assert!(ui.app_hold_over() && !ui.app_hold_over());
        assert!(render_full(&ui) == before);
        assert_eq!(ui.app_may_leave(), perms == Perms::BACKGROUND);
    }
}

#[test]
fn an_app_that_stays_is_not_said_to_be_left() {
    let page = |perms, leaves| {
        let (_, mut ui) = started(perms);
        assert!(ui.app_held(leaves, T + LEAVE_MS));
        render_full(&ui)
    };
    let stays = page(Perms::BACKGROUND, false);
    assert!(page(Perms::NONE, true) == stays && page(Perms::NONE, false) == stays);
    assert!(page(Perms::BACKGROUND, true) != stays);
}

#[test]
fn it_comes_over_the_notice_which_then_goes_on() {
    let all = Perms::BACKGROUND.with(Perms::FULLSCREEN);
    for perms in [all, Perms::FULLSCREEN] {
        let (mut n, mut ui) = started(perms);
        let notice = render_full(&ui);
        assert_eq!(ui.app_notice_deadline(), Some(T + NOTICE_MS));
        assert!(ui.app_held(true, T + LEAVE_MS));
        assert_eq!(ui.app_may_leave(), perms == all);
        // The app does not draw meanwhile, and time alone does not change that.
        ui.tick(&mut n, T + 1500);
        assert!(!ui.app_notice_over(T + 1500) && ui.app_notice_deadline().is_none());
        assert!(ui.app_hold_over() && render_full(&ui) == notice);
        // What is left of its time.
        let left = NOTICE_MS - LEAVE_MS;
        assert_eq!(ui.app_notice_deadline(), Some(T + 1500 + left));
        assert!(!ui.app_notice_over(T + 1499 + left) && ui.app_notice_over(T + 1500 + left));
    }
}

#[test]
fn it_covers_no_question_and_lights_nothing() {
    let (mut n, mut ui) = started(Perms::BACKGROUND);
    let dark = T + SCREEN_TIMEOUT_MS;
    let before = ui.app_sight();
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on() && !ui.app_held(true, dark));
    let after = ui.app_sight();
    assert!(after.dark && after.changes != before.changes);
    // A screen that goes dark takes the page with it.
    let (mut n, mut ui) = started(Perms::BACKGROUND);
    assert!(ui.app_held(true, T + LEAVE_MS) && ui.app_sight().told);
    ui.tick(&mut n, T + LEAVE_MS + SCREEN_TIMEOUT_MS);
    assert!(!ui.app_sight().told);
    // Without an app there is nothing to hold.
    let mut ui = on_apps(&mut n, T);
    assert!(!ui.app_held(true, T) && !ui.app_may_leave());
    assert_eq!(ui.app_sight().place, Place::None);
}

/// Every place where the UI can have an app: ending it leaves nothing behind.
#[test]
fn one_word_ends_an_app_wherever_it_is() {
    let all = Perms::BACKGROUND.with(Perms::FULLSCREEN);
    let places: [(&str, Way); 5] = [
        ("in front", &|_, _| {}),
        ("held", &|ui, _| assert!(ui.app_held(true, T + LEAVE_MS))),
        ("left", &|ui, _| ui.app_left(T + 10)),
        ("coming back", &|ui, _| {
            ui.app_left(T + 10);
            assert!(ui.app_returned(track(), T + 20));
        }),
        ("left again", &|ui, _| {
            ui.app_left(T + 10);
            assert!(ui.app_returned(track(), T + 20));
            ui.app_left(T + 30);
        }),
    ];
    let ends = [
        AppEnd::Quiet,
        AppEnd::User,
        AppEnd::Finished,
        AppEnd::Error("x"),
        AppEnd::Cause(EndCause::WifiOn),
    ];
    for (place, go) in places {
        for end in ends {
            let (mut n, mut ui) = started(all);
            go(&mut ui, &mut n);
            let before = ui.app_sight();
            let other = AppRun {
                number: 8,
                ..track()
            };
            ui.app_ended(other, end, T + 1000);
            assert_eq!(ui.app_sight(), before, "another run changes nothing");
            ui.app_ended(track(), end, T + 1000);
            assert_eq!(ui.app_sight().place, Place::None, "{place} {end:?}");
            assert!(ui.app_kept().is_none() && !ui.app_hold_shown());
            // It is said once, in the page or in a toast, and never that it still runs.
            let left = place.starts_with("left");
            let page = matches!(end, AppEnd::Error(_) | AppEnd::Cause(_)) && !left;
            assert_eq!(ui.app_page_open(), page, "{place} {end:?}");
            ui.tick(&mut n, T + 1100);
            let toasts = match end {
                AppEnd::Quiet => false,
                AppEnd::User => true,
                AppEnd::Finished => left,
                _ => left,
            };
            assert_eq!(toast(&ui).is_some(), toasts, "{place} {end:?}");
            assert!(toast(&ui).is_none_or(|t| t.0.ends_with("closed")));
            // Said once: a second word changes nothing.
            let shows = render_full(&ui);
            ui.app_ended(track(), AppEnd::Error("y"), T + 1100);
            assert!(render_full(&ui) == shows);
        }
    }
}

#[test]
fn an_app_that_the_node_does_not_know_any_more_leaves_the_list() {
    for (press, says_so) in [(ENTER, true), (b'x', false)] {
        let (mut n, mut ui) = left();
        // It ended, and the word about it did not come.
        n.shelf.set_kept(None);
        key(&mut ui, &mut n, press, LATER);
        ui.tick(&mut n, LATER + 100);
        assert!(ui.app_kept().is_none());
        assert_eq!(toast(&ui).is_some(), says_so);
    }
    // One that is closing does not come back.
    let (mut n, mut ui) = left();
    n.shelf.kept_closes();
    assert_eq!(n.app_cmd(AppCmd::Show(track())), Err(AppCmdErr::NotFound));
    assert_eq!(n.app_cmd(AppCmd::Close(track())), Ok(()));
    key(&mut ui, &mut n, ENTER, LATER);
    ui.tick(&mut n, LATER + 100);
    says(&ui, "App not opened", "It does not run any more.");
}

// ---- the words fit ----------------------------------------------------------------------------

#[test]
fn every_text_fits_its_place() {
    let small = |s: &str| width(&Face::Small.font(), s);
    for hint in [HINT_HOLD, HINT_LEAVE, HINT_LEAVE_BALL] {
        assert!(small(hint) <= 304, "{hint}");
    }
    // The notice wraps, and has room for two lines.
    for notice in [NOTICE, NOTICE_LEAVE] {
        let mut lines = 0;
        let mut fits = |line: core::ops::Range<usize>| {
            lines += 1;
            assert!(width(&Face::Body.font(), notice[line].trim_end()) <= 304);
        };
        crate::text::wrap(&Face::Body.font(), notice, 304, &mut fits);
        assert!(lines <= 2, "{notice}");
    }
    for c in [EndCause::NeededScreen, EndCause::Pairing] {
        assert!(width(&Face::Body.font(), c.text()) <= 304, "{c:?}");
    }
    assert!(small("Enter return   X close   D details   Bksp home") <= 304);
    for off in [false, true] {
        assert!(small(card_apps::kept_blurb(off)) <= 240);
    }
    // In place of "Allowed", beside the "i" box.
    let ends = [
        AppEnd::Error("x"),
        AppEnd::Finished,
        AppEnd::Cause(EndCause::TooLong),
        AppEnd::Cause(EndCause::NoMemory),
        AppEnd::Cause(EndCause::WifiOn),
        AppEnd::Cause(EndCause::NeededScreen),
        AppEnd::Cause(EndCause::Pairing),
    ];
    for e in ends {
        let trace = BackEnd::from(e).trace().expect("words");
        assert!(small(&trace) <= 244, "{trace}");
        assert!(trace.ends_with('.'), "not cut: {trace}");
    }
    for (name, leaves) in [("Tracker", true), (WIDE, true), (WIDE, false)] {
        let (head, lines) = held_text(name, leaves);
        assert!(width(&Face::BodyBold.font(), head) <= 272);
        for l in lines {
            assert!(width(&Face::Body.font(), &l) <= 272, "{l}");
        }
    }
}

#[test]
fn a_wide_name_breaks_nothing() {
    let mut n = back_node();
    n.shelf.add("TRACK", WIDE, "1.0", "background", "-- t");
    n.shelf.allow("TRACK");
    let mut ui = on_apps(&mut n, T);
    ui.app_started(WIDE, shown("TRACK", Perms::ALL), T);
    let _ = render_full(&ui);
    ui.app_held(true, T + 3000);
    let _ = render_full(&ui);
    n.shelf.set_kept(Some(track()));
    ui.app_left(T + 4000);
    ui.sync(&mut n, T + 4000);
    ui.seen_after_app(T + 4000);
    let _ = render_full(&ui);
    let t = T + 12_000;
    focus_app(&mut ui, &mut n, "DICE", t);
    key(&mut ui, &mut n, ENTER, t);
    let _ = render_full(&ui);
    assert_eq!(asked(&mut n), []);
}

/// A finger that was on the app's box when it was left does nothing on the UI.
#[test]
fn a_finger_from_the_app_does_nothing_on_the_ui() {
    let mut n = back_node();
    let mut ui = left_app(&mut n, T);
    touch(&mut ui, &mut n, 270, 60, TouchPhase::Down, T + 10);
    touch(&mut ui, &mut n, 270, 60, TouchPhase::Up, T + 2000);
    ui.tick(&mut n, T + 2100);
    assert_eq!(asked(&mut n), []);
}
