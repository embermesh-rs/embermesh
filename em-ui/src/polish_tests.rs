//! Behaviour tests of the chat day dividers, the settings editors and the splash that waits for
//! the card.

use std::vec::Vec;

use crate::app::{SPLASH_MAX_MS, SPLASH_MIN_MS, Ui};
use crate::input::{InputEvent, Key};
use crate::model::*;
use crate::presets::PRESETS;
use crate::screens::edit::{self, CANCEL, Editor, MINUS, NAME_RULE, PLUS, PRESET_ROW_H, SAVE};
use crate::screens::overlay::Sheet;
use crate::screens::settings::{self, Field, Kind};
use crate::sim::*;
use crate::theme::CONTENT;

const T: u32 = 2000;

fn enter(ui: &mut Ui, n: &mut FakeNode) {
    key(ui, n, 13, T);
}

fn bksp(ui: &mut Ui, n: &mut FakeNode) {
    key(ui, n, 8, T);
}

fn confirm_sheet(ui: &Ui) -> Option<edit::Change> {
    match ui.sheet_ref() {
        Some(Sheet::Confirm { change, .. }) => Some(change.clone()),
        _ => None,
    }
}

/// The centre of `r`.
fn mid(r: crate::geom::Rect) -> (u16, u16) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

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
    crate::format::day_of(t)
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

// ---- settings: name ---------------------------------------------------------------------------

#[test]
fn the_name_is_typed_confirmed_and_saved_through_the_node() {
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 0, T);
    assert!(matches!(
        ui.info_rows_ref()[0].kind,
        Kind::Edit(Field::Name)
    ));
    enter(&mut ui, &mut n);
    assert!(matches!(ui.editor(), Some(Editor::Name { .. })));
    type_str(&mut ui, &mut n, "-2", T);
    enter(&mut ui, &mut n);
    let Some(edit::Change::Name(name)) = confirm_sheet(&ui) else {
        panic!("no confirmation sheet");
    };
    assert_eq!(name.as_str(), "ZDeck01-2");
    assert!(
        n.settings_cmds.is_empty(),
        "nothing before the confirmation"
    );
    enter(&mut ui, &mut n);
    assert_eq!(n.settings_cmds, [SettingsCommand::SetName(name.clone())]);
    ui.sync(&mut n, T + 10);
    assert!(ui.editor().is_none());
    assert!(ui.toast_open());
    assert_eq!(ui.node_status().map(|s| s.name.as_str()), Some("ZDeck01-2"));
}

#[test]
fn leaving_the_name_editor_any_way_changes_nothing() {
    // Backspace on an empty field, trackball left, the confirmation's Cancel and Backspace.
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 0, T);
    enter(&mut ui, &mut n);
    for _ in 0..7 {
        bksp(&mut ui, &mut n);
    }
    assert!(ui.editor().is_some(), "an empty field stays open");
    enter(&mut ui, &mut n);
    assert!(ui.sheet_ref().is_none(), "an empty name is not offered");
    bksp(&mut ui, &mut n);
    assert!(ui.editor().is_none());
    enter(&mut ui, &mut n);
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(ui.editor().is_none());
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "x", T);
    enter(&mut ui, &mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    enter(&mut ui, &mut n); // Cancel
    assert!(ui.sheet_ref().is_none());
    assert!(
        ui.editor().is_some(),
        "cancel keeps the text for another try"
    );
    enter(&mut ui, &mut n);
    bksp(&mut ui, &mut n); // Backspace on the sheet
    assert!(ui.sheet_ref().is_none());
    // The name unchanged: Enter just leaves.
    bksp(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none() && ui.sheet_ref().is_none());
    assert!(n.settings_cmds.is_empty());
}

#[test]
fn a_name_the_node_refuses_keeps_the_editor_and_says_why() {
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 0, T);
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, ":x", T);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        n.settings_cmds.len(),
        1,
        "the node, not the screen, decides"
    );
    assert_eq!(ui.node_status().map(|s| s.name.as_str()), Some("ZDeck01"));
    assert!(matches!(ui.editor(), Some(Editor::Name { text }) if text == "ZDeck01:x"));
    let t = ui.toast_ref().expect("a toast");
    assert!(t.error && t.text.as_str() == NAME_RULE);
}

#[test]
fn a_busy_or_unavailable_node_refuses_at_once() {
    let mut n = FakeNode::sample();
    n.settings_error = Some(SettingsError::Busy);
    let mut ui = settings_page(&mut n, 0, T);
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "z", T);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    let t = ui.toast_ref().expect("a toast");
    assert!(t.error && t.text.as_str() == "Busy. Try again.");
    assert!(ui.editor().is_some());
}

#[test]
fn a_node_without_editing_keeps_read_only_pages() {
    let mut n = FakeNode::sample();
    n.limits = None;
    for page in [0, 1] {
        let mut ui = settings_page(&mut n, page, T);
        assert!(settings::first_edit(ui.info_rows_ref()).is_none());
        enter(&mut ui, &mut n);
        ball(&mut ui, &mut n, 1, 0, T);
        assert!(ui.editor().is_none());
    }
    assert_eq!(
        n.settings_command(&SettingsCommand::Restart),
        Err(SettingsError::Unavailable)
    );
    assert!(n.settings_cmds.is_empty());
}

/// A node that implements none of the settings methods.
struct Plain(FakeNode);

impl UiNode for Plain {
    fn revisions(&self) -> Revisions {
        self.0.revisions()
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
        conv: ConvId,
        before: Option<MsgId>,
        max: usize,
        f: &mut dyn FnMut(&Message),
    ) -> usize {
        self.0.messages(conv, before, max, f)
    }
    fn message(&self, id: MsgId) -> Option<Message> {
        self.0.message(id)
    }
    fn max_text_bytes(&self, conv: ConvId) -> usize {
        self.0.max_text_bytes(conv)
    }
    fn take_event(&mut self) -> Option<NodeEvent> {
        self.0.take_event()
    }
    fn send_text(&mut self, conv: ConvId, text: &str) -> Result<MsgId, SendError> {
        self.0.send_text(conv, text)
    }
    fn retry(&mut self, id: MsgId) -> Result<(), SendError> {
        self.0.retry(id)
    }
    fn mark_read(&mut self, conv: ConvId) {
        self.0.mark_read(conv)
    }
    fn send_advert(&mut self, kind: AdvertKind) {
        self.0.send_advert(kind)
    }
}

#[test]
fn the_default_node_methods_offer_no_editing() {
    let mut p = Plain(FakeNode::sample());
    assert_eq!(p.settings_limits(), None);
    assert_eq!(
        p.settings_command(&SettingsCommand::SetTxPower(1)),
        Err(SettingsError::Unavailable)
    );
    let mut ui = Ui::new();
    ui.sync(&mut p, 1000);
    ui.skip_splash();
    ui.input(InputEvent::Key(Key::Char(b'e')), &mut p, T);
    ui.input(InputEvent::Key(Key::Enter), &mut p, T);
    assert!(settings::first_edit(ui.info_rows_ref()).is_none());
    ui.input(InputEvent::Key(Key::Enter), &mut p, T);
    assert!(ui.editor().is_none());
}

// ---- settings: radio ------------------------------------------------------------------------

#[test]
fn only_presets_can_be_chosen_and_the_restart_is_offered() {
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 1, T);
    assert!(matches!(
        ui.info_rows_ref()[0].kind,
        Kind::Edit(Field::Preset)
    ));
    enter(&mut ui, &mut n);
    let Some(Editor::Preset { sel, .. }) = ui.editor() else {
        panic!("no preset list");
    };
    assert_eq!(
        PRESETS[*sel].name, "Canada",
        "the current settings' first preset"
    );
    // The current preset is no change.
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none() && ui.sheet_ref().is_none());
    enter(&mut ui, &mut n);
    key(&mut ui, &mut n, b'a', T); // Australia
    enter(&mut ui, &mut n);
    assert_eq!(confirm_sheet(&ui), Some(edit::Change::Preset(0)));
    assert_eq!(
        ui.sheet_ref().map(Sheet::sel),
        Some(1),
        "Cancel is the default"
    );
    enter(&mut ui, &mut n);
    assert!(n.settings_cmds.is_empty());
    enter(&mut ui, &mut n);
    ball(&mut ui, &mut n, 0, -1, T);
    enter(&mut ui, &mut n);
    assert_eq!(
        n.settings_cmds,
        [SettingsCommand::SetRadio(PRESETS[0].radio)]
    );
    ui.sync(&mut n, T + 10);
    assert_eq!(
        confirm_sheet(&ui),
        Some(edit::Change::Restart { radio: true })
    );
    // Later: the Radio page keeps a Restart row.
    ball(&mut ui, &mut n, 0, 1, T + 20);
    enter(&mut ui, &mut n);
    let rows = ui.info_rows_ref();
    let r = rows
        .iter()
        .position(|r| r.kind == Kind::Edit(Field::Restart))
        .expect("a Restart row");
    ball(&mut ui, &mut n, 0, 1, T + 20);
    ball(&mut ui, &mut n, 0, 1, T + 20);
    assert_eq!(ui.info_sel_ref(), r);
    key(&mut ui, &mut n, 13, T + 20);
    key(&mut ui, &mut n, 13, T + 20); // Restart now (the default)
    assert_eq!(n.settings_cmds.last(), Some(&SettingsCommand::Restart));
}

#[test]
fn a_second_change_while_the_first_waits_is_refused_and_the_first_keeps_its_answer() {
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 1, T);
    // Confirm the Australia preset; its answer stays queued (no sync yet).
    enter(&mut ui, &mut n);
    key(&mut ui, &mut n, b'a', T);
    enter(&mut ui, &mut n);
    ball(&mut ui, &mut n, 0, -1, T);
    enter(&mut ui, &mut n);
    assert_eq!(
        n.settings_cmds,
        [SettingsCommand::SetRadio(PRESETS[0].radio)]
    );
    assert_eq!(n.events.len(), 1, "the answer has not been read yet");
    // Leave the preset list and the Radio page, open the name editor on the Device page.
    bksp(&mut ui, &mut n);
    assert!(ui.editor().is_none());
    bksp(&mut ui, &mut n);
    ball(&mut ui, &mut n, 0, -1, T);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert!(matches!(ui.editor(), Some(Editor::Name { .. })));
    // Confirm a new name before the preset's answer came: refused here, the node is not asked.
    type_str(&mut ui, &mut n, "z", T);
    enter(&mut ui, &mut n);
    assert!(matches!(confirm_sheet(&ui), Some(edit::Change::Name(_))));
    enter(&mut ui, &mut n);
    assert_eq!(n.settings_cmds.len(), 1, "the name never reached the node");
    let t = ui.toast_ref().expect("a toast");
    assert!(t.error && t.text.as_str() == "Busy. Try again.");
    assert!(
        matches!(ui.editor(), Some(Editor::Name { text }) if text == "ZDeck01z"),
        "the typed name stays for another try"
    );
    // The preset's answer: the restart question with the radio warning.
    ui.sync(&mut n, T + 10);
    let change = confirm_sheet(&ui).expect("the restart question");
    assert_eq!(change, edit::Change::Restart { radio: true });
    assert!(
        change
            .body()
            .is_some_and(|b| b.contains("until then the node does not transmit")),
        "{:?}",
        change.body()
    );
    // The wait has ended: the name can be saved now.
    ball(&mut ui, &mut n, 0, 1, T + 20);
    enter(&mut ui, &mut n); // Later
    assert!(ui.sheet_ref().is_none());
    assert!(
        ui.editor().is_none(),
        "an accepted change closes the editor"
    );
    enter(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "z", T + 20);
    enter(&mut ui, &mut n);
    enter(&mut ui, &mut n);
    assert_eq!(n.settings_cmds.len(), 2);
    assert!(matches!(
        n.settings_cmds.last(),
        Some(SettingsCommand::SetName(s)) if s.as_str() == "ZDeck01z"
    ));
}

#[test]
fn the_tx_power_steps_within_the_board_range() {
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    enter(&mut ui, &mut n);
    assert!(matches!(ui.editor(), Some(Editor::TxPower { dbm: 22, .. })));
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, b'+', T);
    assert!(
        matches!(ui.editor(), Some(Editor::TxPower { dbm: 22, .. })),
        "22 is the cap"
    );
    enter(&mut ui, &mut n);
    assert!(ui.editor().is_none(), "unchanged: nothing to confirm");
    enter(&mut ui, &mut n);
    for _ in 0..50 {
        key(&mut ui, &mut n, b'-', T);
    }
    assert!(matches!(ui.editor(), Some(Editor::TxPower { dbm: -9, .. })));
    enter(&mut ui, &mut n);
    ball(&mut ui, &mut n, 0, -1, T);
    enter(&mut ui, &mut n);
    assert_eq!(n.settings_cmds, [SettingsCommand::SetTxPower(-9)]);
    ui.sync(&mut n, T + 10);
    assert_eq!(
        confirm_sheet(&ui),
        Some(edit::Change::Restart { radio: false })
    );
}

// ---- settings: touch ----------------------------------------------------------------------------

#[test]
fn touch_edits_a_row_picks_a_preset_and_steps_the_power() {
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 1, T);
    // Tap the Preset row (row 0), then the third visible preset.
    tap(&mut ui, &mut n, 160, CONTENT.y + 10, 3000);
    let Some(Editor::Preset { top, .. }) = ui.editor().cloned() else {
        panic!("no preset list");
    };
    tap(
        &mut ui,
        &mut n,
        100,
        CONTENT.y + 2 * PRESET_ROW_H + 10,
        3500,
    );
    assert_eq!(confirm_sheet(&ui), Some(edit::Change::Preset(top + 2)));
    // Cancel by tapping outside the sheet.
    tap(&mut ui, &mut n, 2, CONTENT.y + 2, 4000);
    assert!(ui.sheet_ref().is_none());
    // A drag scrolls the list.
    drag(&mut ui, &mut n, (100, 200), (100, 80), 5000, 300);
    let Some(Editor::Preset { top: t2, .. }) = ui.editor().cloned() else {
        panic!("no preset list");
    };
    assert!(t2 > top);
    // Back, then the TX power row (row 1): - and + and Save, then Save on the sheet.
    tap(&mut ui, &mut n, 20, 30, 6000);
    assert!(ui.editor().is_none());
    tap(&mut ui, &mut n, 160, CONTENT.y + 30, 7000);
    assert!(matches!(ui.editor(), Some(Editor::TxPower { .. })));
    let (mx, my) = mid(MINUS);
    tap(&mut ui, &mut n, mx, my, 8000);
    tap(&mut ui, &mut n, mx, my, 8500);
    let (px, py) = mid(PLUS);
    tap(&mut ui, &mut n, px, py, 9000);
    assert!(matches!(ui.editor(), Some(Editor::TxPower { dbm: 21, .. })));
    let (sx, sy) = mid(SAVE);
    tap(&mut ui, &mut n, sx, sy, 9500);
    assert_eq!(confirm_sheet(&ui), Some(edit::Change::TxPower(21)));
    // The sheet's Save button is its first.
    let Some(sheet) = ui.sheet_ref().cloned() else {
        panic!("no sheet");
    };
    let y = (0..240u16)
        .find(|&y| sheet.hit(160, y) == crate::screens::overlay::SheetHit::Button(0))
        .expect("a first button");
    tap(&mut ui, &mut n, 160, y + 4, 10_000);
    assert_eq!(n.settings_cmds, [SettingsCommand::SetTxPower(21)]);
    // Cancel on the name editor.
    let mut n = FakeNode::sample();
    let mut ui = settings_page(&mut n, 0, T);
    tap(&mut ui, &mut n, 160, CONTENT.y + 10, 3000);
    assert!(matches!(ui.editor(), Some(Editor::Name { .. })));
    let (cx, cy) = mid(CANCEL);
    tap(&mut ui, &mut n, cx, cy, 3500);
    assert!(ui.editor().is_none());
    assert!(n.settings_cmds.is_empty());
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

fn device_rows(gps: Option<GpsStatus>) -> Vec<(&'static str, std::string::String)> {
    let mut s = FakeNode::sample().status;
    s.gps = gps;
    settings::build(
        settings::Entry::Device,
        &s,
        false,
        settings::Editing::default(),
    )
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
    });
    let rows = settings::build(
        settings::Entry::Device,
        &s,
        false,
        settings::Editing::default(),
    );
    let f = crate::text::Face::Body.font();
    let mut seen = 0;
    for r in rows.iter().filter(|r| r.kind == Kind::Pair) {
        // A value is never cut by its 48-byte buffer, and both columns fit as drawn.
        assert!(r.value.len() < 48, "{}: {}", r.label, r.value);
        if matches!(r.label, "GPS" | "Position" | "Last position") {
            seen += 1;
            assert!(crate::text::width(&f, r.label) <= 96, "{}", r.label);
            assert!(crate::text::width(&f, &r.value) <= 205, "{}", r.value);
        }
    }
    assert_eq!(seen, 2);
    // Both rows are on the page's first screen (the Name editor keeps it from scrolling).
    let at = rows
        .iter()
        .position(|r| r.label == "Position")
        .expect("position row");
    assert!(at < settings::VISIBLE, "{at}");
    assert!(crate::text::width(&f, "Last position") <= 96);
}
