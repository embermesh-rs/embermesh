//! Tests of the apps of the card in the Apps section: the list, the approval pages and their quiet
//! rule, Details, Allowed apps, and what the UI asks of the node.

use std::string::String;
use std::vec::Vec;

use crate::app::SCREEN_TIMEOUT_MS;
use crate::app::Ui;
use crate::app::app_page::{AppEnd, EndCause};
use crate::input::{InputEvent, Key};
use crate::model::*;
use crate::model::{AppId, Broken, Perms};
use crate::screens::approve::{AskPage, BTN_Y, LIT_MS, QUIET_MS};
use crate::screens::card_apps::{self, Page};
use crate::sim::*;
use crate::sim_fw::*;
use crate::sim_shelf::*;
use crate::update::WifiView;

const ENTER: u8 = 13;
/// Backspace: back, and cancel.
const ESC: u8 = 8;
const T0: u32 = 2000;
/// Where the right button (Next, Allow, Keep) is.
const RIGHT: (u16, u16) = (240, BTN_Y + 14);

fn id(s: &str) -> AppId {
    app_id(s)
}

fn cmds(n: &FakeNode) -> Vec<AppCmd> {
    n.shelf.cmds.clone()
}

fn count(n: &FakeNode, f: impl Fn(&AppCmd) -> bool) -> usize {
    n.shelf.cmds.iter().filter(|c| f(c)).count()
}

fn ask_page(ui: &Ui) -> Option<AskPage> {
    match &ui.apps.card.page {
        Page::Ask(a) => Some(a.page),
        _ => None,
    }
}

fn ask_sel(ui: &Ui) -> usize {
    match &ui.apps.card.page {
        Page::Ask(a) => a.sel,
        _ => panic!("no approval page"),
    }
}

fn toast_text(ui: &Ui) -> String {
    ui.toast
        .as_ref()
        .map(|t| std::format!("{} {}", t.title, t.text))
        .unwrap_or_default()
}

/// Opens `app` on the list and goes to the page after the facts. Returns the UI and the time the
/// page was lit.
fn to_second(n: &mut FakeNode, app: &str) -> (Ui, u32) {
    let mut ui = on_apps(n, T0);
    focus_app(&mut ui, n, app, T0 + 100);
    key(&mut ui, n, ENTER, T0 + 200);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts), "facts first");
    // The facts are not gated: no waiting. "More" first, while there is more to read.
    ball(&mut ui, n, 1, 0, T0 + 210);
    for _ in 0..4 {
        if ask_page(&ui) == Some(AskPage::Facts) {
            key(&mut ui, n, ENTER, T0 + 220);
        }
    }
    (ui, T0 + 220)
}

/// The Allow button lit, on the last page, quiet for long enough.
fn ready_on_allow(n: &mut FakeNode) -> (Ui, u32) {
    let (mut ui, lit) = to_second(n, "SNAKE");
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
    let t = lit + LIT_MS + QUIET_MS;
    ball(&mut ui, n, 1, 0, t);
    assert_eq!(ask_sel(&ui), 1, "Allow lit");
    (ui, t)
}

fn started(n: &FakeNode) -> usize {
    n.shelf.started.len()
}

// ---- the list ----

#[test]
fn rows_show_every_state() {
    let mut n = sample_node();
    n.shelf.add_broken("BAD", Broken::NoMain);
    n.shelf
        .add("SNAKE", "Snake", "1.3", "fullscreen", "-- changed");
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.4", "fullscreen", "-- changed again");
    let ui = on_apps(&mut n, T0);
    let apps = &ui.apps.card.apps;
    let state = |k: &str| apps.iter().find(|a| a.id.as_str() == k).map(|a| a.state);
    assert_eq!(state("DICE"), Some(CardAppState::Allowed));
    assert_eq!(state("CHAT"), Some(CardAppState::New));
    assert_eq!(state("SNAKE"), Some(CardAppState::Changed));
    assert_eq!(state("BAD"), Some(CardAppState::Broken(Broken::NoMain)));
    let names: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(
        names,
        ["BAD", "CHAT", "DICE", "SNAKE"],
        "sorted by name, then id"
    );
    render_full(&ui);
}

#[test]
fn every_broken_reason_is_explained() {
    for b in [
        Broken::NoCfg,
        Broken::BadCfg,
        Broken::NoMain,
        Broken::IdMismatch,
        Broken::DuplicateFile,
        Broken::TooManyFiles,
        Broken::TooBigCode,
        Broken::TooBigMemory,
        Broken::CodeOverMemory,
        Broken::NeedsNewer,
    ] {
        assert!(!card_apps::broken_blurb(b).is_empty(), "{b:?}");
        assert!(card_apps::explain(b).len() > 20, "{b:?}");
    }
    assert!(card_apps::explain(Broken::TooManyFiles).starts_with("Too many files."));
    assert!(
        card_apps::explain(Broken::CodeOverMemory)
            .starts_with("Its code does not fit the memory it asks for.")
    );
}

#[test]
fn enter_on_a_broken_app_explains_and_opens_nothing() {
    let mut n = sample_node();
    n.shelf.add_broken("BAD", Broken::TooManyFiles);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "BAD", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    let (d, sel) = ui.card_dialog().expect("a sheet");
    assert!(d.body().contains("Too many files"));
    assert_eq!(sel, d.default_sel());
    assert_eq!(count(&n, |c| matches!(c, AppCmd::Open(_))), 0);
    key(&mut ui, &mut n, ENTER, T0 + 20);
    assert!(ui.card_dialog().is_none(), "Close closes");
}

#[test]
fn thirty_two_broken_apps_scroll_and_each_explains() {
    let mut n = sample_node();
    for i in 0..40 {
        n.shelf.add_broken(&std::format!("B{i:02}"), Broken::BadCfg);
    }
    let mut ui = on_apps(&mut n, T0);
    assert_eq!(ui.apps.card.apps.len(), 32, "at most 32");
    assert_eq!(ui.apps.card.state, Some(CardState::Ready { more: true }));
    let mut seen = Vec::new();
    for _ in 0..80 {
        if let Some(crate::screens::apps::RowKey::Card(k)) = ui.apps.key(ui.apps.sel)
            && !seen.contains(&k)
        {
            {
                key(&mut ui, &mut n, ENTER, T0);
                assert!(ui.card_dialog().is_some(), "{k} explains");
                key(&mut ui, &mut n, ESC, T0);
                assert!(ui.card_dialog().is_none());
                seen.push(k);
            }
        }
        ball(&mut ui, &mut n, 0, 1, T0);
        render_full(&ui);
    }
    assert_eq!(seen.len(), 32, "every one was reached");
}

#[test]
fn status_rows_for_each_card_state() {
    for (s, text) in [
        (CardState::Reading, "Reading the card"),
        (CardState::NoCard, "No card"),
        (CardState::Unreadable, "Can't read the card"),
    ] {
        let mut n = sample_node();
        n.shelf.set_state(s);
        let ui = on_apps(&mut n, T0);
        let t = ui
            .apps
            .rows
            .iter()
            .find_map(|r| match r {
                crate::screens::apps::Row::Status(s) => Some(s.title()),
                _ => None,
            })
            .expect("a status row");
        assert!(t.starts_with(text), "{t}");
    }
    let mut n = sample_node();
    n.shelf.folders.clear();
    let ui = on_apps(&mut n, T0);
    assert!(ui.apps.card.apps.is_empty());
    assert!(ui.apps.rows.iter().any(|r| matches!(
        r,
        crate::screens::apps::Row::Status(card_apps::Status::Empty)
    )));
}

#[test]
fn focus_stays_on_its_app_when_the_list_changes() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "DICE", T0);
    let focused = |ui: &Ui| ui.apps.key(ui.apps.sel);
    let before = focused(&ui);
    // Apps appear above and below.
    n.shelf.add("ALPHA", "Alpha", "1", "", "");
    n.shelf.add("ZULU", "Zulu", "1", "", "");
    ui.sync(&mut n, T0 + 50);
    assert_eq!(focused(&ui), before);
    // One above goes away.
    n.shelf.remove("ALPHA");
    ui.sync(&mut n, T0 + 60);
    assert_eq!(focused(&ui), before);
    // The focused one goes away: the focus lands on a row that exists.
    n.shelf.remove("DICE");
    ui.sync(&mut n, T0 + 70);
    assert!(focused(&ui).is_some());
    // The card is read again.
    n.shelf.set_state(CardState::Reading);
    ui.sync(&mut n, T0 + 80);
    assert!(focused(&ui).is_some());
    render_full(&ui);
}

#[test]
fn long_names_are_cut_and_render() {
    let mut n = sample_node();
    n.shelf.add(
        "LONG",
        "WWWWWWWWWWWWWWWWWWWWWWWW",
        "1.2.3.4.5.6",
        "fullscreen",
        "",
    );
    n.shelf.add_broken("LONG2", Broken::BadCfg);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "LONG", T0);
    render_full(&ui);
    key(&mut ui, &mut n, b'd', T0 + 10);
    render_full(&ui);
    key(&mut ui, &mut n, ESC, T0 + 20);
    key(&mut ui, &mut n, ENTER, T0 + 30);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    render_full(&ui);
}

// ---- WiFi ----

#[test]
fn wifi_on_stops_opening_but_not_the_reasons() {
    let mut n = sample_node();
    n.shelf.add_broken("BAD", Broken::NoMain);
    n.update = Some(crate::update::UpdateView::idle("0.9.2"));
    n.set_update(|v| v.wifi = WifiView::Joining);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    let (d, _) = ui.card_dialog().expect("WiFi sheet");
    assert!(d.title().contains("WiFi"));
    assert_eq!(count(&n, |c| matches!(c, AppCmd::Open(_))), 0);
    key(&mut ui, &mut n, ESC, T0 + 20);
    focus_app(&mut ui, &mut n, "BAD", T0 + 30);
    key(&mut ui, &mut n, ENTER, T0 + 40);
    let (d, _) = ui.card_dialog().expect("the reason");
    assert!(
        d.body().contains("MAIN.LUA") || d.body().contains("main"),
        "{}",
        d.body()
    );
}

#[test]
fn wifi_turning_on_during_the_question_is_met_by_the_node_at_allow() {
    let mut n = sample_node();
    n.update = Some(crate::update::UpdateView::idle("0.9.2"));
    let (mut ui, t) = ready_on_allow(&mut n);
    n.set_update(|v| v.wifi = WifiView::Station { ip: [10, 0, 0, 2] });
    // The node, which owns the memory, says no when Allow is pressed.
    n.shelf.forced = Some(Opening::Failed(OpenFail::WifiOn));
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    ui.sync(&mut n, t + QUIET_MS + 10);
    let (d, _) = ui.card_dialog().expect("the WiFi sheet");
    assert!(d.title().contains("WiFi"));
    assert_eq!(ask_page(&ui), None);
    assert!(n.shelf.cmds.contains(&AppCmd::Allow { delete_data: false }));
}

// ---- failures to open ----

fn failing(f: OpenFail) -> (FakeNode, Ui) {
    let mut n = sample_node();
    n.shelf.forced = Some(Opening::Failed(f));
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    (n, ui)
}

#[test]
fn failures_with_a_page_say_why_and_cancel_when_it_closes() {
    for f in [
        OpenFail::Broken(Broken::NoMain),
        OpenFail::CardStopped,
        OpenFail::Busy,
        OpenFail::NoMemory,
    ] {
        let (mut n, mut ui) = failing(f);
        assert!(ui.app_page_open(), "{f:?}");
        let (_, text) = ui.app_page_text().unwrap();
        assert_eq!(text, card_apps::fail_text(f));
        key(&mut ui, &mut n, ENTER, T0 + 1000);
        assert!(!ui.app_page_open(), "{f:?} closes");
        n.shelf.forced = None;
        ui.sync(&mut n, T0 + 1100);
        assert!(count(&n, |c| matches!(c, AppCmd::Cancel)) >= 1, "{f:?}");
    }
}

#[test]
fn full_list_and_not_saved_have_their_own_answers() {
    let (mut n, mut ui) = failing(OpenFail::ListFull);
    let (d, _) = ui.card_dialog().expect("sheet");
    assert!(d.title().contains("full"));
    assert!(d.buttons().len() == 2, "open the list, or close");
    // Closing is the lit button.
    key(&mut ui, &mut n, ENTER, T0 + 50);
    assert!(ui.card_dialog().is_none());
    assert!(count(&n, |c| matches!(c, AppCmd::Cancel)) >= 1);

    let (mut n, mut ui) = failing(OpenFail::NotSaved);
    assert!(toast_text(&ui).contains("save"), "{}", toast_text(&ui));
    ui.sync(&mut n, T0 + 50);
    assert!(count(&n, |c| matches!(c, AppCmd::Cancel)) >= 1);
}

#[test]
fn the_node_refusing_is_said_not_hidden() {
    let mut n = sample_node();
    n.shelf.busy = true;
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    assert!(ui.toast_open() || ui.app_page_open());
    assert_eq!(ask_page(&ui), None);
}

// ---- yielding ----

#[test]
fn a_firmware_decision_cancels_the_question() {
    let mut n = sample_node();
    n.update = Some(crate::update::UpdateView::idle("0.9.2"));
    let (mut ui, _) = to_second(&mut n, "SNAKE");
    n.set_update(|v| v.state = crate::update::UpdateState::AwaitDecision(signed_image()));
    ui.sync(&mut n, T0 + 500);
    ui.sync(&mut n, T0 + 510);
    assert_eq!(ask_page(&ui), None);
    assert!(count(&n, |c| matches!(c, AppCmd::Cancel)) >= 1);
    assert_eq!(started(&n), 0);
}

#[test]
fn back_leaves_the_checking_page_unless_the_choice_is_being_saved() {
    let left = InputEvent::Ball { dx: -1, dy: 0 };
    for back in [InputEvent::Key(Key::Backspace), left] {
        let mut n = sample_node();
        n.shelf.forced = Some(Opening::Reading);
        let mut ui = on_apps(&mut n, T0);
        focus_app(&mut ui, &mut n, "SNAKE", T0);
        key(&mut ui, &mut n, ENTER, T0 + 10);
        assert!(matches!(
            ui.apps.card.page,
            Page::Checking { saving: false, .. }
        ));
        // Nothing else leaves it.
        key(&mut ui, &mut n, ENTER, T0 + 20);
        assert!(ui.card_page_active());
        ui.input(back, &mut n, T0 + 30);
        assert!(!ui.card_page_active());
        assert_eq!(count(&n, |c| matches!(c, AppCmd::Cancel)), 1);
        n.shelf.forced = None;
        ui.sync(&mut n, T0 + 40);
        assert!(!ui.card_page_active() && !ui.toast_open());
        assert_eq!(started(&n), 0);

        let mut n = sample_node();
        let (mut ui, t) = ready_on_allow(&mut n);
        n.shelf.forced = Some(Opening::Saving);
        key(&mut ui, &mut n, ENTER, t + QUIET_MS);
        ui.input(back, &mut n, t + QUIET_MS + 10);
        assert!(matches!(
            ui.apps.card.page,
            Page::Checking { saving: true, .. }
        ));
        assert_eq!(count(&n, |c| matches!(c, AppCmd::Cancel)), 0);
    }
}

#[test]
fn what_did_not_get_to_the_card_is_said() {
    for (r, title) in [
        (AppResult::ChangesLost, crate::app::cards::CHANGES_LOST),
        (AppResult::BackupFailed, "Backup failed"),
        (AppResult::NoSample, "No sample"),
        (AppResult::SampleFailed, "No sample"),
    ] {
        let mut n = sample_node();
        let mut ui = on_apps(&mut n, T0);
        n.shelf.results.push_back(r);
        ui.sync(&mut n, T0 + 10);
        assert!(toast_text(&ui).contains(title), "{}", toast_text(&ui));
        let font = crate::text::Face::BodyBold.font();
        assert!(crate::text::width(&font, title) <= 200, "it is cut off");
    }
}

#[test]
fn leaving_the_section_cancels() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    key(&mut ui, &mut n, ESC, T0 + 20);
    assert_eq!(ask_page(&ui), None);
    assert!(count(&n, |c| matches!(c, AppCmd::Cancel)) >= 1);
    assert_eq!(started(&n), 0);
}

// ---- the approval ----

#[test]
fn cancel_is_lit_first_and_enter_on_it_allows_nothing() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    assert_eq!(ask_sel(&ui), 0);
    key(&mut ui, &mut n, ENTER, T0 + 20);
    assert_eq!(ask_page(&ui), None);
    assert_eq!(started(&n), 0);
    assert!(n.shelf.approvals.iter().all(|a| a.id != id("SNAKE")));
}

#[test]
fn two_pages_and_allow_starts_with_the_right_permissions() {
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "CHAT");
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
    assert_eq!(ask_sel(&ui), 0, "Cancel is lit on the last page");
    let t = lit + LIT_MS + QUIET_MS;
    ball(&mut ui, &mut n, 1, 0, t);
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    ui.sync(&mut n, t + QUIET_MS + 10);
    assert_eq!(started(&n), 1);
    let (app, perms) = n.shelf.started[0];
    assert_eq!(app, id("CHAT"));
    assert!(perms.has(Perms::CONTACTS) && perms.has(Perms::MSG_READ));
    assert!(n.shelf.approvals.iter().any(|a| a.id == id("CHAT")));
    assert_eq!(ask_page(&ui), None);
}

#[test]
fn the_two_clocks_are_exact() {
    // The page lit at L; nothing counts before L + 1500, nor within 700 ms of an earlier input.
    for (offset, counts) in [(LIT_MS - 1, false), (LIT_MS, true), (LIT_MS + 1, true)] {
        let mut n = sample_node();
        let (mut ui, lit) = to_second(&mut n, "SNAKE");
        ball(&mut ui, &mut n, 1, 0, lit + offset);
        assert_eq!(ask_sel(&ui) == 1, counts, "at {offset}");
    }
    // 700 ms after an input that did not count.
    for (gap, counts) in [(QUIET_MS - 1, false), (QUIET_MS, true)] {
        let mut n = sample_node();
        let (mut ui, lit) = to_second(&mut n, "SNAKE");
        let first = lit + 1000;
        ball(&mut ui, &mut n, 1, 0, first);
        assert_eq!(ask_sel(&ui), 0, "early input is ignored");
        ball(&mut ui, &mut n, 1, 0, first + gap);
        // Before 1500 it can never count.
        assert_eq!(
            ask_sel(&ui) == 1,
            counts && first + gap >= lit + LIT_MS,
            "gap {gap}"
        );
    }
    // Quiet is measured from the last input of any kind, counted or not.
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    let t = lit + LIT_MS;
    ball(&mut ui, &mut n, 1, 0, t);
    assert_eq!(ask_sel(&ui), 1);
    ball(&mut ui, &mut n, -1, 0, t + QUIET_MS - 1);
    assert_eq!(ask_sel(&ui), 1, "too soon after the last");
    ball(&mut ui, &mut n, -1, 0, t + 2 * QUIET_MS - 2);
    assert_eq!(
        ask_sel(&ui),
        1,
        "the ignored input restarted the quiet time"
    );
    ball(&mut ui, &mut n, -1, 0, t + 3 * QUIET_MS - 2);
    assert_eq!(ask_sel(&ui), 0);
}

#[test]
fn held_and_repeated_enter_never_allows() {
    let mut n = sample_node();
    let (mut ui, t) = ready_on_allow(&mut n);
    // A key held: repeats every 100 ms for a long time, or every 699 ms. Quiet never lasts.
    let mut now = t + 1;
    for _ in 0..60 {
        key(&mut ui, &mut n, ENTER, now);
        now += 100;
    }
    for _ in 0..20 {
        key(&mut ui, &mut n, ENTER, now);
        now += QUIET_MS - 1;
    }
    assert_eq!(started(&n), 0);
    assert!(ask_page(&ui).is_some());
    assert_eq!(count(&n, |c| matches!(c, AppCmd::Allow { .. })), 0);
    // After a quiet time, one press counts.
    now += 1;
    key(&mut ui, &mut n, ENTER, now);
    ui.sync(&mut n, now + 10);
    assert_eq!(started(&n), 1);
}

#[test]
fn a_touch_counts_by_when_it_began() {
    // Early: down and up both before the page is ready.
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, lit + 300);
    assert_eq!(started(&n), 0);
    assert_eq!(count(&n, |c| matches!(c, AppCmd::Allow { .. })), 0);

    // Down early, up after it is ready: nothing.
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    tap_for(&mut ui, &mut n, RIGHT.0, RIGHT.1, lit + LIT_MS - 50, 120);
    ui.sync(&mut n, lit + LIT_MS + 200);
    assert_eq!(started(&n), 0);

    // A tap after a quiet time presses the button under it.
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    let t = lit + LIT_MS + QUIET_MS;
    tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t);
    ui.sync(&mut n, t + 200);
    assert_eq!(started(&n), 1);

    // Down just after another input: nothing.
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    let t = lit + LIT_MS + QUIET_MS;
    ball(&mut ui, &mut n, 0, 1, t - 100);
    tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t);
    ui.sync(&mut n, t + 200);
    assert_eq!(started(&n), 0);
}

#[test]
fn a_dark_screen_starts_the_wait_again() {
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    let ready = lit + LIT_MS + QUIET_MS;
    ui.tick(&mut n, ready);
    // The screen turns off by itself, and the first input only wakes it.
    let dark = ready + SCREEN_TIMEOUT_MS + 1000;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_lit());
    key(&mut ui, &mut n, ENTER, dark + 10);
    assert!(ui.screen_lit());
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
    // Just woke: input does not count yet.
    ball(&mut ui, &mut n, 1, 0, dark + 200);
    assert_eq!(ask_sel(&ui), 0);
    // After the wake plus the waits it does.
    ball(&mut ui, &mut n, 1, 0, dark + 200 + LIT_MS);
    assert_eq!(ask_sel(&ui), 1);
}

#[test]
fn the_facts_page_is_not_gated() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    ball(&mut ui, &mut n, 1, 0, T0 + 11);
    assert_eq!(ask_sel(&ui), 1);
    key(&mut ui, &mut n, ENTER, T0 + 12);
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
}

/// The text of the lines of the approval page that are in view, whole.
fn in_view(ui: &Ui) -> Vec<String> {
    let Page::Ask(a) = &ui.apps.card.page else {
        panic!("no approval page")
    };
    a.lines
        .iter()
        .filter(|l| l.y >= a.top && l.y + l.h <= a.top + a.text_h())
        .map(|l| l.text.clone())
        .collect()
}

fn right_label(ui: &Ui) -> &'static str {
    match &ui.apps.card.page {
        Page::Ask(a) => a.labels()[1],
        _ => panic!("no approval page"),
    }
}

/// The permission lines as they are laid out: the first words of each.
fn perm_order(ui: &Ui) -> Vec<String> {
    let text = lines_of(ui);
    let words = ["Read your", "Offer to", "Use the", "See your", "See the"];
    let mut at: Vec<(usize, String)> = words
        .iter()
        .filter_map(|w| {
            let i = text.find(w)?;
            let new = text[..i].ends_with("NEW: ");
            Some((i, std::format!("{}{w}", if new { "NEW: " } else { "" })))
        })
        .collect();
    at.sort();
    at.into_iter().map(|(_, w)| w).collect()
}

const FIVE: &str = "fullscreen,contacts,channels,messages.read,messages.send";

/// Opens the approval page of an app that asks for `perms`; it was allowed with `before`.
fn asked(name: &str, before: Option<&str>, perms: &str) -> (FakeNode, Ui) {
    let mut n = sample_node();
    if let Some(p) = before {
        n.shelf.add("ZLOG", name, "1.0", p, "-- a");
        n.shelf.allow("ZLOG");
        n.shelf.save_bytes("ZLOG", 2000);
    }
    n.shelf.add("ZLOG", name, "1.0", perms, "-- b");
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "ZLOG", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    (n, ui)
}

#[test]
fn messages_come_first_then_what_is_new() {
    let (_, ui) = asked("Log", None, FIVE);
    assert_eq!(
        perm_order(&ui),
        ["Read your", "Offer to", "Use the", "See your", "See the"]
    );
    let (_, ui) = asked("Log", Some("fullscreen,messages.send"), FIVE);
    assert_eq!(
        perm_order(&ui),
        [
            "NEW: Read your",
            "Offer to",
            "NEW: See your",
            "NEW: See the",
            "Use the"
        ]
    );
}

#[test]
fn next_comes_only_after_every_permission_was_in_view() {
    let wide = "WWWWWWWWWWWWWWWWWWWWWWWW";
    for (name, before, perms) in [
        ("Log", None, FIVE),
        (wide, None, FIVE),
        ("Log", Some("fullscreen,contacts,channels"), FIVE),
        (wide, Some("channels"), FIVE),
        ("Log", Some(FIVE), FIVE),
    ] {
        for touch in [false, true] {
            let (mut n, mut ui) = asked(name, before, perms);
            let all: Vec<String> = match &ui.apps.card.page {
                Page::Ask(a) => a.lines.iter().map(|l| l.text.clone()).collect(),
                _ => unreachable!(),
            };
            // Up to the last line about the permissions.
            let end = all
                .iter()
                .position(|l| l.starts_with(card_apps::READ_AND_SEND))
                .expect("the warning");
            assert_eq!(right_label(&ui), "More", "{name} {before:?}");
            assert_eq!(ask_sel(&ui), 0, "Cancel is lit");
            ball(&mut ui, &mut n, 1, 0, T0 + 1000);
            let mut seen = in_view(&ui);
            // Reading is in view at once, unless a very wide name takes the room.
            let reads = seen.iter().any(|l| l.contains("Read your messages"));
            assert!(reads || name == wide, "{before:?}: {seen:?}");
            let mut t = T0 + 2000;
            while right_label(&ui) == "More" {
                assert!(t < T0 + 20_000, "it ends");
                if touch {
                    tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t);
                } else {
                    key(&mut ui, &mut n, ENTER, t);
                }
                assert_eq!(ask_page(&ui), Some(AskPage::Facts), "More only scrolls");
                seen.extend(in_view(&ui));
                t += 1000;
            }
            for l in &all[..=end] {
                assert!(seen.contains(l), "never in view: {l}");
            }
            // Scrolling back up hides a line again.
            for _ in 0..20 {
                ball(&mut ui, &mut n, 0, -1, t);
            }
            assert_eq!(right_label(&ui), "More");
            for _ in 0..20 {
                ball(&mut ui, &mut n, 0, 1, t);
            }
            assert_eq!(right_label(&ui), "Next");
            key(&mut ui, &mut n, ENTER, t);
            assert_ne!(ask_page(&ui), Some(AskPage::Facts));
            assert_eq!(started(&n), 0);
        }
    }
    // Everything is in view: Next at once.
    let (_, ui) = asked("Log", None, "messages.read,messages.send");
    assert_eq!(right_label(&ui), "Next");
}

#[test]
fn back_goes_to_the_page_before_when_it_counts() {
    let mut n = sample_node();
    let (mut ui, lit) = to_second(&mut n, "SNAKE");
    key(&mut ui, &mut n, ESC, lit + 100);
    assert_eq!(ask_page(&ui), Some(AskPage::Warn), "too early");
    key(&mut ui, &mut n, ESC, lit + 100 + LIT_MS + QUIET_MS);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    assert_eq!(started(&n), 0);
}

#[test]
fn a_changed_app_says_what_changed() {
    let mut n = sample_node();
    n.shelf
        .add("SNAKE", "Snake", "1.1", "fullscreen", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen,contacts", "-- second");
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    let Page::Ask(a) = &ui.apps.card.page else {
        panic!("no page")
    };
    assert_eq!(a.page, AskPage::Facts);
    let text: String = a
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("|");
    assert!(text.contains("Changed since you allowed it."), "{text}");
    assert!(text.contains("1.1"), "{text}");
    assert!(text.contains("NEW:"), "{text}");
    assert!(!a.has_question(), "a changed app never asks about old data");
}

#[test]
fn same_version_and_same_permissions_are_said() {
    let mut n = sample_node();
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen", "-- second");
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    let Page::Ask(a) = &ui.apps.card.page else {
        panic!("no page")
    };
    let text: String = a
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("|");
    assert!(
        text.contains("Same version number, different files."),
        "{text}"
    );
    assert!(text.contains("Permissions are the same."), "{text}");
}

#[test]
fn older_saved_data_is_asked_about_and_delete_is_the_default() {
    for (press_keep, want) in [(false, true), (true, false)] {
        let mut n = sample_node();
        n.shelf.save_bytes("SNAKE", 4096);
        let mut ui = on_apps(&mut n, T0);
        focus_app(&mut ui, &mut n, "SNAKE", T0);
        key(&mut ui, &mut n, ENTER, T0 + 10);
        ball(&mut ui, &mut n, 1, 0, T0 + 20);
        key(&mut ui, &mut n, ENTER, T0 + 30);
        assert_eq!(ask_page(&ui), Some(AskPage::Question));
        assert_eq!(ask_sel(&ui), 0, "Delete is lit");
        let mut t = T0 + 30 + LIT_MS + QUIET_MS;
        if press_keep {
            ball(&mut ui, &mut n, 1, 0, t);
            t += QUIET_MS;
        }
        key(&mut ui, &mut n, ENTER, t);
        assert_eq!(ask_page(&ui), Some(AskPage::Warn));
        // The last page shows the choice and still needs its own wait.
        let t = t + LIT_MS + QUIET_MS;
        ball(&mut ui, &mut n, 1, 0, t);
        key(&mut ui, &mut n, ENTER, t + QUIET_MS);
        ui.sync(&mut n, t + QUIET_MS + 10);
        assert!(
            n.shelf.cmds.contains(&AppCmd::Allow { delete_data: want }),
            "{:?}",
            cmds(&n)
        );
        assert_eq!(started(&n), 1);
    }
}

#[test]
fn the_question_is_gated_too() {
    let mut n = sample_node();
    n.shelf.save_bytes("SNAKE", 4096);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    ball(&mut ui, &mut n, 1, 0, T0 + 20);
    key(&mut ui, &mut n, ENTER, T0 + 30);
    key(&mut ui, &mut n, ENTER, T0 + 31);
    assert_eq!(ask_page(&ui), Some(AskPage::Question), "too early");
}

#[test]
fn saving_failure_and_full_list_after_the_choice() {
    let mut n = sample_node();
    n.shelf.fail_save = true;
    let (mut ui, t) = ready_on_allow(&mut n);
    n.shelf.forced = None;
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    n.shelf.forced = Some(Opening::Failed(OpenFail::NotSaved));
    ui.sync(&mut n, t + QUIET_MS + 10);
    assert!(ask_page(&ui).is_none());
    assert!(toast_text(&ui).contains("save"), "{}", toast_text(&ui));
}

// ---- Details, Allowed apps ----

#[test]
fn stop_allowing_asks_first_and_cancel_is_lit() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "DICE", T0);
    key(&mut ui, &mut n, b'd', T0 + 10);
    ball(&mut ui, &mut n, 0, 1, T0 + 20);
    key(&mut ui, &mut n, ENTER, T0 + 30);
    let (d, sel) = ui.card_dialog().expect("confirmation");
    assert!(d.title().starts_with("Stop allowing"));
    assert_eq!(sel, d.default_sel());
    // Enter on the default does nothing.
    key(&mut ui, &mut n, ENTER, T0 + 40);
    assert!(ui.card_dialog().is_none());
    assert_eq!(count(&n, |c| matches!(c, AppCmd::Revoke(_))), 0);
    // Choosing it does.
    key(&mut ui, &mut n, ENTER, T0 + 50);
    ball(&mut ui, &mut n, 0, -1, T0 + 60);
    key(&mut ui, &mut n, ENTER, T0 + 70);
    ui.sync(&mut n, T0 + 80);
    assert_eq!(count(&n, |c| matches!(c, AppCmd::Revoke(_))), 1);
    assert!(
        toast_text(&ui).contains("No longer allowed"),
        "{}",
        toast_text(&ui)
    );
}

#[test]
fn a_revoke_that_did_not_reach_the_card_says_so() {
    let mut n = sample_node();
    n.shelf.fail_save = true;
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "DICE", T0);
    key(&mut ui, &mut n, b'd', T0 + 10);
    ball(&mut ui, &mut n, 0, 1, T0 + 20);
    key(&mut ui, &mut n, ENTER, T0 + 30);
    ball(&mut ui, &mut n, 0, -1, T0 + 40);
    key(&mut ui, &mut n, ENTER, T0 + 50);
    ui.sync(&mut n, T0 + 60);
    let t = toast_text(&ui);
    assert!(t.contains("Could not save"), "{t}");
    assert!(!t.contains("No longer allowed"));
}

#[test]
fn delete_saved_data_asks_and_reports() {
    for (fail, want) in [(false, "Saved data deleted"), (true, "Could not delete")] {
        let mut n = sample_node();
        n.shelf.save_bytes("DICE", 2048);
        n.shelf.fail_delete = fail;
        let mut ui = on_apps(&mut n, T0);
        focus_app(&mut ui, &mut n, "DICE", T0);
        key(&mut ui, &mut n, b'd', T0 + 10);
        ui.sync(&mut n, T0 + 15);
        assert!(count(&n, |c| matches!(c, AppCmd::DataSize(_))) >= 1);
        ball(&mut ui, &mut n, 0, 1, T0 + 20);
        ball(&mut ui, &mut n, 0, 1, T0 + 21);
        key(&mut ui, &mut n, ENTER, T0 + 30);
        let (d, sel) = ui.card_dialog().expect("confirmation");
        assert!(d.title().starts_with("Delete saved data"), "{}", d.title());
        assert_eq!(sel, d.default_sel(), "Cancel is lit");
        ball(&mut ui, &mut n, 0, -1, T0 + 40);
        key(&mut ui, &mut n, ENTER, T0 + 50);
        ui.sync(&mut n, T0 + 60);
        assert_eq!(count(&n, |c| matches!(c, AppCmd::DeleteData(_))), 1);
        assert!(toast_text(&ui).contains(want), "{}", toast_text(&ui));
    }
}

#[test]
fn the_allowed_list_shows_apps_that_are_not_on_the_card() {
    let mut n = sample_node();
    n.shelf.allow("SNAKE");
    n.shelf.remove("SNAKE");
    let mut ui = on_apps(&mut n, T0);
    ball(&mut ui, &mut n, 0, 1, T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    assert!(matches!(ui.apps.card.page, Page::Allowed(_)));
    assert_eq!(ui.apps.card.allowed.len(), 2);
    ball(&mut ui, &mut n, 0, 1, T0 + 20);
    key(&mut ui, &mut n, ENTER, T0 + 30);
    assert!(matches!(ui.apps.card.page, Page::Details(_)));
    key(&mut ui, &mut n, ESC, T0 + 40);
    assert!(
        matches!(ui.apps.card.page, Page::Allowed(_)),
        "back to the list"
    );
    render_full(&ui);
}

#[test]
fn nothing_allowed_says_so() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    ball(&mut ui, &mut n, 0, 1, T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    assert!(matches!(ui.apps.card.page, Page::Allowed(_)));
    n.shelf.approvals.forget();
    n.shelf.rev += 1;
    ui.sync(&mut n, T0 + 20);
    assert!(matches!(ui.apps.card.page, Page::Allowed(_)), "stays");
    assert!(ui.apps.card.allowed.is_empty());
    render_full(&ui);
}

// ---- touch ----

#[test]
fn a_tap_on_the_info_box_opens_details_and_a_tap_on_the_row_opens_the_app() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    let at = |ui: &Ui, k: &str| {
        let i = ui
            .apps
            .rows
            .iter()
            .position(|r| match r {
                crate::screens::apps::Row::Card(c) => ui.apps.card.apps[*c].id.as_str() == k,
                _ => false,
            })
            .expect("row");
        crate::screens::apps::row_rect(i - ui.apps.top)
    };
    let rect = at(&ui, "CHAT");
    // The "i" box is at the right of the row, left of the arrow.
    tap(&mut ui, &mut n, 282, rect.y + 14, T0 + 400);
    assert!(matches!(ui.apps.card.page, Page::Details(_)));

    let mut ui2 = on_apps(&mut n, T0 + 500);
    let rect = at(&ui2, "CHAT");
    tap(&mut ui2, &mut n, 60, rect.y + 14, T0 + 1000);
    assert_eq!(ask_page(&ui2), Some(AskPage::Facts));
}

// ---- the notice and the causes ----

#[test]
fn a_full_screen_app_waits_for_its_notice() {
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    ui.app_started("Snake", shown("SNAKE", Perms::FULLSCREEN), 10_000);
    assert!(!ui.app_notice_over(10_000));
    assert!(!ui.app_notice_over(11_199));
    assert!(ui.app_notice_over(11_200));
    ui.tick(&mut n, 10_100);
    assert_eq!(ui.app_notice_deadline(), Some(11_200));
    ui.tick(&mut n, 11_300);
    assert_eq!(ui.app_notice_deadline(), None);
    // An app that does not take the screen is not held.
    ui.app_started("Dice", shown("DICE", Perms::NONE), 20_000);
    assert!(ui.app_notice_over(20_000));
    assert_eq!(ui.app_notice_deadline(), None);
    render_full(&ui);
}

#[test]
fn every_end_cause_has_a_page() {
    for c in [
        EndCause::TooLong,
        EndCause::NoMemory,
        EndCause::WifiOn,
        EndCause::NeededScreen,
        EndCause::Pairing,
    ] {
        let mut n = sample_node();
        let mut ui = on_apps(&mut n, T0);
        ui.app_started("Snake", shown("SNAKE", Perms::FULLSCREEN), T0 + 10);
        ui.app_ended(app_run("SNAKE"), AppEnd::Cause(c), T0 + 5000);
        let (title, text) = ui.app_page_text().expect("a page");
        assert!(title.contains("Snake"), "{title}");
        assert_eq!(text, c.text());
        assert!(!text.is_empty());
        render_full(&ui);
    }
}

// ---- unchanged without the node's support ----

#[test]
fn a_node_without_the_shelf_shows_no_card_apps() {
    let mut n = FakeNode::sample();
    let ui = on_apps(&mut n, T0);
    assert!(ui.apps.card.apps.is_empty());
    assert!(n.shelf.cmds.is_empty());
}

#[test]
fn every_scenario_renders() {
    let all = captures();
    assert!(all.len() >= 30);
    for (name, px) in all {
        assert!(!px.is_empty(), "{name}");
    }
}

// ---- saved data that turns up, a card that was swapped, a reset ----

/// Where `ui` is on an approval: the page, and whether it says the data turned up.
fn ask_again(ui: &Ui) -> bool {
    match &ui.apps.card.page {
        Page::Ask(a) => a.again,
        _ => false,
    }
}

fn lines_of(ui: &Ui) -> String {
    match &ui.apps.card.page {
        Page::Ask(a) => a
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("|"),
        _ => String::new(),
    }
}

#[test]
fn data_that_turns_up_after_allow_asks_again_with_the_question() {
    let mut n = sample_node();
    let (mut ui, t) = ready_on_allow(&mut n);
    assert!(!n.shelf.saved.iter().any(|(i, _)| *i == id("SNAKE")));
    // The card was swapped: this one has data under the same id.
    n.shelf.save_bytes("SNAKE", 4096);
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    ui.sync(&mut n, t + QUIET_MS + 10);
    let t1 = t + QUIET_MS + 10;
    assert_eq!(started(&n), 0, "the app did not run");
    assert!(
        n.shelf.approvals.iter().all(|a| a.id != id("SNAKE")),
        "approval ended"
    );
    // Not a flash, not the list: the pages again, from the first, saying why.
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    assert!(ask_again(&ui));
    assert!(
        lines_of(&ui).contains("Older saved data turned up"),
        "{}",
        lines_of(&ui)
    );
    assert_eq!(ask_sel(&ui), 0, "Cancel is lit");
    render_full(&ui);
    // On to the question: three pages now, and Delete is lit.
    ball(&mut ui, &mut n, 1, 0, t1 + 10);
    key(&mut ui, &mut n, ENTER, t1 + 20);
    assert_eq!(ask_page(&ui), Some(AskPage::Question));
    assert_eq!(ask_sel(&ui), 0);
    // The new page is gated from its own start.
    key(&mut ui, &mut n, ENTER, t1 + 30);
    assert_eq!(ask_page(&ui), Some(AskPage::Question));
    let t2 = t1 + 20 + LIT_MS + QUIET_MS;
    key(&mut ui, &mut n, ENTER, t2);
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
    let t3 = t2 + LIT_MS + QUIET_MS;
    ball(&mut ui, &mut n, 1, 0, t3);
    key(&mut ui, &mut n, ENTER, t3 + QUIET_MS);
    ui.sync(&mut n, t3 + QUIET_MS + 10);
    assert!(n.shelf.cmds.contains(&AppCmd::Allow { delete_data: true }));
    assert_eq!(started(&n), 1);
    assert!(
        n.shelf.saved.iter().all(|(i, _)| *i != id("SNAKE")),
        "old data deleted"
    );
}

#[test]
fn data_that_turns_up_can_be_cancelled() {
    let mut n = sample_node();
    let (mut ui, t) = ready_on_allow(&mut n);
    n.shelf.save_bytes("SNAKE", 10);
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    ui.sync(&mut n, t + QUIET_MS + 10);
    assert!(ask_again(&ui));
    key(&mut ui, &mut n, ENTER, t + QUIET_MS + 400);
    assert_eq!(ask_page(&ui), None);
    assert_eq!(started(&n), 0);
}

#[test]
fn a_card_swapped_between_the_question_and_allow() {
    // Keep was chosen: the data that is there now is accepted as well.
    let mut n = sample_node();
    n.shelf.save_bytes("SNAKE", 4096);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0 + 100);
    key(&mut ui, &mut n, ENTER, T0 + 200);
    ball(&mut ui, &mut n, 1, 0, T0 + 210);
    key(&mut ui, &mut n, ENTER, T0 + 220);
    let mut t = T0 + 220 + LIT_MS + QUIET_MS;
    ball(&mut ui, &mut n, 1, 0, t); // Keep
    t += QUIET_MS;
    key(&mut ui, &mut n, ENTER, t);
    t += LIT_MS + QUIET_MS;
    ball(&mut ui, &mut n, 1, 0, t);
    n.shelf.save_bytes("SNAKE", 9999);
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    ui.sync(&mut n, t + QUIET_MS + 10);
    assert!(n.shelf.cmds.contains(&AppCmd::Allow { delete_data: false }));
    assert_eq!(started(&n), 1);

    // Delete was chosen: the old data goes, and a card with nothing starts the app.
    let mut n = sample_node();
    n.shelf.save_bytes("SNAKE", 4096);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0 + 100);
    key(&mut ui, &mut n, ENTER, T0 + 200);
    ball(&mut ui, &mut n, 1, 0, T0 + 210);
    key(&mut ui, &mut n, ENTER, T0 + 220);
    let mut t = T0 + 220 + LIT_MS + QUIET_MS;
    key(&mut ui, &mut n, ENTER, t); // Delete
    t += LIT_MS + QUIET_MS;
    ball(&mut ui, &mut n, 1, 0, t);
    key(&mut ui, &mut n, ENTER, t + QUIET_MS);
    ui.sync(&mut n, t + QUIET_MS + 10);
    assert_eq!(started(&n), 1);
}

#[test]
fn a_card_swapped_for_one_with_other_apps_ends_the_page() {
    let mut n = sample_node();
    let (mut ui, t) = ready_on_allow(&mut n);
    // Another card: the app is gone.
    n.shelf.remove("SNAKE");
    ui.sync(&mut n, t + 10);
    assert_eq!(ask_page(&ui), None);
    assert!(
        toast_text(&ui).contains("Nothing was started"),
        "{}",
        toast_text(&ui)
    );
    assert!(count(&n, |c| matches!(c, AppCmd::Cancel)) >= 1);
    assert_eq!(started(&n), 0);
}

#[test]
fn a_reset_while_a_changed_app_is_asked_about_closes_the_page_and_says_so() {
    let mut n = sample_node();
    n.shelf
        .add("SNAKE", "Snake", "1.1", "fullscreen", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen", "-- second");
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "SNAKE", T0 + 100);
    key(&mut ui, &mut n, ENTER, T0 + 200);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    n.shelf.forget();
    ui.sync(&mut n, T0 + 300);
    assert_eq!(ask_page(&ui), None);
    assert!(
        toast_text(&ui).contains("Nothing was started"),
        "{}",
        toast_text(&ui)
    );
    assert_eq!(started(&n), 0);
    // The shelf is up to date after the Cancel.
    assert!(matches!(n.shelf.opening(), Opening::None));
}

#[test]
fn a_reset_while_a_new_app_waits_for_allow_starts_nothing_and_says_so() {
    let mut n = sample_node();
    let (mut ui, t) = ready_on_allow(&mut n);
    n.shelf.forget();
    ui.sync(&mut n, t + 10);
    // Still a new app: the page stays, and Allow finds the shelf reset.
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
    key(&mut ui, &mut n, ENTER, t + QUIET_MS + 20);
    ui.sync(&mut n, t + QUIET_MS + 30);
    assert_eq!(started(&n), 0);
    assert_eq!(ask_page(&ui), None);
    assert!(
        toast_text(&ui).contains("Nothing was started"),
        "{}",
        toast_text(&ui)
    );
}

#[test]
fn a_reset_under_details_the_allowed_list_and_the_stop_sheet() {
    // Details of an allowed app.
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "DICE", T0 + 100);
    key(&mut ui, &mut n, b'd', T0 + 200);
    n.shelf.forget();
    ui.sync(&mut n, T0 + 300);
    assert!(matches!(ui.apps.card.page, Page::Details(_)));
    render_full(&ui);
    key(&mut ui, &mut n, ESC, T0 + 400);

    // The allowed list.
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    ball(&mut ui, &mut n, 0, 1, T0 + 100);
    key(&mut ui, &mut n, ENTER, T0 + 200);
    n.shelf.forget();
    ui.sync(&mut n, T0 + 300);
    assert!(matches!(ui.apps.card.page, Page::Allowed(_)));
    assert!(ui.apps.card.allowed.is_empty());
    render_full(&ui);

    // The Stop sheet is up when the reset happens: pressing it is answered, not lost.
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "DICE", T0 + 100);
    key(&mut ui, &mut n, b'd', T0 + 200);
    ball(&mut ui, &mut n, 0, 1, T0 + 210);
    key(&mut ui, &mut n, ENTER, T0 + 220);
    assert!(ui.card_dialog().is_some());
    n.shelf.forget();
    ball(&mut ui, &mut n, 0, -1, T0 + 230);
    key(&mut ui, &mut n, ENTER, T0 + 240);
    ui.sync(&mut n, T0 + 250);
    assert!(
        toast_text(&ui).contains("Could not stop"),
        "{}",
        toast_text(&ui)
    );
}

// ---- the focus on Details and the lists never falls off ----

/// The action lit on the Details page, if any.
fn lit_act(ui: &Ui) -> Option<card_apps::Act> {
    match &ui.apps.card.page {
        Page::Details(d) => d.sel_act(&ui.apps.card),
        _ => panic!("not on Details"),
    }
}

/// Details of `app` with `data` bytes saved, the focus on the action at index `at`.
fn details_at(n: &mut FakeNode, app: &str, at: usize) -> Ui {
    let mut ui = on_apps(n, T0);
    focus_app(&mut ui, n, app, T0 + 100);
    key(&mut ui, n, b'd', T0 + 200);
    ui.sync(n, T0 + 210);
    for i in 0..at {
        ball(&mut ui, n, 0, 1, T0 + 220 + i as u32);
    }
    ui
}

/// Whatever is lit does something on Enter (a sheet, or the app opening).
fn enter_acts(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    assert!(lit_act(ui).is_some(), "a row is lit");
    key(ui, n, ENTER, now);
    ui.sync(n, now + 5);
    let acted = ui.card_dialog().is_some()
        || !matches!(ui.apps.card.page, Page::Details(_))
        || ui.apps.card.trying.is_some();
    assert!(acted, "Enter did something");
}

#[test]
fn after_stop_allowing_succeeds_a_row_is_lit_and_enter_acts() {
    let mut n = sample_node();
    let mut ui = details_at(&mut n, "DICE", 1);
    assert_eq!(lit_act(&ui), Some(card_apps::Act::Stop));
    key(&mut ui, &mut n, ENTER, T0 + 300);
    ball(&mut ui, &mut n, 0, -1, T0 + 310);
    key(&mut ui, &mut n, ENTER, T0 + 320);
    ui.sync(&mut n, T0 + 330);
    ui.sync(&mut n, T0 + 340);
    assert!(toast_text(&ui).contains("No longer allowed"));
    assert!(matches!(
        lit_act(&ui),
        Some(card_apps::Act::Open { allow: true })
    ));
    enter_acts(&mut ui, &mut n, T0 + 400);
    render_full(&ui);
}

#[test]
fn after_delete_saved_data_succeeds_a_row_is_lit_and_enter_acts() {
    let mut n = sample_node();
    n.shelf.save_bytes("DICE", 2048);
    let mut ui = details_at(&mut n, "DICE", 2);
    assert_eq!(lit_act(&ui), Some(card_apps::Act::Delete));
    key(&mut ui, &mut n, ENTER, T0 + 300);
    ball(&mut ui, &mut n, 0, -1, T0 + 310);
    key(&mut ui, &mut n, ENTER, T0 + 320);
    for t in 1..4 {
        ui.sync(&mut n, T0 + 320 + t * 10);
    }
    assert!(toast_text(&ui).contains("Saved data deleted"));
    assert!(lit_act(&ui).is_some(), "a row is lit after Delete");
    render_full(&ui);
    enter_acts(&mut ui, &mut n, T0 + 500);
}

#[test]
fn a_failed_stop_or_delete_keeps_the_focus() {
    let mut n = sample_node();
    n.shelf.fail_save = true;
    let mut ui = details_at(&mut n, "DICE", 1);
    key(&mut ui, &mut n, ENTER, T0 + 300);
    ball(&mut ui, &mut n, 0, -1, T0 + 310);
    key(&mut ui, &mut n, ENTER, T0 + 320);
    ui.sync(&mut n, T0 + 330);
    assert!(lit_act(&ui).is_some());
}

#[test]
fn the_focus_survives_every_change_of_the_rows() {
    // The card goes out and comes back, a rescan, the approval removed from under the page.
    let mut n = sample_node();
    n.shelf.save_bytes("DICE", 2048);
    let mut ui = details_at(&mut n, "DICE", 2);
    assert_eq!(lit_act(&ui), Some(card_apps::Act::Delete));
    // The saved data is gone (another way): Delete leaves, a row stays lit.
    n.shelf.save_bytes("DICE", 0);
    n.shelf.forget();
    ui.sync(&mut n, T0 + 300);
    ui.sync(&mut n, T0 + 310);
    if matches!(ui.apps.card.page, Page::Details(_)) {
        assert!(
            lit_act(&ui).is_some(),
            "a row is lit after the rows changed"
        );
    }
    render_full(&ui);
}

#[test]
fn reflow_always_lights_a_row_when_there_is_one() {
    use card_apps::Details;
    let mut n = sample_node();
    n.shelf.save_bytes("DICE", 2048);
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "DICE", T0 + 100);
    let card = ui.apps.card.clone();
    let mut d = Details::new(&card, "DICE", false);
    assert!(d.sel.is_some());
    // Every start position, with the app unchanged: still lit.
    for s in [None, Some(0), Some(1), Some(2), Some(9)] {
        d.sel = s;
        d.reflow(&card);
        assert!(d.sel.is_some(), "from {s:?}");
    }
}

// ---- the permissions of api 2: background, sound and location ----

const EIGHT: &str =
    "fullscreen,contacts,channels,messages.read,messages.send,background,sound,location";

/// The approval page of an app that asks for `perms`, on a firmware that serves all of them.
fn asked_served(perms: &str) -> (FakeNode, Ui) {
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf.add("ZLOG", "Log", "1.0", perms, "-- b");
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "ZLOG", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    assert_eq!(ask_page(&ui), Some(AskPage::Facts));
    (n, ui)
}

/// The lines of the Details page of an allowed app that asks for `perms`.
fn details_lines(perms: &str) -> String {
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf.add("ZLOG", "Log", "1.0", perms, "-- b");
    n.shelf.allow("ZLOG");
    let ui = details_at(&mut n, "ZLOG", 0);
    match &ui.apps.card.page {
        Page::Details(d) => d
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("|"),
        _ => panic!("not on Details"),
    }
}

/// The first 14 characters of each permission's words, in the order the permissions have bits.
fn starts() -> Vec<String> {
    (0..8)
        .map(|i| {
            let p = Perms::from_bits(1 << i).expect("a permission");
            let words = card_apps::perm_words(p);
            assert_eq!(words.len(), 1, "bit {i} has words");
            words[0].1.chars().take(14).collect()
        })
        .collect()
}

#[test]
fn every_permission_has_words_on_both_pages() {
    assert_eq!(
        card_apps::perm_words(Perms::ALL).len(),
        8,
        "none is dropped"
    );
    let (_, ui) = asked_served(EIGHT);
    let approval = lines_of(&ui);
    let details = details_lines(EIGHT);
    for (i, start) in starts().iter().enumerate() {
        assert!(
            approval.contains(start.as_str()),
            "approval, bit {i}: {approval}"
        );
        assert!(
            details.contains(start.as_str()),
            "details, bit {i}: {details}"
        );
    }
    for (i, start) in starts().iter().enumerate() {
        let one = [
            "fullscreen",
            "contacts",
            "channels",
            "messages.read",
            "messages.send",
        ]
        .into_iter()
        .chain(["background", "sound", "location"])
        .nth(i)
        .expect("a name");
        assert!(
            details_lines(one).contains(start.as_str()),
            "details alone, {one}"
        );
        let (_, ui) = asked_served(one);
        assert!(
            lines_of(&ui).contains(start.as_str()),
            "approval alone, {one}"
        );
    }
}

#[test]
fn the_new_permissions_say_what_they_mean() {
    let (_, ui) = asked_served("location,background,sound");
    let text = lines_of(&ui);
    assert!(
        text.contains("See exactly where you are, or were last."),
        "{text}"
    );
    assert!(text.contains("Keep running after you leave it."), "{text}");
    assert!(
        text.contains("Play sounds. Volume is in Settings."),
        "{text}"
    );
}

#[test]
fn what_reads_sends_locates_or_keeps_running_comes_first_then_what_is_new() {
    let order = |ui: &Ui| {
        let text = lines_of(ui);
        let mut at: Vec<(usize, String)> = starts()
            .into_iter()
            .filter_map(|s| {
                let i = text.find(&s)?;
                let new = text[..i].ends_with("NEW: ");
                Some((i, std::format!("{}{s}", if new { "NEW: " } else { "" })))
            })
            .collect();
        at.sort();
        at.into_iter().map(|(_, w)| w).collect::<Vec<_>>()
    };
    let s = starts();
    let (_, ui) = asked_served(EIGHT);
    // Bits: 0 fullscreen, 1 contacts, 2 channels, 3 read, 4 send, 5 background, 6 sound, 7 location.
    let first = [&s[3], &s[4], &s[7], &s[5]];
    let rest = [&s[0], &s[1], &s[2], &s[6]];
    let want: Vec<String> = first
        .iter()
        .chain(rest.iter())
        .map(|x| (*x).clone())
        .collect();
    assert_eq!(order(&ui), want);
    // What is new comes after those four and before the rest.
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf
        .add("ZLOG", "Log", "1.0", "fullscreen,messages.read", "-- a");
    n.shelf.allow("ZLOG");
    n.shelf.add("ZLOG", "Log", "1.0", EIGHT, "-- b");
    let mut ui = on_apps(&mut n, T0);
    focus_app(&mut ui, &mut n, "ZLOG", T0);
    key(&mut ui, &mut n, ENTER, T0 + 10);
    let got = order(&ui);
    let new = |x: &String| std::format!("NEW: {x}");
    let want = [
        s[3].clone(),
        new(&s[4]),
        new(&s[7]),
        new(&s[5]),
        new(&s[1]),
        new(&s[2]),
        new(&s[6]),
        s[0].clone(),
    ];
    assert_eq!(got, want);
}

/// The combination lines of a page that asks for `perms`.
fn combos(text: &str) -> Vec<&'static str> {
    [
        card_apps::READ_AND_SEND,
        card_apps::LOCATION_AND_SEND,
        card_apps::READ_LOCATION_AND_SEND,
        card_apps::BACKGROUND_AND_LOCATION,
        card_apps::BACKGROUND_AND_READ,
    ]
    .into_iter()
    .filter(|c| text.contains(c))
    .collect()
}

#[test]
fn the_combination_lines_are_those_of_the_amendments() {
    assert_eq!(
        card_apps::READ_AND_SEND,
        "A message it offers can contain what it read."
    );
    assert_eq!(
        card_apps::LOCATION_AND_SEND,
        "A message it offers can contain where you are."
    );
    assert_eq!(
        card_apps::READ_LOCATION_AND_SEND,
        "A message it offers can contain what it read or where you are."
    );
    assert_eq!(
        card_apps::BACKGROUND_AND_LOCATION,
        "It can record where you go while it runs."
    );
    assert_eq!(
        card_apps::BACKGROUND_AND_READ,
        "It can read and keep every new message."
    );
    let p = |names: &[Perms]| names.iter().fold(Perms::NONE, |a, b| a.with(*b));
    let (r, s, l, b) = (
        Perms::MSG_READ,
        Perms::MSG_SEND,
        Perms::LOCATION,
        Perms::BACKGROUND,
    );
    let lines =
        |p: Perms| -> Vec<&'static str> { card_apps::combo_lines(p).iter().map(|c| c.0).collect() };
    assert!(lines(p(&[r])).is_empty());
    assert!(lines(p(&[s, Perms::SOUND, Perms::CONTACTS])).is_empty());
    assert_eq!(lines(p(&[r, s])), [card_apps::READ_AND_SEND]);
    assert_eq!(lines(p(&[l, s])), [card_apps::LOCATION_AND_SEND]);
    assert_eq!(lines(p(&[l, r])), Vec::<&str>::new());
    assert_eq!(lines(p(&[r, s, l])), [card_apps::READ_LOCATION_AND_SEND]);
    assert_eq!(lines(p(&[b, l])), [card_apps::BACKGROUND_AND_LOCATION]);
    assert_eq!(lines(p(&[b, r])), [card_apps::BACKGROUND_AND_READ]);
    assert_eq!(lines(p(&[b])), Vec::<&str>::new());
    assert_eq!(
        lines(Perms::ALL),
        [
            card_apps::READ_LOCATION_AND_SEND,
            card_apps::BACKGROUND_AND_LOCATION,
            card_apps::BACKGROUND_AND_READ
        ]
    );
    // All of them are amber on both pages.
    for (_, color) in card_apps::combo_lines(Perms::ALL) {
        assert_eq!(color, crate::theme::CONTACTS);
    }
}

#[test]
fn both_pages_show_the_combination_lines_that_fit_the_permissions() {
    for (perms, want) in [
        (
            "location,messages.send",
            std::vec![card_apps::LOCATION_AND_SEND],
        ),
        (
            "messages.read,messages.send,location",
            std::vec![card_apps::READ_LOCATION_AND_SEND],
        ),
        (
            "background,location",
            std::vec![card_apps::BACKGROUND_AND_LOCATION],
        ),
        (
            "background,messages.read",
            std::vec![card_apps::BACKGROUND_AND_READ],
        ),
        (
            "messages.read,messages.send",
            std::vec![card_apps::READ_AND_SEND],
        ),
        ("sound,background", std::vec![]),
    ] {
        let (_, ui) = asked_served(perms);
        let approval = lines_of(&ui);
        // Lines wrap, so the page's lines are joined with spaces to look for a sentence.
        let flat = |t: &str| t.replace('|', " ");
        let got: Vec<&str> = combos(&flat(&approval));
        assert_eq!(got, want, "approval: {perms}");
        let got: Vec<&str> = combos(&flat(&details_lines(perms)));
        assert_eq!(got, want, "details: {perms}");
    }
}

#[test]
fn every_warning_of_the_first_page_is_in_view_before_next_can_be_reached() {
    for perms in [
        EIGHT,
        "background,location",
        "messages.read,messages.send,location",
    ] {
        for touch in [false, true] {
            let (mut n, mut ui) = asked_served(perms);
            let all: Vec<String> = match &ui.apps.card.page {
                Page::Ask(a) => a.lines.iter().map(|l| l.text.clone()).collect(),
                _ => unreachable!(),
            };
            let end = all
                .iter()
                .position(|l| l.starts_with("Always:"))
                .expect("Always");
            ball(&mut ui, &mut n, 1, 0, T0 + 1000);
            let mut seen = in_view(&ui);
            let mut t = T0 + 2000;
            while right_label(&ui) == "More" {
                assert!(t < T0 + 30_000, "it ends");
                if touch {
                    tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t);
                } else {
                    key(&mut ui, &mut n, ENTER, t);
                }
                assert_eq!(
                    ask_page(&ui),
                    Some(AskPage::Facts),
                    "More only scrolls: {perms} {touch} {t}"
                );
                seen.extend(in_view(&ui));
                t += 1000;
            }
            for l in &all[..end] {
                assert!(seen.contains(l), "{perms}: never in view: {l}");
            }
        }
    }
}

#[test]
fn the_background_line_is_in_view_when_the_second_page_opens_also_with_saved_data() {
    let first = |text: String| text.replace('|', " ");
    let line = "It keeps running with the screen off, until you close it.";
    for data in [false, true] {
        let mut n = sample_node();
        n.shelf.serve(Perms::ALL);
        if data {
            // Older data under the same id: the page about it comes before, and the saved-data
            // line is on the second page too.
            n.shelf.save_bytes("ZLOG", 4096);
        }
        n.shelf.add("ZLOG", "Log", "1.0", EIGHT, "-- b");
        let (mut ui, mut t) = to_second(&mut n, "ZLOG");
        let mut guard = 0;
        while ask_page(&ui) != Some(AskPage::Warn) {
            guard += 1;
            assert!(guard < 10, "the second page comes");
            t += 3000;
            ui.tick(&mut n, t);
            key(&mut ui, &mut n, ENTER, t);
        }
        let seen = first(in_view(&ui).join("|"));
        assert!(seen.contains(line), "data {data}: {seen}");
        if data {
            assert!(
                seen.contains("Its old saved data"),
                "the saved-data line is in view as well: {seen}"
            );
        }
        // It comes before the numbered warnings, not after them.
        let all = first(lines_of(&ui));
        let at = |w: &str| all.find(w).expect(w);
        assert!(at(line) < at("Only install apps you trust."), "{all}");
        // Allow is not yet lit, so it is in view before it works.
        let Page::Ask(a) = &ui.apps.card.page else {
            panic!("no page")
        };
        assert!(a.gated());
    }
}

/// How the user gets to what is below the edge.
#[derive(Clone, Copy, Debug)]
enum Reads {
    Key,
    Tap,
    Drag,
}

/// Every set of permissions an app can ask for.
fn every_combination() -> Vec<String> {
    let all: Vec<&str> = EIGHT.split(',').collect();
    assert_eq!(all.len(), 8);
    let some = |set: usize| {
        let asked = all.iter().enumerate().filter(|(i, _)| set & (1 << i) != 0);
        asked.map(|(_, p)| *p).collect::<Vec<_>>().join(",")
    };
    (0..256).map(some).collect()
}

/// The node says something new about the app while its page is up.
#[test]
fn a_page_that_changes_under_the_user_starts_anew_where_allow_appears() {
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf
        .add("ZLOG", "WWWWWWWWWWWWWWWWWWWWWWWW", "1.0", EIGHT, "-- b");
    let (mut ui, t) = to_second(&mut n, "ZLOG");
    let Page::Ask(a) = &mut ui.apps.card.page else {
        panic!("no page")
    };
    // Shorter text: all of it fits now.
    let mut short = a.info.clone();
    short.app.name = "Log".try_into().expect("a name");
    short.perms = Perms::NONE;
    let late = t + 10_000;
    if !a.more() {
        a.scroll(-1000, late);
    }
    assert!(a.more(), "it does not fit");
    a.sel = 1;
    a.refresh(short.clone(), late);
    assert_eq!((a.labels()[1], a.sel), ("Allow", 0));
    assert!(!a.gate.ready(late + 1499) && a.gate.ready(late + 1500));
    // The same again changes nothing.
    a.sel = 1;
    a.refresh(short, late + 5000);
    assert!(a.sel == 1 && a.gate.ready(late + 5000));
}

#[test]
fn allow_comes_only_after_every_warning_was_in_view() {
    let mut scrolled = 0;
    for name in ["Log", "WWWWWWWWWWWWWWWWWWWWWWWW"] {
        for perms in &every_combination() {
            for (data, how) in [
                (false, Reads::Key),
                (true, Reads::Key),
                (true, Reads::Tap),
                (false, Reads::Drag),
                (true, Reads::Drag),
            ] {
                let mut n = sample_node();
                n.shelf.serve(Perms::ALL);
                if data {
                    n.shelf.save_bytes("ZLOG", 4096);
                }
                n.shelf.add("ZLOG", name, "1.0", perms, "-- b");
                let (mut ui, mut t) = to_second(&mut n, "ZLOG");
                if data {
                    t += 3000;
                    key(&mut ui, &mut n, ENTER, t);
                }
                assert_eq!(ask_page(&ui), Some(AskPage::Warn));
                let Page::Ask(a) = &ui.apps.card.page else {
                    panic!("no page")
                };
                // Up to the end of the last warning, the one about the passphrase.
                let end = a.lines.iter().position(|l| l.text.starts_with("Hold the"));
                let end = end.expect("how to close it");
                let must: Vec<String> = a.lines[..end].iter().map(|l| l.text.clone()).collect();
                let text = must.join(" ");
                assert!(text.contains("Never type a passphrase or PIN"), "{text}");
                let mut seen = in_view(&ui);
                assert_eq!(ask_sel(&ui), 0, "Cancel is lit");
                let mut presses = 0;
                loop {
                    let all = must.iter().all(|l| seen.contains(l));
                    // The label says what the button does.
                    assert_eq!(right_label(&ui) == "Allow", all, "{perms} {data}: {seen:?}");
                    if all {
                        break;
                    }
                    presses += 1;
                    assert!(presses < 12, "it ends");
                    t += 3000;
                    ball(&mut ui, &mut n, 1, 0, t);
                    t += 1000;
                    match how {
                        Reads::Key => key(&mut ui, &mut n, ENTER, t),
                        Reads::Tap => tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t),
                        Reads::Drag => drag(&mut ui, &mut n, (100, 150), (100, 110), t, 100),
                    }
                    assert_eq!(ask_page(&ui), Some(AskPage::Warn), "More only scrolls");
                    seen.extend(in_view(&ui));
                }
                assert_eq!(started(&n), 0);
                if presses == 0 {
                    continue;
                }
                scrolled += 1;
                // Cancel is lit again, and a press that comes too early does nothing.
                assert_eq!(ask_sel(&ui), 0);
                tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t + 800);
                assert_eq!(started(&n), 0, "too early");
                assert_eq!(ask_page(&ui), Some(AskPage::Warn));
                t += 4000;
                tap(&mut ui, &mut n, RIGHT.0, RIGHT.1, t);
                assert_eq!(started(&n), 1);
            }
        }
    }
    assert!(scrolled > 0, "there is a page that does not fit");
}

#[test]
fn background_says_on_the_second_page_that_it_keeps_running() {
    let warn = |perms: &str| {
        let mut n = sample_node();
        n.shelf.serve(Perms::ALL);
        n.shelf.add("ZLOG", "Log", "1.0", perms, "-- b");
        let (ui, _) = to_second(&mut n, "ZLOG");
        assert_eq!(ask_page(&ui), Some(AskPage::Warn));
        lines_of(&ui).replace('|', " ")
    };
    let line = "It keeps running with the screen off, until you close it.";
    assert!(warn("background").contains(line));
    assert!(!warn("fullscreen").contains(line));
}

#[test]
fn the_approval_names_the_ways_to_close_an_app() {
    let (mut n, mut ui) = asked_served("fullscreen");
    ball(&mut ui, &mut n, 1, 0, T0 + 20);
    key(&mut ui, &mut n, ENTER, T0 + 30);
    assert_eq!(ask_page(&ui), Some(AskPage::Warn));
    let text = lines_of(&ui);
    for line in [
        "Hold the trackball for 2 s or press Shift+$ to close.",
        "On newer keyboards also Alt+Backspace.",
    ] {
        // Not broken into two.
        assert!(text.contains(line), "{text}");
    }
}
