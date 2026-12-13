//! The screen in a time zone: the picker, the clock, the day dividers, the list times and the
//! rows that depend on the zone. (The rule engine: `tz`; the formatting: `format`.)

use crate::model::*;
use crate::screens::overlay::Sheet;
use crate::screens::settings::{Kind, Page};
use crate::sim::*;
use crate::text::{self, Face};
use crate::tz::{self, Tz};

const T: u32 = 2000;

/// 2026-03-08T09:59:30Z: thirty seconds before US Pacific time springs forward.
const BEFORE_SPRING: u32 = 1_772_964_000 - 30;

fn row(ui: &crate::app::Ui, id: SettingId) -> &crate::screens::settings::InfoRow {
    ui.info_rows
        .iter()
        .find(|r| r.kind == Kind::Setting(id))
        .expect("row")
}

#[test]
fn a_node_without_a_zone_setting_shows_the_manual_offset() {
    let mut n = FakeNode::sample();
    let ui = booted(&mut n);
    assert_eq!(ui.tz(), Tz::UTC);
    n.put(SettingId::TimeZone, SettingValue::Int(345));
    let mut ui = booted(&mut n);
    assert_eq!(ui.tz(), Tz::manual(345));
    assert_eq!(ui.clock_text().as_str(), "18:26");
    // The phone app changes the offset: the clock follows at the next sync.
    n.put(SettingId::TimeZone, SettingValue::Int(-720));
    ui.sync(&mut n, T);
    assert_eq!(ui.clock_text().as_str(), "00:41");
    n.put(SettingId::TimeZone, SettingValue::Int(840));
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.clock_text().as_str(), "02:41");
}

#[test]
fn the_picker_chooses_the_zone_and_the_clock_follows() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::TimeZoneName, T);
    // Manual offset is the current choice; H jumps to Hawaii.
    key(&mut ui, &mut n, b'h', T);
    key(&mut ui, &mut n, 13, T);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.value_of(SettingId::TimeZoneName),
        Some(SettingValue::Int(3))
    );
    assert_eq!(ui.tz(), Tz::new(3, 0));
    assert!(ui.editor().is_none());
    // SAMPLE_NOW is 12:41 UTC; Hawaii is UTC-10.
    assert_eq!(ui.clock_text().as_str(), "02:41");
    // The row shows the name, and the manual offset is greyed.
    assert_eq!(
        row(&ui, SettingId::TimeZoneName).value.as_str(),
        "Hawaii (Honolulu)"
    );
    assert_eq!(
        row(&ui, SettingId::TimeZone).disabled,
        Some("Set Time zone to Manual offset first.")
    );
}

#[test]
fn the_manual_offset_row_is_open_only_for_the_manual_zone() {
    let mut n = FakeNode::sample();
    let ui = open_page(&mut n, Page::Mesh, T);
    assert_eq!(
        row(&ui, SettingId::TimeZoneName).value.as_str(),
        "Manual offset"
    );
    assert_eq!(row(&ui, SettingId::TimeZone).disabled, None);
    n.put(SettingId::TimeZoneName, SettingValue::Int(6));
    let ui = open_page(&mut n, Page::Mesh, T);
    assert!(row(&ui, SettingId::TimeZone).disabled.is_some());
    // The manual row says its offset in words even while it is greyed.
    n.put(SettingId::TimeZone, SettingValue::Int(330));
    let ui = open_page(&mut n, Page::Mesh, T);
    assert_eq!(row(&ui, SettingId::TimeZone).value.as_str(), "UTC+5:30");
}

#[test]
fn an_unknown_zone_id_counts_as_manual() {
    let mut n = FakeNode::sample();
    n.put(SettingId::TimeZoneName, SettingValue::Int(200));
    n.put(SettingId::TimeZone, SettingValue::Int(60));
    let ui = booted(&mut n);
    assert_eq!(ui.tz().named().map(|z| z.label), None);
    assert_eq!(ui.clock_text().as_str(), "13:41");
    n.put(SettingId::TimeZoneName, SettingValue::Int(-5));
    let mut ui = booted(&mut n);
    assert_eq!(ui.tz(), Tz::manual(60));
    ui.sync(&mut n, T);
}

#[test]
fn every_zone_name_fits_its_row_and_the_picker() {
    let body = Face::Body.font();
    let small = Face::Small.font();
    let row_label = text::width(&body, crate::setting::label(SettingId::TimeZoneName)) as i32;
    for z in tz::ZONES.iter() {
        // A settings row: the name, a gap, the zone, the chevron; 304 px wide.
        let w = text::width(&body, z.label) as i32;
        assert!(row_label + 24 + w + 16 <= 304, "{} is {w} px", z.label);
        // The picker: label and description each on a line of 290 px.
        assert!(w <= 290, "{}", z.label);
        assert!(text::width(&small, z.desc) as i32 <= 290, "{}", z.desc);
    }
}

#[test]
fn a_zone_change_redraws_and_the_same_zone_does_not() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    let _ = ui.take_dirty();
    n.put(SettingId::TimeZoneName, SettingValue::Int(0));
    ui.sync(&mut n, T);
    assert!(ui.take_dirty().is_empty(), "the same zone changes nothing");
    n.put(SettingId::TimeZoneName, SettingValue::Int(35));
    ui.sync(&mut n, T + 10);
    assert!(!ui.take_dirty().is_empty());
    assert_eq!(ui.clock_text().as_str(), "18:11");
}

#[test]
fn the_clock_text_changes_only_when_the_minute_does() {
    let mut n = FakeNode::sample();
    n.put(SettingId::TimeZoneName, SettingValue::Int(36)); // Nepal, +5:45
    let mut ui = booted(&mut n);
    assert_eq!(ui.clock_text().as_str(), "18:26");
    let _ = ui.take_dirty();
    // 12:41:00 UTC plus a few seconds is the same minute: nothing to draw.
    ui.tick(&mut n, 1000 + 5_000);
    assert!(ui.take_dirty().is_empty());
}

#[test]
fn the_clock_changes_at_the_daylight_saving_transition() {
    let mut n = FakeNode::sample();
    n.put(SettingId::TimeZoneName, SettingValue::Int(6)); // US Pacific
    n.status.clock = Some(BEFORE_SPRING);
    n.touch_status();
    let mut ui = booted(&mut n);
    assert_eq!(ui.clock_text().as_str(), "01:59");
    // Thirty seconds on, 02:00 PST does not exist: the wall clock reads 03:00 PDT.
    let _ = ui.take_dirty();
    ui.tick(&mut n, 1000 + 30_000);
    assert_eq!(ui.clock_text().as_str(), "03:00");
    assert!(!ui.take_dirty().is_empty());
    // The tick deadline is the next minute on the wall clock.
    assert!(ui.next_deadline().is_some());
}

#[test]
fn midnight_is_the_zones_midnight() {
    // Nepal (+5:45): the day starts at 18:15 UTC.
    let mut n = multi_day_node();
    n.put(SettingId::TimeZoneName, SettingValue::Int(36));
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    let today = ui.chat_ref().and_then(|c| c.today()).expect("a clock");
    assert_eq!(today, crate::format::day_of(SAMPLE_NOW, Tz::new(36, 0)));
    // SAMPLE_NOW is 12:41:07 UTC = 18:26 local: 5 h 33 m 53 s to local midnight.
    let to_midnight = (5 * 3600 + 33 * 60 + 53) * 1000;
    let _ = ui.take_dirty();
    ui.tick(&mut n, T + to_midnight - 2000);
    let c = ui.chat_ref().and_then(|c| c.today());
    assert_eq!(c, Some(today), "not yet");
    ui.tick(&mut n, T + to_midnight + 2000);
    assert_eq!(ui.chat_ref().and_then(|c| c.today()), Some(today + 1));
    assert!(!ui.take_dirty().is_empty());
}

#[test]
fn the_message_sheet_and_the_chat_follow_a_zone_change() {
    let mut n = multi_day_node();
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    key(&mut ui, &mut n, 13, T);
    assert!(matches!(ui.sheet_ref(), Some(Sheet::Message { tz, .. }) if *tz == Tz::UTC));
    n.put(SettingId::TimeZoneName, SettingValue::Int(49));
    ui.sync(&mut n, T + 10);
    assert!(matches!(
        ui.sheet_ref(),
        Some(Sheet::Message { tz, .. }) if *tz == Tz::new(49, 0)
    ));
    ui.sync(&mut n, T + 20);
    let chat = ui.chat_ref().expect("chat");
    // The first divider is for the day the newest message falls on in UTC+14, a day later
    // than in UTC for the one sent at 12:41.
    assert_eq!(
        chat.today(),
        Some(crate::format::day_of(SAMPLE_NOW, Tz::new(49, 0)))
    );
}
