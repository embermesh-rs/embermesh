//! Touch behaviour of the COARSE UI: the gesture rules, hit targets (tiles, strip, back
//! targets, pills, rows), focus, edge cases and the no-redraw rules.

use std::vec::Vec;

use crate::app::{HomeFocus, PIN_REVEAL_MS, SCREEN_TIMEOUT_MS, Screen, Section, Ui};
use crate::geom::Rect;
use crate::input::{InputEvent, TouchPhase};
use crate::model::*;
use crate::screens::chat::{Focus, VIEW};
use crate::screens::home;
use crate::screens::overlay::{Sheet, SheetHit};
use crate::screens::radio;
use crate::screens::section;
use crate::screens::settings;
use crate::sim::*;
use crate::theme::{BACK_HIT, CONTENT, HEADER};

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

fn center(r: Rect) -> (u16, u16) {
    (r.x + r.w / 2, r.y + r.h / 2)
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
fn down_on_one_tile_up_on_another_does_not_open() {
    let (mut n, mut ui) = setup(b"");
    let (x0, y0) = center(home::tile_rect(0));
    let (x1, _) = center(home::tile_rect(1));
    touch(&mut ui, &mut n, x0, y0, TouchPhase::Down, T0);
    assert_eq!(
        ui.home_focus(),
        HomeFocus::Tile(0),
        "Down only moves the focus"
    );
    touch(&mut ui, &mut n, x1.min(x0 + 9), y0, TouchPhase::Up, T0 + 80);
    assert_eq!(ui.section(), Some(Section::Chats), "+9 px is still a tap");
    let (mut n, mut ui) = setup(b"");
    touch(&mut ui, &mut n, 100, y0, TouchPhase::Down, T0);
    touch(&mut ui, &mut n, 108, y0, TouchPhase::Up, T0 + 80);
    assert_eq!(ui.screen(), Screen::Home, "Up in the gap is off the tile");
}

// 6
#[test]
fn the_back_target_is_28_px_and_grows_into_the_status_bar() {
    for (x, y, back) in [
        (20, 30, true),
        (20, 18, true),
        (20, 16, true),
        (79, 43, true),
        (20, 15, false),
        (20, 8, false),
        (81, 30, false),
    ] {
        let (mut n, mut ui) = setup(b"c");
        tap(&mut ui, &mut n, x, y, T0);
        assert_eq!(
            ui.screen() == Screen::Home,
            back,
            "{x},{y}: back {back}, got {:?}",
            ui.screen()
        );
    }
    assert!(BACK_HIT.h >= 28 && BACK_HIT.bottom() == HEADER.bottom());
}

#[test]
fn every_section_has_a_back_target() {
    for s in Section::ALL {
        let (mut n, mut ui) = setup(&[s.hotkey()]);
        assert_eq!(ui.section(), Some(s));
        tap(&mut ui, &mut n, 30, 30, T0);
        assert_eq!(ui.screen(), Screen::Home, "{s:?}");
        assert_eq!(ui.home_focus(), HomeFocus::Tile(s.index()));
    }
    // Inside a page the target goes one step back.
    let (mut n, mut ui) = setup(b"e\r");
    assert!(ui.settings_page.is_some());
    tap(&mut ui, &mut n, 30, 30, T0);
    assert_eq!(
        (ui.section(), ui.settings_page),
        (Some(Section::Settings), None)
    );
    let (mut n, mut ui) = setup(b"rp");
    tap(&mut ui, &mut n, 30, 30, T0);
    assert_eq!(ui.section(), Some(Section::Radio));
    assert!(!ui.radio.packets);
}

#[test]
fn tapping_a_filter_pill_chooses_it() {
    let (mut n, mut ui) = setup(b"c");
    let labels = crate::screens::lists::kinds(Section::Chats);
    for i in [2usize, 1, 0] {
        let r = section::pill_hit(labels, i).expect("pill");
        // The top of the target, in the status bar band, still counts.
        tap(&mut ui, &mut n, r.x + r.w / 2, r.y, T0 + i as u32 * 1000);
        assert_eq!(ui.lists[0].kind, i);
    }
    // Between the title and the pills nothing happens.
    tap(&mut ui, &mut n, 120, 30, T0 + 5000);
    assert_eq!(ui.section(), Some(Section::Chats));
    let (mut n, mut ui) = setup(b"o");
    let r = section::pill_hit(crate::screens::lists::kinds(Section::Contacts), 1).expect("pill");
    let (x, y) = center(r);
    tap(&mut ui, &mut n, x, y, T0);
    assert_eq!(ui.lists[1].kind, 1);
    assert!(
        ui.lists[1]
            .visible
            .iter()
            .all(|&i| ui.contacts[i as usize].kind == ContactKind::Repeater)
    );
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
    let by = sheet_button_y(&ui, 1);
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
    assert_eq!(ui.section(), Some(Section::Chats));
}

// 14
#[test]
fn advert_sheet_buttons_act_on_up_and_outside_cancels() {
    let (mut n, mut ui) = setup(b"ra");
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
    let (mut n, mut ui) = setup(b"ra");
    // The back target, which would leave Radio if the sheet were not modal.
    tap(&mut ui, &mut n, 20, 30, T0);
    assert_eq!(ui.section(), Some(Section::Radio));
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
    // Down outside dismisses it and the gesture goes on to act (the Chats tile, below the toast).
    tap(&mut ui, &mut n, 50, 65, T0 + 1000);
    assert!(!ui.toast_open());
    assert_eq!(ui.section(), Some(Section::Chats));
}

#[test]
fn a_tap_on_the_toast_leaves_a_half_typed_message_alone() {
    let (mut n, mut ui) = setup(b"c");
    key(&mut ui, &mut n, 13, T);
    let open = ui.open_conversation().expect("a chat");
    let dm = |c: &&ConvSummary| c.id != open && matches!(c.id, ConvId::Dm(_));
    let other = n.convs.iter().find(dm).expect("another chat").id;
    type_str(&mut ui, &mut n, "see you at nine", T);
    n.arrive(other, "Other", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T0);
    // The right side, and the left side over the chat's back target.
    for (x, at) in [(160, T0 + 1000), (20, T0 + 3000)] {
        assert!(ui.toast_open());
        tap(&mut ui, &mut n, x, 30, at);
        assert_eq!(ui.open_conversation(), Some(open), "x {x}");
        assert_eq!(ui.chat_ref().unwrap().compose, "see you at nine");
        assert!(!ui.toast_open(), "the tap dismissed it");
        n.arrive(other, "Other", "ping", SAMPLE_NOW + 2);
        ui.sync(&mut n, at + 500);
    }
    // With an empty field the tap opens the chat, as before.
    ui.chat_mut().unwrap().compose.clear();
    ui.chat_mut().unwrap().cursor = 0;
    tap(&mut ui, &mut n, 160, 30, T0 + 5000);
    assert_eq!(ui.open_conversation(), Some(other));
}

// 17
#[test]
fn only_the_show_pin_row_reveals_the_pin_and_pages_drag_by_20_px() {
    let (mut n, mut ui) = setup(b"e");
    let (x, y) = center(settings::menu_row(2));
    tap(&mut ui, &mut n, x, y, T0);
    assert_eq!(ui.settings_page, Some(settings::Page::Bluetooth));
    let area = settings::rows_area(settings::Page::Bluetooth);
    let rect_of = |ui: &Ui, kind: settings::Kind| {
        settings::layout(&ui.info_rows, ui.info_top, area)
            .into_iter()
            .find(|&(i, _)| ui.info_rows[i].kind == kind)
            .map(|(_, r)| r)
            .expect("row on screen")
    };
    let show = rect_of(&ui, settings::Kind::ShowPin);
    assert!(show.h >= 28, "a 28 px target");
    // The PIN row opens the PIN editor, not the reveal.
    let pin = rect_of(&ui, settings::Kind::Setting(SettingId::BlePin));
    let (px, py) = center(pin);
    tap(&mut ui, &mut n, px, py, T0 + 1000);
    assert_ne!(ui.next_deadline(), Some(T0 + 1080 + PIN_REVEAL_MS));
    assert!(ui.editor().is_some());
    tap(&mut ui, &mut n, 30, 30, T0 + 1500);
    assert!(ui.editor().is_none());
    // Show PIN does, from its top to its bottom pixel.
    tap(&mut ui, &mut n, 100, show.y, T0 + 2000);
    assert_eq!(ui.next_deadline(), Some(T0 + 2080 + PIN_REVEAL_MS));
    ui.tick(&mut n, T0 + 2080 + PIN_REVEAL_MS);
    tap(&mut ui, &mut n, 100, show.y + show.h - 1, T0 + 20_000);
    assert_eq!(ui.next_deadline(), Some(T0 + 20_080 + PIN_REVEAL_MS));
    // Drag: one row per 20 px, on a page long enough to scroll (Keys).
    tap(&mut ui, &mut n, 30, 30, T0 + 30_000);
    let keys = ui
        .menu
        .iter()
        .position(|e| *e == settings::Entry::Page(settings::Page::Keys))
        .expect("Keys");
    while keys >= ui.menu_top + settings::MENU_ROWS {
        drag(&mut ui, &mut n, (160, 200), (160, 170), T0 + 30_500, 100);
    }
    let (x, y) = center(settings::menu_row(keys - ui.menu_top));
    tap(&mut ui, &mut n, x, y, T0 + 31_000);
    assert_eq!(ui.settings_page, Some(settings::Page::Keys));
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
        ui.screen(),
        Screen::Home,
        "the waking gesture is swallowed through Up"
    );
    tap(&mut ui, &mut n, 160, 30, t + 1000);
    assert_eq!(ui.section(), Some(Section::Contacts), "the Contacts tile");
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
    // Status bar, hint bar, the gaps between tiles and above the strip.
    for (i, (x, y)) in [(100u16, 5u16), (100, 232), (107, 50), (100, 142), (160, 22)]
        .into_iter()
        .enumerate()
    {
        tap(&mut ui, &mut n, x, y, T0 + i as u32 * 1000);
        assert!(ui.take_dirty().is_empty(), "{x},{y}");
    }
    // A section title, the Apps page below its rows and the chat header.
    key(&mut ui, &mut n, b'c', T0 + 9_000);
    let _ = ui.take_dirty();
    tap(&mut ui, &mut n, 120, 30, T0 + 10_000);
    assert!(ui.take_dirty().is_empty());
    key(&mut ui, &mut n, 8, T0 + 10_500);
    key(&mut ui, &mut n, b'a', T0 + 10_600);
    let _ = ui.take_dirty();
    tap(&mut ui, &mut n, 160, 120, T0 + 11_000);
    assert!(ui.take_dirty().is_empty(), "the Apps page");
    key(&mut ui, &mut n, 8, T0 + 11_500);
    key(&mut ui, &mut n, b'c', T0 + 11_600);
    key(&mut ui, &mut n, b'\r', T0 + 11_600);
    let _ = ui.take_dirty();
    tap(&mut ui, &mut n, 150, 30, T0 + 12_000);
    tap(&mut ui, &mut n, 150, 5, T0 + 13_000);
    assert!(ui.take_dirty().is_empty(), "chat header and status bar");
    // A drag that can scroll nowhere (Home) leaves nothing to redraw either.
    let (mut n, mut ui) = setup(b"");
    drag(&mut ui, &mut n, (107, 100), (107, 60), T0, 100);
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
    // The header band and the toast band share one source with the painting code.
    assert_eq!(crate::theme::HEADER_HIT.bottom(), HEADER.bottom());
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

// ---- COARSE UI home by touch --------------------------------------------------------------------

#[test]
fn coarse_ui_home_tapping_a_tile_opens_its_section() {
    for s in Section::ALL {
        let (mut n, mut ui) = setup(b"");
        let r = home::tile_rect(s.index());
        // Corners count: the whole tile is the target.
        for (i, (x, y)) in [center(r), (r.x, r.y), (r.x + r.w - 1, r.y + r.h - 1)]
            .into_iter()
            .enumerate()
        {
            tap(&mut ui, &mut n, x, y, T0 + i as u32 * 1000);
            assert_eq!(ui.section(), Some(s), "{s:?} at {x},{y}");
            tap(&mut ui, &mut n, 30, 30, T0 + i as u32 * 1000 + 500);
            assert_eq!(ui.screen(), Screen::Home);
        }
    }
}

#[test]
fn pressing_a_tile_moves_the_focus_and_sliding_off_cancels() {
    let (mut n, mut ui) = setup(b"");
    let (x, y) = center(home::tile_rect(4));
    touch(&mut ui, &mut n, x, y, TouchPhase::Down, T0);
    assert_eq!(ui.home_focus(), HomeFocus::Tile(4));
    touch(&mut ui, &mut n, x + 40, y, TouchPhase::Move, T0 + 30);
    touch(&mut ui, &mut n, x + 40, y, TouchPhase::Up, T0 + 60);
    assert_eq!(ui.screen(), Screen::Home);
    // The trackball goes on from where the finger left the focus.
    ball(&mut ui, &mut n, 0, -1, T0 + 1000);
    assert_eq!(ui.home_focus(), HomeFocus::Tile(1));
}

#[test]
fn tapping_a_strip_row_opens_its_chat_or_details() {
    let (mut n, mut ui) = setup(b"");
    let items = home::strip_items(&ui);
    assert_eq!(items[1].conv, Some(amelie()));
    let (x, y) = center(home::strip_row_rect(1));
    tap(&mut ui, &mut n, x, y, T0);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    tap(&mut ui, &mut n, 20, 30, T0 + 1000);
    assert_eq!(ui.screen(), Screen::Home, "back from the chat to Home");
    assert_eq!(ui.home_focus(), HomeFocus::Strip(1));
    // Row 0 is a heard repeater: its details.
    let (x, y) = center(home::strip_row_rect(0));
    tap(&mut ui, &mut n, x, y, T0 + 2000);
    assert!(matches!(ui.sheet_ref(), Some(Sheet::Contact { .. })));
    // Below the last row there is nothing.
    let (mut e, mut ui) = (FakeNode::empty(), {
        let mut e = FakeNode::empty();
        let mut ui = booted(&mut e);
        let _ = ui.take_dirty();
        ui
    });
    let (x, y) = center(home::strip_row_rect(0));
    tap(&mut ui, &mut e, x, y, T0);
    assert!(ui.open_conversation().is_none() && !ui.sheet_open());
}

#[test]
fn during_a_quick_reply_only_its_row_reacts_and_opens_the_full_chat() {
    let (mut n, mut ui) = setup(b"");
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    type_str(&mut ui, &mut n, "hi", T);
    assert_eq!(ui.quick_reply_target(), Some(amelie()));
    // Tiles and the field are inert while typing.
    let (x, y) = center(home::tile_rect(0));
    tap(&mut ui, &mut n, x, y, T0);
    let (x, y) = center(home::QUICK_FIELD);
    tap(&mut ui, &mut n, x, y, T0 + 1000);
    assert_eq!(ui.screen(), Screen::Home);
    assert_eq!(ui.quick_reply_target(), Some(amelie()));
    // A toast that pops up is not a target either.
    n.arrive(ConvId::Channel(1), "Ola", "gate", SAMPLE_NOW + 5);
    ui.sync(&mut n, T0 + 2000);
    assert!(ui.toast_open());
    tap(&mut ui, &mut n, 160, 30, T0 + 3000);
    assert_eq!(ui.open_conversation(), None);
    // The row being answered opens the chat with the draft.
    let (x, y) = center(home::strip_row_rect(0));
    tap(&mut ui, &mut n, x, y, T0 + 4000);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    assert_eq!(ui.chat_ref().expect("chat").compose, "hi");
}

#[test]
fn a_strip_tap_is_cancelled_when_the_strip_re_sorts_under_the_finger() {
    let (mut n, mut ui) = setup(b"");
    let (x, y) = center(home::strip_row_rect(1));
    assert_eq!(home::strip_items(&ui)[1].conv, Some(amelie()));
    touch(&mut ui, &mut n, x, y, TouchPhase::Down, T0);
    // The strip re-sorts while the finger is down: another item is under it now.
    let newest = home::strip_items(&ui)[2].conv;
    for c in ui.convs.iter_mut().filter(|c| Some(c.id) == newest) {
        c.last_time = u32::MAX;
    }
    assert_ne!(
        home::strip_items(&ui).get(1).and_then(|i| i.conv),
        Some(amelie())
    );
    touch(&mut ui, &mut n, x, y, TouchPhase::Up, T0 + 80);
    assert_eq!(ui.open_conversation(), None, "the tap is cancelled");
    assert!(!ui.sheet_open());
    // Without a re-sort the same tap opens its row.
    let (mut n, mut ui) = setup(b"");
    tap(&mut ui, &mut n, x, y, T0);
    assert_eq!(ui.open_conversation(), Some(amelie()));
}

#[test]
fn tapping_settings_rows_and_radio_actions() {
    let (mut n, mut ui) = setup(b"e");
    let entries = ui.menu.clone();
    for (i, e) in entries.into_iter().enumerate() {
        // Scroll the menu so the entry is on screen (drag up a row at a time).
        while i >= ui.menu_top + settings::MENU_ROWS {
            drag(
                &mut ui,
                &mut n,
                (160, 200),
                (160, 170),
                T0 + i as u32 * 2000,
                100,
            );
        }
        let (x, y) = center(settings::menu_row(i - ui.menu_top));
        tap(&mut ui, &mut n, x, y, T0 + i as u32 * 2000 + 500);
        match e {
            settings::Entry::Page(settings::Page::Storage) => assert!(ui.storage_open()),
            settings::Entry::Page(p) => assert_eq!(ui.settings_page, Some(p)),
            settings::Entry::Restart(_) => unreachable!(),
        }
        tap(&mut ui, &mut n, 30, 30, T0 + i as u32 * 2000 + 1000);
        assert_eq!(ui.section(), Some(Section::Settings));
    }
    let (mut n, mut ui) = setup(b"r");
    let (x, y) = center(radio::action_rect(0));
    tap(&mut ui, &mut n, x, y, T0);
    assert!(matches!(ui.sheet_ref(), Some(Sheet::Advert { .. })));
    tap(&mut ui, &mut n, 5, 100, T0 + 1000);
    let (x, y) = center(radio::action_rect(1));
    tap(&mut ui, &mut n, x, y, T0 + 2000);
    assert!(ui.radio.packets);
    // The packet log drags by 16 px rows.
    drag(&mut ui, &mut n, (160, 200), (160, 168), T0 + 3000, 100);
    assert_eq!(ui.radio.top, 0, "10 packets fit: nothing to scroll");
    // While the radio starts, Send advert is no target.
    let mut s = FakeNode::starting();
    let mut ui = booted(&mut s);
    key(&mut ui, &mut s, b'r', T);
    let (x, y) = center(radio::action_rect(0));
    tap(&mut ui, &mut s, x, y, T0);
    assert!(!ui.sheet_open());
}

#[test]
fn the_packet_log_scrolls_by_drag() {
    let mut n = FakeNode::sample();
    for i in 0..30u32 {
        n.log_packet(PacketInfo {
            time: Some(SAMPLE_NOW + i),
            kind: PacketKind::Ack,
            from: Name::new(),
            hops: 0,
            snr_x4: None,
            rssi_dbm: None,
        });
    }
    let mut ui = booted(&mut n);
    for &k in b"rp" {
        key(&mut ui, &mut n, k, T);
    }
    drag(&mut ui, &mut n, (160, 200), (160, 168), T0, 100);
    assert_eq!(ui.radio.top, 2, "32 px = two rows");
    drag(&mut ui, &mut n, (160, 80), (160, 230), T0 + 1000, 200);
    assert_eq!(ui.radio.top, 0);
}

#[test]
fn a_touch_during_the_splash_only_ends_it() {
    let mut n = FakeNode::sample();
    let mut ui = Ui::new();
    ui.sync(&mut n, 100);
    assert!(ui.splash_open());
    let (x, y) = center(home::tile_rect(0));
    touch(&mut ui, &mut n, x, y, TouchPhase::Move, 150);
    touch(&mut ui, &mut n, x, y, TouchPhase::Up, 160);
    assert!(ui.splash_open(), "a stray Move or Up does nothing");
    tap(&mut ui, &mut n, x, y, 200);
    assert!(!ui.splash_open());
    assert_eq!(ui.screen(), Screen::Home);
}
