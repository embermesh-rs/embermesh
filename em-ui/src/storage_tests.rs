//! Tests of the storage UI of the COARSE UI: the Storage tile and Settings link, the Storage
//! section, the dialogs and the one-time backup passphrase page, by keyboard, trackball and touch.

use std::format;
use std::vec::Vec;

use crate::STRIP_PIXELS;
use crate::app::{HomeFocus, Screen, Section, Ui};
use crate::dirty::{DirtyList, MAX_DIRTY};
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::screens::overlay::{DialogKind, Sheet, SheetHit};
use crate::screens::passphrase::{self, Stage};
use crate::screens::settings;
use crate::screens::storage::{self, RowAction};
use crate::sim::*;
use crate::tests::{replace_channel, typing_in_a_channel};

const T: u32 = 2000;
/// Well after the key lockout of the setup keys.
const T0: u32 = 3000;

fn area_ok(d: &DirtyList, area: Rect) -> bool {
    d.rects().iter().all(|r| r.union(&area) == area)
}

fn covered(d: &DirtyList, r: Rect) -> bool {
    d.rects().iter().any(|x| x.union(&r) == *x)
}

fn rows(ui: &Ui) -> Vec<storage::Row> {
    let inc = ui.storage_view.is_some_and(|v| v.include_identity);
    storage::layout(
        &ui.storage,
        inc,
        ui.storage_view.map_or(0, |v| v.sel),
        crate::tz::Tz::UTC,
    )
    .rows
}

fn row_index(ui: &Ui, a: RowAction) -> usize {
    rows(ui)
        .iter()
        .position(|r| r.action == a)
        .expect("row present")
}

fn center(r: Rect) -> (u16, u16) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

fn sheet_kind(ui: &Ui) -> Option<DialogKind> {
    match ui.sheet_ref() {
        Some(Sheet::Dialog { kind, .. }) => Some(*kind),
        _ => None,
    }
}

fn sheet_button_y(ui: &Ui, want: usize) -> u16 {
    let s = ui.sheet_ref().expect("sheet");
    (0..240u16)
        .find(|&y| s.hit(160, y) == SheetHit::Button(want))
        .expect("button")
}

fn ready_storage() -> (FakeNode, Ui) {
    let (n, mut ui) = storage_screen(StorageState::Ready, |_| {});
    let _ = ui.take_dirty();
    (n, ui)
}

/// Types the word asked for (the passphrase of [`SAMPLE_PASSPHRASE`]) and presses Enter.
fn type_word(ui: &mut Ui, n: &mut FakeNode, word: &str, now: u32) {
    type_str(ui, n, word, now);
    key(ui, n, 13, now);
}

// ---- the Storage tile and the Settings link ---------------------------------------------------------

fn tile_line(ui: &Ui) -> std::string::String {
    crate::screens::home::tile_summary(ui, Section::Storage)
        .0
        .as_str()
        .into()
}

#[test]
fn the_storage_tile_and_the_settings_row_follow_the_card() {
    let mut n = FakeNode::sample();
    let ui = booted(&mut n);
    assert_eq!(tile_line(&ui), "No card");
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    assert_eq!(tile_line(&ui), "SD ok");
    let st = ui.status.clone().expect("status");
    assert_eq!(
        settings::entry_summary(
            settings::Entry::Page(settings::Page::Storage),
            &st,
            &ui.storage,
            &ui.settings_states
        )
        .as_str(),
        "Ready"
    );
    // 2900 of 15193 MB free: 80% used, rounded down.
    n.set_storage(|s| {
        s.warn = true;
        s.free_mb = 2_900;
    });
    ui.sync(&mut n, T);
    assert_eq!(tile_line(&ui), "80% full");
    n.set_storage(|s| {
        s.state = StorageState::Working {
            what: StorageJob::Backup,
            pct: 42,
        }
    });
    ui.sync(&mut n, T + 10);
    assert_eq!(tile_line(&ui), "Backup 42%");
    let st = ui.status.clone().expect("status");
    assert_eq!(
        settings::entry_summary(
            settings::Entry::Page(settings::Page::Storage),
            &st,
            &ui.storage,
            &ui.settings_states
        )
        .as_str(),
        "Backing up 42%"
    );
    // A card of size zero cannot divide by zero.
    n.set_storage(|s| {
        s.state = StorageState::Ready;
        s.total_mb = 0;
        s.free_mb = 0;
    });
    ui.sync(&mut n, T + 20);
    assert_eq!(tile_line(&ui), "100% full");
}

#[test]
fn s_opens_storage_from_home_and_settings_and_back_returns_there() {
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'S', T);
    assert!(ui.storage_open());
    assert_eq!(ui.section(), Some(Section::Storage));
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.storage_open());
    assert_eq!(ui.screen(), Screen::Home);
    assert_eq!(ui.home_focus(), HomeFocus::Tile(Section::Storage.index()));
    // From Settings: S, or Enter on the Storage row; back returns to Settings.
    key(&mut ui, &mut n, b'e', T);
    key(&mut ui, &mut n, b's', T);
    assert!(ui.storage_open());
    ball(&mut ui, &mut n, -1, 0, T);
    assert_eq!(ui.section(), Some(Section::Settings));
    for _ in 0..6 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    assert_eq!(
        ui.menu.get(ui.settings_sel),
        Some(&settings::Entry::Page(settings::Page::Storage))
    );
    ui.input(InputEvent::Click, &mut n, T);
    assert!(ui.storage_open());
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.section(), Some(Section::Settings));
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.screen(), Screen::Home);
    // On Chats, s is a filter letter.
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, b's', T);
    assert!(!ui.storage_open());
}

#[test]
fn tapping_the_storage_tile_or_the_settings_row_opens_storage() {
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    let r = crate::screens::home::tile_rect(Section::Storage.index());
    let (x, y) = center(r);
    tap(&mut ui, &mut n, x, y, T0);
    assert!(ui.storage_open());
    tap(&mut ui, &mut n, 20, 36, T0 + 1000); // the "‹ Home" back target
    assert!(!ui.storage_open());
    assert_eq!(ui.screen(), Screen::Home);
    key(&mut ui, &mut n, b'e', T0 + 2000);
    let (x, y) = center(settings::menu_row(5));
    drag(&mut ui, &mut n, (160, 200), (160, 170), T0 + 2500, 100);
    assert_eq!(ui.menu_top, 1);
    tap(&mut ui, &mut n, x, y, T0 + 3000);
    assert!(ui.storage_open());
    tap(&mut ui, &mut n, 20, 18, T0 + 4000); // the target reaches into the status bar
    assert_eq!(ui.section(), Some(Section::Settings));
}

// ---- Storage screen -----------------------------------------------------------------------------

#[test]
fn every_state_has_only_the_actions_it_allows() {
    use RowAction::*;
    let cases: [(StorageState, &[RowAction]); 11] = [
        (StorageState::NoCard, &[]),
        (StorageState::Starting, &[]),
        (StorageState::NeedsConsent, &[UseCard]),
        (
            StorageState::Ready,
            &[Backup, Browse, ToggleKey, ToggleOverflow],
        ),
        (StorageState::Lost, &[]),
        (StorageState::NotWritable, &[]),
        (StorageState::NotReadable(NotReadable::NotFat), &[]),
        (StorageState::NotReadable(NotReadable::CardError), &[]),
        (StorageState::NotReadable(NotReadable::HeaderDamaged), &[]),
        (
            StorageState::NotReadable(NotReadable::RolledBack),
            &[AcceptRollback],
        ),
        (
            StorageState::Working {
                what: StorageJob::Backup,
                pct: 5,
            },
            &[],
        ),
    ];
    for (state, want) in cases {
        let st = StorageStatus {
            state,
            ..StorageStatus::default()
        };
        let l = storage::layout(&st, false, 0, crate::tz::Tz::UTC);
        let got: Vec<_> = l.rows.iter().map(|r| r.action).collect();
        assert_eq!(got, want, "{state:?}");
    }
    let st = StorageStatus {
        state: StorageState::Ready,
        other_ids: 3,
        ..StorageStatus::default()
    };
    let l = storage::layout(&st, true, 0, crate::tz::Tz::UTC);
    let got: Vec<_> = l.rows.iter().map(|r| r.action).collect();
    assert_eq!(got, [Backup, Browse, ToggleKey, ToggleOverflow, DeleteOld]);
    assert_eq!(l.rows[4].label.as_str(), "Delete 3 old folders");
    assert_eq!(l.rows[2].checked, Some(true));
    assert_eq!(l.rows[3].checked, Some(false), "overflow is off by default");
}

#[test]
fn layouts_fit_the_content_area_and_touch_targets_are_28_px() {
    let states = [
        StorageState::NoCard,
        StorageState::NeedsConsent,
        StorageState::Ready,
        StorageState::Lost,
        StorageState::NotWritable,
        StorageState::NotReadable(NotReadable::NotFat),
        StorageState::NotReadable(NotReadable::RolledBack),
        StorageState::NotReadable(NotReadable::Full),
        StorageState::Working {
            what: StorageJob::Backup,
            pct: 100,
        },
    ];
    for state in states {
        for (warn, full, include, other) in [
            (false, false, false, 0),
            (true, false, true, 2),
            (true, true, true, 2),
        ] {
            let st = StorageStatus {
                state,
                warn,
                other_ids: other,
                total_mb: 15_193,
                free_mb: 100,
                messages: 4_000_000_000,
                last_backup: Some(SAMPLE_NOW),
                backups: 65_535,
                overflow: include,
                damaged: warn,
                full,
                backup_full: full,
                rebuilt: include,
            };
            let count = storage::layout(&st, include, 0, crate::tz::Tz::UTC)
                .rows
                .len();
            for sel in 0..count.max(1) {
                let l = storage::layout(&st, include, sel, crate::tz::Tz::UTC);
                assert_eq!(l.rows.len(), count);
                // The focused row is always on screen; a hidden one has an empty rectangle.
                if let Some(r) = l.rows.get(sel) {
                    assert!(r.rect.w == 320, "{state:?}: row {sel} is hidden");
                }
                for r in l.rows.iter().filter(|r| r.rect.w > 0) {
                    assert!(r.rect.h >= 28 && r.rect.w == 320, "{state:?}");
                    assert!(r.rect.y >= 44, "{state:?}: {:?} above the content", r.rect);
                    assert!(
                        r.rect.bottom() <= 224,
                        "{state:?}: {:?} past the content",
                        r.rect
                    );
                }
                for b in &l.blocks {
                    assert!(
                        b.rect.y >= 44 && b.rect.bottom() <= 224,
                        "{state:?}: {:?}",
                        b.rect
                    );
                }
                // Visible rows do not overlap each other.
                let vis: Vec<_> = l.rows.iter().filter(|r| r.rect.w > 0).collect();
                for w in vis.windows(2) {
                    assert!(w[0].rect.bottom() <= w[1].rect.y as u32);
                }
            }
        }
    }
}

#[test]
fn keyboard_walks_the_rows_and_the_toggle_flips() {
    let (mut n, mut ui) = ready_storage();
    assert_eq!(ui.storage_view.unwrap().sel, 0);
    ball(&mut ui, &mut n, 0, 1, T);
    assert_eq!(ui.storage_view.unwrap().sel, 1);
    for _ in 0..5 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    assert_eq!(ui.storage_view.unwrap().sel, 3, "clamped at the last row");
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.storage_view.unwrap().include_identity);
    ui.input(InputEvent::Click, &mut n, T);
    assert!(!ui.storage_view.unwrap().include_identity);
    assert!(n.storage_cmds.is_empty(), "toggling sends nothing");
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, 0, -1, T);
    assert_eq!(ui.storage_view.unwrap().sel, 0);
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.storage_open());
}

#[test]
fn backup_now_sends_the_toggle_and_the_key_is_not_remembered() {
    let (mut n, mut ui) = ready_storage();
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T); // Include node key on
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T); // Back up now
    assert_eq!(
        n.storage_cmds,
        [StorageCommand::Backup {
            include_identity: true
        }]
    );
    assert!(ui.passphrase_open(), "the passphrase is taken at once");
    assert!(!ui.storage_view.unwrap().include_identity);
    // Finish: confirm and run a second backup, which asks again.
    key(&mut ui, &mut n, 13, T);
    type_word(&mut ui, &mut n, "umbrella", T);
    type_word(&mut ui, &mut n, "orphan", T);
    assert!(!ui.passphrase_open());
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(
        n.storage_cmds[1],
        StorageCommand::Backup {
            include_identity: false
        }
    );
}

#[test]
fn use_this_card_and_use_anyway_send_their_commands() {
    let (mut n, mut ui) = storage_screen(StorageState::NeedsConsent, |_| {});
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.storage_cmds, [StorageCommand::UseCard]);
    assert_eq!(ui.storage.state, StorageState::Ready, "shown at once");

    let (mut n, mut ui) =
        storage_screen(StorageState::NotReadable(NotReadable::RolledBack), |_| {});
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.storage_cmds, [StorageCommand::AcceptRollback]);
}

#[test]
fn deleting_old_folders_asks_first() {
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |s| s.other_ids = 2);
    let i = row_index(&ui, RowAction::DeleteOld);
    for _ in 0..i {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    key(&mut ui, &mut n, 13, T);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::DeleteOld { count: 2 }));
    assert!(n.storage_cmds.is_empty());
    // The default button is the safe one.
    key(&mut ui, &mut n, 13, T);
    assert!(n.storage_cmds.is_empty() && !ui.sheet_open());
    // Choose Delete.
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.storage_cmds, [StorageCommand::DeleteOtherIds]);
    assert_eq!(ui.storage.other_ids, 0);
    assert!(!rows(&ui).iter().any(|r| r.action == RowAction::DeleteOld));
    assert!(ui.storage_view.unwrap().sel < rows(&ui).len());
}

#[test]
fn a_refused_command_toasts_and_changes_nothing() {
    let (mut n, mut ui) = ready_storage();
    n.storage_error = Some(StorageError::Busy);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.toast_open());
    assert!(!ui.passphrase_open());
    assert!(n.storage_cmds.is_empty());
}

#[test]
fn touch_drives_the_storage_screen() {
    let (mut n, mut ui) = ready_storage();
    let r = rows(&ui);
    let (x, y) = center(r[2].rect);
    tap(&mut ui, &mut n, x, y, T0);
    assert!(ui.storage_view.unwrap().include_identity);
    assert_eq!(ui.storage_view.unwrap().sel, 2);
    // The whole 30 px row is the target, edge to edge.
    tap(&mut ui, &mut n, 3, r[0].rect.y + 1, T0 + 1000);
    assert!(ui.passphrase_open(), "Back up now by touch");
    assert_eq!(
        n.storage_cmds,
        [StorageCommand::Backup {
            include_identity: true
        }]
    );
}

#[test]
fn touching_past_a_row_does_nothing_and_the_back_arrow_leaves() {
    let (mut n, mut ui) = ready_storage();
    let last = rows(&ui).last().unwrap().rect;
    tap(&mut ui, &mut n, 160, last.bottom() as u16 + 3, T0);
    assert!(n.storage_cmds.is_empty() && ui.storage_open());
    tap(&mut ui, &mut n, 30, 30, T0 + 1000);
    assert!(!ui.storage_open());
}

#[test]
fn pressing_a_row_moves_the_focus_and_a_drag_off_it_cancels() {
    let (mut n, mut ui) = ready_storage();
    let (x, y) = center(rows(&ui)[1].rect);
    touch(&mut ui, &mut n, x, y, TouchPhase::Down, T0);
    assert_eq!(ui.storage_view.unwrap().sel, 1);
    touch(&mut ui, &mut n, x, y - 40, TouchPhase::Up, T0 + 100);
    assert!(!ui.storage_view.unwrap().include_identity, "no tap");
    // The screen is not a scroll surface.
    drag(&mut ui, &mut n, (160, 150), (160, 100), T0 + 1000, 100);
    assert!(n.storage_cmds.is_empty());
}

// ---- first use and problem dialogs ------------------------------------------------------------------

#[test]
fn first_use_dialog_opens_once_defaults_to_not_now_and_carries_the_key_loss_warning() {
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    n.set_storage(|s| s.state = StorageState::NeedsConsent);
    ui.sync(&mut n, T);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::FirstUse));
    let body = DialogKind::FirstUse.body();
    assert!(body.contains("key is lost") && body.contains("never be read again"));
    let Some(Sheet::Dialog { sel, .. }) = ui.sheet_ref() else {
        panic!()
    };
    assert_eq!(*sel, 1);
    key(&mut ui, &mut n, 13, T); // Not now
    assert!(!ui.sheet_open() && n.storage_cmds.is_empty());
    // It does not come back while the state stays the same.
    ui.sync(&mut n, T + 10);
    n.set_storage(|s| s.messages += 1);
    ui.sync(&mut n, T + 20);
    assert!(!ui.sheet_open());
    // Use this card, by touch.
    n.set_storage(|s| s.state = StorageState::NoCard);
    ui.sync(&mut n, T + 30);
    n.set_storage(|s| s.state = StorageState::NeedsConsent);
    ui.sync(&mut n, T + 40);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::FirstUse));
    let y = sheet_button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T0 + 5000);
    assert_eq!(n.storage_cmds, [StorageCommand::UseCard]);
    assert!(!ui.sheet_open());
}

#[test]
fn a_dialog_waits_while_a_chat_is_open_and_never_covers_the_storage_screen() {
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'c', T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.open_conversation().is_some());
    n.set_storage(|s| s.state = StorageState::NeedsConsent);
    ui.sync(&mut n, T);
    assert!(!ui.sheet_open(), "typing in a chat is not interrupted");
    key(&mut ui, &mut n, 8, T); // empty compose: back to the list
    assert!(ui.open_conversation().is_none());
    assert_eq!(sheet_kind(&ui), Some(DialogKind::FirstUse));

    // On the Storage screen the screen itself asks.
    let (_n, ui) = storage_screen(StorageState::NeedsConsent, |_| {});
    assert!(!ui.sheet_open());
}

#[test]
fn problem_dialogs_say_what_is_wrong_and_open_the_storage_screen() {
    let cases = [
        (
            StorageState::NotReadable(NotReadable::NotFat),
            DialogKind::Unreadable(NotReadable::NotFat),
            "Cards over 32 GB need a FAT32 tool",
        ),
        (
            StorageState::NotReadable(NotReadable::CardError),
            DialogKind::Unreadable(NotReadable::CardError),
            "errors",
        ),
        (
            StorageState::NotReadable(NotReadable::HeaderDamaged),
            DialogKind::Unreadable(NotReadable::HeaderDamaged),
            "damaged",
        ),
        (
            StorageState::NotReadable(NotReadable::Full),
            DialogKind::Unreadable(NotReadable::Full),
            "The card is full",
        ),
        (
            StorageState::NotReadable(NotReadable::RolledBack),
            DialogKind::Rollback,
            "Card is older than expected. Use anyway?",
        ),
        (StorageState::Lost, DialogKind::Lost, "stopped answering"),
        (
            StorageState::NotWritable,
            DialogKind::NotWritable,
            "lock switch",
        ),
    ];
    for (state, kind, text) in cases {
        let mut n = FakeNode::with_card();
        let mut ui = booted(&mut n);
        n.set_storage(|s| s.state = state);
        ui.sync(&mut n, T);
        assert_eq!(sheet_kind(&ui), Some(kind), "{state:?}");
        assert!(kind.body().contains(text), "{state:?}");
        if kind == DialogKind::Rollback {
            key(&mut ui, &mut n, 13, T); // Not now
            assert!(n.storage_cmds.is_empty());
            continue;
        }
        // "Open Storage" is the first button.
        ball(&mut ui, &mut n, 0, -1, T);
        key(&mut ui, &mut n, 13, T);
        assert!(ui.storage_open(), "{state:?}");
    }
    // A card that was never in use does not raise "lost".
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    n.set_storage(|s| s.state = StorageState::Lost);
    ui.sync(&mut n, T);
    assert!(!ui.sheet_open());
}

#[test]
fn a_full_card_is_said_once_and_stays_in_use() {
    let kind = DialogKind::Unreadable(NotReadable::Full);
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    n.set_storage(|s| {
        s.full = true;
        s.free_mb = 0;
    });
    ui.sync(&mut n, T);
    assert_eq!(sheet_kind(&ui), Some(kind));
    key(&mut ui, &mut n, 13, T); // Close
    assert!(!ui.sheet_open());
    assert_eq!(tile_line(&ui), "Card full");
    // Later news of a card that is still full does not ask for attention again.
    n.set_storage(|s| s.messages += 1);
    ui.sync(&mut n, T + 10);
    assert!(!ui.sheet_open());
    // Neither do states that come and go with it.
    for state in [
        StorageState::Working {
            what: StorageJob::DeleteOld,
            pct: 10,
        },
        StorageState::Ready,
    ] {
        n.set_storage(|s| s.state = state);
        ui.sync(&mut n, T + 20);
        assert!(!ui.sheet_open(), "{state:?}");
    }
    // The card is still in use: its screen has the usual rows and says what is wrong.
    let screen = storage::layout(&n.storage(), false, 0, crate::tz::Tz::UTC);
    assert!(!screen.rows.is_empty());
    assert!(
        screen
            .blocks
            .iter()
            .any(|b| b.text.as_str().contains("Card full"))
    );
    // Room again, then full again: that is news.
    n.set_storage(|s| s.full = false);
    ui.sync(&mut n, T + 30);
    assert!(!ui.sheet_open());
    n.set_storage(|s| s.full = true);
    ui.sync(&mut n, T + 40);
    assert_eq!(sheet_kind(&ui), Some(kind));
}

#[test]
fn a_card_that_is_lost_while_it_gets_full_is_lost() {
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    n.set_storage(|s| {
        s.full = true;
        s.state = StorageState::Lost;
    });
    ui.sync(&mut n, T);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::Lost));
}

/// Notices wait while a chat is open. One that is still true when it closes is shown then.
#[test]
fn a_full_card_is_still_said_after_a_job_of_the_card() {
    let kind = DialogKind::Unreadable(NotReadable::Full);
    let job = StorageState::Working {
        what: StorageJob::DeleteOld,
        pct: 10,
    };
    // Full while a chat is open; then a job begins and ends.
    let full_in_chat = |n: &mut FakeNode| {
        let (mut ui, _) = typing_in_a_channel(n, "");
        n.set_storage(|s| s.full = true);
        ui.sync(n, T);
        for state in [job, StorageState::Ready] {
            n.set_storage(|s| s.state = state);
            ui.sync(n, T);
        }
        assert!(!ui.sheet_open());
        ui
    };
    let mut n = FakeNode::with_card();
    let mut ui = full_in_chat(&mut n);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(sheet_kind(&ui), Some(kind));
    // Room again before the chat closes: nothing to say.
    let mut n = FakeNode::with_card();
    let mut ui = full_in_chat(&mut n);
    n.set_storage(|s| s.full = false);
    ui.sync(&mut n, T);
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.sheet_open());
    // A lost card matters more, and is no news once it is back.
    let mut n = FakeNode::with_card();
    let mut ui = full_in_chat(&mut n);
    n.set_storage(|s| {
        s.full = false;
        s.state = StorageState::Lost;
    });
    ui.sync(&mut n, T);
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, T);
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.sheet_open());
}

#[test]
fn a_replaced_channel_does_not_hide_that_the_card_is_lost() {
    for (lost, want) in [
        (true, DialogKind::Lost),
        (false, DialogKind::ChannelReplaced),
    ] {
        let mut n = FakeNode::with_card();
        let (mut ui, idx) = typing_in_a_channel(&mut n, "");
        if lost {
            n.set_storage(|s| s.state = StorageState::Lost);
            ui.sync(&mut n, T);
        }
        // The phone app puts another channel in the slot: the chat closes.
        replace_channel(&mut n, idx, "Another one", 99);
        ui.sync(&mut n, T);
        assert_eq!(sheet_kind(&ui), Some(want));
    }
}

#[test]
fn the_screen_texts_match_the_guidance() {
    let text = |state| {
        let st = StorageStatus {
            state,
            ..StorageStatus::default()
        };
        storage::layout(&st, false, 0, crate::tz::Tz::UTC)
            .blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    };
    assert!(text(StorageState::NoCard).contains("FAT32"));
    assert!(
        text(StorageState::NotReadable(NotReadable::NotFat))
            .contains("Cards over 32 GB need a FAT32 tool")
    );
    assert!(
        text(StorageState::NotReadable(NotReadable::RolledBack))
            .contains("Card is older than expected. Use anyway?")
    );
    assert!(text(StorageState::NeedsConsent).contains("can never be read again"));
    let t = text(StorageState::NotWritable);
    assert!(t.contains("Card not writable") && t.contains("lock switch"));
    assert!(t.contains("another card") && !t.contains("lost"));
}

#[test]
fn backup_result_toasts_follow_the_card() {
    let (mut n, mut ui) = ready_storage();
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, 13, T);
    type_word(&mut ui, &mut n, "umbrella", T);
    type_word(&mut ui, &mut n, "orphan", T);
    // Confirming toasts; drop it, then let the backup finish with a new file on the card.
    ui.tick(&mut n, T + 10_000);
    assert!(!ui.toast_open());
    n.set_storage(|s| {
        s.state = StorageState::Ready;
        s.backups += 1;
    });
    ui.sync(&mut n, T + 10_100);
    assert!(ui.toast_open(), "Backup saved");

    // A backup that ends without a new file failed.
    let (mut n, mut ui) = ready_storage();
    n.set_storage(|s| {
        s.state = StorageState::Working {
            what: StorageJob::Backup,
            pct: 50,
        }
    });
    ui.sync(&mut n, T);
    assert!(!ui.toast_open());
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, T + 10);
    assert!(ui.toast_open(), "Backup failed");
}

fn toast_text(ui: &Ui) -> std::string::String {
    ui.toast
        .as_ref()
        .map(|t| std::format!("{} {}", t.title, t.text))
        .unwrap_or_default()
}

/// The words are of a file that is gone: the page must not go on as if the backup were there.
#[test]
fn a_backup_that_fails_under_the_passphrase_page_closes_it_and_says_so() {
    for state in [
        StorageState::Ready,
        StorageState::Lost,
        StorageState::NotWritable,
        StorageState::NoCard,
    ] {
        for confirming in [false, true] {
            for question in [false, true] {
                let (mut n, mut ui) = passphrase_page();
                assert!(n.storage.backups > 0, "older ones are no sign of this one");
                if confirming {
                    key(&mut ui, &mut n, 13, T);
                    type_str(&mut ui, &mut n, "umb", T);
                }
                if question {
                    tap(&mut ui, &mut n, 20, 36, T0 + 1000);
                    assert_eq!(sheet_kind(&ui), Some(DialogKind::AbortBackup));
                }
                // As the storage task reports it: a lost card has no figures.
                n.set_storage(|s| {
                    s.state = state;
                    if state != StorageState::Ready {
                        s.backups = 0;
                    }
                });
                ui.sync(&mut n, T0 + 1500);
                assert!(!ui.passphrase_open() && !ui.sheet_open(), "{state:?}");
                assert!(ui.pass_ref().is_wiped(), "words and typed letters zeroed");
                assert_eq!(toast_text(&ui), "Backup failed Nothing was saved.");
            }
        }
    }
}

#[test]
fn a_backup_that_fails_while_the_screen_is_dark_lights_it() {
    let (mut n, mut ui) = passphrase_page();
    let dark = T0 + crate::app::SCREEN_TIMEOUT_MS + 10;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on() && ui.passphrase_open());
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, dark + 10);
    assert!(ui.screen_on() && !ui.passphrase_open());
    assert_eq!(toast_text(&ui), "Backup failed Nothing was saved.");
}

#[test]
fn a_backup_that_is_written_leaves_the_passphrase_page_up() {
    let (mut n, mut ui) = passphrase_page();
    n.set_storage(|s| {
        s.state = StorageState::Ready;
        s.backups += 1;
    });
    ui.sync(&mut n, T);
    assert!(ui.passphrase_open() && !ui.toast_open());
}

/// The file is complete, and then the card fails: the backup is there and needs its words.
#[test]
fn a_backup_is_saved_also_if_the_card_is_lost_right_after_it() {
    for state in [StorageState::Lost, StorageState::NotWritable] {
        // The UI sees the new count before the card is lost, or only together with that.
        for seen in [true, false] {
            let (mut n, mut ui) = passphrase_page();
            if seen {
                n.set_storage(|s| s.backups += 1);
                ui.sync(&mut n, T);
            }
            n.set_storage(|s| {
                s.backups += u16::from(!seen);
                s.state = state;
            });
            ui.sync(&mut n, T);
            assert!(ui.passphrase_open(), "{state:?} {seen}");
            assert!(!ui.pass_ref().is_wiped() && !ui.toast_open());
            // The next one fails, and says so.
            n.set_storage(|s| {
                s.state = StorageState::Working {
                    what: StorageJob::Backup,
                    pct: 0,
                }
            });
            ui.sync(&mut n, T);
            n.set_storage(|s| s.state = state);
            ui.sync(&mut n, T);
            assert_eq!(toast_text(&ui), "Backup failed Nothing was saved.");
        }
    }
}

#[test]
fn a_backup_that_does_not_fit_says_that_the_card_is_full() {
    let (mut n, mut ui) = passphrase_page();
    n.set_storage(|s| {
        s.state = StorageState::Ready;
        s.backup_full = true;
    });
    ui.sync(&mut n, T);
    assert!(!ui.passphrase_open() && ui.pass_ref().is_wiped());
    assert_eq!(
        toast_text(&ui),
        "Backup failed Card full. Nothing was saved."
    );
}

/// The card goes on writing until it sees the command, and then ends without a new file.
#[test]
fn a_backup_deleted_while_it_is_written_shows_no_failure() {
    let delete = |n: &mut FakeNode, ui: &mut Ui| {
        key(ui, n, 8, T);
        let y = sheet_button_y(ui, 0);
        tap(ui, n, 160, y, T0);
    };
    let (mut n, mut ui) = passphrase_page();
    n.delete_later = true;
    delete(&mut n, &mut ui);
    assert_eq!(n.storage_cmds.last(), Some(&StorageCommand::DeleteBackup));
    assert_eq!(toast_text(&ui), "Backup deleted ");
    ui.tick(&mut n, T0 + 10_000);
    assert!(!ui.toast_open());
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, T0 + 10_010);
    assert_eq!(toast_text(&ui), "");
    // The next backup that fails says so again.
    let _ = n.storage_command(StorageCommand::Backup {
        include_identity: false,
    });
    ui.sync(&mut n, T0 + 10_020);
    assert!(ui.passphrase_open());
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, T0 + 10_030);
    assert_eq!(toast_text(&ui), "Backup failed Nothing was saved.");

    // A deletion that is refused hides nothing.
    let (mut n, mut ui) = passphrase_page();
    n.storage_error = Some(StorageError::Unavailable);
    delete(&mut n, &mut ui);
    n.set_storage(|s| s.state = StorageState::Ready);
    ui.sync(&mut n, T0 + 500);
    assert_eq!(toast_text(&ui), "Backup failed Nothing was saved.");
}

// ---- the passphrase page ------------------------------------------------------------------------------

#[test]
fn the_passphrase_never_appears_in_debug_output() {
    let (n, ui) = passphrase_page();
    let words: Vec<&str> = SAMPLE_PASSPHRASE.split('-').collect();
    let dumps = [
        format!("{:?}", ui.pass_ref()),
        format!("{:?}", ui.pass_ref().phrase),
        format!("{:?}", n.pending_passphrase),
        format!("{:?}", n.storage),
        format!("{:?}", NodeEvent::Storage),
        format!(
            "{:?}",
            StorageCommand::Backup {
                include_identity: true
            }
        ),
        format!(
            "{:?}",
            Sheet::Dialog {
                kind: DialogKind::AbortBackup,
                sel: 2
            }
        ),
    ];
    for d in &dumps {
        for w in &words {
            assert!(!d.contains(w), "{w} leaked in {d}");
        }
        assert!(!d.contains(SAMPLE_PASSPHRASE));
    }
    assert!(ui.passphrase_open());
    assert_eq!(
        ui.pass_ref().phrase.as_bytes(),
        SAMPLE_PASSPHRASE.as_bytes(),
        "the page holds it"
    );
}

#[test]
fn the_node_gives_the_passphrase_up_once() {
    let (n, _ui) = passphrase_page();
    assert!(n.pending_passphrase.is_none(), "the node forgot its copy");
    let mut n = n;
    let mut p = Passphrase::new();
    assert!(!n.take_backup_passphrase(&mut p));
    assert!(p.is_empty());
}

#[test]
fn words_three_and_seven_confirm_and_wrong_words_retry() {
    let (mut n, mut ui) = passphrase_page();
    assert_eq!(ui.pass_ref().stage, Stage::Show);
    key(&mut ui, &mut n, 13, T); // I wrote it down
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(0));
    // Word 3 is "umbrella"; word 1 is wrong.
    type_word(&mut ui, &mut n, "mushroom", T);
    assert!(ui.pass_ref().wrong);
    assert!(
        ui.pass_ref().typed_str().is_empty(),
        "input cleared for the retry"
    );
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(0));
    // Capital letters and stray characters are tolerated.
    type_word(&mut ui, &mut n, "UMB-rella ", T);
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(1));
    assert!(!ui.pass_ref().wrong);
    // Word 7 is "orphan": word 3 again is wrong.
    type_word(&mut ui, &mut n, "umbrella", T);
    assert!(ui.pass_ref().wrong);
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(1));
    type_word(&mut ui, &mut n, "orphan", T);
    assert!(!ui.passphrase_open());
    assert!(ui.toast_open());
    assert!(ui.pass_ref().is_wiped());
    assert!(
        n.storage_cmds.len() == 1,
        "no delete: only the backup command"
    );
    assert!(ui.storage_open(), "back on the Storage screen");
}

#[test]
fn an_empty_enter_does_nothing_and_backspace_walks_back_to_the_words() {
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(0));
    assert!(!ui.pass_ref().wrong);
    type_str(&mut ui, &mut n, "um", T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(0), "still typing");
    key(&mut ui, &mut n, 8, T);
    assert_eq!(
        ui.pass_ref().stage,
        Stage::Show,
        "empty input: back to the words"
    );
    // A word longer than any BIP39 word is cut, not an error.
    key(&mut ui, &mut n, 13, T);
    type_str(&mut ui, &mut n, "abcdefghijklmnop", T);
    assert_eq!(ui.pass_ref().typed_str().len(), passphrase::WORD_MAX);
}

#[test]
fn back_asks_before_giving_up_and_the_default_keeps_the_page() {
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 8, T);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::AbortBackup));
    assert!(
        DialogKind::AbortBackup
            .body()
            .contains("can't be opened without the passphrase")
    );
    key(&mut ui, &mut n, 13, T); // default: Show words
    assert!(ui.passphrase_open() && !ui.sheet_open());
    assert!(!ui.pass_ref().phrase.is_empty());
    // Backspace on the question also keeps the page.
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    assert!(ui.passphrase_open() && !ui.sheet_open());
}

#[test]
fn deleting_the_backup_sends_the_command_and_wipes_everything() {
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, T);
    type_str(&mut ui, &mut n, "umb", T); // some input in the buffer
    ball(&mut ui, &mut n, 0, 0, T);
    // The back arrow asks too.
    tap(&mut ui, &mut n, 20, 36, T0);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::AbortBackup));
    let y = sheet_button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T0 + 1000);
    assert_eq!(n.storage_cmds.last(), Some(&StorageCommand::DeleteBackup));
    assert!(!ui.passphrase_open());
    assert!(ui.pass_ref().is_wiped(), "words and typed letters zeroed");
}

#[test]
fn keeping_the_backup_wipes_without_a_command() {
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 8, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T); // Keep backup
    assert!(!ui.passphrase_open());
    assert!(ui.pass_ref().is_wiped());
    assert_eq!(n.storage_cmds.len(), 1);
    assert!(ui.toast_open());
}

#[test]
fn buffers_are_zero_after_every_way_out() {
    // Confirm, abort-delete, abort-keep, and typing leftovers on each.
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, T);
    type_str(&mut ui, &mut n, "orp", T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T); // back to the words
    key(&mut ui, &mut n, 8, T); // abort question
    key(&mut ui, &mut n, 13, T); // show words
    assert!(!ui.pass_ref().is_wiped());
    key(&mut ui, &mut n, 8, T);
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T); // Delete backup
    assert!(ui.pass_ref().is_wiped());
    // A fresh page after a wipe starts clean.
    let mut p = Passphrase::new();
    p.set(SAMPLE_PASSPHRASE.as_bytes());
    n.pending_passphrase = Some(p);
    n.set_storage(|_| {});
    ui.sync(&mut n, T + 100);
    assert!(ui.passphrase_open());
    assert!(ui.pass_ref().typed_str().is_empty());
}

#[test]
fn a_new_message_does_not_pull_the_user_off_the_page() {
    let (mut n, mut ui) = passphrase_page();
    n.arrive(
        ConvId::Dm(SAMPLE_PREFIX_AMELIE),
        "A",
        "hello",
        SAMPLE_NOW + 9,
    );
    ui.sync(&mut n, T + 50);
    assert!(!ui.toast_open());
    key(&mut ui, &mut n, 13, T + 60);
    assert!(ui.passphrase_open() && ui.open_conversation().is_none());
}

#[test]
fn touch_continues_from_the_words_and_shows_them_again() {
    let (mut n, mut ui) = passphrase_page();
    let (x, y) = center(passphrase::BUTTON);
    const { assert!(passphrase::BUTTON.h >= 28) };
    tap(&mut ui, &mut n, x, y, T0 + 1000);
    assert_eq!(ui.pass_ref().stage, Stage::Confirm(0));
    tap(&mut ui, &mut n, x, y, T0 + 2000);
    assert_eq!(ui.pass_ref().stage, Stage::Show);
    // Touching anywhere else does nothing.
    tap(&mut ui, &mut n, 160, 100, T0 + 3000);
    assert_eq!(ui.pass_ref().stage, Stage::Show);
    assert!(ui.passphrase_open());
}

#[test]
fn the_words_are_not_in_the_cells_the_ui_compares() {
    // Two different passphrases paint the same cells: nothing derived from a word is kept for
    // diffing, so a change of words alone is invisible to the planner (the page is always
    // entered fresh, which dirties it).
    let (mut n, mut ui) = passphrase_page();
    let _ = ui.take_dirty();
    ui.tick(&mut n, T + 1);
    assert!(ui.take_dirty().is_empty());
    // The pixels do depend on the words.
    let a = render_full(&ui);
    let (mut n2, mut ui2) = passphrase_page();
    n2.pending_passphrase = None;
    let mut other = Passphrase::new();
    other.set(b"alpha-bravo-charlie-delta-echo-foxtrot-golf-hotel");
    ui2.pass.phrase.set(other.as_bytes());
    assert_ne!(a, render_full(&ui2));
}

// ---- repaint minimality ----------------------------------------------------------------------------------

#[test]
fn idle_on_the_new_screens_is_quiet() {
    let (mut n, mut ui) = ready_storage();
    for t in [T + 100, T + 20_000, T + 40_000] {
        ui.tick(&mut n, t);
        ui.sync(&mut n, t);
        assert!(ui.take_dirty().is_empty(), "storage screen at {t}");
    }
    let (mut n, mut ui) = passphrase_page();
    let _ = ui.take_dirty();
    for t in [T + 100, T + 20_000, T + 40_000] {
        ui.tick(&mut n, t);
        ui.sync(&mut n, t);
        assert!(ui.take_dirty().is_empty(), "passphrase page at {t}");
    }
}

#[test]
fn moving_the_focus_repaints_two_rows() {
    let (mut n, mut ui) = ready_storage();
    let r = rows(&ui);
    ball(&mut ui, &mut n, 0, 1, T);
    let d = ui.take_dirty();
    assert!(!d.is_empty());
    let area = r[0].rect.union(&r[1].rect);
    assert!(area_ok(&d, area), "{:?} vs {area:?}", d.rects());
}

#[test]
fn progress_repaints_only_the_bar_and_its_number() {
    let (mut n, mut ui) = storage_screen(
        StorageState::Working {
            what: StorageJob::Backup,
            pct: 10,
        },
        |_| {},
    );
    let _ = ui.take_dirty();
    let (bar, _) = storage::layout(&ui.storage, false, 0, crate::tz::Tz::UTC)
        .bar
        .unwrap();
    n.set_storage(|s| {
        s.state = StorageState::Working {
            what: StorageJob::Backup,
            pct: 11,
        }
    });
    ui.sync(&mut n, T + 10);
    let d = ui.take_dirty();
    assert!(!d.is_empty());
    let area = Rect::new(bar.x, bar.y - 20, bar.w, bar.h + 20);
    assert!(area_ok(&d, area), "{:?}", d.rects());
    // The info rows underneath are not on screen, so the tabs and header are untouched.
}

#[test]
fn typing_a_letter_repaints_only_the_input_field() {
    let (mut n, mut ui) = passphrase_page();
    key(&mut ui, &mut n, 13, T);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, b'u', T);
    let d = ui.take_dirty();
    assert!(!d.is_empty());
    assert!(area_ok(&d, passphrase::INPUT), "{:?}", d.rects());
    key(&mut ui, &mut n, b'x', T);
    key(&mut ui, &mut n, 13, T); // wrong word: message line and field
    let d = ui.take_dirty();
    assert!(area_ok(&d, Rect::new(0, 60, 320, 100)), "{:?}", d.rects());
}

#[test]
fn leaving_the_words_repaints_the_whole_region_they_were_drawn_in() {
    let (mut n, mut ui) = passphrase_page();
    let before = render_full(&ui);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, 13, T); // to the confirmation: words off screen
    let d = ui.take_dirty();
    for i in 0..8 {
        let col = i / 4;
        let w = Rect::new(8 + col as u16 * 156, 68 + (i % 4) as u16 * 30, 152, 30);
        assert!(covered(&d, w), "word {i} area not repainted");
    }
    let after = render_full(&ui);
    assert_ne!(before, after);
    // And the abort path.
    let (mut n, mut ui) = passphrase_page();
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, 8, T);
    key(&mut ui, &mut n, 8, T);
    ball(&mut ui, &mut n, 0, -1, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    let d = ui.take_dirty();
    for i in 0..8 {
        let col = i / 4;
        let w = Rect::new(8 + col as u16 * 156, 68 + (i % 4) as u16 * 30, 152, 30);
        assert!(covered(&d, w), "word {i} area not repainted on abort");
    }
}

// ---- the contract with a node that has no storage ----------------------------------------------------------

struct Bare;

impl UiNode for Bare {
    fn revisions(&self) -> Revisions {
        Revisions::default()
    }
    fn status(&self) -> NodeStatus {
        FakeNode::sample().status
    }
    fn for_each_conversation(&self, _: &mut dyn FnMut(&ConvSummary)) {}
    fn for_each_contact(&self, _: &mut dyn FnMut(&ContactSummary)) {}
    fn for_each_channel(&self, _: &mut dyn FnMut(&ChannelSummary)) {}
    fn messages(
        &self,
        _: ConvId,
        _: Option<MsgId>,
        _: usize,
        _: &mut dyn FnMut(&Message),
    ) -> usize {
        0
    }
    fn message(&self, _: MsgId) -> Option<Message> {
        None
    }
    fn max_text_bytes(&self, _: ConvId) -> usize {
        TEXT_MAX
    }
    fn take_event(&mut self) -> Option<NodeEvent> {
        None
    }
    fn send_text(&mut self, _: ConvId, _: &str) -> Result<MsgId, SendError> {
        Err(SendError::Busy)
    }
    fn retry(&mut self, _: MsgId) -> Result<(), SendError> {
        Err(SendError::Busy)
    }
    fn mark_read(&mut self, _: ConvId) {}
    fn send_advert(&mut self, _: AdvertKind) {}
}

#[test]
fn a_node_without_storage_gets_no_card_refuses_commands_and_has_no_passphrase() {
    let mut b = Bare;
    assert_eq!(b.storage().state, StorageState::NoCard);
    assert_eq!(
        b.storage_command(StorageCommand::UseCard),
        Err(StorageError::Unavailable)
    );
    let mut p = Passphrase::new();
    assert!(!b.take_backup_passphrase(&mut p));
    let mut ui = Ui::new();
    ui.sync(&mut b, 1000);
    ui.skip_splash();
    key_ui(&mut ui, &mut b, b's');
    assert!(ui.storage_open());
    assert_eq!(Revisions::default().storage, 0);
}

fn key_ui(ui: &mut Ui, node: &mut dyn UiNode, b: u8) {
    ui.input(InputEvent::Key(Key::Char(b)), node, 2000);
}

// ---- random input ---------------------------------------------------------------------------------------------

#[test]
fn random_input_with_storage_never_panics_wipes_the_passphrase_and_strips_match() {
    let mut seed = 0xFEED_FACE_CAFE_BEEFu64;
    let mut next = move || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    let states = [
        StorageState::NoCard,
        StorageState::Starting,
        StorageState::NeedsConsent,
        StorageState::Ready,
        StorageState::Lost,
        StorageState::NotWritable,
        StorageState::NotReadable(NotReadable::NotFat),
        StorageState::NotReadable(NotReadable::CardError),
        StorageState::NotReadable(NotReadable::HeaderDamaged),
        StorageState::NotReadable(NotReadable::RolledBack),
        StorageState::Working {
            what: StorageJob::Backup,
            pct: 40,
        },
        StorageState::Working {
            what: StorageJob::DeleteOld,
            pct: 100,
        },
    ];
    let mut n = FakeNode::with_card();
    let mut ui = Ui::new();
    let mut now = 1000u32;
    ui.sync(&mut n, now);
    let mut seen_page = false;
    for step in 0..6000 {
        now = now.wrapping_add(next() % 900);
        match next() % 9 {
            0 => {
                let st = states[(next() % states.len() as u32) as usize];
                let (w, f, o) = (next() % 2 == 0, next() % 20_000, (next() % 4) as u8);
                n.set_storage(|s| {
                    s.state = st;
                    s.warn = w;
                    s.free_mb = f;
                    s.other_ids = o;
                });
                ui.sync(&mut n, now);
            }
            1 => {
                // A passphrase becomes ready while the user is anywhere.
                let mut p = Passphrase::new();
                p.set(SAMPLE_PASSPHRASE.as_bytes());
                n.pending_passphrase = Some(p);
                n.set_storage(|_| {});
                ui.sync(&mut n, now);
            }
            2 => {
                let (x, y) = ((next() % 330) as u16, (next() % 250) as u16);
                for phase in [TouchPhase::Down, TouchPhase::Up] {
                    now = now.wrapping_add(next() % 300);
                    ui.input(InputEvent::Touch { x, y, phase }, &mut n, now);
                }
            }
            _ => {}
        }
        let ev = match next() % 10 {
            0..=2 => InputEvent::Key(Key::Char(
                b"isc umbrellaorphan-,.xyz"[(next() % 24) as usize],
            )),
            3 => InputEvent::Key(Key::Enter),
            4 => InputEvent::Key(Key::Backspace),
            5..=7 => InputEvent::Ball {
                dx: (next() % 3) as i8 - 1,
                dy: (next() % 3) as i8 - 1,
            },
            8 => InputEvent::Click,
            _ => {
                InputEvent::Key(Key::from_keyboard_byte((next() % 256) as u8).unwrap_or(Key::Enter))
            }
        };
        ui.input(ev, &mut n, now);
        if next() % 7 == 0 {
            ui.tick(&mut n, now.wrapping_add(next() % 70_000));
        }
        seen_page |= ui.passphrase_open();
        if !ui.passphrase_open() {
            assert!(ui.pass_ref().is_wiped(), "step {step}: words left behind");
        }
        let d = ui.take_dirty();
        assert!(d.rects().len() <= MAX_DIRTY);
        if step % 89 == 0 {
            assert!(
                render_full(&ui) == render_via_strips(&ui, STRIP_PIXELS),
                "step {step}"
            );
        }
    }
    assert!(seen_page, "the run reached the passphrase page");
}

#[test]
fn strips_match_for_every_storage_scenario_at_odd_strip_sizes() {
    for (name, ui) in scenarios().into_iter().filter(|(n, _)| {
        n.starts_with("storage")
            || n.starts_with("passphrase")
            || n.starts_with("dialog")
            || n.starts_with("info-storage")
    }) {
        let full = render_full(&ui);
        for max in [STRIP_PIXELS, 1000, 320, 7] {
            assert!(full == render_via_strips(&ui, max), "{name} at {max}");
        }
    }
}

// ---- keep extra contacts on the card ------------------------------------------------------------

fn overflow_row(ui: &Ui) -> usize {
    row_index(ui, RowAction::ToggleOverflow)
}

#[test]
fn the_overflow_row_is_off_by_default_and_explains_itself() {
    let (_n, ui) = ready_storage();
    assert!(!ui.storage.overflow);
    // With the row focused the whole explanation is on screen.
    let at = overflow_row(&ui);
    let l = storage::layout(&ui.storage, false, at, crate::tz::Tz::UTC);
    let r = &l.rows[at];
    assert_eq!(r.label.as_str(), "Keep extra contacts on the card");
    assert_eq!(r.checked, Some(false));
    let all: std::string::String = l.blocks.iter().map(|b| b.text.as_str()).collect();
    assert!(all.contains("stay on the card"), "{all}");
    assert!(all.contains("overwrite oldest"), "{all}");
    assert!(all.contains("next advert"), "{all}");
    // No card, no row: the setting is on this screen only while a card is in use.
    let none = storage::layout(&StorageStatus::default(), false, 0, crate::tz::Tz::UTC);
    assert!(
        none.rows
            .iter()
            .all(|r| r.action != RowAction::ToggleOverflow)
    );
}

#[test]
fn keys_and_trackball_flip_the_overflow_setting() {
    let (mut n, mut ui) = ready_storage();
    for _ in 0..overflow_row(&ui) {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.storage_cmds, [StorageCommand::SetOverflow(true)]);
    assert!(ui.storage.overflow, "the screen follows the node");
    assert_eq!(rows(&ui)[overflow_row(&ui)].checked, Some(true));
    ui.input(InputEvent::Click, &mut n, T);
    assert_eq!(n.storage_cmds[1], StorageCommand::SetOverflow(false));
    assert!(!ui.storage.overflow);
}

#[test]
fn touch_flips_the_overflow_setting_and_a_refusal_changes_nothing() {
    let (mut n, mut ui) = ready_storage();
    // The row and its explanation are on screen once it has the focus.
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    let (x, y) = center(rows(&ui)[overflow_row(&ui)].rect);
    tap(&mut ui, &mut n, x, y, T0);
    assert_eq!(n.storage_cmds, [StorageCommand::SetOverflow(true)]);
    assert!(ui.storage.overflow);
    n.storage_error = Some(StorageError::Busy);
    let (x, y) = center(rows(&ui)[overflow_row(&ui)].rect);
    tap(&mut ui, &mut n, x, y, T0 + 1000);
    assert!(ui.storage.overflow, "refused: unchanged");
    assert_eq!(n.storage_cmds.len(), 1);
}

#[test]
fn a_tall_screen_scrolls_to_the_focused_row() {
    // Warning, the key text and old folders together are taller than the content area.
    let (mut n, mut ui) = storage_screen(StorageState::Ready, |s| {
        s.warn = true;
        s.other_ids = 2;
    });
    let _ = ui.take_dirty();
    let count = rows(&ui).len();
    assert_eq!(count, 5);
    for _ in 0..count {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    let r = rows(&ui);
    let last = &r[count - 1];
    assert_eq!(last.action, RowAction::DeleteOld);
    assert!(
        last.rect.w > 0 && last.rect.bottom() <= 224,
        "{:?}",
        last.rect
    );
    // Touching it opens the dialog.
    let (x, y) = center(last.rect);
    tap(&mut ui, &mut n, x, y, T0 + 2000);
    assert!(matches!(
        sheet_kind(&ui),
        Some(DialogKind::DeleteOld { count: 2 })
    ));
}

// ---- damaged data, rebuilt index, refused backup delete -----------------------------------------------

#[test]
fn damaged_data_shows_on_the_tile_and_the_screen() {
    let (mut n, mut ui) = ready_storage();
    assert!(!tile_line(&ui).contains("damaged"));
    n.set_storage(|s| s.damaged = true);
    ui.sync(&mut n, T);
    assert_eq!(tile_line(&ui), "Data damaged");
    let l = storage::layout(&ui.storage, false, 0, crate::tz::Tz::UTC);
    assert!(
        l.blocks
            .iter()
            .any(|b| b.text.as_str() == "Some data damaged")
    );
    n.set_storage(|s| s.damaged = false);
    ui.sync(&mut n, T + 10);
    let l = storage::layout(&ui.storage, false, 0, crate::tz::Tz::UTC);
    assert!(l.blocks.iter().all(|b| !b.text.contains("damaged")));
}

#[test]
fn a_rebuilt_index_changes_the_rollback_wording_only() {
    let text = "This card's index was rebuilt; it may be older than expected. Use anyway?";
    let mut n = FakeNode::with_card();
    let mut ui = booted(&mut n);
    n.set_storage(|s| {
        s.state = StorageState::NotReadable(NotReadable::RolledBack);
        s.rebuilt = true;
    });
    ui.sync(&mut n, T);
    let kind = sheet_kind(&ui).expect("dialog");
    assert_eq!(kind, DialogKind::RebuiltRollback);
    assert_eq!(kind.body(), text);
    let y = sheet_button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T0);
    assert_eq!(n.storage_cmds, [StorageCommand::AcceptRollback]);

    // The screen says the same; without the flag it keeps the old words.
    let st = StorageStatus {
        state: StorageState::NotReadable(NotReadable::RolledBack),
        rebuilt: true,
        ..StorageStatus::default()
    };
    let l = storage::layout(&st, false, 0, crate::tz::Tz::UTC);
    assert!(l.blocks.iter().any(|b| b.text.as_str() == text));
    let st = StorageStatus {
        rebuilt: false,
        ..st
    };
    let l = storage::layout(&st, false, 0, crate::tz::Tz::UTC);
    assert!(l.blocks.iter().all(|b| b.text.as_str() != text));
    // `rebuilt` alone, on a card in another state, changes nothing.
    let st = StorageStatus {
        state: StorageState::Ready,
        rebuilt: true,
        ..StorageStatus::default()
    };
    assert_eq!(
        storage::layout(&st, false, 0, crate::tz::Tz::UTC)
            .blocks
            .len(),
        storage::layout(
            &StorageStatus {
                rebuilt: false,
                ..st
            },
            false,
            0,
            crate::tz::Tz::UTC
        )
        .blocks
        .len()
    );
}

#[test]
fn a_refused_backup_delete_does_not_say_deleted() {
    let (mut n, mut ui) = passphrase_page();
    n.storage_error = Some(StorageError::Unavailable);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(sheet_kind(&ui), Some(DialogKind::AbortBackup));
    let y = sheet_button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T0 + 1000);
    assert!(n.storage_cmds.last() != Some(&StorageCommand::DeleteBackup));
    assert!(ui.toast_open());
    assert!(
        ui.toast
            .as_ref()
            .is_some_and(|t| t.title.as_str() != "Backup deleted")
    );
}
