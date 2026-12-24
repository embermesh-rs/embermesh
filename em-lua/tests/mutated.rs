//! Scripts with random changes: whatever comes out, the interpreter must end it in time, keep its
//! own checks quiet (they are on in debug builds, the memory block's too) and stay inside its
//! block. The same numbers come out in every run, so a failure can be repeated.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use common::{
    Answer, End, Event, Options, Permissions, Phase, PresentErr, Script, Source, StopFlag,
    run_serving,
};

const SCRIPTS: [&str; 6] = [
    include_str!("scripts/strings.lua"),
    include_str!("scripts/tables.lua"),
    include_str!("scripts/flow.lua"),
    include_str!("scripts/game.lua"),
    include_str!("scripts/bad.lua"),
    include_str!("scripts/calls.lua"),
];

const UTIL: Source = Source {
    name: "util.lua",
    text: b"return {name = ..., clamp = function(v, a, b) return math.max(a, math.min(b, v)) end}",
};

/// Pieces that are more likely to matter than random bytes.
const PIECES: [&str; 44] = [
    "nil",
    "0",
    "-1",
    "1e308",
    "0/0",
    "math.maxinteger",
    "math.mininteger",
    "1<<31",
    "1<<62",
    "{}",
    "''",
    "('x'):rep(9999)",
    "...",
    "print",
    "t",
    "s",
    "setmetatable({},{__index=print})",
    "end ",
    " do ",
    " function() ",
    ")",
    "(",
    "}",
    "[",
    "]]",
    "[[",
    "::a::",
    " goto a ",
    "<close>",
    "coroutine.yield()",
    "coroutine.wrap(print)",
    "collectgarbage()",
    "error()",
    "%",
    "\\",
    "\"",
    "\0",
    "\x1b",
    "\u{ff}",
    "\n",
    "ui.page",
    "store.set",
    "{{{{1}}}}",
    "items=t",
];

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % n.max(1)
    }

    /// A part of `from`: its start and its end.
    fn part(&mut self, from: &[u8]) -> (usize, usize) {
        let start = self.below(from.len());
        let len = 1 + self.below(40);
        (start, (start + len).min(from.len()))
    }

    fn mutate(&mut self, text: &mut Vec<u8>) {
        for _ in 0..1 + self.below(2) {
            let (a, b) = self.part(text);
            match self.below(7) {
                0 if a < text.len() => text[a] = self.below(256) as u8,
                1 => drop(text.drain(a..b)),
                2 => {
                    let copy = text[a..b].to_vec();
                    let at = self.below(text.len());
                    text.splice(at..at, copy);
                }
                3 => {
                    let other = SCRIPTS[self.below(SCRIPTS.len())].as_bytes();
                    let (c, d) = self.part(other);
                    text.splice(a..a, other[c..d].iter().copied());
                }
                _ => {
                    // Over a word, so that the result still parses now and then.
                    let word = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_';
                    let end = a + text[a..].iter().take_while(|c| word(c)).count();
                    let piece = PIECES[self.below(PIECES.len())];
                    text.splice(a..end, piece.bytes());
                }
            }
        }
    }
}

fn try_one(text: &[u8], random: &mut Random) -> End {
    let options = Options {
        block: [64, 128, 256, 1024][random.below(4)] * 1024,
        limit: Duration::from_millis(300),
        fuel: Some(100),
        permissions: Permissions {
            fullscreen: random.below(8) != 0,
        },
        stack: [16, 64, 768][random.below(3)] * 1024,
        seed: random.below(1000) as u32,
        ..Options::default()
    };
    let stop = std::sync::Arc::new(StopFlag::new());
    let mut host = Script::new(&stop);
    host.refuse = [PresentErr::Screen].into();
    host.events = [
        (1010, Event::Key(b'a')),
        (1020, Event::Ball { dx: 3, dy: -128 }),
        (1030, Event::Redraw),
        (
            1040,
            Event::Touch {
                x: 65535,
                y: 9,
                phase: Phase::Move,
            },
        ),
        (9999, Event::Click),
        (9999, Event::News),
        (9999, Event::Answer { code: 1 }),
    ]
    .into();
    // Pages are numbered from 1, so some of these are for one that is there.
    for _ in 0..random.below(20) {
        let event = Event::Ui {
            page: random.below(6) as u8,
            item: [1, 2, 3, 4, 254, 255][random.below(6)],
            arg: random.below(4) as u16,
        };
        host.events.push_back((10_000, event));
    }
    host.answers = (0..random.below(12))
        .map(|_| match random.below(3) {
            // Else no page would ever be shown.
            0 => Answer::new(0, &[2]),
            _ => Answer::random(&mut |n| random.below(n)),
        })
        .collect();
    host.answers_again = random.below(4) != 0;
    let src = [
        Source {
            name: "main.lua",
            text,
        },
        UTIL,
    ];
    let ran = run_serving(&src, &options, &stop, host).expect("the app loads");
    assert!(ran.stopped_in.unwrap_or_default() < Duration::from_millis(200));
    assert!(ran.host.calls_after_stop <= 1);
    ran.end
}

#[test]
fn the_scripts_run_as_they_are() {
    for (i, text) in SCRIPTS.iter().enumerate() {
        let mut ran = common::app(
            &[
                ("main.lua", text),
                ("util.lua", str::from_utf8(UTIL.text).expect("ASCII")),
            ],
            &Options::default(),
            |h| h.events = [(1010, Event::Key(b'x')), (1500, Event::Key(b'q'))].into(),
        );
        let log = ran.host.take_log();
        if i == 4 {
            let e = "error object is a table value".try_into().expect("short");
            assert_eq!(ran.end, End::Error(e), "{log}");
        } else {
            assert_eq!(ran.end, End::Finished, "script {i}: {log}");
        }
    }
}

#[test]
fn mutated_scripts_do_no_harm() {
    const THREADS: u64 = 8;
    const EACH: u32 = 1000;
    let parsed = AtomicU32::new(0);
    std::thread::scope(|s| {
        for t in 1..=THREADS {
            let parsed = &parsed;
            s.spawn(move || {
                let mut random = Random(t.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                for i in 0..EACH {
                    let mut text = SCRIPTS[random.below(SCRIPTS.len())].as_bytes().to_vec();
                    random.mutate(&mut text);
                    // For whoever looks for the script a crash came from.
                    if std::env::var_os("EM_LUA_SHOW").is_some() {
                        eprintln!("--- {t}/{i}\n{}", String::from_utf8_lossy(&text));
                    }
                    let end = try_one(&text, &mut random);
                    if !matches!(&end, End::Error(e) if e.contains(" near ")) {
                        parsed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let parsed = parsed.into_inner();
    // Else the mutations are too wild to test anything but the parser.
    assert!(parsed > 1000, "only {parsed} got past the parser");
}
