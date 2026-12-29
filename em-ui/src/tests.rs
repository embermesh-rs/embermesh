//! Behaviour tests of the COARSE UI: rendering contract, dirty rectangles, navigation, the
//! traffic strip and quick reply, the splash, snapshots.

use std::path::PathBuf;
use std::string::{String, ToString};
use std::vec::Vec;

use crate::app::{
    HomeFocus, PIN_REVEAL_MS, SCREEN_TIMEOUT_MS, SPLASH_MAX_MS, SPLASH_MIN_MS, Screen, Section, Ui,
};
use crate::dirty::{DirtyList, StripPlan};
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::screens::chat::{COMPOSE, Focus};
use crate::screens::home::{self, QUICK_FIELD, StripKind};
use crate::screens::overlay::{Sheet, TOAST};
use crate::screens::radio;
use crate::screens::settings::{self, Entry, Kind, Page};
use crate::sim::*;
use crate::{STRIP_PIXELS, theme};

const T: u32 = 2000;

fn contained(d: &DirtyList, area: Rect) -> bool {
    d.rects().iter().all(|r| r.union(&area) == area)
}

fn settled(n: &mut FakeNode) -> Ui {
    let mut ui = booted(n);
    let _ = ui.take_dirty();
    ui
}

fn amelie() -> ConvId {
    ConvId::Dm(SAMPLE_PREFIX_AMELIE)
}

/// A direct chat other than `open`.
fn other_dm(n: &FakeNode, open: ConvId) -> ConvId {
    let dm = |c: &&ConvSummary| c.id != open && matches!(c.id, ConvId::Dm(_));
    n.convs.iter().find(dm).expect("another chat").id
}

/// Moves the Home focus to strip row `k` from the first tile.
fn to_strip(ui: &mut Ui, n: &mut FakeNode, k: usize) {
    for _ in 0..k + 2 {
        ball(ui, n, 0, 1, T);
    }
    assert_eq!(ui.home_focus(), HomeFocus::Strip(k));
}

/// The strip row of a conversation.
fn strip_row_of(ui: &Ui, conv: ConvId) -> usize {
    home::strip_items(ui)
        .iter()
        .position(|i| i.conv == Some(conv))
        .expect("conversation in the strip")
}

/// The rectangles of the cells that differ between two refreshes (by rectangle and hash).
fn changed_cells(before: &[crate::paint::Cell], after: &[crate::paint::Cell]) -> Vec<Rect> {
    let mut v: Vec<Rect> = after
        .iter()
        .filter(|c| !before.contains(c))
        .map(|c| c.rect)
        .collect();
    v.extend(before.iter().filter(|c| !after.contains(c)).map(|c| c.rect));
    v
}

// ---- rendering contract ------------------------------------------------------------------------

#[test]
fn strips_render_identically_to_the_full_canvas_for_every_screen() {
    for (name, ui) in scenarios() {
        let full = render_full(&ui);
        for max in [STRIP_PIXELS, 1920, 1000, 320, 1] {
            let strips = render_via_strips(&ui, max);
            assert!(
                full == strips,
                "{name}: strips of {max} px differ from the full canvas"
            );
        }
    }
}

#[test]
fn drawing_only_touches_the_canvas_area() {
    // A canvas covering part of the screen must leave a sentinel border untouched.
    for (name, ui) in scenarios() {
        let area = Rect::new(37, 53, 101, 67);
        let mut buf = std::vec![0xAAu8; area.area() as usize * 2];
        let mut c = crate::Canvas::new(area, &mut buf);
        ui.draw(&mut c);
        let full = render_full(&ui);
        for y in 0..area.h as usize {
            for x in 0..area.w as usize {
                let s = (y * area.w as usize + x) * 2;
                let f = ((area.y as usize + y) * 320 + area.x as usize + x) * 2;
                assert_eq!(buf[s..s + 2], full[f..f + 2], "{name} at {x},{y}");
            }
        }
    }
}

#[test]
fn every_screen_paints_every_pixel() {
    // The backdrop covers the screen, so no pixel stays at the buffer's initial value.
    for (name, ui) in scenarios() {
        let mut buf = std::vec![0u8; 320 * 240 * 2];
        let mut c = crate::Canvas::new(Rect::SCREEN, &mut buf);
        ui.draw(&mut c);
        let bg = theme::BG;
        let mut non_bg = 0;
        for y in 0..240 {
            for x in 0..320 {
                if c.pixel(x, y) != bg {
                    non_bg += 1;
                }
            }
        }
        assert!(non_bg > 500, "{name} looks empty");
    }
}

// ---- dirty rectangles ----------------------------------------------------------------------------

#[test]
fn idle_produces_no_dirty_rects() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    for t in [1500, 5000, 20_000, 40_000] {
        ui.tick(&mut n, t);
        assert!(ui.take_dirty().is_empty(), "tick at {t}");
        ui.sync(&mut n, t);
        assert!(ui.take_dirty().is_empty(), "sync at {t}");
    }
    // Same in every section and in a chat.
    for b in *b"coarse" {
        let mut ui = settled(&mut n);
        key(&mut ui, &mut n, b, T);
        let _ = ui.take_dirty();
        ui.tick(&mut n, 10_000);
        ui.sync(&mut n, 10_000);
        assert!(ui.take_dirty().is_empty(), "section {}", b as char);
    }
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    let _ = ui.take_dirty();
    ui.tick(&mut n, 10_000);
    ui.sync(&mut n, 10_000);
    assert!(ui.take_dirty().is_empty(), "chat");
    // And while a quick reply is open.
    let mut ui = settled(&mut n);
    to_strip(&mut ui, &mut n, 1);
    key(&mut ui, &mut n, b'x', T);
    let _ = ui.take_dirty();
    ui.tick(&mut n, 10_000);
    ui.sync(&mut n, 10_000);
    assert!(ui.take_dirty().is_empty(), "quick reply");
}

#[test]
fn clock_dirties_only_its_rect_once_a_minute() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    // Booted at 1000 ms at hh:mm:07; the minute turns 53 s later.
    ui.tick(&mut n, 1000 + 52_000);
    assert!(ui.take_dirty().is_empty());
    let deadline = ui.next_deadline().expect("a deadline");
    assert_eq!(deadline, 1000 + 53_000);
    ui.tick(&mut n, deadline);
    let d = ui.take_dirty();
    assert_eq!(d.rects(), &[Rect::new(132, 0, 56, 20)]);
    // Next minute boundary 60 s later.
    ui.input(InputEvent::Ball { dx: 0, dy: 0 }, &mut n, deadline + 30_000);
    let _ = ui.take_dirty();
    assert_eq!(
        ui.next_deadline(),
        Some(deadline + 60_000).filter(|&d| d < deadline + 30_000 + SCREEN_TIMEOUT_MS)
    );
}

#[test]
fn typed_char_dirties_only_the_compose_field() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, b'h', T); // first letter moves focus to compose
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, b'i', T);
    let d = ui.take_dirty();
    assert!(!d.is_empty());
    assert!(contained(&d, COMPOSE), "{:?}", d.rects());
    key(&mut ui, &mut n, 8, T); // backspace
    let d = ui.take_dirty();
    assert!(contained(&d, COMPOSE), "{:?}", d.rects());
}

#[test]
fn new_message_in_open_chat_dirties_only_the_message_area() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    let _ = ui.take_dirty();
    n.arrive(amelie(), "Am\u{e9}lie", "hi", SAMPLE_NOW + 1);
    ui.sync(&mut n, T + 100);
    let d = ui.take_dirty();
    assert!(!d.is_empty());
    assert!(contained(&d, crate::screens::chat::VIEW), "{:?}", d.rects());
    assert!(ui.open_conversation().is_some());
    assert!(!ui.toast_open(), "no toast for the chat that is open");
}

#[test]
fn moving_the_selection_repaints_two_rows() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    let _ = ui.take_dirty();
    ball(&mut ui, &mut n, 0, 1, T);
    let d = ui.take_dirty();
    assert!(d.pixels() <= 2 * 36 * 317, "{:?}", d.rects());
}

#[test]
fn coarse_ui_home_a_new_message_repaints_only_the_chats_summary_the_strip_and_the_toast() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let before = ui.cells_ref().to_vec();
    n.arrive(
        ConvId::Dm(crate::sim::SAMPLE_PREFIX_AMELIE),
        "Am\u{e9}lie",
        "one more thing",
        SAMPLE_NOW + 1,
    );
    ui.sync(&mut n, T);
    assert!(ui.toast_open());
    let allowed: Vec<Rect> = [home::summary_rect(Section::Chats.index()), TOAST]
        .into_iter()
        .chain((0..home::STRIP_ROWS).map(home::strip_row_rect))
        .collect();
    let changed = changed_cells(&before, ui.cells_ref());
    assert!(!changed.is_empty());
    for r in &changed {
        assert!(
            allowed.iter().any(|a| r.union(a) == *a),
            "{r:?} changed; allowed {allowed:?}"
        );
    }
    assert!(
        changed.contains(&home::summary_rect(Section::Chats.index())),
        "the unread count moved"
    );
    // No other tile changed, not even its frame.
    for s in Section::ALL.into_iter().filter(|&s| s != Section::Chats) {
        assert!(!changed.contains(&home::tile_rect(s.index())), "{s:?}");
        assert!(!changed.contains(&home::summary_rect(s.index())), "{s:?}");
    }
}

#[test]
fn coarse_ui_home_moving_the_focus_repaints_two_tiles() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    ball(&mut ui, &mut n, 1, 0, T);
    let d = ui.take_dirty();
    let two = home::tile_rect(0).union(&home::tile_rect(1));
    assert!(contained(&d, two) && !d.is_empty(), "{:?}", d.rects());
}

#[test]
fn typing_a_quick_reply_dirties_only_its_field() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    to_strip(&mut ui, &mut n, 1);
    key(&mut ui, &mut n, b'o', T);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, b'k', T);
    let d = ui.take_dirty();
    assert!(
        !d.is_empty() && contained(&d, QUICK_FIELD),
        "{:?}",
        d.rects()
    );
    key(&mut ui, &mut n, 8, T);
    let d = ui.take_dirty();
    assert!(contained(&d, QUICK_FIELD), "{:?}", d.rects());
}

// ---- timers --------------------------------------------------------------------------------------

#[test]
fn screen_times_out_and_first_input_only_wakes() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', 5000);
    assert_eq!(ui.section(), Some(Section::Chats));
    ui.tick(&mut n, 5000 + SCREEN_TIMEOUT_MS - 1);
    assert!(ui.screen_on());
    ui.tick(&mut n, 5000 + SCREEN_TIMEOUT_MS);
    assert!(!ui.screen_on());
    let _ = ui.take_dirty();
    ball(&mut ui, &mut n, -1, 0, 70_000);
    assert!(ui.screen_on());
    assert_eq!(
        ui.section(),
        Some(Section::Chats),
        "the waking input is swallowed"
    );
    assert_eq!(
        ui.take_dirty().rects(),
        &[Rect::SCREEN],
        "wake repaints everything"
    );
    ball(&mut ui, &mut n, -1, 0, 70_100);
    assert_eq!(ui.screen(), Screen::Home);
}

#[test]
fn next_deadline_reports_the_earliest_timer() {
    let mut n = FakeNode::sample();
    n.status.clock = None;
    let mut ui = settled(&mut n);
    assert_eq!(ui.next_deadline(), Some(1000 + SCREEN_TIMEOUT_MS));
    open_bluetooth(&mut ui, &mut n, 3000);
    focus_show_pin(&mut ui, &mut n, 3500);
    key(&mut ui, &mut n, 13, 4000);
    assert_eq!(ui.next_deadline(), Some(4000 + PIN_REVEAL_MS));
    ui.tick(&mut n, 4000 + PIN_REVEAL_MS);
    assert_eq!(ui.next_deadline(), Some(4000 + SCREEN_TIMEOUT_MS));
    ui.tick(&mut n, 4000 + SCREEN_TIMEOUT_MS);
    assert_eq!(ui.next_deadline(), None);
}

fn open_bluetooth(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    key(ui, n, b'e', now);
    ball(ui, n, 0, 1, now);
    ball(ui, n, 0, 1, now);
    key(ui, n, 13, now);
    assert_eq!(ui.settings_page, Some(Page::Bluetooth));
}

/// Moves the focus of the Bluetooth page to its Show PIN row.
fn focus_show_pin(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    for _ in 0..10 {
        if ui.info_rows.get(ui.info_sel).map(|r| r.kind) == Some(Kind::ShowPin) {
            return;
        }
        ball(ui, n, 0, 1, now);
    }
    panic!("no Show PIN row");
}

#[test]
fn pin_is_masked_until_enter_and_hides_after_ten_seconds() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    open_bluetooth(&mut ui, &mut n, T);
    focus_show_pin(&mut ui, &mut n, T);
    let pin = |ui: &Ui| {
        ui.info_rows
            .iter()
            .find(|r| r.label == "PIN")
            .map(|r| String::from(r.value.as_str()))
    };
    assert_eq!(pin(&ui).as_deref(), Some("\u{2022}".repeat(6).as_str()));
    let masked = render_full(&ui);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, 13, 3000);
    assert_eq!(pin(&ui).as_deref(), Some("123456"));
    let d = ui.take_dirty();
    assert!(!d.is_empty() && d.pixels() < 317 * 40, "{:?}", d.rects());
    let shown = render_full(&ui);
    assert_ne!(masked, shown);
    ui.tick(&mut n, 3000 + PIN_REVEAL_MS);
    assert!(!ui.take_dirty().is_empty());
    assert_eq!(render_full(&ui), masked);
    // Leaving the page hides it at once, and other pages have no PIN to show.
    key(&mut ui, &mut n, 13, 20_000);
    key(&mut ui, &mut n, 8, 20_001);
    assert_eq!(ui.settings_page, None);
    assert!(ui.info_rows.is_empty());
    assert_ne!(
        ui.next_deadline(),
        Some(20_000 + PIN_REVEAL_MS),
        "the PIN timer is gone"
    );
    ball(&mut ui, &mut n, 0, -1, 20_002);
    ball(&mut ui, &mut n, 0, -1, 20_002);
    key(&mut ui, &mut n, 13, 20_002); // Device page
    assert_eq!(ui.settings_page, Some(Page::Device));
    assert!(pin(&ui).is_none());
}

#[test]
fn toast_shows_and_expires() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, 3000);
    assert!(ui.toast_open());
    assert!(contained(&ui.take_dirty(), Rect::new(0, 0, 320, 240)));
    assert!(ui.next_deadline().is_some_and(|d| d <= 3000 + 4000));
    ui.tick(&mut n, 3000 + 3999);
    assert!(ui.toast_open());
    ui.tick(&mut n, 3000 + 4000);
    assert!(!ui.toast_open());
    assert!(!ui.take_dirty().is_empty());
}

// ---- the boot splash -----------------------------------------------------------------------------

#[test]
fn the_splash_stays_two_seconds_when_the_node_is_ready() {
    let mut n = FakeNode::sample();
    let mut ui = Ui::new();
    assert!(ui.splash_open());
    assert_eq!(
        ui.next_deadline(),
        Some(SCREEN_TIMEOUT_MS),
        "no splash deadline before the first call sets its start"
    );
    ui.sync(&mut n, 500);
    assert!(ui.splash_open(), "ready, but the minimum is not over");
    assert_eq!(ui.next_deadline(), Some(500 + SPLASH_MIN_MS));
    let _ = ui.take_dirty();
    ui.tick(&mut n, 500 + SPLASH_MIN_MS - 1);
    assert!(ui.splash_open());
    assert!(ui.take_dirty().is_empty(), "the splash is still");
    ui.tick(&mut n, 500 + SPLASH_MIN_MS);
    assert!(!ui.splash_open());
    assert_eq!(ui.take_dirty().rects(), &[Rect::SCREEN]);
    assert_eq!(ui.screen(), Screen::Home);
}

#[test]
fn the_splash_waits_for_the_radio_but_not_past_three_seconds() {
    let mut n = FakeNode::starting();
    let mut ui = Ui::new();
    ui.sync(&mut n, 100);
    ui.tick(&mut n, 100 + SPLASH_MIN_MS);
    assert!(ui.splash_open(), "radio still starting");
    assert_eq!(ui.next_deadline(), Some(100 + SPLASH_MAX_MS));
    // The radio comes up at 2.5 s: the splash goes with that sync.
    n.status.radio.state = RadioState::Ok;
    n.touch_status();
    ui.sync(&mut n, 2600);
    assert!(!ui.splash_open());
    // A radio that never comes up: gone at 3 s anyway.
    let mut n = FakeNode::starting();
    let mut ui = Ui::new();
    ui.sync(&mut n, 100);
    ui.tick(&mut n, 100 + SPLASH_MAX_MS - 1);
    assert!(ui.splash_open());
    ui.tick(&mut n, 100 + SPLASH_MAX_MS);
    assert!(!ui.splash_open());
    // Without any node data at all, the same limit holds.
    let mut ui = Ui::new();
    ui.tick(&mut n, 7);
    ui.tick(&mut n, 7 + SPLASH_MAX_MS);
    assert!(!ui.splash_open());
}

#[test]
fn a_key_or_touch_ends_the_splash_and_is_swallowed() {
    let mut n = FakeNode::starting();
    let mut ui = Ui::new();
    ui.sync(&mut n, 100);
    key(&mut ui, &mut n, b'c', 200);
    assert!(!ui.splash_open());
    assert_eq!(ui.screen(), Screen::Home, "the key only ended the splash");
    key(&mut ui, &mut n, b'c', 300);
    assert_eq!(ui.section(), Some(Section::Chats));
    let mut ui = Ui::new();
    ui.sync(&mut n, 100);
    let (x, y) = (60, 50); // the Chats tile, under the splash
    touch(&mut ui, &mut n, x, y, TouchPhase::Down, 200);
    assert!(!ui.splash_open());
    touch(&mut ui, &mut n, x, y, TouchPhase::Up, 260);
    assert_eq!(ui.screen(), Screen::Home, "the whole gesture is swallowed");
}

#[test]
fn the_splash_shows_the_version_once_the_node_reports_it() {
    let mut n = FakeNode::starting();
    let ui = Ui::new();
    let blank = render_full(&ui);
    let mut ui2 = Ui::new();
    ui2.sync(&mut n, 10);
    assert!(ui2.splash_open());
    assert_ne!(blank, render_full(&ui2), "the version line appeared");
    let d = ui2.take_dirty();
    assert!(!d.is_empty());
}

// ---- COARSE UI home: tiles, hotkeys, 2D navigation --------------------------------------------------

#[test]
fn coarse_ui_home_hotkeys_open_every_section_and_backspace_returns_to_its_tile() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    assert_eq!(
        Section::ALL.map(|s| s.hotkey() as char),
        ['c', 'o', 'a', 'r', 's', 'e']
    );
    for s in Section::ALL {
        for k in [s.hotkey(), s.hotkey().to_ascii_uppercase()] {
            key(&mut ui, &mut n, k, T);
            assert_eq!(ui.section(), Some(s), "{}", k as char);
            key(&mut ui, &mut n, 8, T);
            assert_eq!(ui.screen(), Screen::Home, "{s:?}: Backspace at the root");
            assert_eq!(ui.home_focus(), HomeFocus::Tile(s.index()));
        }
        // The hotkey letter is in the title where the underline goes.
        let pos = s.hotkey_pos();
        assert!(s.title()[pos..pos + 1].eq_ignore_ascii_case(&(s.hotkey() as char).to_string()));
    }
    for k in *b"xyz19 ,." {
        key(&mut ui, &mut n, k, T);
        assert_eq!(ui.screen(), Screen::Home, "{}", k as char);
    }
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.screen(), Screen::Home, "Backspace on Home does nothing");
}

#[test]
fn coarse_ui_home_trackball_moves_in_two_dimensions_and_into_the_strip() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let f = |ui: &Ui| ui.home_focus();
    assert_eq!(f(&ui), HomeFocus::Tile(0));
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(f(&ui), HomeFocus::Tile(0), "left edge");
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(f(&ui), HomeFocus::Tile(0), "top edge");
    ball(&mut ui, &mut n, 1, 0, T);
    ball(&mut ui, &mut n, 1, 0, T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(f(&ui), HomeFocus::Tile(2), "right edge");
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(f(&ui), HomeFocus::Tile(5));
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(f(&ui), HomeFocus::Strip(0));
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(f(&ui), HomeFocus::Strip(2), "bottom of the strip");
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, -1, T);
    }
    assert_eq!(f(&ui), HomeFocus::Tile(5), "back up to the column it left");
    ball(&mut ui, &mut n, -1, 0, T);
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(f(&ui), HomeFocus::Tile(1));
    ui.input(InputEvent::Click, &mut n, T);
    assert_eq!(ui.section(), Some(Section::Contacts));
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(f(&ui), HomeFocus::Tile(1));
    // Backspace in the strip returns to the tiles.
    to_strip_from(&mut ui, &mut n);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(f(&ui), HomeFocus::Tile(4));
    // With nothing in the strip, down stops at the tiles.
    let mut e = FakeNode::empty();
    let mut ui = settled(&mut e);
    for _ in 0..4 {
        ball(&mut ui, &mut e, 0, 1, T);
    }
    assert_eq!(f(&ui), HomeFocus::Tile(3));
}

fn to_strip_from(ui: &mut Ui, n: &mut FakeNode) {
    ball(ui, n, 0, 1, T);
    ball(ui, n, 0, 1, T);
    assert_eq!(ui.home_focus(), HomeFocus::Strip(0));
}

#[test]
fn enter_on_each_tile_opens_its_section() {
    let mut n = FakeNode::with_card();
    for i in 0..6 {
        let mut ui = settled(&mut n);
        for _ in 0..i % 3 {
            ball(&mut ui, &mut n, 1, 0, T);
        }
        if i >= 3 {
            ball(&mut ui, &mut n, 0, 1, T);
        }
        key(&mut ui, &mut n, 13, T);
        assert_eq!(ui.section(), Some(Section::ALL[i]));
        assert_eq!(ui.storage_open(), i == 4);
    }
}

#[test]
fn coarse_ui_home_tile_summaries() {
    let mut n = FakeNode::sample();
    let ui = settled(&mut n);
    let line = |ui: &Ui, s| String::from(home::tile_summary(ui, s).0.as_str());
    assert_eq!(line(&ui, Section::Chats), "3 unread");
    assert_eq!(line(&ui, Section::Contacts), "36 \u{b7} 2 <1h");
    assert_eq!(line(&ui, Section::Apps), "1 app");
    let mut bare = FakeNode::empty();
    let ui = settled(&mut bare);
    assert_eq!(line(&ui, Section::Apps), "No apps");
    let ui = settled(&mut n);
    assert_eq!(line(&ui, Section::Radio), "910.525 SF7");
    assert_eq!(line(&ui, Section::Storage), "No card");
    assert_eq!(line(&ui, Section::Settings), "ZDeck01");
    let mut s = FakeNode::starting();
    let ui = settled(&mut s);
    assert_eq!(line(&ui, Section::Radio), "Starting\u{2026}");
    let mut f = FakeNode::radio_fault();
    let ui = settled(&mut f);
    assert_eq!(line(&ui, Section::Radio), "Radio error");
    let mut e = FakeNode::empty();
    let ui = settled(&mut e);
    assert_eq!(line(&ui, Section::Chats), "No unread");
    let ui = Ui::new();
    assert_eq!(
        line(&ui, Section::Chats),
        "\u{2026}",
        "before the first sync"
    );
}

// ---- COARSE UI home: the traffic strip and quick reply -----------------------------------------------

#[test]
fn the_strip_shows_the_three_newest_with_one_row_per_node() {
    let mut n = FakeNode::sample();
    let ui = settled(&mut n);
    let items = home::strip_items(&ui);
    let got: Vec<(StripKind, &str)> = items.iter().map(|i| (i.kind, i.name.as_str())).collect();
    // Hopper-rpt advertised 2 min ago (newer than its DM), Amélie wrote 6 min ago (newer than
    // her advert), Public is next.
    assert_eq!(
        got,
        [
            (StripKind::Heard, "Hopper-rpt"),
            (StripKind::Dm, "Am\u{e9}lie"),
            (StripKind::Channel, "Public"),
        ]
    );
    assert_eq!(items[0].conv, None, "a repeater cannot chat");
    assert!(items.windows(2).all(|w| w[0].time >= w[1].time));
    // Without a clock adverts cannot be ordered against messages: only conversations show.
    let mut n = FakeNode::sample();
    n.status.clock = None;
    let ui = settled(&mut n);
    assert!(
        home::strip_items(&ui)
            .iter()
            .all(|i| i.kind != StripKind::Heard)
    );
}

#[test]
fn quick_reply_shows_its_target_and_enter_sends_to_it() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, amelie());
    to_strip(&mut ui, &mut n, k);
    type_str(&mut ui, &mut n, "On my way", T);
    assert_eq!(ui.quick_reply_target(), Some(amelie()));
    let q = ui.quick.as_ref().expect("quick reply");
    assert_eq!(
        q.name.as_str(),
        "Am\u{e9}lie",
        "\"to Am\u{e9}lie:\" is shown"
    );
    assert_eq!(q.max_text, TEXT_MAX);
    assert!(ui.cells_ref().iter().any(|c| c.rect == QUICK_FIELD));
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.sent, ["On my way"]);
    assert_eq!(n.msgs.last().map(|m| m.conv), Some(amelie()));
    assert_eq!(ui.quick_reply_target(), None);
    assert_eq!(ui.open_conversation(), None, "the reply was sent from Home");
    assert_eq!(
        n.convs.iter().find(|c| c.id == amelie()).map(|c| c.unread),
        Some(0),
        "answering marks it read"
    );
    ui.sync(&mut n, T + 10);
    assert_eq!(home::strip_items(&ui)[0].conv, Some(amelie()));
    assert_eq!(ui.home_focus(), HomeFocus::Strip(0));
}

#[test]
fn quick_reply_backspace_erases_then_cancels_and_never_sends() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    to_strip(&mut ui, &mut n, 1);
    type_str(&mut ui, &mut n, "ab", T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    assert!(ui.quick_reply_target().is_some(), "empty but still open");
    key(&mut ui, &mut n, 13, T);
    assert!(n.sent.is_empty(), "nothing to send");
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.quick_reply_target(), None, "Backspace on empty cancels");
    assert_eq!(ui.home_focus(), HomeFocus::Strip(1));
    assert!(n.sent.is_empty());
    // Other trackball moves do nothing while typing.
    key(&mut ui, &mut n, b'z', T);
    for (dx, dy) in [(-1, 0), (0, 1), (0, -1)] {
        ball(&mut ui, &mut n, dx, dy, T);
        assert!(ui.quick_reply_target().is_some());
    }
    ui.input(InputEvent::Click, &mut n, T);
    assert!(n.sent.is_empty(), "a click does not send");
}

#[test]
fn quick_reply_target_stays_fixed_when_messages_arrive_mid_typing() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, amelie());
    to_strip(&mut ui, &mut n, k);
    type_str(&mut ui, &mut n, "Sure", T);
    // Two other conversations get traffic: the strip reorders under the reply, and a toast pops.
    let bjorn = ConvId::Dm(n.contacts[2].prefix);
    n.arrive(bjorn, "Bj\u{f6}rn", "ridge walk?", SAMPLE_NOW + 10);
    ui.sync(&mut n, T + 10);
    n.arrive(ConvId::Channel(1), "Ola", "gate is open", SAMPLE_NOW + 20);
    ui.sync(&mut n, T + 20);
    assert!(ui.toast_open());
    assert_ne!(
        home::strip_items(&ui).get(k).and_then(|i| i.conv),
        Some(amelie()),
        "the row under the focus is someone else now"
    );
    // Backspace erases (it does not dismiss the toast), Enter sends (it does not open the toast).
    key(&mut ui, &mut n, 8, T + 30);
    type_str(&mut ui, &mut n, "e!", T + 30);
    key(&mut ui, &mut n, 13, T + 40);
    assert_eq!(n.sent, ["Sure!"]);
    let last = n.msgs.last().expect("sent");
    assert!(last.outgoing && last.conv == amelie(), "{:?}", last.conv);
    assert_eq!(ui.open_conversation(), None);
}

#[test]
fn strip_focus_follows_the_item_when_traffic_re_sorts_the_strip() {
    for key_first in [true, false] {
        let mut n = FakeNode::sample();
        let mut ui = settled(&mut n);
        let k = strip_row_of(&ui, amelie());
        to_strip(&mut ui, &mut n, k);
        // Remote traffic lands in Public: it becomes the newest row.
        n.arrive(ConvId::Channel(0), "Ola", "anyone there?", SAMPLE_NOW + 500);
        ui.sync(&mut n, T + 10);
        let moved = strip_row_of(&ui, amelie());
        assert_ne!(moved, k, "the strip re-sorted");
        assert_eq!(ui.home_focus(), HomeFocus::Strip(moved), "focus followed");
        if key_first {
            type_str(&mut ui, &mut n, "hi", T + 20);
            assert_eq!(ui.quick_reply_target(), Some(amelie()), "not Public");
            key(&mut ui, &mut n, 13, T + 30);
            assert_eq!(n.msgs.last().map(|m| m.conv), Some(amelie()));
        } else {
            // Let the new-message toast go, so Enter belongs to the strip.
            ui.sync(&mut n, T + 20_000);
            assert!(!ui.toast_open());
            key(&mut ui, &mut n, 13, T + 20_010);
            assert_eq!(ui.open_conversation(), Some(amelie()));
        }
    }
}

#[test]
fn strip_focus_resolves_by_identity_even_before_the_update_is_seen() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, amelie());
    to_strip(&mut ui, &mut n, k);
    // The UI state changes under the focus without a refresh in between.
    n.arrive(ConvId::Channel(0), "Ola", "anyone there?", SAMPLE_NOW + 500);
    ui.sync(&mut n, T + 10);
    ui.strip_key = Some(amelie());
    ui.home_focus = HomeFocus::Strip(0);
    type_str(&mut ui, &mut n, "x", T + 20);
    assert_eq!(ui.quick_reply_target(), Some(amelie()));
}

#[test]
fn strip_focus_that_drops_off_goes_to_row_zero_and_starts_nothing() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let last = home::strip_items(&ui).len() - 1;
    to_strip(&mut ui, &mut n, last);
    let bottom = home::strip_items(&ui)[last].conv;
    // Newer traffic in every other conversation pushes the focused item off the three rows.
    let others: Vec<ConvId> = n
        .convs
        .iter()
        .map(|c| c.id)
        .filter(|&c| Some(c) != bottom)
        .collect();
    assert!(others.len() >= 3, "enough conversations for the test");
    for (i, c) in others.into_iter().enumerate() {
        n.arrive(c, "Ola", "news", SAMPLE_NOW + 500 + i as u32);
    }
    ui.sync(&mut n, T + 10);
    assert!(home::strip_items(&ui).iter().all(|i| i.conv != bottom));
    assert_eq!(ui.home_focus(), HomeFocus::Strip(0));
    assert!(ui.quick_reply_target().is_none() && ui.open_conversation().is_none());
    assert!(!ui.sheet_open());
}

#[test]
fn an_event_aimed_at_a_strip_item_that_dropped_off_is_not_acted_on() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, amelie());
    to_strip(&mut ui, &mut n, k);
    let others: Vec<ConvId> = n
        .convs
        .iter()
        .map(|c| c.id)
        .filter(|&c| c != amelie())
        .collect();
    assert!(others.len() >= 3, "enough conversations for the test");
    for (i, c) in others.into_iter().enumerate() {
        n.arrive(c, "Ola", "news", SAMPLE_NOW + 500 + i as u32);
    }
    ui.sync(&mut n, T + 10);
    assert!(
        home::strip_items(&ui)
            .iter()
            .all(|i| i.conv != Some(amelie()))
    );
    // The focus is still on the old item when the key arrives (no refresh in between).
    ui.strip_key = Some(amelie());
    ui.home_focus = HomeFocus::Strip(k);
    type_str(&mut ui, &mut n, "x", T + 20);
    assert_eq!(
        ui.quick_reply_target(),
        None,
        "the key was meant for the old item"
    );
    assert_eq!(ui.home_focus(), HomeFocus::Strip(0));
    // The next key belongs to the item now focused.
    type_str(&mut ui, &mut n, "y", T + 30);
    assert_eq!(
        ui.quick_reply_target(),
        home::strip_items(&ui)[0].conv,
        "row 0"
    );
    assert!(ui.quick_reply_target().is_some());
}

#[test]
fn right_on_a_quick_reply_opens_the_full_chat_with_the_draft() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, amelie());
    to_strip(&mut ui, &mut n, k);
    type_str(&mut ui, &mut n, "draft", T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    let chat = ui.chat_ref().expect("chat");
    assert_eq!((chat.compose.as_str(), chat.cursor), ("draft", 5));
    assert_eq!(chat.focus, Focus::Compose);
    assert_eq!(ui.quick_reply_target(), None);
    // Back from the chat lands on Home.
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.sent, ["draft"]);
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.screen(), Screen::Home);
    assert_eq!(ui.open_conversation(), None);
}

#[test]
fn strip_items_open_their_chat_and_a_heard_repeater_shows_details() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    to_strip(&mut ui, &mut n, 0);
    assert_eq!(home::strip_items(&ui)[0].kind, StripKind::Heard);
    key(&mut ui, &mut n, b'x', T);
    assert_eq!(ui.quick_reply_target(), None, "no reply to a repeater");
    key(&mut ui, &mut n, 13, T);
    assert!(matches!(ui.sheet_ref(), Some(Sheet::Contact { .. })));
    key(&mut ui, &mut n, 8, T);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    ball(&mut ui, &mut n, -1, 0, T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.open_conversation(), Some(ConvId::Channel(0)));
    key(&mut ui, &mut n, 8, T);
    // A channel reply goes with the channel's own (shorter) limit.
    key(&mut ui, &mut n, b'y', T);
    assert_eq!(ui.quick_reply_target(), Some(ConvId::Channel(0)));
    assert_eq!(
        ui.quick.as_ref().map(|q| q.max_text),
        Some(n.max_text_bytes(ConvId::Channel(0)))
    );
}

#[test]
fn a_refused_quick_reply_keeps_the_text_and_toasts() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    to_strip(&mut ui, &mut n, 1);
    type_str(&mut ui, &mut n, "hello", T);
    n.send_error = Some(SendError::TxOff);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.toast_open());
    assert_eq!(ui.quick.as_ref().map(|q| q.text.as_str()), Some("hello"));
    n.send_error = None;
    // Over the limit: Enter does nothing.
    type_str(&mut ui, &mut n, &"x".repeat(200), T);
    assert!(ui.quick.as_ref().is_some_and(|q| q.too_long()));
    key(&mut ui, &mut n, 13, T);
    assert!(n.sent.is_empty());
    assert!(ui.quick.as_ref().is_some_and(|q| q.text.len() == 205));
    type_str(&mut ui, &mut n, &"y".repeat(100), T);
    assert!(
        ui.quick
            .as_ref()
            .is_some_and(|q| q.text.len() == home::QUICK_CAP),
        "the buffer is capped"
    );
}

// ---- sections ------------------------------------------------------------------------------------

#[test]
fn every_section_goes_back_home_by_left_or_backspace() {
    let mut n = FakeNode::with_card();
    for s in Section::ALL {
        for back in [
            InputEvent::Ball { dx: -1, dy: 0 },
            InputEvent::Key(Key::Backspace),
        ] {
            let mut ui = settled(&mut n);
            key(&mut ui, &mut n, s.hotkey(), T);
            assert_eq!(ui.section(), Some(s));
            ui.input(back, &mut n, T);
            assert_eq!(ui.screen(), Screen::Home, "{s:?} {back:?}");
            assert!(!ui.storage_open());
        }
    }
}

#[test]
fn sub_pages_go_back_one_step() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    // Settings page -> menu -> Home.
    key(&mut ui, &mut n, b'e', T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.settings_page, Some(Page::Device));
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.settings_page, None);
    assert_eq!(ui.section(), Some(Section::Settings));
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.settings_page, Some(Page::Device), "right opens too");
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.screen(), Screen::Home);
    // Packet log -> Radio -> Home.
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, b'p', T);
    assert!(ui.radio.packets);
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.radio.packets);
    assert_eq!(ui.section(), Some(Section::Radio));
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.radio.packets, "Enter on Packet log");
    ball(&mut ui, &mut n, -1, 0, T);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.screen(), Screen::Home);
}

#[test]
fn settings_is_split_into_pages() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'e', T);
    assert!(ui.info_rows.is_empty(), "the menu has no fact rows");
    assert_eq!(
        ui.menu,
        Page::MENU.map(Entry::Page).to_vec(),
        "every page, in order, and no restart row"
    );
    let labels = |ui: &Ui| -> Vec<&'static str> { ui.info_rows.iter().map(|r| r.label).collect() };
    let mut seen = Vec::new();
    for i in 0..ui.menu.len() {
        let Entry::Page(p) = ui.menu[i] else {
            unreachable!()
        };
        if p == Page::Storage {
            continue;
        }
        ui.settings_open(i);
        assert_eq!(ui.settings_page, Some(p));
        let l = labels(&ui);
        assert!(!l.is_empty(), "{p:?}");
        assert!(l.len() <= 18, "{p:?}: a page is short, not one long list");
        seen.push((p, l));
        key(&mut ui, &mut n, 8, T);
    }
    let has = |e: Page, label: &str| {
        seen.iter()
            .find(|(p, _)| *p == e)
            .is_some_and(|(_, l)| l.contains(&label))
    };
    assert!(has(Page::Device, "Name") && has(Page::Device, "Public key"));
    assert!(has(Page::Device, "Battery") && has(Page::Device, "Low battery alert"));
    assert!(has(Page::Radio, "Frequency") && has(Page::Radio, "Coding rate"));
    assert!(has(Page::Radio, "Custom radio") && has(Page::Radio, "Advanced..."));
    assert!(has(Page::Bluetooth, "PIN") && has(Page::Bluetooth, "Link"));
    assert!(has(Page::Mesh, "Flood retries") && has(Page::Display, "Brightness"));
    assert!(has(Page::Danger, "Factory reset"));
    assert!(!has(Page::Device, "PIN") && !has(Page::Radio, "PIN"));
    // Enter on the Device page edits the name; the PIN shows only on the Bluetooth page.
    ui.settings_open(0);
    assert_ne!(ui.next_deadline(), Some(T + PIN_REVEAL_MS));
    assert!(ui.info_rows.iter().all(|r| r.value.as_str() != "123456"));
    // Each menu row has its summary.
    let st = ui.status.clone().expect("status");
    let sum =
        |e: Page| settings::entry_summary(Entry::Page(e), &st, &ui.storage, &ui.settings_states);
    assert_eq!(sum(Page::Device).as_str(), "ZDeck01 \u{b7} v1.19.0.1");
    assert_eq!(sum(Page::Bluetooth).as_str(), "Connected \u{b7} Paired");
    assert_eq!(sum(Page::Display).as_str(), "60 s \u{b7} 100 %");
    assert_eq!(sum(Page::Sound).as_str(), "App volume: Low");
    assert_eq!(sum(Page::Mesh).as_str(), "Auto-add: Chat, Repeater");
}

#[test]
fn settings_pages_scroll_without_overshooting() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'e', T);
    let keys = ui
        .menu
        .iter()
        .position(|e| *e == Entry::Page(Page::Keys))
        .expect("Keys");
    ui.settings_open(keys);
    let max = settings::max_top(&ui.info_rows, settings::rows_area(Page::Keys));
    assert!(max > 0, "the help scrolls");
    for _ in 0..200 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    assert_eq!(ui.info_top, max);
    for _ in 0..200 {
        ball(&mut ui, &mut n, 0, -1, T);
    }
    assert_eq!(ui.info_top, 0);
    key(&mut ui, &mut n, b' ', T);
    key(&mut ui, &mut n, b' ', T);
    key(&mut ui, &mut n, b' ', T);
    assert_eq!(ui.info_top, max);
}

#[test]
fn the_packet_log_lists_newest_first_and_says_when_it_is_empty() {
    let mut e = FakeNode::empty();
    let mut ui = settled(&mut e);
    key(&mut ui, &mut e, b'r', T);
    key(&mut ui, &mut e, b'p', T);
    assert!(ui.radio.packets && ui.packets.is_empty());
    let empty = render_full(&ui);
    let _ = ui.take_dirty();
    // A node that logs nothing (the trait default) shows the same.
    assert!(
        ui.cells_ref().iter().any(|c| c.rect == theme::CONTENT),
        "the empty state fills the content area"
    );
    // A packet arrives: the revision moves and the table replaces the empty state.
    e.log_packet(PacketInfo {
        time: Some(SAMPLE_NOW),
        kind: PacketKind::Advert,
        from: Name::new(),
        hops: 1,
        snr_x4: Some(4),
        rssi_dbm: Some(-80),
    });
    ui.sync(&mut e, T + 10);
    assert_eq!(ui.packets.len(), 1);
    assert_ne!(render_full(&ui), empty);
    // The sample log is newest first and scrolls without overshooting.
    let mut n = FakeNode::sample();
    for i in 0..80u32 {
        n.log_packet(PacketInfo {
            time: Some(SAMPLE_NOW + i),
            kind: PacketKind::from_payload_type((i % 16) as u8),
            from: Name::new(),
            hops: (i % 4) as u8,
            snr_x4: None,
            rssi_dbm: None,
        });
    }
    let mut ui = settled(&mut n);
    assert_eq!(ui.packets.len(), radio::PACKET_LOG_MAX, "capped");
    assert!(ui.packets.windows(2).all(|w| w[0].time >= w[1].time));
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, b'p', T);
    for _ in 0..200 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    assert_eq!(ui.radio.top, radio::PACKET_LOG_MAX - radio::PACKET_ROWS);
    key(&mut ui, &mut n, b' ', T);
    assert_eq!(ui.radio.top, radio::PACKET_LOG_MAX - radio::PACKET_ROWS);
}

#[test]
fn a_node_without_a_packet_log_needs_no_code() {
    struct Plain(FakeNode);
    impl UiNode for Plain {
        fn revisions(&self) -> Revisions {
            Revisions {
                packets: 0,
                ..self.0.revisions()
            }
        }
        fn status(&self) -> NodeStatus {
            self.0.status()
        }
        fn for_each_conversation(&self, f: &mut dyn FnMut(&ConvSummary)) {
            self.0.for_each_conversation(f)
        }
        fn for_each_contact(&self, f: &mut dyn FnMut(&ContactSummary)) {
            self.0.for_each_contact(f)
        }
        fn for_each_channel(&self, f: &mut dyn FnMut(&ChannelSummary)) {
            self.0.for_each_channel(f)
        }
        fn messages(
            &self,
            c: ConvId,
            b: Option<MsgId>,
            m: usize,
            f: &mut dyn FnMut(&Message),
        ) -> usize {
            self.0.messages(c, b, m, f)
        }
        fn message(&self, id: MsgId) -> Option<Message> {
            self.0.message(id)
        }
        fn max_text_bytes(&self, c: ConvId) -> usize {
            self.0.max_text_bytes(c)
        }
        fn take_event(&mut self) -> Option<NodeEvent> {
            self.0.take_event()
        }
        fn send_text(&mut self, c: ConvId, t: &str) -> Result<MsgId, SendError> {
            self.0.send_text(c, t)
        }
        fn retry(&mut self, id: MsgId) -> Result<(), SendError> {
            self.0.retry(id)
        }
        fn mark_read(&mut self, c: ConvId) {
            self.0.mark_read(c)
        }
        fn send_advert(&mut self, k: AdvertKind) {
            self.0.send_advert(k)
        }
    }
    let mut p = Plain(FakeNode::sample());
    let mut count = 0;
    p.for_each_packet(10, &mut |_| count += 1);
    assert_eq!(count, 0);
    let mut ui = Ui::new();
    ui.sync(&mut p, 1000);
    ui.skip_splash();
    ui.input(InputEvent::Key(Key::Char(b'r')), &mut p, T);
    ui.input(InputEvent::Key(Key::Char(b'p')), &mut p, T);
    assert!(ui.radio.packets && ui.packets.is_empty());
}

#[test]
fn chats_merge_the_channels_and_filter_by_kind() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    let names = |ui: &Ui| -> Vec<String> {
        ui.lists[0]
            .visible
            .iter()
            .map(|&i| {
                let i = i as usize;
                match ui.convs.get(i) {
                    Some(c) => String::from(c.name.as_str()),
                    None => String::from(ui.channels[i - ui.convs.len()].name.as_str()),
                }
            })
            .collect()
    };
    let all = names(&ui);
    assert_eq!(all.len(), 7, "{all:?}");
    assert_eq!(
        all.last().map(String::as_str),
        Some("#emergency"),
        "a channel with no messages"
    );
    key(&mut ui, &mut n, b'.', T);
    assert_eq!(ui.lists[0].kind, 1);
    assert!(
        ui.lists[0]
            .visible
            .iter()
            .all(|&i| matches!(ui.convs[i as usize].id, ConvId::Dm(_)))
    );
    assert_eq!(names(&ui).len(), 3);
    key(&mut ui, &mut n, b'.', T);
    key(&mut ui, &mut n, b'.', T);
    assert_eq!(ui.lists[0].kind, 2, "clamped at the last pill");
    assert_eq!(
        names(&ui),
        ["Public", "#trailcrew", "Ops Net", "#emergency"]
    );
    // The empty channel opens as a chat too.
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.open_conversation(), Some(ConvId::Channel(3)));
    key(&mut ui, &mut n, 8, T);
    // Up from the first row reaches the pills; left and right change them; left on All is back.
    ui.lists[0].sel = 0;
    ball(&mut ui, &mut n, 0, -1, T);
    assert!(ui.lists[0].on_pills);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.lists[0].kind, 1);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.lists[0].kind, 0);
    ball(&mut ui, &mut n, 0, 1, T);
    assert!(!ui.lists[0].on_pills);
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.screen(), Screen::Home);
    // The kind filter is kept for next time; the name filter is not.
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, b',', T);
    key(&mut ui, &mut n, b',', T);
    assert_eq!(ui.lists[0].kind, 0);
}

#[test]
fn contacts_filter_by_kind() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'o', T);
    let kinds = |ui: &Ui| -> Vec<ContactKind> {
        ui.lists[1]
            .visible
            .iter()
            .map(|&i| ui.contacts[i as usize].kind)
            .collect()
    };
    assert_eq!(kinds(&ui).len(), 10);
    for (pill, want) in [
        (1, ContactKind::Repeater),
        (2, ContactKind::Companion),
        (3, ContactKind::Room),
    ] {
        ui.set_list_kind(Section::Contacts, pill);
        let k = kinds(&ui);
        assert!(
            !k.is_empty() && k.iter().all(|&x| x == want),
            "{pill}: {k:?}"
        );
    }
    // A name filter combines with the kind.
    ui.set_list_kind(Section::Contacts, 1);
    type_str(&mut ui, &mut n, "fern", T);
    assert_eq!(kinds(&ui), [ContactKind::Repeater]);
    type_str(&mut ui, &mut n, "zzz", T);
    assert!(kinds(&ui).is_empty());
}

// ---- navigation ----------------------------------------------------------------------------------

#[test]
fn advert_sheet_sends_zero_hop_by_default_and_flood_on_request() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, 13, T); // Send advert is the first action
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.adverts, [AdvertKind::ZeroHop]);
    ui.sync(&mut n, T + 10);
    assert!(ui.toast_open(), "Advert sent");
    key(&mut ui, &mut n, b'a', T + 20);
    ball(&mut ui, &mut n, 0, 1, T + 20);
    ui.input(InputEvent::Click, &mut n, T + 30);
    assert_eq!(n.adverts, [AdvertKind::ZeroHop, AdvertKind::Flood]);
    // Cancel is the third button.
    key(&mut ui, &mut n, b'a', T + 40);
    ball(&mut ui, &mut n, 0, 1, T + 40);
    ball(&mut ui, &mut n, 0, 1, T + 40);
    ball(&mut ui, &mut n, 0, 1, T + 40);
    key(&mut ui, &mut n, 13, T + 40);
    assert_eq!(n.adverts.len(), 2);
    assert!(!ui.sheet_open());
}

#[test]
fn advert_failure_shows_a_toast_and_the_action_is_off_while_starting() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.events
        .push_back(NodeEvent::AdvertDone(Err(SendError::Busy)));
    ui.sync(&mut n, T);
    assert!(ui.toast_open());
    let mut s = FakeNode::starting();
    let mut ui = settled(&mut s);
    key(&mut ui, &mut s, b'r', T);
    assert_eq!(ui.radio.sel, 1, "the focus skips the unavailable action");
    key(&mut ui, &mut s, b'a', T);
    assert!(!ui.sheet_open(), "no advert while the radio starts");
    ball(&mut ui, &mut s, 0, -1, T);
    assert_eq!(ui.radio.sel, 1);
}

#[test]
fn trackball_left_goes_back_and_backspace_on_empty_compose_goes_back() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.open_conversation().is_some());
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(ui.open_conversation().is_none());
    assert_eq!(ui.section(), Some(Section::Chats));
    // Backspace in the messages zone also goes back.
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, 8, T);
    assert!(ui.open_conversation().is_none());
    // In compose: left moves the caret, backspace erases, empty backspace goes back.
    key(&mut ui, &mut n, 13, T);
    type_str(&mut ui, &mut n, "ab", T);
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(
        ui.open_conversation().is_some(),
        "left in a text field is the caret"
    );
    key(&mut ui, &mut n, 8, T); // erases "a"
    assert!(ui.open_conversation().is_some());
    ball(&mut ui, &mut n, 1, 0, T);
    key(&mut ui, &mut n, 8, T); // erases "b"
    assert!(ui.open_conversation().is_some());
    key(&mut ui, &mut n, 8, T); // empty: back
    assert!(ui.open_conversation().is_none());
}

#[test]
fn opening_a_chat_marks_it_read() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    assert_eq!(n.convs[0].unread, 2);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.convs[0].unread, 0);
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.open_conversation(), Some(amelie()));
}

#[test]
fn enter_sends_and_the_message_appears() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, 13, T + 1); // Enter in the messages zone opens details, not a send
    assert!(ui.sheet_open());
    key(&mut ui, &mut n, 8, T + 2);
    type_str(&mut ui, &mut n, "hello", T + 3);
    key(&mut ui, &mut n, 13, T + 4);
    assert_eq!(n.sent, ["hello"]);
    let sent = n.msgs.last().expect("message");
    assert_eq!(sent.delivery, Some(Delivery::Sending));
    // Delivery events update the visible word.
    let before = render_full(&ui);
    let id = sent.id;
    n.deliver(id, Delivery::Acked);
    ui.sync(&mut n, T + 100);
    assert_ne!(before, render_full(&ui));
}

#[test]
fn too_long_text_cannot_be_sent_and_errors_toast() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    type_str(&mut ui, &mut n, &"x".repeat(161), T);
    key(&mut ui, &mut n, 13, T);
    assert!(n.sent.is_empty(), "Enter is disabled when too long");
    key(&mut ui, &mut n, 8, T);
    n.send_error = Some(SendError::TxOff);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.toast_open());
    assert!(n.sent.is_empty());
    // The text stays so the user can try again.
    n.send_error = None;
    key(&mut ui, &mut n, 13, T + 5000);
    assert_eq!(n.sent.len(), 1);
}

#[test]
fn channel_limit_accounts_for_the_node_name() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    type_str(&mut ui, &mut n, "..", T); // the Channels filter
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.open_conversation(), Some(ConvId::Channel(0)));
    let max = n.max_text_bytes(ConvId::Channel(0));
    assert_eq!(max, 160 - 9);
    type_str(&mut ui, &mut n, &"y".repeat(max), T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.sent.len(), 1);
}

#[test]
fn failed_message_can_be_retried_from_details() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.sheet_open());
    key(&mut ui, &mut n, 13, T); // Retry is the first button
    assert!(!ui.sheet_open());
    let failed = n
        .msgs
        .iter()
        .find(|m| m.text.as_str() == "on my way")
        .expect("msg");
    assert_eq!(failed.delivery, Some(Delivery::Sending));
}

#[test]
fn new_message_toast_opens_its_chat() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T);
    assert!(ui.toast_open());
    key(&mut ui, &mut n, 13, T + 5);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    assert!(!ui.toast_open());
}

#[test]
fn other_keys_dismiss_the_toast_and_pass_through() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T);
    key(&mut ui, &mut n, b'o', T + 5);
    assert!(!ui.toast_open());
    assert_eq!(ui.section(), Some(Section::Contacts));
    // Backspace only dismisses.
    n.arrive(amelie(), "Am\u{e9}lie", "pong", SAMPLE_NOW + 2);
    ui.sync(&mut n, T + 10);
    key(&mut ui, &mut n, 8, T + 11);
    assert!(!ui.toast_open());
    assert_eq!(ui.section(), Some(Section::Contacts));
}

/// A message for another chat pops up while a text is typed: the keys go to the text.
#[test]
fn a_toast_takes_no_key_from_a_half_typed_message() {
    let typing = || {
        let mut n = FakeNode::sample();
        let mut ui = settled(&mut n);
        key(&mut ui, &mut n, b'c', T);
        key(&mut ui, &mut n, 13, T);
        let open = ui.open_conversation().expect("a chat");
        let other = other_dm(&n, open);
        type_str(&mut ui, &mut n, "see you at nine", T);
        n.arrive(other, "Other", "ping", SAMPLE_NOW + 1);
        ui.sync(&mut n, T + 10);
        assert!(ui.toast_open());
        (n, ui, open, other)
    };
    // Enter sends the text to the open chat.
    let (mut n, mut ui, open, other) = typing();
    key(&mut ui, &mut n, 13, T + 20);
    assert_eq!(ui.open_conversation(), Some(open));
    assert_eq!(n.sent.len(), 1);
    let sent = ui.chat_ref().unwrap().msgs.last().unwrap();
    assert!(sent.outgoing && sent.conv == open);
    // Now that the field is empty, a click opens the chat of the next notice.
    n.arrive(other, "Other", "pong", SAMPLE_NOW + 2);
    ui.sync(&mut n, T + 30);
    ui.input(InputEvent::Click, &mut n, T + 40);
    assert_eq!(ui.open_conversation(), Some(other));
    // A click leaves the text alone, and so does Backspace but for its last letter.
    let (mut n, mut ui, open, _) = typing();
    ui.input(InputEvent::Click, &mut n, T + 20);
    assert_eq!(ui.open_conversation(), Some(open));
    key(&mut ui, &mut n, 8, T + 30);
    assert!(!ui.toast_open());
    assert_eq!(ui.chat_ref().unwrap().compose, "see you at nin");
    assert!(n.sent.is_empty());
}

/// The phone app deletes a channel and adds another one, which gets the free slot.
pub(crate) fn replace_channel(n: &mut FakeNode, idx: u8, name: &str, tag: u32) {
    let name = Name::try_from(name).unwrap();
    for c in n.channels.iter_mut().filter(|c| c.idx == idx) {
        c.name = name.clone();
        c.tag = tag;
    }
    for c in n.convs.iter_mut() {
        if c.id == ConvId::Channel(idx) {
            c.name = name.clone();
        }
    }
    n.tables_moved();
}

/// Opens the chat of the first channel and types `text`.
pub(crate) fn typing_in_a_channel(n: &mut FakeNode, text: &str) -> (Ui, u8) {
    let mut ui = settled(n);
    key(&mut ui, n, b'c', T);
    type_str(&mut ui, n, "..", T); // the Channels pill
    key(&mut ui, n, 13, T);
    let Some(ConvId::Channel(idx)) = ui.open_conversation() else {
        panic!("no channel open")
    };
    type_str(&mut ui, n, text, T);
    (ui, idx)
}

fn replaced_dialog(ui: &Ui) -> bool {
    matches!(
        ui.sheet_ref(),
        Some(crate::screens::overlay::Sheet::Dialog {
            kind: crate::screens::overlay::DialogKind::ChannelReplaced,
            ..
        })
    )
}

#[test]
fn text_for_a_channel_never_goes_to_the_one_that_took_its_slot() {
    // The same name is no proof: the tag tells the channels apart.
    for (name, synced) in [("Brand new", true), ("Public", true), ("Brand new", false)] {
        let mut n = FakeNode::sample();
        let (mut ui, idx) = typing_in_a_channel(&mut n, "secret");
        replace_channel(&mut n, idx, name, 99);
        if synced {
            ui.sync(&mut n, T + 10);
            assert_eq!(ui.open_conversation(), None);
            assert!(replaced_dialog(&ui), "it says why");
        }
        // The user types on and presses Enter: nothing goes out and nothing else happens.
        type_str(&mut ui, &mut n, if synced { " ra" } else { "" }, T + 20);
        key(&mut ui, &mut n, 13, T + 30);
        assert!(n.sent.is_empty() && n.adverts.is_empty());
        assert_eq!(ui.open_conversation(), None);
        ui.sync(&mut n, T + 40);
        // Opened again, the chat has the new name and an empty field, and sends.
        let mut ui = settled(&mut n);
        key(&mut ui, &mut n, b'c', T);
        type_str(&mut ui, &mut n, "..", T);
        key(&mut ui, &mut n, 13, T);
        assert_eq!(ui.open_conversation(), Some(ConvId::Channel(idx)));
        assert_eq!(ui.chat_ref().unwrap().title.as_str(), name);
        type_str(&mut ui, &mut n, "hi", T);
        key(&mut ui, &mut n, 13, T);
        assert_eq!(n.sent.len(), 1);
    }
}

#[test]
fn a_change_to_another_channel_leaves_the_open_chat_alone() {
    let mut n = FakeNode::sample();
    let (mut ui, idx) = typing_in_a_channel(&mut n, "secret");
    let other = n.channels.iter().map(|c| c.idx).find(|&i| i != idx);
    replace_channel(&mut n, other.unwrap(), "Brand new", 99);
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.chat_ref().unwrap().compose, "secret");
    // Deleted only: the chat stays until another channel takes the slot.
    let gone = n.channels.iter().position(|c| c.idx == idx).unwrap();
    let mut back = n.channels.remove(gone);
    n.tables_moved();
    ui.sync(&mut n, T + 20);
    assert_eq!(ui.chat_ref().unwrap().compose, "secret");
    back.tag = 99;
    n.channels.insert(gone, back);
    n.tables_moved();
    ui.sync(&mut n, T + 30);
    assert_eq!(ui.open_conversation(), None);
    assert!(replaced_dialog(&ui));
}

#[test]
fn a_sheet_on_a_message_goes_with_its_replaced_channel() {
    let mut n = FakeNode::sample();
    let (mut ui, idx) = typing_in_a_channel(&mut n, "");
    ball(&mut ui, &mut n, 0, -1, T + 5);
    key(&mut ui, &mut n, 13, T + 6);
    assert!(ui.sheet_open());
    replace_channel(&mut n, idx, "Brand new", 99);
    ui.sync(&mut n, T + 10);
    assert!(replaced_dialog(&ui) && ui.open_conversation().is_none());
}

#[test]
fn a_quick_reply_is_dropped_when_its_channel_is_replaced() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, ConvId::Channel(0));
    to_strip(&mut ui, &mut n, k);
    type_str(&mut ui, &mut n, "secret", T);
    assert_eq!(ui.quick_reply_target(), Some(ConvId::Channel(0)));
    replace_channel(&mut n, 0, "Brand new", 99);
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.quick_reply_target(), None);
    assert!(replaced_dialog(&ui));
    key(&mut ui, &mut n, 13, T + 20);
    assert!(n.sent.is_empty());
}

#[test]
fn a_half_typed_message_comes_back_when_its_chat_opens_again() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let text = |ui: &Ui| ui.chat_ref().expect("a chat").compose.clone();
    // Past the time in which a touch after a key does nothing.
    const T0: u32 = T + 1000;
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    let first = ui.open_conversation().expect("a chat");
    type_str(&mut ui, &mut n, "a long draft", T);
    // Looks at an older message, then wants to correct the text.
    ball(&mut ui, &mut n, 0, -1, T + 5);
    key(&mut ui, &mut n, 8, T + 10);
    assert_eq!(ui.open_conversation(), Some(first), "back in the field");
    assert_eq!(text(&ui), "a long draft");
    key(&mut ui, &mut n, 8, T + 11);
    assert_eq!(text(&ui), "a long draf");
    // Leaves the chat, and comes back.
    ball(&mut ui, &mut n, 0, -1, T + 12);
    ball(&mut ui, &mut n, -1, 0, T + 13);
    assert_eq!(ui.open_conversation(), None);
    key(&mut ui, &mut n, 13, T + 20);
    assert_eq!(ui.open_conversation(), Some(first));
    assert_eq!(text(&ui), "a long draf");
    // A second Enter does not send it.
    key(&mut ui, &mut n, 13, T + 21);
    assert!(n.sent.is_empty());
    key(&mut ui, &mut n, 8, T + 22);
    assert!(!ui.sheet_open());
    // Typing goes on at its end.
    type_str(&mut ui, &mut n, "t", T + 23);
    assert_eq!(text(&ui), "a long draft");
    // Another chat does not get it, and leaving that one empty does not lose it.
    tap(&mut ui, &mut n, 20, 36, T0);
    assert_eq!(ui.open_conversation(), None);
    ball(&mut ui, &mut n, 0, 1, T0 + 500);
    key(&mut ui, &mut n, 13, T0 + 501);
    assert_ne!(ui.open_conversation(), Some(first));
    assert_eq!(text(&ui), "");
    key(&mut ui, &mut n, 8, T0 + 502);
    ball(&mut ui, &mut n, 0, -1, T0 + 503);
    key(&mut ui, &mut n, 13, T0 + 504);
    assert_eq!(text(&ui), "a long draft");
    // Sent: it does not come back.
    ball(&mut ui, &mut n, 0, 1, T0 + 505);
    key(&mut ui, &mut n, 13, T0 + 506);
    assert_eq!(n.sent, ["a long draft"]);
    key(&mut ui, &mut n, 8, T0 + 507);
    assert_eq!(ui.open_conversation(), None);
    key(&mut ui, &mut n, 13, T0 + 508);
    assert_eq!(text(&ui), "");
    // An empty field: Backspace on the messages closes the chat, as before.
    key(&mut ui, &mut n, 8, T0 + 509);
    assert_eq!(ui.open_conversation(), None);
}

#[test]
fn a_kept_text_does_not_go_to_the_channel_that_took_the_slot() {
    let mut n = FakeNode::sample();
    let (mut ui, idx) = typing_in_a_channel(&mut n, "secret");
    ball(&mut ui, &mut n, 0, -1, T + 1);
    ball(&mut ui, &mut n, -1, 0, T + 2);
    assert_eq!(ui.open_conversation(), None);
    replace_channel(&mut n, idx, "Brand new", 99);
    ui.sync(&mut n, T + 10);
    assert!(!ui.sheet_open(), "no chat was open: nothing to say");
    key(&mut ui, &mut n, 13, T + 20);
    assert_eq!(ui.open_conversation(), Some(ConvId::Channel(idx)));
    assert_eq!(ui.chat_ref().unwrap().compose, "");
}

/// The reply typed on Home takes the field; the text kept for that chat waits.
#[test]
fn a_quick_reply_that_opens_its_chat_does_not_lose_the_kept_text() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let k = strip_row_of(&ui, amelie());
    to_strip(&mut ui, &mut n, k);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.open_conversation(), Some(amelie()));
    type_str(&mut ui, &mut n, "long", T);
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.open_conversation(), None);
    type_str(&mut ui, &mut n, "ok", T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.chat_ref().unwrap().compose, "ok");
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.sent, ["ok"]);
    key(&mut ui, &mut n, 8, T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.chat_ref().unwrap().compose, "long");
}

#[test]
fn no_toast_over_a_sheet() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, b'a', T);
    assert!(ui.sheet_open());
    n.arrive(amelie(), "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T + 5);
    assert!(!ui.toast_open());
}

#[test]
fn scrolled_up_chat_counts_new_messages_and_keeps_its_place() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, 0, -1, T);
    n.arrive(amelie(), "Am\u{e9}lie", "one", SAMPLE_NOW + 1);
    n.arrive(amelie(), "Am\u{e9}lie", "two", SAMPLE_NOW + 2);
    ui.sync(&mut n, T + 10);
    assert_eq!(n.convs[0].unread, 2, "not read while scrolled up");
    // Scroll back down: the pill goes and the chat is marked read.
    for _ in 0..6 {
        ball(&mut ui, &mut n, 0, 1, T + 20);
    }
    assert_eq!(n.convs[0].unread, 0);
}

#[test]
fn filter_narrows_lists_and_backspace_clears_before_going_home() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'o', T);
    type_str(&mut ui, &mut n, "rpt", T);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, 13, T); // the only match is a repeater: details sheet
    assert!(ui.sheet_open());
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(
        ui.section(),
        Some(Section::Contacts),
        "three characters erased, filter now empty"
    );
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.screen(), Screen::Home);
    // Space pages down when the filter is empty.
    key(&mut ui, &mut n, b'o', T);
    key(&mut ui, &mut n, b' ', T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.sheet_open() || ui.open_conversation().is_some());
}

#[test]
fn contacts_open_chats_or_details() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'o', T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.open_conversation(), Some(amelie()));
}

#[test]
fn sync_picks_up_changes_by_revision() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'e', T);
    let _ = ui.take_dirty();
    n.status.name = {
        let mut s = Name::new();
        let _ = s.push_str("Renamed");
        s
    };
    ui.sync(&mut n, T + 10);
    assert!(ui.take_dirty().is_empty(), "no revision change, no re-read");
    n.touch_status();
    ui.sync(&mut n, T + 20);
    assert!(!ui.take_dirty().is_empty());
}

// ---- hostile and random input -----------------------------------------------------------------------

#[test]
fn hostile_node_data_never_panics_and_strips_still_match() {
    let mut n = FakeNode::sample();
    let weird =
        "\u{0}\u{1b}[31m\r\n\ttab \u{200b}\u{202e}\u{4e2d}\u{6587}\u{1F600} \u{fffd}\u{7f}\u{85}";
    let long_word = "W".repeat(150);
    for (i, c) in n.contacts.iter_mut().enumerate() {
        c.name.clear();
        let _ = c.name.push_str(if i % 2 == 0 {
            weird
        } else {
            "iiiiiiiiiiiiiiiiiiiiiiiiiiiiiiii"
        });
    }
    for p in n.packets.iter_mut() {
        p.from.clear();
        let _ = p.from.push_str(weird);
    }
    n.revs.packets += 1;
    let conv = amelie();
    for text in [
        weird,
        long_word.as_str(),
        "",
        "\n\n\n\n",
        "   ",
        "a\u{300}\u{300}\u{300}",
    ] {
        n.arrive(conv, weird, text, SAMPLE_NOW);
        n.push_out(conv, text, SAMPLE_NOW, Delivery::Failed, true);
    }
    n.touch_status();
    let mut ui = Ui::new();
    ui.sync(&mut n, 1000);
    ui.skip_splash();
    assert_eq!(render_full(&ui), render_via_strips(&ui, STRIP_PIXELS));
    to_strip(&mut ui, &mut n, 0);
    assert_eq!(render_full(&ui), render_via_strips(&ui, STRIP_PIXELS));
    key(&mut ui, &mut n, 8, T);
    for section_key in *b"oarsec" {
        key(&mut ui, &mut n, 8, T);
        key(&mut ui, &mut n, section_key, T);
        if section_key == b'r' {
            key(&mut ui, &mut n, b'p', T);
            assert_eq!(render_full(&ui), render_via_strips(&ui, STRIP_PIXELS));
            key(&mut ui, &mut n, 8, T);
        }
        assert_eq!(render_full(&ui), render_via_strips(&ui, STRIP_PIXELS));
    }
    key(&mut ui, &mut n, 13, T);
    for _ in 0..40 {
        ball(&mut ui, &mut n, 0, -1, T);
        assert_eq!(render_full(&ui), render_via_strips(&ui, STRIP_PIXELS));
    }
}

#[test]
fn random_input_never_panics_and_strips_always_match() {
    let mut seed = 0x1234_5678_9ABC_DEF0u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    let mut n = FakeNode::sample();
    let mut ui = Ui::new();
    let mut now = 1000u32;
    ui.sync(&mut n, now);
    for step in 0..4000 {
        now = now.wrapping_add(next() % 900);
        if next() % 4 == 0 {
            // A touch burst: a tap, a drag or a messy sequence of samples (some out of range).
            let (x, y) = ((next() % 330) as u16, (next() % 250) as u16);
            let phases = [TouchPhase::Down, TouchPhase::Move, TouchPhase::Up];
            for k in 0..(next() % 5) {
                let phase = match (k, next() % 4) {
                    (0, _) => TouchPhase::Down,
                    (_, 0) => phases[(next() % 3) as usize],
                    (_, 1) => TouchPhase::Move,
                    _ => TouchPhase::Up,
                };
                let jitter = |v: u16, r: u32| v.wrapping_add((r % 90) as u16).wrapping_sub(30);
                let ev = InputEvent::Touch {
                    x: jitter(x, next()),
                    y: jitter(y, next()),
                    phase,
                };
                now = now.wrapping_add(next() % 400);
                ui.input(ev, &mut n, now);
            }
        }
        let ev = match next() % 10 {
            0..=3 => {
                InputEvent::Key(Key::from_keyboard_byte((next() % 256) as u8).unwrap_or(Key::Enter))
            }
            4 => InputEvent::Key(Key::Char(
                b"coarsep ,."
                    .get((next() % 10) as usize)
                    .copied()
                    .unwrap_or(b'c'),
            )),
            5 | 6 => InputEvent::Ball {
                dx: (next() % 3) as i8 - 1,
                dy: (next() % 3) as i8 - 1,
            },
            7 => InputEvent::Click,
            8 => InputEvent::Key(Key::Backspace),
            _ => InputEvent::Key(Key::Enter),
        };
        ui.input(ev, &mut n, now);
        match next() % 12 {
            0 => {
                n.arrive(amelie(), "A", "x y z", SAMPLE_NOW + step);
                ui.sync(&mut n, now);
            }
            1 => ui.tick(&mut n, now.wrapping_add(next() % 70_000)),
            2 => {
                n.touch_status();
                ui.sync(&mut n, now);
            }
            3 => {
                n.log_packet(PacketInfo {
                    time: Some(SAMPLE_NOW + step),
                    kind: PacketKind::from_payload_type((next() % 256) as u8),
                    from: Name::new(),
                    hops: (next() % 64) as u8,
                    snr_x4: Some((next() % 256) as u8 as i8),
                    rssi_dbm: Some(-((next() % 140) as i16)),
                });
                ui.sync(&mut n, now);
            }
            _ => {}
        }
        // Whatever happens, a quick reply only ever goes where it was started.
        if let Some(q) = ui.quick.as_ref() {
            assert!(q.text.len() <= home::QUICK_CAP);
        }
        let d = ui.take_dirty();
        assert!(d.rects().len() <= crate::dirty::MAX_DIRTY);
        if step % 97 == 0 {
            assert!(
                render_full(&ui) == render_via_strips(&ui, STRIP_PIXELS),
                "step {step}"
            );
        }
    }
}

#[test]
fn random_quick_replies_never_reach_the_wrong_conversation() {
    let mut seed = 0x0BAD_5EED_0000_0001u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    let convs: Vec<ConvId> = n.convs.iter().map(|c| c.id).collect();
    let mut now = T;
    let mut target: Option<ConvId> = None;
    for step in 0..3000u32 {
        now += 50;
        // What a send in this step may legitimately go to: the quick reply's target, or the
        // chat that is open.
        let allowed = ui.quick_reply_target().or(ui.open_conversation());
        let sent_before = n.sent.len();
        match next() % 8 {
            0 => {
                let c = convs[(next() as usize) % convs.len()];
                n.arrive(c, "X", "traffic", SAMPLE_NOW + step);
                ui.sync(&mut n, now);
            }
            1 => key(&mut ui, &mut n, 8, now),
            2 => key(&mut ui, &mut n, 13, now),
            3 => ball(&mut ui, &mut n, 0, (next() % 3) as i8 - 1, now),
            _ => key(&mut ui, &mut n, b"abc xyz"[(next() % 7) as usize], now),
        }
        if n.sent.len() > sent_before {
            let m = n.msgs.last().expect("sent");
            assert_eq!(Some(m.conv), allowed, "step {step}");
        }
        match (target, ui.quick_reply_target()) {
            (Some(a), Some(b)) => assert_eq!(a, b, "step {step}: the target moved"),
            (_, t) => target = t,
        }
        // Leave anything that is not Home, so the walk keeps exercising the strip.
        for _ in 0..20 {
            if ui.open_conversation().is_none() && !ui.sheet_open() && ui.screen() == Screen::Home {
                break;
            }
            if ui.sheet_open() {
                key(&mut ui, &mut n, 8, now);
            } else {
                ball(&mut ui, &mut n, -1, 0, now);
                if let Some(chat) = ui.chat_mut() {
                    chat.focus = Focus::Messages;
                }
            }
        }
    }
}

// ---- snapshots ----------------------------------------------------------------------------------------

fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots")
}

#[test]
fn snapshots_match_the_checked_in_pngs() {
    let bless = std::env::var_os("EM_UI_BLESS").is_some_and(|v| v == "1");
    let dir = snapshot_dir();
    let mut failures: Vec<String> = Vec::new();
    let mut all: Vec<_> = scenarios()
        .iter()
        .map(|(name, ui)| (*name, render_full(ui)))
        .collect();
    all.push(("app-sample", crate::sim_app::sample_picture()));
    assert!(all.len() >= 30);
    for (name, px) in &all {
        let png = to_png(px, 1);
        let path = dir.join(std::format!("{name}.png"));
        if bless {
            std::fs::create_dir_all(&dir).expect("snapshot dir");
            std::fs::write(&path, &png).expect("write snapshot");
            continue;
        }
        let Ok(want) = std::fs::read(&path) else {
            failures.push(std::format!(
                "{name}: missing snapshot (run with EM_UI_BLESS=1)"
            ));
            continue;
        };
        let same = match (decode_png(&want), decode_png(&png)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if !same {
            let actual = dir.join(std::format!("{name}.actual.png"));
            let _ = std::fs::write(&actual, &png);
            failures.push(std::format!("{name}: differs (wrote {})", actual.display()));
        }
    }
    if !bless {
        // Orphans: a snapshot nobody renders any more.
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let f = e.file_name().to_string_lossy().to_string();
                if let Some(stem) = f.strip_suffix(".png")
                    && !stem.ends_with(".actual")
                    && !all.iter().any(|(n, _)| *n == stem)
                {
                    failures.push(std::format!("{f}: orphan snapshot"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn strip_plan_with_the_full_list_matches_the_firmware_loop() {
    // The firmware renders each dirty rect in strips of STRIP_PIXELS: 12 rows of 320.
    let plan: Vec<Rect> = StripPlan::new(&DirtyList::full(), STRIP_PIXELS).collect();
    assert_eq!(plan.len(), 20);
    assert!(plan.iter().all(|r| r.area() as usize <= STRIP_PIXELS));
}

// ---- review fixes ----------------------------------------------------------------------------------

#[test]
fn messages_arriving_with_the_screen_off_stay_unread_until_wake() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', 5000);
    key(&mut ui, &mut n, 13, 5000);
    assert_eq!(n.convs[0].unread, 0);
    ui.tick(&mut n, 5000 + SCREEN_TIMEOUT_MS);
    assert!(!ui.screen_on());
    let conv = amelie();
    n.arrive(conv, "Am\u{e9}lie", "while dark", SAMPLE_NOW + 1);
    ui.sync(&mut n, 5000 + SCREEN_TIMEOUT_MS + 10);
    assert_eq!(n.convs[0].unread, 1, "not marked read on a dark screen");
    // The waking input is swallowed and marks the pinned chat read.
    key(&mut ui, &mut n, b'x', 70_000);
    assert!(ui.screen_on());
    assert_eq!(n.convs[0].unread, 0);
    // A message that lands after the timeout but before any tick is not read either.
    n.arrive(conv, "Am\u{e9}lie", "late", SAMPLE_NOW + 2);
    ui.sync(&mut n, 70_000 + SCREEN_TIMEOUT_MS + 5);
    assert_eq!(n.convs[0].unread, 1);
}

#[test]
fn a_message_sent_from_the_phone_is_shown_but_is_not_a_new_message_to_read() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', 5000);
    key(&mut ui, &mut n, 13, 5000);
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, -1, 5000);
    }
    let conv = amelie();
    let before = n.msgs.len();
    n.push_out_via_app(
        conv,
        "from the phone",
        SAMPLE_NOW + 1,
        Delivery::Sent,
        false,
    );
    ui.sync(&mut n, 5010);
    assert_eq!(n.msgs.len(), before + 1);
    assert_eq!(
        ui.chat_mut().expect("chat open").new_count,
        0,
        "own message: no pill"
    );
    assert_eq!(n.convs[0].unread, 0);
    n.arrive(conv, "Am\u{e9}lie", "reply", SAMPLE_NOW + 2);
    ui.sync(&mut n, 5020);
    assert_eq!(ui.chat_mut().expect("chat open").new_count, 1);
}

#[test]
fn other_conversations_traffic_keeps_the_scrolled_back_history() {
    let mut n = FakeNode::sample();
    let conv = amelie();
    for i in 0..300u32 {
        n.push_in(
            conv,
            "Am\u{e9}lie",
            "older text",
            SAMPLE_NOW - 100_000 + i,
            Route::Unknown,
            None,
        );
    }
    n.refresh_for_test();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    for _ in 0..1800 {
        ball(&mut ui, &mut n, 0, -1, T);
    }
    let (loaded, scroll) = ui.chat_state().expect("chat");
    assert!(loaded > 200 && scroll > 200, "{loaded} {scroll}");
    // Traffic in another conversation bumps the global messages revision.
    n.arrive(ConvId::Channel(0), "Kowalski", "elsewhere", SAMPLE_NOW + 9);
    ui.sync(&mut n, T + 50);
    assert_eq!(ui.chat_state(), Some((loaded, scroll)));
    // Traffic in the open one still arrives, without losing depth or place.
    n.arrive(conv, "Am\u{e9}lie", "here", SAMPLE_NOW + 10);
    ui.sync(&mut n, T + 60);
    let (l2, s2) = ui.chat_state().expect("chat");
    assert_eq!(
        l2,
        loaded.min(crate::screens::chat::MAX_LOADED),
        "depth is capped, oldest dropped"
    );
    assert!(l2 <= crate::screens::chat::MAX_LOADED);
    assert!(s2 > 200, "the reader stays scrolled back: {s2}");
}

// ---- Esc -----------------------------------------------------------------------------------------

/// Esc goes back like Backspace on every section, Radio included: one step out of a page or the
/// packet log, then Home. Home itself stays put.
#[test]
fn esc_goes_back_on_every_section() {
    const ESC: u8 = 0x1B;
    for s in Section::ALL {
        let mut n = FakeNode::sample();
        let mut ui = booted(&mut n);
        ui.open_section(s);
        key(&mut ui, &mut n, ESC, 5000);
        assert_eq!(ui.screen(), Screen::Home, "{s:?}");
    }
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, ESC, 5000);
    assert_eq!(ui.screen(), Screen::Home);
    // The packet log first, then the section.
    ui.open_section(Section::Radio);
    ui.radio_activate(1);
    key(&mut ui, &mut n, ESC, 5100);
    assert_eq!(ui.screen(), Screen::Section(Section::Radio));
    key(&mut ui, &mut n, ESC, 5200);
    assert_eq!(ui.screen(), Screen::Home);
}
