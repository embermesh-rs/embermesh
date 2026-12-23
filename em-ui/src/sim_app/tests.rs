//! Whole apps on the simulated device: the two samples in `apps/`, and small ones for what can go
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
use crate::geom::WIDTH;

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
        let mut cfg = String::from("api=1\nid=TEST\nname=Test\nversion=1\n");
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
    let p = dir.sample("SNAKE", &[&EATS[..], &["hold"]].concat());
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
        let p = dir.play(app.clone(), &["hold"], how).expect("it opens");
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
    // One that asks for what the firmware does not serve does not open at all.
    let app = dir.app("messages.read", main);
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
        "", "jump", "tap 1", "tap a b", "wait", "wait x", "shot", "shot a/b", "up x", "type",
    ] {
        assert!(Step::parse(bad).is_err(), "{bad:?}");
    }
    assert_eq!(steps_of(&["up 3", "type ab", "tap 1 2", "wait 5"]).len(), 8);
}
