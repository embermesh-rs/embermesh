//! How far below its soft limit the C stack is really used. Whoever sets the limits must leave that
//! much below them: a function that is called just above the limit does not check again.
//!
//! `cargo test -p em-lua --test stack -- --nocapture` prints the figures. They are those of the
//! machine and the build it runs on.

use std::hint::black_box;

use em_lua::gfx::{Changed, Region};
use em_lua::host::{Host, PresentErr, REQUEST_MAX, Reply, Stopped, Wait};
use em_lua::vm::{App, End, Mailbox, Source, StackLimits, StopFlag};

/// Bytes of stack above the soft limit, as on a small device.
const ABOVE: usize = 20 * 1024;
/// Bytes below it that are looked at.
const BELOW: usize = 64 * 1024;
/// No byte pattern a program is likely to write all over the place.
const PAINT: u8 = 0xA7;

/// The reply to every call: an array of two arrays, each with an array of maps, which is as deep as
/// it goes. (`contacts.list` returns two values.)
const REPLY: &[u8] = &[
    5, 2, 0, 5, 1, 0, 5, 1, 0, 6, 1, 1, b'k', 4, 1, 0, b'v', 5, 1, 0, 5, 1, 0, 6, 1, 1, b'k', 3, 1,
    0, 0, 0, 0, 0, 0, 0,
];

/// Its field is the mailbox's memory.
struct Quiet(std::ptr::NonNull<u8>);

impl Host for Quiet {
    fn now_ms(&self) -> u64 {
        0
    }
    fn log(&mut self, _: &[u8]) {}
    fn wait(&mut self, _: Option<u64>) -> Wait {
        Wait::Stop
    }
    fn text(&mut self, _: &mut [u8], _: i32, _: i32, _: &str, _: u16) -> Option<Region> {
        None
    }
    fn present(&mut self, _: &[u8], _: bool, _: &Changed) -> Result<u32, PresentErr> {
        Err(PresentErr::Screen)
    }
    fn call(&mut self, op: u16, len: usize) -> Result<Reply, Stopped> {
        // SAFETY: the memory `measure` gave the app as its mailbox. The call is open, on this thread.
        let (_, reply) = unsafe { Mailbox::sides(self.0, len) };
        reply[..REPLY.len()].copy_from_slice(REPLY);
        // The operation chooses a refusal: `node.info` is one the app may not use.
        let status = u8::from(op == 0x0401);
        Ok(Reply {
            status,
            len: REPLY.len(),
        })
    }
}

/// Runs a script with `above` bytes of stack above the soft limit, and returns its end and the bytes
/// it used below.
fn used_below(main: &str, above: usize) -> (End, usize) {
    let mut block = vec![0u64; 512 * 1024 / 8];
    let src = [Source {
        name: "main.lua",
        text: main.as_bytes(),
    }];
    let app = App::load(&mut block, &src, 1).expect("it fits");
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn_scoped(s, || measure(app, above))
            .expect("a thread can be started")
            .join()
            .expect("no panic")
    })
}

#[inline(never)]
fn measure(app: App, above: usize) -> (End, usize) {
    let here = 0u8;
    let soft = black_box(&raw const here).addr() - above;
    let lowest = soft - BELOW;
    // They are mapped and below every frame that exists: the thread has 1 MiB of stack and has used
    // next to none of it. What the loops below call does not reach them: they are at least 20 KiB away.
    let bytes = || (lowest..soft).map(std::ptr::with_exposed_provenance_mut::<u8>);
    let _ = (&raw const here).expose_provenance();
    for p in bytes() {
        // SAFETY: as said above, `p` is mapped and nobody's.
        unsafe { p.write_volatile(PAINT) };
    }
    let limits = StackLimits {
        soft,
        hard: soft - 2048,
    };
    let mut memory = vec![0u8; REQUEST_MAX + em_lua::host::REPLY_MAX].into_boxed_slice();
    let at = std::ptr::NonNull::from(&mut *memory).cast();
    // SAFETY: that many zeroed bytes, which only the app and `Quiet::call` use, and which are freed
    // after the app has ended.
    let mailbox = unsafe { Mailbox::new(at) };
    let end = app.run(
        &mut Quiet(at),
        None,
        Some(mailbox),
        limits,
        &StopFlag::new(),
        None,
    );
    drop(memory);
    let clean = bytes()
        // SAFETY: the same; every byte was written.
        .take_while(|p| unsafe { p.read_volatile() } == PAINT)
        .count();
    (end, BELOW - clean)
}

/// The most a leaf uses, called at every depth there is. Between two levels lies `step` bytes of
/// stack or so, so `pad` moves the depths about.
fn leaf(call: &str) -> usize {
    (0..12)
        .map(|pad| {
            let src = format!(
                "local t = {{}} for i = 1, 500 do t[i] = (i * 7919) % 501 end
                 local mt = setmetatable({{}}, {{__tostring = function() return 'x' end}})
                 local function leaf() {call} end
                 local function down() pcall(leaf) pcall(string.gsub, 'x', 'x', down) end
                 local function start() down() end
                 for _ = 1, {pad} do
                   local f = start
                   start = function() table.sort({{1, 2}}, function() f() return false end) end
                 end
                 start() ui.close()"
            );
            let (end, used) = used_below(&src, ABOVE);
            assert_eq!(end, End::Finished, "{call}");
            used
        })
        .max()
        .unwrap_or(0)
}

#[test]
fn leaf_functions_stay_within_the_margin() {
    let mut most = 0;
    for call in [
        "",
        "return string.format('%.99f', 1e300)",
        "return string.format('%99.99f', -1e-300)",
        "return string.format('%.14g', 0.1)",
        "return string.format('%a', 0.1)",
        "return string.format('%q', 0.1)",
        "return tostring(0.1)",
        "return tonumber('123.456e-300')",
        "return tostring(mt)",
        "return table.sort(t)",
        "return table.concat(t, ',')",
        "return ('a'):rep(200):find('a-a-b')",
        "return ('x'):rep(3000)",
        "return string.pack('i4zs2', 1, 'a', 'b')",
        "return string.rep('x', -1, 5, {})",
        "return print(1, 2)",
        "return error({})",
        "return collectgarbage()",
        "return setmetatable({}, {__index = t}).x.y",
        "return timer.after(-1, 2)",
        "return coroutine.wrap(leaf)()",
        "return require('none')",
        // Calls to the firmware: the deepest value there and back, the errors at the deepest place,
        // and the page, whose items are read by a function of their own.
        "return contacts.list({{{k = 'v'}}})",
        "return store.get({{{{}}}})",
        "return store.get({{k = {1.5}}})",
        "return store.get({{k = {print}}})",
        "return node.info()",
        "return messages.since()",
        "return ui.page{items = {ui.list{items = {'a', 'b'}, on_pick = print}}, back = print}",
        "return ui.page{items = {ui.list{items = {{}}}}}",
        "return ui.dialog{text = 'a', buttons = {'b'}, on_pick = print}",
        "return send.ask{chat = 'a', text = 'b', done = print}",
    ] {
        let used = leaf(call);
        println!("{used:6} bytes: {call}");
        most = most.max(used);
    }
    assert!(most < 12 * 1024, "{most}");
}

/// The parser looks a name up in every function around it, one call each. With so many functions the
/// lookup needs kilobytes; somewhere among these sizes the stack just holds the functions.
#[test]
fn a_name_in_nested_functions_does_not_use_the_stack_up() {
    let n = 90;
    let src = format!(
        "function f() {} x = y{}",
        "return function() ".repeat(n),
        " end".repeat(n + 1)
    );
    let (mut most, mut refused, mut read) = (0, 0, 0);
    for above in (20..100).map(|kib| kib * 1024) {
        let (end, used) = used_below(&src, above);
        match end {
            End::Finished => read += 1,
            End::Error(e) if e.contains("C stack overflow") => refused += 1,
            end => panic!("{end:?}"),
        }
        most = most.max(used);
    }
    println!("{most:6} bytes: a name in nested functions");
    assert!(refused > 0 && read > 0, "{refused} {read}");
    assert!(most < 4 * 1024, "{most}");
}

/// `table.sort` calls itself: near the limit a long table must be refused where a short one is not.
#[test]
fn sorting_checks_the_stack_at_every_level() {
    let mut refused = 0;
    for pad in 0..12 {
        let src = format!(
            "local refused = 0
             local function try()
               local t = {{}} for i = 1, 4000 do t[i] = (i * 7919) % 4001 end
               local short, long = pcall(table.sort, {{2, 1}}), pcall(table.sort, t)
               if short and not long then refused = refused + 1 end
             end
             local function down() pcall(try) pcall(string.gsub, 'x', 'x', down) end
             local function start() down() end
             for _ = 1, {pad} do
               local f = start
               start = function() table.sort({{1, 2}}, function() f() return false end) end
             end
             start() error(refused)"
        );
        let (End::Error(e), used) = used_below(&src, ABOVE) else {
            panic!("it ends with a number");
        };
        assert!(used < 5 * 1024, "{used}");
        refused += e.parse::<u32>().expect("a number");
    }
    assert!(refused > 0);
}

/// Errors in message handlers, which may go on from the soft limit to the hard one.
#[test]
fn failing_handlers_stay_within_the_margin() {
    let mut most = 0;
    for body in [
        "local function f() xpcall(f, f) end f()",
        "local function h(m) return ('x'):gsub('x', h) end local function f() xpcall(f, h) error('x') end pcall(f)",
        "local function h(m) error(m .. 'x') end local function f() ('x'):gsub('x', f) end xpcall(f, h)",
        "local function h(m) return string.format('%.99f', 1e300) end local function f() xpcall(string.gsub, h, 'x', 'x', f) end f()",
    ] {
        let mut block = 0;
        for pad in 0..8 {
            let src = format!("local x = ('x'):rep({pad} * 7) {body}");
            let (_, used) = used_below(&src, ABOVE);
            block = block.max(used);
        }
        println!("{block:6} bytes: {body}");
        most = most.max(block);
    }
    assert!(most < 12 * 1024, "{most}");
}
