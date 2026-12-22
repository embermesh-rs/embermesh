//! Apps that try to outlive their stop, to escape, or to break the interpreter.
//!
//! After a stop an app has [`BOUND`] to end, whatever it is doing, and no instruction of it runs
//! any more. The attacks below log in every place that would run after an error or a return, so
//! any code that did run shows up as a call to the host or in the output.

mod common;

use std::time::Duration;

use common::{End, Options, PresentErr, Ran, Script, app, error, output, script};

/// The time from the stop to the end. The build has Lua's internal checks on, which make it
/// several times slower.
const BOUND: Duration = Duration::from_millis(200);

/// Puts `attack` (the body of a function) behind everything that could catch a stop.
fn guarded(attack: &str) -> String {
    format!(
        "local function attack() {attack} end
         local function after(m) log('after') return m end
         log('ready')
         local function again()
           while true do xpcall(attack, after) after() end
         end
         timer.every(1, after) input.on(after)
         while true do
           local co = coroutine.wrap(function() pcall(again) after() end)
           pcall(co) after()
           coroutine.close(coroutine.create(again)) after()
         end"
    )
}

fn stopped_at(limit_ms: u64, src: &str, block: usize) -> Ran<Script> {
    let options = Options {
        limit: Duration::from_millis(limit_ms),
        block,
        ..Options::default()
    };
    app(&[("main.lua", src)], &options, |_| {})
}

/// An attack that never ends by itself: it is stopped in the middle.
fn endless(name: &str, attack: &str) {
    for block in [256 * 1024, 1024 * 1024] {
        let mut ran = stopped_at(150, &guarded(attack), block);
        assert_eq!(ran.end, End::Stopped, "{name}");
        let took = ran.stopped_in.expect("the time limit stopped it");
        assert!(took < BOUND, "{name}: {took:?}");
        assert_eq!(
            ran.host.take_log(),
            "ready\n",
            "{name}: it was still in the attack"
        );
        assert_eq!(ran.host.calls_after_stop, 0, "{name}");
    }
}

/// Whether `so` contains one of the texts in `ends`, which `|` divides.
fn is_one_of(so: &str, ends: &str) -> bool {
    ends.split('|').any(|e| so.contains(e))
}

/// What an attack comes to by itself: what `pcall` says of it, or how the app ended.
fn outcome(attack: &str, block: usize, stack: usize) -> String {
    let options = Options {
        limit: Duration::from_millis(300),
        block,
        stack,
        ..Options::default()
    };
    let src = format!("local function attack() {attack} end print(pcall(attack))");
    let mut ran = app(&[("main.lua", &src)], &options, |_| {});
    match ran.end {
        End::Finished => ran.host.take_log(),
        end => format!("{end:?}"),
    }
}

/// An attack that comes to an end and is repeated: it is stopped wherever it is. `ends` is in what
/// it comes to, so that a script that fails before it attacks is noticed.
fn repeated(name: &str, attack: &str, ends: &str) {
    for block in [256 * 1024, 1024 * 1024] {
        let so = outcome(attack, block, Options::default().stack);
        assert!(is_one_of(&so, ends), "{name}: {so}");
        for limit in [30, 77, 150] {
            let ran = stopped_at(
                limit,
                &format!("while true do pcall(function() {attack} end) end"),
                block,
            );
            assert_eq!(ran.end, End::Stopped, "{name}");
            let took = ran.stopped_in.expect("the time limit stopped it");
            assert!(took < BOUND, "{name}: {took:?}");
            // The one call that was already on its way when the flag was set.
            assert!(ran.host.calls_after_stop <= 1, "{name}");
        }
    }
}

// --- no code after a stop ---------------------------------------------------------------------------

/// The flag is set inside a call to the host, so on the app's own thread: from then on there must
/// be no other call at all.
#[test]
fn nothing_runs_after_a_stop() {
    let handlers = [
        "error('x')",
        "log('in attack')",
        "xpcall(log, after, 'in xpcall') log('next')",
        "coroutine.wrap(function() log('in coroutine') end)() log('next')",
        "local co = coroutine.create(function() log('a') coroutine.yield() end)
         coroutine.resume(co) coroutine.close(co) log('next')",
        "table.sort({3, 1, 2}, function(a, b) log('compare') return a < b end)",
        "('abc'):gsub('.', function() log('match') end)",
        "print(setmetatable({}, {__tostring = function() log('text') return 'x' end}))",
        "gfx.clear(1) gfx.present() log('next')",
        "gfx.text(0, 0, 'x', 1) log('next')",
        "require('none')",
    ];
    for attack in handlers {
        for call in 1..=8 {
            let options = Options {
                limit: Duration::from_secs(5),
                ..Options::default()
            };
            let ran = app(&[("main.lua", &guarded(attack))], &options, |h| {
                h.stop_in_call = Some(call);
            });
            assert_eq!(ran.end, End::Stopped, "{attack}");
            assert_eq!(
                ran.stopped_in, None,
                "{attack}: by the flag, not by the limit"
            );
            assert_eq!(ran.host.stop_in_call, None, "{attack}: the call came");
            assert_eq!(ran.host.calls_after_stop, 0, "{attack}, call {call}");
        }
    }
}

#[test]
fn a_stop_while_waiting_ends_the_app() {
    for call in 1..6 {
        let ran = app(
            &[(
                "main.lua",
                "timer.every(5, function() log('tick') end) input.on(function() end)",
            )],
            &Options::default(),
            |h| h.stop_in_call = Some(call),
        );
        assert_eq!((ran.end, ran.host.calls_after_stop), (End::Stopped, 0));
    }
}

#[test]
fn a_flag_that_is_set_already_lets_nothing_run() {
    let ran = app(&[("main.lua", "log('hello')")], &Options::default(), |h| {
        h.stop.set()
    });
    assert_eq!((ran.end, ran.host.calls_after_stop), (End::Stopped, 0));
}

// --- scripts against the stop, the memory and the stack ------------------------------------------

#[test]
fn a_handler_that_prints_forever() {
    for present in ["", "gfx.clear(1) gfx.present() "] {
        let src = format!(
            "{present}xpcall(function() while true do end end, function() while true do print('x') end end)"
        );
        let ran = stopped_at(100, &src, 256 * 1024);
        assert_eq!((ran.end, ran.host.calls_after_stop), (End::Stopped, 0));
        // The handler runs for an error of the script's own; its output overflows the log.
        let src = format!(
            "{present}xpcall(function() error('x') end, function() while true do print('xxxxxxxx') end end)"
        );
        let mut ran = stopped_at(300, &src, 256 * 1024);
        assert_eq!(ran.end, End::Stopped);
        assert!(ran.stopped_in.expect("stopped") < BOUND);
        assert!(ran.host.calls_after_stop <= 1);
        assert!(ran.host.log.take_lost() > 0, "the log was full");
        assert_eq!(ran.host.take_log().len(), em_lua::std_run::LOG);
    }
}

#[test]
fn handlers_that_loop_or_fail() {
    endless(
        "loop in a handler",
        "xpcall(error, function() while true do end end)",
    );
    endless(
        "loop, then loop in the handler",
        "xpcall(function() while true do end end, function() while true do end end)",
    );
    repeated(
        "failing handler",
        "xpcall(error, function() error('again') end)
         local function h(m) return xpcall(error, h, m) end h()",
        "true\n",
    );
    let log = output("log(xpcall(error, function() error('again') end) == false)");
    assert_eq!(log, "true\n");
}

#[test]
fn to_be_closed_variables_do_not_exist() {
    const CLOSER: &str =
        "setmetatable({}, {__close = function() log('closed') while true do end end})";
    for how in [
        format!("local x <close> = {CLOSER}"),
        format!("for _ in next, {{}}, nil, {CLOSER} do end"),
    ] {
        let e = error(&how);
        assert_eq!(e, "main.lua:1: to-be-closed values are not supported");
        for end in ["coroutine.close(co)", "coroutine.resume(co)"] {
            let log = output(&format!(
                "local co = coroutine.create(function() {how} coroutine.yield() end)
                 coroutine.resume(co) {end}
                 pcall(coroutine.wrap(function() {how} end)) log('done')"
            ));
            assert_eq!(log, "done\n");
        }
        endless(
            "close",
            &format!("pcall(function() {how} end) while true do end"),
        );
        endless(
            "loop in a coroutine, closed by wrap",
            &format!(
                "coroutine.wrap(function() pcall(function() {how} end) while true do end end)()"
            ),
        );
    }
    assert_eq!(
        output("local x <close> = nil local y <const> = 1 log(y)"),
        "1\n"
    );
}

#[test]
fn slow_patterns() {
    endless(
        "bracket class",
        "return ('a'):rep(40000):find('['..('b'):rep(40000)..'a]*')",
    );
    endless(
        "backtracking",
        "return ('a'):rep(40000):find(('a*'):rep(30) .. 'b')",
    );
    endless(
        "class with a set at the end",
        "return ('a'):rep(40000):find('[' .. ('b'):rep(40000) .. ']')",
    );
    endless(
        "frontier",
        "return ('a'):rep(40000):find('%f[' .. ('b'):rep(40000) .. ']')",
    );
    endless("balance", "while true do ('('):rep(40000):find('%b()') end");
    endless("lazy", "return ('a'):rep(40000):find('.-.-.-b')");
    endless(
        "plain",
        "local s = ('a'):rep(40000) while true do s:find(s:sub(1, 30000) .. 'b', 1, true) end",
    );
    assert!(error("('a'):rep(40000):find(('(a?'):rep(40))").contains("too many captures"));
}

#[test]
fn output_of_any_size() {
    repeated(
        "print",
        "local t = {} for i = 1, 200 do t[i] = ('x'):rep(500) .. i end print(table.unpack(t))",
        "true\n",
    );
    repeated(
        "print one text often",
        "local s, t = ('x'):rep(50000), {} for i = 1, 5 do t[i] = s end print(table.unpack(t))",
        "true\n",
    );
    let ran = stopped_at(5000, "error(('x'):rep(200000), 0)", 1024 * 1024);
    let End::Error(e) = ran.end else {
        panic!("{:?}", ran.end)
    };
    assert_eq!(e.as_str(), "x".repeat(em_lua::vm::ERROR_MAX));
    let e = error("error(('\u{e4}'):rep(1000), 0)");
    assert_eq!(e.chars().count(), 256, "cut between two characters");
    repeated("text", "gfx.text(0, 0, ('x'):rep(100000), 1)", "true\n");
}

/// `math.max` and `math.min` also compare strings, each of which can be most of the memory.
#[test]
fn comparing_huge_strings() {
    for (f, unit) in [("max", "x"), ("min", "x"), ("max", "\\0"), ("min", "\\0")] {
        let src = format!(
            "local s = ('{unit}'):rep(400000)
             local t = setmetatable({{}}, {{__index = function() return s end}})
             local function attack() return #math.{f}(table.unpack(t, 1, 9000)) end
             log(#math.{f}(table.unpack(t, 1, 3))) while true do attack() end"
        );
        // One such call takes a fraction of a second here, but over ten times as long on a device. So
        // the bound is short, and the best of some runs counts: other programs may delay one.
        let took = (0..4).map(|i| {
            let mut ran = stopped_at(200 + 17 * i, &src, 1024 * 1024);
            assert_eq!(ran.end, End::Stopped, "{f} {unit}");
            assert_eq!(ran.host.take_log(), "400000\n", "{f} {unit}");
            ran.stopped_in.expect("the time limit stopped it")
        });
        let best = took.min().expect("it ran");
        assert!(best < Duration::from_millis(5), "{f} {unit}: {best:?}");
    }
}

#[test]
fn a_call_chain_without_end() {
    let (end, _) = script("local t = {} setmetatable(t, t) t.__call = t t()");
    assert!(matches!(end, End::NoMemory | End::Error(_)), "{end:?}");
    repeated(
        "__call",
        "local t = {} setmetatable(t, t) t.__call = t t()",
        "", // as above, after a while
    );
}

#[test]
fn formatting_at_every_depth() {
    let src = "local deepest = 0
         local function down(n)
           deepest = math.max(deepest, n)
           local ok = pcall(down, n + 1)
           pcall(string.format, '%.99f', 1e300)
           pcall(string.gsub, 'a', 'a', function() string.format('%.99f', 1e300) end)
           pcall(string.format, '%s', setmetatable({}, {__tostring = function() return 'x' end}))
         end
         down(1)
         log(deepest > 5) log(#string.format('%.99f', 1e300))";
    // From less than a device has to more than the count of C calls allows.
    for stack in [16, 24, 64, 256, 768] {
        let options = Options {
            stack: stack * 1024,
            ..Options::default()
        };
        let mut ran = app(&[("main.lua", src)], &options, |_| {});
        assert_eq!(ran.end, End::Finished, "{stack} KiB");
        assert_eq!(ran.host.take_log(), "true\n401\n", "{stack} KiB");
    }
}

#[test]
fn a_refused_picture_is_not_drawn_into_after_a_stop() {
    let src = "gfx.clear(1)
         while true do
           if not pcall(gfx.present) then gfx.rect(0, 0, 5, 5, 1) gfx.text(0, 0, 'again', 1) end
         end";
    let ran = app(&[("main.lua", src)], &Options::default(), |h| {
        h.refuse = [PresentErr::Screen, PresentErr::Stopped].into();
    });
    assert_eq!(ran.end, End::Stopped);
    assert_eq!(ran.stopped_in, None);
    assert_eq!(
        ran.host.drawn,
        ["again"],
        "after the first refusal, not after the second"
    );
    assert!(ran.host.shown.is_empty());
}

#[test]
fn an_error_in_a_full_heap() {
    let fill = "local keep = {}
         local function fill(size)
           while true do keep[#keep + 1] = ('x'):rep(size) .. #keep end
         end
         for _, size in ipairs{50000, 5000, 500, 50, 0} do pcall(fill, size) end ";
    assert_eq!(error(&format!("{fill} error(123)")), "123");
    for raise in [
        "error({})",
        "error('text')",
        "error(1.5)",
        "local x = nil + 1",
        "keep.x.y = 1",
    ] {
        let (end, _) = script(&format!("{fill} {raise}"));
        assert!(
            matches!(end, End::NoMemory | End::Error(_)),
            "{raise}: {end:?}"
        );
    }
    let (end, _) = script(&format!("{fill} timer.after(1, function() error(7) end)"));
    assert!(matches!(end, End::NoMemory | End::Error(_)), "{end:?}");
}

#[test]
fn work_for_the_collector() {
    let chain = "local t = setmetatable({}, {__mode = 'k'})
         local k = {} root = k
         for i = 1, 600 do local n = {} t[k] = {n} k = n end
         local many = {}
         for i = 1, 100 do many[i] = setmetatable({}, {__mode = 'k'}) many[i][k] = {k} end ";
    assert_eq!(
        output(&format!("{chain} collectgarbage() log(next(t) ~= nil)")),
        "true\n"
    );
    endless(
        "ephemerons",
        &format!("{chain} while true do collectgarbage() end"),
    );
    endless(
        "modes",
        "local t = {} for i = 1, 1000 do t[i] = {} end
         while true do
           collectgarbage('generational') collectgarbage('step') t[math.random(1000)] = {}
           collectgarbage('incremental', 1000, 1, 60) collectgarbage('step', 1 << 40)
         end",
    );
    repeated(
        "garbage",
        "local t = {} while true do t[#t + 1] = {{}} end",
        "not enough memory",
    );
}

#[test]
fn sources_of_any_shape() {
    let deep = |open: &str, close: &str, n: usize| {
        format!("return {}1{}", open.repeat(n), close.repeat(n))
    };
    for src in [
        deep("(", ")", 10_000),
        deep("{", "}", 10_000),
        deep("- ", "", 10_000),
        deep("function() return ", " end", 5_000),
        deep("'a'..", "", 10_000),
        "do ".repeat(10_000),
        "if x then ".repeat(10_000),
        format!("local {}", "a,".repeat(300)),
    ] {
        let e = error(&src);
        assert!(
            e.contains("overflow") || e.contains("too many"),
            "{}: {e}",
            &src[..20]
        );
    }
    for src in [
        format!(
            "local x if x then {} end",
            "elseif x then x = 1 ".repeat(20_000)
        ),
        format!("do {} end ::l0::", "goto l0 ".repeat(20_000)),
        format!("x = {{{}}}", "1,".repeat(300_000)),
        format!("x = '{}'", "x".repeat(700_000)),
        format!("--[==[{}]==]", "]".repeat(700_000)),
        ";".repeat(700_000),
        format!("x = {}", "1+".repeat(300_000) + "1"),
        (0..60_000).fold(String::new(), |s, i| s + &format!("x{i}=1 ")),
        (0..20_000).fold(String::new(), |s, i| s + &format!("::l{i}:: goto l{i} ")),
    ] {
        let name = &src[..20];
        let whole = stopped_at(5000, &src, 1024 * 1024).end;
        assert!(
            matches!(whole, End::Finished | End::NoMemory),
            "{name}: {whole:?}"
        );
        let mut stops = 0;
        for limit in 0..6 {
            let ran = stopped_at(limit, &src, 1024 * 1024);
            let Some(took) = ran.stopped_in else {
                continue;
            };
            assert!(took < BOUND, "{name}: {took:?}");
            // It may just have come to its end.
            assert!(ran.end == End::Stopped || ran.end == whole, "{name}");
            stops += u32::from(ran.end == End::Stopped);
        }
        assert!(stops > 0, "{name}: it was read before it could be stopped");
    }
}

#[test]
fn sorting_that_makes_no_sense() {
    endless(
        "always true",
        "local t = setmetatable({}, {__len = function() return 1 << 30 end, __index = function() return 1 end})
         table.sort(t, function() return true end)",
    );
    let log = output(
        "for i = 1, 200 do
           local t = {} for j = 1, i do t[j] = math.random(100) end
           pcall(table.sort, t, function() return math.random(2) == 1 end)
           pcall(table.sort, t, function(a, b) return a <= b end)
           pcall(table.sort, t, function(a, b) t[math.random(i)] = nil return true end)
         end
         log(pcall(table.sort, setmetatable({}, {__len = function() return math.maxinteger end})))
         log(pcall(table.sort, setmetatable({}, {__len = function() return 'x' end})))",
    );
    assert_eq!(log, "false\nfalse\n");
    endless(
        "sort of nothing",
        "table.sort(setmetatable({}, {
           __len = function() return (1 << 31) - 2 end,
           __index = function() return 1 end, __newindex = function() end}))",
    );
}

#[test]
fn finalizers_do_not_exist() {
    let log = output(
        "log(select(2, pcall(setmetatable, {}, {__gc = function() end})))
         local m = {} local t = setmetatable({}, m) m.__gc = function() log('finalizer') end
         t = nil collectgarbage() collectgarbage()
         log(select(2, pcall(setmetatable, {}, m)))
         getmetatable('').__gc = m.__gc collectgarbage()",
    );
    assert_eq!(log, "__gc is not supported\n__gc is not supported\n");
}

// --- other loops in C ---------------------------------------------------------------------------------------

#[test]
fn long_library_calls() {
    for (name, attack) in [
        (
            "move",
            "table.move({}, 1, math.maxinteger - 1, 2, setmetatable({}, {__newindex = function() end}))",
        ),
        (
            "move, no calls",
            "local t = setmetatable({}, {__newindex = {}}) while true do table.move({}, 1, 1 << 40, 2) end",
        ),
        (
            "concat",
            "table.concat(setmetatable({}, {__index = function() return '' end}), '', 1, math.maxinteger)",
        ),
        (
            "insert",
            "local t = setmetatable({}, {__len = function() return 1 << 50 end}) table.insert(t, 1, 1)",
        ),
        (
            "remove",
            "local t = setmetatable({}, {__len = function() return 1 << 50 end}) table.remove(t, 1)",
        ),
        (
            "rep of nothing",
            "(''):rep(1 << 40, '') while true do ('x'):rep(50000) end",
        ),
        (
            "tables of colliding keys",
            "while true do local t = {} for i = 1, 3000 do t[i << 40] = i end end",
        ),
        (
            "utf8",
            "local s = ('\u{e4}'):rep(50000) while true do utf8.len(s) utf8.offset(s, 40000) utf8.codepoint(s, 1, 100) end",
        ),
        (
            "format",
            "local f = ('%q'):rep(500) local a = {} for i = 1, 500 do a[i] = i end
                    while true do f:format(table.unpack(a)) end",
        ),
        (
            "pack",
            "local f = ('i1'):rep(200) while true do pcall(string.pack, f, 1) string.packsize(('i8'):rep(20000)) end",
        ),
        (
            "gsub",
            "local s = ('a'):rep(50000) while true do s:gsub('a', 'b') s:gsub('', '') end",
        ),
        (
            "select",
            "local a = table.pack(('x'):rep(1000):byte(1, -1)) while true do select('#', table.unpack(a)) end",
        ),
        (
            "compare",
            "local a, b = ('x'):rep(50000) .. 'a', ('x'):rep(50000) .. 'b' while true do local _ = a < b end",
        ),
        (
            "number",
            "while true do tonumber(('1'):rep(50000)) tonumber(('1'):rep(50000), 7) end",
        ),
        (
            "next",
            "local t = {} for i = 1, 4000 do t[i] = 1 end for i = 1, 3999 do t[i] = nil end
                  while true do next(t) end",
        ),
        (
            "coroutines",
            "while true do coroutine.wrap(function() coroutine.yield() end)() end",
        ),
        ("goto", "::a:: goto a"),
        ("tail calls", "local function f() return f() end f()"),
        (
            "index chain",
            "local t = {} for i = 1, 800 do t = setmetatable({}, {__index = t}) end
                         while true do local _ = t.x end",
        ),
    ] {
        endless(name, attack);
    }
}

#[test]
fn recursion_of_every_kind() {
    const DEEP: &str = "stack overflow";
    // On a small stack each must run into the check of the C stack or, if it uses none of that,
    // end as on a large one.
    for (attack, ends, small) in [
        (
            "local function f() return 1 + f() end f()",
            "not enough memory",
            "not enough memory",
        ),
        (
            "local t = setmetatable({}, {}) getmetatable(t).__index = function(_, k) return t[k .. 'x'] end return t.x",
            DEEP,
            DEEP,
        ),
        (
            "local t = setmetatable({}, {}) getmetatable(t).__tostring = function() return tostring(t) end tostring(t)",
            DEEP,
            DEEP,
        ),
        (
            "local function f() ('x'):gsub('x', f) end f()",
            DEEP,
            "stack overflow|too complex",
        ),
        (
            "local function f() table.sort({1, 2, 3}, f) end f()",
            DEEP,
            DEEP,
        ),
        ("local function f() coroutine.wrap(f)() end f()", DEEP, DEEP),
        // These two try again at every level, which takes (nearly) for ever.
        (
            "local function f() pcall(f) f() end f()",
            "Stopped",
            "Stopped",
        ),
        (
            "local function f() xpcall(f, f) end f()",
            "Stopped|true",
            "Stopped|true",
        ),
        (
            "local t = setmetatable({}, {}) getmetatable(t).__eq = function(a, b) return a == setmetatable({}, getmetatable(t)) end return t == setmetatable({}, getmetatable(t))",
            DEEP,
            DEEP,
        ),
        (
            "('x'):rep(50000):match(('.-'):rep(5000) .. 'y')",
            "too complex",
            "too complex",
        ),
        (
            "('x'):rep(50000):match(('x?'):rep(20000) .. 'y')",
            "too complex",
            "too complex",
        ),
    ] {
        repeated(attack, attack, ends);
        for stack in [16, 24, 48] {
            let so = outcome(attack, 256 * 1024, stack * 1024);
            assert!(is_one_of(&so, small), "{stack} KiB, {attack}: {so}");
        }
    }
}

// --- addresses ------------------------------------------------------------------------------------------------

#[test]
fn addresses_stay_hidden() {
    let src = "local names = {}
         for _, v in ipairs{print, string, _G, {}, function() end, coroutine.create(print), input} do
           log(v) log(string.format('%p', v))
           log(string.format('%p', ('long string '):rep(9)))
           log(string.format('%s', setmetatable({}, {__name = 'My type'})))
           log(select(2, pcall(error, v)))
         end
         log(math.randomseed()) log(select(2, math.randomseed())) log(math.random(0))";
    let logs: Vec<_> = (0..4)
        .map(|_| std::thread::spawn(|| output(src)))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().expect("no panic"))
        .collect();
    for log in &logs {
        // Four blocks and stacks at different places, all with the same output.
        assert_eq!(*log, logs[0]);
    }
    assert!(
        logs[0].contains("function: builtin\n(null)\n"),
        "{}",
        logs[0]
    );
    for (_, hex) in logs[0]
        .match_indices("0x")
        .map(|(i, _)| logs[0][i + 2..].split_once('\n').expect("a line"))
        .map(|(h, _)| ((), h))
    {
        let n = usize::from_str_radix(hex, 16).expect("a number");
        assert!(n > 0 && n < em_lua::vm::DEFAULT_BLOCK, "{hex}");
    }
}

/// The order `pairs` gives, in this process and in others: programs, blocks and stacks lie elsewhere
/// in each, and the order must not tell.
#[test]
fn the_order_of_a_table_hides_addresses() {
    let src = "local t = {}
         for i = 1, 40 do t[{}] = i t[function() return i end] = 100 + i t[coroutine.create(print)] = 200 + i end
         for _, lib in ipairs{string, table, math, utf8, coroutine, input, timer, gfx} do
           for name, f in pairs(lib) do t[f] = name end
         end
         local out = {} for _, v in pairs(t) do out[#out + 1] = tostring(v) end
         for k, v in pairs(t) do assert(t[k] == v) end
         log(table.concat(out, ' '))";
    const CHILD: &str = "EM_LUA_ORDER_CHILD";
    let mine = output(src);
    if std::env::var_os(CHILD).is_some() {
        println!("order: {mine}");
        return;
    }
    assert!(mine.split(' ').count() > 150);
    let own = std::env::current_exe().expect("this program");
    for _ in 0..4 {
        let child = std::process::Command::new(&own)
            .args([
                "--exact",
                "the_order_of_a_table_hides_addresses",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("it starts");
        let text = String::from_utf8_lossy(&child.stdout);
        assert!(text.contains(&format!("order: {mine}")), "{mine}\n{text}");
    }
}
