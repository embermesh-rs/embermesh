//! Apps that the user leaves, on the simulated device: what they go on doing, how the user gets back,
//! and every way they end there.

use std::format;
use std::vec::Vec;

use em_lua::vm::End;

use super::super::device::{Play, Played, play, play_all};
use super::*;

/// Writes how often its timer has come into the store.
const COUNTS: &str = "\
local n = 0
timer.every(100, function()
  n = n + 1
  store.set('n', tostring(n))
end)
";

fn back(dir: &Dir, perms: &str, main: &str, steps: &[&str]) -> Played {
    let app = dir.app(perms, main);
    dir.play(app, steps, Play::default()).expect("it opens")
}

fn number(dir: &Dir) -> u32 {
    let saved = dir.saved("TEST");
    let n = saved.iter().find(|(k, _)| k == "n").expect("a number");
    n.1.parse().expect("a number")
}

#[test]
fn an_app_goes_on_once_a_second_after_the_user_left_it() {
    let dir = Dir::new("back-goes-on");
    let p = back(&dir, "background", COUNTS, &["leave", "wait 60000"]);
    assert_eq!(p.end, End::Stopped);
    let n = number(&dir);
    // Some twenty in front, and then one a second.
    assert!((70..=95).contains(&n), "{n}");

    // Without the permission the same press leaves it in front, where it runs at its own speed.
    let dir = Dir::new("back-stays");
    back(&dir, "", COUNTS, &["leave", "wait 10000"]);
    assert!(number(&dir) > 90, "{}", number(&dir));
}

#[test]
fn calls_in_the_background_are_not_paid_for_twice() {
    let dir = Dir::new("back-calls");
    let calls = "for _ = 1, 9 do store.get('n') end";
    let main = COUNTS.replace("n = n + 1", &format!("n = n + 1 {calls}"));
    let p = back(&dir, "background", &main, &["leave", "wait 60000"]);
    assert_eq!(p.end, End::Stopped);
    // Ten calls take a second, and then the next ten come. With a rest for them it would be six a minute.
    let n = number(&dir);
    assert!((60..=95).contains(&n), "{n}");
}

#[test]
fn the_card_is_written_every_five_minutes_and_at_the_end() {
    let dir = Dir::new("back-saves");
    let hour = back(&dir, "background", COUNTS, &["leave", "wait 3600000"]);
    assert!((12..=15).contains(&hour.saves), "{}", hour.saves);
    assert!(number(&dir) > 3500, "the last value is there");
}

#[test]
fn it_draws_and_plays_nothing_until_the_user_is_back() {
    let dir = Dir::new("back-draws");
    let main = "\
local log = {}
timer.every(1000, function()
  gfx.clear(0xF800)
  gfx.present()
  local ok, why = sound.play({{440, 100}})
  print(ok, why)
end)
";
    let steps = [
        "wait 1500",
        "shot front",
        "leave",
        "wait 5000",
        "shot left",
        "return",
        "shot returning",
        "wait 3000",
        "shot again",
    ];
    let p = back(&dir, "background,fullscreen,sound", main, &steps);
    let red = |name: &str| shot(&p, name).chunks(2).all(|c| c == [0xF8, 0x00]);
    assert!(red("front") && red("again"));
    assert!(!red("left") && !red("returning"));
    assert!(p.log.contains("nil\tbusy"), "{}", p.log);
    // The stop as it was left, and nothing between that and the return.
    let stop = p.sounds.iter().position(|s| s.1 == SoundCmd::Stop);
    let stop = stop.expect("leaving stops the sound");
    let after = p.sounds.get(stop + 1).expect("it plays again");
    assert!(after.0 - p.sounds[stop].0 > 5000, "{:?}", p.sounds);
}

#[test]
fn bksp_and_the_box_leave_an_app_with_a_page() {
    for leave in ["bksp", "tap 238 30"] {
        let dir = Dir::new("back-ways");
        let main = format!("ui.page{{items = {{{{kind = 'label', text = 'Hello'}}}}}}\n{COUNTS}");
        let p = back(&dir, "background", &main, &["wait 500", leave, "wait 9000"]);
        assert_eq!(p.end, End::Stopped);
        let n = number(&dir);
        assert!((20..=35).contains(&n), "{leave}: {n}");
    }
}

#[test]
fn every_way_to_close_works_where_it_should() {
    let gone = |steps: &[&str]| {
        let dir = Dir::new("back-closes");
        let steps = [steps, &["wait 60000", "shot last"]].concat();
        back(&dir, "background", COUNTS, &steps);
        number(&dir)
    };
    // In front, long before the minute is over.
    for key in ["hold", "shift+$", "alt+bksp", "press 2500"] {
        assert!(gone(&["wait 1000", key]) < 60, "{key}");
    }
    // In the background: the trackball, but not the keys.
    for key in ["hold", "press 2500"] {
        assert!(gone(&["leave", "wait 1000", key]) < 45, "{key}");
    }
    for key in ["shift+$", "alt+bksp"] {
        assert!(gone(&["leave", "wait 1000", key]) > 70, "{key}");
    }
    // The key of its row, once input counts again; and the WiFi.
    assert!(gone(&["leave", "wait 2000", "type x"]) < 45);
    assert!(gone(&["leave", "wait 2000", "wifi on"]) < 45);
}

#[test]
fn an_app_that_fails_in_the_background_says_so() {
    let dir = Dir::new("back-fails");
    let main = "timer.after(5000, function() error('a secret') end)";
    let p = back(
        &dir,
        "background",
        main,
        &["leave", "wait 8000", "shot said"],
    );
    assert!(matches!(p.end, End::Error(_)));
    let words = |title: &str, text: &str| (title.into(), text.into());
    let want = [
        words("Left \"Test\"", "Still running. Return from Apps."),
        words("\"Test\" closed", "It had an error."),
    ];
    assert_eq!(p.said, want);
    assert!(!p.log.contains("a secret"), "{}", p.log);
}

#[test]
fn another_app_starts_after_the_first_has_saved() {
    let dir = Dir::new("back-second");
    let first = dir.app("background", COUNTS);
    let second = dir.0.join("DICE");
    std::fs::create_dir_all(&second).expect("a directory");
    let cfg = "api=1\nid=DICE\nname=Dice\nversion=1\n";
    std::fs::write(second.join("APP.CFG"), cfg).expect("written");
    std::fs::write(second.join("MAIN.LUA"), "print('rolled')").expect("written");
    let cards = || {
        let open = |p| Card::open(p, &dir.0).expect("an app");
        std::vec![open(&first), open(&second)]
    };
    // Down past "Allowed apps" and the built-in rows to the app, whose row is the last.
    let to_dice = ["leave", "wait 3000", "down 20", "enter", "shot asks"];
    let run = |more: &[&str]| {
        let steps = steps_of(&[&to_dice[..], more].concat());
        play_all(cards(), steps, Play::default()).expect("it opens")
    };
    // Cancel is lit: the first one goes on.
    let p = run(&["enter", "wait 20000"]);
    assert!(p.before.is_empty() && !p.log.contains("rolled"));
    let kept = number(&dir);
    assert!(kept > 20, "{kept}");
    // "Close and open".
    std::fs::remove_file(dir.0.join("TEST.DAT")).expect("removed");
    let p = run(&["up", "enter", "wait 20000"]);
    assert_eq!(p.before.len(), 1, "{:?}", p.log);
    assert_eq!(p.before[0].1, End::Stopped);
    assert!(p.log.contains("rolled"), "{}", p.log);
    assert!(number(&dir) < kept, "it was closed, and has saved");
}

#[test]
fn an_app_that_is_asked_about_cannot_be_left() {
    let dir = Dir::new("back-asks");
    let main = |at| {
        format!(
            "\
timer.after({at}, function()
  local ok, why = send.ask{{chat = '#0', text = 'hello', done = function(how) print(how) end}}
  print(ok, why)
end)
"
        )
    };
    let perms = "background,messages.send";
    let steps = ["wait 1000", "leave", "send", "wait 1000"];
    let p = back(&dir, perms, &main(500), &steps);
    assert_eq!(p.sent.len(), 1, "the page was still there");
    let steps = ["leave", "wait 5000", "return", "wait 100", "send"];
    let p = back(&dir, perms, &main(4000), &steps);
    assert!(p.sent.is_empty(), "nothing is asked in the background");
    assert_eq!(p.log, "nil\tbusy\n");
}

/// Asks once, and keeps what became of it.
const SENDS: &str = "\
timer.after(100, function()
  send.ask{chat = '#0', text = 'hello', done = function(how) print(how) end}
end)
timer.after(600000, print)
";

#[test]
fn a_press_on_send_sends_once_and_a_hold_closes_without_sending() {
    for perms in ["messages.send", "background,messages.send"] {
        // The page is lit, and "Send" has the focus.
        let on_send = ["wait 2000", "right", "wait 2000"];
        let run = |press: &str| {
            let dir = Dir::new("back-press-send");
            let steps = [&on_send[..], &[press, "wait 3000", "shot after"]].concat();
            back(&dir, perms, SENDS, &steps)
        };
        let p = run("press 300");
        assert_eq!(p.sent.len(), 1, "{perms}");
        assert!(p.shots.iter().any(|s| s.0 == "after"), "it still runs");
        // Too long for a click, and too short to close.
        for long in ["press 800", "press 1500"] {
            assert!(run(long).sent.is_empty(), "{perms} {long}");
        }
        let p = run("press 2100");
        assert!(p.sent.is_empty(), "{perms}");
        assert_eq!(p.log, "", "nobody is there to be told");
    }
}

#[test]
fn the_ball_leaves_only_under_the_page_that_says_so() {
    let gone = |main: &str, perms: &str, steps: &[&str]| {
        let dir = Dir::new("back-ball");
        let p = back(&dir, perms, main, steps);
        !p.said.is_empty()
    };
    let quiet = "timer.after(600000, print)";
    // The first step comes a moment after the app may draw: the notice of its return is up here.
    let again = ["leave", "return", "press 1500"];
    let dir = Dir::new("back-ball-notice");
    let p = back(&dir, "background,fullscreen", quiet, &again);
    assert_eq!(
        p.said.len(),
        1,
        "left twice with the same words: {:?}",
        p.said
    );
    assert!(gone(quiet, "background", &["press 1500"]));
    assert!(!gone(quiet, "background", &["press 700"]));
    assert!(!gone(quiet, "", &["press 1500"]));
    // The screen goes dark before the page can come: a minute after the last input.
    let dark = ["wait 200", "right", "wait 59500", "press 1500"];
    let lit = ["wait 200", "right", "wait 50000", "press 1500"];
    assert!(gone(quiet, "background", &lit));
    assert!(!gone(quiet, "background", &dark));
}

#[test]
fn bksp_leaves_an_app_that_shows_nothing() {
    for perms in ["background", "background,fullscreen"] {
        let dir = Dir::new("back-nothing");
        let p = back(&dir, perms, COUNTS, &["wait 500", "bksp", "wait 9000"]);
        assert_eq!(p.said[0].0, "Left \"Test\"", "{perms}");
        assert!((20..=40).contains(&number(&dir)), "{perms}");
    }
    let dir = Dir::new("back-nothing-ends");
    back(&dir, "", COUNTS, &["wait 500", "bksp", "wait 9000"]);
    assert!(number(&dir) < 25, "without the permission it closes");
}

#[test]
fn an_app_can_end_while_it_comes_back() {
    // "return" leaves the page about it on its way to the panel.
    for (how, said) in [("shift+$", 2), ("wifi on", 1)] {
        let dir = Dir::new("back-returning");
        let steps = [
            "leave",
            "wait 1000",
            "return",
            how,
            "wait 3000",
            "shot after",
        ];
        let p = back(&dir, "background", COUNTS, &steps);
        assert_eq!(p.end, End::Stopped, "{how}");
        // Closed by the user in a toast, by the WiFi on a page.
        assert_eq!(p.said.len(), said, "{how} {:?}", p.said);
        assert!(p.shots.iter().any(|s| s.0 == "after"));
        assert!(number(&dir) < 40, "{how}");
    }
    // Left again before the page was there.
    let dir = Dir::new("back-returning-left");
    let steps = ["leave", "wait 1000", "return", "bksp", "wait 60000"];
    let p = back(&dir, "background", COUNTS, &steps);
    assert_eq!(p.end, End::Stopped);
}

#[test]
fn an_app_reads_messages_and_its_place_in_the_background() {
    let dir = Dir::new("back-reads");
    let main = "\
messages.on(function() store.set('news', 'yes') end)
timer.after(9000, function()
  local at = location.get()
  store.set('at', at and 'yes' or 'no')
end)
";
    let steps = ["leave", "wait 2000", "message #0 hi", "wait 12000"];
    let perms = "background,messages.read,location";
    back(&dir, perms, main, &steps);
    assert_eq!(
        dir.saved("TEST"),
        [pair("news", "yes"), pair("at", "yes")],
        "both work"
    );
}

#[test]
fn an_app_keeps_nothing_of_what_the_user_does_on_the_ui() {
    let dir = Dir::new("back-input");
    let main = "\
input.on(function(kind) store.set(kind, 'yes') end)
gfx.present(true)
store.set('ran', 'yes')
";
    let steps = [
        "leave",
        "wait 2000",
        "down 3",
        "type d",
        "tap 100 100",
        "click",
        "wait 9000",
    ];
    back(&dir, "background,fullscreen", main, &steps);
    assert_eq!(dir.saved("TEST"), [pair("ran", "yes")]);
}

#[test]
fn a_card_app_is_played_alone_as_before() {
    let dir = Dir::new("back-alone");
    let app = dir.app("", "timer.after(60000, print)");
    let card = Card::open(&app, &dir.0).expect("an app");
    let p = play(card, steps_of(&["wait 100", "hold"]), Play::default());
    assert_eq!(p.expect("it opens").end, End::Stopped);
    let none = play_all(Vec::new(), Vec::new(), Play::default());
    assert!(none.is_err());
}
