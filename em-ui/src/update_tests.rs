//! Tests of the firmware-update screens: the decision guard, the sheet that opens by itself,
//! the page in each state, the settings form and its secrets, and what repaints.

use crate::app::Ui;
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::UiNode;
use crate::screens::fwsheet::{AskKind, GUARD_MS, Hit, Slot, slot_labels};
use crate::screens::update::{self, Act, Out, Row};
use crate::sim::*;
use crate::sim_fw::{
    T, after_guard, home_ui, node_with, open_update, signed_image, tightest_image, unsigned_image,
    update_page,
};
use crate::update::*;
use std::format;
use std::string::String;
use std::vec::Vec;

const ESC: u8 = 0x1B;

fn sheet_at(n: &mut FakeNode, img: PendingImage) -> Ui {
    n.set_update(|v| v.state = UpdateState::AwaitDecision(img));
    let mut ui = home_ui(n);
    ui.sync(n, T + 1);
    ui
}

fn custom_ui() -> (FakeNode, Ui) {
    let mut n = FakeNode::with_update();
    let ui = sheet_at(&mut n, unsigned_image());
    (n, ui)
}

fn last_decision(n: &FakeNode) -> Option<Decision> {
    n.update_cmds.iter().rev().find_map(|c| match c {
        UpdateCmd::Decide { decision, .. } => Some(*decision),
        _ => None,
    })
}

fn decisions(n: &FakeNode) -> usize {
    n.update_cmds
        .iter()
        .filter(|c| matches!(c, UpdateCmd::Decide { .. }))
        .count()
}

fn center(r: Rect) -> (u16, u16) {
    (r.x + r.w / 2, r.y + r.h / 2)
}

fn slot_center(ui: &Ui, slot: Slot) -> (u16, u16) {
    let l = ui.fw_decision().expect("sheet").layout();
    center(l.slots.iter().find(|(s, _)| *s == slot).expect("slot").1)
}

// ---- the decision guard ------------------------------------------------------------------------

#[test]
fn the_open_app_is_reported() {
    use crate::screens::apps::BuiltIn;
    let mut n = node_with(UpdateState::Idle);
    let mut ui = home_ui(&mut n);
    assert_eq!(ui.app_open(), None);
    open_update(&mut ui, &mut n, T);
    assert_eq!(ui.app_open(), Some(BuiltIn::Firmware));
}

#[test]
fn the_sheet_opens_by_itself_with_discard_focused() {
    let (_n, ui) = custom_ui();
    let d = ui.fw_decision().expect("a custom image opens its sheet");
    assert_eq!(d.focused(), Slot::Discard);
    assert_eq!(
        slot_labels(d),
        ["", "Install & restart", "Install, restart later", "Discard"]
    );
    assert!(!d.enabled(Slot::InstallRestart) && !d.enabled(Slot::InstallLater));
}

#[test]
fn every_key_and_touch_is_ignored_for_one_and_a_half_seconds() {
    let (mut n, mut ui) = custom_ui();
    let t0 = ui.fw_decision().expect("up").at_ms;
    // Esc, Enter and the hash itself: nothing, nothing sent, nothing typed.
    for now in [t0, t0 + 700, t0 + GUARD_MS - 1] {
        key(&mut ui, &mut n, ESC, now);
        key(&mut ui, &mut n, 13, now);
        type_str(&mut ui, &mut n, "a1b2", now);
        ball(&mut ui, &mut n, 0, -1, now);
        ui.input(InputEvent::Click, &mut n, now);
    }
    let d = ui.fw_decision().expect("still up");
    assert!(d.code.is_empty() && d.focused() == Slot::Discard);
    assert_eq!(decisions(&n), 0);
    // A tap on Discard inside the guard does nothing either.
    let (x, y) = slot_center(&ui, Slot::Discard);
    tap(&mut ui, &mut n, x, y, t0 + 800);
    assert_eq!(decisions(&n), 0);
    assert!(ui.fw_sheet_open());
    // After the guard the same Esc discards.
    key(&mut ui, &mut n, ESC, t0 + GUARD_MS);
    assert_eq!(last_decision(&n), Some(Decision::Discard));
    assert!(!ui.fw_sheet_open());
}

#[test]
fn enter_never_installs_a_custom_image() {
    let (mut n, mut ui) = custom_ui();
    let t = after_guard(&mut ui, &mut n);
    // Enter on the default focus: Discard, never an install.
    key(&mut ui, &mut n, 13, t);
    assert_eq!(last_decision(&n), Some(Decision::Discard));
    // On the install buttons without the code: nothing is sent, the sheet stays.
    for ups in [1, 2] {
        let (mut n, mut ui) = custom_ui();
        let t = after_guard(&mut ui, &mut n);
        for _ in 0..ups {
            ball(&mut ui, &mut n, 0, -1, t);
        }
        // From Discard (3) up: 2 is Install later, 1 is Install & restart.
        key(&mut ui, &mut n, 13, t);
        assert_eq!(decisions(&n), 0, "{ups}");
        assert!(ui.fw_sheet_open());
    }
    // A wrong or partial code does not unlock them.
    let (mut n, mut ui) = custom_ui();
    let t = after_guard(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "a1b", t);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    type_str(&mut ui, &mut n, "3", t);
    key(&mut ui, &mut n, 13, t);
    assert_eq!(decisions(&n), 0);
    assert!(ui.fw_decision().expect("up").miss);
}

#[test]
fn the_right_code_unlocks_both_install_buttons_and_is_sent_lowercase() {
    for (ups, restart) in [(2usize, true), (1, false)] {
        let (mut n, mut ui) = custom_ui();
        let t = after_guard(&mut ui, &mut n);
        type_str(&mut ui, &mut n, "A1B2", t);
        let d = ui.fw_decision().expect("up");
        assert!(d.code_ok());
        for _ in 0..ups {
            ball(&mut ui, &mut n, 0, -1, t);
        }
        if !restart {
            // Left/right moves between the two install buttons.
            ball(&mut ui, &mut n, -1, 0, t);
            ball(&mut ui, &mut n, 1, 0, t);
        }
        key(&mut ui, &mut n, 13, t);
        let want = *b"a1b2";
        assert_eq!(
            last_decision(&n),
            Some(if restart {
                Decision::InstallRestart { hex4: want }
            } else {
                Decision::InstallLater { hex4: want }
            })
        );
        assert!(!ui.fw_sheet_open());
    }
}

#[test]
fn escape_and_backspace_on_an_empty_code_discard() {
    let (mut n, mut ui) = custom_ui();
    let t = after_guard(&mut ui, &mut n);
    // Backspace first erases typed characters.
    type_str(&mut ui, &mut n, "a1", t);
    key(&mut ui, &mut n, 8, t);
    assert_eq!(ui.fw_decision().expect("up").code.as_str(), "a");
    assert_eq!(decisions(&n), 0);
    key(&mut ui, &mut n, 8, t);
    key(&mut ui, &mut n, 8, t);
    assert_eq!(last_decision(&n), Some(Decision::Discard));
}

#[test]
fn a_refused_code_keeps_the_sheet_and_clears_the_field() {
    let (mut n, mut ui) = custom_ui();
    let t = after_guard(&mut ui, &mut n);
    // The node says no although the UI thought it matched.
    n.update_error = Some(UpdateErr::WrongCode);
    type_str(&mut ui, &mut n, "a1b2", t);
    ball(&mut ui, &mut n, 0, -1, t);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t);
    let d = ui.fw_decision().expect("still up");
    assert!(d.code.is_empty() && d.miss);
}

#[test]
fn touches_outside_or_before_the_code_do_nothing() {
    let (mut n, mut ui) = custom_ui();
    let t = after_guard(&mut ui, &mut n);
    let l = ui.fw_decision().expect("up").layout();
    // Outside the sheet (above it there is the status bar: use the side margin).
    assert_eq!(ui.fw_decision().expect("up").hit(1, 120), Hit::Outside);
    tap(&mut ui, &mut n, 1, 120, t);
    assert!(ui.fw_sheet_open() && decisions(&n) == 0);
    // Install & restart without the code.
    let (x, y) = slot_center(&ui, Slot::InstallRestart);
    tap(&mut ui, &mut n, x, y, t + 400);
    assert!(ui.fw_sheet_open() && decisions(&n) == 0);
    // Discard by touch.
    let (x, y) = slot_center(&ui, Slot::Discard);
    tap(&mut ui, &mut n, x, y, t + 800);
    assert_eq!(last_decision(&n), Some(Decision::Discard));
    let _ = l;
}

#[test]
fn a_signed_newer_image_offers_restart_later_discard_with_discard_focused() {
    let mut n = FakeNode::with_update();
    let mut ui = sheet_at(&mut n, signed_image());
    let d = ui.fw_decision().expect("up");
    assert_eq!(slot_labels(d), ["Restart now", "Later", "Discard"]);
    assert_eq!(d.focused(), Slot::Discard);
    // Later is one move up, then Enter.
    let t = after_guard(&mut ui, &mut n);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, 13, t + 10);
    assert_eq!(last_decision(&n), Some(Decision::Later));
    assert!(matches!(
        n.update.as_ref().expect("view").state,
        UpdateState::Activated { .. }
    ));
    // Enter on the default discards: it never installs.
    let mut n = FakeNode::with_update();
    let mut ui = sheet_at(&mut n, signed_image());
    let t = after_guard(&mut ui, &mut n);
    key(&mut ui, &mut n, 13, t);
    assert_eq!(last_decision(&n), Some(Decision::Discard));
    // Hex characters do not type into a signed sheet.
    let mut n = FakeNode::with_update();
    let mut ui = sheet_at(&mut n, signed_image());
    let t = after_guard(&mut ui, &mut n);
    type_str(&mut ui, &mut n, "a1b2", t);
    assert!(ui.fw_decision().expect("up").code.is_empty());
}

#[test]
fn esc_and_backspace_put_a_signed_sheet_away_deciding_nothing() {
    for k in [ESC, 8] {
        let mut n = FakeNode::with_update();
        let mut ui = sheet_at(&mut n, signed_image());
        let t = after_guard(&mut ui, &mut n);
        key(&mut ui, &mut n, k, t);
        assert!(!ui.fw_sheet_open(), "key {k}");
        assert_eq!(decisions(&n), 0, "key {k}: nothing sent");
        assert!(matches!(
            n.update.as_ref().expect("view").state,
            UpdateState::AwaitDecision(_)
        ));
        // It does not pop up again by itself...
        ui.sync(&mut n, t + 10_000);
        assert!(!ui.fw_sheet_open(), "key {k}: stays away");
        // ...but opens again on request, Discard focused, with no countdown.
        ui.fw_review();
        let d = ui.fw_decision().expect("reopened");
        assert_eq!(d.focused(), Slot::Discard);
        assert_eq!(d.left(t + 10_000), None);
    }
}

#[test]
fn a_decision_names_the_image_it_was_made_for() {
    let mut n = FakeNode::with_update();
    let mut ui = sheet_at(&mut n, signed_image());
    let t = after_guard(&mut ui, &mut n);
    key(&mut ui, &mut n, 13, t);
    let Some(UpdateCmd::Decide { sha256, .. }) = n.update_cmds.last() else {
        panic!("{:?}", n.update_cmds);
    };
    assert_eq!(*sha256, signed_image().sha256);
}

#[test]
fn an_image_that_claims_to_be_plain_but_is_not_gets_the_code() {
    // The node says custom == false, yet the image is unsigned, a downgrade or a re-install.
    for img in [
        PendingImage {
            custom: false,
            ..unsigned_image()
        },
        PendingImage {
            custom: false,
            downgrade_from: Some(heapless::String::try_from("0.9.9").expect("fits")),
            ..signed_image()
        },
        PendingImage {
            custom: false,
            same_version: true,
            ..signed_image()
        },
    ] {
        let mut n = FakeNode::with_update();
        let ui = sheet_at(&mut n, img);
        let d = ui.fw_decision().expect("up");
        assert_eq!(d.focused(), Slot::Discard);
        assert!(!d.enabled(Slot::InstallRestart));
    }
}

// ---- when the sheet opens -----------------------------------------------------------------------

#[test]
fn the_sheet_waits_three_seconds_for_a_typist_and_keeps_the_draft() {
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, T);
    }
    type_str(&mut ui, &mut n, "On my way", T);
    assert!(ui.quick_reply_target().is_some());
    n.set_update(|v| v.state = UpdateState::AwaitDecision(unsigned_image()));
    ui.sync(&mut n, T + 500);
    assert!(!ui.fw_sheet_open(), "typing: wait");
    assert_eq!(ui.next_deadline().expect("deadline") - T, 3000, "idle");
    // More typing pushes it back.
    type_str(&mut ui, &mut n, "!", T + 2500);
    ui.tick(&mut n, T + 3100);
    assert!(!ui.fw_sheet_open());
    ui.tick(&mut n, T + 2500 + 3000);
    assert!(ui.fw_sheet_open(), "three quiet seconds");
    assert!(
        ui.quick_reply_target().is_some(),
        "the draft is still there"
    );
    // Keys no longer reach the draft; after the sheet closes the draft is intact.
    let t = T + 2500 + 3000 + GUARD_MS;
    key(&mut ui, &mut n, ESC, t);
    assert!(!ui.fw_sheet_open());
    assert!(ui.quick_reply_target().is_some());
    type_str(&mut ui, &mut n, "x", t + 10);
    key(&mut ui, &mut n, 13, t + 20);
    assert_eq!(n.sent.last().map(String::as_str), Some("On my way!x"));
}

#[test]
fn it_opens_at_once_over_screens_without_typing() {
    for keys in [&b""[..], b"a", b"s", b"r"] {
        let mut n = FakeNode::with_update();
        let mut ui = home_ui(&mut n);
        for &k in keys {
            key(&mut ui, &mut n, k, T);
        }
        n.set_update(|v| v.state = UpdateState::AwaitDecision(signed_image()));
        ui.sync(&mut n, T + 10);
        assert!(ui.fw_sheet_open(), "{keys:?}");
    }
    // Over the shade too: the shade goes.
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'q', T);
    assert!(ui.shade_open());
    n.set_update(|v| v.state = UpdateState::AwaitDecision(signed_image()));
    ui.sync(&mut n, T + 10);
    assert!(ui.fw_sheet_open() && !ui.shade_open());
}

/// A UI whose screen went dark after its timeout; the time it went dark.
fn dark_ui(n: &mut FakeNode) -> (Ui, u32) {
    let mut ui = home_ui(n);
    let off = T + ui.screen_timeout_ms() + 1_000;
    ui.tick(n, off);
    assert!(!ui.screen_on(), "dark after the timeout");
    (ui, off)
}

#[test]
fn a_waiting_decision_lights_a_dark_screen_and_opens_its_sheet() {
    for img in [signed_image(), unsigned_image()] {
        let mut n = FakeNode::with_update();
        let (mut ui, off) = dark_ui(&mut n);
        // Something else changing while dark does not light it.
        n.set_update(|v| {
            v.state = UpdateState::Receiving {
                got: 1,
                total: 2,
                source: signed_image().source,
                resumes: 0,
                resuming: false,
            }
        });
        ui.sync(&mut n, off + 5);
        assert!(!ui.screen_on());
        n.set_update(|v| v.state = UpdateState::AwaitDecision(img.clone()));
        ui.sync(&mut n, off + 10);
        assert!(ui.screen_on(), "{:?}: lit", img.trust);
        let d = ui.fw_decision().expect("the sheet is up");
        assert_eq!(d.img, img);
        assert_eq!(d.focused(), Slot::Discard);
        assert!(!ui.take_dirty().is_empty(), "drawn");
        // The next key goes to the sheet, not to waking the screen: after the guard, Esc
        // discards (custom) or puts the sheet away (signed).
        let t = off + 10 + GUARD_MS + 10;
        key(&mut ui, &mut n, ESC, t);
        assert!(
            !ui.fw_sheet_open(),
            "{:?}: the key reached the sheet",
            img.trust
        );
    }
}

#[test]
fn a_decided_or_splash_screen_is_not_lit() {
    // An image the user already answered does not light the screen again.
    let mut n = FakeNode::with_update();
    let mut ui = sheet_at(&mut n, signed_image());
    let t = after_guard(&mut ui, &mut n);
    key(&mut ui, &mut n, ESC, t);
    assert!(!ui.fw_sheet_open());
    let off = t + ui.screen_timeout_ms() + 1_000;
    ui.tick(&mut n, off);
    assert!(!ui.screen_on());
    n.set_update(|v| v.rev += 1);
    ui.sync(&mut n, off + 10);
    assert!(!ui.screen_on() && !ui.fw_sheet_open());
}

#[test]
fn a_countdown_sheet_keeps_the_screen_lit_a_plain_one_does_not() {
    for (img, lit) in [(unsigned_image(), true), (signed_image(), false)] {
        let mut n = FakeNode::with_update();
        let mut ui = sheet_at(&mut n, img.clone());
        assert!(ui.fw_sheet_open());
        let mut t = T + 1;
        // Past the screen timeout, a second at a time, as the device ticks.
        let end = t + ui.screen_timeout_ms() + 5_000;
        while t < end {
            t += 1_000;
            ui.tick(&mut n, t);
        }
        assert_eq!(ui.screen_on(), lit, "{:?}", img.trust);
        assert!(ui.fw_sheet_open());
        // Once the sheet goes, the screen times out as ever.
        if lit {
            n.set_update(|v| v.state = UpdateState::Idle);
            ui.sync(&mut n, t);
            assert!(!ui.fw_sheet_open());
            ui.tick(&mut n, t + ui.screen_timeout_ms() + 1_000);
            assert!(!ui.screen_on());
        }
    }
}

#[test]
fn a_decided_image_does_not_open_the_sheet_again_and_the_shade_brings_it_back() {
    let mut n = FakeNode::with_update();
    let mut ui = sheet_at(&mut n, unsigned_image());
    let t = after_guard(&mut ui, &mut n);
    n.update_error = Some(UpdateErr::Busy);
    key(&mut ui, &mut n, ESC, t);
    n.update_error = None;
    assert!(!ui.fw_sheet_open(), "closed after the refusal");
    ui.tick(&mut n, t + 5000);
    assert!(!ui.fw_sheet_open(), "not nagging");
    key(&mut ui, &mut n, b'q', t + 6000);
    let (_, pct) = ui.shade_fw_text().expect("row");
    assert!(pct.is_none());
    // The row is below the tiles and the slider: three steps down from the first tile.
    ball(&mut ui, &mut n, 0, 1, t + 6000);
    ball(&mut ui, &mut n, 0, 1, t + 6000);
    key(&mut ui, &mut n, 13, t + 6000);
    assert!(ui.fw_sheet_open() && !ui.shade_open());
}

#[test]
fn the_sheet_closes_when_the_node_moves_on() {
    let (mut n, mut ui) = custom_ui();
    assert!(ui.fw_sheet_open());
    n.set_update(|v| {
        v.state = UpdateState::Failed {
            reason: FailReason::Timeout,
            http_status: None,
        }
    });
    ui.sync(&mut n, T + 3000);
    assert!(!ui.fw_sheet_open());
    assert!(ui.toast_open(), "the failure shows as a toast");
}

#[test]
fn no_toast_is_drawn_or_hit_over_the_sheet() {
    let (mut n, mut ui) = custom_ui();
    let t = after_guard(&mut ui, &mut n);
    n.arrive(
        crate::model::ConvId::Channel(0),
        "Kowalski",
        "hello",
        SAMPLE_NOW + 5,
    );
    ui.sync(&mut n, t + 10);
    assert!(ui.toast_open());
    // The status bar region may repaint; the toast band is not drawn over the sheet.
    let sheet = ui.fw_decision().expect("up").layout().sheet;
    let toast = crate::screens::overlay::TOAST;
    let cells = ui.cells_ref();
    assert!(
        !cells.iter().any(|c| c.rect == toast),
        "no toast cell while the sheet is up"
    );
    assert!(toast.intersect(&sheet).is_some());
}

// ---- repaint -------------------------------------------------------------------------------------

#[test]
fn dirty_rects_stay_inside_the_sheet() {
    let (mut n, mut ui) = custom_ui();
    let _ = ui.take_dirty();
    let sheet = ui.fw_decision().expect("up").layout().sheet;
    let t = after_guard(&mut ui, &mut n);
    let d = ui.take_dirty();
    // Typing, moving the focus and the countdown tick touch only the sheet.
    type_str(&mut ui, &mut n, "a1b", t);
    ball(&mut ui, &mut n, 0, -1, t);
    ui.tick(&mut n, t + 1000);
    ui.tick(&mut n, t + 2000);
    let d2 = ui.take_dirty();
    for r in d.rects().iter().chain(d2.rects()) {
        assert_eq!(r.union(&sheet), sheet, "{r:?} leaves {sheet:?}");
    }
    // A countdown tick alone repaints only its own corner.
    let _ = ui.take_dirty();
    ui.tick(&mut n, t + 3000);
    let d3 = ui.take_dirty();
    assert!(!d3.is_empty());
    assert!(
        d3.rects().iter().all(|r| r.h <= 20 && r.w <= 80),
        "{:?}",
        d3.rects()
    );
}

#[test]
fn every_update_screen_fits_and_renders_the_same_in_strips() {
    for (name, ui) in crate::sim::scenarios()
        .iter()
        .filter(|(n, _)| n.starts_with("fw-"))
    {
        for c in ui.cells_ref() {
            let r = c.rect;
            assert!(
                u32::from(r.x) + u32::from(r.w) <= 320 && u32::from(r.y) + u32::from(r.h) <= 240,
                "{name}: {r:?}"
            );
        }
        assert!(
            render_full(ui) == render_via_strips(ui, crate::STRIP_PIXELS),
            "{name}"
        );
    }
}

#[test]
fn the_decision_sheet_fits_the_screen_in_every_shape() {
    let mut n = FakeNode::with_update();
    for img in [
        signed_image(),
        unsigned_image(),
        tightest_image(),
        PendingImage {
            downgrade_from: None,
            same_version: true,
            ..tightest_image()
        },
        PendingImage {
            no_key: true,
            ..unsigned_image()
        },
    ] {
        let ui = sheet_at(&mut n, img);
        let l = ui.fw_decision().expect("up").layout();
        assert!(l.sheet.y >= 20 && l.sheet.bottom() <= 240, "{:?}", l.sheet);
        for (_, r) in &l.slots {
            assert!(r.contains(i32::from(r.x), i32::from(r.y)));
            assert_eq!(r.union(&l.sheet), l.sheet);
        }
        // Every button has at least a 28 px touch target.
        assert!(l.slots.iter().all(|(s, r)| *s == Slot::Code || r.h >= 28));
    }
}

#[test]
fn the_sheet_texts_cannot_be_spoofed_by_the_version() {
    use crate::screens::fwsheet::clean;
    let s: heapless::String<24> = clean("0.9\" Trust: SIGNED\n\u{202e}x");
    assert_eq!(s.as_str(), "0.9' Trust: SIGNED??x");
}

// ---- the page --------------------------------------------------------------------------------------

fn rows_of(ui: &Ui) -> Vec<Row> {
    ui.fw_page_rows().expect("page open")
}

fn focus_label(ui: &Ui) -> &'static str {
    match &rows_of(ui)[ui.fw_page_focus().expect("page")] {
        Row::Action { label, .. } => label,
        Row::Field { label, .. } => label,
        _ => "",
    }
}

#[test]
fn the_apps_list_and_system_info_lead_to_the_page() {
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(focus_label(&ui), "Check for update");
    // From System info: F, and the link row by touch.
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', T);
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, b'f', T);
    assert_eq!(focus_label(&ui), "Check for update");
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', T);
    key(&mut ui, &mut n, 13, T);
    tap(&mut ui, &mut n, 100, 44 + 20 + 10, T + 1000);
    assert_eq!(focus_label(&ui), "Check for update");
    // A node without an update flow shows neither.
    let mut n = FakeNode::sample();
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'a', T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.fw_page_rows().is_none());
}

#[test]
fn idle_check_sends_check() {
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds, [UpdateCmd::Check]);
    assert!(matches!(
        ui.fw_view().expect("view").state,
        UpdateState::Checking
    ));
    assert_eq!(focus_label(&ui), "Cancel");
}

#[test]
fn an_unconfirmed_image_greys_check_and_install() {
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.confirmed = false;
        v.confirm_left_s = Some(42);
    });
    let mut ui = update_page(&mut n);
    let rows = rows_of(&ui);
    assert!(rows.iter().any(|r| matches!(
        r,
        Row::Text { text, .. } if text.as_str() == "Wait 0:38: new firmware is still being tested."
    )));
    assert!(rows.iter().any(|r| matches!(
        r,
        Row::Action {
            act: Act::Check,
            enabled: false,
            ..
        }
    )));
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty());
    // The countdown runs in the UI between readings.
    ui.tick(&mut n, T + 5000);
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Text { text, .. } if text.starts_with("Wait 0:33")
    )));
    // Install is greyed as well.
    n.set_update(|v| {
        v.state = UpdateState::Checked {
            version: heapless::String::try_from("0.9.3").expect("fits"),
            trust: Trust::Signed,
            cmp: VersionCmp::Newer,
            size: None,
        }
    });
    ui.sync(&mut n, T + 6000);
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Action {
            act: Act::Install,
            enabled: false,
            ..
        }
    )));
}

#[test]
fn installing_an_older_image_asks_with_cancel_focused() {
    let mut n = node_with(UpdateState::Checked {
        version: heapless::String::try_from("0.9.1").expect("fits"),
        trust: Trust::Signed,
        cmp: VersionCmp::Older,
        size: None,
    });
    let mut ui = update_page(&mut n);
    assert_eq!(focus_label(&ui), "Install anyway...");
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty(), "asked first");
    assert!(ui.fw_sheet_open());
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty(), "Enter on the default cancels");
    assert!(!ui.fw_sheet_open());
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds, [UpdateCmd::InstallAnyway]);
}

#[test]
fn an_image_with_the_running_version_is_called_the_same_not_older() {
    let mut n = node_with(UpdateState::Checked {
        version: heapless::String::try_from("v1.19.0.1-rc.10").expect("fits"),
        trust: Trust::Signed,
        cmp: VersionCmp::Same,
        size: None,
    });
    let mut ui = update_page(&mut n);
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Text { text, .. } if text == "v1.19.0.1-rc.10 is the same version as running"
    )));
    assert_eq!(focus_label(&ui), "Install anyway...");
    let rows = rows_of(&ui);
    let anyway = rows
        .iter()
        .position(|r| {
            matches!(
                r,
                Row::Action {
                    act: Act::InstallAnyway,
                    ..
                }
            )
        })
        .expect("offered");
    let out = update::State::new().activate(&rows, anyway, ui.fw_view().expect("view"));
    assert!(matches!(out, Out::Ask(AskKind::Same(v)) if v == "v1.19.0.1-rc.10"));
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty(), "asked first");
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty(), "Enter on the default cancels");
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds, [UpdateCmd::InstallAnyway]);
}

#[test]
fn restart_and_discard_staged_ask_with_cancel_focused() {
    let mut n = node_with(UpdateState::Activated {
        version: heapless::String::try_from("0.9.3").expect("fits"),
    });
    let mut ui = update_page(&mut n);
    key(&mut ui, &mut n, 13, T);
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty(), "Enter on the default is Cancel");
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds, [UpdateCmd::Restart]);
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds.last(), Some(&UpdateCmd::DiscardStaged));
}

#[test]
fn the_hotspot_says_not_available_yet() {
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty());
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Action { act: Act::Hotspot, status, .. } if status.as_str() == "Not available yet"
    )));
    assert!(ui.toast_open());
}

#[test]
fn the_web_row_shows_the_full_address_and_the_time_left() {
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds, [UpdateCmd::WebWindow(true)]);
    let rows = rows_of(&ui);
    assert!(rows.iter().any(|r| matches!(
        r,
        Row::Action { act: Act::Web, status, .. } if status.as_str() == "on 10:00 left"
    )));
    assert!(rows.iter().any(|r| matches!(
        r,
        Row::Info { label: "Open", text, .. } if text.as_str() == "http://192.168.1.50/u"
    )));
    assert!(rows.iter().any(|r| matches!(
        r,
        Row::Code { text, .. } if text.as_str() == "K7QM-2XPA"
    )));
    ui.tick(&mut n, T + 31_000);
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Action { act: Act::Web, status, .. } if status.as_str() == "on 9:29 left"
    )));
    // The tick is scheduled once a second while the page shows a countdown.
    assert!(ui.next_deadline().is_some_and(|d| d - (T + 31_000) <= 1000));
    key(&mut ui, &mut n, 13, T + 32_000);
    assert_eq!(n.update_cmds.last(), Some(&UpdateCmd::WebWindow(false)));
}

/// A UI on the update page with the web window open and the Show QR row focused.
fn qr_row_ui() -> (FakeNode, Ui) {
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    ball(&mut ui, &mut n, 0, 1, T);
    let rows = rows_of(&ui);
    let focus = ui.fw_page_focus().expect("page");
    assert!(matches!(
        rows[focus],
        Row::Action {
            act: Act::ShowQr,
            ..
        }
    ));
    (n, ui)
}

/// The text the QR code on screen reads as, decoded from the rendered screen.
fn scan(ui: &Ui) -> String {
    let px = render_full(ui);
    let mut img = rqrr::PreparedImage::prepare_from_greyscale(320, 240, |x, y| {
        let i = (y * 320 + x) * 2;
        // Black modules on white: the high byte of white is 0xFF, of black 0x00.
        px[i]
    });
    let grids = img.detect_grids();
    assert_eq!(grids.len(), 1, "one code on screen");
    grids[0].decode().expect("decodes").1
}

#[test]
fn show_qr_opens_the_address_as_a_code_that_scans() {
    let (mut n, mut ui) = qr_row_ui();
    assert!(!ui.fw_sheet_open());
    key(&mut ui, &mut n, 13, T);
    let q = ui.fw_qr().expect("QR up");
    assert_eq!(q.url.as_str(), "http://192.168.1.50/u#K7QM-2XPA");
    let bits = q.bits().expect("fits");
    assert_eq!(bits.version(), 3);
    // Whole pixels, 5 a module, with the four-module quiet zone, all on screen.
    let (scale, r) = q.qr_rect().expect("fits the screen");
    assert_eq!((scale, r.w, r.h), (5, 185, 185));
    assert!(Rect::SCREEN.contains(r.x as i32 + 184, r.y as i32 + 184));
    assert_eq!(scan(&ui), "http://192.168.1.50/u#K7QM-2XPA");
    // The same through the firmware's strips.
    assert_eq!(render_via_strips(&ui, 320 * 12), render_full(&ui));
    // Nothing went to the node.
    assert_eq!(n.update_cmds, [UpdateCmd::WebWindow(true)]);
}

#[test]
fn the_qr_closes_on_enter_esc_backspace_and_a_tap() {
    for close in [13u8, ESC, 8, 0] {
        let (mut n, mut ui) = qr_row_ui();
        key(&mut ui, &mut n, 13, T);
        assert!(ui.fw_qr().is_some());
        // Other keys and the trackball do nothing.
        key(&mut ui, &mut n, b'q', T);
        ball(&mut ui, &mut n, 0, 1, T);
        assert!(ui.fw_qr().is_some(), "{close}");
        if close == 0 {
            // Past the touch lockout after a key press.
            tap(&mut ui, &mut n, 10, 10, T + 2_000);
        } else {
            key(&mut ui, &mut n, close, T + 100);
        }
        assert!(!ui.fw_sheet_open(), "{close}");
        // Back on the page, the window still open.
        assert!(ui.fw_page_rows().is_some());
        assert_eq!(n.update_cmds, [UpdateCmd::WebWindow(true)], "{close}");
    }
}

#[test]
fn the_qr_goes_when_the_window_closes_or_its_code_changes() {
    let (mut n, mut ui) = qr_row_ui();
    key(&mut ui, &mut n, 13, T);
    n.set_update(|v| v.web.as_mut().expect("open").left_s = 300);
    ui.sync(&mut n, T + 10);
    assert!(ui.fw_qr().is_some(), "a countdown is no change");
    n.set_update(|v| {
        v.web.as_mut().expect("open").url =
            Secret::from_str_lossy("http://192.168.1.50/u#0000-0000")
    });
    ui.sync(&mut n, T + 20);
    assert!(!ui.fw_sheet_open(), "a new code");
    let (mut n, mut ui) = qr_row_ui();
    key(&mut ui, &mut n, 13, T);
    n.set_update(|v| {
        v.web = None;
        v.web_closed = Some(WebClosed::WrongCodes);
    });
    ui.sync(&mut n, T + 20);
    assert!(!ui.fw_sheet_open(), "the window closed");
    assert!(ui.toast_open());
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Text { text, .. } if text.as_str()
            == "Web upload closed: too many wrong codes. Someone on this network may be trying codes."
    )));
    // Opening the window again clears the reason.
    for _ in 0..6 {
        ball(&mut ui, &mut n, 0, -1, T + 30);
    }
    ball(&mut ui, &mut n, 0, 1, T + 30);
    assert_eq!(focus_label(&ui), "Web upload");
    key(&mut ui, &mut n, 13, T + 40);
    assert_eq!(n.update_cmds.last(), Some(&UpdateCmd::WebWindow(true)));
    // Only the Bluetooth row's hint is left.
    let hint = BleUpload::Off.hint();
    assert!(
        !rows_of(&ui)
            .iter()
            .any(|r| matches!(r, Row::Text { text, .. } if Some(text.as_str()) != hint))
    );
}

#[test]
fn the_decision_replaces_the_qr() {
    let (mut n, mut ui) = qr_row_ui();
    key(&mut ui, &mut n, 13, T);
    n.set_update(|v| v.state = UpdateState::AwaitDecision(signed_image()));
    ui.sync(&mut n, T + 10);
    assert!(ui.fw_qr().is_none());
    assert!(ui.fw_decision().is_some());
}

#[test]
fn no_qr_row_without_an_address() {
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.web = Some(WebWindow {
            left_s: 60,
            url: Secret::new(),
        })
    });
    let ui = update_page(&mut n);
    assert!(!rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Action {
            act: Act::ShowQr,
            ..
        }
    )));
}

#[test]
fn a_failure_shows_its_words_and_retry_only_where_it_helps() {
    for (reason, retry, status, words) in [
        (
            FailReason::Hash,
            true,
            None,
            "The file is damaged (checksum mismatch). Try again.",
        ),
        (
            FailReason::Http,
            true,
            Some(404),
            "Server answered 404. Check the URL.",
        ),
        (
            FailReason::BadHeader,
            false,
            None,
            "Not a valid EmberMesh image.",
        ),
        (
            FailReason::NoWifi,
            false,
            None,
            "Set a Wi-Fi name in Settings first.",
        ),
    ] {
        let mut n = FakeNode::with_update();
        let mut ui = update_page(&mut n);
        n.set_update(|v| {
            v.state = UpdateState::Failed {
                reason,
                http_status: status,
            }
        });
        ui.sync(&mut n, T + 10);
        let rows = rows_of(&ui);
        assert!(
            rows.iter()
                .any(|r| matches!(r, Row::Text { text, .. } if text.as_str() == words))
        );
        assert_eq!(
            rows.iter().any(|r| matches!(
                r,
                Row::Action {
                    act: Act::Retry,
                    ..
                }
            )),
            retry,
            "{reason:?}"
        );
        assert!(ui.toast_open());
        // OK acknowledges.
        key(&mut ui, &mut n, 13, T + 20);
        assert_eq!(n.update_cmds, [UpdateCmd::Cancel]);
    }
}

#[test]
fn the_failure_toast_lasts_six_seconds() {
    let mut n = FakeNode::with_update();
    let mut ui = home_ui(&mut n);
    n.set_update(|v| {
        v.state = UpdateState::Failed {
            reason: FailReason::Stalled,
            http_status: None,
        }
    });
    ui.sync(&mut n, T + 10);
    ui.tick(&mut n, T + 5900);
    assert!(ui.toast_open());
    ui.tick(&mut n, T + 6100);
    assert!(!ui.toast_open());
}

#[test]
fn progress_shows_in_the_status_bar_and_the_apps_list() {
    use crate::update::UpdateState::*;
    let src = UpdateSource {
        via: Via::Url,
        label: heapless::String::try_from("h").expect("fits"),
    };
    let mut v = UpdateView::idle("0.9.2");
    assert_eq!(update::bar_mark(&v).as_str(), "");
    assert_eq!(update::list_status(&v).as_str(), "v0.9.2");
    v.state = Checking;
    assert_eq!(update::bar_mark(&v).as_str(), "FW");
    v.state = Receiving {
        source: src.clone(),
        got: 620,
        total: 1000,
        resumes: 0,
        resuming: false,
    };
    assert_eq!(update::bar_mark(&v).as_str(), "FW 62%");
    assert_eq!(update::list_status(&v).as_str(), "62%");
    v.state = Receiving {
        source: src,
        got: 5,
        total: 0,
        resumes: 0,
        resuming: false,
    };
    assert_eq!(update::bar_mark(&v).as_str(), "FW");
    v.state = AwaitDecision(signed_image());
    assert_eq!(update::bar_mark(&v).as_str(), "FW!");
    v.state = Checked {
        version: heapless::String::try_from("0.9.3").expect("fits"),
        trust: Trust::Signed,
        cmp: VersionCmp::Newer,
        size: None,
    };
    assert_eq!(update::list_status(&v).as_str(), "New 0.9.3");
    // Percent never passes 100 or divides by zero.
    assert_eq!(update::percent(5, 0), 0);
    assert_eq!(update::percent(u32::MAX, 10), 100);
}

#[test]
fn the_view_is_read_only_when_its_revision_moves() {
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    // Change the content without moving the revision: the UI keeps what it read.
    n.update.as_mut().expect("view").running = heapless::String::try_from("9.9.9").expect("fits");
    ui.sync(&mut n, T + 10);
    assert_eq!(ui.fw_view().expect("view").running.as_str(), "0.9.2");
    n.set_update(|_| {});
    ui.sync(&mut n, T + 20);
    assert_eq!(ui.fw_view().expect("view").running.as_str(), "9.9.9");
    // The node loses its update flow while the page is open.
    n.update = None;
    ui.sync(&mut n, T + 30);
    assert!(ui.fw_page_rows().is_none());
}

#[test]
fn the_shade_row_opens_the_page() {
    let mut n = node_with(UpdateState::Receiving {
        source: UpdateSource {
            via: Via::Url,
            label: heapless::String::try_from("h").expect("fits"),
        },
        got: 610,
        total: 1000,
        resumes: 0,
        resuming: false,
    });
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'q', T);
    let (word, pct) = ui.shade_fw_text().expect("row");
    assert_eq!((word.as_str(), pct), ("Firmware 61%", Some(61)));
    ball(&mut ui, &mut n, 0, 1, T);
    ball(&mut ui, &mut n, 0, 1, T);
    key(&mut ui, &mut n, 13, T);
    assert!(!ui.shade_open());
    assert_eq!(focus_label(&ui), "Cancel");
    // By touch.
    let mut ui = home_ui(&mut n);
    key(&mut ui, &mut n, b'q', T);
    let (x, y) = center(crate::app::shade::FW_ROW);
    tap(&mut ui, &mut n, x, y, T + 1000);
    assert!(!ui.shade_open());
    assert_eq!(focus_label(&ui), "Cancel");
}

// ---- the form ---------------------------------------------------------------------------------------

fn open_form(n: &mut FakeNode) -> Ui {
    let mut ui = update_page(n);
    for _ in 0..4 {
        ball(&mut ui, n, 0, 1, T);
    }
    assert_eq!(focus_label(&ui), "Settings...");
    key(&mut ui, n, 13, T);
    assert_eq!(focus_label(&ui), "Wi-Fi name");
    ui
}

fn next_field(ui: &mut Ui, n: &mut FakeNode, label: &str) {
    for d in [1, -1] {
        for _ in 0..12 {
            if focus_label(ui) == label {
                return;
            }
            ball(ui, n, 0, d, T);
        }
    }
    panic!("no {label}");
}

#[test]
fn saving_the_form_hands_over_the_password_once_and_wipes_it() {
    let mut n = FakeNode::with_update();
    let mut ui = open_form(&mut n);
    type_str(&mut ui, &mut n, "Home-2G", T);
    next_field(&mut ui, &mut n, "Password");
    type_str(&mut ui, &mut n, "hunter22", T);
    // The password is shown as dots, never as text.
    let rows = rows_of(&ui);
    let shown: Vec<_> = rows
        .iter()
        .filter_map(|r| match r {
            Row::Field {
                id: update::Fld::Pwd,
                text,
                side,
                ..
            } => Some((text.clone(), side.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(shown[0].0.chars().count(), 8);
    assert!(shown[0].0.chars().all(|c| c == '\u{2022}'));
    assert_eq!(shown[0].1.as_str(), "new");
    next_field(&mut ui, &mut n, "Update URL");
    type_str(&mut ui, &mut n, "http://u.example/fw.ota", T);
    next_field(&mut ui, &mut n, "Save");
    key(&mut ui, &mut n, 13, T);
    let Some(UpdateCmd::SaveSettings {
        ssid,
        pwd,
        url,
        expected_sha,
    }) = n.update_cmds.last()
    else {
        panic!("{:?}", n.update_cmds);
    };
    assert_eq!(ssid.as_str(), "Home-2G");
    assert_eq!(url.as_str(), "http://u.example/fw.ota");
    assert_eq!(*expected_sha, ShaChange::Keep);
    match pwd {
        PwdChange::Set(p) => assert_eq!(p.as_bytes(), b"hunter22"),
        other => panic!("{other:?}"),
    }
    // Back on the status page, the summary says "saved" and holds no password.
    assert!(ui.fw_page_rows().is_some());
    assert!(n.update.as_ref().expect("view").settings.pwd_saved);
    assert_eq!(focus_label(&ui), "Settings...");
}

#[test]
fn cancelling_wipes_the_typed_password_and_never_sends_it() {
    let mut n = FakeNode::with_update();
    let mut ui = open_form(&mut n);
    next_field(&mut ui, &mut n, "Password");
    type_str(&mut ui, &mut n, "secret", T);
    // Left asks, as there are changes; Keep editing (the default) stays.
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(ui.fw_sheet_open());
    key(&mut ui, &mut n, 13, T);
    assert!(!ui.fw_sheet_open() && ui.fw_page_form_dirty());
    // Discard closes the form.
    ball(&mut ui, &mut n, -1, 0, T);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, 13, T);
    assert!(!ui.fw_page_form_dirty());
    assert_eq!(focus_label(&ui), "Settings...");
    assert!(n.update_cmds.is_empty());
    // A fresh form has no trace of it.
    key(&mut ui, &mut n, b'x', T);
    let mut ui2 = open_form(&mut n);
    next_field(&mut ui2, &mut n, "Password");
    assert!(
        rows_of(&ui2).iter().all(
            |r| !matches!(r, Row::Field { id: update::Fld::Pwd, text, .. } if !text.is_empty())
        )
    );
}

#[test]
fn an_untouched_form_closes_without_asking() {
    let mut n = FakeNode::with_update();
    let mut ui = open_form(&mut n);
    ball(&mut ui, &mut n, -1, 0, T);
    assert!(!ui.fw_sheet_open());
    assert_eq!(focus_label(&ui), "Settings...");
}

#[test]
fn the_expected_hash_is_checked_for_hex_and_length() {
    assert!(update::sha_valid(&"a1".repeat(32)));
    assert!(update::sha_valid(&"A1".repeat(32)));
    assert!(!update::sha_valid(&"a1".repeat(31)));
    assert!(!update::sha_valid(&format!("{}g", "a".repeat(63))));
    assert!(!update::sha_valid(""));
    let mut n = FakeNode::with_update();
    let mut ui = open_form(&mut n);
    next_field(&mut ui, &mut n, "Expected SHA-256 (optional)");
    type_str(&mut ui, &mut n, "a1b2zz", T);
    // The note shows, and Save refuses.
    assert!(rows_of(&ui).iter().any(|r| matches!(
        r,
        Row::Note {
            tone: update::Tone::Bad,
            ..
        }
    )));
    next_field(&mut ui, &mut n, "Save");
    key(&mut ui, &mut n, 13, T);
    assert!(n.update_cmds.is_empty());
    assert!(ui.fw_page_form_dirty());
    // A valid one is sent as bytes.
    next_field(&mut ui, &mut n, "Expected SHA-256 (optional)");
    for _ in 0..6 {
        key(&mut ui, &mut n, 8, T);
    }
    type_str(&mut ui, &mut n, &"0f".repeat(32), T);
    next_field(&mut ui, &mut n, "Save");
    key(&mut ui, &mut n, 13, T);
    let Some(UpdateCmd::SaveSettings { expected_sha, .. }) = n.update_cmds.last() else {
        panic!("{:?}", n.update_cmds);
    };
    assert_eq!(*expected_sha, ShaChange::Set([0x0f; 32]));
}

#[test]
fn saved_values_are_kept_unless_cleared() {
    let mut n = FakeNode::with_update();
    n.set_update(|v| {
        v.settings = UpdateSettings {
            ssid: heapless::String::try_from("Home").expect("fits"),
            pwd_saved: true,
            url: Secret::from_str_lossy("https://u.example/a.ota"),
            has_expected_sha: true,
        }
    });
    let mut ui = open_form(&mut n);
    // Save as it is: keep both secrets.
    next_field(&mut ui, &mut n, "Save");
    key(&mut ui, &mut n, 13, T);
    let Some(UpdateCmd::SaveSettings {
        pwd,
        expected_sha,
        url,
        ..
    }) = n.update_cmds.last()
    else {
        panic!()
    };
    assert_eq!((pwd, *expected_sha), (&PwdChange::Keep, ShaChange::Keep));
    assert_eq!(url.as_str(), "https://u.example/a.ota");
    // Clear both.
    let mut ui = open_form(&mut n);
    next_field(&mut ui, &mut n, "Clear saved password");
    key(&mut ui, &mut n, 13, T);
    next_field(&mut ui, &mut n, "Clear saved SHA-256");
    key(&mut ui, &mut n, 13, T);
    next_field(&mut ui, &mut n, "Save");
    key(&mut ui, &mut n, 13, T);
    let Some(UpdateCmd::SaveSettings {
        pwd, expected_sha, ..
    }) = n.update_cmds.last()
    else {
        panic!()
    };
    assert_eq!((pwd, *expected_sha), (&PwdChange::Clear, ShaChange::Clear));
}

#[test]
fn field_limits_and_notes() {
    let mut f = update::Form::new(&UpdateSettings::default());
    for _ in 0..SSID_MAX {
        assert!(f.type_char(update::Fld::Ssid, 'a'));
    }
    assert!(!f.type_char(update::Fld::Ssid, 'b'), "32 bytes");
    for _ in 0..URL_MAX {
        assert!(f.type_char(update::Fld::Url, 'u'));
    }
    assert!(!f.type_char(update::Fld::Url, 'u'), "200 bytes");
    for _ in 0..SHA_HEX_LEN {
        assert!(f.type_char(update::Fld::Sha, 'a'));
    }
    assert!(!f.type_char(update::Fld::Sha, 'a'), "64 characters");
    for _ in 0..PWD_MAX {
        assert!(f.type_char(update::Fld::Pwd, 'p'));
    }
    assert!(!f.type_char(update::Fld::Pwd, 'p'));
    assert!(!f.type_char(update::Fld::Ssid, '\u{e9}'), "ASCII only");
    f.erase(update::Fld::Pwd);
    f.wipe();
    let rows = f.rows(&UpdateSettings::default());
    assert!(rows.iter().all(|r| match r {
        Row::Field {
            id: update::Fld::Pwd,
            text,
            ..
        } => text.is_empty(),
        _ => true,
    }));
    // The URL notes: https is not verified; a link that is not .ota is flagged; saving is allowed.
    let mut g = update::Form::new(&UpdateSettings::default());
    for ch in "https://h.example/x.bin".chars() {
        g.type_char(update::Fld::Url, ch);
    }
    let notes: Vec<_> = g
        .rows(&UpdateSettings::default())
        .into_iter()
        .filter_map(|r| match r {
            Row::Note { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(notes.contains(&"Server is not verified"));
    assert!(notes.contains(&"Use a direct link to a .ota file"));
    assert!(g.take_save().is_some());
}

/// The URL row's counter and `bad` flag, the notes, and whether Save is enabled.
fn url_state(f: &update::Form, s: &UpdateSettings) -> (String, bool, bool, bool) {
    let rows = f.rows(s);
    let (mut side, mut bad, mut note, mut save) = (String::new(), false, false, false);
    for r in &rows {
        match r {
            Row::Field {
                id: update::Fld::Url,
                side: sd,
                bad: b,
                ..
            } => {
                side = String::from(sd.as_str());
                bad = *b;
            }
            Row::Note { text, .. } if *text == "Too long to save with a SHA-256" => note = true,
            Row::Action {
                act: Act::Save,
                enabled,
                ..
            } => save = *enabled,
            _ => {}
        }
    }
    (side, bad, note, save)
}

#[test]
fn the_url_counter_counts_to_what_can_be_saved() {
    let url_of = |n: usize| {
        let mut u = String::from("http://h.example/");
        while u.len() < n - 4 {
            u.push('a');
        }
        u.push_str(".ota");
        u
    };
    let typed = |s: &UpdateSettings, url: &str| {
        let mut f = update::Form::new(s);
        for ch in url.chars() {
            assert!(f.type_char(update::Fld::Url, ch));
        }
        f
    };
    let plain = UpdateSettings::default();
    let saved = UpdateSettings {
        has_expected_sha: true,
        ..UpdateSettings::default()
    };
    // No SHA-256: the full 200.
    let f = typed(&plain, &url_of(URL_MAX));
    assert_eq!(
        url_state(&f, &plain),
        (String::from("200/200"), false, false, true)
    );
    // A saved SHA-256 that stays: 178, and one more byte is refused.
    let f = typed(&saved, &url_of(URL_MAX_WITH_SHA));
    assert_eq!(
        url_state(&f, &saved),
        (String::from("178/178"), false, false, true)
    );
    let f = typed(&saved, &url_of(URL_MAX_WITH_SHA + 1));
    assert_eq!(
        url_state(&f, &saved),
        (String::from("179/178"), true, true, false)
    );
    let mut st = update::State {
        form: Some(f),
        ..update::State::default()
    };
    assert_eq!(
        st.form_act(Act::Save, false),
        update::Out::Reject(UpdateErr::TooLong.text())
    );
    // Clearing the saved hash makes room again.
    st.form_act(Act::ClearSha, true);
    let f = st.form.take().expect("form");
    assert_eq!(
        url_state(&f, &saved),
        (String::from("179/200"), false, false, true)
    );
    // A typed SHA-256 counts too, also without a saved one.
    let mut f = typed(&plain, &url_of(URL_MAX_WITH_SHA + 1));
    for ch in "ab".repeat(32).chars() {
        assert!(f.type_char(update::Fld::Sha, ch));
    }
    assert_eq!(
        url_state(&f, &plain),
        (String::from("179/178"), true, true, false)
    );
    assert!(UpdateErr::TooLong.text().contains("178"));
}

#[test]
fn every_page_row_fits_the_content_band() {
    let (_n, _ui) = custom_ui();
    for (name, ui) in crate::sim::scenarios()
        .iter()
        .filter(|(n, _)| n.starts_with("fw-"))
    {
        if let Some(rows) = ui.fw_page_rows() {
            let top = ui.fw_page_top().expect("top");
            for (_, r) in update::layout(&rows, top) {
                assert_eq!(
                    r.union(&crate::theme::CONTENT),
                    crate::theme::CONTENT,
                    "{name}"
                );
            }
            let focus = ui.fw_page_focus().expect("focus");
            assert!(
                update::layout(&rows, top).iter().any(|&(i, _)| i == focus),
                "{name}: the focused row is scrolled out of view"
            );
        }
    }
}

#[test]
fn touch_drives_the_page() {
    let mut n = FakeNode::with_update();
    let mut ui = update_page(&mut n);
    let rows = rows_of(&ui);
    let top = ui.fw_page_top().expect("top");
    let (i, r) = update::layout(&rows, top)
        .into_iter()
        .find(|&(i, _)| {
            matches!(
                rows[i],
                Row::Action {
                    act: Act::Check,
                    ..
                }
            )
        })
        .expect("check row");
    let _ = i;
    let (x, y) = center(r);
    tap(&mut ui, &mut n, x, y, T + 1000);
    assert_eq!(n.update_cmds, [UpdateCmd::Check]);
    let _ = TouchPhase::Down;
    let _ = Key::Enter;
    let _: &dyn UiNode = &n;
}

#[test]
fn the_web_address_shows_once_the_wifi_has_one() {
    let mut v = UpdateView::idle("0.9.2");
    v.wifi = WifiView::Joining;
    v.web = Some(WebWindow {
        left_s: 600,
        url: Secret::new(),
    });
    let st = update::State::default();
    let mono = |v: &UpdateView| {
        update::status_rows(v, &st, 0, 0)
            .iter()
            .any(|r| matches!(r, Row::Code { .. }))
    };
    assert!(!mono(&v), "no empty address row while joining");
    v.wifi = WifiView::Station { ip: [10, 0, 0, 2] };
    v.web.as_mut().expect("open").url = Secret::from_str_lossy("http://10.0.0.2/u#0000-0000");
    assert!(mono(&v));
}

// ---- the Bluetooth upload row ------------------------------------------------------------------

/// The update page with Bluetooth uploads in `b`, the focus moved onto the Bluetooth row.
fn ble_row_page(b: BleUpload) -> (FakeNode, Ui) {
    let mut n = FakeNode::with_update();
    n.set_update(|v| v.ble_upload = b);
    let mut ui = update_page(&mut n);
    for _ in 0..12 {
        if focus_label(&ui) == "Bluetooth upload" {
            break;
        }
        ball(&mut ui, &mut n, 0, 1, T);
    }
    assert_eq!(focus_label(&ui), "Bluetooth upload", "{b:?}");
    (n, ui)
}

const ALL_BLE: [BleUpload; 7] = [
    BleUpload::Off,
    BleUpload::PinDefault,
    BleUpload::PinRestart,
    BleUpload::NotTrustedHint,
    BleUpload::Locked,
    BleUpload::Busy,
    BleUpload::Ready,
];

#[test]
fn the_bluetooth_row_says_why_uploads_are_not_taken() {
    for b in ALL_BLE {
        let (_, ui) = ble_row_page(b);
        let rows = rows_of(&ui);
        let i = rows
            .iter()
            .position(|r| matches!(r, Row::Action { act: Act::Ble, .. }))
            .expect("the Bluetooth row");
        let Row::Action { status, .. } = &rows[i] else {
            unreachable!()
        };
        assert_eq!(status.as_str(), b.status(), "{b:?}");
        match b.hint() {
            Some(h) => assert!(
                matches!(&rows[i + 1], Row::Text { text, .. } if text.as_str() == h),
                "{b:?}: the hint follows the row, whole"
            ),
            None => assert!(!matches!(&rows[i + 1], Row::Text { .. }), "{b:?}"),
        }
    }
    // The words the design gives.
    assert_eq!(
        FailReason::BleLocked.text(),
        "Bluetooth updates are locked after failed or discarded updates. Select Bluetooth \
         upload on this screen to allow them again."
    );
    assert_eq!(
        FailReason::BleNotTrusted.text(),
        "This device was paired while the PIN was 123456. Pair it again."
    );
    assert_eq!(
        FailReason::BlePinRestart.text(),
        "Restart the T-Deck to use the new PIN."
    );
    // Every failure sentence fits the page's row and the text the page builds.
    for r in [
        FailReason::BleLocked,
        FailReason::BleNotTrusted,
        FailReason::BlePinRestart,
        FailReason::BleLinkLost,
        FailReason::BlePinDefault,
    ] {
        assert_eq!(r.text_with(None).as_str(), r.text());
    }
}

#[test]
fn only_a_locked_row_unlocks() {
    let (mut n, mut ui) = ble_row_page(BleUpload::Locked);
    key(&mut ui, &mut n, 13, T);
    assert_eq!(n.update_cmds, [UpdateCmd::BleUnlock]);
    for b in [
        BleUpload::Off,
        BleUpload::NotTrustedHint,
        BleUpload::Busy,
        BleUpload::Ready,
    ] {
        let (mut n, mut ui) = ble_row_page(b);
        key(&mut ui, &mut n, 13, T);
        assert!(n.update_cmds.is_empty(), "{b:?}");
    }
}

#[test]
fn a_default_or_unapplied_pin_leads_to_the_pin_setting() {
    use crate::model::SettingId;
    use crate::screens::settings::{Kind, Page};
    for b in [BleUpload::PinDefault, BleUpload::PinRestart] {
        let (mut n, mut ui) = ble_row_page(b);
        key(&mut ui, &mut n, 13, T);
        assert!(n.update_cmds.is_empty(), "{b:?}");
        assert_eq!(ui.settings_page(), Some(Page::Bluetooth), "{b:?}");
        assert_eq!(
            ui.info_rows.get(ui.info_sel).map(|r| r.kind),
            Some(Kind::Setting(SettingId::BlePin)),
            "{b:?}"
        );
    }
}

#[test]
fn a_bluetooth_source_reads_bluetooth_on_the_sheet() {
    let mut img = signed_image();
    img.source = UpdateSource {
        via: Via::Ble,
        label: Label::try_from("4F:2A").unwrap(),
    };
    let rows = crate::screens::fwsheet::source_text(&img.source);
    assert_eq!(rows.as_str(), "Bluetooth 4F:2A");
}

// ---- the web upload's address and code are readable ----------------------------------------------

/// Whether `Open` and `Code` are on screen with the page's top at `top`.
fn open_and_code_shown(rows: &[Row], top: usize) -> bool {
    let shown: Vec<usize> = update::layout(rows, top).iter().map(|&(i, _)| i).collect();
    let at = |f: &dyn Fn(&Row) -> bool| rows.iter().position(f).is_some_and(|i| shown.contains(&i));
    at(&|r| matches!(r, Row::Info { label: "Open", .. })) && at(&|r| matches!(r, Row::Code { .. }))
}

#[test]
fn the_web_address_and_code_are_on_screen_with_the_web_row_focused() {
    let st = update::State::default();
    for hotspot in [false, true] {
        let mut v = UpdateView::idle("0.9.2");
        v.web = Some(WebWindow {
            left_s: 600,
            url: Secret::from_str_lossy("http://192.168.1.50/u#K7QM-2XPA"),
        });
        v.wifi = if hotspot {
            WifiView::Hotspot {
                ssid: heapless::String::try_from("EmberMesh-1234").expect("fits"),
                key: Secret::from_str_lossy("abcd-efgh-jklm"),
            }
        } else {
            WifiView::Station {
                ip: [192, 168, 1, 50],
            }
        };
        let rows = update::status_rows(&v, &st, 0, 0);
        let web = rows
            .iter()
            .position(|r| matches!(r, Row::Action { act: Act::Web, .. }))
            .expect("web row");
        // Reached from above (the page at the top) or from below (the row at the top).
        for top in [0, web] {
            let top = update::fit_top(&rows, top, web);
            assert!(
                open_and_code_shown(&rows, top),
                "hotspot {hotspot}, top {top}"
            );
        }
        // The address to type has no code in it; the code is its own row, in the alphabet that
        // has no 0/O or 1/I/L confusion.
        let (addr, code) = match (
            rows.iter().find_map(|r| match r {
                Row::Info {
                    label: "Open",
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            }),
            rows.iter().find_map(|r| match r {
                Row::Code { text, .. } => Some(text.clone()),
                _ => None,
            }),
        ) {
            (Some(a), Some(c)) => (a, c),
            _ => panic!("both rows"),
        };
        assert_eq!(addr.as_str(), "http://192.168.1.50/u");
        assert_eq!(code.as_str(), "K7QM-2XPA");
    }
}

#[test]
fn a_window_without_a_code_shows_only_the_address() {
    let st = update::State::default();
    let mut v = UpdateView::idle("0.9.2");
    v.web = Some(WebWindow {
        left_s: 600,
        url: Secret::from_str_lossy("http://10.0.0.2/u"),
    });
    let rows = update::status_rows(&v, &st, 0, 0);
    assert!(!rows.iter().any(|r| matches!(r, Row::Code { .. })));
}
