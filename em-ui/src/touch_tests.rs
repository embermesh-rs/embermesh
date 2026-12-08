//! Touch behaviour: the gesture rules, hit targets, focus, edge cases and the no-redraw rules.

use std::vec::Vec;

use crate::app::{PIN_REVEAL_MS, SCREEN_TIMEOUT_MS, Tab, Ui};
use crate::input::{InputEvent, TouchPhase};
use crate::model::*;
use crate::screens::chat::{Focus, VIEW};
use crate::screens::overlay::{Sheet, SheetHit};
use crate::sim::*;
use crate::theme::{CONTENT, TABS};

const T: u32 = 2000;
/// Well after the key lockout of the setup keys.
const T0: u32 = 3000;

fn amelie() -> ConvId {
    ConvId::Dm(SAMPLE_PREFIX_AMELIE)
}

fn unread(n: &FakeNode, conv: ConvId) -> u16 {
    n.convs
        .iter()
        .find(|c| c.id == conv)
        .map_or(0, |c| c.unread)
}

fn setup(keys: &[u8]) -> (FakeNode, Ui) {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let _ = ui.take_dirty();
    for &k in keys {
        key(&mut ui, &mut n, k, T);
    }
    (n, ui)
}

/// A y in the sheet where `want` button is hit.
fn sheet_button_y(ui: &Ui, want: usize) -> u16 {
    let s = ui.sheet_ref().expect("sheet");
    (0..240u16)
        .find(|&y| s.hit(160, y) == SheetHit::Button(want))
        .expect("button")
}

fn tapped_open(ui: &Ui) -> bool {
    ui.open_conversation().is_some()
}

// 1
#[test]
fn tap_on_a_chats_row_selects_and_opens_it() {
    let (mut n, mut ui) = setup(b"c");
    let third = n.convs[2].id;
    tap(&mut ui, &mut n, 100, 130, T0);
    assert_eq!(ui.lists[0].sel, 2);
    assert_eq!(ui.open_conversation(), Some(third));
}

// 2
#[test]
fn a_drag_scrolls_a_row_and_opens_nothing() {
    let (mut n, mut ui) = setup(b"c");
    drag(&mut ui, &mut n, (100, 130), (100, 170), T0, 100);
    // Up 40 px: content follows the finger, one row (6 chats: top can reach 1).
    assert_eq!(ui.lists[0].top, 0, "finger down 40 px shows earlier rows");
    drag(&mut ui, &mut n, (100, 170), (100, 130), T0 + 1000, 100);
    assert_eq!(ui.lists[0].top, 1);
    assert!(!tapped_open(&ui));
}

// 3
#[test]
fn holding_longer_than_600_ms_is_not_a_tap() {
    let (mut n, mut ui) = setup(b"c");
    tap_for(&mut ui, &mut n, 100, 150, T0, 700);
    assert!(!tapped_open(&ui));
    tap_for(&mut ui, &mut n, 100, 150, T0 + 2000, 600);
    assert!(tapped_open(&ui), "600 ms exactly still taps");
}

// 4
#[test]
fn tap_slop_is_ten_pixels() {
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 109, 130, TouchPhase::Up, T0 + 80);
    assert!(tapped_open(&ui), "+9 px opens");
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 111, 130, TouchPhase::Up, T0 + 80);
    assert!(!tapped_open(&ui), "+11 px does not");
    assert_eq!(
        ui.lists[0].sel, 2,
        "a cancelled gesture leaves sel on the Down row"
    );
}

// 5
#[test]
fn down_on_one_tab_up_on_another_does_not_switch() {
    let (mut n, mut ui) = setup(b"");
    touch(&mut ui, &mut n, 96, 30, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 160, 30, TouchPhase::Up, T0 + 80);
    assert_eq!(ui.tab(), Tab::Home);
}

// 6 (the design's x=200 is the Channels tab; Contacts is x 128..192)
#[test]
fn tabs_have_a_28_px_target_grown_into_the_status_bar() {
    let (mut n, mut ui) = setup(b"");
    tap(&mut ui, &mut n, 160, 30, T0);
    assert_eq!(ui.tab(), Tab::Contacts);
    let (mut n, mut ui) = setup(b"");
    tap(&mut ui, &mut n, 160, 18, T0);
    assert_eq!(
        ui.tab(),
        Tab::Contacts,
        "y 16..20 grows into the status bar"
    );
    let (mut n, mut ui) = setup(b"");
    tap(&mut ui, &mut n, 160, 8, T0);
    assert_eq!(ui.tab(), Tab::Home, "the status bar itself is inert");
    tap(&mut ui, &mut n, 160, 15, T0 + 1000);
    assert_eq!(ui.tab(), Tab::Home, "y 15 is just outside");
    tap(&mut ui, &mut n, 200, 30, T0 + 2000);
    assert_eq!(ui.tab(), Tab::Channels);
    tap(&mut ui, &mut n, 200, 30, T0 + 3000);
    assert_eq!(ui.tab(), Tab::Channels, "the active tab is a no-op");
    tap(&mut ui, &mut n, 10, 43, T0 + 4000);
    assert_eq!(ui.tab(), Tab::Home);
}

// 7 (the sample has 10 contacts, not 12: top 4 is still possible)
#[test]
fn dragging_a_list_snaps_to_rows_and_clamps_the_selection() {
    let (mut n, mut ui) = setup(b"o");
    assert_eq!(ui.lists[1].len(), 10);
    ui.lists[1].top = 4;
    ui.lists[1].sel = 4;
    // Down on the first drawn row selects position 4; 72 px down scrolls two rows back.
    drag(&mut ui, &mut n, (100, 50), (100, 122), T0, 200);
    let l = &ui.lists[1];
    assert_eq!(l.top, 2);
    assert!((2..=6).contains(&l.sel), "sel {}", l.sel);
    let sel = l.sel;
    ball(&mut ui, &mut n, 0, 1, T0 + 1000);
    assert_eq!(ui.lists[1].sel, sel + 1, "the trackball continues from sel");
}

// 7b: rows snap by truncation
#[test]
fn a_drag_shorter_than_a_row_does_not_scroll() {
    let (mut n, mut ui) = setup(b"o");
    drag(&mut ui, &mut n, (100, 100), (100, 66), T0, 100);
    assert_eq!(ui.lists[1].top, 0, "34 px is under one 36 px row");
    drag(&mut ui, &mut n, (100, 100), (100, 60), T0 + 1000, 100);
    assert_eq!(ui.lists[1].top, 1);
}

// 8
#[test]
fn dragging_past_the_end_clamps_to_the_last_window() {
    let (mut n, mut ui) = setup(b"o");
    ui.lists[1].top = 3;
    ui.lists[1].sel = 3;
    drag(&mut ui, &mut n, (100, 220), (100, 60), T0, 300);
    assert_eq!(ui.lists[1].top, 5, "n - 5");
    assert!(ui.lists[1].sel >= 5);
    drag(&mut ui, &mut n, (100, 60), (100, 220), T0 + 2000, 300);
    drag(&mut ui, &mut n, (100, 60), (100, 220), T0 + 4000, 300);
    assert_eq!(ui.lists[1].top, 0);
    assert!(ui.lists[1].sel < 5);
}

fn chat_with_history() -> (FakeNode, Ui) {
    let mut n = FakeNode::sample();
    for i in 0..100u32 {
        n.push_in(
            amelie(),
            "Am\u{e9}lie",
            "older text",
            SAMPLE_NOW - 100_000 + i,
            Route::Unknown,
            None,
        );
    }
    n.refresh_for_test();
    let mut ui = booted(&mut n);
    let _ = ui.take_dirty();
    for &k in b"c\r" {
        key(&mut ui, &mut n, k, T);
    }
    assert_eq!(ui.open_conversation(), Some(amelie()));
    (n, ui)
}

// 9
#[test]
fn dragging_the_chat_scrolls_loads_older_and_marks_read_at_the_bottom() {
    let (mut n, mut ui) = chat_with_history();
    let (loaded0, _) = ui.chat_state().expect("chat");
    // Pin first, so the arithmetic is simple.
    ui.chat_mut().expect("chat").scroll = 0;
    drag(&mut ui, &mut n, (100, 100), (100, 148), T0, 100);
    assert_eq!(
        ui.chat_state().expect("chat").1,
        3,
        "48 px = 3 rows of 16 px"
    );
    // Keep dragging toward older messages until another page was loaded.
    let mut t = T0 + 1000;
    for _ in 0..300 {
        if ui.chat_state().expect("chat").0 > loaded0 {
            break;
        }
        drag(&mut ui, &mut n, (100, 60), (100, 140), t, 100);
        t += 1000;
    }
    assert!(ui.chat_state().expect("chat").0 > loaded0, "load_older ran");
    // A message arrives while scrolled back, then the reader drags back to the newest.
    n.arrive(amelie(), "Am\u{e9}lie", "new one", SAMPLE_NOW + 5);
    ui.sync(&mut n, t);
    assert_eq!(ui.chat_ref().expect("chat").new_count, 1);
    assert_eq!(unread(&n, amelie()), 1);
    for _ in 0..400 {
        if ui.chat_state().expect("chat").1 == 0 {
            break;
        }
        t += 1000;
        drag(&mut ui, &mut n, (100, 140), (100, 60), t, 100);
    }
    assert_eq!(ui.chat_state().expect("chat").1, 0);
    assert_eq!(ui.chat_ref().expect("chat").new_count, 0);
    assert_eq!(unread(&n, amelie()), 0, "mark_read at the bottom");
}

#[test]
fn dragging_the_history_keeps_compose_focus() {
    let (mut n, mut ui) = chat_with_history();
    tap(&mut ui, &mut n, 160, 220, T0);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Compose);
    let before = ui.chat_state().expect("chat").1;
    drag(&mut ui, &mut n, (100, 100), (100, 148), T0 + 1000, 100);
    assert_eq!(ui.chat_state().expect("chat").1, before + 3);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Compose);
}

// 10
#[test]
fn tapping_a_message_opens_its_details_and_close_keeps_the_scroll() {
    let (mut n, mut ui) = setup(b"c");
    let hopper = n.convs[2].id;
    tap(&mut ui, &mut n, 100, 130, T0);
    assert_eq!(ui.open_conversation(), Some(hopper));
    let chat = ui.chat_ref().expect("chat");
    let scroll = chat.scroll;
    let y_of = |i: usize| {
        (VIEW.y..VIEW.y + VIEW.h)
            .find(|&y| chat.message_at(y) == Some(i))
            .expect("message on screen")
    };
    let first = chat.msgs[0].id;
    let y = y_of(0);
    assert!(chat.message_at(VIEW.y).is_none() || chat.message_at(VIEW.y) == Some(0));
    tap(&mut ui, &mut n, 150, y, T0 + 1000);
    assert!(ui.sheet_open());
    match ui.sheet_ref() {
        Some(Sheet::Message { msg, .. }) => assert_eq!(msg.id, first),
        other => panic!("{other:?}"),
    }
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Messages);
    let by = sheet_button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, by, T0 + 2000);
    assert!(!ui.sheet_open());
    assert_eq!(ui.chat_ref().expect("chat").scroll, scroll);
}

#[test]
fn the_gap_above_the_oldest_visible_row_is_inert() {
    let (mut n, mut ui) = setup(b"c");
    tap(&mut ui, &mut n, 100, 130, T0);
    let chat = ui.chat_ref().expect("chat");
    let top = (VIEW.y..VIEW.y + VIEW.h)
        .find(|&y| chat.message_at(y).is_some())
        .expect("a message");
    if top > VIEW.y {
        tap(&mut ui, &mut n, 150, VIEW.y + 1, T0 + 1000);
        assert!(!ui.sheet_open(), "the empty area above the history");
    }
}

// 11
#[test]
fn tapping_the_new_message_pill_jumps_to_the_newest_and_marks_read() {
    let (mut n, mut ui) = chat_with_history();
    drag(&mut ui, &mut n, (100, 100), (100, 148), T0, 100);
    assert!(ui.chat_state().expect("chat").1 > 0);
    n.arrive(amelie(), "Am\u{e9}lie", "fresh", SAMPLE_NOW + 5);
    ui.sync(&mut n, T0 + 500);
    let (r, _) = ui.chat_ref().expect("chat").pill().expect("pill");
    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
    assert_eq!(unread(&n, amelie()), 1);
    tap(&mut ui, &mut n, cx, cy, T0 + 1000);
    let chat = ui.chat_ref().expect("chat");
    assert_eq!((chat.scroll, chat.new_count), (0, 0));
    assert_eq!(unread(&n, amelie()), 0);
    assert!(!ui.sheet_open(), "the message under the pill is not opened");
}

#[test]
fn the_pill_target_grows_five_pixels_up_and_down() {
    let (mut n, mut ui) = chat_with_history();
    drag(&mut ui, &mut n, (100, 100), (100, 148), T0, 100);
    n.arrive(amelie(), "Am\u{e9}lie", "fresh", SAMPLE_NOW + 5);
    ui.sync(&mut n, T0 + 500);
    let chat = ui.chat_ref().expect("chat");
    let (r, _) = chat.pill().expect("pill");
    assert!(chat.pill_hit(r.x, r.y - 5));
    assert!(!chat.pill_hit(r.x, r.y - 6));
    assert!(chat.pill_hit(r.x, r.y + r.h - 1 + 5));
    assert!(!chat.pill_hit(r.x, r.y + r.h + 5));
    assert!(!chat.pill_hit(r.x - 1, r.y));
}

// 12
#[test]
fn tapping_compose_focuses_it_and_keys_type() {
    let (mut n, mut ui) = setup(b"c\r");
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Messages);
    tap(&mut ui, &mut n, 160, 220, T0);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Compose);
    key(&mut ui, &mut n, b'x', T0 + 500);
    assert_eq!(ui.chat_ref().expect("chat").compose, "x");
    tap(&mut ui, &mut n, 160, 237, T0 + 2000);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Compose);
}

// 13
#[test]
fn the_back_arrow_closes_the_chat_and_the_title_does_not() {
    let (mut n, mut ui) = setup(b"c\r");
    tap(&mut ui, &mut n, 150, 30, T0);
    assert!(tapped_open(&ui), "the title is inert");
    tap(&mut ui, &mut n, 20, 30, T0 + 1000);
    assert!(!tapped_open(&ui));
    assert_eq!(ui.tab(), Tab::Chats);
}

// 14
#[test]
fn advert_sheet_buttons_act_on_up_and_outside_cancels() {
    let (mut n, mut ui) = setup(b"a");
    assert!(ui.sheet_open());
    let flood = sheet_button_y(&ui, 1);
    let cancel = sheet_button_y(&ui, 2);
    touch(&mut ui, &mut n, 160, flood, TouchPhase::Down, T0);
    assert_eq!(
        ui.sheet_ref().expect("sheet").sel(),
        1,
        "Down only moves the highlight"
    );
    assert!(n.adverts.is_empty());
    touch(&mut ui, &mut n, 160, flood, TouchPhase::Up, T0 + 80);
    assert_eq!(n.adverts, [AdvertKind::Flood]);
    assert!(!ui.sheet_open());
    // Down on Flood, Up on Cancel: nothing.
    key(&mut ui, &mut n, b'a', T0 + 1000);
    touch(&mut ui, &mut n, 160, flood, TouchPhase::Down, T0 + 2000);
    touch(&mut ui, &mut n, 160, cancel, TouchPhase::Up, T0 + 2080);
    assert_eq!(n.adverts.len(), 1);
    assert!(ui.sheet_open());
    // The sheet body is inert.
    tap(&mut ui, &mut n, 160, 60, T0 + 3000);
    assert!(ui.sheet_open(), "the sheet body is inert");
    // Outside closes and sends nothing.
    tap(&mut ui, &mut n, 5, 100, T0 + 4000);
    assert!(!ui.sheet_open());
    assert_eq!(n.adverts.len(), 1);
}

#[test]
fn the_sheet_swallows_touches_meant_for_the_screen_under_it() {
    let (mut n, mut ui) = setup(b"a");
    // A tab, which would switch the screen if the sheet were not modal.
    tap(&mut ui, &mut n, 160, 30, T0);
    assert_eq!(ui.tab(), Tab::Home);
    assert!(
        !ui.sheet_open(),
        "outside the sheet cancels it, nothing else happens"
    );
}

// 15
#[test]
fn tapping_a_repeater_contact_shows_details_and_outside_closes() {
    let (mut n, mut ui) = setup(b"o");
    tap(&mut ui, &mut n, 100, 60, T0);
    assert!(matches!(ui.sheet_ref(), Some(Sheet::Contact { .. })));
    tap(&mut ui, &mut n, 5, 100, T0 + 1000);
    assert!(!ui.sheet_open());
}

// 16
#[test]
fn the_toast_opens_its_chat_or_dismisses_and_guards_against_stray_taps() {
    // With a conversation: tap opens it.
    let (mut n, mut ui) = setup(b"");
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T0);
    assert!(ui.toast_open());
    tap(&mut ui, &mut n, 160, 30, T0 + 1000);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    assert!(!ui.toast_open());
    // Without: tap dismisses.
    let (mut n, mut ui) = setup(b"");
    n.events
        .push_back(NodeEvent::AdvertDone(Err(SendError::Busy)));
    ui.sync(&mut n, T0);
    assert!(ui.toast_open());
    tap(&mut ui, &mut n, 160, 30, T0 + 1000);
    assert!(!ui.toast_open());
    assert!(!tapped_open(&ui));
    // A Down 100 ms after it appeared is swallowed.
    let (mut n, mut ui) = setup(b"");
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T0);
    tap(&mut ui, &mut n, 160, 30, T0 + 100);
    assert!(ui.toast_open() && !tapped_open(&ui));
    // Down outside dismisses it and the gesture goes on to act (Home row 0 opens Chats).
    tap(&mut ui, &mut n, 100, 110, T0 + 1000);
    assert!(!ui.toast_open());
    assert_eq!(ui.tab(), Tab::Chats);
}

// 17
#[test]
fn only_the_pin_row_reveals_the_pin_and_info_drags_by_20_px() {
    let (mut n, mut ui) = setup(b"i");
    let pin = ui
        .info_rows
        .iter()
        .position(|r| r.label == "PIN")
        .expect("PIN row");
    ui.info_top = pin.saturating_sub(3);
    let row_y = |ui: &Ui, i: usize| 44 + (i - ui.info_top) as u16 * 20 + 10;
    // A neighbour row (further than 4 px away) never reveals.
    let y = row_y(&ui, pin - 1);
    tap(&mut ui, &mut n, 100, y - 5, T0);
    assert_ne!(ui.next_deadline(), Some(T0 + 80 + PIN_REVEAL_MS));
    // The PIN row does, and 4 px outside it still counts.
    let y = row_y(&ui, pin);
    tap(&mut ui, &mut n, 100, y, T0 + 1000);
    assert_eq!(ui.next_deadline(), Some(T0 + 1080 + PIN_REVEAL_MS));
    ui.tick(&mut n, T0 + 1080 + PIN_REVEAL_MS);
    let y = row_y(&ui, pin) + 10 + 3;
    tap(&mut ui, &mut n, 100, y, T0 + 20_000);
    assert_eq!(ui.next_deadline(), Some(T0 + 20_080 + PIN_REVEAL_MS));
    // Drag: one row per 20 px.
    ui.info_top = 0;
    drag(&mut ui, &mut n, (100, 150), (100, 130), T0 + 40_000, 100);
    assert_eq!(ui.info_top, 1);
    drag(&mut ui, &mut n, (100, 130), (100, 170), T0 + 41_000, 100);
    assert_eq!(ui.info_top, 0);
    drag(&mut ui, &mut n, (100, 130), (100, 190), T0 + 42_000, 100);
    assert_eq!(ui.info_top, 0, "clamped at the top");
}

// 18
#[test]
fn a_touch_after_the_screen_timeout_only_wakes() {
    let (mut n, mut ui) = setup(b"");
    ui.tick(&mut n, T + SCREEN_TIMEOUT_MS);
    assert!(!ui.screen_on());
    let _ = ui.take_dirty();
    let t = T + SCREEN_TIMEOUT_MS + 1000;
    touch(&mut ui, &mut n, 160, 30, TouchPhase::Down, t);
    assert!(ui.screen_on());
    touch(&mut ui, &mut n, 160, 30, TouchPhase::Up, t + 80);
    assert_eq!(
        ui.tab(),
        Tab::Home,
        "the waking gesture is swallowed through Up"
    );
    tap(&mut ui, &mut n, 160, 30, t + 1000);
    assert_eq!(ui.tab(), Tab::Contacts);
}

#[test]
fn a_stray_up_or_move_does_not_wake_a_dark_screen() {
    let (mut n, mut ui) = setup(b"");
    ui.tick(&mut n, T + SCREEN_TIMEOUT_MS);
    touch(
        &mut ui,
        &mut n,
        160,
        30,
        TouchPhase::Move,
        T + SCREEN_TIMEOUT_MS + 1,
    );
    touch(
        &mut ui,
        &mut n,
        160,
        30,
        TouchPhase::Up,
        T + SCREEN_TIMEOUT_MS + 2,
    );
    assert!(!ui.screen_on());
}

// 19
#[test]
fn palm_and_edge_touches_are_ignored() {
    let (mut n, mut ui) = setup(b"c\r");
    // y >= 238, x < 2, x > 317.
    for (x, y) in [(160, 239), (160, 238), (1, 220), (318, 220)] {
        tap(&mut ui, &mut n, x, y, T0);
        assert_eq!(
            ui.chat_ref().expect("chat").focus,
            Focus::Messages,
            "{x},{y}"
        );
    }
    // A Down within 250 ms after a key is ignored; after 300 ms it focuses compose.
    key(&mut ui, &mut n, b'q', T0 + 1000);
    ui.chat_mut().expect("chat").focus = Focus::Messages;
    tap(&mut ui, &mut n, 160, 220, T0 + 1100);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Messages);
    ball(&mut ui, &mut n, 0, 0, T0 + 2000);
    tap(&mut ui, &mut n, 160, 220, T0 + 2249);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Messages);
    tap(&mut ui, &mut n, 160, 220, T0 + 2300);
    assert_eq!(ui.chat_ref().expect("chat").focus, Focus::Compose);
}

#[test]
fn a_jump_of_more_than_60_px_cancels_the_gesture() {
    let (mut n, mut ui) = setup(b"o");
    touch(&mut ui, &mut n, 100, 60, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Move, T0 + 20);
    touch(&mut ui, &mut n, 100, 60, TouchPhase::Up, T0 + 60);
    assert_eq!(ui.lists[1].top, 0);
    assert!(!ui.sheet_open(), "no tap after a jump");
    // Exactly 60 px in one sample is still fine.
    touch(&mut ui, &mut n, 100, 60, TouchPhase::Down, T0 + 1000);
    touch(&mut ui, &mut n, 100, 120, TouchPhase::Move, T0 + 1020);
    touch(&mut ui, &mut n, 100, 160, TouchPhase::Move, T0 + 1040);
    touch(&mut ui, &mut n, 100, 160, TouchPhase::Up, T0 + 1060);
    assert_eq!(ui.lists[1].top, 0, "dragged down at the top: no change");
}

#[test]
fn a_key_event_cancels_the_gesture_and_a_second_down_replaces_it() {
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0);
    key(&mut ui, &mut n, b'x', T0 + 10);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Up, T0 + 80);
    assert!(!tapped_open(&ui), "the key cancelled it");
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 60, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0 + 30);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Up, T0 + 80);
    assert!(tapped_open(&ui), "the second Down replaced the first");
}

#[test]
fn horizontal_movement_cancels_even_when_it_returns() {
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 140, 132, TouchPhase::Move, T0 + 30);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Move, T0 + 60);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Up, T0 + 90);
    assert!(!tapped_open(&ui));
    assert_eq!(ui.lists[0].top, 0);
}

#[test]
fn a_drag_that_returns_to_its_start_is_still_a_drag() {
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 100, 160, TouchPhase::Move, T0 + 30);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Move, T0 + 60);
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Up, T0 + 90);
    assert!(!tapped_open(&ui));
}

// 20
#[test]
fn a_toast_arriving_between_down_and_up_cancels() {
    let (mut n, mut ui) = setup(b"c");
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Down, T0);
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T0 + 40);
    assert!(ui.toast_open());
    touch(&mut ui, &mut n, 100, 130, TouchPhase::Up, T0 + 80);
    assert!(!tapped_open(&ui));
    assert!(ui.toast_open());
}

#[test]
fn a_toast_expiring_between_down_and_up_cancels() {
    let (mut n, mut ui) = setup(b"c");
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T0);
    // Down on the toast (after its guard time), which then runs out before Up.
    touch(&mut ui, &mut n, 160, 30, TouchPhase::Down, T0 + 3900);
    ui.tick(&mut n, T0 + 4000);
    assert!(!ui.toast_open());
    touch(&mut ui, &mut n, 160, 30, TouchPhase::Up, T0 + 4050);
    assert!(!tapped_open(&ui));
}

// 21
#[test]
fn touches_on_inert_areas_dirty_nothing_and_schedule_nothing() {
    let (mut n, mut ui) = setup(b"");
    let before = ui.next_deadline();
    // Status bar, last heard, title, hint bar, below the content.
    for (i, (x, y)) in [(100u16, 5u16), (100, 180), (100, 60), (100, 232), (100, 90)]
        .into_iter()
        .enumerate()
    {
        tap(&mut ui, &mut n, x, y, T0 + i as u32 * 1000);
        assert!(ui.take_dirty().is_empty(), "{x},{y}");
    }
    // The active tab, inside a list's blank area and the chat header.
    tap(&mut ui, &mut n, 30, 30, T0 + 10_000);
    assert!(ui.take_dirty().is_empty());
    key(&mut ui, &mut n, b'c', T0 + 11_000);
    key(&mut ui, &mut n, b'\r', T0 + 11_000);
    let _ = ui.take_dirty();
    tap(&mut ui, &mut n, 150, 30, T0 + 12_000);
    tap(&mut ui, &mut n, 150, 5, T0 + 13_000);
    assert!(ui.take_dirty().is_empty(), "chat header and status bar");
    // A drag that can scroll nowhere (Home) leaves nothing to redraw either.
    let (mut n, mut ui) = setup(b"");
    drag(&mut ui, &mut n, (100, 100), (100, 60), T0, 100);
    assert!(ui.take_dirty().is_empty());
    assert!(before.is_some());
    // No timers added by touch: only the screen timeout and the minute clock remain.
    assert!(
        ui.next_deadline()
            .is_some_and(|d| d.wrapping_sub(T0) <= SCREEN_TIMEOUT_MS + 1000)
    );
}

#[test]
fn hit_targets_stay_inside_the_painted_geometry_constants() {
    // The tab strip and the toast band share one source with the painting code.
    assert_eq!(crate::theme::TABS_HIT.bottom(), TABS.bottom());
    assert_eq!(crate::screens::overlay::TOAST_HIT.bottom(), 48);
    assert_eq!(crate::screens::chat::COMPOSE_HIT.bottom(), 238);
    assert!(CONTENT.contains(10, 44));
}

#[test]
fn touch_events_are_plain_data() {
    let e = InputEvent::Touch {
        x: 1,
        y: 2,
        phase: TouchPhase::Up,
    };
    let f = e;
    assert_eq!(e, f);
    let v: Vec<TouchPhase> = std::vec![TouchPhase::Down, TouchPhase::Move, TouchPhase::Up];
    assert_eq!(v.len(), 3);
}
