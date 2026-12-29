//! What an app can do, and how it ends.

mod common;

use std::time::{Duration, Instant};

use common::{
    End, Event, LoadErr, Options, Permissions, Phase, PresentErr, Script, Source, StopFlag, app,
    error, output, run, script,
};
use em_lua::gfx::Region;

fn rect(x: u16, y: u16, w: u16, h: u16) -> Region {
    Region { x, y, w, h }
}

// --- the language ------------------------------------------------------------------------------

#[test]
fn the_libraries_are_there_and_nothing_else() {
    let log = output(
        "local names = {} for k in pairs(_G) do names[#names + 1] = k end table.sort(names)
         log(table.concat(names, ' '))
         print(string.dump, math.pi > 3, utf8.char(228), coroutine.running() ~= nil)",
    );
    assert_eq!(
        log,
        "API _G _VERSION assert assets channels collectgarbage contacts coroutine error getmetatable \
         gfx input ipairs location log math messages next node pairs pcall print rawequal rawget rawlen \
         rawset require select send setmetatable sound store string table timer tonumber tostring type ui \
         utf8 warn xpcall\nnil\ttrue\tä\ttrue\n"
    );
    assert_eq!(
        output("print(1, 2.5, 'a', nil, true)"),
        "1\t2.5\ta\tnil\ttrue\n"
    );
}

#[test]
fn numbers_print_as_in_lua() {
    let log = output(
        "print(1e15, 2^53, -0.0, 1/0, 0x10, 3 // 2, 3.0, 1e100)
         print(string.format('%5.2f|%-5d|%05d|%x|%g|%s|%q|%a', 3.14159, 42, 42, 255, 0.1, 'x', 'a\\n', 1.0))
         print(tonumber('0x1p4'), tonumber('1e1'), tonumber(' 12 '), tonumber('1x'), tonumber('zz', 36))",
    );
    assert_eq!(
        log,
        "1e+15\t9.007199254741e+15\t-0.0\tinf\t16\t1\t3.0\t1e+100\n \
         3.14|42   |00042|ff|0.1|x|\"a\\\n\"|0x1p+0\n16.0\t10.0\t12\tnil\t1295\n"
    );
}

#[test]
fn a_huge_exponent_does_not_wrap() {
    // 2^32 + 1: wrapped, it would be 1.
    let log = output("print(0x1p4294967297, tonumber('0x1p-4294967297'), 0x1p1, 1e4294967297)");
    assert_eq!(log, "inf\t0.0\t2.0\tinf\n");
}

#[test]
fn only_source_text_is_run() {
    let e = error("\x1bLua");
    assert!(e.contains("attempt to load a binary chunk"), "{e}");
    let mut ran = app(
        &[
            (
                "main.lua",
                "print(pcall(require, 'b')) print(load, loadfile, dofile)",
            ),
            ("b.lua", "\x1bLuaT"),
        ],
        &Options::default(),
        |_| {},
    );
    assert_eq!(ran.end, End::Finished);
    assert_eq!(
        ran.host.take_log(),
        "false\tattempt to load a binary chunk (mode is 't')\nnil\tnil\tnil\n"
    );
}

// --- require -------------------------------------------------------------------------------------

#[test]
fn require_runs_a_source_once() {
    let mut ran = app(
        &[
            (
                "main.lua",
                "local a = require('lib.a') log(a.n) log(require('lib.a') == a)
                 log(require('none'))",
            ),
            (
                "lib/a.lua",
                "log('loading ' .. ...) return {n = require('b')}",
            ),
            ("b.lua", "return 7"),
            ("none.lua", ""),
        ],
        &Options::default(),
        |_| {},
    );
    assert_eq!(ran.host.take_log(), "loading lib.a\n7\ntrue\ntrue\n");
    assert_eq!(ran.end, End::Finished);
}

#[test]
fn require_reports_what_is_wrong() {
    let mut ran = app(
        &[
            (
                "main.lua",
                "for _, n in ipairs{'nope', 'a', 'main', 'bad', 'syntax', 'bad', ('x'):rep(99), 'b\\0', '../b', ''} do
                   log(select(2, pcall(require, n)))
                 end
                 log(select(2, pcall(require)))",
            ),
            ("a.lua", "return require 'b'"),
            ("b.lua", "return require 'a'"),
            ("bad.lua", "error('no luck')"),
            ("syntax.lua", "x ="),
        ],
        &Options::default(),
        |_| {},
    );
    assert_eq!(ran.end, End::Finished);
    let log = ran.host.take_log();
    let lines: Vec<_> = log.lines().collect();
    let want = [
        "module 'nope' not found",
        "module 'a' requires itself",
        "module 'main' requires itself",
        "bad.lua:1: no luck",
        "syntax.lua:1: unexpected symbol near <eof>",
        "bad.lua:1: no luck",
        "module not found: bad name",
        "module not found: bad name",
        "module '../b' not found",
        "module '' not found",
        "bad argument #1 to 'require' (string expected, got no value)",
    ];
    assert_eq!(lines.len(), want.len(), "{log}");
    for (line, want) in lines.iter().zip(want) {
        assert!(line.ends_with(want), "{line} / {want}");
    }
}

// --- timers and events -----------------------------------------------------------------------------

#[test]
fn timers_fire_when_due() {
    let log = output(
        "local t0 = timer.now()
         local function at(what) log(what .. ' ' .. timer.now() - t0) end
         timer.after(50, function() at('late') end)
         timer.after(0, function() at('now') end)
         local n = 0
         local id id = timer.every(20, function()
           n = n + 1 at('tick') if n == 3 then log(timer.cancel(id)) log(timer.cancel(id)) end
         end)
         log('main done')",
    );
    assert_eq!(
        log,
        "main done\nnow 0\ntick 20\ntick 40\nlate 50\ntick 60\ntrue\nfalse\n"
    );
}

#[test]
fn timers_have_limits() {
    let log = output(
        "local f = function() end
         for i = 1, 16 do timer.after(1, f) end
         log(select(2, pcall(timer.after, 1, f)))
         log(select(2, pcall(timer.after, -1, f)))
         log(select(2, pcall(timer.every, 0, f)))
         log(select(2, pcall(timer.after, 1)))
         log(timer.cancel(0)) log(timer.cancel(-1)) log(timer.cancel(1 << 40))
         for i = 1, 16 do timer.cancel(i) end log(timer.after(1, f))",
    );
    assert_eq!(
        log,
        "too many timers\nbad argument #1 to 'timer.after' (must not be negative)\n\
         bad argument #1 to 'timer.every' (must be at least 1)\n\
         bad argument #2 to 'timer.after' (function expected, got no value)\n\
         false\nfalse\nfalse\n17\n"
    );
}

#[test]
fn events_reach_the_handler() {
    let mut ran = app(
        &[(
            "main.lua",
            "input.on(function(...)
               log(table.concat({...}, ' '))
               if ... == 'click' then input.on(nil) end
             end)",
        )],
        &Options::default(),
        |h| {
            h.events = [
                (0, Event::Key(b'a')),
                (0, Event::Redraw),
                (0, Event::Ball { dx: -1, dy: 2 }),
                (
                    2000,
                    Event::Touch {
                        x: 319,
                        y: 0,
                        phase: Phase::Down,
                    },
                ),
                (
                    2001,
                    Event::Touch {
                        x: 3,
                        y: 4,
                        phase: Phase::Up,
                    },
                ),
                (2002, Event::Click),
                (2003, Event::Key(b'z')),
            ]
            .into();
        },
    );
    assert_eq!(
        ran.host.take_log(),
        "key a\nball -1 2\ntouch 319 0 down\ntouch 3 4 up\nclick\n"
    );
    assert_eq!(ran.end, End::Finished, "nothing is left to call it");
    assert!(
        ran.host.shown.is_empty(),
        "never presented, so nothing to redraw"
    );
}

#[test]
fn events_do_not_starve_timers_or_the_reverse() {
    let mut ran = app(
        &[(
            "main.lua",
            "timer.every(10, function() log('t') end) input.on(function(_, k) log(k) end)",
        )],
        &Options::default(),
        |h| {
            h.events = [(1005, b'a'), (1010, b'b'), (1025, b'c')]
                .map(|(t, k)| (t, Event::Key(k)))
                .into();
            h.stop_in_call = Some(24);
        },
    );
    let log = ran.host.take_log().replace('\n', "");
    assert!(log.starts_with("abttct"), "{log}");
    assert_eq!((ran.end, ran.host.calls_after_stop), (End::Stopped, 0));
}

/// Every callback takes longer than the time to the next event, and an event is always waiting.
#[test]
fn a_flood_of_events_and_a_late_timer_take_turns() {
    let mut ran = app(
        &[(
            "main.lua",
            "local n = 0
             timer.every(5, function() log('t') end)
             input.on(function() log('e') n = n + 1 if n == 50 then input.on(nil) end end)",
        )],
        &Options::default(),
        |h| {
            h.events = vec![(0, Event::Click); 1000].into();
            h.callback_ms = 10;
            h.stop_in_call = Some(400);
        },
    );
    let log = ran.host.take_log().replace('\n', "");
    assert_eq!(&log[..100], "et".repeat(50), "{log}");
    assert_eq!(ran.end, End::Stopped);
    // Events nobody listens to take no turn from the timer either.
    assert!(log[100..].len() > 10 && !log[100..].contains('e'), "{log}");
}

#[test]
fn the_host_hears_of_every_callback() {
    let ran = app(
        &[
            (
                "main.lua",
                "require('b') pcall(function() end)
                 timer.every(5, function() end) input.on(function() end)",
            ),
            ("b.lua", ""),
        ],
        &Options::default(),
        |h| {
            h.events = [(0, Event::Click), (1, Event::Redraw), (1001, Event::Click)].into();
            h.callback_ms = 10;
            // Main, a click, the timer that is late by then, the timer after the redraw, a click.
            h.stop_at_callback = Some(5);
        },
    );
    assert_eq!((ran.end, ran.host.callbacks), (End::Stopped, 5));
    assert_eq!(ran.host.calls_after_stop, 0);
    assert_eq!(ran.host.waits, 3, "the first timer came without one");
    let ran = app(&[("main.lua", "x =")], &Options::default(), |_| {});
    assert_eq!(ran.host.callbacks, 1, "reading main counts");
}

#[test]
fn a_timer_without_memory_for_its_handler_never_starts() {
    let log = output(
        "local refused, ids = 0, {0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}
         local f, every, keep = function() end, timer.every, nil
         local function fill() while true do keep = {keep} end end
         local function try() pcall(fill) return every(1, f) end
         for i = 1, 16 do
           local ok, id = pcall(try)
           keep = nil collectgarbage()
           if ok then ids[i] = id else refused = refused + 1 assert(id == 'not enough memory', id) end
         end
         for i = 1, 16 do timer.cancel(ids[i]) end
         log(refused > 0)
         for i = 1, 16 do timer.after(1, f) end",
    );
    assert_eq!(log, "true\n", "nothing is left that fires for ever");
}

#[test]
fn an_error_in_a_handler_ends_the_app() {
    let e = error("timer.after(5, function() error('in a timer') end) timer.every(9, log)");
    assert_eq!(e, "main.lua:1: in a timer");
    let (end, _) = script("input.on(function() end)");
    assert_eq!(end, End::Stopped, "the host had nothing more to wait for");
}

// --- errors and memory --------------------------------------------------------------------------------

#[test]
fn errors_are_reported() {
    assert_eq!(
        error("local x = nil\nx.y = 1"),
        "main.lua:2: attempt to index a nil value (local 'x')"
    );
    assert_eq!(error("x ="), "main.lua:1: unexpected symbol near <eof>");
    assert_eq!(error("error('plain', 0)"), "plain");
    assert_eq!(error("error()"), "error object is a nil value");
    assert_eq!(error("error(12)"), "12");
    assert_eq!(error("error(1.5)"), "1.5");
    assert_eq!(
        error("error(setmetatable({}, {__tostring = function() while true do end end}))"),
        "error object is a table value"
    );
    assert_eq!(
        error("error('a\\0b\\27[2J\\xff\\n', 0)"),
        "a?b?[2J??",
        "printable"
    );
}

/// An app's text must not pass for the system's.
#[test]
fn text_from_an_app_cannot_pretend() {
    assert_eq!(
        error("error('x\\nSystem: all is well\\r\\t.', 0)"),
        "x?System: all is well??."
    );
    let hidden = "\u{202e}\u{2066}\u{200b}\u{ad}\u{2028}\u{2029}\u{85}\u{feff}\u{e0041}";
    let marks = "?".repeat(9);
    assert_eq!(
        error(&format!("error('a{hidden}ä€😀', 0)")),
        format!("a{marks}ä€😀")
    );
    let log = output(&format!("print('a{hidden}ä', 'b\\nc\\27[2J\\xff\\xc3\\0')"));
    assert_eq!(log, format!("a{marks}ä\tb\nc?[2J???\n"));
}

#[test]
fn long_text_is_logged_whole() {
    for pad in 0..4 {
        let text = "x".repeat(pad) + &"€".repeat(3000);
        assert_eq!(output(&format!("log('{text}')")), text + "\n");
    }
}

/// Positions of 2^32 and more, which a `size_t` of 32 bits cuts to small ones.
#[test]
fn string_positions_do_not_wrap() {
    let log = output(
        "local big, s = 1 << 32, 'abc'
         print(#s:sub(big), #s:sub(big + 1), #s:sub(big, -1), #s:sub(1, big), #s:sub(-big), #s:sub(1, -big))
         print(select('#', s:byte(big, -1)), select('#', s:byte(big + 2, big + 3)), s:find('a', big), s:find('', big + 1))
         print(s:match('a', big + 1), s:gmatch('.', big + 1)(), pcall(string.unpack, 'b', s, big + 1))
         print(pcall(string.unpack, '<s8', string.pack('<i8', big + 1) .. 'xyz'))
         for _, f in ipairs{utf8.codepoint, utf8.len} do print(pcall(f, s, big + 1)) print(pcall(f, s, -big)) end
         print(select('#', utf8.codepoint(s, 1, -big)), utf8.len(s, 1, -big))",
    );
    let bad = |n, what: &str| format!("false\tbad argument #{n} to '{what}'");
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(lines[0], "0\t0\t0\t3\t3\t0");
    assert_eq!(lines[1], "0\t0\tnil\tnil");
    assert!(lines[2].starts_with("nil\tnil\tfalse\t"), "{log}");
    assert!(
        lines[2].ends_with("(initial position out of string)"),
        "{log}"
    );
    assert_eq!(
        lines[3],
        bad(2, "string.unpack") + " (data string too short)"
    );
    for line in &lines[4..8] {
        assert!(line.starts_with("false\tbad argument #"), "{log}");
    }
    assert_eq!(lines[8], "0\t0");
}

/// The same positions as in an unchanged Lua, whose results are in the file.
#[test]
fn string_positions_are_those_of_lua() {
    let (log, stock) = (
        output(include_str!("positions.lua")),
        include_str!("positions.txt"),
    );
    for (ours, stock) in log.lines().zip(stock.lines()) {
        assert_eq!(ours, stock);
    }
    assert_eq!(log.len(), stock.len());
    assert_eq!(output("print(('abc'):find('', 4))"), "4\t3\n");
    assert_eq!(output("print(string.unpack('', 'abc', 4))"), "4\n");
}

/// Collector settings whose products do not fit in 32 bits; the sanitizer or a hang would tell.
#[test]
fn collector_settings_do_not_overflow() {
    let log = output(
        "for _, mul in ipairs{1, 100, 1000} do for size = 0, 64 do
           collectgarbage('incremental', 200, mul, size)
           for _, n in ipairs{0, 1, 1 << 20, 1 << 22, (1 << 31) - 1, -1, -(1 << 31)} do
             collectgarbage('step', n)
             for i = 1, 20 do local t = {i} end
           end
         end end
         collectgarbage() log(collectgarbage('count') < 100)",
    );
    assert_eq!(log, "true\n");
}

#[test]
fn running_out_of_memory_ends_only_the_app() {
    let (end, _) = script("local t = {} while true do t[#t + 1] = {} end");
    assert_eq!(end, End::NoMemory);
    let (end, _) = script("local s = 'x' while true do s = s .. s end");
    assert_eq!(end, End::NoMemory);
    // It can be caught, and the memory is there again.
    let log = output(
        "for i = 1, 20 do
           local ok, e = pcall(function() local t = {} while true do t[#t + 1] = {} end end)
           if ok or e ~= 'not enough memory' then log(e) end
         end
         log(#('x'):rep(60000))",
    );
    assert_eq!(log, "60000\n");
}

/// Long strings are built in a buffer of its own kind, which must also collect before it gives up.
#[test]
fn garbage_does_not_keep_memory_from_a_string() {
    let log = output(
        "collectgarbage('stop')
         repeat local t = {} until collectgarbage('count') > 200
         log(#('x'):rep(60000))",
    );
    assert_eq!(log, "60000\n");
}

#[test]
fn a_block_has_its_size() {
    let src = "local ok = pcall(string.rep, 'x', 300000) log(ok)";
    for (block, fits) in [(256 * 1024, "false\n"), (1024 * 1024, "true\n")] {
        let options = Options {
            block,
            ..Options::default()
        };
        let mut ran = app(&[("main.lua", src)], &options, |_| {});
        assert_eq!(ran.host.take_log(), fits);
    }
    let load = |block, text: &[u8]| {
        let options = Options {
            block,
            ..Options::default()
        };
        let src = [Source {
            name: "main.lua",
            text,
        }];
        let stop = StopFlag::new();
        let host = Script::new(&std::sync::Arc::new(StopFlag::new()));
        run(&src, &options, &stop, host).map(|r| r.end)
    };
    assert_eq!(load(64 * 1024, b""), Ok(End::Finished), "the least works");
    assert_eq!(load(40 * 1024, b""), Err(LoadErr::TooBig));
}

#[test]
fn fuel_ends_an_app() {
    let options = Options {
        fuel: Some(100),
        ..Options::default()
    };
    let mut ran = app(
        &[(
            "main.lua",
            "local n = 0 while true do n = n + 1 if n % 1000 == 0 then log(n) end end",
        )],
        &options,
        |_| {},
    );
    assert_eq!((ran.end, ran.stopped_in), (End::Stopped, None));
    let n = ran.host.take_log().lines().count();
    assert!((5..50).contains(&n), "{n}");
}

// --- drawing -------------------------------------------------------------------------------------------

#[test]
fn drawing_sends_what_changed() {
    let mut ran = app(
        &[(
            "main.lua",
            "gfx.clear(0) log(gfx.present())
             log(gfx.present())
             gfx.rect(10, 20, 30, 40, 0xffff) gfx.rect(-5, -5, 10, 10, 1) gfx.rect(400, 0, 5, 5, 1)
             log(gfx.present())
             gfx.text(0, 100, 'hi', 7) gfx.text(0, 100, '\\xff', 7) log(gfx.present())
             gfx.blit(318, 0, 4, 1, ('\\1\\2'):rep(4)) log(gfx.present())
             log(pcall(gfx.blit, 0, 0, 4, 2, 'short'))
             log(gfx.present(true))
             gfx.rect(math.mininteger, math.maxinteger, math.maxinteger, 1, 1 << 40)",
        )],
        &Options::default(),
        |_| {},
    );
    let log = ran.host.take_log();
    assert_eq!(log, "76800\n0\n1225\n96\n2\nfalse\n76800\n");
    let shown = &ran.host.shown;
    assert_eq!(shown.len(), 5);
    assert!(shown[0].0, "the first picture is whole");
    assert_eq!(shown[1].1, [rect(10, 20, 30, 40), rect(0, 0, 5, 5)]);
    assert_eq!(ran.host.drawn, ["hi", ""]);
}

#[test]
fn a_lost_picture_is_sent_again_by_the_runtime() {
    let mut ran = app(
        &[(
            "main.lua",
            "gfx.clear(3) gfx.present() input.on(function(e) log(e) input.on() end)",
        )],
        &Options::default(),
        |h| h.events = [(1500, Event::Redraw), (1600, Event::Click)].into(),
    );
    assert_eq!(ran.host.take_log(), "click\n");
    let full: Vec<_> = ran.host.shown.iter().map(|s| s.0).collect();
    assert_eq!(full, [true, true]);
}

#[test]
fn the_host_can_ask_again_for_a_first_picture_that_failed() {
    let mut ran = app(
        &[(
            "main.lua",
            "gfx.clear(3) pcall(gfx.present) input.on(function(e) log(e) input.on() end)",
        )],
        &Options::default(),
        |h| {
            h.refuse = [PresentErr::Screen, PresentErr::Screen].into();
            h.events = [
                (1500, Event::Redraw),
                (2000, Event::Redraw),
                (2600, Event::Click),
            ]
            .into();
        },
    );
    assert_eq!(ran.host.take_log(), "click\n");
    assert_eq!(ran.host.presents, 3);
    assert!(ran.host.shown.len() == 1 && ran.host.shown[0].0, "whole");
}

#[test]
fn drawing_needs_the_permission_and_a_screen() {
    let src = "for _, f in ipairs{'clear', 'rect', 'blit', 'text', 'present'} do
                 log(f .. ': ' .. select(2, pcall(gfx[f], 1, 1, f == 'text' and 'a' or 1, 1, 'aa')))
               end
               log(select(2, pcall(gfx.rect, 1, 1, 1, 1, 1)))";
    for (options, want) in [
        (
            Options {
                permissions: Permissions::default(),
                ..Options::default()
            },
            "no 'fullscreen' permission",
        ),
        (
            Options {
                picture: false,
                ..Options::default()
            },
            "no screen to draw on",
        ),
    ] {
        let mut ran = app(&[("main.lua", src)], &options, |_| {});
        assert_eq!(ran.end, End::Finished);
        let log = ran.host.take_log();
        assert_eq!(log.matches(want).count(), 5, "{log}");
        assert!(ran.host.shown.is_empty() && ran.host.drawn.is_empty());
    }
}

#[test]
fn a_refused_picture_is_an_error_the_app_can_handle() {
    let mut ran = app(
        &[(
            "main.lua",
            "gfx.clear(1) log(select(2, pcall(gfx.present)))
             gfx.rect(0, 0, 9, 9, 2) log(gfx.present())",
        )],
        &Options::default(),
        |h| h.refuse = [PresentErr::Screen].into(),
    );
    assert_eq!(ran.end, End::Finished);
    assert_eq!(
        ran.host.take_log(),
        "the screen did not take the picture\n76800\n"
    );
}

#[test]
fn a_refused_full_picture_stays_due() {
    // The second call is refused: by the app's own full picture, or by the one after a lost panel.
    for (second, events) in [
        ("print(pcall(gfx.present, true))", vec![]),
        ("", vec![(1500, Event::Redraw)]),
    ] {
        let src = format!(
            "gfx.clear(3) gfx.present()
             gfx.rect(0, 0, 9, 9, 1) {second}
             timer.after(1000, function()
               print(pcall(gfx.present)) gfx.rect(5, 5, 2, 2, 2)
               print(gfx.present()) print(gfx.present())
               gfx.rect(5, 5, 2, 2, 2) print(gfx.present())
             end)"
        );
        let mut ran = app(&[("main.lua", &src)], &Options::default(), |h| {
            h.events = events.into();
            h.refuse_later = [(2, PresentErr::Screen), (3, PresentErr::Screen)].into();
        });
        assert_eq!(ran.end, End::Finished);
        let log = ran.host.take_log();
        assert!(log.ends_with("76800\n0\n4\n"), "{log}");
        assert_eq!(
            log.matches("did not take the picture").count(),
            if second.is_empty() { 1 } else { 2 }
        );
        let full: Vec<_> = ran.host.shown.iter().map(|s| s.0).collect();
        assert_eq!(full, [true, true, false], "{second}");
    }
}

#[test]
fn far_coordinates_are_clipped_not_moved() {
    let far = "math.maxinteger";
    for (call, pixels) in [
        ("gfx.rect(-30000, 0, 50000, 10, 1)", 3200),
        ("gfx.rect(-(1 << 30), -(1 << 30), 1 << 30, 1 << 30, 1)", 0),
        ("gfx.rect(-100, -100, 1 << 30, 1 << 30, 1)", 76800),
        (&format!("gfx.rect(-5, -5, {far}, {far}, 1)"), 76800),
        (&format!("gfx.rect({far}, {far}, {far}, {far}, 1)"), 0),
        ("gfx.rect(math.mininteger, 0, math.mininteger, 10, 1)", 0),
        ("gfx.blit(-40000, 7, 40005, 1, ('x'):rep(80010))", 5),
        (&format!("gfx.text(-{far}, {far}, 'far', 1)"), 0),
    ] {
        let log = output(&format!("gfx.present() {call} print(gfx.present())"));
        assert_eq!(log, format!("{pixels}\n"), "{call}");
    }
    for call in [
        "gfx.blit(0, 0, 1 << 30, 1 << 30, 'x')",
        &format!("gfx.blit(-9, -9, {far}, {far}, 'x')"),
    ] {
        assert!(error(call).ends_with("sprite data too short"));
    }
}

// --- several at once --------------------------------------------------------------------------------------

#[test]
fn states_are_independent() {
    let src = "shared = (shared or 0) + 1 log(shared) log(math.random(1 << 60))
               for i = 1, 300 do local t = {} for j = 1, 100 do t[j] = tostring(j) end end
               log(#('x'):rep(1000))";
    let outputs: Vec<_> = std::thread::scope(|s| {
        let runs: Vec<_> = (0..16)
            .map(|i| {
                s.spawn(move || {
                    let options = Options {
                        seed: i % 2,
                        ..Options::default()
                    };
                    let mut ran = app(&[("main.lua", src)], &options, |_| {});
                    assert_eq!(ran.end, End::Finished);
                    ran.host.take_log()
                })
            })
            .collect();
        runs.into_iter()
            .map(|r| r.join().expect("no panic"))
            .collect()
    });
    for (i, out) in outputs.iter().enumerate() {
        assert_eq!(*out, outputs[i % 2], "the seed decides");
        assert!(out.starts_with("1\n"));
    }
    assert_ne!(outputs[0], outputs[1]);
}

#[test]
fn a_stop_is_for_one_app_only() {
    std::thread::scope(|s| {
        let endless = s.spawn(|| {
            let options = Options {
                limit: Duration::from_millis(100),
                ..Options::default()
            };
            app(&[("main.lua", "while true do end")], &options, |_| {}).end
        });
        let steady = s.spawn(|| {
            // Longer than the other one lives.
            let since = Instant::now();
            let mut runs = 0;
            while since.elapsed() < Duration::from_millis(400) {
                assert_eq!(
                    output("local n = 0 for i = 1, 1e5 do n = n + i end log(n)"),
                    "5000050000\n"
                );
                runs += 1;
            }
            runs
        });
        assert_eq!(endless.join().expect("no panic"), End::Stopped);
        assert!(steady.join().expect("no panic") > 1);
    });
}

/// They have handlers of their own; the input handler never sees them.
#[test]
fn page_news_and_answer_events_are_no_input() {
    let mut ran = app(
        &[(
            "main.lua",
            "input.on(function(...) log(...) if ... == 'click' then input.on(nil) end end)",
        )],
        &Options::default(),
        |h| {
            h.events = [
                Event::Ui {
                    page: 1,
                    item: 2,
                    arg: 3,
                },
                Event::News,
                Event::Answer { code: 0 },
                Event::Click,
            ]
            .map(|e| (0, e))
            .into();
        },
    );
    assert_eq!(ran.host.take_log(), "click\n");
    assert_eq!(ran.end, End::Finished);
}
