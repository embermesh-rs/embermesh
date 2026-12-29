//! Behaviour tests of the chat day dividers, the Device page's GPS rows and the splash that
//! waits for the card. (The settings editors: `settings_tests`.)

use std::vec::Vec;

use crate::app::{SPLASH_MAX_MS, SPLASH_MIN_MS, Ui};
use crate::model::*;
use crate::screens::settings::{self, Kind};
use crate::sim::*;
use crate::theme::CONTENT;

const T: u32 = 2000;

// ---- day dividers ---------------------------------------------------------------------------

#[test]
fn a_chat_over_several_days_has_a_divider_per_day_and_none_without_a_clock() {
    let mut n = multi_day_node();
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    let chat = ui.chat_ref().expect("chat open");
    assert_eq!(chat.today(), Some(format_day(SAMPLE_NOW)));
    // Four days: 9 days ago, 3 days ago, yesterday, today.
    assert_eq!(chat.day_rows(), 4);

    let mut n = multi_day_node();
    n.status.clock = None;
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    let chat = ui.chat_ref().expect("chat open");
    assert_eq!(chat.today(), None);
    assert_eq!(chat.day_rows(), 0, "no clock, no dividers");
}

fn format_day(t: u32) -> u32 {
    crate::format::day_of(t, crate::tz::Tz::UTC)
}

#[test]
fn the_dividers_follow_the_clock_and_midnight_without_losing_the_place() {
    let mut n = multi_day_node();
    n.status.clock = None;
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, -1, T);
    }
    let before = ui.chat_ref().and_then(|c| c.selected()).map(|m| m.id);
    // The clock becomes valid: dividers appear, the selected message stays.
    n.status.clock = Some(SAMPLE_NOW);
    n.touch_status();
    ui.sync(&mut n, T + 10);
    let chat = ui.chat_ref().expect("chat open");
    assert_eq!(chat.day_rows(), 4);
    assert_eq!(chat.selected().map(|m| m.id), before);
    // Midnight passes on the minute tick: "Today" becomes "Yesterday" (one day more), and the
    // view is redrawn.
    let _ = ui.take_dirty();
    let to_midnight = (86_400 - SAMPLE_NOW % 86_400) * 1000;
    ui.tick(&mut n, T + 10 + to_midnight);
    let chat = ui.chat_ref().expect("chat open");
    assert_eq!(chat.today(), Some(format_day(SAMPLE_NOW) + 1));
    assert!(!ui.take_dirty().is_empty());
}

#[test]
fn a_divider_is_not_a_message_target() {
    let mut n = multi_day_node();
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    let chat = ui.chat_ref().expect("chat open");
    // Every pixel row of the message area maps to a message or to nothing; the divider rows
    // map to nothing.
    let hits: Vec<Option<usize>> = (CONTENT.y..CONTENT.y + 160)
        .map(|y| chat.message_at(y))
        .collect();
    assert!(hits.iter().any(|h| h.is_none()));
    assert!(hits.iter().any(|h| h.is_some()));
}

#[test]
fn messages_without_a_time_start_no_day() {
    let mut c = crate::screens::chat::Chat::new(
        ConvId::Channel(0),
        crate::screens::chat::fallback_title(),
        crate::theme::CHATS,
        160,
    );
    let mut m = FakeNode::sample();
    let mut msgs: Vec<Message> = m.msgs.drain(..).take(3).collect();
    for x in &mut msgs {
        x.time = 0;
    }
    c.set_today(Some(format_day(SAMPLE_NOW)));
    c.set_messages(msgs);
    assert_eq!(c.day_rows(), 0);
}

#[test]
fn dividers_only_move_forward_whatever_the_senders_clocks_say() {
    let day = 86_400;
    let today = format_day(SAMPLE_NOW);
    let chat_with = |times: &[u32]| {
        let mut c = crate::screens::chat::Chat::new(
            ConvId::Channel(0),
            crate::screens::chat::fallback_title(),
            crate::theme::CHATS,
            160,
        );
        let mut m = FakeNode::sample();
        let base = m.msgs.drain(..).next().expect("a sample message");
        let msgs = times
            .iter()
            .enumerate()
            .map(|(i, &t)| Message {
                id: MsgId(1000 + i as u32),
                time: t,
                ..base.clone()
            })
            .collect();
        c.set_today(Some(today));
        c.set_messages(msgs);
        c.divider_days()
    };
    // Today, a sender with its clock in 2023, today again: one "Today", no flapping.
    let y2023 = 1_690_000_000;
    assert_eq!(
        chat_with(&[SAMPLE_NOW - 60, y2023, SAMPLE_NOW]),
        [today],
        "no 2023 divider, no second Today"
    );
    // Days in order, with one older message in between: dividers for the forward moves only.
    assert_eq!(
        chat_with(&[
            SAMPLE_NOW - 3 * day,
            SAMPLE_NOW - day,
            SAMPLE_NOW - 2 * day,
            SAMPLE_NOW
        ]),
        [today - 3, today - 1, today]
    );
    // A clock ahead (a day after today) starts no day and holds none of the later ones back.
    assert_eq!(
        chat_with(&[SAMPLE_NOW - day, SAMPLE_NOW + 5 * day, SAMPLE_NOW]),
        [today - 1, today]
    );
    // An old message first, then only skewed ones: just the first day.
    assert_eq!(chat_with(&[y2023, y2023 - day]), [format_day(y2023)]);
    assert!(chat_with(&[]).is_empty());
}

// ---- splash -------------------------------------------------------------------------------------

#[test]
fn the_splash_waits_while_the_card_is_opened_but_not_past_three_seconds() {
    for busy in [
        StorageState::Starting,
        StorageState::Working {
            what: StorageJob::Opening,
            pct: 10,
        },
    ] {
        let mut n = FakeNode::sample();
        n.set_storage(|s| s.state = busy);
        let mut ui = Ui::new();
        ui.sync(&mut n, 100);
        ui.tick(&mut n, 100 + SPLASH_MIN_MS);
        assert!(ui.splash_open(), "card still opening");
        n.set_storage(|s| s.state = StorageState::Ready);
        ui.sync(&mut n, 2500);
        assert!(!ui.splash_open(), "card open: Home");
        let mut n = FakeNode::sample();
        n.set_storage(|s| s.state = busy);
        let mut ui = Ui::new();
        ui.sync(&mut n, 100);
        ui.tick(&mut n, 100 + SPLASH_MAX_MS);
        assert!(!ui.splash_open(), "never past the maximum");
    }
    // Other card states do not hold it.
    for st in [
        StorageState::NoCard,
        StorageState::NeedsConsent,
        StorageState::Lost,
        StorageState::NotWritable,
        StorageState::Working {
            what: StorageJob::Backup,
            pct: 1,
        },
    ] {
        let mut n = FakeNode::sample();
        n.set_storage(|s| s.state = st);
        let mut ui = Ui::new();
        ui.sync(&mut n, 100);
        ui.tick(&mut n, 100 + SPLASH_MIN_MS);
        assert!(!ui.splash_open(), "{st:?}");
    }
}

// ---- status bar battery -----------------------------------------------------------------------

#[test]
fn the_battery_field_fits_100_percent() {
    let f = crate::text::Face::Small.font();
    assert!(crate::text::width(&f, "100%") as i32 <= crate::app::BATT_LABEL_W);
}

// ---- GPS rows of the Device page ---------------------------------------------------------------

fn device_page(s: &NodeStatus) -> Vec<settings::InfoRow> {
    settings::build(
        settings::Page::Device,
        &settings::PageCtx {
            status: s,
            states: &Vec::new(),
            reveal: false,
            restart_pending: false,
        },
    )
}

fn device_rows(gps: Option<GpsStatus>) -> Vec<(&'static str, std::string::String)> {
    let mut s = FakeNode::sample().status;
    s.gps = gps;
    device_page(&s)
        .into_iter()
        .filter(|r| matches!(r.label, "GPS" | "Position" | "Last position"))
        .map(|r| (r.label, r.value.as_str().into()))
        .collect()
}

#[test]
fn the_device_page_shows_the_gps_state_and_position() {
    // No receiver: no rows.
    assert!(device_rows(None).is_empty());
    let fix = GpsStatus {
        found: true,
        on: true,
        fix: true,
        sats: 9,
        position_e6: Some((48_117_300, -11_516_667)),
        alt_m: Some(-3),
        pos_at_ms: Some(0),
    };
    assert_eq!(
        device_rows(Some(fix)),
        [
            ("GPS", "Fix \u{b7} 9 satellites".into()),
            ("Position", "48.11730, -11.51666".into()),
        ]
    );
    // Searching again after a fix: the last position.
    let searching = GpsStatus {
        fix: false,
        sats: 2,
        ..fix
    };
    assert_eq!(
        device_rows(Some(searching)),
        [
            ("GPS", "Searching \u{b7} 2 satellites".into()),
            ("Last position", "48.11730, -11.51666".into()),
        ]
    );
    let cold = GpsStatus {
        sats: 0,
        position_e6: None,
        ..searching
    };
    assert_eq!(device_rows(Some(cold)), [("GPS", "Searching".into())]);
    // Switched off: the state, and the last position it had.
    let off = GpsStatus { on: false, ..fix };
    let rows = device_rows(Some(off));
    assert_eq!(rows[0], ("GPS", "Off".into()));
    assert_eq!(rows[1].0, "Last position");
    assert_eq!(rows.len(), 2);
    // No module answered: only that.
    assert_eq!(
        device_rows(Some(GpsStatus::default())),
        [("GPS", "Not found".into())]
    );
}

#[test]
fn the_gps_rows_fit_their_columns() {
    let mut s = FakeNode::sample().status;
    s.gps = Some(GpsStatus {
        found: true,
        on: true,
        fix: true,
        sats: 255,
        position_e6: Some((-89_999_999, -179_999_999)),
        alt_m: Some(-12_345),
        pos_at_ms: Some(0),
    });
    let rows = device_page(&s);
    let f = crate::text::Face::Body.font();
    let mut seen = 0;
    for r in rows.iter().filter(|r| r.kind == Kind::Info) {
        // A value is never cut by its 48-byte buffer, and both columns fit as drawn.
        assert!(r.value.len() < 48, "{}: {}", r.label, r.value);
        if matches!(r.label, "GPS" | "Position" | "Last position") {
            seen += 1;
            assert!(crate::text::width(&f, r.label) <= 108, "{}", r.label);
            assert!(crate::text::width(&f, &r.value) <= 180, "{}", r.value);
        }
    }
    assert_eq!(seen, 2);
    assert!(crate::text::width(&f, "Last position") <= 108);
}
