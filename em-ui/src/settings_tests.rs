//! Behaviour tests of the Settings section: every editor (ranges, special values, typing,
//! cancel and revert, refusals in the node's words, confirm defaults), the pages (navigation,
//! dependency greying, pending values), the restart flow, hold-to-repeat, the brightness preview,
//! the screen timeout, the legacy settings path, and random input over all of it.

use std::string::String;
use std::vec::Vec;

use crate::STRIP_PIXELS;
use crate::app::{SAVED_FLASH_MS, SCREEN_TIMEOUT_MS, Section, Ui};
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::presets::PRESETS;
use crate::screens::edit::{self, Change};
use crate::screens::editor::{self, Ed, Editor};
use crate::screens::overlay::Sheet;
use crate::screens::settings::{self, Entry, Kind, Page};
use crate::setting;
use crate::sim::*;
use crate::text::{self, Face};

const T: u32 = 2000;

fn enter(ui: &mut Ui, n: &mut FakeNode) {
    key(ui, n, 13, T);
}

fn bksp(ui: &mut Ui, n: &mut FakeNode) {
    key(ui, n, 8, T);
}

fn up(ui: &mut Ui, n: &mut FakeNode) {
    ball(ui, n, 0, -1, T);
}

fn down(ui: &mut Ui, n: &mut FakeNode) {
    ball(ui, n, 0, 1, T);
}

fn confirm(ui: &Ui) -> Option<(Change, usize)> {
    match ui.sheet_ref() {
        Some(Sheet::Confirm { change, sel }) => Some((change.clone(), *sel)),
        _ => None,
    }
}

fn number(ui: &Ui) -> &editor::NumberEd {
    match ui.editor().map(|e| &e.ed) {
        Some(Ed::Number(n)) => n,
        e => panic!("not a number editor: {e:?}"),
    }
}

fn refusal(ui: &Ui) -> Option<String> {
    ui.editor()
        .and_then(|e| e.refusal.as_ref())
        .map(|r| r.as_str().into())
}

fn center(r: crate::geom::Rect) -> (u16, u16) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

/// Syncs until the node has nothing left to answer (a list sends one change per answer).
fn settle(ui: &mut Ui, n: &mut FakeNode, now: u32) {
    for i in 0..20 {
        ui.sync(n, now + i);
    }
}

// ---- name, and the Save sheet it keeps --------------------------------------------------------

#[test]
fn the_name_is_typed_confirmed_and_saved_through_the_node() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, T);
    type_str(&mut ui, &mut n, "-2", T);
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("the Save sheet");
    assert_eq!(sel, 0, "Save is the default for a name");
    assert_eq!(change.lines()[0].1.as_str(), "ZDeck01-2");
    assert!(
        n.settings_cmds.is_empty(),
        "nothing before the confirmation"
    );
    enter(&mut ui, &mut n);
    let mut want = Name::new();
    let _ = want.push_str("ZDeck01-2");
    assert_eq!(n.settings_cmds, [SettingsCommand::SetName(want)]);
    ui.sync(&mut n, T + 10);
    assert!(ui.editor().is_none(), "an applied change closes the editor");
    assert_eq!(
        ui.flash_ref(),
        Some(("Saved. The node has its new name.", false))
    );
    assert_eq!(ui.node_status().map(|s| s.name.as_str()), Some("ZDeck01-2"));
    // "Saved" leaves the hint bar after 1.5 s.
    ui.tick(&mut n, T + 10 + SAVED_FLASH_MS);
    assert_eq!(ui.flash_ref(), None);
}

#[test]
fn leaving_an_editor_any_way_changes_nothing() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, T);
    for _ in 0..7 {
        bksp(&mut ui, &mut n);
    }
    assert!(ui.editor().is_some(), "an empty field stays open");
    enter(&mut ui, &mut n);
    assert!(ui.sheet_ref().is_none(), "an empty name is not offered");
    bksp(&mut ui, &mut n);
    assert!(ui.editor().is_none(), "Backspace on empty leaves");
    enter(&mut ui, &mut n);
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(ui.editor().is_none(), "trackball left leaves");
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "x", T);
    enter(&mut ui, &mut n);
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n); // the sheet's Cancel
    assert!(ui.sheet_ref().is_none());
    assert!(
        ui.editor().is_some(),
        "cancel keeps the text for another try"
    );
    // Cancel by touch.
    let (x, y) = center(editor::CANCEL);
    tap(&mut ui, &mut n, x, y, 5000);
    assert!(ui.editor().is_none());
    // Unchanged: Enter just leaves.
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none() && ui.sheet_ref().is_none());
    assert!(n.settings_cmds.is_empty() && n.set_log.is_empty());
}

#[test]
fn a_rule_breaking_value_is_refused_before_the_node_hears_of_it() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, T);
    type_str(&mut ui, &mut n, ":x", T);
    enter(&mut ui, &mut n);
    assert!(ui.sheet_ref().is_none());
    let r = refusal(&ui).expect("a refusal");
    assert!(r.starts_with("Cannot contain"), "{r}");
    assert!(n.settings_cmds.is_empty());
    // Typing again clears it: it was about the old value.
    bksp(&mut ui, &mut n);
    assert_eq!(refusal(&ui), None);
}

#[test]
fn the_nodes_refusal_is_shown_in_its_own_words() {
    let mut n = FakeNode::sample();
    n.refuse = Some((SettingId::Name, "Error: name in use"));
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, T);
    type_str(&mut ui, &mut n, "z", T);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(refusal(&ui).as_deref(), Some("Error: name in use"));
    assert_eq!(ui.node_status().map(|s| s.name.as_str()), Some("ZDeck01"));
}

// ---- radio: presets, the restart flow, busy ------------------------------------------------------

#[test]
fn presets_confirm_on_cancel_and_the_restart_waits_in_the_menu() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Radio, T);
    assert_eq!(
        ui.info_rows[ui.info_sel].kind,
        Kind::Setting(SettingId::Radio)
    );
    enter(&mut ui, &mut n);
    let Some(Ed::Choice(c)) = ui.editor().map(|e| &e.ed) else {
        panic!("no preset list");
    };
    assert_eq!(
        PRESETS[c.sel].name, "Canada",
        "the current settings' first preset"
    );
    enter(&mut ui, &mut n);
    assert!(
        ui.editor().is_none() && ui.sheet_ref().is_none(),
        "the current one is no change"
    );
    enter(&mut ui, &mut n);
    key(&mut ui, &mut n, b'a', T); // Australia
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("sheet");
    assert_eq!(sel, 1, "Cancel is the default");
    assert_eq!(change.body(), Some(edit::RADIO_WARN));
    enter(&mut ui, &mut n);
    assert!(n.settings_cmds.is_empty());
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(
        n.settings_cmds,
        [SettingsCommand::SetRadio(PRESETS[0].radio)]
    );
    ui.sync(&mut n, T + 10);
    let (change, sel) = confirm(&ui).expect("the restart question");
    assert_eq!(change, Change::Restart { radio: true });
    assert_eq!(sel, 0, "Restart now is the default");
    // Later: the Preset row shows the saved preset as pending, the page offers Restart, and the
    // menu leads with "Restart to apply".
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    let row = &ui.info_rows[0];
    assert_eq!(row.tag, settings::Tag::Pending);
    assert_eq!(row.value.as_str(), "Australia");
    assert!(ui.info_rows.iter().any(|r| r.kind == Kind::RestartApply));
    bksp(&mut ui, &mut n);
    assert_eq!(ui.menu[0], Entry::Restart(1));
    assert_eq!(
        ui.menu[ui.settings_sel],
        Entry::Page(Page::Radio),
        "the focus stays on Radio"
    );
    up(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n); // Restart now
    assert_eq!(n.settings_cmds.last(), Some(&SettingsCommand::Restart));
    ui.sync(&mut n, T + 20);
    assert!(ui.toast_open());
}

#[test]
fn a_second_change_while_the_first_waits_is_refused_as_busy() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Radio, T);
    enter(&mut ui, &mut n);
    key(&mut ui, &mut n, b'a', T);
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(n.setting_results.len(), 1, "the answer is not read yet");
    bksp(&mut ui, &mut n);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::TxPower), T);
    enter(&mut ui, &mut n);
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(refusal(&ui).as_deref(), Some("Busy. Try again."));
    assert_eq!(n.settings_cmds.len(), 1, "the power never reached the node");
    ui.sync(&mut n, T + 10);
    assert!(matches!(
        confirm(&ui),
        Some((Change::Restart { radio: true }, 0))
    ));
}

// ---- the numeric stepper ----------------------------------------------------------------------

#[test]
fn the_stepper_keeps_to_the_range_and_does_not_clamp_typed_values() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Radio, SettingId::TxPower, T);
    assert_eq!(number(&ui).value, 22);
    up(&mut ui, &mut n);
    key(&mut ui, &mut n, b'+', T);
    assert_eq!(number(&ui).value, 22, "22 is the cap");
    // Out of range typed: kept as typed, Save refused, the rule line warns.
    type_str(&mut ui, &mut n, "30", T);
    assert_eq!(number(&ui).current(), Some(30));
    assert!(!number(&ui).valid());
    enter(&mut ui, &mut n);
    assert!(ui.sheet_ref().is_none() && ui.editor().is_some());
    // Backspace erases the typing, then the value it had comes back.
    bksp(&mut ui, &mut n);
    bksp(&mut ui, &mut n);
    assert_eq!(number(&ui).entry, None);
    assert_eq!(number(&ui).value, 22);
    // A minus starts a negative number where the range has them.
    type_str(&mut ui, &mut n, "-9", T);
    assert_eq!(number(&ui).current(), Some(-9));
    for _ in 0..50 {
        down(&mut ui, &mut n);
    }
    assert_eq!(number(&ui).value, -9, "the floor");
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("sheet");
    assert_eq!(sel, 1, "Cancel is the default for TX power");
    assert_eq!(change.lines()[0].1.as_str(), "-9 dBm");
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(n.settings_cmds, [SettingsCommand::SetTxPower(-9)]);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        confirm(&ui).map(|c| c.0),
        Some(Change::Restart { radio: false })
    );
}

#[test]
fn special_values_sit_below_the_range_and_zero_selects_them() {
    let mut n = FakeNode::sample();
    n.put(SettingId::FloodRetries, SettingValue::Int(2));
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FloodRetryWait, T);
    assert_eq!(number(&ui).value, 0, "Auto");
    up(&mut ui, &mut n);
    assert_eq!(number(&ui).value, 500, "up from Auto: the lowest");
    down(&mut ui, &mut n);
    assert_eq!(number(&ui).value, 0);
    up(&mut ui, &mut n);
    up(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "0", T);
    assert!(number(&ui).valid(), "typing 0 selects Auto");
    assert!(!number(&ui).changed());
    bksp(&mut ui, &mut n);
    // The chip, by touch.
    let chip = (0..240u16)
        .find(|&y| ui.editor().and_then(|e| e.hit(40, y, ctx(&ui))) == Some(editor::Hit::Chip(0)))
        .expect("an Auto chip");
    tap(&mut ui, &mut n, 40, chip, 5000);
    assert_eq!(number(&ui).value, 0);
    // Two specials (Off, Default): the nearest first going down.
    let mut ui = open_setting(&mut n, Page::Device, SettingId::BatteryAlert, T);
    assert_eq!(number(&ui).value, -1, "Default");
    up(&mut ui, &mut n);
    assert_eq!(number(&ui).value, 0, "Off");
    up(&mut ui, &mut n);
    assert_eq!(number(&ui).value, 1);
    down(&mut ui, &mut n);
    down(&mut ui, &mut n);
    assert_eq!(number(&ui).value, -1);
}

fn ctx(ui: &Ui) -> editor::Ctx<'_> {
    editor::Ctx {
        contacts: &ui.contacts,
    }
}

#[test]
fn coarse_buttons_show_only_for_long_ranges_and_log_steps_walk_round_values() {
    let mut n = FakeNode::sample();
    let ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    assert!(number(&ui).coarse_shown(), "59 steps");
    let mut ui = ui;
    let (x, y) = center(crate::geom::Rect::new(264, 52, 48, 44));
    assert_eq!(
        ui.editor().and_then(|e| e.hit(x, y, ctx(&ui))),
        Some(editor::Hit::CoarsePlus)
    );
    tap(&mut ui, &mut n, x, y, 5000);
    assert_eq!(number(&ui).value, 90, "+30");
    let ui = open_setting(&mut n, Page::Display, SettingId::Brightness, T);
    assert!(!number(&ui).coarse_shown(), "9 steps");
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    let mut ui = open_setting(&mut n, Page::Location, SettingId::GpsInterval, T);
    assert!(
        !number(&ui).coarse_shown(),
        "log steps have no coarse buttons"
    );
    up(&mut ui, &mut n);
    assert_eq!(number(&ui).value, 900);
    for _ in 0..20 {
        up(&mut ui, &mut n);
    }
    assert_eq!(number(&ui).value, 604_800);
    type_str(&mut ui, &mut n, "45", T);
    enter(&mut ui, &mut n);
    settle(&mut ui, &mut n, T + 10);
    assert_eq!(
        n.value_of(SettingId::GpsInterval),
        Some(SettingValue::Int(45))
    );
}

#[test]
fn cancel_reverts_and_saves_nothing() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    up(&mut ui, &mut n);
    up(&mut ui, &mut n);
    bksp(&mut ui, &mut n);
    assert!(ui.editor().is_none());
    assert!(n.set_log.is_empty());
    enter(&mut ui, &mut n);
    assert_eq!(number(&ui).value, 60, "it opens at the saved value again");
}

// ---- sound: the volume of apps ----------------------------------------------------------------

#[test]
fn a_new_volume_is_saved_and_heard_once_it_is_confirmed() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Sound, SettingId::AppVolume, T);
    // Moving over the levels plays nothing.
    down(&mut ui, &mut n);
    down(&mut ui, &mut n);
    assert!(n.samples.is_empty() && n.set_log.is_empty());
    enter(&mut ui, &mut n);
    settle(&mut ui, &mut n, T + 10);
    assert_eq!(n.value_of(SettingId::AppVolume), Some(SettingValue::Int(3)));
    assert_eq!(n.samples, [3]);
    assert!(ui.editor().is_none());
    // Off is silent, and is kept.
    let mut ui = open_setting(&mut n, Page::Sound, SettingId::AppVolume, T);
    for _ in 0..3 {
        up(&mut ui, &mut n);
    }
    enter(&mut ui, &mut n);
    settle(&mut ui, &mut n, T + 10);
    assert_eq!(n.value_of(SettingId::AppVolume), Some(SettingValue::Int(0)));
    assert_eq!(n.samples, [3]);
}

/// Chooses the row `steps` above the one with the focus, and has the node refuse it.
fn refused_volume(steps: usize, why: &'static str) -> (FakeNode, Ui) {
    let mut n = FakeNode::sample();
    n.refuse = Some((SettingId::AppVolume, why));
    let mut ui = open_setting(&mut n, Page::Sound, SettingId::AppVolume, T);
    if steps == 0 {
        down(&mut ui, &mut n);
    }
    for _ in 0..steps {
        up(&mut ui, &mut n);
    }
    enter(&mut ui, &mut n);
    (n, ui)
}

/// What the row on the Sound page says.
fn volume_row(n: &mut FakeNode) -> Option<SettingValue> {
    let ui = open_page(n, Page::Sound, T);
    let state = settings::state(&ui.settings_states, SettingId::AppVolume);
    state.map(|st| st.value.clone())
}

#[test]
fn a_volume_the_flash_did_not_take_is_said_and_can_be_tried_again() {
    use crate::setting::{VOLUME_HELD, VOLUME_LOST};
    // A step up: nothing has changed.
    let (mut n, mut ui) = refused_volume(0, VOLUME_LOST);
    ui.sync(&mut n, T + 10);
    assert_eq!(refusal(&ui).as_deref(), Some(VOLUME_LOST));
    let said = std::format!("Not saved: {VOLUME_LOST}");
    assert_eq!(ui.flash_ref(), Some((said.as_str(), true)));
    assert_eq!(volume_row(&mut n), Some(SettingValue::Int(1)));
    n.refuse = None;
    enter(&mut ui, &mut n);
    settle(&mut ui, &mut n, T + 20);
    assert!(ui.editor().is_none());
    assert_eq!(ui.flash_ref(), Some(("Saved", false)));
    assert_eq!(volume_row(&mut n), Some(SettingValue::Int(2)));
    // Off: it holds all the same, and the row says so.
    let (mut n, mut ui) = refused_volume(1, VOLUME_HELD);
    n.put(SettingId::AppVolume, SettingValue::Int(0));
    ui.sync(&mut n, T + 10);
    assert_eq!(refusal(&ui).as_deref(), Some(VOLUME_HELD));
    assert_eq!(volume_row(&mut n), Some(SettingValue::Int(0)));
    n.refuse = None;
    enter(&mut ui, &mut n);
    settle(&mut ui, &mut n, T + 20);
    assert!(ui.editor().is_none());
    assert_eq!(
        n.set_log.last().map(|(id, _)| *id),
        Some(SettingId::AppVolume)
    );
    // Both lines fit.
    let font = crate::text::Face::Small.font();
    for why in [VOLUME_HELD, VOLUME_LOST] {
        let line = std::format!("Not saved: {why}");
        assert!(crate::text::width(&font, &line) <= 304, "{line}");
    }
}

#[cfg(feature = "apps")]
#[test]
fn a_sample_without_memory_is_said_and_the_level_kept() {
    let mut n = FakeNode::sample();
    n.shelf_on = true;
    n.no_sample = true;
    let mut ui = open_setting(&mut n, Page::Sound, SettingId::AppVolume, T);
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    settle(&mut ui, &mut n, T + 10);
    let toast = ui.toast.as_ref().expect("a toast");
    assert_eq!(toast.title.as_str(), "No sample");
    assert_eq!(toast.text.as_str(), "Not enough memory now.");
    assert_eq!(n.value_of(SettingId::AppVolume), Some(SettingValue::Int(2)));
}

#[test]
fn a_node_without_sound_has_no_sound_page() {
    let mut n = FakeNode::sample();
    n.missing.push(SettingId::AppVolume);
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'e', T);
    assert!(!ui.menu.contains(&settings::Entry::Page(Page::Sound)));
    assert!(ui.menu.contains(&settings::Entry::Page(Page::Display)));
}

#[test]
fn a_volume_that_cannot_be_set_now_says_why() {
    let mut n = FakeNode::sample();
    n.off_now
        .push((SettingId::AppVolume, "Sound is not available now."));
    let mut ui = open_page(&mut n, Page::Sound, T);
    let row = &ui.info_rows[0];
    assert_eq!(row.help(), Some("Sound is not available now."));
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none());
}

#[test]
fn a_volume_alone_does_not_make_a_node_with_settings() {
    // A node of the older kind, which offers only its name, radio and power, beside a platform with a
    // loudspeaker.
    let mut n = FakeNode::sample();
    let keep = SettingId::AppVolume;
    n.missing = SettingId::ALL
        .iter()
        .copied()
        .filter(|id| *id != keep)
        .collect();
    let ui = open_page(&mut n, Page::Radio, T);
    assert!(settings::state(&ui.settings_states, SettingId::TxPower).is_some());
}

// ---- display: brightness preview and the screen timeout -----------------------------------------

#[test]
fn brightness_previews_live_and_reverts_on_cancel() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::Brightness, T);
    down(&mut ui, &mut n);
    assert_eq!(n.previews.last(), Some(&Some(90)));
    for _ in 0..20 {
        down(&mut ui, &mut n);
    }
    assert_eq!(n.previews.last(), Some(&Some(10)), "never below the floor");
    // An invalid typed value is not previewed.
    type_str(&mut ui, &mut n, "5", T);
    assert_eq!(n.previews.last(), Some(&Some(10)));
    bksp(&mut ui, &mut n);
    bksp(&mut ui, &mut n);
    assert_eq!(n.previews.last(), Some(&None), "cancel ends the preview");
    assert!(n.set_log.is_empty());
    // Save keeps the new level, and the preview ends with the editor.
    enter(&mut ui, &mut n);
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.value_of(SettingId::Brightness),
        Some(SettingValue::Int(90))
    );
    assert_eq!(ui.display_prefs().brightness_pct, 90);
    assert_eq!(n.previews.last(), Some(&None));
}

#[test]
fn a_brightness_editor_cancelled_by_touch_ends_the_preview() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::Brightness, T);
    down(&mut ui, &mut n);
    assert_eq!(n.previews.last(), Some(&Some(90)));
    let (x, y) = (0..320u16)
        .flat_map(|x| (0..240u16).map(move |y| (x, y)))
        .find(|&(x, y)| {
            ui.editor().and_then(|e| e.hit(x, y, ctx(&ui))) == Some(editor::Hit::Cancel)
        })
        .expect("a Cancel button");
    // Past the palm lockout that the last key started.
    tap(&mut ui, &mut n, x, y, T + 5_000);
    assert!(ui.editor().is_none(), "the editor closed");
    assert_eq!(n.previews.last(), Some(&None), "touch ends the preview too");
    assert!(n.set_log.is_empty(), "nothing saved");
}

#[test]
fn the_screen_timeout_ends_a_brightness_preview_unsaved() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::Brightness, T);
    down(&mut ui, &mut n);
    down(&mut ui, &mut n);
    assert_eq!(n.previews.last(), Some(&Some(80)));
    ui.tick(&mut n, T + SCREEN_TIMEOUT_MS + 1000);
    assert!(!ui.screen_on());
    assert!(ui.editor().is_none(), "closed as Cancel closes it");
    assert_eq!(
        n.previews.last(),
        Some(&None),
        "back to the saved brightness"
    );
    assert!(n.set_log.is_empty(), "nothing saved");
    assert_eq!(
        n.value_of(SettingId::Brightness),
        Some(SettingValue::Int(100))
    );
    // Another editor stays open through the timeout.
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    ui.tick(&mut n, T + SCREEN_TIMEOUT_MS + 1000);
    assert!(ui.editor().is_some());
}

#[test]
fn the_screen_timeout_comes_from_the_setting() {
    let mut n = FakeNode::sample();
    n.put(SettingId::ScreenTimeout, SettingValue::Int(5));
    let mut ui = booted(&mut n);
    assert_eq!(ui.screen_timeout_ms(), 5000);
    ui.tick(&mut n, 1000 + 4999);
    assert!(ui.screen_on());
    ui.tick(&mut n, 1000 + 5000);
    assert!(!ui.screen_on());
    // A node without display prefs: 60 s.
    let mut n = FakeNode::sample();
    n.generic = false;
    let ui = booted(&mut n);
    assert_eq!(ui.screen_timeout_ms(), SCREEN_TIMEOUT_MS);
    // A change applies at once.
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    type_str(&mut ui, &mut n, "300", T);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.screen_timeout_ms(), 300_000);
}

#[test]
fn a_message_wakes_the_screen_only_when_allowed_and_no_phone_is_connected() {
    for (wake, connected, woken) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let mut n = FakeNode::sample();
        n.status.ble.connected = connected;
        n.put(SettingId::WakeOnMessage, SettingValue::Bool(wake));
        let mut ui = booted(&mut n);
        ui.tick(&mut n, 1000 + SCREEN_TIMEOUT_MS);
        assert!(!ui.screen_on());
        let conv = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
        n.arrive(conv, "Am\u{e9}lie", "hi", SAMPLE_NOW + 1);
        ui.sync(&mut n, 1000 + SCREEN_TIMEOUT_MS + 10);
        assert_eq!(ui.screen_on(), woken, "wake {wake} connected {connected}");
    }
}

// ---- toggles ------------------------------------------------------------------------------------

#[test]
fn a_toggle_flips_on_enter_only_and_says_saved_or_why_not() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::RadioAdvanced, T);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::MultiAcks), T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert!(n.set_log.is_empty(), "right does not flip");
    assert_eq!(ui.settings_page, Some(Page::RadioAdvanced));
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.set_log,
        [(SettingId::MultiAcks, SettingValue::Bool(true))]
    );
    assert_eq!(ui.flash_ref(), Some(("Saved", false)));
    assert_eq!(ui.info_rows[ui.info_sel].toggle, Some(true));
    // Refused: the node's words in the hint bar, the row keeps its value.
    n.refuse = Some((SettingId::MultiAcks, "Error: not now"));
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 20);
    assert_eq!(ui.flash_ref(), Some(("Not saved: Error: not now", true)));
    assert_eq!(ui.info_rows[ui.info_sel].toggle, Some(true));
}

#[test]
fn confirm_toggles_ask_first_with_cancel_as_default() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Bluetooth, T);
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("sheet");
    assert_eq!(sel, 1);
    assert_eq!(change.body(), Some(edit::BLE_OFF_WARN));
    enter(&mut ui, &mut n);
    assert!(n.set_log.is_empty());
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    // Bluetooth is live: in effect at once, nothing waits for a restart.
    assert_eq!(n.pending_of(SettingId::Bluetooth), None);
    assert_eq!(
        n.value_of(SettingId::Bluetooth),
        Some(SettingValue::Bool(false))
    );
    assert!(!n.status.ble.enabled);
    assert!(confirm(&ui).is_none());
    // Client repeat.
    let mut ui = open_page(&mut n, Page::RadioAdvanced, T);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::ClientRepeat), T);
    enter(&mut ui, &mut n);
    assert_eq!(
        confirm(&ui).map(|c| (c.0.body(), c.1)),
        Some((Some(edit::REPEAT_WARN), 1))
    );
}

// ---- pickers --------------------------------------------------------------------------------------

#[test]
fn the_enum_picker_bullets_the_current_value_and_jumps_by_letter() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::DataMessages, T);
    let Some(Ed::Choice(c)) = ui.editor().map(|e| &e.ed) else {
        panic!("picker");
    };
    assert_eq!(c.item(c.sel).0, "On");
    assert!(c.is_current(c.sel) && !c.is_current(0));
    key(&mut ui, &mut n, b'a', T);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.value_of(SettingId::DataMessages),
        Some(SettingValue::Int(2))
    );
    assert!(ui.editor().is_none());
}

#[test]
fn the_multi_select_writes_every_bit_on_save() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::AutoAddTypes, T);
    down(&mut ui, &mut n);
    down(&mut ui, &mut n);
    key(&mut ui, &mut n, b' ', T); // Room
    up(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n); // Chat off
    for _ in 0..6 {
        down(&mut ui, &mut n);
    }
    enter(&mut ui, &mut n); // Save
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.value_of(SettingId::AutoAddTypes),
        Some(SettingValue::Bits(AUTO_ADD_REPEATER | AUTO_ADD_ROOM))
    );
    // Nothing ticked is allowed, and says so.
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::AutoAddTypes, T);
    let (x, _) = center(editor::bits_row(1));
    tap(&mut ui, &mut n, x, editor::bits_row(1).y + 5, 5000);
    tap(&mut ui, &mut n, x, editor::bits_row(2).y + 5, 5500);
    let Some(Ed::Bits(b)) = ui.editor().map(|e| &e.ed) else {
        panic!("bits");
    };
    assert_eq!(b.bits, 0);
    let (sx, sy) = center(editor::SAVE);
    tap(&mut ui, &mut n, sx, sy, 6000);
    ui.sync(&mut n, 6010);
    assert_eq!(
        n.value_of(SettingId::AutoAddTypes),
        Some(SettingValue::Bits(0))
    );
}

// ---- the contact list -----------------------------------------------------------------------------

#[test]
fn the_list_editor_stages_adds_and_removals_until_save() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FindAllow, T);
    assert_eq!(
        ui.editor().map(|e| e.header_right()).as_deref(),
        Some("2 of 8")
    );
    enter(&mut ui, &mut n); // Add
    // A listed contact cannot be picked again.
    down(&mut ui, &mut n); // Amélie, already in the list
    enter(&mut ui, &mut n);
    let Some(Ed::List(l)) = ui.editor().map(|e| &e.ed) else {
        panic!("list");
    };
    assert!(l.pick.is_some(), "still picking");
    // Type to filter, then pick.
    type_str(&mut ui, &mut n, "bj", T);
    enter(&mut ui, &mut n);
    let Some(Ed::List(l)) = ui.editor().map(|e| &e.ed) else {
        panic!("list");
    };
    assert!(l.pick.is_none());
    assert_eq!(l.entries.len(), 3);
    assert_eq!(l.entries[2].name.as_str(), "Bj\u{f6}rn");
    // The unknown key: Backspace marks it removed, Enter restores, Backspace again.
    up(&mut ui, &mut n);
    bksp(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    bksp(&mut ui, &mut n);
    assert_eq!(
        ui.editor().map(|e| e.header_right()).as_deref(),
        Some("2 of 8")
    );
    assert!(n.list_log.is_empty(), "staged, not sent");
    for _ in 0..5 {
        down(&mut ui, &mut n);
    }
    enter(&mut ui, &mut n); // Save
    settle(&mut ui, &mut n, T + 10);
    assert!(ui.editor().is_none());
    assert_eq!(
        n.list_log,
        [(false, [0xC0, 0xFF, 0xEE, 1, 2, 3, 4, 5]), (true, key8(3))]
    );
    let mut want = KeyList::new();
    let _ = want.push(key8(2));
    let _ = want.push(key8(3));
    assert_eq!(
        n.value_of(SettingId::FindAllow),
        Some(SettingValue::List(want))
    );
}

#[test]
fn a_full_list_offers_no_add_and_a_tap_asks_remove_or_keep() {
    let mut n = FakeNode::sample();
    let mut full = KeyList::new();
    for i in 1..=8u8 {
        let _ = full.push(key8(i));
    }
    n.put(SettingId::FindAllow, SettingValue::List(full));
    let mut ui = open_setting(&mut n, Page::Mesh, SettingId::FindAllow, T);
    enter(&mut ui, &mut n);
    let Some(Ed::List(l)) = ui.editor().map(|e| &e.ed) else {
        panic!("list");
    };
    assert!(l.full() && l.pick.is_none(), "List full (8)");
    // Tap the first entry: Remove / Keep.
    let y = crate::theme::CONTENT.y + editor::LIST_ROW_H + 10;
    tap(&mut ui, &mut n, 100, y, 5000);
    let Some(Ed::List(l)) = ui.editor().map(|e| &e.ed) else {
        panic!("list");
    };
    assert_eq!(l.mini, Some(0));
    let (kx, ky) = center(editor::CANCEL);
    tap(&mut ui, &mut n, kx, ky, 5500); // Keep
    tap(&mut ui, &mut n, 100, y, 6000);
    let (rx, ry) = center(editor::SAVE);
    tap(&mut ui, &mut n, rx, ry, 6500); // Remove
    let Some(Ed::List(l)) = ui.editor().map(|e| &e.ed) else {
        panic!("list");
    };
    assert!(l.entries[0].removed && !l.full());
}

// ---- the PIN --------------------------------------------------------------------------------------

#[test]
fn the_pin_needs_a_matching_repeat_and_the_rule_and_never_prints() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, T);
    let pin = |ui: &Ui| match ui.editor().map(|e| &e.ed) {
        Some(Ed::Pin(p)) => (p.value(), p.problem(), p.show),
        _ => panic!("pin editor"),
    };
    type_str(&mut ui, &mut n, "012345", T);
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "012345", T);
    assert_eq!(pin(&ui).0, None, "a leading zero is refused");
    assert_eq!(pin(&ui).1, Some(setting::PIN_RULE));
    enter(&mut ui, &mut n);
    assert!(ui.sheet_ref().is_none());
    for _ in 0..13 {
        bksp(&mut ui, &mut n);
    }
    assert!(ui.editor().is_some());
    type_str(&mut ui, &mut n, "654321", T);
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "654322", T);
    assert_eq!(pin(&ui).1, Some("The PINs do not match."));
    key(&mut ui, &mut n, 9, T);
    assert!(pin(&ui).2, "Tab shows the digits");
    bksp(&mut ui, &mut n);
    key(&mut ui, &mut n, b'1', T);
    assert_eq!(pin(&ui).0, Some(654_321));
    let dbg = std::format!("{:?}", ui.editor());
    assert!(!dbg.contains("654321") && !dbg.contains("54321"), "{dbg}");
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("sheet");
    assert_eq!(sel, 1, "Cancel is the default");
    assert_eq!(change.body(), Some(edit::PIN_WARN));
    assert!(!std::format!("{change:?}").contains("654321"));
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(n.set_log, [(SettingId::BlePin, SettingValue::Pin(654_321))]);
    ui.sync(&mut n, T + 10);
    // 0 alone is the default PIN.
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, T);
    type_str(&mut ui, &mut n, "0", T);
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "0", T);
    assert_eq!(pin(&ui).0, Some(0));
    // Leaving wipes the digits.
    let Some(Editor { ed: Ed::Pin(p), .. }) = ui.editor_mut() else {
        panic!("pin editor");
    };
    p.wipe();
    assert!(p.fields.iter().all(setting::Pin::is_wiped));
    bksp(&mut ui, &mut n);
    bksp(&mut ui, &mut n);
    assert!(ui.editor().is_none());
}

// ---- custom radio ---------------------------------------------------------------------------------

#[test]
fn the_custom_radio_takes_four_fields_and_the_node_has_the_last_word() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Radio, T);
    focus_row(&mut ui, &mut n, Kind::CustomRadio, T);
    enter(&mut ui, &mut n);
    let radio = |ui: &Ui| match ui.editor().map(|e| &e.ed) {
        Some(Ed::Radio(r)) => r.clone(),
        _ => panic!("radio editor"),
    };
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none(), "unchanged: Enter leaves");
    focus_row(&mut ui, &mut n, Kind::CustomRadio, T);
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "3000", T);
    assert_eq!(
        radio(&ui).freq_khz(),
        None,
        "Frequency must be 150 to 2500 MHz"
    );
    enter(&mut ui, &mut n);
    assert!(ui.sheet_ref().is_none());
    for _ in 0..4 {
        bksp(&mut ui, &mut n);
    }
    type_str(&mut ui, &mut n, "906.875", T);
    down(&mut ui, &mut n);
    for _ in 0..20 {
        key(&mut ui, &mut n, b'+', T);
    }
    assert_eq!(radio(&ui).bw, 500_000, "the widest LoRa bandwidth");
    down(&mut ui, &mut n);
    for _ in 0..20 {
        key(&mut ui, &mut n, b'-', T);
    }
    assert_eq!(radio(&ui).sf, 5);
    down(&mut ui, &mut n);
    ball(&mut ui, &mut n, 1, 0, T);
    assert_eq!(radio(&ui).cr, 6);
    let want = RadioParams {
        freq_khz: 906_875,
        bw_hz: 500_000,
        sf: 5,
        cr: 6,
    };
    assert_eq!(radio(&ui).params(), Some(want));
    n.refuse = Some((SettingId::Radio, "Error: unsupported radio params"));
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("sheet");
    assert_eq!((change.body(), sel), (Some(edit::RADIO_WARN_CUSTOM), 1));
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        refusal(&ui).as_deref(),
        Some("Error: unsupported radio params")
    );
    // Accepted: saved for the next boot.
    n.refuse = None;
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 20);
    assert_eq!(
        n.pending_of(SettingId::Radio),
        Some(&SettingValue::Radio(want))
    );
}

// ---- the Danger zone ------------------------------------------------------------------------------

#[test]
fn restart_defaults_to_restart_and_power_off_to_cancel() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Danger, T);
    enter(&mut ui, &mut n);
    assert_eq!(confirm(&ui).map(|c| c.1), Some(0));
    bksp(&mut ui, &mut n);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::PowerOff), T);
    ball(&mut ui, &mut n, 1, 0, T);
    assert!(ui.sheet_ref().is_none(), "right never runs an action");
    enter(&mut ui, &mut n);
    let (change, sel) = confirm(&ui).expect("sheet");
    assert_eq!((change.body(), sel), (Some(edit::POWER_OFF_WARN), 1));
    enter(&mut ui, &mut n);
    assert!(n.set_log.is_empty());
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(n.set_log, [(SettingId::PowerOff, SettingValue::Action)]);
    // Back up first leads to Storage.
    let mut ui = open_page(&mut n, Page::Danger, T);
    focus_row(&mut ui, &mut n, Kind::Link(Page::Storage), T);
    enter(&mut ui, &mut n);
    assert!(ui.storage_open());
}

fn reset_screen(n: &mut FakeNode) -> Ui {
    let mut ui = open_page(n, Page::Danger, T);
    focus_row(&mut ui, n, Kind::Setting(SettingId::FactoryReset), T);
    enter(&mut ui, n);
    let (change, sel) = confirm(&ui).expect("first step");
    assert_eq!(change.buttons(), ["Continue", "Cancel"]);
    assert_eq!(sel, 1, "Cancel is the default");
    up(&mut ui, n);
    enter(&mut ui, n);
    ui
}

fn reset(ui: &Ui) -> editor::ResetEd {
    match ui.editor().map(|e| &e.ed) {
        Some(Ed::Reset(r)) => r.clone(),
        _ => panic!("reset screen"),
    }
}

#[test]
fn factory_reset_needs_the_exact_name_then_cannot_be_left() {
    let mut n = FakeNode::sample();
    let mut ui = reset_screen(&mut n);
    type_str(&mut ui, &mut n, "zdeck01", T);
    assert!(!reset(&ui).matches(), "capitals count");
    enter(&mut ui, &mut n);
    assert!(!reset(&ui).erasing && n.set_log.is_empty());
    for _ in 0..7 {
        bksp(&mut ui, &mut n);
    }
    type_str(&mut ui, &mut n, "ZDeck01 ", T);
    assert!(!reset(&ui).matches(), "exactly, no extra space");
    bksp(&mut ui, &mut n);
    assert!(reset(&ui).matches());
    enter(&mut ui, &mut n);
    assert!(reset(&ui).erasing);
    assert_eq!(n.set_log, [(SettingId::FactoryReset, SettingValue::Action)]);
    // Nothing leaves the erasing screen: keys, trackball, the back target.
    bksp(&mut ui, &mut n);
    ball(&mut ui, &mut n, -1, 0, T);
    tap(&mut ui, &mut n, 30, 30, 9000);
    key(&mut ui, &mut n, b'e', T);
    assert!(reset(&ui).erasing);
    assert_eq!(ui.section(), Some(Section::Settings));
    ui.sync(&mut n, T + 10);
    assert!(reset(&ui).erasing, "it stays until the node restarts");
}

#[test]
fn an_untypeable_name_asks_for_erase_instead() {
    let mut n = FakeNode::sample();
    n.status.name = Name::new();
    let _ = n.status.name.push_str("Zo\u{eb} Deck");
    let mut ui = reset_screen(&mut n);
    assert!(reset(&ui).fallback);
    type_str(&mut ui, &mut n, "erase", T);
    assert!(!reset(&ui).matches(), "case-sensitive");
    for _ in 0..5 {
        bksp(&mut ui, &mut n);
    }
    type_str(&mut ui, &mut n, editor::ERASE_WORD, T);
    assert!(reset(&ui).matches());
    // Backspace on an empty field leaves (before erasing).
    for _ in 0..6 {
        bksp(&mut ui, &mut n);
    }
    assert!(ui.editor().is_none());
}

// ---- pages ----------------------------------------------------------------------------------------

#[test]
fn dependencies_grey_or_hide_rows() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Mesh, T);
    focus_row(&mut ui, &mut n, Kind::Setting(SettingId::FloodRetryWait), T);
    let row = ui.info_rows[ui.info_sel].clone();
    assert_eq!(row.disabled, Some("Turn flood retries on first."));
    assert_eq!(row.help(), Some("Turn flood retries on first."));
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none());
    assert_eq!(ui.flash_ref(), Some(("Turn flood retries on first.", true)));
    n.put(SettingId::FloodRetries, SettingValue::Int(2));
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.info_rows[ui.info_sel].disabled, None);
    // Fixed latitude and longitude only while the advert location is Fixed.
    let has = |ui: &Ui, id| ui.info_rows.iter().any(|r| r.kind == Kind::Setting(id));
    let ui = open_page(&mut n, Page::Location, T);
    assert!(!has(&ui, SettingId::FixedLat) && !has(&ui, SettingId::FixedLon));
    assert!(!has(&ui, SettingId::Gps), "GPS rows only with a receiver");
    assert!(!has(&ui, SettingId::SetLocationFromGps));
    n.put(SettingId::AdvertLocation, SettingValue::Int(2));
    n.status.gps = Some(GpsStatus {
        fix: false,
        ..SAMPLE_GPS_FIX
    });
    let ui = open_page(&mut n, Page::Location, T);
    assert!(has(&ui, SettingId::FixedLat) && has(&ui, SettingId::Gps));
    let set = ui
        .info_rows
        .iter()
        .find(|r| r.kind == Kind::Setting(SettingId::SetLocationFromGps))
        .expect("row");
    assert_eq!(set.disabled, Some("No GPS fix yet. Try outdoors."));
    // The GPS settings grey while the GPS is off.
    n.put(SettingId::Gps, SettingValue::Bool(false));
    let ui = open_page(&mut n, Page::Location, T);
    let interval = ui
        .info_rows
        .iter()
        .find(|r| r.kind == Kind::Setting(SettingId::GpsInterval))
        .expect("row");
    assert_eq!(interval.disabled, Some("Turn the GPS on first."));
    // An unsupported FEM gain is left out; the advanced page has the rest.
    let ui = open_page(&mut n, Page::RadioAdvanced, T);
    assert!(!has(&ui, SettingId::FemRxGain) && has(&ui, SettingId::CadBusyCap));
}

#[test]
fn set_fixed_from_gps_confirms_on_save() {
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    let mut ui = open_page(&mut n, Page::Location, T);
    focus_row(
        &mut ui,
        &mut n,
        Kind::Setting(SettingId::SetLocationFromGps),
        T,
    );
    enter(&mut ui, &mut n);
    assert_eq!(confirm(&ui).map(|c| c.1), Some(0), "Save is the default");
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.value_of(SettingId::FixedLat),
        Some(SettingValue::Text(
            Name::try_from("48.11730").expect("fits")
        ))
    );
}

#[test]
fn the_advanced_page_returns_to_its_link() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::RadioAdvanced, T);
    assert_eq!(ui.settings_page, Some(Page::RadioAdvanced));
    bksp(&mut ui, &mut n);
    assert_eq!(ui.settings_page, Some(Page::Radio));
    assert_eq!(
        ui.info_rows[ui.info_sel].kind,
        Kind::Link(Page::RadioAdvanced)
    );
    bksp(&mut ui, &mut n);
    assert_eq!(ui.settings_page, None);
}

#[test]
fn the_help_strip_follows_the_focus() {
    let mut n = FakeNode::sample();
    let mut ui = open_page(&mut n, Page::Display, T);
    assert_eq!(
        ui.info_rows[ui.info_sel].help(),
        setting::help(SettingId::ScreenTimeout)
    );
    let _ = ui.take_dirty();
    down(&mut ui, &mut n);
    let d = ui.take_dirty();
    assert!(
        d.rects()
            .iter()
            .any(|r| r.intersect(&settings::HELP).is_some())
    );
    assert!(
        d.pixels() < 320 * 120,
        "only the two rows and the strip: {:?}",
        d.rects()
    );
}

#[test]
fn a_stepper_value_change_repaints_little() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    let _ = ui.take_dirty();
    up(&mut ui, &mut n);
    let d = ui.take_dirty();
    assert!(d.pixels() < 320 * 60, "{:?}", d.rects());
}

// ---- touch: hold to repeat ------------------------------------------------------------------------

#[test]
fn a_held_stepper_button_repeats_then_speeds_up() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    let plus = (0..320u16)
        .find(|&x| ui.editor().and_then(|e| e.hit(x, 70, ctx(&ui))) == Some(editor::Hit::Plus))
        .expect("a + button");
    let t0 = 10_000;
    touch(&mut ui, &mut n, plus, 70, TouchPhase::Down, t0);
    assert_eq!(ui.next_deadline(), Some(t0 + 500));
    ui.tick(&mut n, t0 + 499);
    assert_eq!(number(&ui).value, 60);
    ui.tick(&mut n, t0 + 500);
    assert_eq!(number(&ui).value, 65);
    ui.tick(&mut n, t0 + 1000);
    assert_eq!(number(&ui).value, 85, "8 per second");
    let before = number(&ui).value;
    ui.tick(&mut n, t0 + 2125);
    let fast = number(&ui).value - before;
    assert!(fast > 5 * 5 * 8, "five steps a repeat after 2 s: {fast}");
    let at_up = number(&ui).value;
    touch(&mut ui, &mut n, plus, 70, TouchPhase::Up, t0 + 2130);
    assert_eq!(
        number(&ui).value,
        at_up,
        "a hold that repeated is not also a tap"
    );
    assert!(ui.hold_ref().is_none());
    // A short tap is one step, and moving off cancels the hold.
    tap(&mut ui, &mut n, plus, 70, t0 + 3000);
    assert_eq!(number(&ui).value, (at_up + 5).min(300));
    touch(&mut ui, &mut n, plus, 70, TouchPhase::Down, t0 + 4000);
    touch(&mut ui, &mut n, plus + 40, 70, TouchPhase::Move, t0 + 4100);
    assert!(ui.hold_ref().is_none());
}

#[test]
fn every_editor_target_is_at_least_28_px() {
    const {
        assert!(editor::SAVE.h >= 28 && editor::CANCEL.h >= 28);
        assert!(editor::PIN_FIELDS[0].h >= 28 && editor::PIN_FIELDS[1].h >= 28);
        assert!(editor::PIN_SHOW.h >= 28 && editor::RESET_FIELD.h >= 28);
        assert!(editor::RADIO_ROW_H >= 28 && editor::LIST_ROW_H >= 28);
        assert!(editor::CHOICE_ROW_H >= 28 && editor::BITS_ROW_H >= 28);
        assert!(settings::ROW_H >= 28 && settings::MENU_ROW_H >= 28);
    }
    // The radio fields and their two lines end above the buttons.
    assert!(editor::radio_row(editor::RADIO_FIELDS - 1).bottom() + 36 <= editor::SAVE.y as u32);
}

// ---- the legacy path --------------------------------------------------------------------------------

#[test]
fn a_node_with_only_the_older_commands_keeps_name_radio_power_and_restart() {
    let mut n = FakeNode::sample();
    n.generic = false;
    let mut ui = open_setting(&mut n, Page::Radio, SettingId::TxPower, T);
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    up(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(n.settings_cmds, [SettingsCommand::SetTxPower(21)]);
    ui.sync(&mut n, T + 10);
    assert!(matches!(
        confirm(&ui),
        Some((Change::Restart { radio: false }, 0))
    ));
    down(&mut ui, &mut n);
    enter(&mut ui, &mut n); // Later
    assert!(matches!(ui.menu.first(), Some(Entry::Restart(_))));
    assert!(ui.info_rows.iter().any(|r| r.kind == Kind::RestartApply));
    // Pages the node has nothing for are left out.
    assert!(!ui.menu.contains(&Entry::Page(Page::Mesh)));
    // A busy node.
    n.settings_error = Some(SettingsError::Busy);
    let mut ui = open_setting(&mut n, Page::Device, SettingId::Name, T);
    type_str(&mut ui, &mut n, "z", T);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(refusal(&ui).as_deref(), Some("Busy. Try again."));
    // A node that allows no editing: read-only pages.
    let mut n = FakeNode::sample();
    n.generic = false;
    n.limits = None;
    for page in [Page::Device, Page::Radio] {
        let mut ui = open_page(&mut n, page, T);
        assert!(settings::first_focus(&ui.info_rows).is_none(), "{page:?}");
        enter(&mut ui, &mut n);
        assert!(ui.editor().is_none());
    }
}

// ---- text fits --------------------------------------------------------------------------------------

#[test]
fn no_hint_or_help_text_is_cut() {
    let small = Face::Small.font();
    for (name, ui) in scenarios() {
        let hint = ui.hint_for_test();
        assert!(
            text::width(&small, &hint) <= 304,
            "{name}: hint cut: {hint}"
        );
    }
    for &id in SettingId::ALL {
        if let Some(h) = setting::help(id) {
            let mut lines = 0;
            text::wrap(&small, h, 304, &mut |_| lines += 1);
            assert!(lines <= 2, "{id:?}: help over two lines");
        }
        assert!(
            text::width(&Face::Body.font(), setting::label(id)) <= 176,
            "{id:?}"
        );
    }
    for s in [
        setting::PIN_RULE,
        editor::NAME_RULE,
        editor::NAME_UNTYPEABLE,
        editor::NONE_SELECTED,
        "These settings may not be legal in your region.",
        "A paired phone may need to pair again.",
        "Type 0 or tap a chip for the named value.",
        "The screen shows it now; Cancel goes back.",
    ] {
        assert!(text::width(&small, s) <= 304, "{s}");
    }
}

// ---- random input -----------------------------------------------------------------------------------

#[test]
fn random_input_over_the_settings_never_panics_and_strips_match() {
    let mut seed = 0x5E77_1265_0000_0001u64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    let mut ui = booted(&mut n);
    let mut now = 2000u32;
    for step in 0..6000u32 {
        now = now.wrapping_add(next() % 400);
        // Keep the walk inside Settings (it is what is under test) unless it erased.
        if ui.section() != Some(Section::Settings) && next() % 3 != 0 {
            key(&mut ui, &mut n, b'e', now);
        }
        if ui.editor().is_some_and(Editor::locked) {
            // Erasing: start over on a fresh node.
            n = FakeNode::sample();
            ui = booted(&mut n);
            continue;
        }
        let ev = match next() % 14 {
            0..=2 => {
                InputEvent::Key(Key::from_keyboard_byte((next() % 128) as u8).unwrap_or(Key::Enter))
            }
            3 => InputEvent::Key(Key::Char(b"0123456789-+ ."[(next() % 14) as usize])),
            4 => InputEvent::Key(Key::Other(0x09)),
            5..=7 => InputEvent::Ball {
                dx: 0,
                dy: if next() % 2 == 0 { 1 } else { -1 },
            },
            8 => InputEvent::Ball {
                dx: if next() % 2 == 0 { 1 } else { -1 },
                dy: 0,
            },
            9 | 10 => InputEvent::Key(Key::Enter),
            11 => InputEvent::Key(Key::Backspace),
            _ => {
                let (x, y) = ((next() % 330) as u16, (next() % 250) as u16);
                ui.input(
                    InputEvent::Touch {
                        x,
                        y,
                        phase: TouchPhase::Down,
                    },
                    &mut n,
                    now,
                );
                let hold = next() % 2600;
                if next() % 2 == 0 {
                    ui.tick(&mut n, now + hold / 2);
                    ui.tick(&mut n, now + hold);
                }
                now = now.wrapping_add(hold);
                InputEvent::Touch {
                    x,
                    y,
                    phase: TouchPhase::Up,
                }
            }
        };
        ui.input(ev, &mut n, now);
        match next() % 10 {
            0 | 1 => ui.sync(&mut n, now),
            2 => ui.tick(&mut n, now.wrapping_add(next() % 5000)),
            3 => {
                n.refuse = if next() % 2 == 0 {
                    Some((
                        SettingId::ALL[(next() as usize) % SettingId::ALL.len()],
                        "Error: no",
                    ))
                } else {
                    None
                };
            }
            4 => {
                // The phone app changes something under the screen.
                n.put(
                    SettingId::FloodRetries,
                    SettingValue::Int((next() % 4) as i32),
                );
                ui.sync(&mut n, now);
            }
            _ => {}
        }
        let d = ui.take_dirty();
        assert!(d.rects().len() <= crate::dirty::MAX_DIRTY);
        // The brightness preview never outlives its editor.
        if !ui.editor().is_some_and(|e| e.id == SettingId::Brightness) {
            assert_eq!(n.previews.last().copied().flatten(), None);
        }
        if step % 101 == 0 {
            assert!(
                render_full(&ui) == render_via_strips(&ui, STRIP_PIXELS),
                "step {step}"
            );
        }
    }
}

#[test]
fn every_setting_the_node_offers_has_a_row() {
    let mut n = FakeNode::sample();
    n.status.gps = Some(SAMPLE_GPS_FIX);
    n.put(SettingId::AdvertLocation, SettingValue::Int(2));
    n.missing.clear();
    let mut seen: Vec<SettingId> = Vec::new();
    for page in [
        Page::Device,
        Page::Radio,
        Page::RadioAdvanced,
        Page::Bluetooth,
        Page::Mesh,
        Page::Location,
        Page::Display,
        Page::Sound,
        Page::Danger,
    ] {
        let ui = open_page(&mut n, page, T);
        for r in &ui.info_rows {
            if let Kind::Setting(id) = r.kind {
                seen.push(id);
            }
        }
        if ui
            .info_rows
            .iter()
            .any(|r| r.label == "Default flood scope")
        {
            seen.push(SettingId::DefaultFloodScope);
        }
    }
    for &id in SettingId::ALL {
        // Storage's overflow switch lives on the Storage screen.
        if id == SettingId::ContactOverflow {
            continue;
        }
        assert!(seen.contains(&id), "{id:?} has no row");
    }
}

#[test]
fn every_picker_choice_shows_its_description() {
    // A description longer than a fixed buffer must be cut, never dropped (it once vanished).
    for &id in SettingId::ALL {
        if let SettingKind::Enum(opts) = id.base_desc().kind {
            let c = editor::ChoiceEd::options(opts, opts[0].value);
            for i in 0..c.len() {
                let (label, desc) = c.item(i);
                assert!(!label.is_empty() && !desc.is_empty(), "{id:?} choice {i}");
            }
        }
    }
    let p = editor::ChoiceEd::presets(&PRESETS[0].radio);
    assert_eq!(p.len(), PRESETS.len());
    for (i, preset) in PRESETS.iter().enumerate() {
        let desc = p.item(i).1;
        assert!(
            desc.ends_with(&std::format!("CR {}", preset.radio.cr)),
            "{i}"
        );
    }
}
