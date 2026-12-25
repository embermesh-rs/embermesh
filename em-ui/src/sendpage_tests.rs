//! Tests of the page that confirms a message an app wants to send: what `draft` refuses, what the
//! page shows, the quiet rule, touches, the dark screen, drops, and tables that change.

use std::string::{String, ToString};

use crate::app::Ui;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::*;
use crate::screens::approve::button_rect;
use crate::screens::sendpage::{
    DraftErr, LIT_MS, PROMPT_MS, PromptEnd, QUIET_MS, RESULT_MS, ROOM, SendDraft, WAIT_MS, draft,
    needed_height,
};
use crate::sim::*;

const T0: u32 = 100_000;
/// When the page was painted on the lit panel.
const S: u32 = T0 + 50;
const AMELIE: ConvId = ConvId::Dm(SAMPLE_PREFIX_AMELIE);
const PUBLIC: ConvId = ConvId::Channel(0);
const OPS: ConvId = ConvId::Channel(2);
const ENTER: InputEvent = InputEvent::Key(Key::Enter);
const RIGHT: InputEvent = InputEvent::Ball { dx: 1, dy: 0 };
const LEFT: InputEvent = InputEvent::Ball { dx: -1, dy: 0 };

/// The prefix of the sample contact made from `seed`, as the simulator makes it.
fn pfx(seed: u8) -> [u8; 6] {
    [
        seed,
        seed ^ 0x5A,
        seed.wrapping_mul(3),
        0x11,
        0x22,
        seed.wrapping_add(7),
    ]
}

/// A node, and a UI that runs an app, with a screen that goes dark after 10 s.
fn rig() -> (FakeNode, Ui) {
    let mut n = FakeNode::sample();
    n.put(SettingId::ScreenTimeout, SettingValue::Int(10));
    let mut ui = booted(&mut n);
    ui.sync(&mut n, 2000);
    assert_eq!(ui.screen_timeout_ms(), 10_000);
    ui.app_started("Snake", crate::app::app_page::Shown::plain(), T0);
    (n, ui)
}

fn ok(n: &FakeNode, conv: ConvId, text: &str) -> SendDraft {
    draft(n, conv, text.as_bytes()).expect("a draft")
}

/// A page for `text` to `conv`, not yet seen.
fn page(conv: ConvId, text: &str) -> (FakeNode, Ui) {
    let (n, mut ui) = rig();
    let d = ok(&n, conv, text);
    ui.prompt_open("Snake", d, T0);
    (n, ui)
}

/// A page that was seen at [`S`] and has Send lit at the returned time, quiet since.
fn on_send() -> (FakeNode, Ui, u32) {
    let (mut n, mut ui) = page(AMELIE, "See you at six.");
    ui.prompt_seen(S);
    let t = S + LIT_MS;
    ui.prompt_input(RIGHT, &mut n, t);
    assert_eq!(sel(&ui), 1);
    (n, ui, t)
}

fn sel(ui: &Ui) -> usize {
    ui.prompt_ref().map_or(99, |p| p.sel())
}

fn status(ui: &Ui) -> Option<String> {
    ui.prompt_ref()
        .and_then(|p| p.status_text())
        .map(String::from)
}

fn sent(n: &FakeNode) -> usize {
    n.on_air.len() + n.bound_pending.len()
}

fn up(x: u16, y: u16) -> InputEvent {
    InputEvent::Touch {
        x,
        y,
        phase: TouchPhase::Up,
    }
}

fn down(x: u16, y: u16) -> InputEvent {
    InputEvent::Touch {
        x,
        y,
        phase: TouchPhase::Down,
    }
}

fn mv(x: u16, y: u16) -> InputEvent {
    InputEvent::Touch {
        x,
        y,
        phase: TouchPhase::Move,
    }
}

fn center(i: usize) -> (u16, u16) {
    let r = button_rect(i);
    (r.x + r.w / 2, r.y + r.h / 2)
}

// ---- draft: every refusal ----

#[test]
fn a_good_text_makes_a_draft_with_the_exact_bytes() {
    let n = FakeNode::sample();
    let d = ok(&n, AMELIE, "See you at six.\nBring water.");
    assert_eq!(d.text.as_str(), "See you at six.\nBring water.");
    assert_eq!(d.to.conv, AMELIE);
    assert!(!d.has_twin());
    let d = ok(&n, PUBLIC, "hello");
    assert!(matches!(d.to.kind, ConvKind::Channel(ChannelKind::Public)));
}

#[test]
fn text_that_cannot_be_shown_as_it_is_is_refused() {
    let n = FakeNode::sample();
    let bad: &[(&str, &[u8])] = &[
        ("empty", b""),
        ("not utf-8", &[0x68, 0xff, 0x69]),
        ("nul", b"a\0b"),
        ("tab", b"a\tb"),
        ("cr", b"a\rb"),
        ("del", b"a\x7fb"),
        ("c1 control", "a\u{85}b".as_bytes()),
        ("zero width space", "a\u{200b}b".as_bytes()),
        ("right-to-left override", "a\u{202e}b".as_bytes()),
        ("isolate", "a\u{2066}b".as_bytes()),
        ("bom", "a\u{feff}b".as_bytes()),
        ("soft hyphen", "a\u{ad}b".as_bytes()),
        ("line separator", "a\u{2028}b".as_bytes()),
        ("no-break space", "a\u{a0}b".as_bytes()),
        ("en space", "a\u{2002}b".as_bytes()),
        ("ideographic space", "a\u{3000}b".as_bytes()),
        ("emoji", "hi \u{1F600}".as_bytes()),
        ("cjk", "\u{4e2d}\u{6587}".as_bytes()),
        ("leading space", b" a"),
        ("trailing space", b"a "),
        ("leading newline", b"\na"),
        ("trailing newline", b"a\n"),
        ("only a space", b" "),
        ("two spaces", b"a  b"),
        ("space before a newline", b"a \nb"),
        ("space after a newline", b"a\n b"),
    ];
    for (why, t) in bad {
        assert_eq!(draft(&n, AMELIE, t).err(), Some(DraftErr::Text), "{why}");
    }
    // Single spaces, newlines and blank lines between texts are fine, and so is accented Latin.
    for t in ["a b c", "a\nb", "a\n\nb", "Caf\u{e9} \u{c5}ngstr\u{f6}m"] {
        assert!(draft(&n, AMELIE, t.as_bytes()).is_ok(), "{t:?}");
    }
}

#[test]
fn the_text_is_looked_at_before_the_chat_is_looked_up() {
    // Finding 13: with bad text the answer is the same for a chat that exists and one that does not.
    let n = FakeNode::sample();
    let none = ConvId::Dm([9, 9, 9, 9, 9, 9]);
    assert_eq!(draft(&n, none, b"a  b").err(), Some(DraftErr::Text));
    assert_eq!(draft(&n, AMELIE, b"a  b").err(), Some(DraftErr::Text));
    assert_eq!(draft(&n, none, b"fine").err(), Some(DraftErr::NotFound));
    assert_eq!(
        draft(&n, ConvId::Channel(9), b"fine").err(),
        Some(DraftErr::NotFound)
    );
}

#[test]
fn only_a_contact_that_chats_or_a_channel_is_a_recipient() {
    let mut n = FakeNode::sample();
    // A repeater, a room server and a sensor.
    for seed in [1u8, 4, 5] {
        assert_eq!(
            draft(&n, ConvId::Dm(pfx(seed)), b"hi").err(),
            Some(DraftErr::NotFound),
            "seed {seed}"
        );
    }
    // Two contacts with the same prefix: neither can be told from the other.
    let mut twin = n.contacts[1].clone();
    twin.name = Name::try_from("Mallory").unwrap();
    n.contacts.push(twin);
    assert_eq!(draft(&n, AMELIE, b"hi").err(), Some(DraftErr::NotFound));
}

#[test]
fn a_radio_that_cannot_send_is_off() {
    for st in [RadioState::Starting, RadioState::TxOff, RadioState::Fault] {
        let mut n = FakeNode::sample();
        n.status.radio.state = st;
        n.touch_status();
        assert_eq!(
            draft(&n, AMELIE, b"hi").err(),
            Some(DraftErr::Off),
            "{st:?}"
        );
    }
}

#[test]
fn the_length_limits_hold_at_the_edge() {
    let n = FakeNode::sample();
    // A direct message: 160 bytes fit, 161 do not.
    let t160 = "a".repeat(160);
    assert!(draft(&n, AMELIE, t160.as_bytes()).is_ok());
    let t161 = "a".repeat(161);
    assert_eq!(
        draft(&n, AMELIE, t161.as_bytes()).err(),
        Some(DraftErr::TooBig)
    );
    // A channel message has the sender's name in front of it.
    let max = n.max_text_bytes(PUBLIC);
    assert!(max < 160);
    assert!(draft(&n, PUBLIC, "a".repeat(max).as_bytes()).is_ok());
    assert_eq!(
        draft(&n, PUBLIC, "a".repeat(max + 1).as_bytes()).err(),
        Some(DraftErr::TooBig)
    );
}

#[test]
fn five_lines_fit_and_six_do_not() {
    let n = FakeNode::sample();
    assert!(draft(&n, AMELIE, b"a\nb\nc\nd\ne").is_ok());
    assert_eq!(
        draft(&n, AMELIE, b"a\nb\nc\nd\ne\nf").err(),
        Some(DraftErr::TooBig)
    );
    // Blank lines count too.
    assert_eq!(
        draft(&n, AMELIE, b"a\n\n\n\n\nb").err(),
        Some(DraftErr::TooBig)
    );
    // Wide letters take more lines than their number says.
    let ok_w = (1..=160)
        .take_while(|&k| draft(&n, AMELIE, "W".repeat(k).as_bytes()).is_ok())
        .last()
        .expect("some");
    assert!((90..160).contains(&ok_w), "{ok_w}");
    assert_eq!(
        draft(&n, AMELIE, "W".repeat(ok_w + 1).as_bytes()).err(),
        Some(DraftErr::TooBig)
    );
    // The same count by words.
    let words = "wwwwwwww ".repeat(17);
    let words = words.trim_end();
    assert!(words.len() <= 160);
    assert_eq!(
        draft(&n, AMELIE, words.as_bytes()).err(),
        Some(DraftErr::TooBig)
    );
}

#[test]
fn text_at_160_bytes_is_shown_whole_and_sent_unchanged() {
    let (mut n, mut ui) = rig();
    // 160 bytes, as many short words as fit in five lines.
    let t: String = "ab cd ".repeat(27).trim_end().chars().take(160).collect();
    let t = t.trim_end().to_string();
    let d = ok(&n, AMELIE, &t);
    ui.prompt_open("Snake", d, T0);
    let p = ui.prompt_ref().unwrap();
    assert!(p.text_lines().len() <= 5);
    assert!(needed_height(p) <= ROOM);
    ui.prompt_seen(S);
    let at = S + LIT_MS;
    ui.prompt_input(RIGHT, &mut n, at);
    ui.prompt_input(ENTER, &mut n, at + QUIET_MS);
    n.mesh_step();
    assert_eq!(n.on_air.len(), 1);
    assert_eq!(n.on_air[0].1, t, "byte for byte");
}

// ---- what the page shows ----

#[test]
fn the_page_names_the_app_the_recipient_and_the_key() {
    let (n, mut ui) = rig();
    let key = n.mesh_target(AMELIE).unwrap().bind;
    let d = ok(&n, AMELIE, "See you at six.");
    ui.prompt_open("Snake", d, T0);
    let p = ui.prompt_ref().unwrap();
    assert_eq!(p.title(), "\"Snake\" wants to send");
    assert_eq!(p.recipient(), "Am\u{e9}lie");
    let hex: String = key[..16].iter().map(|b| std::format!("{b:02x}")).collect();
    let shown: String = p.key_text().join(" ").replace(' ', "");
    assert_eq!(shown, hex, "16 bytes of the key, all of them");
    assert_eq!(p.via(), ["Direct message"]);
    assert_eq!(p.text_lines(), ["See you at six."]);
    assert_eq!(p.sel(), 0, "Cancel is lit");
    render_full(&ui);
}

#[test]
fn a_channel_says_so_and_who_can_read_it() {
    let (n, mut ui) = rig();
    for (conv, word) in [(PUBLIC, "Public channel 0"), (OPS, "Private channel 2")] {
        let d = ok(&n, conv, "hello all");
        ui.prompt_open("Snake", d, T0);
        let p = ui.prompt_ref().unwrap();
        assert!(p.key_text().is_empty(), "no key for a channel");
        let via = p.via().join(" ");
        assert!(via.starts_with(word), "{via}");
        assert!(via.contains("Everyone on it can read this."), "{via}");
        assert!(needed_height(p) <= ROOM);
        render_full(&ui);
        ui.prompt_drop();
    }
}

#[test]
fn names_that_could_mislead_are_made_plain() {
    let (mut n, mut ui) = rig();
    n.contacts[1].name = Name::try_from("Ev\u{202e}il\u{200b}").unwrap();
    let d = ok(&n, AMELIE, "hi");
    // The app's own name: quotes cannot end the quoted part, hidden characters show.
    ui.prompt_open("Sn\"ake\u{202e}", d, T0);
    let p = ui.prompt_ref().unwrap();
    assert_eq!(p.recipient(), "Ev?il?");
    assert_eq!(p.title(), "\"Sn'ake?\" wants to send");
    ui.prompt_drop();
    // A name with nothing to show.
    n.contacts[1].name = Name::try_from("\u{200b}").unwrap();
    let d = ok(&n, AMELIE, "hi");
    ui.prompt_open("Snake", d, T0);
    assert_eq!(ui.prompt_ref().unwrap().recipient(), "?");
    ui.prompt_drop();
    n.contacts[1].name = Name::new();
    let d = ok(&n, AMELIE, "hi");
    ui.prompt_open("Snake", d, T0);
    assert_eq!(ui.prompt_ref().unwrap().recipient(), "(no name)");
}

#[test]
fn a_long_app_name_is_cut_inside_its_quotes() {
    let (n, mut ui) = rig();
    let d = ok(&n, AMELIE, "hi");
    ui.prompt_open("Snake", d, T0);
    ui.prompt_drop();
    let d = ok(&n, AMELIE, "hi");
    ui.prompt_open(&"W".repeat(60), d, T0);
    let t = ui.prompt_ref().unwrap().title().to_string();
    assert!(t.starts_with("\"W"), "{t}");
    assert!(t.ends_with("...\" wants to send"), "{t}");
    let w = crate::text::width(&crate::text::Face::BodyBold.font(), &t);
    assert!(w <= 304, "{w}");
}

#[test]
fn another_contact_or_channel_with_the_same_name_is_said() {
    let (mut n, _) = rig();
    // A channel that shows the same name as a contact.
    n.channels[3].name = n.contacts[1].name.clone();
    let d = ok(&n, AMELIE, "hi");
    assert!(d.has_twin());
    let d = ok(&n, ConvId::Channel(3), "hi");
    assert!(d.has_twin());
    n.channels[3].name = Name::try_from("Quiet").unwrap();
    assert!(!ok(&n, AMELIE, "hi").has_twin());
    // Another contact, in other letters.
    n.contacts[2].name = Name::try_from("AM\u{e9}LIE").unwrap();
    n.contacts[2].name = Name::try_from("amelie").unwrap();
    n.contacts[1].name = Name::try_from("Amelie").unwrap();
    assert!(ok(&n, AMELIE, "hi").has_twin());
}

#[test]
fn every_page_fits_above_the_buttons() {
    let (mut n, mut ui) = rig();
    n.channels[3].name = n.contacts[1].name.clone();
    n.channels[2].name = n.contacts[1].name.clone();
    let five =
        "WWW WWW WWW WWW WWW WWW WWW\nWWW WWW WWW WWW WWW WWW WWW\nWWW WWW WWW WWW WWW\nb\nc";
    for conv in [AMELIE, PUBLIC, OPS, ConvId::Channel(3)] {
        for text in ["a", "a\nb\nc\nd\ne", five] {
            let Ok(d) = draft(&n, conv, text.as_bytes()) else {
                continue;
            };
            ui.prompt_open("Snake", d, T0);
            let p = ui.prompt_ref().unwrap();
            assert!(p.text_lines().len() <= 5);
            assert!(
                needed_height(p) <= ROOM,
                "{conv:?} {text:?}: {} > {ROOM}",
                needed_height(p)
            );
            render_full(&ui);
            ui.prompt_drop();
        }
    }
}

// ---- the quiet rule ----

#[test]
fn nothing_counts_before_the_page_was_seen() {
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_input(RIGHT, &mut n, T0 + 30_000);
    ui.prompt_input(ENTER, &mut n, T0 + 31_000);
    assert_eq!(sel(&ui), 0);
    assert!(ui.prompt_active());
    // Seen, it counts after the two waits.
    ui.prompt_seen(T0 + 40_000);
    ui.prompt_input(RIGHT, &mut n, T0 + 40_000 + LIT_MS - 1);
    assert_eq!(sel(&ui), 0);
}

#[test]
fn input_counts_after_1500_lit_and_700_quiet_to_the_millisecond() {
    for (at, counts) in [(LIT_MS - 1, false), (LIT_MS, true), (LIT_MS + 1, true)] {
        let (mut n, mut ui) = page(AMELIE, "hi");
        ui.prompt_seen(S);
        ui.prompt_input(RIGHT, &mut n, S + at);
        assert_eq!(sel(&ui) == 1, counts, "at {at}");
    }
    // 700 ms after the last input of any kind, also one that was ignored.
    for (gap, counts) in [(QUIET_MS - 1, false), (QUIET_MS, true)] {
        let (mut n, mut ui) = page(AMELIE, "hi");
        ui.prompt_seen(S);
        ui.prompt_input(LEFT, &mut n, S + LIT_MS + 100); // counts, selects Cancel again
        ui.prompt_input(RIGHT, &mut n, S + LIT_MS + 100 + gap);
        assert_eq!(sel(&ui) == 1, counts, "gap {gap}");
    }
    // The ignored input restarts the quiet time.
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS - 1); // too early
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS); // 1 ms after it
    assert_eq!(sel(&ui), 0);
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS + QUIET_MS - 1);
    assert_eq!(sel(&ui), 0, "the second one restarted it");
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS + 2 * QUIET_MS - 1);
    assert_eq!(sel(&ui), 1);
}

#[test]
fn input_that_waited_only_restarts_the_quiet_time() {
    let (mut n, mut ui, t) = on_send();
    let (x, y) = center(1);
    let late = t + 5_000;
    ui.prompt_input(down(x, y), &mut n, late - 10);
    ui.prompt_ignore(late);
    ui.prompt_input(up(x, y), &mut n, late + 10);
    ui.prompt_input(ENTER, &mut n, late + 10 + QUIET_MS - 1);
    assert_eq!((status(&ui), sent(&n)), (None, 0));
    ui.prompt_input(ENTER, &mut n, late + 10 + 2 * QUIET_MS);
    assert_eq!(sent(&n), 1);
}

#[test]
fn a_held_or_repeated_key_never_sends() {
    let (mut n, mut ui, t) = on_send();
    // Enter held down: it repeats every 100 ms for half a minute.
    let mut now = t + 1;
    while now < t + 30_000 {
        ui.prompt_input(ENTER, &mut n, now);
        now += 100;
    }
    // Enter pressed in a rhythm just under the quiet time.
    for _ in 0..20 {
        ui.prompt_input(ENTER, &mut n, now);
        now += QUIET_MS - 1;
    }
    assert_eq!(sent(&n), 0);
    assert!(ui.prompt_active());
    assert_eq!(ui.prompt_poll(&n, now), None);
    // One press after a quiet time counts.
    now += 1;
    ui.prompt_input(ENTER, &mut n, now);
    assert_eq!(n.bound_pending.len(), 1);
}

#[test]
fn a_held_trackball_click_never_sends() {
    let (mut n, mut ui, t) = on_send();
    for i in 1..200 {
        ui.prompt_input(InputEvent::Click, &mut n, t + i * 50);
    }
    assert_eq!(sent(&n), 0);
}

#[test]
fn cancel_is_what_enter_does_on_a_new_page_and_backspace_always_cancels() {
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    ui.prompt_input(ENTER, &mut n, S + LIT_MS);
    assert_eq!(
        ui.prompt_poll(&n, S + LIT_MS + 1),
        Some(PromptEnd::Cancelled)
    );
    assert!(!ui.prompt_active());
    assert_eq!(sent(&n), 0);

    let (mut n, mut ui, t) = on_send();
    ui.prompt_input(InputEvent::Key(Key::Backspace), &mut n, t + QUIET_MS);
    assert_eq!(ui.prompt_poll(&n, t + QUIET_MS), Some(PromptEnd::Cancelled));
    assert_eq!(sent(&n), 0);
    // Other keys do nothing.
    let (mut n, mut ui, t) = on_send();
    ui.prompt_input(InputEvent::Key(Key::Char(b'y')), &mut n, t + QUIET_MS);
    ui.prompt_input(InputEvent::Key(Key::Other(1)), &mut n, t + 2 * QUIET_MS);
    assert!(ui.prompt_active());
    assert_eq!(sent(&n), 0);
}

#[test]
fn the_page_ends_itself_after_a_minute() {
    let (n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    assert_eq!(ui.prompt_poll(&n, T0 + PROMPT_MS - 1), None);
    assert_eq!(
        ui.prompt_poll(&n, T0 + PROMPT_MS),
        Some(PromptEnd::TimedOut)
    );
    assert!(!ui.prompt_active());
    assert_eq!(ui.prompt_poll(&n, T0 + PROMPT_MS + 1), None);
}

#[test]
fn input_does_not_stretch_the_minute() {
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    let mut now = S;
    while now < T0 + PROMPT_MS - 2_000 {
        now += 3_000;
        ui.prompt_input(InputEvent::Key(Key::Char(b'x')), &mut n, now);
    }
    assert_eq!(
        ui.prompt_poll(&n, T0 + PROMPT_MS),
        Some(PromptEnd::TimedOut)
    );
}

// ---- touch ----

#[test]
fn a_tap_on_a_button_counts_only_after_the_page_is_ready() {
    let (bx, by) = center(1);
    // Early: down and up before.
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    ui.prompt_input(down(bx, by), &mut n, S + 300);
    ui.prompt_input(up(bx, by), &mut n, S + 380);
    assert_eq!(sent(&n), 0);
    assert!(ui.prompt_active());
    // Down early, up when it is ready: the finger began too soon.
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    ui.prompt_input(down(bx, by), &mut n, S + LIT_MS - 50);
    ui.prompt_input(up(bx, by), &mut n, S + LIT_MS + QUIET_MS + 50);
    assert_eq!(sent(&n), 0);
    // A deliberate tap after the quiet time sends.
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    ui.prompt_input(down(bx, by), &mut n, S + LIT_MS);
    ui.prompt_input(up(bx, by), &mut n, S + LIT_MS + 80);
    assert_eq!(n.bound_pending.len(), 1);
}

#[test]
fn a_touch_must_go_down_and_up_on_the_same_button() {
    let (cx, cy) = center(0);
    let (bx, by) = center(1);
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    let t = S + LIT_MS;
    // Down on Cancel, up on Send.
    ui.prompt_input(down(cx, cy), &mut n, t);
    ui.prompt_input(up(bx, by), &mut n, t + 80);
    assert_eq!(sent(&n), 0);
    assert!(ui.prompt_active());
    // Down on Send, slides off, comes back: moving off cancels the touch.
    let t = t + 2 * QUIET_MS;
    ui.prompt_input(down(bx, by), &mut n, t);
    ui.prompt_input(mv(10, 100), &mut n, t + 20);
    ui.prompt_input(mv(bx, by), &mut n, t + 40);
    ui.prompt_input(up(bx, by), &mut n, t + 80);
    assert_eq!(sent(&n), 0);
    // Down on Send, up beside the buttons.
    let t = t + 2 * QUIET_MS;
    ui.prompt_input(down(bx, by), &mut n, t);
    ui.prompt_input(up(bx, by - 60), &mut n, t + 80);
    assert_eq!(sent(&n), 0);
    // A finger held for long is not a tap.
    let t = t + 2 * QUIET_MS;
    ui.prompt_input(down(bx, by), &mut n, t);
    ui.prompt_input(up(bx, by), &mut n, t + 3_000);
    assert_eq!(sent(&n), 0);
}

#[test]
fn a_finger_that_went_down_before_the_page_does_nothing() {
    let (bx, by) = center(1);
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    // Its down went to the app; the page hears moves and the lift.
    ui.prompt_input(mv(bx, by), &mut n, S + LIT_MS + 10);
    ui.prompt_input(up(bx, by), &mut n, S + LIT_MS + QUIET_MS + 800);
    assert_eq!(sent(&n), 0);
    // And a lift on Cancel does not cancel.
    let (cx, cy) = center(0);
    ui.prompt_input(up(cx, cy), &mut n, S + 3 * LIT_MS);
    assert!(ui.prompt_active());
}

#[test]
fn touches_restart_the_quiet_time_too() {
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    let (bx, by) = center(1);
    let t = S + LIT_MS + 1_000;
    ui.prompt_input(mv(5, 5), &mut n, t - 100);
    ui.prompt_input(down(bx, by), &mut n, t);
    ui.prompt_input(up(bx, by), &mut n, t + 80);
    assert_eq!(sent(&n), 0);
}

// ---- the dark screen ----

/// The time the screen of the rig goes dark if nobody touches it, from `from`.
fn dark_after(ui: &Ui, from: u32) -> u32 {
    from + ui.screen_timeout_ms() + 1
}

#[test]
fn a_dark_screen_is_woken_by_input_that_does_nothing_else() {
    let (mut n, mut ui, t) = on_send();
    let dark = dark_after(&ui, t);
    assert_eq!(ui.prompt_poll(&n, dark), None);
    assert!(!ui.screen_on());
    // Enter on a lit Send does not send: it only wakes.
    ui.prompt_input(ENTER, &mut n, dark + 10);
    assert!(ui.screen_on());
    assert_eq!(sent(&n), 0);
    assert!(ui.prompt_active());
    // The page counts as new: painted again, then the two waits.
    ui.prompt_seen(dark + 60);
    ui.prompt_input(ENTER, &mut n, dark + 60 + LIT_MS - 1);
    assert_eq!(sent(&n), 0);
    // Cancel is lit again: Send has to be chosen again.
    assert_eq!(sel(&ui), 0);
    let at = dark + 60 + LIT_MS + QUIET_MS;
    ui.prompt_input(RIGHT, &mut n, at);
    ui.prompt_input(ENTER, &mut n, at + QUIET_MS);
    assert_eq!(n.bound_pending.len(), 1);
}

#[test]
fn input_after_a_wake_is_ignored_until_the_page_is_seen_again() {
    let (mut n, mut ui, t) = on_send();
    let dark = dark_after(&ui, t);
    ui.prompt_poll(&n, dark);
    ui.prompt_input(RIGHT, &mut n, dark + 10);
    // Not seen again: nothing counts however long it takes.
    ui.prompt_input(ENTER, &mut n, dark + 10 + 20_000);
    ui.prompt_input(ENTER, &mut n, dark + 10 + 30_000);
    assert_eq!(sent(&n), 0);
}

#[test]
fn a_screen_that_a_message_lights_makes_the_page_new() {
    let (mut n, mut ui, t) = on_send();
    n.status.ble.connected = false;
    n.put(SettingId::WakeOnMessage, SettingValue::Bool(true));
    ui.sync(&mut n, t);
    assert!(!ui.prompt_unseen());
    let dark = dark_after(&ui, t);
    ui.prompt_poll(&n, dark);
    assert!(!ui.screen_on());
    n.arrive(AMELIE, "Am\u{e9}lie", "hi", SAMPLE_NOW + 1);
    ui.sync(&mut n, dark + 1_000);
    assert!(ui.screen_on() && ui.prompt_active() && ui.prompt_unseen());
    // The user was about to wake the screen, with Send lit.
    ui.prompt_input(ENTER, &mut n, dark + 1_010);
    ui.prompt_seen(dark + 1_050);
    assert!(!ui.prompt_unseen());
    ui.prompt_input(ENTER, &mut n, dark + 1_050 + LIT_MS - 1);
    assert_eq!((status(&ui), sent(&n)), (None, 0));
}

#[test]
fn the_minute_runs_on_in_the_dark() {
    let (mut n, mut ui) = page(AMELIE, "hi");
    ui.prompt_seen(S);
    // Dark long before the minute is over.
    assert_eq!(ui.prompt_poll(&n, T0 + 12_000), None);
    assert!(!ui.screen_on());
    assert_eq!(ui.prompt_poll(&n, T0 + PROMPT_MS - 1), None);
    assert_eq!(
        ui.prompt_poll(&n, T0 + PROMPT_MS),
        Some(PromptEnd::TimedOut)
    );
    // A wake close to the end does not give more time.
    let (mut n2, mut ui2) = page(AMELIE, "hi");
    ui2.prompt_seen(S);
    ui2.prompt_poll(&n2, T0 + 12_000);
    ui2.prompt_input(RIGHT, &mut n2, T0 + PROMPT_MS - 100);
    assert_eq!(
        ui2.prompt_poll(&n2, T0 + PROMPT_MS),
        Some(PromptEnd::TimedOut)
    );
    let _ = &mut n;
}

#[test]
fn a_page_that_opens_on_a_dark_screen_stays_dark() {
    let (n, mut ui) = rig();
    let d = ok(&n, AMELIE, "hi");
    ui.tick(&mut FakeNode::sample(), dark_after(&ui, T0));
    assert!(!ui.screen_on());
    let t = dark_after(&ui, T0) + 5;
    ui.prompt_open("Snake", d, t);
    assert!(!ui.screen_on(), "an app cannot light the screen");
}

#[test]
fn a_touch_that_wakes_the_screen_is_not_a_tap() {
    let (mut n, mut ui, t) = on_send();
    let dark = dark_after(&ui, t);
    ui.prompt_poll(&n, dark);
    let (bx, by) = center(1);
    ui.prompt_input(down(bx, by), &mut n, dark + 5);
    ui.prompt_input(up(bx, by), &mut n, dark + 60);
    assert_eq!(sent(&n), 0);
    assert!(ui.screen_on());
}

#[test]
fn dark_during_the_wait_and_the_result_changes_nothing() {
    let (mut n, mut ui, t) = on_send();
    let press = t + QUIET_MS;
    ui.prompt_input(ENTER, &mut n, press);
    assert_eq!(n.bound_pending.len(), 1);
    n.mesh_step();
    // Dark while the result is up: it still ends, once, as sent.
    let dark = dark_after(&ui, press);
    assert_eq!(ui.prompt_poll(&n, press + 100), None);
    assert!(status(&ui).unwrap().starts_with("Sent to"));
    assert_eq!(ui.prompt_poll(&n, press + 100 + RESULT_MS - 1), None);
    assert_eq!(
        ui.prompt_poll(&n, dark.max(press + 100 + RESULT_MS)),
        Some(PromptEnd::Sent)
    );
}

// ---- drops ----

/// Drops the page at the moment `f` made, and checks that nothing more happens.
fn dropped_at(f: impl Fn(&mut FakeNode, &mut Ui) -> u32, sent_before: bool) {
    let (mut n, mut ui) = page(AMELIE, "hi");
    let t = f(&mut n, &mut ui);
    ui.prompt_drop();
    assert!(!ui.prompt_active());
    assert_eq!(ui.prompt_poll(&n, t + 10), None);
    ui.prompt_input(ENTER, &mut n, t + 5_000);
    ui.prompt_input(RIGHT, &mut n, t + 9_000);
    ui.prompt_seen(t + 9_500);
    assert_eq!(ui.prompt_poll(&n, t + 70_000), None);
    n.mesh_step();
    assert_eq!(n.on_air.len(), usize::from(sent_before));
    assert_eq!(
        n.msgs.iter().filter(|m| m.by_card_app).count(),
        usize::from(sent_before)
    );
    ui.prompt_drop();
    render_full(&ui);
}

#[test]
fn a_drop_at_every_moment_sends_nothing_that_was_not_confirmed() {
    // As opened.
    dropped_at(|_, _| T0, false);
    // Seen, not ready.
    dropped_at(
        |_, ui| {
            ui.prompt_seen(S);
            S + 100
        },
        false,
    );
    // Ready, Cancel lit.
    dropped_at(
        |n, ui| {
            ui.prompt_seen(S);
            ui.prompt_input(RIGHT, n, S + LIT_MS);
            ui.prompt_input(LEFT, n, S + LIT_MS + QUIET_MS);
            S + LIT_MS + QUIET_MS
        },
        false,
    );
    // Send lit, before it is pressed.
    dropped_at(
        |n, ui| {
            ui.prompt_seen(S);
            ui.prompt_input(RIGHT, n, S + LIT_MS);
            S + LIT_MS
        },
        false,
    );
    // A press that did not count.
    dropped_at(
        |n, ui| {
            ui.prompt_seen(S);
            ui.prompt_input(RIGHT, n, S + LIT_MS);
            ui.prompt_input(ENTER, n, S + LIT_MS + 10);
            S + LIT_MS + 10
        },
        false,
    );
    // In the dark.
    dropped_at(
        |n, ui| {
            ui.prompt_seen(S);
            let d = dark_after(ui, T0);
            ui.prompt_poll(n, d);
            d
        },
        false,
    );
    // After Send: the owner confirmed, so the message goes (waiting, then result).
    dropped_at(
        |n, ui| {
            ui.prompt_seen(S);
            ui.prompt_input(RIGHT, n, S + LIT_MS);
            ui.prompt_input(ENTER, n, S + LIT_MS + QUIET_MS);
            S + LIT_MS + QUIET_MS
        },
        true,
    );
    dropped_at(
        |n, ui| {
            ui.prompt_seen(S);
            ui.prompt_input(RIGHT, n, S + LIT_MS);
            ui.prompt_input(ENTER, n, S + LIT_MS + QUIET_MS);
            n.mesh_step();
            ui.prompt_poll(n, S + LIT_MS + QUIET_MS + 50);
            S + LIT_MS + QUIET_MS + 50
        },
        true,
    );
}

#[test]
fn a_page_can_be_opened_again_after_a_drop() {
    let (n, mut ui) = page(AMELIE, "hi");
    ui.prompt_drop();
    let d = ok(&n, PUBLIC, "again");
    ui.prompt_open("Snake", d, T0 + 10);
    assert_eq!(ui.prompt_ref().unwrap().text_lines(), ["again"]);
    // One at a time: a second open leaves the first as it is.
    let d = ok(&n, AMELIE, "other");
    ui.prompt_open("Other", d, T0 + 20);
    assert_eq!(ui.prompt_ref().unwrap().text_lines(), ["again"]);
}

// ---- sending, waiting, results ----

#[test]
fn send_then_wait_then_the_result_then_the_end() {
    let (mut n, mut ui, t) = on_send();
    let press = t + QUIET_MS;
    ui.prompt_input(ENTER, &mut n, press);
    assert_eq!(status(&ui).as_deref(), Some("Sending..."));
    assert_eq!(n.bound_pending.len(), 1);
    let id = n.bound_pending[0].0;
    let m = n.message(id).unwrap();
    assert_eq!(m.delivery, Some(Delivery::Sending));
    assert!(m.by_card_app);
    assert_eq!(ui.prompt_poll(&n, press + 500), None);
    n.mesh_step();
    assert_eq!(ui.prompt_poll(&n, press + 600), None);
    assert_eq!(status(&ui).as_deref(), Some("Sent to Am\u{e9}lie."));
    assert_eq!(ui.prompt_poll(&n, press + 600 + RESULT_MS - 1), None);
    assert_eq!(
        ui.prompt_poll(&n, press + 600 + RESULT_MS),
        Some(PromptEnd::Sent)
    );
    assert!(!ui.prompt_active());
    assert_eq!(n.on_air.len(), 1);
    assert_eq!(n.on_air[0].1, "See you at six.");
    // The detail of the message says an app sent it.
    let m = n.message(id).unwrap();
    assert!(crate::screens::overlay::status_words(&m).ends_with(", app"));
    render_full(&ui);
}

#[test]
fn a_channel_result_names_the_channel() {
    let (mut n, mut ui) = page(PUBLIC, "hello all");
    ui.prompt_seen(S);
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS);
    ui.prompt_input(ENTER, &mut n, S + LIT_MS + QUIET_MS);
    n.mesh_step();
    ui.prompt_poll(&n, S + LIT_MS + QUIET_MS + 10);
    assert_eq!(status(&ui).as_deref(), Some("Sent to Public."));
}

#[test]
fn a_message_that_does_not_leave_is_waiting_and_counts_as_sent() {
    let (mut n, mut ui, t) = on_send();
    let press = t + QUIET_MS;
    ui.prompt_input(ENTER, &mut n, press);
    assert_eq!(ui.prompt_poll(&n, press + WAIT_MS - 1), None);
    assert_eq!(status(&ui).as_deref(), Some("Sending..."));
    assert_eq!(ui.prompt_poll(&n, press + WAIT_MS), None);
    assert_eq!(status(&ui).as_deref(), Some("Waiting to be sent."));
    assert_eq!(
        ui.prompt_poll(&n, press + WAIT_MS + RESULT_MS),
        Some(PromptEnd::Sent)
    );
}

#[test]
fn a_message_that_failed_says_so() {
    let (mut n, mut ui, t) = on_send();
    let press = t + QUIET_MS;
    ui.prompt_input(ENTER, &mut n, press);
    let id = n.bound_pending[0].0;
    n.msgs.iter_mut().find(|m| m.id == id).unwrap().delivery = Some(Delivery::Failed);
    ui.prompt_poll(&n, press + 100);
    assert_eq!(status(&ui).as_deref(), Some("Not sent. Try again later."));
    assert_eq!(
        ui.prompt_poll(&n, press + 100 + RESULT_MS),
        Some(PromptEnd::Failed)
    );
}

#[test]
fn send_bound_failing_is_a_result_not_a_hang() {
    for (e, words) in [
        (SendError::Busy, "Not sent. The radio is busy."),
        (SendError::TxOff, "Not sent. Try again later."),
        (SendError::TableFull, "Not sent. Try again later."),
        (SendError::NotFound, "Not sent. Try again later."),
        (SendError::TooLong, "Not sent. Try again later."),
        (SendError::Empty, "Not sent. Try again later."),
    ] {
        let (mut n, mut ui, t) = on_send();
        n.send_error = Some(e);
        ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
        assert_eq!(status(&ui).as_deref(), Some(words), "{e:?}");
        assert_eq!(sent(&n), 0);
        assert_eq!(
            ui.prompt_poll(&n, t + QUIET_MS + RESULT_MS),
            Some(PromptEnd::Failed)
        );
    }
}

// ---- tables that change while the page is up ----

/// Changes the tables in some way, with the page up.
fn tables_change(change: impl Fn(&mut FakeNode)) {
    // Seen by the poll before anyone presses.
    let (mut n, mut ui, t) = on_send();
    assert_eq!(ui.prompt_poll(&n, t + 50), None);
    assert_eq!(status(&ui), None);
    change(&mut n);
    n.tables_moved();
    assert_eq!(ui.prompt_poll(&n, t + 100), None);
    assert_eq!(
        status(&ui).as_deref(),
        Some("Not sent. The contact list changed.")
    );
    assert_eq!(
        ui.prompt_poll(&n, t + 100 + RESULT_MS),
        Some(PromptEnd::Changed)
    );
    assert_eq!(sent(&n), 0);
    // Pressed before anyone polled.
    let (mut n, mut ui, t) = on_send();
    change(&mut n);
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    assert_eq!(sent(&n), 0, "nothing was queued");
    assert_eq!(
        status(&ui).as_deref(),
        Some("Not sent. The contact list changed.")
    );
    assert_eq!(
        ui.prompt_poll(&n, t + QUIET_MS + RESULT_MS),
        Some(PromptEnd::Changed)
    );
    n.mesh_step();
    assert_eq!(n.on_air.len(), 0);
}

#[test]
fn a_renamed_contact_is_not_sent_to() {
    tables_change(|n| n.contacts[1].name = Name::try_from("Mallory").unwrap());
}

#[test]
fn a_contact_with_another_key_is_not_sent_to() {
    tables_change(|n| n.keys.push((SAMPLE_PREFIX_AMELIE, [0xEE; 32])));
}

#[test]
fn the_tables_are_read_again_only_when_they_moved_and_at_send() {
    let (mut n, mut ui, t) = on_send();
    ui.prompt_poll(&n, t + 10);
    // A node that did not say so: the page does not look, but nothing goes out.
    n.contacts[1].name = Name::try_from("Mallory").unwrap();
    ui.prompt_poll(&n, t + 20);
    assert_eq!(status(&ui), None);
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    assert_eq!(sent(&n), 0);
    assert_eq!(
        status(&ui).as_deref(),
        Some("Not sent. The contact list changed.")
    );
    // A message moves them too, and changes nothing here.
    let (mut n, mut ui, t) = on_send();
    ui.prompt_poll(&n, t + 10);
    n.arrive(AMELIE, "Am\u{e9}lie", "hi", SAMPLE_NOW + 1);
    ui.prompt_poll(&n, t + 20);
    assert_eq!(status(&ui), None);
}

#[test]
fn input_that_waited_keeps_the_screen_on() {
    let (n, mut ui, t) = on_send();
    let dark = dark_after(&ui, t);
    ui.prompt_ignore(dark - 100);
    ui.prompt_poll(&n, dark);
    assert!(ui.screen_on());
    let dark = dark_after(&ui, dark - 100);
    ui.prompt_poll(&n, dark);
    assert!(!ui.screen_on());
    // It does not light a dark one.
    ui.prompt_ignore(dark + 10);
    assert!(!ui.screen_on());
}

#[test]
fn a_contact_that_went_away_is_not_sent_to() {
    tables_change(|n| {
        n.contacts.remove(1);
    });
}

#[test]
fn a_second_contact_with_the_prefix_stops_the_send() {
    tables_change(|n| {
        let mut c = n.contacts[1].clone();
        c.name = Name::try_from("Other").unwrap();
        n.contacts.push(c);
    });
}

#[test]
fn a_new_twin_of_the_name_stops_the_send() {
    tables_change(|n| n.contacts[2].name = n.contacts[1].name.clone());
}

#[test]
fn a_channel_that_changed_its_secret_is_not_sent_to() {
    let (mut n, mut ui) = page(OPS, "hello");
    ui.prompt_seen(S);
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS);
    n.salts.push((2, 9));
    ui.prompt_input(ENTER, &mut n, S + LIT_MS + QUIET_MS);
    assert_eq!(sent(&n), 0);
    assert_eq!(
        status(&ui).as_deref(),
        Some("Not sent. The contact list changed.")
    );
}

#[test]
fn a_node_name_that_grew_cuts_nothing_after_the_owner_confirmed() {
    let (mut n, mut ui) = rig();
    let max = n.max_text_bytes(PUBLIC);
    let t = "a".repeat(max);
    let d = ok(&n, PUBLIC, &t);
    ui.prompt_open("Snake", d, T0);
    ui.prompt_seen(S);
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS);
    n.status.name = Name::try_from("A much longer node name now").unwrap();
    n.touch_status();
    ui.prompt_input(ENTER, &mut n, S + LIT_MS + QUIET_MS);
    assert_eq!(sent(&n), 0);
    assert_eq!(
        status(&ui).as_deref(),
        Some("Not sent. The text no longer fits.")
    );
    assert_eq!(
        ui.prompt_poll(&n, S + LIT_MS + QUIET_MS + RESULT_MS),
        Some(PromptEnd::Changed)
    );
}

#[test]
fn the_mesh_step_fails_a_message_whose_recipient_changed_after_the_queue() {
    let (mut n, mut ui, t) = on_send();
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    assert_eq!(n.bound_pending.len(), 1);
    // Between the page and the mesh step the phone changes the contact.
    n.keys.push((SAMPLE_PREFIX_AMELIE, [0xAB; 32]));
    n.mesh_step();
    assert!(n.on_air.is_empty(), "nothing went on air");
    ui.prompt_poll(&n, t + QUIET_MS + 100);
    assert_eq!(status(&ui).as_deref(), Some("Not sent. Try again later."));
    assert_eq!(
        ui.prompt_poll(&n, t + QUIET_MS + 100 + RESULT_MS),
        Some(PromptEnd::Failed)
    );
}

#[test]
fn tables_that_change_without_touching_the_recipient_do_not_matter() {
    let (mut n, mut ui, t) = on_send();
    n.contacts[3].name = Name::try_from("Someone else").unwrap();
    n.channels[1].name = Name::try_from("#other").unwrap();
    assert_eq!(ui.prompt_poll(&n, t + 100), None);
    assert!(status(&ui).is_none());
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    assert_eq!(n.bound_pending.len(), 1);
}

// ---- painting ----

#[test]
fn every_state_of_the_page_paints() {
    let (mut n, mut ui) = page(AMELIE, "See you at six.");
    render_full(&ui);
    ui.prompt_seen(S);
    ui.tick(&mut n, S);
    render_full(&ui);
    ui.prompt_input(RIGHT, &mut n, S + LIT_MS);
    render_full(&ui);
    ui.prompt_input(ENTER, &mut n, S + LIT_MS + QUIET_MS);
    render_full(&ui);
    n.mesh_step();
    ui.prompt_poll(&n, S + LIT_MS + QUIET_MS + 10);
    render_full(&ui);
    ui.prompt_poll(&n, S + LIT_MS + QUIET_MS + 10 + RESULT_MS);
    render_full(&ui);
}

#[test]
fn the_deadline_names_the_next_thing_to_wait_for() {
    let (mut n, mut ui) = page(AMELIE, "hi");
    // Not seen: only the minute.
    assert_eq!(ui.prompt_deadline(), Some(T0 + PROMPT_MS));
    ui.prompt_seen(S);
    ui.prompt_input(InputEvent::Key(Key::Char(b'x')), &mut n, S + 100);
    assert_eq!(ui.prompt_deadline(), Some(S + LIT_MS));
    assert_eq!(ui.prompt_poll(&n, S + LIT_MS), None);
}

// ---- the fixes of the review ----

#[test]
fn a_change_seen_while_asking_is_its_own_end_and_counts_like_a_refusal() {
    // A contact renamed itself while it was the recipient.
    let (mut n, mut ui, t) = on_send();
    n.contacts[1].name = Name::try_from("Mallory").unwrap();
    ui.prompt_poll(&n, t + 100);
    assert_eq!(
        ui.prompt_poll(&n, t + 100 + RESULT_MS),
        Some(PromptEnd::Changed)
    );
    // A known contact takes the recipient's name.
    let (mut n, mut ui, t) = on_send();
    n.contacts[2].name = n.contacts[1].name.clone();
    ui.prompt_poll(&n, t + 100);
    assert_eq!(
        ui.prompt_poll(&n, t + 100 + RESULT_MS),
        Some(PromptEnd::Changed)
    );
    // Pressed Send into a changed table.
    let (mut n, mut ui, t) = on_send();
    n.contacts[1].name = Name::try_from("Mallory").unwrap();
    ui.prompt_input(ENTER, &mut n, t + QUIET_MS);
    assert_eq!(
        ui.prompt_poll(&n, t + QUIET_MS + RESULT_MS),
        Some(PromptEnd::Changed)
    );
    // The gate: the count stays and the wait begins (see the api tests for three in a row).
    let mut g = em_appkit::send_gate::SendGate::new();
    g.ended(false, 1000);
    assert!(g.ask(1001).is_err());
}

#[test]
fn a_stranger_s_message_that_lights_a_dark_screen_does_not_let_enter_send() {
    let (mut n, mut ui, t) = on_send();
    // No phone is connected: a message lights the screen.
    n.status.ble.connected = false;
    n.touch_status();
    ui.sync(&mut n, t + 10);
    let dark = dark_after(&ui, t + 10);
    ui.prompt_poll(&n, dark);
    assert!(!ui.screen_on());
    // A message arrives: the screen lights by itself, not by the page's input.
    n.arrive(AMELIE, "Amelie", "hi there", SAMPLE_NOW);
    ui.sync(&mut n, dark + 100);
    assert!(ui.screen_on(), "the message lit the screen");
    assert_eq!(sel(&ui), 0, "Cancel is lit again");
    // The first Enter, and the ones after it, do not send.
    ui.prompt_input(ENTER, &mut n, dark + 150);
    ui.prompt_input(ENTER, &mut n, dark + 1_000);
    ui.prompt_input(RIGHT, &mut n, dark + 2_000);
    ui.prompt_input(ENTER, &mut n, dark + 3_000);
    assert_eq!(sent(&n), 0);
    // A page not seen again stays asleep; seen, it needs both waits.
    ui.prompt_seen(dark + 4_000);
    ui.prompt_input(RIGHT, &mut n, dark + 4_000 + LIT_MS - 1);
    assert_eq!(sel(&ui), 0);
    ui.prompt_input(RIGHT, &mut n, dark + 4_000 + LIT_MS + QUIET_MS);
    assert_eq!(sel(&ui), 1);
}

#[test]
fn a_panel_that_is_dark_cannot_see_the_page() {
    let (n, mut ui, t) = on_send();
    let dark = dark_after(&ui, t);
    ui.prompt_poll(&n, dark);
    ui.prompt_seen(dark + 10);
    assert!(ui.prompt_unseen());
    // Painted on a dark panel: it does not count as lit.
    let mut n = n;
    ui.prompt_input(ENTER, &mut n, dark + 10 + 20_000);
    assert_eq!(sent(&n), 0);
}

#[test]
fn too_big_and_off_do_not_tell_whether_a_chat_exists() {
    let mut n = FakeNode::sample();
    let none = ConvId::Dm([9, 9, 9, 9, 9, 9]);
    let none_ch = ConvId::Channel(9);
    let long = "a".repeat(161);
    let lines = "a\nb\nc\nd\ne\nf";
    for conv in [AMELIE, none, PUBLIC, none_ch] {
        assert_eq!(
            draft(&n, conv, long.as_bytes()).err(),
            Some(DraftErr::TooBig)
        );
        assert_eq!(
            draft(&n, conv, lines.as_bytes()).err(),
            Some(DraftErr::TooBig)
        );
    }
    n.status.radio.state = RadioState::TxOff;
    n.touch_status();
    for conv in [AMELIE, none, PUBLIC, none_ch] {
        assert_eq!(draft(&n, conv, b"hi").err(), Some(DraftErr::Off));
    }
}

#[test]
fn look_alike_names_count_as_twins() {
    let (mut n, _) = rig();
    let set = |n: &mut FakeNode, name: &str| {
        n.contacts[2].name = Name::try_from(name).unwrap();
    };
    n.contacts[1].name = Name::try_from("Am\u{e9}lie").unwrap();
    for twin in [
        "Am\u{e9}lie ",
        " Am\u{e9}lie",
        "AM\u{c9}LIE",
        "Am\u{e9}lie\u{a0}",
        "\u{a0}Am\u{e9}lie",
    ] {
        set(&mut n, twin);
        assert!(ok(&n, AMELIE, "hi").has_twin(), "{twin:?}");
    }
    set(&mut n, "Am\u{e9}lia");
    assert!(!ok(&n, AMELIE, "hi").has_twin());
    // Runs of spaces of any kind inside a name.
    n.contacts[1].name = Name::try_from("Ana Ruiz").unwrap();
    for twin in ["Ana  Ruiz", "Ana\u{a0}Ruiz", "Ana \u{a0} Ruiz", "ana ruiz"] {
        set(&mut n, twin);
        assert!(ok(&n, AMELIE, "hi").has_twin(), "{twin:?}");
    }
    set(&mut n, "AnaRuiz");
    assert!(!ok(&n, AMELIE, "hi").has_twin());
    // Characters without a picture all look alike.
    n.contacts[1].name = Name::try_from("\u{4e2d}\u{6587}A").unwrap();
    set(&mut n, "\u{65e5}\u{672c}A");
    assert!(ok(&n, AMELIE, "hi").has_twin());
    // Hidden characters show as `?`, which makes these the same.
    n.contacts[1].name = Name::try_from("Eve\u{200b}").unwrap();
    set(&mut n, "Eve\u{202e}");
    assert!(ok(&n, AMELIE, "hi").has_twin());
    // Names that are the same up to where the row cuts them.
    let long = "W".repeat(24);
    n.contacts[1].name = Name::try_from(long.as_str()).unwrap();
    set(&mut n, &(long.clone() + "WWWW"));
    assert!(ok(&n, AMELIE, "hi").has_twin());
    set(&mut n, "WWW");
    assert!(!ok(&n, AMELIE, "hi").has_twin());
}

#[test]
fn an_app_that_reads_and_sends_says_what_that_means() {
    use crate::screens::card_apps::{READ_AND_SEND, combo_lines};
    use em_appkit::cfg::Perms;
    assert_eq!(
        READ_AND_SEND,
        "A message it offers can contain what it read."
    );
    let says = |p: Perms| combo_lines(p).iter().any(|c| c.0 == READ_AND_SEND);
    assert!(says(Perms::MSG_READ.with(Perms::MSG_SEND)));
    assert!(!says(Perms::MSG_READ));
    assert!(!says(Perms::MSG_SEND));
    assert!(!says(Perms::CONTACTS.with(Perms::MSG_SEND)));
}
