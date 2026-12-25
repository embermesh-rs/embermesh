//! Tests of a running app's side of the UI: the page about its end, the input and the timeout
//! while it runs, and the drawing of its text.

use std::string::String;
use std::sync::Arc;
use std::vec;

use em_lua::host::Event;
use em_lua::std_run::{Options, Script, run};
use em_lua::vm::{End, Permissions, Source, StopFlag};

use crate::app::app_page::{AFTER_APP_MS, AppEnd, EndCause, Shown, draw_app_text};
use crate::app::{SCREEN_TIMEOUT_MS, Screen, Section, Ui};
use crate::geom::{HEIGHT, Rect, WIDTH};
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{ConvId, SettingId};
use crate::screens::settings::Page;
use crate::sim::*;
use crate::sim_app::{SAMPLE, play, sample_error};

const T: u32 = 4000;

/// On the Apps list, where an app is started.
fn on_apps(n: &mut FakeNode) -> Ui {
    let mut ui = booted(n);
    key(&mut ui, n, b'a', T);
    let _ = ui.take_dirty();
    ui
}

#[test]
fn how_to_close_an_app_fits_its_line() {
    let font = crate::text::Face::Small.font();
    let hint = crate::app::app_page::HINT_HOLD;
    assert!(hint.contains("trackball") && hint.contains("Shift+$"));
    assert!(crate::text::width(&font, hint) <= 304, "it is cut off");
}

#[test]
fn a_quiet_end_repaints_everything_and_shows_no_page() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let before = render_full(&ui);
    ui.app_front_ended("Game", AppEnd::Quiet, T);
    assert!(!ui.app_page_open());
    assert_eq!(ui.take_dirty().pixels(), Rect::SCREEN.area());
    assert!(render_full(&ui) == before);
}

#[test]
fn any_input_closes_the_page_and_does_nothing_else() {
    let mut n = FakeNode::sample();
    for ev in [
        InputEvent::Key(Key::Enter),
        InputEvent::Key(Key::Char(b'q')),
        InputEvent::Key(Key::Backspace),
        InputEvent::Click,
        InputEvent::Ball { dx: -1, dy: 0 },
    ] {
        let mut ui = on_apps(&mut n);
        let before = render_full(&ui);
        ui.app_front_ended("Game", AppEnd::Error("main.lua:3: no"), T);
        assert!(ui.app_page_open());
        assert!(render_full(&ui) != before);
        ui.input(ev, &mut n, T + 500);
        assert!(!ui.app_page_open() && !ui.shade_open(), "{ev:?}");
        assert_eq!(ui.screen(), Screen::Section(Section::Apps), "{ev:?}");
        assert!(render_full(&ui) == before, "{ev:?}");
    }
}

#[test]
fn a_touch_closes_the_page_and_its_lift_does_nothing() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    ui.app_front_ended("Game", AppEnd::Error("x"), T);
    // A finger that was down when the app ended: its lift is not for the page.
    touch(&mut ui, &mut n, 20, 30, TouchPhase::Move, T + 400);
    touch(&mut ui, &mut n, 20, 30, TouchPhase::Up, T + 500);
    assert!(ui.app_page_open());
    // On the "Home" back target.
    tap(&mut ui, &mut n, 20, 30, T + 1000);
    assert!(!ui.app_page_open());
    assert_eq!(ui.screen(), Screen::Section(Section::Apps));
    tap(&mut ui, &mut n, 20, 30, T + 3000);
    assert_eq!(ui.screen(), Screen::Home, "the next tap acts");
}

#[test]
fn the_page_marks_the_apps_own_words() {
    // An app cannot make its error look like the device's word: the same text is not the same page.
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let text = EndCause::TooLong.text();
    ui.app_front_ended("Game", AppEnd::Error(text), T);
    let own = render_full(&ui);
    ui.app_front_ended("Game", AppEnd::Cause(EndCause::TooLong), T);
    let device = render_full(&ui);
    assert!(own != device);
    ui.app_not_opened("Game", text, T);
    assert!(render_full(&ui) != device);
}

#[test]
fn the_page_takes_any_text() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let long = "wörd ".repeat(400);
    let one = "x".repeat(5000);
    let place = std::format!("{}.lua:12: {long}", "a/".repeat(200));
    for text in [
        "",
        ":",
        "::",
        "main.lua:",
        "main.lua:12",
        "main.lua:12:",
        "main.lua:123456789: x",
        "a\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\nb",
        "\0\r\t\u{1b}[31m",
        &long,
        &one,
        &place,
    ] {
        for name in ["", "Game", &long] {
            ui.app_front_ended(name, AppEnd::Error(text), T);
            let full = render_full(&ui);
            assert!(full == render_via_strips(&ui, crate::STRIP_PIXELS));
            // The hint under it is never drawn over.
            ui.app_front_ended(name, AppEnd::Error("short"), T);
            let hint = usize::from(crate::theme::HINT.y) * usize::from(WIDTH) * 2;
            assert!(full[hint..] == render_full(&ui)[hint..], "{text:?}");
        }
    }
}

#[test]
fn the_line_of_an_error_is_shown() {
    let e = sample_error();
    assert_eq!(
        e,
        "main.lua:23: attempt to perform arithmetic on a nil value (global 'bonus')"
    );
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let mut page = |text: &str| {
        ui.app_front_ended("Game", AppEnd::Error(text), T);
        render_full(&ui)
    };
    assert!(page("main.lua:25: x") != page("main.lua:26: x"));
    assert!(page("main.lua:25: x") != page("main.lua:25: y"));
    assert!(page("main.lua:25: x") != page("util.lua:25: x"));
}

#[test]
fn input_for_an_app_keeps_the_screen_on() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let mut now = T;
    for _ in 0..5 {
        now += SCREEN_TIMEOUT_MS - 1000;
        assert!(ui.app_input(&mut n, now), "for the app");
        assert!(ui.screen_on());
    }
    // Without it the screen goes off under the app, and the input that wakes it is not the app's.
    now += SCREEN_TIMEOUT_MS + 1;
    ui.tick(&mut n, now);
    assert!(!ui.screen_on());
    assert!(!ui.app_input(&mut n, now + 1000));
    assert!(ui.screen_on());
    assert!(ui.app_input(&mut n, now + 1100));
    // Also when the timeout itself was not noticed before the input.
    assert!(!ui.app_input(&mut n, now + 1100 + SCREEN_TIMEOUT_MS + 1));
}

#[test]
fn the_end_of_an_app_restarts_the_timeout_but_lights_no_dark_screen() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let end = T + SCREEN_TIMEOUT_MS - 1;
    ui.app_front_ended("Game", AppEnd::Error("x"), end);
    ui.tick(&mut n, end + SCREEN_TIMEOUT_MS - 1);
    assert!(ui.screen_on());
    let dark = end + SCREEN_TIMEOUT_MS + 1;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on());
    ui.app_front_ended("Game", AppEnd::Error("y"), dark + 5000);
    assert!(!ui.screen_on());
    // The key that wakes the screen shows the page; the next one closes it.
    ui.input(InputEvent::Click, &mut n, dark + 6000);
    assert!(ui.screen_on() && ui.app_page_open());
    ui.input(InputEvent::Click, &mut n, dark + 7000);
    assert!(!ui.app_page_open());
}

/// Whether the pixel differs between two pictures.
fn changed(a: &[u8], b: &[u8], x: u16, y: u16) -> bool {
    let i = (usize::from(y) * usize::from(WIDTH) + usize::from(x)) * 2;
    a[i..i + 2] != b[i..i + 2]
}

#[test]
fn text_changes_only_the_region_it_reports() {
    let before = vec![0u8; usize::from(WIDTH) * usize::from(HEIGHT) * 2];
    let wide = "fjÅg|".repeat(40);
    for s in ["j", "f", "Ågjpq|", "W\u{301}", "\u{1F980}", "a\nb", &wide] {
        for (x, y) in [
            (10, 10),
            (0, 0),
            (-7, -9),
            (310, 230),
            (-200, 100),
            (319, 239),
        ] {
            let mut pic = before.clone();
            let r = draw_app_text(&mut pic, x, y, s, 0xFFFF);
            for (px, py) in (0..HEIGHT).flat_map(|py| (0..WIDTH).map(move |px| (px, py))) {
                if changed(&before, &pic, px, py) {
                    let inside = r.is_some_and(|r| r.contains(px.into(), py.into()));
                    assert!(inside, "{s:?} at {x},{y}: {px},{py} outside {r:?}");
                }
            }
        }
    }
}

#[test]
fn text_anywhere_and_of_any_size_is_safe() {
    let mut pic = vec![0u8; usize::from(WIDTH) * usize::from(HEIGHT) * 2];
    let edges = [i32::MIN, i32::MIN + 1, -1, 0, 1, i32::MAX - 1, i32::MAX];
    let long: String = "aé\u{1F980}\n".repeat(20_000);
    for x in edges {
        for y in edges {
            for s in ["", "\0", "text\u{1F980}", &long] {
                let r = draw_app_text(&mut pic, x, y, s, 0x1234);
                let on = |r: Rect| r.right() <= u32::from(WIDTH) && r.bottom() <= u32::from(HEIGHT);
                assert!(r.is_none_or(|r| on(r) && !r.is_empty()), "{x},{y}: {r:?}");
            }
        }
    }
    assert_eq!(draw_app_text(&mut pic, 5, 5, "", 1), None);
    assert_eq!(draw_app_text(&mut pic, 5, 300, "x", 1), None, "below");
    // A picture that is too short is drawn as far as it goes.
    assert!(draw_app_text(&mut [], 5, 5, "x", 1).is_some());
}

#[test]
fn the_sample_app_draws_and_ends() {
    let (first, end) = play(SAMPLE, &[]);
    assert_eq!(end, End::Stopped, "it waits for input");
    let (moved, _) = play(SAMPLE, &[Event::Ball { dx: 1, dy: 0 }]);
    assert!(first != moved);
    let (_, end) = play(SAMPLE, &[Event::Key(b'q'), Event::Click]);
    assert_eq!(end, End::Finished);
}

/// An app has the screen over an open chat, whose newest message is in view.
fn app_over_a_chat(n: &mut FakeNode) -> (Ui, ConvId) {
    let mut ui = booted(n);
    open_bjorn(&mut ui, n, T);
    let conv = ui.open_conversation().expect("a chat");
    assert!(ui.app_may_open(), "reading is not entering");
    ui.app_started("Game", Shown::plain(), T);
    (ui, conv)
}

fn unread(n: &FakeNode, conv: ConvId) -> u16 {
    let conv = n.convs.iter().find(|c| c.id == conv);
    conv.map_or(0, |c| c.unread)
}

#[test]
fn a_message_under_an_app_stays_unread_until_the_chat_is_seen() {
    let mut n = FakeNode::sample();
    let (mut ui, conv) = app_over_a_chat(&mut n);
    let before = unread(&n, conv);
    n.arrive(conv, "Bjorn", "hello", 1);
    ui.sync(&mut n, T + 10);
    ui.tick(&mut n, T + 20);
    assert_eq!(unread(&n, conv), before + 1);
    // Not when the screen goes dark and lights again under the app either.
    let dark = T + SCREEN_TIMEOUT_MS + 1000;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on());
    assert!(!ui.app_input(&mut n, dark + 1));
    assert_eq!(unread(&n, conv), before + 1);
    // The page about the app's end lies over the chat too.
    ui.app_front_ended("Game", AppEnd::Error("x"), dark + 100);
    n.arrive(conv, "Bjorn", "still there?", 2);
    ui.sync(&mut n, dark + 110);
    assert_eq!(unread(&n, conv), before + 2);
    ui.seen_after_app(dark + 120);
    ui.input(InputEvent::Click, &mut n, dark + 200);
    assert_eq!(unread(&n, conv), before + 2, "too early to close the page");
    ui.input(InputEvent::Click, &mut n, dark + 120 + AFTER_APP_MS);
    assert_eq!(unread(&n, conv), 0, "now it is seen");
}

#[test]
fn a_key_that_closes_an_app_on_a_dark_screen_only_lights_it() {
    let mut n = FakeNode::sample();
    let (mut ui, conv) = app_over_a_chat(&mut n);
    n.arrive(conv, "Bjorn", "hello", 1);
    ui.sync(&mut n, T + 10);
    let before = unread(&n, conv);
    let dark = T + SCREEN_TIMEOUT_MS + 1000;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on());
    // As the device does it: the key is an input of the user's, and then the app has ended.
    assert!(!ui.app_input(&mut n, dark + 1), "not for the app");
    ui.app_front_ended("Game", AppEnd::Quiet, dark + 2);
    assert!(ui.screen_on());
    assert_eq!(unread(&n, conv), before, "nobody has seen the chat yet");
    // What is typed on is ignored for a moment, as after any app.
    let shown = ui.screen();
    ui.seen_after_app(dark + 100);
    ui.input(InputEvent::Click, &mut n, dark + 200);
    assert_eq!(ui.screen(), shown);
}

#[test]
fn after_a_quiet_end_the_chat_is_read_at_the_next_tick() {
    let mut n = FakeNode::sample();
    let (mut ui, conv) = app_over_a_chat(&mut n);
    n.arrive(conv, "Bjorn", "hello", 1);
    ui.sync(&mut n, T + 10);
    ui.app_front_ended("Game", AppEnd::Quiet, T + 20);
    assert!(unread(&n, conv) > 0);
    ui.tick(&mut n, T + 30);
    assert_eq!(unread(&n, conv), 0);
}

#[test]
fn a_toast_waits_until_the_app_is_gone() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    ui.app_started("Game", Shown::plain(), T);
    let page = render_full(&ui);
    n.arrive(ConvId::Channel(0), "Bjorn", "hello", 1);
    ui.sync(&mut n, T + 10);
    assert!(
        render_full(&ui) == page,
        "nothing is drawn over the app's page"
    );
    // Long after it would have gone, and it asks for no turn of its own.
    for i in 1..10 {
        ui.tick(&mut n, T + i * 5_000);
        let next = ui.next_deadline().expect("the screen's timeout");
        assert!(next.wrapping_sub(T + i * 5_000) as i32 > 0, "{i}");
    }
    assert!(ui.toast_open());
    let end = T + 50_000;
    ui.app_front_ended("Game", AppEnd::Quiet, end);
    ui.tick(&mut n, end + 1000);
    assert!(ui.toast_open(), "its time starts now");
    ui.tick(&mut n, end + crate::screens::overlay::TOAST_MS + 1);
    assert!(!ui.toast_open());
}

#[test]
fn a_held_button_is_let_go() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Display, SettingId::ScreenTimeout, T);
    let (x, y) = (0..WIDTH)
        .step_by(4)
        .flat_map(|x| (20..HEIGHT).step_by(4).map(move |y| (x, y)))
        .find(|&(x, y)| {
            touch(&mut ui, &mut n, x, y, TouchPhase::Down, T + 5000);
            ui.hold_ref().is_some()
        })
        .expect("a button that repeats");
    touch(&mut ui, &mut n, x, y, TouchPhase::Down, T + 6000);
    assert!(ui.hold_ref().is_some());
    ui.app_started("Game", Shown::plain(), T + 6100);
    assert!(ui.hold_ref().is_none());
    ui.app_front_ended("Game", AppEnd::Quiet, T + 7000);
    let before = render_full(&ui);
    ui.tick(&mut n, T + 9000);
    // The finger that was down all the time moves and lifts: not a tap.
    touch(&mut ui, &mut n, x, y, TouchPhase::Move, T + 9010);
    touch(&mut ui, &mut n, x, y, TouchPhase::Up, T + 9020);
    assert!(render_full(&ui) == before);
}

#[test]
fn no_app_opens_while_the_user_enters_something() {
    let mut n = FakeNode::sample();
    assert!(on_apps(&mut n).app_may_open());
    // The PIN, and the name.
    let ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, T);
    assert!(ui.editor().is_some() && !ui.app_may_open());
    // A message being written, also after the focus left it.
    let mut ui = booted(&mut n);
    open_bjorn(&mut ui, &mut n, T);
    assert!(ui.app_may_open());
    type_str(&mut ui, &mut n, "hi", T);
    assert!(!ui.app_may_open());
    // A quick reply on Home.
    let ui = (2..5).find_map(|downs| {
        let mut ui = booted(&mut n);
        for _ in 0..downs {
            ball(&mut ui, &mut n, 0, 1, T);
        }
        type_str(&mut ui, &mut n, "x", T);
        ui.quick_reply_target().is_some().then_some(ui)
    });
    assert!(!ui.expect("a message to answer").app_may_open());
    // A filter in the list on the screen.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'o', T);
    assert!(ui.app_may_open());
    type_str(&mut ui, &mut n, "zz", T);
    assert!(!ui.app_may_open());
    // A sheet, the passphrase page, the splash, and another app.
    let mut ui = booted(&mut n);
    key(&mut ui, &mut n, b'r', T);
    key(&mut ui, &mut n, 13, T);
    assert!(ui.sheet_open() && !ui.app_may_open());
    let (_, ui) = passphrase_page();
    assert!(ui.passphrase_open() && !ui.app_may_open());
    assert!(!Ui::new().app_may_open());
    let mut ui = on_apps(&mut n);
    ui.app_started("Game", Shown::plain(), T);
    assert!(!ui.app_may_open());
}

#[test]
fn the_user_reads_about_damaged_data_after_the_app() {
    let mut n = FakeNode::sample();
    let mut ui = booted(&mut n);
    ui.app_started("Game", Shown::plain(), T);
    let running = render_full(&ui);
    ui.app_data_damaged(T);
    assert!(render_full(&ui) == running, "not over the app's page");
    ui.tick(&mut n, T + 50_000);
    ui.app_front_ended("Game", AppEnd::Quiet, T + 60_000);
    ui.sync(&mut n, T + 60_000);
    assert!(ui.toast_open());
    // As wide as a toast without a button: nothing of it is cut off.
    let (title, text) = crate::app::app_page::DAMAGED;
    let width = |f: crate::text::Face, s| crate::text::width(&f.font(), s);
    let title = width(crate::text::Face::BodyBold, title);
    assert!(title <= 200 && title + 8 + width(crate::text::Face::Small, text) <= 300);
}

#[test]
fn being_put_off_does_not_get_in_the_way() {
    let mut n = FakeNode::sample();
    let mut ui = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, T);
    ui.app_put_off(T + 10);
    assert!(ui.toast_open() && ui.editor().is_some() && !ui.app_page_open());
    let mut plain = open_setting(&mut n, Page::Bluetooth, SettingId::BlePin, T);
    for ui in [&mut ui, &mut plain] {
        type_str(ui, &mut n, "12", T + 20);
        ui.tick(&mut n, T + 60_000 - 1);
    }
    assert!(render_full(&ui) == render_full(&plain), "every key arrived");
}

#[test]
fn the_ui_asks_an_app_to_go_only_for_what_cannot_wait() {
    let mut n = FakeNode::with_update();
    let mut ui = booted(&mut n);
    ui.app_started("Game", Shown::plain(), T);
    n.arrive(ConvId::Channel(0), "Bjorn", "hello", 1);
    ui.sync(&mut n, T + 1);
    assert!(!ui.app_must_yield());
    n.set_update(|v| {
        v.state = crate::update::UpdateState::AwaitDecision(crate::sim_fw::unsigned_image());
    });
    ui.sync(&mut n, T + 2);
    assert!(ui.app_must_yield());
    ui.app_front_ended("Game", AppEnd::Cause(EndCause::TooLong), T + 3);
    assert!(ui.fw_sheet_open(), "the decision is over the page");
    // The words of a backup, which the node hands over once.
    let (_, ui) = passphrase_page();
    assert!(ui.app_must_yield());
}

#[test]
fn the_apps_page_shows_nothing_of_what_was_open() {
    let mut n = FakeNode::sample();
    let mut a = on_apps(&mut n);
    let mut b = booted(&mut n);
    open_bjorn(&mut b, &mut n, T);
    a.app_started("Game", Shown::plain(), T);
    b.app_started("Game", Shown::plain(), T);
    assert!(render_full(&a) == render_full(&b));
    assert!(render_full(&a) == render_via_strips(&a, crate::STRIP_PIXELS));
}

#[test]
fn a_name_cannot_end_its_quotes() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    let mut page = |name: &str| {
        ui.app_started(name, Shown::plain(), T);
        render_full(&ui)
    };
    assert!(page("a\" is safe") == page("a' is safe"));
}

#[test]
fn an_app_that_may_not_have_the_screen_never_draws() {
    let source = "
        local calls = {
          function() gfx.clear(0xFFFF) end,
          function() gfx.rect(0, 0, 320, 20, 0xFFFF) end,
          function() gfx.line(0, 0, 319, 0, 0xFFFF) end,
          function() gfx.pixel(1, 1, 0xFFFF) end,
          function() gfx.text(0, 0, 'EmberMesh', 0xFFFF) end,
          function() gfx.blit(0, 0, 1, 1, '\\xff\\xff') end,
          function() gfx.present() end,
        }
        for _, f in ipairs(calls) do assert(not pcall(f)) end
        for name, f in pairs(gfx) do
          if type(f) == 'function' then pcall(f, 0, 0, 320, 20, 0xFFFF) end
        end
        input.on(function() pcall(gfx.present) end)";
    let stop = Arc::new(StopFlag::new());
    let mut host = Script::new(&stop);
    let at = host.now + 100;
    host.events = [(at, Event::Redraw), (at, Event::Click)].into();
    let main = Source {
        name: "main.lua",
        text: source.as_bytes(),
    };
    let options = Options {
        permissions: Permissions { fullscreen: false },
        ..Options::default()
    };
    let ran = run(&[main], &options, &stop, host).expect("it loads");
    assert_eq!(ran.end, End::Stopped, "it waited for input");
    assert_eq!(ran.host.presents, 0);
    assert!(ran.host.drawn.is_empty() && ran.host.shown.is_empty());
}

#[test]
fn what_is_typed_into_an_app_that_ends_does_nothing() {
    for end in [AppEnd::Quiet, AppEnd::Error("x")] {
        let mut n = FakeNode::sample();
        let mut ui = on_apps(&mut n);
        ui.app_started("Game", Shown::plain(), T);
        n.arrive(ConvId::Channel(0), "Bjorn", "hello", 1);
        ui.sync(&mut n, T + 10);
        let at = T + 1000;
        ui.app_front_ended("Game", end, at);
        ui.tick(&mut n, at);
        let page = render_full(&ui);
        let every = [
            InputEvent::Key(Key::Enter),
            InputEvent::Key(Key::Char(b'q')),
            InputEvent::Key(Key::Backspace),
            InputEvent::Click,
            InputEvent::Ball { dx: 0, dy: 1 },
        ];
        // However long it takes until the UI is seen, and then for this long.
        let seen = at + 900;
        let times = [at, at + 800, seen, seen + 1, seen + AFTER_APP_MS - 1];
        for (i, now) in times.into_iter().enumerate() {
            // Only the first call counts.
            if now >= seen {
                ui.seen_after_app(now);
            }
            for ev in every {
                ui.input(ev, &mut n, now);
            }
            tap(&mut ui, &mut n, 100, 30, now);
            assert!(render_full(&ui) == page, "{i}");
        }
        assert!(ui.toast_open() && ui.open_conversation().is_none());
        assert!(n.sent.is_empty());
        // Then the input counts again.
        let was_page = ui.app_page_open();
        key(&mut ui, &mut n, b'x', seen + AFTER_APP_MS + 700);
        assert!(!ui.app_page_open());
        assert_eq!(ui.toast_open(), was_page, "it went to what is on top");
    }
}

#[test]
fn what_is_held_when_the_time_ends_does_not_act() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    ui.app_started("Game", Shown::plain(), T);
    n.arrive(ConvId::Channel(0), "Bjorn", "hello", 1);
    ui.sync(&mut n, T + 10);
    ui.app_front_ended("Game", AppEnd::Quiet, T + 1000);
    ui.seen_after_app(T + 1000);
    let end = T + 1000 + AFTER_APP_MS;
    // A finger on the toast, from within the time until after it.
    touch(&mut ui, &mut n, 100, 30, TouchPhase::Down, end - 100);
    // And Enter, which the keyboard repeats.
    for now in (end - 600..end + 800).step_by(100) {
        key(&mut ui, &mut n, 13, now);
        touch(&mut ui, &mut n, 100, 30, TouchPhase::Move, now);
        assert!(ui.open_conversation().is_none() && ui.hold_ref().is_none());
    }
    touch(&mut ui, &mut n, 100, 30, TouchPhase::Up, end + 800);
    assert!(ui.toast_open() && ui.open_conversation().is_none());
    // Let go and pressed again.
    key(&mut ui, &mut n, 13, end + 1500);
    assert_eq!(ui.open_conversation(), Some(ConvId::Channel(0)));
}

#[test]
fn the_time_after_an_app_begins_when_the_user_sees_the_ui() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    ui.app_started("Game", Shown::plain(), T);
    let dark = T + SCREEN_TIMEOUT_MS + 1;
    ui.tick(&mut n, dark);
    assert!(!ui.screen_on());
    ui.app_front_ended("Game", AppEnd::Error("x"), dark + 10);
    // The first key lights the screen, however late; the next ones come too early.
    let lit = dark + 60_000;
    key(&mut ui, &mut n, b'a', lit);
    assert!(ui.screen_on() && ui.app_page_open());
    ui.seen_after_app(lit + 200);
    key(&mut ui, &mut n, b'b', lit + 200 + AFTER_APP_MS - 1);
    assert!(ui.app_page_open());
    key(&mut ui, &mut n, b'c', lit + 200 + AFTER_APP_MS);
    assert!(!ui.app_page_open());
}

#[test]
fn an_app_that_did_not_open_takes_no_input_from_the_ui() {
    let mut n = FakeNode::sample();
    let mut ui = on_apps(&mut n);
    ui.app_not_opened("Game", "no", T + 10);
    key(&mut ui, &mut n, b'x', T + 20);
    assert!(!ui.app_page_open());
    assert_eq!(ui.ignored_after_app(), 0);
    // The next app gets its input at once, also right after another one.
    ui.app_started("Game", Shown::plain(), T + 30);
    ui.app_front_ended("Game", AppEnd::Quiet, T + 40);
    ui.app_started("Game", Shown::plain(), T + 50);
    assert!(ui.app_input(&mut n, T + 60));
    assert_eq!(ui.ignored_after_app(), 0);
}

#[test]
fn a_chat_that_another_ones_message_lights_is_not_read() {
    for with_app in [false, true] {
        let mut n = FakeNode::sample();
        let (mut ui, conv) = app_over_a_chat(&mut n);
        if !with_app {
            ui.app_front_ended("Game", AppEnd::Quiet, T);
            ui.tick(&mut n, T);
        }
        let before = unread(&n, conv);
        let dark = T + SCREEN_TIMEOUT_MS + 1;
        ui.tick(&mut n, dark);
        assert!(!ui.screen_on());
        n.arrive(conv, "Bjorn", "hello", 1);
        ui.sync(&mut n, dark + 10);
        assert!(!ui.screen_on());
        if with_app {
            ui.app_front_ended("Game", AppEnd::Quiet, dark + 20);
            ui.sync(&mut n, dark + 20);
        }
        // The phone is gone: from now on a message lights the screen.
        n.status.ble.connected = false;
        ui.sync(&mut n, dark + 25);
        assert!(!ui.screen_on());
        n.arrive(ConvId::Channel(0), "Anna", "hi", 2);
        ui.sync(&mut n, dark + 30);
        assert!(ui.screen_on());
        ui.tick(&mut n, dark + 40);
        assert_eq!(unread(&n, conv), before + 1, "{with_app}");
    }
}
