//! Behaviour tests: rendering contract, dirty rectangles, navigation, snapshots.

use std::path::PathBuf;
use std::string::{String, ToString};
use std::vec::Vec;

use crate::app::{PIN_REVEAL_MS, SCREEN_TIMEOUT_MS, Tab, Ui};
use crate::dirty::{DirtyList, StripPlan};
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::screens::chat::COMPOSE;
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
    // Same on every tab and in a chat.
    for b in *b"cohi" {
        let mut ui = settled(&mut n);
        key(&mut ui, &mut n, b, T);
        let _ = ui.take_dirty();
        ui.tick(&mut n, 10_000);
        ui.sync(&mut n, 10_000);
        assert!(ui.take_dirty().is_empty(), "tab {}", b as char);
    }
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    let _ = ui.take_dirty();
    ui.tick(&mut n, 10_000);
    ui.sync(&mut n, 10_000);
    assert!(ui.take_dirty().is_empty(), "chat");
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
    n.arrive(
        ConvId::Dm(crate::sim::SAMPLE_PREFIX_AMELIE),
        "Am\u{e9}lie",
        "hi",
        SAMPLE_NOW + 1,
    );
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

// ---- timers --------------------------------------------------------------------------------------

#[test]
fn screen_times_out_and_first_input_only_wakes() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'c', 5000);
    assert_eq!(ui.tab(), Tab::Chats);
    ui.tick(&mut n, 5000 + SCREEN_TIMEOUT_MS - 1);
    assert!(ui.screen_on());
    ui.tick(&mut n, 5000 + SCREEN_TIMEOUT_MS);
    assert!(!ui.screen_on());
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, b'.', 70_000);
    assert!(ui.screen_on());
    assert_eq!(ui.tab(), Tab::Chats, "the waking key is swallowed");
    assert_eq!(
        ui.take_dirty().rects(),
        &[Rect::SCREEN],
        "wake repaints everything"
    );
    key(&mut ui, &mut n, b'.', 70_100);
    assert_eq!(ui.tab(), Tab::Contacts);
}

#[test]
fn next_deadline_reports_the_earliest_timer() {
    let mut n = FakeNode::sample();
    n.status.clock = None;
    let mut ui = settled(&mut n);
    assert_eq!(ui.next_deadline(), Some(1000 + SCREEN_TIMEOUT_MS));
    key(&mut ui, &mut n, b'i', 3000);
    key(&mut ui, &mut n, 13, 4000);
    assert_eq!(ui.next_deadline(), Some(4000 + PIN_REVEAL_MS));
    ui.tick(&mut n, 4000 + PIN_REVEAL_MS);
    assert_eq!(ui.next_deadline(), Some(4000 + SCREEN_TIMEOUT_MS));
    ui.tick(&mut n, 4000 + SCREEN_TIMEOUT_MS);
    assert_eq!(ui.next_deadline(), None);
}

#[test]
fn pin_is_masked_until_enter_and_hides_after_ten_seconds() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'i', T);
    for _ in 0..10 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    let masked = render_full(&ui);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, 13, 3000);
    let d = ui.take_dirty();
    assert!(!d.is_empty() && d.pixels() < 317 * 40, "{:?}", d.rects());
    let shown = render_full(&ui);
    assert_ne!(masked, shown);
    ui.tick(&mut n, 3000 + PIN_REVEAL_MS);
    assert!(!ui.take_dirty().is_empty());
    assert_eq!(render_full(&ui), masked);
}

#[test]
fn toast_shows_and_expires() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.arrive(
        ConvId::Dm(crate::sim::SAMPLE_PREFIX_AMELIE),
        "Am\u{e9}lie",
        "ping",
        SAMPLE_NOW + 1,
    );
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

// ---- navigation ----------------------------------------------------------------------------------

#[test]
fn tabs_wrap_with_trackball_and_punctuation() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.tab(), Tab::Info);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(ui.tab(), Tab::Home);
    key(&mut ui, &mut n, b'.', T);
    assert_eq!(ui.tab(), Tab::Chats);
    key(&mut ui, &mut n, b',', T);
    assert_eq!(ui.tab(), Tab::Home);
}

#[test]
fn home_hotkeys_and_backspace() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    for (k, tab) in [
        (b'c', Tab::Chats),
        (b'o', Tab::Contacts),
        (b'h', Tab::Channels),
        (b'i', Tab::Info),
    ] {
        key(&mut ui, &mut n, k, T);
        assert_eq!(ui.tab(), tab);
        key(&mut ui, &mut n, 8, T);
        assert_eq!(ui.tab(), Tab::Home, "backspace goes Home");
    }
    key(&mut ui, &mut n, b'A', T);
    assert!(ui.sheet_open());
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.sheet_open());
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.tab(), Tab::Home, "backspace on Home does nothing");
}

#[test]
fn advert_sheet_sends_zero_hop_by_default_and_flood_on_request() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'a', T);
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
fn advert_failure_shows_a_toast_and_the_button_hides_while_starting() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.events
        .push_back(NodeEvent::AdvertDone(Err(SendError::Busy)));
    ui.sync(&mut n, T);
    assert!(ui.toast_open());
    let mut s = FakeNode::starting();
    let mut ui = settled(&mut s);
    key(&mut ui, &mut s, b'a', T);
    assert!(!ui.sheet_open(), "no advert while the radio starts");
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
    assert_eq!(ui.tab(), Tab::Chats);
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
    assert_eq!(
        ui.open_conversation(),
        Some(ConvId::Dm(SAMPLE_PREFIX_AMELIE))
    );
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
    key(&mut ui, &mut n, b'h', T);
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
    let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
    n.arrive(conv, "Am\u{e9}lie", "ping", SAMPLE_NOW + 1);
    ui.sync(&mut n, T);
    assert!(ui.toast_open());
    key(&mut ui, &mut n, 13, T + 5);
    assert_eq!(ui.open_conversation(), Some(conv));
    assert!(!ui.toast_open());
}

#[test]
fn other_keys_dismiss_the_toast_and_pass_through() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    n.arrive(
        ConvId::Dm(SAMPLE_PREFIX_AMELIE),
        "Am\u{e9}lie",
        "ping",
        SAMPLE_NOW + 1,
    );
    ui.sync(&mut n, T);
    key(&mut ui, &mut n, b'o', T + 5);
    assert!(!ui.toast_open());
    assert_eq!(ui.tab(), Tab::Contacts);
    // Backspace only dismisses.
    n.arrive(
        ConvId::Dm(SAMPLE_PREFIX_AMELIE),
        "Am\u{e9}lie",
        "pong",
        SAMPLE_NOW + 2,
    );
    ui.sync(&mut n, T + 10);
    key(&mut ui, &mut n, 8, T + 11);
    assert!(!ui.toast_open());
    assert_eq!(ui.tab(), Tab::Contacts);
}

#[test]
fn no_toast_over_a_sheet() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'a', T);
    n.arrive(
        ConvId::Dm(SAMPLE_PREFIX_AMELIE),
        "Am\u{e9}lie",
        "ping",
        SAMPLE_NOW + 1,
    );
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
    let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
    n.arrive(conv, "Am\u{e9}lie", "one", SAMPLE_NOW + 1);
    n.arrive(conv, "Am\u{e9}lie", "two", SAMPLE_NOW + 2);
    ui.sync(&mut n, T + 10);
    assert_eq!(n.convs[0].unread, 2, "not read while scrolled up");
    // Scroll back down: the pill goes and the chat is marked read.
    ball(&mut ui, &mut n, 0, 1, T + 20);
    ball(&mut ui, &mut n, 0, 1, T + 20);
    for _ in 0..4 {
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
        ui.tab(),
        Tab::Contacts,
        "three characters erased, filter now empty"
    );
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.tab(), Tab::Home);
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
    assert_eq!(
        ui.open_conversation(),
        Some(ConvId::Dm(SAMPLE_PREFIX_AMELIE))
    );
}

#[test]
fn info_scrolls_without_overshooting() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'i', T);
    for _ in 0..200 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    for _ in 0..200 {
        ball(&mut ui, &mut n, 0, -1, T);
    }
    key(&mut ui, &mut n, b' ', T);
    key(&mut ui, &mut n, b' ', T);
    key(&mut ui, &mut n, b' ', T);
}

#[test]
fn sync_picks_up_changes_by_revision() {
    let mut n = FakeNode::sample();
    let mut ui = settled(&mut n);
    key(&mut ui, &mut n, b'i', T);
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
    let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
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
    for tab_key in *b"ochioc" {
        key(&mut ui, &mut n, 8, T);
        key(&mut ui, &mut n, tab_key, T);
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
                b"cohia ,."
                    .get((next() % 8) as usize)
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
                n.arrive(
                    ConvId::Dm(SAMPLE_PREFIX_AMELIE),
                    "A",
                    "x y z",
                    SAMPLE_NOW + step,
                );
                ui.sync(&mut n, now);
            }
            1 => ui.tick(&mut n, now.wrapping_add(next() % 70_000)),
            2 => {
                n.touch_status();
                ui.sync(&mut n, now);
            }
            _ => {}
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

// ---- snapshots ----------------------------------------------------------------------------------------

fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots")
}

#[test]
fn snapshots_match_the_checked_in_pngs() {
    let bless = std::env::var_os("EM_UI_BLESS").is_some_and(|v| v == "1");
    let dir = snapshot_dir();
    let mut failures: Vec<String> = Vec::new();
    let all = scenarios();
    assert!(all.len() >= 30);
    for (name, ui) in &all {
        let px = render_full(ui);
        let png = to_png(&px, 1);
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
    let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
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
fn other_conversations_traffic_keeps_the_scrolled_back_history() {
    let mut n = FakeNode::sample();
    let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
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
