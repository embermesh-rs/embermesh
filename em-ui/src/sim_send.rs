//! Pictures of the send page in every state, driven like the firmware drives it.

use alloc::vec::Vec;

use crate::app::Ui;
use crate::input::{InputEvent, Key};
use crate::model::*;
use crate::screens::sendpage::{LIT_MS, QUIET_MS, WAIT_MS, draft};
use crate::sim::{FakeNode, SAMPLE_PREFIX_AMELIE, booted, render_full};

const T0: u32 = 100_000;
const S: u32 = T0 + 50;
const ENTER: InputEvent = InputEvent::Key(Key::Enter);
const RIGHT: InputEvent = InputEvent::Ball { dx: 1, dy: 0 };

fn rig() -> (FakeNode, Ui) {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    ui.sync(&mut n, 2000);
    ui.app_started("Snake", crate::app::app_page::Shown::plain(), T0);
    (n, ui)
}

/// A page for `text` to `conv` from `app`, painted and not yet lit for input.
fn open(n: &FakeNode, ui: &mut Ui, app: &str, conv: ConvId, text: &str) {
    let d = draft(n, conv, text.as_bytes()).expect("a draft");
    ui.prompt_open(app, d, T0);
}

/// The page with Send lit, quiet since: the returned time is the last input.
fn send_lit(n: &mut FakeNode, ui: &mut Ui) -> u32 {
    ui.prompt_seen(S);
    ui.prompt_input(RIGHT, n, S + LIT_MS);
    S + LIT_MS
}

/// The pictures, by name. The names start with `send-`.
pub fn captures() -> Vec<(&'static str, Vec<u8>)> {
    let mut out: Vec<(&'static str, Vec<u8>)> = Vec::new();
    let dm = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
    let msg = "See you at the park at six. Bring water and the blue bag. Call me if you get lost.";

    let (mut n, mut ui) = rig();
    open(&n, &mut ui, "Snake", dm, msg);
    ui.tick(&mut n, T0 + 1);
    out.push(("send-dm-asleep", render_full(&ui)));
    ui.prompt_seen(S);
    ui.tick(&mut n, S + LIT_MS);
    ui.prompt_input(InputEvent::Key(Key::Char(b'x')), &mut n, S + LIT_MS);
    // Quiet again, ready: Cancel lit.
    ui.prompt_poll(&n, S + LIT_MS + QUIET_MS);
    out.push(("send-dm-cancel-lit", render_full(&ui)));
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS + QUIET_MS);
    out.push(("send-dm-send-lit-asleep", render_full(&ui)));
    ui.prompt_poll(&n, S + LIT_MS + 2 * QUIET_MS);
    out.push(("send-dm-send-lit", render_full(&ui)));
    let t = S + LIT_MS + 2 * QUIET_MS;
    ui.prompt_input(ENTER, &mut n, t);
    out.push(("send-waiting", render_full(&ui)));
    n.mesh_step();
    ui.prompt_poll(&n, t + 100);
    out.push(("send-sent", render_full(&ui)));
    ui.prompt_drop();

    let (mut n, mut ui) = rig();
    open(
        &n,
        &mut ui,
        "Snake",
        ConvId::Channel(0),
        "Anyone near the lake?",
    );
    out.push(("send-channel-public", render_full(&ui)));
    ui.prompt_drop();
    open(
        &n,
        &mut ui,
        "Snake",
        ConvId::Channel(2),
        "Rendezvous moved to 18:00",
    );
    out.push(("send-channel-private", render_full(&ui)));
    let t = send_lit(&mut n, &mut ui);
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    n.mesh_step();
    ui.prompt_poll(&n, t + QUIET_MS + 10);
    out.push(("send-sent-channel", render_full(&ui)));
    ui.prompt_drop();

    // Another contact with the same name, five lines of wide letters, a long app name.
    let (mut n, mut ui) = rig();
    n.channels[3].name = n.contacts[1].name.clone();
    let wide = "WWW WWW WWW WWW WWW\nWWW WWW WWW WWW WWW\nWWW WWW WWW WWW WWW\nMMM MMM MMM MMM MMM\nWWW WWW WWW WWW";
    open(
        &n,
        &mut ui,
        "Weather Station Dash Pro Deluxe Edition",
        dm,
        wide,
    );
    out.push(("send-twin-five-lines-long-app", render_full(&ui)));
    ui.prompt_drop();

    // A name with hidden characters, and an app name that tries to break its quotes.
    let (mut n, mut ui) = rig();
    n.contacts[1].name = Name::try_from("Am\u{e9}lie\u{202e}evil\u{200b}").unwrap_or_default();
    open(&n, &mut ui, "Sn\"ake\u{202e}", dm, "hello");
    out.push(("send-hidden-characters", render_full(&ui)));
    ui.prompt_drop();

    // The message waits, then the result when it does not leave.
    let (mut n, mut ui) = rig();
    open(&n, &mut ui, "Snake", dm, "hello");
    let t = send_lit(&mut n, &mut ui);
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    ui.prompt_poll(&n, t + QUIET_MS + WAIT_MS);
    out.push(("send-waiting-to-be-sent", render_full(&ui)));
    ui.prompt_drop();

    // The radio is busy.
    let (mut n, mut ui) = rig();
    open(&n, &mut ui, "Snake", dm, "hello");
    let t = send_lit(&mut n, &mut ui);
    n.send_error = Some(SendError::Busy);
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    out.push(("send-failed-busy", render_full(&ui)));
    ui.prompt_drop();

    // The contact list changed while the page was up.
    let (mut n, mut ui) = rig();
    open(&n, &mut ui, "Snake", dm, "hello");
    let t = send_lit(&mut n, &mut ui);
    n.contacts[1].name = Name::try_from("Mallory").unwrap_or_default();
    ui.prompt_poll(&n, t + 100);
    out.push(("send-table-changed", render_full(&ui)));
    ui.prompt_drop();

    // The detail of a message an app sent.
    let mut n = FakeNode::sample();
    let id = n.push_out(
        dm,
        "hello",
        crate::sim::SAMPLE_NOW - 5,
        Delivery::Sent,
        false,
    );
    if let Some(m) = n.msgs.iter_mut().find(|m| m.id == id) {
        m.by_card_app = true;
    }
    n.refresh_for_test();
    let ui = crate::sim::msg_sheet(&mut n, dm, &[]);
    out.push(("send-message-detail-app", render_full(&ui)));
    out
}
