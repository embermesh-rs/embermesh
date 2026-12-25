//! Whole apps on the simulated device: the samples in `apps/`, and small ones for what can go
//! wrong around them.

use std::format;
use std::path::PathBuf;
use std::string::String;
use std::vec;
use std::vec::Vec;

use em_appkit::kv::Kv;
use em_lua::vm::End;

use super::card::Card;
use super::device::{Play, Played, Step, play};
use crate::app::app_api::{Note, SoundCmd};
use crate::geom::WIDTH;
use crate::model::ConvId;
use crate::theme::HEADER;

#[path = "back_tests.rs"]
mod back;

/// A directory of its own that is removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("em-ui-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a directory");
        Self(dir)
    }

    /// The folder of the app `TEST` with this source and these permissions.
    fn app(&self, perms: &str, main: &str) -> PathBuf {
        let app = self.0.join("TEST");
        std::fs::create_dir_all(&app).expect("a directory");
        // The permissions of `api=2` need it; the others keep what the apps of the card have.
        let api = if perms.contains("location")
            || perms.contains("sound")
            || perms.contains("background")
        {
            2
        } else {
            1
        };
        let mut cfg = format!("api={api}\nid=TEST\nname=Test\nversion=1\n");
        if !perms.is_empty() {
            cfg.push_str(&format!("permissions={perms}\n"));
        }
        // Capitals or not: the card has only capitals.
        std::fs::write(app.join("app.cfg"), cfg).expect("written");
        std::fs::write(app.join("MAIN.LUA"), main).expect("written");
        app
    }

    fn play(&self, app: PathBuf, steps: &[&str], how: Play) -> Result<Played, String> {
        play(Card::open(&app, &self.0)?, steps_of(steps), how)
    }

    fn run(&self, main: &str, steps: &[&str]) -> Played {
        self.play(self.app("fullscreen", main), steps, Play::default())
            .expect("it opens")
    }

    /// One of the apps in `apps/`.
    fn sample(&self, id: &str, steps: &[&str]) -> Played {
        let app = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../apps")
            .join(id);
        self.play(app, steps, Play::default()).expect("it opens")
    }

    /// What the app has saved.
    fn saved(&self, id: &str) -> Vec<(String, String)> {
        let table = std::fs::read(self.0.join(format!("{id}.DAT"))).expect("saved data");
        let kv = Kv::parse(table.into()).expect("a table");
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).expect("text");
        let mut out = Vec::new();
        kv.keys(&mut |k| {
            out.push((text(k), text(kv.get(k).unwrap_or_default())));
        });
        out
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn steps_of(steps: &[&str]) -> Vec<Step> {
    let parse = |s: &&str| Step::parse(s).expect("a step");
    steps.iter().flat_map(parse).collect()
}

fn shot<'a>(p: &'a Played, name: &str) -> &'a [u8] {
    let found = p.shots.iter().find(|s| s.0 == name);
    &found.expect("the picture").1
}

fn pair(k: &str, v: &str) -> (String, String) {
    (k.into(), v.into())
}

// ---- the samples ------------------------------------------------------------------------------

/// Column and row.
type Cell = (usize, usize);

/// The cells of the snake, and the food.
fn cells(pic: &[u8]) -> (Vec<Cell>, Vec<Cell>) {
    let (mut snake, mut food) = (Vec::new(), Vec::new());
    for (y, x) in (0..22).flat_map(|y| (0..32).map(move |x| (y, x))) {
        let at = ((25 + y * 10) * usize::from(WIDTH) + x * 10 + 5) * 2;
        match pic[at..at + 2] {
            [0x07, 0xE0] => snake.push((x, y)),
            [0xF8, 0x00] => food.push((x, y)),
            _ => {}
        }
    }
    (snake, food)
}

/// Eats three times, with the random numbers of [`Play::default`].
const EATS: [&str; 9] = [
    "shot start",
    "wait 3500",
    "down",
    "wait 3600",
    "right",
    "wait 4900",
    "down",
    "wait 2200",
    "shot eaten",
];

#[test]
fn snake_is_played_and_its_best_score_is_there_the_next_time() {
    let dir = Dir::new("snake");
    let bites = [
        "wait 100",
        "right",
        "up",
        "wait 0",
        "left",
        "wait 500",
        "shot over",
    ];
    let steps = [&EATS[..], &bites, &["click", "shot again"]].concat();
    let p = dir.sample("SNAKE", &steps);
    assert_eq!(p.end, End::Stopped, "{}", p.log);
    let (snake, food) = cells(shot(&p, "start"));
    assert_eq!((snake, food.len()), (vec![(14, 11), (15, 11), (16, 11)], 1));
    assert_eq!(cells(shot(&p, "eaten")).0.len(), 6);
    assert_eq!(dir.saved("SNAKE"), [pair("best", "3")]);
    // It bit itself: the line at the top says so, and a click starts anew.
    let message = |pic: &[u8]| pic[..2] == [0x9A, 0x00];
    assert!(!message(shot(&p, "eaten")) && message(shot(&p, "over")));
    assert!(!message(shot(&p, "again")));
    assert_eq!(cells(shot(&p, "again")).0.len(), 3);

    // The next run shows the same best score as the last one did: the right half of the top line.
    let again = dir.sample("SNAKE", &["shot start"]);
    let best = |pic: &[u8]| -> Vec<u8> {
        let rows = pic.chunks(usize::from(WIDTH) * 2).take(19);
        rows.flat_map(|r| r[400..].to_vec()).collect()
    };
    assert_eq!(best(shot(&again, "start")), best(shot(&p, "again")));
    assert_ne!(best(shot(&again, "start")), best(shot(&p, "start")));
}

#[test]
fn snake_closed_in_the_middle_of_a_game_keeps_its_best_score() {
    let dir = Dir::new("snake-hold");
    let p = dir.sample("SNAKE", &[&EATS[..], &["shift+$"]].concat());
    assert_eq!(p.end, End::Stopped);
    assert_eq!(dir.saved("SNAKE"), [pair("best", "3")]);
}

#[test]
fn snake_waits_while_the_screen_is_dark() {
    let dir = Dir::new("snake-dark");
    let p = dir.sample(
        "SNAKE",
        &[
            "wait 70000",
            "shot dark",
            "click",
            "wait 100",
            "shot lit",
            "wait 3000",
            "shot later",
            "click",
            "wait 1000",
            "shot on",
        ],
    );
    assert_eq!(p.end, End::Stopped, "{}", p.log);
    assert!(shot(&p, "dark").iter().all(|b| *b == 0));
    let lit = shot(&p, "lit");
    assert!(!cells(lit).0.is_empty(), "the whole picture came back");
    assert!(
        lit == shot(&p, "later"),
        "nothing moves before the player says so"
    );
    assert_ne!(cells(lit).0, cells(shot(&p, "on")).0);
}

#[test]
fn notes_are_written_changed_and_deleted_and_there_the_next_time() {
    let dir = Dir::new("notes");
    let p = dir.sample(
        "NOTES",
        &[
            "shot empty",
            "click",
            "type Buy milk",
            "enter",
            "click",
            "type Call Ana",
            "down",
            "enter",
            "shot two",
        ],
    );
    assert_eq!(p.end, End::Stopped, "{}", p.log);
    assert_eq!(
        dir.saved("NOTES"),
        [pair("1", "Buy milk"), pair("2", "Call Ana")]
    );

    // The next run shows the same list. Change the first note; leave the second one after a look, and
    // after a change that is thrown away; then delete it.
    let p = dir.sample(
        "NOTES",
        &[
            "shot two",
            "down",
            "enter",
            "type  now",
            "enter",
            "down 2",
            "enter",
            "down 3",
            "bksp",
            "down 2",
            "enter",
            "type x",
            "down",
            "bksp",
            "wait 500",
            "shot leave",
            "right",
            "enter",
            "down 2",
            "enter",
            "down 2",
            "enter",
            "wait 500",
            "right",
            "enter",
            "shot one",
        ],
    );
    assert_eq!(p.end, End::Stopped, "{}", p.log);
    assert_eq!(dir.saved("NOTES"), [pair("1", "Buy milk now")]);
    assert!(shot(&p, "leave") != shot(&p, "one"));
}

#[test]
fn notes_says_what_did_not_work() {
    // Nothing typed: a dialog, and nothing is saved.
    let dir = Dir::new("notes-empty");
    let p = dir.sample(
        "NOTES",
        &[
            "click",
            "enter",
            "wait 500",
            "shot asks",
            "enter",
            "shot gone",
        ],
    );
    assert!(shot(&p, "asks") != shot(&p, "gone"));
    assert_eq!((p.end, p.saves), (End::Stopped, 0));

    // Data that is no table: a page that says so, and the data stays as it is.
    std::fs::write(dir.0.join("NOTES.DAT"), b"damaged").expect("written");
    let p = dir.sample("NOTES", &["wait 100", "bksp"]);
    assert_eq!((p.end, p.saves), (End::Stopped, 0));
    let kept = std::fs::read(dir.0.join("NOTES.DAT")).expect("still there");
    assert_eq!(kept, b"damaged");
}

#[test]
fn notes_says_what_is_not_on_the_card_yet() {
    let dir = Dir::new("notes-card");
    let p = dir.sample(
        "NOTES",
        &[
            "card out",
            "click",
            "type Buy milk",
            "enter",
            "shot out",
            "wait 20000",
            "shot still",
            "card in",
            "wait 9000",
            "shot in",
            "wait 9000",
            "shot later",
        ],
    );
    assert_eq!((&p.end, p.saves), (&End::Stopped, 1), "{}", p.log);
    assert!(shot(&p, "out") == shot(&p, "still"));
    assert!(
        shot(&p, "still") != shot(&p, "in"),
        "the line goes by itself"
    );
    assert!(shot(&p, "in") == shot(&p, "later"));
    // Without the line it is the list as the next run shows it.
    let again = dir.sample("NOTES", &["shot in"]);
    assert!(shot(&again, "in") == shot(&p, "in"));

    // The card stays away: all of it is gone.
    let dir = Dir::new("notes-no-card");
    let steps = ["card out", "click", "type x", "enter", "wait 20000"];
    assert_eq!(dir.sample("NOTES", &steps).saves, 0);
    assert!(!dir.0.join("NOTES.DAT").exists());
}

#[test]
fn snake_says_when_its_best_score_is_not_kept() {
    let dir = Dir::new("snake-damaged");
    std::fs::write(dir.0.join("SNAKE.DAT"), b"damaged").expect("written");
    let damaged = dir.sample("SNAKE", &EATS);
    assert_eq!((&damaged.end, damaged.saves), (&End::Stopped, 0));
    let good = Dir::new("snake-good").sample("SNAKE", &EATS);
    // The same game, but for the top line.
    let (a, b) = (shot(&damaged, "eaten"), shot(&good, "eaten"));
    let top = usize::from(WIDTH) * 2 * 20;
    assert!(a[..top] != b[..top] && a[top..] == b[top..]);
}

/// The chat of the sample's Amélie, the fifth one from the top.
const AMELIE: &str = "@025806112209";

/// What the app has saved as its texts.
fn texts(dir: &Dir) -> Vec<String> {
    let saved = dir.saved("REPLY");
    assert_eq!(saved.len(), 1);
    saved[0].1.lines().map(Into::into).collect()
}

#[test]
fn reply_sends_what_the_user_confirms_and_keeps_the_text() {
    let dir = Dir::new("reply");
    let p = dir.sample(
        "REPLY",
        &[
            "down 4",
            "click",
            "down 2",
            "click",
            "send",
            "wait 100",
            "down 9",
            "click",
            "type Bring tea",
            "enter",
            "send",
        ],
    );
    assert_eq!(p.end, End::Stopped, "{}", p.log);
    assert_eq!(
        p.sent,
        [pair(AMELIE, "On my way"), pair(AMELIE, "Bring tea")]
    );
    let first = [
        "Bring tea",
        "On my way",
        "Yes",
        "No",
        "I will call you later",
    ];
    assert_eq!(texts(&dir), first);
    // The next time it is the first one, and nothing is there twice.
    let p = dir.sample("REPLY", &["down 4", "click", "click", "send"]);
    assert_eq!(p.sent, [pair(AMELIE, "Bring tea")]);
    assert_eq!(texts(&dir), first);
    // There are never more than eight.
    let mut steps = vec!["down 4", "click"];
    for text in ["type a", "type b", "type c", "type d", "type e"] {
        steps.extend(["down 20", "click", text, "enter", "send"]);
    }
    let p = dir.sample("REPLY", &steps);
    assert_eq!(p.sent.len(), 5, "{}", p.log);
    let last = ["e", "d", "c", "b", "a", "Bring tea", "On my way", "Yes"];
    assert_eq!(texts(&dir), last);
}

#[test]
fn reply_says_what_did_not_work() {
    let dir = Dir::new("reply-no");
    let look = ["wait 500", "shot 1", "enter", "wait 5000"];
    // It has asked nobody, and each time says why; without that the pages are the same.
    let shots = |steps: &[&str]| {
        let p = dir.sample("REPLY", &[&["down 4", "click"], steps].concat());
        assert_eq!(
            (p.end, p.sent, p.saves),
            (End::Stopped, vec![], 0),
            "{}",
            p.log
        );
        // Without the status bar, which has the time.
        let body =
            |s: (String, Vec<u8>)| s.1[usize::from(HEADER.y) * usize::from(WIDTH) * 2..].to_vec();
        p.shots.into_iter().map(body).collect::<Vec<_>>()
    };
    let page = &shots(&["shot 1"])[0];
    let cancel = ["click", "cancel"];
    let cancelled = shots(&[&cancel[..], &["shot 1"]].concat());
    assert!(cancelled[0] == *page, "no dialog after a cancel");
    let wait = shots(&[&cancel[..], &["click"], &look].concat());
    let timeout = shots(&[&["click", "wait 61000", "click"][..], &look].concat());
    let three = ["wait 5000", "click", "cancel"];
    let off = shots(&[&cancel[..], &three, &three, &["wait 9000", "click"], &look].concat());
    for dialog in [&wait, &timeout, &off] {
        assert!(dialog[0] != *page);
        assert!(dialog[1] == *page, "the dialog is gone");
    }
    assert!(wait[0] != off[0] && off[0] != timeout[0]);
    // The page to write on keeps the text.
    let write = ["down 9", "click"];
    let writing = shots(&[&write[..], &["type a  b", "shot 1"]].concat());
    let text = shots(&[&write[..], &["type a  b", "enter"], &look].concat());
    assert!(text[0] != writing[0] && text[1] == writing[0]);
    let empty = shots(&[&write[..], &["enter"], &look].concat());
    assert!(empty[0] != text[0]);

    // A repeater, the first chat: nobody is asked.
    let p = dir.sample(
        "REPLY",
        &["click", "shot page", "click", "send", "shot page 2"],
    );
    assert_eq!(p.sent, []);
    assert!(shot(&p, "page") == shot(&p, "page 2"));
}

#[test]
fn reply_shows_new_messages_but_never_in_the_way() {
    let dir = Dir::new("reply-news");
    let new = "message @025806112209 Are you there?";
    let p = dir.sample(
        "REPLY",
        &[
            "shot chats",
            new,
            "shot chats new",
            "click",
            "shot chat",
            new,
            "shot chat new",
            // A dialog is up, or the user is typing: it waits.
            "click",
            "cancel",
            "click",
            "wait 500",
            "shot dialog",
            new,
            "shot dialog new",
            "enter",
            "shot chat 3",
            "down 9",
            "click",
            "type a",
            "shot writing",
            new,
            "shot writing new",
        ],
    );
    assert_eq!(p.end, End::Stopped, "{}", p.log);
    let same = |a, b| shot(&p, a) == shot(&p, b);
    assert!(!same("chats", "chats new") && !same("chat", "chat new"));
    assert!(same("dialog", "dialog new") && !same("chat new", "chat 3"));
    assert!(same("writing", "writing new"));
}

// ---- messages and sending ---------------------------------------------------------------------

/// Asks to send with each click, and prints everything it gets.
const ASKS: &str = r##"
    local function done(how) print(how, gfx.present(true)) end
    input.on(function(kind, a, _, phase)
      if kind ~= "click" then return print(kind, phase or a) end
      print(send.ask{chat = "#0", text = "hello", done = done})
      gfx.clear(0xF800)
      print(gfx.present(true))
    end)
    messages.on(function() print("news") end)
    gfx.clear(0x07E0)
    gfx.present()
"##;

const ALL: &str = "fullscreen,contacts,channels,messages.read,messages.send";

impl Dir {
    fn run_all(&self, main: &str, steps: &[&str]) -> Played {
        self.play(self.app(ALL, main), steps, Play::default())
            .expect("it opens")
    }
}

/// The log of an app whose request ended like `how`.
fn asked(how: &str) -> String {
    format!("true\n0\n{how}\t76800\n")
}

#[test]
fn an_app_reads_what_the_node_has() {
    let dir = Dir::new("reads");
    let main = r##"
        local list, next = contacts.list()
        print(#list, next, contacts.list("@ffffffffffff") ~= nil)
        for _, c in ipairs(list) do
          if c.name == "Amélie" then print(c.chat, c.kind, c.can_chat) end
        end
        for _, c in ipairs(channels.list()) do print(c.chat, c.name) end
        local none, last, lost = messages.since()
        print(#none, last, lost)
        local all, id = 0, 0
        repeat
          local some
          some, id = messages.since(id)
          all = all + #some
        until #some == 0
        print(all == last, id == last)
        local page = messages.list("#0")
        print(#page, page[#page].out, page[#page].state, #messages.list("#0", page[1].id))
        print(pcall(messages.list, "Public"))
    "##;
    let p = dir.run_all(main, &["wait 1"]);
    let want = "10\tnil\ttrue\n@025806112209\tcompanion\ttrue\n\
        #0\tPublic\n#1\t#trailcrew\n#2\tOps Net\n#3\t#emergency\n\
        0\t18\tfalse\ntrue\ttrue\n7\ttrue\tsent\t0\n";
    assert!(p.log.starts_with(want), "{}", p.log);
    assert!(p.log[want.len()..].starts_with("false\t"));
    assert_eq!(p.end, End::Finished);
}

#[test]
fn an_app_stands_still_while_the_user_is_asked() {
    let dir = Dir::new("held");
    let main = format!("{ASKS} timer.every(50, function() print(\"timer\") end)");
    let mut steps = vec![
        "click",
        "type ab",
        "message #0 hi",
        "message #1 hi",
        "tap 5 5",
    ];
    steps.extend(["shot asked", "cancel"]);
    let p = dir.run_all(&main, &steps);
    // Two answers of the first click, then nothing more before `done`.
    let (_, from) = p.log.split_once("true\n0\n").expect("it has asked");
    assert!(from.starts_with("cancelled\t76800\n"), "{}", p.log);
    assert!(
        !p.log.contains("key") && !p.log.contains("touch"),
        "{}",
        p.log
    );
    assert_eq!(p.log.matches("news").count(), 1, "once for two");
    assert_eq!(p.sent, []);
    // The page of the device was up, and then all of the picture the app drew meanwhile.
    let red = |pic: &[u8]| pic.chunks(2).all(|c| c == [0xF8, 0]);
    assert!(!red(shot(&p, "asked")) && red(shot(&p, "end")));
}

#[test]
fn every_answer_of_the_user_gets_to_the_app() {
    let dir = Dir::new("answers");
    let play = |steps: &[&str]| {
        let p = dir.run_all(ASKS, steps);
        (p.log.replace("news\n", ""), p.sent.len())
    };
    assert_eq!(play(&["click", "send"]), (asked("sent"), 1));
    assert_eq!(play(&["click", "cancel"]), (asked("cancelled"), 0));
    assert_eq!(
        play(&["click", "wait 2500", "bksp"]),
        (asked("cancelled"), 0)
    );
    // By touch, on both buttons of the page.
    assert_eq!(
        play(&["click", "wait 2500", "tap 80 205"]),
        (asked("cancelled"), 0)
    );
    let send = ["click", "wait 2500", "tap 240 205", "wait 1500"];
    assert_eq!(play(&send), (asked("sent"), 1));
    // The screen is dark by then: nothing is drawn, and what lights it is not for the app.
    let (log, sent) = play(&["click", "wait 60000", "type a", "wait 100", "type b"]);
    assert_eq!((log.as_str(), sent), ("true\n0\ntimeout\t0\nkey\tb\n", 0));
}

#[test]
fn a_request_does_not_light_the_screen_and_waits_for_the_user_there() {
    let dir = Dir::new("asks-dark");
    let main = r##"
        timer.after(70000, function()
          send.ask{chat = "#0", text = "hello", done = function(how) print(how) end}
        end)
        gfx.present(true)
    "##;
    // The first key only lights the page, and the next one comes too early to press "Cancel".
    let steps = [
        "wait 75000",
        "shot dark",
        "enter",
        "shot lit",
        "enter",
        "send",
    ];
    let p = dir.run_all(main, &steps);
    assert!(shot(&p, "dark").iter().all(|b| *b == 0));
    assert!(shot(&p, "lit").iter().any(|b| *b != 0));
    assert_eq!((p.log.as_str(), p.sent.len()), ("sent\n", 1));
}

#[test]
fn a_finger_that_is_down_is_lifted_for_the_app() {
    let dir = Dir::new("finger");
    let main = r##"
        input.on(function(kind, x, _, phase)
          print(phase, x)
          if phase == "down" then
            send.ask{chat = "#0", text = "hello", done = function(how) print(how) end}
          end
        end)
        gfx.present(true)
    "##;
    // The finger goes up on the device's page, and later comes back there, and leaves after it.
    let p = dir.run_all(main, &["tap 9 9", "cancel", "wait 6000"]);
    assert_eq!(p.log, "down\t9\ncancelled\nup\t9\n");
}

#[test]
fn an_app_that_ends_while_the_user_is_asked_sends_nothing() {
    let dir = Dir::new("ends-asked");
    for (then, error) in [("ui.close()", false), ("error(\"no\")", true)] {
        let ask = format!("send.ask{{chat = \"#0\", text = \"hello\"}} {then}");
        let p = dir.run_all(&ask, &["send"]);
        assert_eq!(matches!(p.end, End::Error(_)), error, "{then}");
        assert_eq!(p.sent, [], "{then}");
    }
    // The user closes it. Once the user has pressed "Send" the message goes out all the same.
    let press = ["click", "wait 1500", "right", "wait 700"];
    let p = dir.run_all(ASKS, &[&press[..], &["shift+$"]].concat());
    assert_eq!((p.end, p.sent.len()), (End::Stopped, 0));
    let p = dir.run_all(ASKS, &[&press[..], &["enter", "shift+$"]].concat());
    assert_eq!((p.end, p.sent.len()), (End::Stopped, 1));
    assert!(!p.log.contains("sent"), "nobody is there to be told");
    // Without the card it is the same as with it.
    let p = dir.run_all(ASKS, &["click", "card out", "send"]);
    assert_eq!(p.sent.len(), 1);
}

#[test]
fn an_app_that_asks_again_and_again_is_stopped_from_it() {
    let dir = Dir::new("again");
    let main = r##"
        local function ask()
          print(send.ask{chat = "#0", text = "hello", done = function(how) print(how) ask() end})
        end
        ask()
        print(send.ask{chat = "#1", text = "other"})
        input.on(function() ask() end)
        gfx.present(true)
    "##;
    // After "Send" at once; after "Cancel" not for 5 seconds, and after three not at all.
    let steps = [
        "send",
        "cancel",
        "wait 5000",
        "click",
        "cancel",
        "wait 5000",
        "click",
        "cancel",
        "wait 60000",
        "click",
        "click",
        "send",
    ];
    let p = dir.run_all(main, &steps);
    let refused = "true\ncancelled\nnil\t";
    let want =
        format!("true\nnil\tbusy\nsent\n{refused}wait\n{refused}wait\n{refused}off\nnil\toff\n");
    assert!(p.log.starts_with(&want), "{}", p.log);
    assert_eq!(p.sent.len(), 1);
}

/// The handler goes on while the user answers: it waits for a slow card.
#[test]
fn a_busy_app_gets_its_answer_and_the_news_afterwards() {
    let dir = Dir::new("busy");
    let main = r##"
        messages.on(function() print("news") end)
        print(send.ask{chat = "#0", text = "one", done = function(how)
          print("one", how)
          print(send.ask{chat = "#0", text = "three", done = function(how) print("three", how) end})
        end})
        for _ = 1, 8 do assets.read("A") end
        -- The first answer waits by now. It must not get to this one.
        print(send.ask{chat = "#0", text = "two", done = function(how) print("two", how) end})
        gfx.present(true)
    "##;
    let app = dir.app(ALL, main);
    std::fs::write(app.join("A"), "a").expect("written");
    let how = Play {
        card_ms: 1_500,
        ..Play::default()
    };
    let steps = ["message #0 a", "send", "message #0 b", "wait 9000", "send"];
    let p = dir.play(app, &steps, how).expect("it opens");
    let want = "true\nnil\tbusy\none\tsent\ntrue\nthree\tsent\nnews\n";
    assert_eq!(p.log, want);
    let sent: Vec<_> = p.sent.iter().map(|s| s.1.as_str()).collect();
    assert_eq!(sent, ["one", "three"]);
}

// ---- around an app ----------------------------------------------------------------------------

#[test]
fn an_app_reads_its_own_files_and_nothing_else() {
    let dir = Dir::new("assets");
    let app = dir.app(
        "",
        r#"
        local text = assets.read("words.txt")
        print(text, assets.read("WORDS.TXT", 6, 3), assets.read("Words.txt", 99) == "")
        for _, name in ipairs{"none", "main.lua", "app.cfg", "../TEST.DAT", "big.bin"} do
          print(name, assets.read(name))
        end
        "#,
    );
    std::fs::write(app.join("words.txt"), "hello world").expect("written");
    std::fs::write(app.join("BIG.BIN"), vec![0; 1024 * 1024 + 1]).expect("written");
    let p = dir
        .play(app, &["wait 1"], Play::default())
        .expect("it opens");
    assert_eq!(p.end, End::Finished);
    let want = "hello world\twor\ttrue\n\
        none\tnil\tnot found\nmain.lua\tnil\tnot found\napp.cfg\tnil\tnot found\n\
        ../TEST.DAT\tnil\tnot found\nbig.bin\tnil\ttoo big\n";
    assert_eq!(p.log, want);
}

#[test]
fn a_slow_card_does_not_hold_an_app() {
    let dir = Dir::new("slow");
    let main = r#"print(assets.read("A")) print(timer.now() > 0) ui.page{items = {}}"#;
    let app = dir.app("", main);
    std::fs::write(app.join("A"), "a").expect("written");
    for (card_ms, want) in [(1_999, "a\ntrue\n"), (2_000, "nil\tbusy\ntrue\n")] {
        let how = Play {
            card_ms,
            ..Play::default()
        };
        let p = dir
            .play(app.clone(), &["wait 5000"], how)
            .expect("it opens");
        assert_eq!((p.end, p.log.as_str()), (End::Stopped, want));
        // Closed while it waits for the card: it never hears of it.
        let p = dir.play(app.clone(), &["shift+$"], how).expect("it opens");
        assert_eq!((p.end, p.log.as_str()), (End::Stopped, ""));
    }
}

#[test]
fn an_app_goes_on_without_the_card_and_is_saved_when_it_is_back() {
    let dir = Dir::new("no-card");
    let main = r#"
        store.set("k", "0")
        input.on(function(_, key)
          print(store.set("k", key), store.get("k"), store.saved(), assets.read("A"))
        end)
        timer.after(9000, function() print(store.saved()) end)
        timer.after(20000, function() print(store.saved()) end)
        gfx.present(true)
    "#;
    let steps = [
        "wait 3000",
        "card out",
        "type 1",
        "wait 10000",
        "card in",
        "wait 9000",
    ];
    let p = dir.run(main, &steps);
    assert_eq!(p.log, "true\t1\tfalse\tnil\tno card\nfalse\ntrue\n");
    assert_eq!((p.end, p.saves), (End::Stopped, 2));
    assert_eq!(dir.saved("TEST"), [pair("k", "1")]);
}

#[test]
fn what_an_app_stored_is_saved_however_it_ends() {
    for (n, (end, want)) in [
        ("", "finished"),
        ("error(\"no\")", "error"),
        ("ui.page{items = {}}", "stopped"),
        ("ui.close()", "finished"),
        ("local t = {} while true do t[#t + 1] = {t} end", "memory"),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = Dir::new(&format!("ends-{n}"));
        let p = dir.run(&format!("store.set(\"k\", \"v\") {end}"), &["wait 100"]);
        let got = match &p.end {
            End::Finished => "finished",
            End::Stopped => "stopped",
            End::NoMemory => "memory",
            End::Error(_) => "error",
        };
        assert_eq!((got, p.saves), (want, 1), "{end}");
        assert_eq!(dir.saved("TEST"), [pair("k", "v")]);
    }
}

#[test]
fn an_app_gets_only_what_was_allowed() {
    let dir = Dir::new("denied");
    let main = r#"
        for _, f in ipairs{contacts.list, channels.list, messages.since, gfx.present} do
          print((pcall(f)))
        end
        print(node.info().name ~= nil, store.set("k", 1 .. ""))
    "#;
    let p = dir.play(dir.app("", main), &["wait 1"], Play::default());
    let p = p.expect("it opens");
    assert_eq!(p.log, "false\nfalse\nfalse\nfalse\ntrue\ttrue\n");
    // One made for a newer firmware does not open at all.
    let app = dir.app("", main);
    let cfg = "api=3\nid=TEST\nname=Test\nversion=1\n";
    std::fs::write(app.join("app.cfg"), cfg).expect("written");
    let e = dir.play(app, &[], Play::default()).expect_err("too new");
    assert!(e.contains("NeedsNewer"), "{e}");
}

#[test]
fn folders_that_are_no_apps_are_refused() {
    let dir = Dir::new("folders");
    let open = |p: &PathBuf| Card::open(p, &dir.0);
    for name in ["lower", "TOOLONGNAME", "A.B"] {
        let p = dir.0.join(name);
        std::fs::create_dir_all(&p).expect("a directory");
        assert!(open(&p).is_err(), "{name}");
    }
    assert!(open(&dir.0.join("NONE")).is_err());

    let app = dir.app("", "print(1)");
    let why = |app: &PathBuf| {
        dir.play(app.clone(), &[], Play::default())
            .expect_err("broken")
    };
    std::fs::write(app.join("BIG.LUA"), vec![b' '; 256 * 1024]).expect("written");
    assert!(why(&app).contains("TooBigCode"));
    std::fs::remove_file(app.join("BIG.LUA")).expect("removed");
    for i in 0..127 {
        std::fs::write(app.join(format!("F{i}")), "").expect("written");
    }
    assert!(why(&app).contains("TooManyFiles"));
    std::fs::remove_dir_all(&app).expect("removed");
    std::fs::create_dir_all(&app).expect("a directory");
    assert!(why(&app).contains("NoCfg"));
}

#[test]
fn steps_are_read_from_words() {
    for bad in [
        "",
        "jump",
        "tap 1",
        "tap a b",
        "wait",
        "wait x",
        "shot",
        "shot a/b",
        "up x",
        "type",
        "message",
        "message #0",
        "message #0 ",
        "message Bob hi",
    ] {
        assert!(Step::parse(bad).is_err(), "{bad:?}");
    }
    assert_eq!(steps_of(&["up 3", "type ab", "tap 1 2", "wait 5"]).len(), 8);
    let want = Step::Message(ConvId::Channel(12), "hi there".into());
    assert_eq!(steps_of(&["message #12 hi there"]), [want]);
    let long = format!("message #0 {}", "x".repeat(161));
    assert!(Step::parse(&long).is_err());
}

// ---- location ----

/// An app that prints what `location.get` says whenever a message comes in.
const WHERE: &str = r#"
    messages.on(function()
      local l, why = location.get()
      if not l then print(why) return end
      print(l.on, l.fix, l.sats, l.lat, l.lon, l.age)
    end)
"#;

#[test]
fn an_app_with_location_sees_what_the_simulated_gps_does() {
    let dir = Dir::new("where");
    let app = dir.app("location,messages.read", WHERE);
    let steps = [
        "message #0 a",
        "gps off",
        "message #0 b",
        "gps nofix",
        "message #0 c",
        "gps cold",
        "message #0 d",
        "gps 48.1173 -11.5167",
        "message #0 e",
        "wait 5000",
        "message #0 f",
    ];
    let p = dir.play(app, &steps, Play::default()).expect("it opens");
    assert_eq!(p.end, End::Stopped);
    let fixed = "true\ttrue\t9\t48117300\t11516667\t12";
    let want = [
        fixed,
        "false\tfalse\t0\tnil\tnil\tnil",
        "true\tfalse\t2\t48117300\t11516667\t12",
        "true\tfalse\t0\tnil\tnil\tnil",
        "true\ttrue\t9\t48117300\t-11516700\t12",
        // The age of the simulated position does not depend on how long the run took.
        "true\ttrue\t9\t48117300\t-11516700\t12",
    ];
    assert_eq!(p.log, want.join("\n") + "\n");
}

#[test]
fn an_app_without_the_permission_gets_an_error_not_a_position() {
    let dir = Dir::new("where-denied");
    let main = "print(pcall(location.get))";
    let p = dir.run(main, &["wait 1"]);
    assert!(p.log.starts_with("false\t"), "{}", p.log);
    assert!(!p.log.contains("48117300"), "{}", p.log);
}

#[test]
fn location_needs_api_2_in_the_description() {
    let dir = Dir::new("where-api");
    let app = dir.app("location", "print(1)");
    let cfg = "api=1\nid=TEST\nname=Test\nversion=1\npermissions=location\n";
    std::fs::write(app.join("app.cfg"), cfg).expect("written");
    let e = dir.play(app, &[], Play::default()).expect_err("api 1");
    assert!(e.contains("BadCfg"), "{e}");
}

// ---- sound ----

#[test]
fn what_an_app_plays_is_there_to_see() {
    let dir = Dir::new("sound");
    let main = r#"
        print(sound.play({ { 440, 200 }, { 0, 50 }, { 880, 200 } }))
        timer.after(1000, function() print(sound.stop()) end)
        input.on(function() end)
    "#;
    let p = dir
        .play(
            dir.app("fullscreen,sound", main),
            &["wait 2000"],
            Play::default(),
        )
        .expect("it opens");
    assert_eq!(p.log, "true\ntrue\n");
    let note = |hz, ms| Note { hz, ms };
    let notes = [note(440, 200), note(0, 50), note(880, 200)];
    let play = SoundCmd::Play(notes.into_iter().collect());
    assert_eq!(p.sounds, [(0, play), (1000, SoundCmd::Stop)]);
}

#[test]
fn what_cannot_be_played_is_an_error() {
    let dir = Dir::new("sound-bad");
    // Each of them as an app might write it.
    let main = r#"
        local big, long = {}, {}
        for i = 1, 33 do big[i] = { 440, 10 } end
        for i = 1, 6 do long[i] = { 440, 2000 } end
        local bad = {
          {}, { 440, 200 }, { {} }, { { 440 } }, { { 440, 200, 1 } }, { { hz = 440, ms = 200 } },
          { { "440", 200 } }, { { 99, 200 } }, { { 4001, 200 } }, { { 440, 9 } }, { { 440, 2001 } },
          { { -1, 200 } }, { { 440.5, 200 } }, "440", 440, true, big, long,
        }
        local n = 0
        for _, notes in ipairs(bad) do
          local ok = pcall(sound.play, notes)
          if not ok then n = n + 1 end
        end
        print(n == #bad, pcall(sound.play), pcall(sound.play, nil))
        local huge = {}
        for i = 1, 1000 do huge[i] = { 440, 10 } end
        print(sound.play(huge))
    "#;
    let app = dir.app("fullscreen,sound", main);
    let p = dir
        .play(app, &["wait 5000"], Play::default())
        .expect("it opens");
    assert_eq!(p.end, End::Finished, "{}", p.log);
    let mut lines = p.log.lines();
    let first = lines.next().unwrap_or_default();
    assert!(first.starts_with("true\tfalse\t"), "{first}");
    assert_eq!(lines.next(), Some("nil\ttoo big"));
    assert_eq!(p.sounds, []);
}

#[test]
fn an_app_without_the_permission_plays_nothing() {
    let dir = Dir::new("sound-denied");
    let main = "print(pcall(sound.play, {{440, 100}})) print(pcall(sound.stop))";
    let p = dir.run(main, &["wait 1"]);
    assert_eq!(p.log.matches("false\t").count(), 2, "{}", p.log);
    assert_eq!(p.sounds, []);
}

#[test]
fn an_app_that_plays_in_a_loop_is_slowed_down() {
    let dir = Dir::new("sound-loop");
    let main = "for i = 1, 23 do sound.play({{440, 10}}) end print(timer.now())";
    let app = dir.app("fullscreen,sound", main);
    let p = dir
        .play(app, &["wait 9000"], Play::default())
        .expect("it opens");
    assert_eq!(p.end, End::Finished);
    // Three at once, then one in 100 ms.
    let at: Vec<u64> = p.sounds.iter().map(|(at, _)| *at).collect();
    assert_eq!(at[..5], [0, 0, 0, 100, 200]);
    assert_eq!((at.len(), at[22]), (23, 2_000));
}

#[test]
fn the_gps_step_reads_off_nofix_cold_and_a_place() {
    use super::device::Gps;
    let one = |s: &str| steps_of(&[s]);
    assert_eq!(one("gps off"), [Step::Gps(Gps::Off)]);
    assert_eq!(one("gps nofix"), [Step::Gps(Gps::NoFix)]);
    assert_eq!(one("gps cold"), [Step::Gps(Gps::Cold)]);
    assert_eq!(
        one("gps 48.1173 -11.5167"),
        [Step::Gps(Gps::At(48_117_300, -11_516_700))]
    );
    assert_eq!(
        one("gps 90 180"),
        [Step::Gps(Gps::At(90_000_000, 180_000_000))]
    );
    assert_eq!(one("gps -0.000001 0"), [Step::Gps(Gps::At(-1, 0))]);
    for bad in [
        "gps",
        "gps on",
        "gps 1",
        "gps 1 2 3",
        "gps a b",
        "gps 90.1 0",
        "gps 0 180.5",
        "gps nan 0",
        "gps 0 inf",
        "gps OFF",
        "gps  off",
    ] {
        assert!(Step::parse(bad).is_err(), "{bad:?}");
    }
}
