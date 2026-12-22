//! Tests of the quick settings shade: every way to open and close it, the Q key ignored while
//! typing, the tiles and their confirms, the brightness preview and its revert, touch swipes,
//! and what it repaints.

use crate::app::shade::{self, Focus, PANEL, SLIDER, TRACK};
use crate::app::{SCREEN_TIMEOUT_MS, Screen, Section, Ui};
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::screens::edit::Change;
use crate::screens::overlay::Sheet;
use crate::sim::*;

const T: u32 = 4000;

fn enter(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    key(ui, n, 13, now);
}

fn opened() -> (FakeNode, Ui) {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', T);
    assert!(ui.shade_open());
    (n, ui)
}

fn confirm(ui: &Ui) -> Option<(Change, usize)> {
    match ui.sheet_ref() {
        Some(Sheet::Confirm { change, sel }) => Some((change.clone(), *sel)),
        _ => None,
    }
}

fn center(r: Rect) -> (u16, u16) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

fn tap_tile(ui: &mut Ui, n: &mut FakeNode, i: usize, now: u32) {
    let (x, y) = center(shade::tile_rect(i));
    tap(ui, n, x, y, now);
}

// ---- opening and closing ---------------------------------------------------------------------

#[test]
fn q_opens_and_closes_the_shade() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    assert!(!ui.shade_open());
    key(&mut ui, &mut n, b'q', T);
    assert!(ui.shade_open());
    key(&mut ui, &mut n, b'q', T + 10);
    assert!(!ui.shade_open());
    // Either case.
    key(&mut ui, &mut n, b'Q', T + 20);
    assert!(ui.shade_open());
    key(&mut ui, &mut n, b'Q', T + 30);
    assert!(!ui.shade_open());
}

#[test]
fn every_way_to_close() {
    // Backspace.
    let (mut n, mut ui) = opened();
    key(&mut ui, &mut n, 8, T + 10);
    assert!(!ui.shade_open());
    // Esc (a byte the keyboard does not send, but an attached one might).
    let (mut n, mut ui) = opened();
    ui.input(InputEvent::Key(Key::Other(0x1B)), &mut n, T + 10);
    assert!(!ui.shade_open());
    // A swipe up.
    let (mut n, mut ui) = opened();
    drag(&mut ui, &mut n, (160, 140), (160, 60), T + 1000, 120);
    assert!(!ui.shade_open());
    // A tap below the panel.
    let (mut n, mut ui) = opened();
    tap(&mut ui, &mut n, 160, 200, T + 1000);
    assert!(!ui.shade_open());
    // A swipe up that starts on a tile closes it too, and flips nothing.
    let (mut n, mut ui) = opened();
    let (x, y) = center(shade::tile_rect(0));
    drag(&mut ui, &mut n, (x, y), (x, y - 40), T + 1000, 120);
    assert!(!ui.shade_open());
    assert!(n.set_log.is_empty() && ui.sheet_ref().is_none());
}

#[test]
fn a_swipe_down_from_the_status_bar_opens_it() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    drag(&mut ui, &mut n, (160, 4), (160, 50), T, 120);
    assert!(ui.shade_open());
    // Not by a short pull, a sideways one, or one that starts below the status bar.
    let mut ui = booted(&mut n);
    drag(&mut ui, &mut n, (160, 4), (160, 20), T, 120);
    assert!(!ui.shade_open());
    drag(&mut ui, &mut n, (100, 4), (200, 12), T + 1000, 120);
    assert!(!ui.shade_open());
    drag(&mut ui, &mut n, (160, 30), (160, 100), T + 2000, 120);
    assert!(!ui.shade_open());
    // A tap on the status bar does nothing.
    tap(&mut ui, &mut n, 160, 6, T + 3000);
    assert!(!ui.shade_open());
}

#[test]
fn a_swipe_opens_it_over_a_chat_and_a_section() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    assert!(ui.open_conversation().is_some());
    drag(&mut ui, &mut n, (160, 4), (160, 60), T + 1000, 120);
    assert!(ui.shade_open());
    // Closing it leaves the chat as it was.
    key(&mut ui, &mut n, b'q', T + 2000);
    assert!(!ui.shade_open());
    assert!(ui.open_conversation().is_some());
    // And over Settings.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', T);
    drag(&mut ui, &mut n, (160, 4), (160, 60), T + 1000, 120);
    assert!(ui.shade_open());
    key(&mut ui, &mut n, 8, T + 2000);
    assert_eq!(ui.screen(), Screen::Section(Section::Settings));
}

#[test]
fn a_swipe_does_not_open_it_over_a_sheet_or_an_editor() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, b'a', T);
    assert!(ui.sheet_open());
    drag(&mut ui, &mut n, (160, 4), (160, 60), T + 1000, 120);
    assert!(!ui.shade_open());
    let mut n = FakeNode::sample();
    let mut ui = open_setting(
        &mut n,
        crate::screens::settings::Page::Device,
        SettingId::Name,
        T,
    );
    drag(&mut ui, &mut n, (160, 4), (160, 60), T + 1000, 120);
    assert!(!ui.shade_open() && ui.editor().is_some());
}

// ---- the Q key while typing --------------------------------------------------------------------

#[test]
fn q_is_ignored_while_typing_text() {
    // A chat, in both focus states.
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    key(&mut ui, &mut n, b'q', T);
    assert!(!ui.shade_open());
    assert_eq!(ui.chat_ref().map(|c| c.compose.as_str()), Some("q"));
    key(&mut ui, &mut n, b'Q', T);
    assert!(!ui.shade_open());
    assert_eq!(ui.chat_ref().map(|c| c.compose.as_str()), Some("qQ"));

    // A list's filter (Chats and Contacts): the letter goes into it.
    for hot in *b"co" {
        let mut n = FakeNode::sample();
        let mut ui = booted(&mut n);
        key(&mut ui, &mut n, hot, T);
        key(&mut ui, &mut n, b'q', T);
        assert!(!ui.shade_open(), "hotkey {}", hot as char);
        key(&mut ui, &mut n, 8, T);
        assert_eq!(
            ui.screen(),
            Screen::Section(Section::from_hotkey(hot).unwrap())
        );
    }

    // A quick reply, started from the strip.
    let mut ui = booted(&mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, b'q', T);
    assert!(!ui.shade_open());
    assert!(matches!(ui.home_focus(), crate::app::HomeFocus::Strip(_)));
    key(&mut ui, &mut n, b'q', T);
    assert!(!ui.shade_open());

    // A settings editor (the node name).
    let mut n = FakeNode::sample();
    let mut ui = open_setting(
        &mut n,
        crate::screens::settings::Page::Device,
        SettingId::Name,
        T,
    );
    assert!(ui.editor().is_some());
    key(&mut ui, &mut n, b'q', T);
    assert!(!ui.shade_open());
    assert!(ui.editor().is_some());
}

#[test]
fn q_is_ignored_over_a_sheet_and_the_splash() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, b'a', T);
    assert!(ui.sheet_open());
    key(&mut ui, &mut n, b'q', T);
    assert!(!ui.shade_open());
    assert!(ui.sheet_open());

    let mut ui = Ui::new();
    ui.sync(&mut n, 10);
    key(&mut ui, &mut n, b'q', 20);
    assert!(!ui.shade_open());
}

#[test]
fn q_opens_it_on_every_screen_that_takes_no_text() {
    for hot in *b"arse" {
        let mut n = FakeNode::sample();
        let mut ui = booted(&mut n);
        key(&mut ui, &mut n, hot, T);
        key(&mut ui, &mut n, b'q', T);
        assert!(ui.shade_open(), "hotkey {}", hot as char);
        key(&mut ui, &mut n, b'q', T);
        assert!(!ui.shade_open());
    }
}

#[test]
fn while_open_the_input_goes_only_to_the_shade() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let focus = ui.home_focus();
    key(&mut ui, &mut n, b'q', T);
    // A hotkey does not open a section, Enter does not open a tile, the ball does not move
    // the home focus.
    key(&mut ui, &mut n, b'c', T);
    assert_eq!(ui.screen(), Screen::Home);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.home_focus(), focus);
    assert!(ui.shade_open());
    // A touch on a tile of the screen beneath does nothing either.
    tap(&mut ui, &mut n, 40, 230, T + 1000);
    assert!(!ui.shade_open(), "a tap below the panel only closes it");
    assert_eq!(ui.screen(), Screen::Home);
}

// ---- the tiles --------------------------------------------------------------------------------

#[test]
fn the_tiles_follow_what_the_node_offers() {
    let (_n, ui) = opened();
    assert_eq!(ui.shade_items().len(), 3);
    // No GPS setting, no Bluetooth setting, and a radio that cannot transmit.
    let mut n = FakeNode::sample();
    n.missing = std::vec![SettingId::Gps];
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', T);
    assert_eq!(ui.shade_items().len(), 2);
    let mut n = FakeNode::sample();
    n.missing = std::vec![SettingId::Bluetooth, SettingId::Brightness];
    n.status.radio.state = RadioState::Fault;
    n.touch_status();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', T);
    assert_eq!(ui.shade_items().as_slice(), &[shade::Item::Gps]);
    assert!(ui.shade_range().is_none());
    // A node without the generic settings still offers the advert.
    let mut n = FakeNode::sample();
    n.generic = false;
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', T);
    assert_eq!(ui.shade_items().as_slice(), &[shade::Item::Advert]);
    // With nothing at all: an empty shade that still opens and closes.
    let mut n = FakeNode::sample();
    n.generic = false;
    n.status.radio.state = RadioState::Fault;
    n.touch_status();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', T);
    assert!(ui.shade_open() && ui.shade_items().is_empty());
    for ev in [
        InputEvent::Ball { dx: 1, dy: 0 },
        InputEvent::Ball { dx: 0, dy: 1 },
        InputEvent::Ball { dx: 0, dy: -1 },
        InputEvent::Click,
    ] {
        ui.input(ev, &mut n, T + 100);
    }
    key(&mut ui, &mut n, b'q', T + 200);
    assert!(!ui.shade_open());
}

#[test]
fn the_gps_tile_calls_setting_set() {
    let (mut n, mut ui) = opened();
    ball(&mut ui, &mut n, 1, 0, T);
    enter(&mut ui, &mut n, T);
    ui.sync(&mut n, T + 10);
    assert_eq!(n.set_log, [(SettingId::Gps, SettingValue::Bool(false))]);
    assert_eq!(n.value_of(SettingId::Gps), Some(SettingValue::Bool(false)));
    // Again: back on.
    enter(&mut ui, &mut n, T + 20);
    ui.sync(&mut n, T + 30);
    assert_eq!(n.set_log[1], (SettingId::Gps, SettingValue::Bool(true)));
    assert!(ui.shade_open(), "toggling leaves the shade open");
}

#[test]
fn the_bluetooth_tile_toggles_without_a_phone_with_no_question() {
    let mut n = FakeNode::sample();
    n.status.ble.connected = false;
    n.touch_status();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'q', T);
    enter(&mut ui, &mut n, T);
    assert!(ui.sheet_ref().is_none());
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.set_log,
        [(SettingId::Bluetooth, SettingValue::Bool(false))]
    );
    // Applied at once, nothing waits for a restart.
    assert!(n.pending.is_empty() && !n.status.ble.enabled);
    // And on again.
    enter(&mut ui, &mut n, T + 20);
    ui.sync(&mut n, T + 30);
    assert_eq!(
        n.set_log[1],
        (SettingId::Bluetooth, SettingValue::Bool(true))
    );
    assert!(n.status.ble.enabled);
}

#[test]
fn turning_bluetooth_off_with_a_phone_asks_first() {
    let (mut n, mut ui) = opened();
    assert!(n.status.ble.connected);
    enter(&mut ui, &mut n, T);
    let (change, sel) = confirm(&ui).expect("a confirm");
    assert_eq!(change, Change::BleOff);
    assert_eq!(sel, 1, "Cancel is the default");
    assert_eq!(
        change.body(),
        Some("Disconnect the phone and turn Bluetooth off?")
    );
    assert!(n.set_log.is_empty());
    // Cancel: nothing happens, the shade stays.
    enter(&mut ui, &mut n, T + 10);
    assert!(ui.sheet_ref().is_none() && ui.shade_open());
    assert!(n.set_log.is_empty() && n.status.ble.connected);
    // Back out with Backspace too.
    enter(&mut ui, &mut n, T + 20);
    key(&mut ui, &mut n, 8, T + 30);
    assert!(ui.sheet_ref().is_none() && ui.shade_open());
    assert!(n.set_log.is_empty());
    // Turn off.
    enter(&mut ui, &mut n, T + 40);
    ball(&mut ui, &mut n, 0, -1, T + 40);
    enter(&mut ui, &mut n, T + 50);
    ui.sync(&mut n, T + 60);
    assert_eq!(
        n.set_log,
        [(SettingId::Bluetooth, SettingValue::Bool(false))]
    );
    assert!(!n.status.ble.enabled && !n.status.ble.connected);
}

#[test]
fn the_bluetooth_confirm_works_by_touch() {
    let (mut n, mut ui) = opened();
    tap_tile(&mut ui, &mut n, 0, T + 1000);
    assert!(confirm(&ui).is_some());
    // The first button of the sheet turns it off.
    let sheet = ui.sheet_ref().expect("sheet").clone();
    let (x, y) = (
        160,
        (100..240)
            .find(|&y| {
                matches!(
                    sheet.hit(160, y),
                    crate::screens::overlay::SheetHit::Button(0)
                )
            })
            .expect("button"),
    );
    tap(&mut ui, &mut n, x, y, T + 2000);
    ui.sync(&mut n, T + 2100);
    assert_eq!(
        n.set_log,
        [(SettingId::Bluetooth, SettingValue::Bool(false))]
    );
}

#[test]
fn a_refusal_shows_in_the_hint_bar() {
    let (mut n, mut ui) = opened();
    n.refuse = Some((SettingId::Gps, "Error: no receiver"));
    ball(&mut ui, &mut n, 1, 0, T);
    enter(&mut ui, &mut n, T);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        ui.flash_ref(),
        Some(("Not saved: Error: no receiver", true))
    );
    assert!(ui.shade_open());
}

#[test]
fn the_advert_tile_asks_and_sends_a_flood_advert() {
    let (mut n, mut ui) = opened();
    ball(&mut ui, &mut n, 1, 0, T);
    ball(&mut ui, &mut n, 1, 0, T);
    enter(&mut ui, &mut n, T);
    let (change, sel) = confirm(&ui).expect("a confirm");
    assert_eq!(change, Change::Advert);
    assert_eq!(sel, 1, "Cancel is the default");
    assert!(n.adverts.is_empty(), "nothing is sent before the answer");
    // Cancel.
    enter(&mut ui, &mut n, T + 10);
    assert!(n.adverts.is_empty() && ui.shade_open());
    // Send.
    enter(&mut ui, &mut n, T + 20);
    ball(&mut ui, &mut n, 0, -1, T + 20);
    enter(&mut ui, &mut n, T + 30);
    assert_eq!(n.adverts, [AdvertKind::Flood]);
    assert!(
        !ui.shade_open(),
        "the shade gets out of the way of the result"
    );
}

#[test]
fn the_advert_tile_by_touch_never_sends_without_the_confirm() {
    let (mut n, mut ui) = opened();
    tap_tile(&mut ui, &mut n, 2, T + 1000);
    assert!(confirm(&ui).is_some());
    assert!(n.adverts.is_empty());
    // A tap outside the sheet cancels it.
    tap(&mut ui, &mut n, 5, 235, T + 2000);
    assert!(ui.sheet_ref().is_none());
    assert!(n.adverts.is_empty());
}

#[test]
fn navigation_stays_on_the_tiles_and_the_slider() {
    let (mut n, mut ui) = opened();
    let focus = |ui: &Ui| ui.shade_focus();
    assert_eq!(focus(&ui), Focus::Tile(0));
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(focus(&ui), Focus::Tile(0), "no wrap");
    ball(&mut ui, &mut n, 1, 0, T);
    ball(&mut ui, &mut n, 1, 0, T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(focus(&ui), Focus::Tile(2));
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(focus(&ui), Focus::Slider);
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(focus(&ui), Focus::Slider);
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(focus(&ui), Focus::Tile(2), "back to the tile it left");
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(focus(&ui), Focus::Tile(2));
}

// ---- brightness ---------------------------------------------------------------------------------

#[test]
fn the_slider_previews_and_closing_reverts() {
    let (mut n, mut ui) = opened();
    ball(&mut ui, &mut n, 0, 1, T);
    assert!(n.previews.is_empty(), "focus alone lights nothing");
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(n.previews.last(), Some(&Some(90)));
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(n.previews.last(), Some(&Some(80)));
    // The same steps as the Settings editor: 10 to 100 by 10.
    for _ in 0..12 {
        ball(&mut ui, &mut n, -1, 0, T);
    }
    assert_eq!(n.previews.last(), Some(&Some(10)));
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(n.previews.last(), Some(&Some(20)));
    // Nothing was saved, and closing puts the saved brightness back.
    assert!(n.set_log.is_empty());
    key(&mut ui, &mut n, b'q', T + 10);
    assert_eq!(n.previews.last(), Some(&None));
    assert!(n.set_log.is_empty());
    assert_eq!(
        n.value_of(SettingId::Brightness),
        Some(SettingValue::Int(100))
    );
}

#[test]
fn going_back_to_the_saved_level_ends_the_preview() {
    let (mut n, mut ui) = opened();
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, -1, 0, T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(n.previews.last(), Some(&None));
}

#[test]
fn enter_saves_the_slider_level() {
    let (mut n, mut ui) = opened();
    ball(&mut ui, &mut n, 0, 1, T);
    for _ in 0..3 {
        ball(&mut ui, &mut n, -1, 0, T);
    }
    enter(&mut ui, &mut n, T);
    ui.sync(&mut n, T + 10);
    assert_eq!(n.set_log, [(SettingId::Brightness, SettingValue::Int(70))]);
    assert_eq!(ui.display_prefs().brightness_pct, 70);
    // Saved: the preview ends because the saved value is the same now.
    assert_eq!(n.previews.last(), Some(&None));
    // Enter again with nothing changed saves nothing.
    enter(&mut ui, &mut n, T + 20);
    assert_eq!(n.set_log.len(), 1);
    // Closing after the save keeps it.
    key(&mut ui, &mut n, b'q', T + 30);
    assert_eq!(ui.display_prefs().brightness_pct, 70);
    assert_eq!(n.previews.last(), Some(&None));
}

#[test]
fn the_slider_by_touch_previews_while_the_finger_moves_and_saves_on_lift() {
    let (mut n, mut ui) = opened();
    let y = SLIDER.y + SLIDER.h / 2;
    let t = T + 1000;
    touch(&mut ui, &mut n, TRACK.x + 70, y, TouchPhase::Down, t);
    assert_eq!(n.previews.last(), Some(&Some(50)));
    touch(&mut ui, &mut n, TRACK.x + 30, y, TouchPhase::Move, t + 30);
    assert_eq!(n.previews.last(), Some(&Some(20)));
    assert!(
        n.set_log.is_empty(),
        "nothing is saved while the finger is down"
    );
    touch(&mut ui, &mut n, TRACK.x + 30, y, TouchPhase::Up, t + 60);
    ui.sync(&mut n, t + 100);
    assert_eq!(n.set_log, [(SettingId::Brightness, SettingValue::Int(20))]);
    assert!(
        ui.shade_open(),
        "a drag on the slider never closes the shade"
    );
    // The ends of the track.
    touch(
        &mut ui,
        &mut n,
        TRACK.x + TRACK.w + 20,
        y,
        TouchPhase::Down,
        t + 1000,
    );
    assert_eq!(n.previews.last(), Some(&Some(100)));
    touch(
        &mut ui,
        &mut n,
        TRACK.x + TRACK.w + 20,
        y,
        TouchPhase::Up,
        t + 1030,
    );
    ui.sync(&mut n, t + 1100);
    touch(&mut ui, &mut n, TRACK.x - 20, y, TouchPhase::Down, t + 2000);
    assert_eq!(n.previews.last(), Some(&Some(10)));
}

#[test]
fn a_cancelled_slider_gesture_saves_nothing_and_closing_reverts() {
    let (mut n, mut ui) = opened();
    let y = SLIDER.y + SLIDER.h / 2;
    let t = T + 1000;
    touch(&mut ui, &mut n, TRACK.x + 20, y, TouchPhase::Down, t);
    // A jump too big for one finger cancels it.
    touch(&mut ui, &mut n, TRACK.x + 140, y, TouchPhase::Move, t + 20);
    touch(&mut ui, &mut n, TRACK.x + 140, y, TouchPhase::Up, t + 40);
    assert!(n.set_log.is_empty());
    key(&mut ui, &mut n, 8, t + 1000);
    assert_eq!(n.previews.last(), Some(&None));
}

#[test]
fn the_screen_timeout_closes_the_shade_and_reverts_the_preview() {
    let (mut n, mut ui) = opened();
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(n.previews.last(), Some(&Some(90)));
    ui.tick(&mut n, T + SCREEN_TIMEOUT_MS + 10);
    assert!(!ui.screen_on());
    assert!(!ui.shade_open());
    assert_eq!(n.previews.last(), Some(&None));
    // The waking key is swallowed; the shade stays closed.
    key(&mut ui, &mut n, b'q', T + SCREEN_TIMEOUT_MS + 100);
    assert!(!ui.shade_open());
}

// ---- painting -----------------------------------------------------------------------------------

#[test]
fn opening_and_closing_repaint_only_the_panel() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, b'q', T);
    let d = ui.take_dirty();
    assert!(!d.rects().is_empty());
    assert!(
        d.rects()
            .iter()
            .all(|r| r.union(&PANEL) == PANEL || r.union(&crate::theme::HINT) == crate::theme::HINT),
        "opening dirtied {:?}",
        d.rects()
    );
    key(&mut ui, &mut n, b'q', T + 10);
    let d = ui.take_dirty();
    assert!(!d.rects().is_empty());
    assert!(
        d.rects()
            .iter()
            .all(|r| r.union(&PANEL) == PANEL || r.union(&crate::theme::HINT) == crate::theme::HINT),
        "closing dirtied {:?}",
        d.rects()
    );
}

#[test]
fn closing_restores_the_screen_beneath_exactly() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let before = render_full(&ui);
    key(&mut ui, &mut n, b'q', T);
    assert_ne!(render_full(&ui), before);
    key(&mut ui, &mut n, b'q', T + 10);
    assert_eq!(render_full(&ui), before);
    // Strips render the same as the whole screen with the shade open, too.
    key(&mut ui, &mut n, b'q', T + 20);
    assert_eq!(render_via_strips(&ui, 3840), render_full(&ui));
    assert_eq!(render_via_strips(&ui, 1000), render_full(&ui));
}

#[test]
fn moving_the_focus_repaints_only_the_tiles_involved() {
    let (mut n, mut ui) = opened();
    let _ = ui.take_dirty();
    ball(&mut ui, &mut n, 1, 0, T);
    let d = ui.take_dirty();
    // The two neighbouring tiles, as one band.
    assert_eq!(d.rects(), &[Rect::new(8, 28, 200, 52)]);
}

#[test]
fn the_status_line_follows_the_battery_and_bluetooth() {
    let (mut n, mut ui) = opened();
    let a = render_full(&ui);
    n.status.battery = Some(Battery {
        mv: 3500,
        percent: 12,
        charging: Some(false),
        source: BatterySource::Cell,
    });
    n.status.ble.connected = false;
    n.touch_status();
    let _ = ui.take_dirty();
    ui.sync(&mut n, T + 1000);
    let d = ui.take_dirty();
    assert!(
        d.rects().iter().all(|r| r.union(&PANEL) == PANEL),
        "only the panel repaints: {:?}",
        d.rects()
    );
    assert_ne!(render_full(&ui), a);
}

#[test]
fn random_input_around_the_shade_never_panics_and_the_preview_never_sticks() {
    let mut seed = 0x0BAD_5EED_1234_5678u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let mut now = T;
    for step in 0..3000u32 {
        now = now.wrapping_add(300 + next() % 700);
        match next() % 8 {
            0 | 1 => key(
                &mut ui,
                &mut n,
                if next() % 2 == 0 { b'q' } else { b'Q' },
                now,
            ),
            2 => {
                // A swipe down from the status bar or up from the panel, or a messy touch.
                let x = (next() % 320) as u16;
                let (from, to) = match next() % 3 {
                    0 => ((x, 3), (x, 3 + (next() % 80) as u16)),
                    1 => ((x, 100 + (next() % 50) as u16), (x, (next() % 60) as u16)),
                    _ => (
                        (x, (next() % 240) as u16),
                        ((next() % 320) as u16, (next() % 240) as u16),
                    ),
                };
                drag(&mut ui, &mut n, from, to, now, 100 + next() % 300);
            }
            3 => ball(
                &mut ui,
                &mut n,
                (next() % 3) as i8 - 1,
                (next() % 3) as i8 - 1,
                now,
            ),
            4 => key(&mut ui, &mut n, 13, now),
            5 => key(&mut ui, &mut n, 8, now),
            6 => tap(
                &mut ui,
                &mut n,
                (next() % 320) as u16,
                (next() % 240) as u16,
                now,
            ),
            _ => {
                ui.sync(&mut n, now);
                ui.tick(&mut n, now);
            }
        }
        if step % 97 == 0 {
            assert_eq!(
                render_via_strips(&ui, 3840),
                render_full(&ui),
                "step {step}"
            );
        }
        // The backlight preview belongs to the shade or an open brightness editor, nothing else.
        if !ui.shade_open() && ui.editor().is_none() {
            ui.sync(&mut n, now);
            assert_eq!(n.previews.last().copied().flatten(), None, "step {step}");
        }
    }
}
