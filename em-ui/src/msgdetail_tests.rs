//! The message sheet: its two pages, the actions on a sent message, the trace question, and
//! what each step may and may not send.

use std::boxed::Box;
use std::vec::Vec;

use crate::app::Ui;
use crate::model::*;
use crate::screens::overlay::{
    AskKind, MsgPage, Sheet, SheetHit, body_rows, detail_body, hop_label,
};
use crate::sim::*;

const T: u32 = 2000;
const ENTER: u8 = 13;
const DOWN: u8 = 1;

fn amelie() -> ConvId {
    ConvId::Dm(SAMPLE_PREFIX_AMELIE)
}

fn chan() -> ConvId {
    ConvId::Channel(0)
}

/// Amélie's newest message is one she sent, over two repeaters.
fn received() -> (FakeNode, MsgId) {
    let mut n = FakeNode::sample();
    let id = n.push_in(
        amelie(),
        "Am\u{e9}lie",
        "on my way",
        SAMPLE_NOW - 5,
        Route::Flood { hops: 2 },
        Some(22),
    );
    let mut d = sim_detail();
    d.hop_count = 2;
    d.rssi_dbm = Some(-97);
    let _ = d.hops.push(sim_hop(0xB3, Some("Hopper-rpt"), false, None));
    let _ = d.hops.push(sim_hop(0x4F, None, true, None));
    n.details.push((id, d));
    n.refresh_for_test();
    (n, id)
}

/// A message of ours in the Public channel, `delivery`, with `heard` repeaters counted.
fn sent(delivery: Delivery, heard: u8) -> (FakeNode, MsgId) {
    let mut n = FakeNode::sample();
    let id = n.push_out(chan(), "meet at nine", SAMPLE_NOW - 5, delivery, false);
    let mut d = sim_detail();
    d.repeats_tracked = true;
    d.can_resend = true;
    for i in 0..heard {
        let _ = d.repeats.push(sim_hop(0x10 + i, None, false, None));
    }
    n.details.push((id, d));
    n.refresh_for_test();
    (n, id)
}

fn page(ui: &Ui) -> Option<MsgPage> {
    match ui.sheet_ref() {
        Some(Sheet::Message { page, .. }) => Some(*page),
        _ => None,
    }
}

fn ask(ui: &Ui) -> Option<AskKind> {
    match ui.sheet_ref() {
        Some(Sheet::Ask { kind, .. }) => Some(*kind),
        _ => None,
    }
}

/// How many buttons the open sheet has, found by hit-testing its rows.
fn button_count(ui: &Ui) -> usize {
    let s = ui.sheet_ref().expect("a sheet");
    let mut seen = Vec::new();
    for y in 0..240u16 {
        if let SheetHit::Button(i) = s.hit(160, y)
            && !seen.contains(&i)
        {
            seen.push(i);
        }
    }
    seen.len()
}

fn button_y(ui: &Ui, want: usize) -> u16 {
    let s = ui.sheet_ref().expect("a sheet");
    (0..240u16)
        .find(|&y| s.hit(160, y) == SheetHit::Button(want))
        .expect("button")
}

#[test]
fn a_received_message_opens_on_its_facts_and_the_path_is_one_step_away() {
    let (mut n, _) = received();
    let mut ui = msg_sheet(&mut n, amelie(), &[]);
    assert_eq!(page(&ui), Some(MsgPage::Info));
    assert_eq!(button_count(&ui), 2, "Path and Close");
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    // Backspace steps back to the facts, and once more closes.
    key(&mut ui, &mut n, 8, T);
    assert_eq!(page(&ui), Some(MsgPage::Info));
    key(&mut ui, &mut n, 8, T);
    assert!(!ui.sheet_open());
}

#[test]
fn the_path_page_is_reached_and_left_by_touch() {
    let (mut n, _) = received();
    let mut ui = msg_sheet(&mut n, amelie(), &[]);
    let y = button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T + 1000);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    // Back is the last button.
    let back = button_y(&ui, 1);
    tap(&mut ui, &mut n, 160, back, T + 2000);
    assert_eq!(page(&ui), Some(MsgPage::Info));
    // A tap outside closes everything.
    tap(&mut ui, &mut n, 4, 60, T + 3000);
    assert!(!ui.sheet_open());
}

#[test]
fn a_trace_is_asked_about_first_and_cancel_sends_nothing() {
    let (mut n, id) = received();
    let mut ui = msg_sheet(&mut n, amelie(), &[ENTER]);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    // Trace route is the first button on the path page.
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(ask(&ui), Some(AskKind::Trace));
    assert!(n.traced.is_empty(), "asking transmits nothing");
    // Cancel is the highlighted button: a stray Enter goes back, sending nothing.
    assert_eq!(ui.sheet_ref().map(Sheet::sel), Some(1));
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    assert!(n.traced.is_empty());
    // So does Backspace.
    key(&mut ui, &mut n, ENTER, T);
    key(&mut ui, &mut n, 8, T);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    assert!(n.traced.is_empty());
    let _ = id;
}

#[test]
fn confirming_the_trace_sends_it_once_and_waits_on_the_path_page() {
    let (mut n, id) = received();
    let mut ui = msg_sheet(&mut n, amelie(), &[ENTER, ENTER]);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(n.traced, [id]);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    let Some(Sheet::Message { detail, .. }) = ui.sheet_ref() else {
        panic!("not the message sheet");
    };
    assert_eq!(
        detail.as_ref().map(|d| d.trace.clone()),
        Some(TraceView::Waiting)
    );
    // While waiting the button does nothing; Enter on it keeps the sheet and sends nothing more.
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(n.traced, [id]);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
}

#[test]
fn a_trace_by_touch_needs_the_yes_button() {
    let (mut n, _) = received();
    let mut ui = msg_sheet(&mut n, amelie(), &[ENTER]);
    let y = button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T + 1000);
    assert_eq!(ask(&ui), Some(AskKind::Trace));
    // Cancel (button 1).
    let c = button_y(&ui, 1);
    tap(&mut ui, &mut n, 160, c, T + 2000);
    assert!(n.traced.is_empty());
    let y = button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, y, T + 3000);
    let yes = button_y(&ui, 0);
    tap(&mut ui, &mut n, 160, yes, T + 4000);
    assert_eq!(n.traced.len(), 1);
}

#[test]
fn a_refused_trace_says_why_and_closes_the_sheet() {
    let (mut n, _) = received();
    n.send_error = Some(SendError::NoPath);
    let mut ui = msg_sheet(&mut n, amelie(), &[ENTER, ENTER]);
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, ENTER, T);
    assert!(ui.toast_open());
    assert!(!ui.sheet_open());
}

#[test]
fn a_channel_message_has_a_path_page_but_no_trace_button() {
    let mut n = FakeNode::sample();
    let id = n.push_in(
        chan(),
        "Ola",
        "hello",
        SAMPLE_NOW - 5,
        Route::Direct,
        Some(30),
    );
    n.details.push((id, sim_detail()));
    n.refresh_for_test();
    let mut ui = msg_sheet(&mut n, chan(), &[ENTER]);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    assert_eq!(button_count(&ui), 1, "only Back");
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(page(&ui), Some(MsgPage::Info));
}

#[test]
fn a_sent_message_offers_resend_send_as_new_and_the_repeats() {
    let (mut n, _) = sent(Delivery::Sent, 0);
    let ui = msg_sheet(&mut n, chan(), &[]);
    assert_eq!(button_count(&ui), 3);
}

#[test]
fn resending_a_message_nobody_has_acked_needs_no_question() {
    let (mut n, id) = sent(Delivery::Sent, 0);
    let mut ui = msg_sheet(&mut n, chan(), &[]);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(n.resent, [id]);
    assert!(!ui.sheet_open());
    assert!(ui.toast_open());
}

#[test]
fn resending_a_delivered_message_asks_and_cancel_is_the_default() {
    for d in [Delivery::Acked, Delivery::Repeated] {
        let (mut n, id) = sent(d, 0);
        let mut ui = msg_sheet(&mut n, chan(), &[]);
        key(&mut ui, &mut n, ENTER, T);
        assert_eq!(ask(&ui), Some(AskKind::Resend), "{d:?}");
        assert!(n.resent.is_empty());
        // Enter on the default (Cancel) goes back to the sheet.
        key(&mut ui, &mut n, ENTER, T);
        assert_eq!(page(&ui), Some(MsgPage::Info));
        assert!(n.resent.is_empty());
        // Confirm.
        key(&mut ui, &mut n, ENTER, T);
        ball(&mut ui, &mut n, 0, -1, T);
        key(&mut ui, &mut n, ENTER, T);
        assert_eq!(n.resent, [id], "{d:?}");
    }
}

#[test]
fn a_message_a_repeater_was_heard_carrying_counts_as_delivered() {
    let (mut n, id) = sent(Delivery::Sent, 2);
    let mut ui = msg_sheet(&mut n, chan(), &[]);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(ask(&ui), Some(AskKind::Resend));
    assert!(n.resent.is_empty());
    let _ = id;
}

#[test]
fn send_as_new_sends_the_same_text_as_a_new_message_after_the_question() {
    let (mut n, _) = sent(Delivery::Acked, 1);
    let mut ui = msg_sheet(&mut n, chan(), &[DOWN]);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(ask(&ui), Some(AskKind::SendNew));
    assert!(n.sent.is_empty(), "the question sends nothing");
    ball(&mut ui, &mut n, 0, -1, T);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(n.sent, ["meet at nine"]);
    assert!(
        n.resent.is_empty(),
        "it is a new message, not the same packet"
    );
    assert_eq!(
        n.msgs
            .iter()
            .filter(|m| m.text.as_str() == "meet at nine")
            .count(),
        2,
        "a second entry"
    );
}

#[test]
fn send_as_new_of_an_undelivered_message_goes_at_once() {
    let (mut n, _) = sent(Delivery::Sent, 0);
    let mut ui = msg_sheet(&mut n, chan(), &[DOWN]);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(n.sent, ["meet at nine"]);
    assert!(n.resent.is_empty());
}

#[test]
fn a_failed_send_shows_its_error_and_sends_nothing_else() {
    let (mut n, _) = sent(Delivery::Sent, 0);
    n.send_error = Some(SendError::Expired);
    let mut ui = msg_sheet(&mut n, chan(), &[]);
    key(&mut ui, &mut n, ENTER, T);
    assert!(ui.toast_open() && n.resent.is_empty());
}

#[test]
fn a_failed_direct_message_offers_retry_which_is_the_standard_retry() {
    let mut n = FakeNode::sample();
    n.push_out(
        amelie(),
        "are you there",
        SAMPLE_NOW - 5,
        Delivery::Failed,
        true,
    );
    let mut ui = msg_sheet(&mut n, amelie(), &[]);
    key(&mut ui, &mut n, ENTER, T);
    assert!(n.resent.is_empty(), "not the resend path");
    assert_eq!(
        n.msgs.last().and_then(|m| m.delivery),
        Some(Delivery::Sending),
        "the retry put it back in flight"
    );
}

#[test]
fn the_phone_sends_get_the_same_actions() {
    let mut n = FakeNode::sample();
    let id = n.push_out_via_app(
        chan(),
        "from the phone",
        SAMPLE_NOW - 5,
        Delivery::Sent,
        false,
    );
    let mut d = sim_detail();
    d.repeats_tracked = true;
    n.details.push((id, d));
    n.refresh_for_test();
    let mut ui = msg_sheet(&mut n, chan(), &[]);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(n.resent, [id]);
}

#[test]
fn a_sending_message_has_no_actions() {
    let (mut n, _) = sent(Delivery::Sending, 0);
    let ui = msg_sheet(&mut n, chan(), &[]);
    assert_eq!(button_count(&ui), 1, "Close only");
}

#[test]
fn a_node_that_reports_no_detail_still_shows_the_sheet() {
    let mut n = FakeNode::sample();
    n.push_in(
        chan(),
        "Ola",
        "hello",
        SAMPLE_NOW - 5,
        Route::Flood { hops: 1 },
        Some(4),
    );
    let mut ui = msg_sheet(&mut n, chan(), &[ENTER]);
    assert_eq!(page(&ui), Some(MsgPage::Detail));
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(page(&ui), Some(MsgPage::Info));
}

#[test]
fn a_detail_event_refreshes_the_open_sheet() {
    let (mut n, id) = sent(Delivery::Sent, 0);
    let mut ui = msg_sheet(&mut n, chan(), &[]);
    let count = |ui: &Ui| match ui.sheet_ref() {
        Some(Sheet::Message { detail, .. }) => detail.as_ref().map(|d| d.repeats.len()),
        _ => None,
    };
    assert_eq!(count(&ui), Some(0));
    if let Some((_, d)) = n.details.iter_mut().find(|(i, _)| *i == id) {
        let _ = d.repeats.push(sim_hop(0x77, None, false, None));
    }
    n.events.push_back(NodeEvent::Detail { id });
    ui.sync(&mut n, T + 100);
    assert_eq!(count(&ui), Some(1));
    // An event for another message leaves it alone.
    n.events.push_back(NodeEvent::Detail { id: MsgId(9999) });
    ui.sync(&mut n, T + 200);
    assert_eq!(count(&ui), Some(1));
}

#[test]
fn opening_the_path_page_repaints_only_the_sheet() {
    let (mut n, _) = received();
    let mut ui = msg_sheet(&mut n, amelie(), &[]);
    let _ = ui.take_dirty();
    key(&mut ui, &mut n, ENTER, T);
    let d = ui.take_dirty();
    // The sheet is at most 264 x 180; nothing outside it repaints.
    assert!(d.pixels() <= 264 * 180, "{:?}", d.rects());
    assert!(
        d.rects().iter().all(|r| r.y >= 44 && r.y + r.h <= 224),
        "{:?}",
        d.rects()
    );
}

#[test]
fn every_page_fits_the_content_area_with_every_button_inside_it() {
    let (mut n, _) = received();
    for keys in [&[][..], &[ENTER][..], &[ENTER, ENTER][..]] {
        let ui = msg_sheet(&mut n, amelie(), keys);
        let s = ui.sheet_ref().expect("sheet");
        let mut top = None;
        let mut bottom = 0;
        for y in 0..240u16 {
            if s.hit(160, y) != SheetHit::Outside {
                top.get_or_insert(y);
                bottom = y;
            }
        }
        let (top, bottom) = (top.expect("on screen"), bottom);
        assert!(top >= 44 && bottom < 224, "{keys:?}: {top}..{bottom}");
    }
    let (mut n, _) = sent(Delivery::Acked, 12);
    for keys in [
        &[][..],
        &[ENTER][..],
        &[DOWN, DOWN, ENTER][..],
        &[ENTER][..],
    ] {
        let ui = msg_sheet(&mut n, chan(), keys);
        let s = ui.sheet_ref().expect("sheet");
        let ys: Vec<u16> = (0..240u16)
            .filter(|&y| s.hit(160, y) != SheetHit::Outside)
            .collect();
        assert!(ys[0] >= 44 && *ys.last().expect("some") < 224, "{keys:?}");
    }
}

#[test]
fn hops_are_named_by_contact_or_hash_and_ambiguity_is_marked() {
    assert_eq!(
        hop_label(&sim_hop(0xB3, Some("Ridge"), false, None)).as_str(),
        "Ridge"
    );
    assert_eq!(hop_label(&sim_hop(0x4F, None, false, None)).as_str(), "4f");
    // Several contacts match: the hash with a question mark, never one of the names.
    assert_eq!(hop_label(&sim_hop(0x4F, None, true, None)).as_str(), "4f?");
    assert_eq!(
        hop_label(&sim_hop(0x4F, Some("Ridge"), true, None)).as_str(),
        "4f?",
        "an ambiguous hop never shows a name"
    );
    let mut h = sim_hop(0x01, None, false, None);
    h.hash = [0x0A, 0xBC, 0xDE];
    h.size = 3;
    assert_eq!(hop_label(&h).as_str(), "0abcde");
    // A long name is cut.
    let long = hop_label(&sim_hop(
        1,
        Some("Northridge Mountain-Top Relay 07"),
        false,
        None,
    ));
    assert_eq!(long.as_str(), "Northridg");
}

#[test]
fn the_worst_paragraphs_still_fit_five_rows_and_say_when_they_are_cut() {
    let msg = |out: bool| {
        let mut n = FakeNode::sample();
        let id = if out {
            n.push_out(chan(), "x", 1, Delivery::Sent, false)
        } else {
            n.push_in(amelie(), "A", "x", 1, Route::Flood { hops: 16 }, None)
        };
        n.msgs
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .expect("message")
    };
    let long = Some("Northridge Mountain-Top Relay 07");
    // Sixteen hops with long names.
    let mut d = sim_detail();
    d.hop_count = 40;
    for i in 0..HOPS_MAX as u8 {
        let _ = d.hops.push(sim_hop(i, long, false, None));
    }
    let b = detail_body(&msg(false), Some(&d));
    assert!(body_rows(&b) <= 5, "{b}");
    assert!(b.ends_with("..."), "cut lists say so: {b}");
    // A trace of sixteen hops with SNR.
    let mut hops = heapless::Vec::new();
    for i in 0..HOPS_MAX as u8 {
        let _ = hops.push(sim_hop(i, long, false, Some(-127)));
    }
    d.trace = TraceView::Done {
        hops: Box::new(hops),
        end_snr_x4: -127,
    };
    let b = detail_body(&msg(false), Some(&d));
    assert!(body_rows(&b) <= 5 && b.ends_with("..."), "{b}");
    // Twelve repeaters.
    let mut d = sim_detail();
    d.repeats_tracked = true;
    for i in 0..REPEATS_MAX as u8 {
        let _ = d.repeats.push(sim_hop(i, long, false, None));
    }
    let b = detail_body(&msg(true), Some(&d));
    assert!(body_rows(&b) <= 5, "{b}");
    // A short list is shown whole, with no ellipsis.
    let mut d = sim_detail();
    d.hop_count = 2;
    let _ = d.hops.push(sim_hop(0xA1, Some("Ridge"), false, None));
    let _ = d.hops.push(sim_hop(0x4F, None, true, None));
    assert_eq!(
        detail_body(&msg(false), Some(&d)).as_str(),
        "Path: Ridge > 4f?"
    );
}

#[test]
fn what_the_sheet_says_when_there_is_nothing_to_show() {
    let m = |out: bool| {
        let mut n = FakeNode::sample();
        let id = if out {
            n.push_out(chan(), "x", 1, Delivery::Sent, false)
        } else {
            n.push_in(chan(), "A", "x", 1, Route::Direct, None)
        };
        n.msgs
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .expect("message")
    };
    assert_eq!(
        detail_body(&m(false), None).as_str(),
        "No path was recorded for this message."
    );
    let direct = sim_detail();
    assert_eq!(
        detail_body(&m(false), Some(&direct)).as_str(),
        "Direct: heard without a repeater."
    );
    // Sent: a send along a path is not counted; a flooded one nobody repeated yet says so.
    let mut d = sim_detail();
    assert!(detail_body(&m(true), Some(&d)).starts_with("Not counted"));
    d.repeats_tracked = true;
    assert!(detail_body(&m(true), Some(&d)).starts_with("None heard yet"));
    for (state, text) in [
        (TraceView::Waiting, "Trace sent"),
        (TraceView::TimedOut, "Trace: no answer"),
        (TraceView::Failed, "Trace: the node could not"),
    ] {
        let mut d = sim_detail();
        d.trace = state;
        d.hop_count = 1;
        assert!(detail_body(&m(false), Some(&d)).starts_with(text));
    }
}

/// A message of an app on the card that failed, in the Public channel.
#[cfg(feature = "apps")]
fn failed_app_msg() -> FakeNode {
    let (mut n, id) = sent(Delivery::Failed, 0);
    let m = n.msgs.iter_mut().find(|m| m.id == id).expect("pushed");
    m.by_card_app = true;
    n.refresh_for_test();
    n
}

#[cfg(feature = "apps")]
#[test]
fn sending_a_failed_message_of_an_app_again_asks_and_names_the_recipient_of_now() {
    for (down, kind) in [(false, AskKind::Resend), (true, AskKind::SendNew)] {
        let mut n = failed_app_msg();
        let mut ui = msg_sheet(&mut n, chan(), if down { &[DOWN] } else { &[] });
        // The slot gets another channel while the sheet is open.
        let c = n.convs.iter_mut().find(|c| c.id == chan()).expect("listed");
        c.name = Name::try_from("Another one").expect("fits");
        key(&mut ui, &mut n, ENTER, T);
        let Some(Sheet::Ask { kind: k, to, .. }) = ui.sheet_ref() else {
            panic!("no question");
        };
        assert_eq!(
            (*k, to.as_ref().map(|t| t.as_str())),
            (kind, Some("Another one"))
        );
        // Cancel is lit: a stray Enter sends nothing.
        key(&mut ui, &mut n, ENTER, T);
        assert_eq!(page(&ui), Some(MsgPage::Info));
        assert!(n.sent.is_empty() && n.resent.is_empty());
    }
}

/// A message of ours that was written to the channel that had this slot before, also one that waited
/// and failed because of it: its text goes to the channel of now only after a question.
#[test]
fn the_text_of_another_channel_is_sent_as_new_only_after_a_question_that_names_this_one() {
    for d in [Delivery::Failed, Delivery::Sent] {
        let (mut n, id) = sent(d, 0);
        let m = n.msgs.iter_mut().find(|m| m.id == id).expect("pushed");
        m.other_channel = true;
        n.refresh_for_test();
        let mut ui = msg_sheet(&mut n, chan(), &[DOWN]);
        let c = n.convs.iter_mut().find(|c| c.id == chan()).expect("listed");
        c.name = Name::try_from("Another one").expect("fits");
        key(&mut ui, &mut n, ENTER, T);
        let Some(Sheet::Ask { kind, to, .. }) = ui.sheet_ref() else {
            panic!("no question");
        };
        assert_eq!(
            (*kind, to.as_ref().map(|t| t.as_str())),
            (AskKind::SendNew, Some("Another one")),
            "{d:?}"
        );
        // Cancel is lit: a stray Enter sends nothing.
        key(&mut ui, &mut n, ENTER, T);
        assert_eq!(page(&ui), Some(MsgPage::Info));
        assert!(n.sent.is_empty());
        // The user wants it there.
        ball(&mut ui, &mut n, 0, 1, T);
        key(&mut ui, &mut n, ENTER, T);
        ball(&mut ui, &mut n, 0, -1, T);
        key(&mut ui, &mut n, ENTER, T);
        assert_eq!(n.sent, ["meet at nine"], "{d:?}");
        assert!(n.resent.is_empty());
    }
}

#[cfg(feature = "apps")]
#[test]
fn the_owners_own_failed_message_is_sent_again_without_a_question() {
    let (mut n, _) = sent(Delivery::Failed, 0);
    let mut ui = msg_sheet(&mut n, chan(), &[DOWN]);
    key(&mut ui, &mut n, ENTER, T);
    assert_eq!(ask(&ui), None);
    assert_eq!(n.sent, ["meet at nine"]);
}
