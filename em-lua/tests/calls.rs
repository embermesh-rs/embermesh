//! An app's calls to the firmware: the bytes both ways, what the app gets, and what reaches it later.

mod common;

use std::time::Duration;

use common::{
    Answer, End, Event, Options, Permissions, Script, Source, StopFlag, app, asking, run_serving,
};
use em_appkit::call::{self, Status};
use em_appkit::value;
use em_lua::host::{Host, REPLY_MAX, REQUEST_MAX, Reply};
use em_lua::std_run::Serve;

/// A value as the firmware sees it.
#[derive(Clone, Debug, PartialEq)]
enum V {
    Nil,
    Bool(bool),
    Int(i64),
    Str(Vec<u8>),
    Array(Vec<V>),
    Map(Vec<(Vec<u8>, V)>),
}

fn s(text: &str) -> V {
    V::Str(text.into())
}

fn map(entries: &[(&str, V)]) -> V {
    V::Map(
        entries
            .iter()
            .map(|(k, v)| ((*k).into(), v.clone()))
            .collect(),
    )
}

impl V {
    fn write(&self, out: &mut Vec<u8>) {
        let count = |n: usize| u16::try_from(n).expect("short").to_le_bytes();
        match self {
            V::Nil => out.push(0),
            V::Bool(b) => out.push(1 + u8::from(*b)),
            V::Int(n) => {
                out.push(3);
                out.extend(n.to_le_bytes());
            }
            V::Str(t) => {
                out.push(4);
                out.extend(count(t.len()));
                out.extend(t);
            }
            V::Array(values) => {
                out.push(5);
                out.extend(count(values.len()));
                values.iter().for_each(|v| v.write(out));
            }
            V::Map(entries) => {
                out.push(6);
                out.push(u8::try_from(entries.len()).expect("few"));
                for (key, v) in entries {
                    out.push(u8::try_from(key.len()).expect("short"));
                    out.extend(key);
                    v.write(out);
                }
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    /// The next value; panics when the app wrote anything else.
    fn read(from: &mut &[u8]) -> V {
        let take = |from: &mut &[u8], n: usize| from.split_off(..n).expect("long enough").to_vec();
        let count = |from: &mut &[u8]| {
            let b = take(from, 2);
            usize::from(u16::from_le_bytes([b[0], b[1]]))
        };
        match take(from, 1)[0] {
            0 => V::Nil,
            b @ 1..=2 => V::Bool(b == 2),
            3 => V::Int(i64::from_le_bytes(
                take(from, 8).try_into().expect("8 bytes"),
            )),
            4 => {
                let n = count(from);
                V::Str(take(from, n))
            }
            5 => V::Array((0..count(from)).map(|_| V::read(from)).collect()),
            6 => {
                let n = take(from, 1)[0];
                let entry = |_| {
                    let len = take(from, 1)[0];
                    (take(from, len.into()), V::read(from))
                };
                V::Map((0..n).map(entry).collect())
            }
            tag => panic!("tag {tag}"),
        }
    }

    fn all(mut bytes: &[u8]) -> V {
        let v = V::read(&mut bytes);
        assert!(bytes.is_empty(), "{} bytes too many", bytes.len());
        v
    }
}

fn ok(v: &V) -> Answer {
    Answer::new(0, &v.bytes())
}

fn yes() -> Answer {
    ok(&V::Bool(true))
}

/// Defines `show(v)`: any value as text, with sorted keys.
const SHOW: &str = "local function show(v)
  if type(v) == 'string' then return (('%q'):format(v)) end
  if type(v) ~= 'table' then return tostring(v) end
  local parts = {}
  for k, x in pairs(v) do parts[#parts + 1] = tostring(k) .. '=' .. show(x) end
  table.sort(parts)
  return '{' .. table.concat(parts, ' ') .. '}'
end
local function try(f, ...)
  local r = table.pack(pcall(f, ...))
  for i = 1, r.n do r[i] = show(r[i]) end
  log(table.concat(r, ' '))
end ";

/// What `try(call)` logs when the firmware gives this answer.
fn got(call: &str, answer: Answer) -> String {
    let mut ran = asking(&format!("{SHOW} try({call})"), &[answer], |_| {});
    assert_eq!(ran.end, End::Finished, "{call}");
    assert_eq!(ran.host.asked.len(), 1, "{call}");
    ran.host.take_log().trim_end().into()
}

/// What an argument is encoded as; `None` and the output when it never reached the firmware.
fn sent(argument: &str) -> Result<V, String> {
    let main = format!("{SHOW} local v = (function() {argument} end)() try(store.get, v)");
    let mut ran = asking(&main, &[yes()], |_| {});
    assert_eq!(ran.end, End::Finished, "{argument}");
    match &ran.host.asked[..] {
        [] => Err(ran.host.take_log().trim_end().into()),
        [(call::STORE_GET, request)] => match V::all(request) {
            V::Array(args) if args.len() == 1 => Ok(args[0].clone()),
            other => panic!("{argument}: {other:?}"),
        },
        other => panic!("{argument}: {other:?}"),
    }
}

// --- the bytes ---------------------------------------------------------------------------------

/// Values, their bytes and how `show` writes them. The bytes are fixed: a change of the format must
/// fail here.
fn vectors() -> Vec<(V, &'static [u8], &'static str)> {
    vec![
        (V::Nil, &[0], "nil"),
        (V::Bool(false), &[1], "false"),
        (V::Bool(true), &[2], "true"),
        (V::Int(0), &[3, 0, 0, 0, 0, 0, 0, 0, 0], "0"),
        (
            V::Int(0x0102_0304_0506_0708),
            &[3, 8, 7, 6, 5, 4, 3, 2, 1],
            "72623859790382856",
        ),
        (
            V::Int(-2),
            &[3, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            "-2",
        ),
        (
            V::Int(i64::MIN),
            &[3, 0, 0, 0, 0, 0, 0, 0, 0x80],
            "-9223372036854775808",
        ),
        (s(""), &[4, 0, 0], "\"\""),
        (s("a\0b"), &[4, 3, 0, b'a', 0, b'b'], "\"a\\0b\""),
        (V::Array(vec![]), &[5, 0, 0], "{}"),
        (
            V::Array(vec![V::Bool(true), s("x")]),
            &[5, 2, 0, 2, 4, 1, 0, b'x'],
            "{1=true 2=\"x\"}",
        ),
        (
            map(&[("no", V::Array(vec![V::Bool(false)]))]),
            &[6, 1, 2, b'n', b'o', 5, 1, 0, 1],
            "{no={1=false}}",
        ),
    ]
}

#[test]
fn values_have_fixed_bytes_both_ways() {
    for (v, bytes, text) in vectors() {
        assert_eq!(v.bytes(), bytes, "the test's own encoder");
        assert_eq!(
            got("node.info", Answer::new(0, bytes)),
            format!("true {text}")
        );
        assert_eq!(sent(&format!("return {}", lua(text))), Ok(v), "{text}");
    }
}

/// The text of `show` as Lua source.
fn lua(text: &str) -> String {
    text.replace("1=", "").replace(" 2=", ", ")
}

/// `em_appkit::value` is the firmware's side of the same bytes.
#[test]
fn the_firmware_side_agrees_about_the_bytes() {
    fn write(w: &mut value::Writer<'_>, v: &V) {
        let head = match v {
            V::Nil => value::Value::Nil,
            V::Bool(b) => value::Value::Bool(*b),
            V::Int(n) => value::Value::Int(*n),
            V::Str(t) => value::Value::Str(t),
            V::Array(a) => value::Value::Array(a.len().try_into().expect("few")),
            V::Map(m) => value::Value::Map(m.len().try_into().expect("few")),
        };
        w.value(head).expect("it fits");
        match v {
            V::Array(a) => a.iter().for_each(|v| write(w, v)),
            V::Map(m) => m.iter().for_each(|(k, v)| {
                w.key(k).expect("it fits");
                write(w, v);
            }),
            _ => {}
        }
    }
    for (v, bytes, _) in vectors() {
        let mut buf = [0; 64];
        let mut w = value::Writer::new(&mut buf);
        write(&mut w, &v);
        assert_eq!(w.written(), bytes);
        let mut r = value::Reader::new(bytes);
        assert_eq!(r.skip(), Ok(()), "{v:?}");
        assert_eq!(r.finish(), Ok(()), "{v:?}");
    }
    // Everything the script sends, read by the firmware's reader.
    let main = include_str!("scripts/calls.lua");
    let ran = asking(main, &[yes()], |h| h.answers_again = true);
    assert!(ran.host.asked.len() >= 20);
    for (op, request) in ran.host.asked {
        let mut r = value::Reader::new(&request);
        assert!(matches!(r.value(), Ok(value::Value::Array(_))), "{op:#x}");
        let mut r = value::Reader::new(&request);
        assert_eq!((r.skip(), r.finish()), (Ok(()), Ok(())), "{op:#x}");
    }
}

#[test]
fn both_sides_have_the_same_limits() {
    assert_eq!(
        (REQUEST_MAX, REPLY_MAX),
        (value::REQUEST_MAX, value::REPLY_MAX)
    );
    assert_eq!(value::DEPTH_MAX, 4, "EMLUA_DEPTH_MAX");
    let api = em_appkit::cfg::API;
    assert_eq!(common::output("log(API)"), format!("{api}\n"));
}

/// Every function, the operation it asks for and its arguments.
#[test]
fn every_function_asks_for_its_operation() {
    let nil = || V::Nil;
    let int = V::Int;
    let pair = ok(&V::Array(vec![nil(), nil()]));
    let three = ok(&V::Array(vec![nil(), nil(), nil()]));
    let table = [
        ("ui.value('a', 'more')", call::UI_VALUE, vec![s("a")]),
        ("store.get('k')", call::STORE_GET, vec![s("k")]),
        ("store.set('k', 'v')", call::STORE_SET, vec![s("k"), s("v")]),
        ("store.set('k')", call::STORE_SET, vec![s("k"), nil()]),
        ("store.keys()", call::STORE_KEYS, vec![]),
        ("store.saved(1)", call::STORE_SAVED, vec![]),
        (
            "assets.read('a', 1, 2)",
            call::ASSETS_READ,
            vec![s("a"), int(1), int(2)],
        ),
        (
            "assets.read('a')",
            call::ASSETS_READ,
            vec![s("a"), nil(), nil()],
        ),
        ("node.info()", call::NODE_INFO, vec![]),
        ("contacts.list(32)", call::CONTACTS_LIST, vec![int(32)]),
        ("contacts.list()", call::CONTACTS_LIST, vec![nil()]),
        ("channels.list()", call::CHANNELS_LIST, vec![]),
        (
            "messages.list('#0', 9)",
            call::MESSAGES_LIST,
            vec![s("#0"), int(9)],
        ),
        ("messages.since()", call::MESSAGES_SINCE, vec![nil()]),
        (
            "messages.on(function() end) messages.on(nil)",
            call::MESSAGES_ON,
            vec![V::Bool(true)],
        ),
        (
            "send.ask{chat = '#0', text = 'hi', done = log, more = 1}",
            call::SEND_ASK,
            vec![s("#0"), s("hi")],
        ),
        ("location.get(1)", call::LOCATION_GET, vec![]),
        (
            "sound.play({{440, 200}, {0, 50}})",
            call::SOUND_PLAY,
            vec![V::Array(vec![
                V::Array(vec![int(440), int(200)]),
                V::Array(vec![int(0), int(50)]),
            ])],
        ),
        ("sound.play()", call::SOUND_PLAY, vec![nil()]),
        ("sound.stop(1)", call::SOUND_STOP, vec![]),
        (
            "ui.dialog{text = 'Sure?', buttons = {'Yes', 'No'}, on_pick = log}",
            call::UI_DIALOG,
            vec![int(1), s("Sure?"), V::Array(vec![s("Yes"), s("No")])],
        ),
    ];
    for (src, op, args) in table {
        let answer = match op {
            call::CONTACTS_LIST => &pair,
            call::MESSAGES_SINCE => &three,
            _ => &yes(),
        };
        let ran = asking(src, &[answer.clone(), yes()], |_| {});
        assert!(!matches!(ran.end, End::Error(_)), "{src}: {:?}", ran.end);
        assert_eq!(ran.host.asked[0].0, op, "{src}");
        assert_eq!(V::all(&ran.host.asked[0].1), V::Array(args), "{src}");
        assert!(call::permission(op).is_some());
    }
}

#[test]
fn a_page_is_sent_as_numbers_and_plain_items() {
    let ran = asking(
        "ui.page{back = log, items = {
           ui.label{text = 'Hello', style = 'bold', unknown = print},
           ui.field{id = 'f', text = '', max = 9, on_enter = log},
           ui.button{text = 'Go', on_click = log},
           ui.button{text = 'No'},
           ui.list{items = {'a', 'b'}, on_pick = log},
         }}
         ui.page{items = {}}",
        &[yes(), yes()],
        |_| {},
    );
    let kind = |k| ("kind", s(k));
    let on = V::Bool(true);
    let items = V::Array(vec![
        map(&[kind("label"), ("text", s("Hello")), ("style", s("bold"))]),
        map(&[
            kind("field"),
            ("id", s("f")),
            ("text", s("")),
            ("max", V::Int(9)),
            ("on_enter", on.clone()),
        ]),
        map(&[kind("button"), ("text", s("Go")), ("on_click", on.clone())]),
        map(&[kind("button"), ("text", s("No"))]),
        map(&[
            kind("list"),
            ("items", V::Array(vec![s("a"), s("b")])),
            ("on_pick", on.clone()),
        ]),
    ]);
    let asked: Vec<_> = ran
        .host
        .asked
        .iter()
        .map(|(op, r)| (*op, V::all(r)))
        .collect();
    let page = |n, back, items| {
        (
            call::UI_PAGE,
            V::Array(vec![V::Int(n), V::Bool(back), items]),
        )
    };
    assert_eq!(
        asked,
        [page(1, true, items), page(2, false, V::Array(vec![]))]
    );
}

// --- what the app gets ---------------------------------------------------------------------------

#[test]
fn a_status_is_an_error_or_a_word() {
    let statuses = [
        Status::Ok,
        Status::Denied,
        Status::BadArgument,
        Status::NotFound,
        Status::TooBig,
        Status::Full,
        Status::Busy,
        Status::NoCard,
        Status::Off,
        Status::Unsupported,
        Status::Failed,
        Status::Text,
        Status::Wait,
    ];
    let page = "ui.page, {items = {}}";
    for call in [
        "store.get",
        page,
        "messages.on",
        "send.ask, {}",
        "contacts.list",
    ] {
        let name = call.split(',').next().expect("a name");
        for status in statuses {
            let result = if call == "contacts.list" {
                ok(&V::Array(vec![V::Int(1), V::Nil]))
            } else {
                yes()
            };
            let log = {
                let answer = Answer::new(status.code(), &result.bytes);
                let src = format!("{SHOW} try({call}) ui.close()");
                let mut ran = asking(&src, &[answer], |_| {});
                assert_eq!(ran.end, End::Finished);
                ran.host.take_log()
            };
            let want = match status {
                Status::Ok if call == "contacts.list" => "true 1 nil\n".into(),
                Status::Ok => "true true\n".into(),
                Status::Denied => format!("no permission for '{name}'\"\n"),
                Status::BadArgument => format!("bad argument to '{name}'\"\n"),
                other => format!("true nil {:?}\n", other.word().expect("a word")),
            };
            assert!(log.ends_with(&want), "{call} {status:?}: {log}");
        }
    }
    for status in [13, 14, 127, 128, 255] {
        let log = got("store.get", Answer::new(status, &[0]));
        assert!(log.ends_with("bad answer\""), "{status}: {log}");
    }
}

#[test]
fn several_results_come_one_by_one() {
    let list = V::Array(vec![map(&[("chat", s("@a1")), ("hops", V::Nil)])]);
    let answer = ok(&V::Array(vec![list, V::Int(32)]));
    assert_eq!(
        got("contacts.list", answer),
        "true {1={chat=\"@a1\"}} 32",
        "nil in a map is no entry"
    );
    let answer = ok(&V::Array(vec![V::Array(vec![]), V::Int(9), V::Bool(true)]));
    assert_eq!(got("messages.since", answer), "true {} 9 true");
    for wrong in [
        V::Nil,
        V::Array(vec![]),
        V::Array(vec![V::Nil]),
        V::Array(vec![V::Nil; 3]),
        map(&[("a", V::Nil), ("b", V::Nil)]),
    ] {
        let log = got("contacts.list", ok(&wrong));
        assert!(log.ends_with("bad answer\""), "{wrong:?}: {log}");
    }
}

#[test]
fn without_a_mailbox_every_call_is_unsupported() {
    let src = format!(
        "{SHOW} try(node.info) try(store.set, 'k', print) try(ui.page, {{items = {{}}}})
         try(ui.dialog, {{}}) try(messages.on, log) try(send.ask, {{}})
         try(location.get) try(sound.play, {{}}) try(sound.stop)"
    );
    let log = common::output(&src);
    assert_eq!(log, "true nil \"unsupported\"\n".repeat(9), "and it ends");
}

// --- limits --------------------------------------------------------------------------------------

#[test]
fn a_request_may_fill_the_mailbox_and_no_more() {
    // The array of arguments, then the string's tag and length.
    let room = REQUEST_MAX - 3 - 3;
    let long = |n: usize| sent(&format!("return ('x'):rep({n})"));
    assert_eq!(long(room), Ok(V::Str(vec![b'x'; room])));
    let too_big = || Err("true nil \"too big\"".into());
    for n in [room + 1, 65_535, 65_536, 65_536 + 5, 100_000] {
        assert_eq!(long(n), too_big(), "{n}");
    }
    let list = |n: usize| {
        sent(&format!(
            "local t = {{}} for i = 1, {n} do t[i] = true end return t"
        ))
    };
    assert_eq!(list(room), Ok(V::Array(vec![V::Bool(true); room])));
    assert_eq!(list(room + 1), too_big());
    assert_eq!(list(REQUEST_MAX + 1), too_big());
    // One byte short at each kind of value, and in the middle of its parts.
    for (value, size) in [("true", 1), ("7", 9), ("''", 3), ("{}", 3), ("{a = 1}", 13)] {
        for over in 0..=size {
            let fill = REQUEST_MAX - 3 - 3 - size + over;
            let main = format!("{SHOW} try(store.set, ('x'):rep({fill}), {value})");
            let ran = asking(&main, &[yes()], |_| {});
            assert_eq!(
                ran.host.asked.len(),
                usize::from(over == 0),
                "{value} {over}"
            );
            assert_eq!(ran.end, End::Finished);
        }
    }
}

#[test]
fn maps_and_keys_have_a_size() {
    let entries = |n| {
        sent(&format!(
            "local t = {{}} for i = 1, {n} do t['k' .. i] = i end return t"
        ))
    };
    let Ok(V::Map(m)) = entries(255) else {
        panic!("255 entries fit");
    };
    assert_eq!(m.len(), 255);
    assert_eq!(entries(256), Err("true nil \"too big\"".into()));
    let key = |n| sent(&format!("return {{[('k'):rep({n})] = 1}}"));
    assert_eq!(key(255), Ok(V::Map(vec![(vec![b'k'; 255], V::Int(1))])));
    assert_eq!(key(256), Err("true nil \"too big\"".into()));
}

#[test]
fn values_are_at_most_four_deep_both_ways() {
    assert!(sent("return {{{1}}}").is_ok(), "with the arguments' array");
    for deeper in ["return {{{{}}}}", "return {a = {b = {c = {d = 1}}}}"] {
        let e = sent(deeper).expect_err("refused");
        assert!(e.contains("too many tables inside each other"), "{e}");
    }
    let nested = |n| (0..n).fold(V::Int(1), |v, _| V::Array(vec![v]));
    assert_eq!(got("node.info", ok(&nested(4))), "true {1={1={1={1=1}}}}");
    for v in [nested(5), map(&[("a", nested(4))])] {
        assert!(got("node.info", ok(&v)).ends_with("bad answer\""));
    }
    // The array of several results counts.
    let answer = |n| ok(&V::Array(vec![nested(n), V::Nil]));
    assert!(got("contacts.list", answer(3)).starts_with("true"));
    assert!(got("contacts.list", answer(4)).ends_with("bad answer\""));
}

#[test]
fn a_reply_may_fill_the_mailbox() {
    let long = Answer::new(0, &V::Str(vec![b'y'; REPLY_MAX - 3]).bytes());
    let main = "local s = node.info() log(#s) log(s == ('y'):rep(#s))";
    let ran = |answer| asking(main, &[answer], |_| {}).host.take_log();
    assert_eq!(ran(long.clone()), format!("{}\ntrue\n", REPLY_MAX - 3));
    // A length beyond the mailbox counts as all of it.
    for len in [REPLY_MAX + 1, 1 << 16, usize::MAX] {
        let mut lie = long.clone();
        lie.reply.len = len;
        assert_eq!(ran(lie), format!("{}\ntrue\n", REPLY_MAX - 3), "{len}");
    }
}

// --- arguments that attack -----------------------------------------------------------------------

#[test]
fn only_plain_values_are_passed_on() {
    let refused = "only nil, booleans, integers, strings and tables can be passed on";
    for (value, why) in [
        ("print", refused),
        ("function() end", refused),
        ("coroutine.create(print)", refused),
        ("{{print}}", refused),
        ("0.5", "number has no integer representation"),
        ("1/0", "number has no integer representation"),
        ("0/0", "number has no integer representation"),
        ("2^63", "number has no integer representation"),
        ("{x = 1e300}", "number has no integer representation"),
        ("{1, x = 2}", "both a list and have names"),
        ("{[2] = 1}", "a list or have names as keys"),
        ("{[0] = 1}", "a list or have names as keys"),
        ("{[-1] = 1}", "a list or have names as keys"),
        ("{[math.mininteger] = 1, 1}", "a list or have names as keys"),
        ("{[1.5] = 1}", "a list or have names as keys"),
        ("{[true] = 1}", "a list or have names as keys"),
        ("{[{}] = 1}", "a list or have names as keys"),
        ("{1, nil, 3}", "holes"),
    ] {
        let e = sent(&format!("return {value}")).expect_err(value);
        assert!(
            e.starts_with("false") && e.contains(why) && e.contains("#1 to 'store.get'"),
            "{value}: {e}"
        );
    }
    for (value, n) in [
        ("3.0", 3),
        ("-0.0", 0),
        ("-2^63", i64::MIN),
        ("1e15", 1_000_000_000_000_000),
    ] {
        assert_eq!(sent(&format!("return {value}")), Ok(V::Int(n)), "{value}");
    }
}

/// A metatable whose every method would be noticed.
const NOSY: &str = "local nosy = {} for _, m in ipairs{'index', 'newindex', 'len', 'pairs', 'call',
  'tostring', 'eq', 'lt', 'le', 'concat', 'name', 'unm', 'close', 'mode'} do
  nosy['__' .. m] = function() log('ran ' .. m) error('ran') end
end nosy.__mode = nil ";

#[test]
fn no_metamethod_runs() {
    let list = sent(&format!("{NOSY} return setmetatable({{1, 2}}, nosy)"));
    assert_eq!(list, Ok(V::Array(vec![V::Int(1), V::Int(2)])));
    let named = sent(&format!(
        "{NOSY} return setmetatable({{a = setmetatable({{}}, nosy)}}, nosy)"
    ));
    assert_eq!(named, Ok(map(&[("a", V::Array(vec![]))])));
    // The tables of the other functions, and strings, whose metatable the app can change.
    let main = format!(
        "{NOSY} for k, v in pairs(nosy) do
           -- `log` itself asks for this one.
           if k ~= '__tostring' then getmetatable('')[k] = v end
         end
         local function t(v) return setmetatable(v, nosy) end
         ui.page(t{{items = t{{ui.label(t{{text = 'a'}}), ui.list(t{{items = t{{'b'}}, on_pick = log}})}}}})
         ui.dialog(t{{text = 'a', buttons = t{{'b'}}}})
         send.ask(t{{chat = 'a', text = 'b'}})
         ui.page{{items = {{t{{kind = 'label'}}}}}}
         log('done')"
    );
    let mut ran = asking(&main, &[yes(), yes(), yes(), yes()], |_| {});
    assert_eq!(ran.host.take_log(), "done\n", "{:?}", ran.end);
    assert_eq!(ran.host.asked.len(), 4);
    // What only __index would give is not there.
    let main = "local t = setmetatable({}, {__index = {items = {}, text = 'x', kind = 'label'}})
                log(select(2, pcall(ui.page, t)))
                log(select(2, pcall(ui.page, {items = {t}})))";
    let log = asking(main, &[], |_| {}).host.take_log();
    assert!(log.contains("'items' must be a table"), "{log}");
    assert!(
        log.contains("item 1: not made by a function of 'ui'"),
        "{log}"
    );
}

/// `__index` and `__gc` cannot change a table while it is read; `pairs` in the app's own code can.
#[test]
fn tables_that_change_are_sent_as_they_are_at_the_call() {
    let log = asking(
        &format!(
            "{SHOW} local t = setmetatable({{1, 2, 3}}, {{__index = function(t, k) rawset(t, k, k) return k end}})
             local x = t[5]
             try(store.get, t)
             local m = {{a = 1, b = 2, c = 3}}
             for k in pairs(m) do m[k] = nil try(store.get, m) m[k] = m end
             try(store.get, m)"
        ),
        &[],
        |_| {},
    )
    .host;
    let mut log = log;
    let text = log.take_log();
    assert!(text.contains("a list or have names"), "{text}");
    assert!(text.contains("too many tables inside each other"), "{text}");
}

#[test]
fn recursive_and_huge_tables_are_refused() {
    for (value, why) in [
        ("local t = {} t[1] = t return t", "inside each other"),
        ("local t = {} t.t = t return t", "inside each other"),
        (
            "local a, b = {}, {} a[1] = b b.a = a return a",
            "inside each other",
        ),
        (
            "local t = {} for i = 1, 9000 do t[i] = i end return t",
            "too big",
        ),
        (
            "local t = {} for i = 1, 3000 do t['k' .. i] = i end return t",
            "too big",
        ),
        (
            "local a = {1, 2, 3, 4, 5, 6, 7, 8, 9, 10} local b = {}
             for i = 1, 100 do b[i] = a end return {b, b, b, b, b, b, b, b, b, b}",
            "too big",
        ),
    ] {
        let e = sent(value).expect_err(value);
        assert!(e.contains(why), "{value}: {e}");
    }
}

/// An empty table with much memory behind it costs a pass over that memory for three bytes.
#[test]
fn a_slow_request_can_be_stopped() {
    let main = "local t = {} for i = 1, 8000 do t[i] = i end for i = 8000, 1, -1 do t[i] = nil end
                local all = {} for i = 1, 2700 do all[i] = t end
                log('ready')
                while true do pcall(store.get, all) end";
    let stop = std::sync::Arc::new(StopFlag::new());
    let mut host = Script::new(&stop);
    host.answers = [yes()].into();
    host.answers_again = true;
    let options = Options {
        limit: Duration::from_millis(150),
        ..Options::default()
    };
    let src = [Source {
        name: "main.lua",
        text: main.as_bytes(),
    }];
    let mut ran = run_serving(&src, &options, &stop, host).expect("it loads");
    assert_eq!(ran.end, End::Stopped);
    assert!(ran.stopped_in.expect("by the clock") < Duration::from_millis(200));
    assert_eq!(ran.host.take_log(), "ready\n");
}

#[test]
fn a_page_with_mistakes_is_an_error() {
    for (src, why) in [
        ("ui.page()", "table expected, got no value"),
        ("ui.page{}", "'items' must be a table"),
        ("ui.page{items = {}, back = 1}", "'back' must be a function"),
        ("ui.page{items = {1}}", "item 1: not made by a function"),
        ("ui.page{items = {{kind = 'gauge'}}}", "item 1: not made by"),
        ("ui.page{items = {{kind = 5}}}", "item 1: not made by"),
        (
            "ui.page{items = {{kind = 'label\\0'}}}",
            "item 1: not made by",
        ),
        (
            "ui.page{items = {{kind = 'list\\0x'}}}",
            "item 1: not made by",
        ),
        ("ui.page{items = {{kind = 'labe'}}}", "item 1: not made by"),
        (
            "ui.page{items = {ui.label{}, ui.button{on_click = 'x'}}}",
            "item 2: its handler must be a function",
        ),
        (
            "ui.page{items = {ui.label{text = print}}}",
            "item 1: only nil",
        ),
        (
            "ui.page{items = {ui.list{items = {{}}}}}",
            "item 1: too many tables",
        ),
        (
            "ui.label('x')",
            "bad argument #1 to 'label' (table expected",
        ),
        ("ui.dialog{text = 1.5}", "'text': number has no integer"),
        ("ui.dialog{on_pick = {}}", "'on_pick' must be a function"),
        (
            "send.ask{text = 'a', done = 1}",
            "'done' must be a function",
        ),
        ("send.ask{chat = print}", "'chat': only nil"),
        (
            "messages.on(1)",
            "bad argument #1 to 'on' (function expected",
        ),
    ] {
        let ran = asking(src, &[], |_| {});
        let End::Error(e) = ran.end else {
            panic!("{src}: {:?}", ran.end);
        };
        assert!(e.contains(why), "{src}: {e}");
        assert!(ran.host.asked.is_empty(), "{src}");
    }
    let items = |n| {
        let main = format!(
            "local t = {{}} for i = 1, {n} do t[i] = ui.label{{}} end print(ui.page{{items = t}})
             ui.close()"
        );
        asking(&main, &[yes()], |_| {}).host.take_log()
    };
    assert_eq!(
        (items(253), items(254)),
        ("true\n".into(), "nil\ttoo big\n".into())
    );
}

// --- replies that attack ---------------------------------------------------------------------------

#[test]
fn every_part_of_a_reply_is_a_bad_answer() {
    let whole = map(&[
        ("name", s("node")),
        ("n", V::Int(5)),
        (
            "list",
            V::Array(vec![V::Bool(true), V::Array(vec![s("x")])]),
        ),
        ("radio", map(&[("sf", V::Nil)])),
    ])
    .bytes();
    assert!(got("node.info", Answer::new(0, &whole)).starts_with("true {"));
    let bad = |bytes: &[u8]| {
        let log = got("node.info", Answer::new(0, bytes));
        assert!(
            log.starts_with("false") && log.ends_with("bad answer\""),
            "{log}"
        );
    };
    for end in 0..whole.len() {
        // What the reply does not claim is there all the same, and must not count.
        let mut answer = Answer::new(0, &whole);
        answer.reply.len = end;
        let log = got("node.info", answer);
        assert!(log.ends_with("bad answer\""), "{end}: {log}");
        bad(&whole[..end]);
    }
    let more = [&whole[..], &[0]].concat();
    bad(&more);
    for bytes in [
        &[7][..],
        &[0xff],
        &[0x80, 0, 0],
        &[4, 0xff, 0xff, b'x'],
        &[4, 2, 0, b'x'],
        &[5, 0xff, 0xff, 0],
        &[5, 0, 1, 0],
        &[6, 0xff, 1, b'a', 0],
        &[6, 1, 0xff, b'a', 0],
        &[6, 1, 4, 3, 0, b'a', 0],
        &[5, 1, 0, 9],
    ] {
        bad(bytes);
    }
}

/// Counts that promise much must not reserve much.
#[test]
fn a_claim_takes_no_memory() {
    let mut bytes = Vec::new();
    for _ in 0..4 {
        bytes.extend([5, 0xf0, 0x3f]);
    }
    bytes.resize(REPLY_MAX, 9);
    let main = "collectgarbage() collectgarbage('stop') local before = collectgarbage('count')
                log((pcall(node.info))) log(collectgarbage('count') - before < 4)";
    let mut ran = asking(main, &[Answer::new(0, &bytes)], |_| {});
    assert_eq!(ran.host.take_log(), "false\ntrue\n");
}

#[test]
fn keys_twice_and_odd_keys_do_no_harm() {
    let twice = map(&[
        ("a", V::Int(1)),
        ("a", V::Int(2)),
        ("", V::Int(3)),
        ("a", V::Nil),
    ]);
    assert_eq!(got("node.info", ok(&twice)), "true {=3}");
}

#[test]
fn a_reply_without_memory_for_it_is_an_error_of_the_app() {
    let main = "local keep = {}
                local ok, e = pcall(function() while true do keep[#keep + 1] = {node.info()} end end)
                keep = nil log(e) log(#node.info())";
    let big = Answer::new(0, &V::Array(vec![V::Array(vec![]); 5000]).bytes());
    let mut ran = asking(main, &[big], |h| h.answers_again = true);
    assert_eq!(ran.host.take_log(), "not enough memory\n5000\n");
    assert_eq!(ran.end, End::Finished);
}

// --- pages ------------------------------------------------------------------------------------------

fn ui(page: u8, item: u8, arg: u16) -> Event {
    Event::Ui { page, item, arg }
}

fn at_once(events: &[Event]) -> std::collections::VecDeque<(u64, Event)> {
    events.iter().map(|&e| (0, e)).collect()
}

#[test]
fn a_page_calls_its_handlers() {
    let main = "local function say(what) return function(...) log(what .. ' ' .. select('#', ...) .. ' ' .. tostring((...))) end end
        ui.page{back = say 'back', items = {
          ui.label{text = ''}, ui.field{on_enter = say 'enter'}, ui.button{on_click = say 'click'},
          ui.list{on_pick = say 'pick'}, ui.button{},
        }}";
    let mut ran = asking(main, &[yes()], |h| {
        h.events = at_once(&[
            Event::Key(b'x'),
            ui(1, 2, 0),
            ui(1, 3, 0),
            ui(1, 4, 65_535),
            // No handler, no such item, another page.
            ui(1, 1, 0),
            ui(1, 5, 0),
            ui(1, 6, 0),
            ui(1, 0, 0),
            ui(1, 253, 1),
            ui(1, 255, 1),
            ui(0, 2, 0),
            ui(2, 2, 0),
            ui(1, 254, 0),
        ]);
    });
    assert_eq!(
        ran.host.take_log(),
        "enter 0 nil\nclick 0 nil\npick 1 65535\nback 0 nil\n"
    );
    assert_eq!(ran.end, End::Stopped, "the page kept it alive");
    assert_eq!(ran.host.callbacks, 5, "main and four handlers");
}

#[test]
fn an_event_for_an_earlier_page_is_dropped() {
    let main = "local function show(n)
                  ui.page{items = {ui.button{on_click = function() log(n) show(n + 1) end}}}
                end show(1)";
    let mut ran = asking(main, &[yes()], |h| {
        h.answers_again = true;
        // Two quick clicks on the first page, then one on the second.
        h.events = at_once(&[ui(1, 1, 0), ui(1, 1, 0), ui(2, 1, 0), ui(1, 1, 0)]);
    });
    assert_eq!(ran.host.take_log(), "1\n2\n");
}

#[test]
fn a_page_the_firmware_refused_changes_nothing() {
    let main = "ui.page{items = {ui.button{on_click = function() log('first') end}}}
                log(select(2, ui.page{items = {ui.button{on_click = function() log('second') end}}}))
                log(select(2, ui.dialog{on_pick = log}))
                log(select(2, messages.on(log)))
                log(select(2, send.ask{done = log}))";
    let busy = Answer::new(6, &[]);
    let mut ran = asking(main, &[yes(), busy], |h| {
        // The first answer comes once, the second for all others.
        h.events = at_once(&[
            ui(2, 1, 0),
            ui(3, 255, 1),
            Event::News,
            Event::Answer { code: 0 },
            ui(1, 1, 0),
        ]);
        let busy = h.answers.back().cloned().expect("two answers");
        h.answers.extend(std::iter::repeat_n(busy, 4));
    });
    assert_eq!(ran.host.take_log(), "busy\n".repeat(4) + "first\n");
    // Without the page there would be nothing to wait for.
    let ran = asking("ui.page{items = {}}", &[Answer::new(6, &[])], |_| {});
    assert_eq!(ran.end, End::Finished);
}

#[test]
fn a_dialog_answers_once() {
    let main = "ui.page{items = {ui.button{on_click = function() log('page') end}}}
                ui.dialog{buttons = {'a'}, on_pick = function(i) log('one ' .. i) end}
                ui.dialog{buttons = {'a'}, on_pick = function(i) log('two ' .. i) end}";
    let mut ran = asking(main, &[yes(), yes(), yes()], |h| {
        h.events = at_once(&[ui(2, 255, 1), ui(3, 255, 2), ui(3, 255, 2), ui(1, 1, 0)]);
    });
    assert_eq!(ran.host.take_log(), "two 2\npage\n");
    // A new page takes the dialog away.
    let main = "ui.dialog{on_pick = log} ui.page{items = {}}";
    let mut ran = asking(main, &[yes(), yes()], |h| {
        h.events = at_once(&[ui(1, 255, 1)]);
    });
    assert_eq!((ran.host.take_log().as_str(), ran.end), ("", End::Stopped));
}

#[test]
fn a_dialog_alone_keeps_the_app_until_it_is_answered() {
    for (src, log) in [
        ("ui.dialog{buttons = {'a'}, on_pick = log}", "3\n"),
        ("ui.dialog{buttons = {'a'}}", ""),
    ] {
        let mut ran = asking(src, &[yes()], |h| h.events = at_once(&[ui(1, 255, 3)]));
        assert_eq!(
            (ran.end, ran.host.take_log().as_str()),
            (End::Finished, log)
        );
        assert_eq!(asking(src, &[yes()], |_| {}).end, End::Stopped, "it waits");
    }
}

#[test]
fn closing_ends_an_app_quietly() {
    for main in [
        "timer.every(1, log) input.on(log) ui.close() log('after')",
        "pcall(ui.close) log('after')",
        "coroutine.wrap(function() xpcall(ui.close, log) end)() log('after')",
        "table.sort({1, 2, 3}, ui.close) log('after')",
        "timer.after(1, function() ui.close() log('after') end) input.on(log)",
    ] {
        let (end, log) = common::script(main);
        assert_eq!((end, log.as_str()), (End::Finished, ""), "{main}");
    }
}

#[test]
fn the_last_of_page_and_picture_has_the_screen() {
    let main = "gfx.clear(1) print(gfx.present())
                ui.page{items = {ui.button{on_click = function() log('click') end}}}
                timer.after(500, function()
                  gfx.rect(0, 0, 1, 1, 1) print(gfx.present())
                  gfx.rect(0, 0, 1, 1, 1) print(gfx.present())
                end)";
    let mut ran = asking(main, &[yes()], |h| {
        h.events = [
            // The firmware draws its page again itself; the picture must not come up.
            (1100, Event::Redraw),
            (1200, ui(1, 1, 0)),
            (1600, ui(1, 1, 0)),
            (1700, Event::Redraw),
        ]
        .into();
    });
    assert_eq!(
        ran.host.take_log(),
        "76800\nclick\n76800\n1\n",
        "whole after a page, and no click on a page that is gone"
    );
    assert_eq!(
        ran.host.presents, 3,
        "nothing is left to wait for the redraw"
    );
    assert_eq!(ran.end, End::Finished);
}

#[test]
fn a_picture_comes_back_after_a_dialog() {
    let main = "gfx.clear(1) gfx.present()
                ui.dialog{buttons = {'a'}, on_pick = function(i) log(i) input.on(log) end}";
    let mut ran = asking(main, &[yes()], |h| {
        h.events = [(1100, Event::Redraw), (1200, ui(1, 255, 1))].into();
    });
    assert_eq!(ran.host.take_log(), "1\n");
    let full: Vec<_> = ran.host.shown.iter().map(|p| p.0).collect();
    assert_eq!(
        full,
        [true, true],
        "once at the start, once after the dialog"
    );
}

#[test]
fn page_numbers_go_round() {
    let main = "local n = 0
                local function show() ui.page{items = {ui.button{on_click = function() log(n) end}}} end
                for i = 1, 300 do n = i show() end";
    let ran = asking(main, &[yes()], |h| h.answers_again = true);
    let numbers: Vec<_> = ran
        .host
        .asked
        .iter()
        .map(|(_, r)| match V::all(r) {
            V::Array(a) => a[0].clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    let want: Vec<_> = (1..=255).chain(1..=45).map(V::Int).collect();
    assert_eq!(numbers, want);
}

// --- messages ----------------------------------------------------------------------------------------

#[test]
fn news_calls_the_handler_and_keeps_the_app() {
    let main = "local n = 0
                messages.on(function(...)
                  n = n + 1 log(n + select('#', ...)) if n == 2 then messages.on(nil) end
                end)";
    let mut ran = asking(main, &[yes()], |h| {
        h.answers_again = true;
        h.events = at_once(&[Event::News, Event::News, Event::News]);
    });
    assert_eq!(ran.host.take_log(), "1\n2\n");
    assert_eq!(ran.end, End::Finished);
    assert_eq!(asking(main, &[yes()], |_| {}).end, End::Stopped, "it waits");
}

#[test]
fn an_answer_calls_done_once() {
    let main = "send.ask{chat = '#0', text = 'hi', done = function(how) log(how) end}";
    for (code, word) in [
        (0, "sent"),
        (1, "failed"),
        (2, "cancelled"),
        (3, "timeout"),
        (4, "failed"),
        (255, "failed"),
    ] {
        let mut ran = asking(main, &[yes()], |h| {
            h.events = at_once(&[Event::Answer { code }, Event::Answer { code: 0 }]);
        });
        assert_eq!(ran.host.take_log(), format!("{word}\n"));
        assert_eq!(ran.end, End::Finished, "then nothing is open");
    }
    assert_eq!(asking(main, &[yes()], |_| {}).end, End::Stopped, "it waits");
    let ran = asking("send.ask{}", &[yes()], |h| {
        h.events = at_once(&[Event::Answer { code: 0 }]);
    });
    assert_eq!(ran.end, End::Finished, "also without `done`");
    // A second request while one is open: the first keeps its handler.
    let main = "send.ask{done = function(how) log('first ' .. how) end}
                log(select(2, send.ask{done = function(how) log('second ' .. how) end}))";
    let mut ran = asking(main, &[yes(), Answer::new(6, &[])], |h| {
        h.events = at_once(&[Event::Answer { code: 2 }]);
    });
    assert_eq!(ran.host.take_log(), "busy\nfirst cancelled\n");
    // Also when the host would take it, because the answer to the first is on its way.
    let mut ran = asking(main, &[yes(), yes()], |h| {
        h.events = at_once(&[Event::Answer { code: 0 }]);
    });
    assert_eq!(ran.host.take_log(), "busy\nfirst sent\n");
    assert_eq!(ran.end, End::Finished);
    // From `done` on it may ask again.
    let main = "send.ask{done = function(how)
                  log(how) log(send.ask{done = function(how) log('then ' .. how) end})
                end}";
    let mut ran = asking(main, &[yes(), yes()], |h| {
        h.events = at_once(&[Event::Answer { code: 0 }, Event::Answer { code: 2 }]);
    });
    assert_eq!(ran.host.take_log(), "sent\ntrue\nthen cancelled\n");
}

#[test]
fn no_timer_runs_between_a_request_to_send_and_its_answer() {
    // The click comes when the timer is due too, and a timer has its turn after an event.
    let main = "timer.after(50, function() log('timer') end)
                input.on(function()
                  input.on(nil)
                  send.ask{done = function(how) log(how) end}
                end)";
    let mut ran = asking(main, &[yes()], |h| {
        h.callback_ms = 100;
        h.events = at_once(&[Event::Click, Event::Answer { code: 0 }]);
    });
    assert_eq!(ran.host.take_log(), "sent\ntimer\n");
    assert_eq!(ran.end, End::Finished);
}

// --- stopping --------------------------------------------------------------------------------------------

/// The flag is set inside the call itself: nothing of the app runs after it, whatever the answer.
#[test]
fn nothing_runs_after_a_stop_in_a_call() {
    let calls = [
        "store.get('k')",
        "node.info()",
        "contacts.list()",
        "ui.page{items = {}}",
        "ui.dialog{}",
        "messages.on(log)",
        "send.ask{}",
    ];
    for call in calls {
        let main = format!(
            "local function f() {call} log('after') end
             local function again() while true do xpcall(f, log) log('again') end end
             while true do pcall(coroutine.wrap(again)) log('out') end"
        );
        for answer in [
            yes(),
            Answer::new(1, &[]),
            Answer::new(6, &[]),
            Answer::new(0, &[9]),
        ] {
            // Main's start is the first call, the operation the second.
            let mut ran = asking(&main, &[answer], |h| h.stop_in_call = Some(2));
            assert_eq!(ran.end, End::Stopped, "{call}");
            assert_eq!(ran.host.take_log(), "", "{call}");
            assert_eq!((ran.host.asked.len(), ran.host.calls_after_stop), (1, 0));
        }
    }
}

/// A firmware that does not answer until the app is stopped.
struct Silent(Script);

impl Host for Silent {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }
    fn log(&mut self, text: &[u8]) {
        self.0.log(text);
    }
    fn wait(&mut self, until_ms: Option<u64>) -> em_lua::host::Wait {
        self.0.wait(until_ms)
    }
    fn text(
        &mut self,
        pic: &mut [u8],
        x: i32,
        y: i32,
        s: &str,
        color: u16,
    ) -> Option<em_lua::gfx::Region> {
        self.0.text(pic, x, y, s, color)
    }
    fn present(
        &mut self,
        pic: &[u8],
        full: bool,
        changed: &em_lua::gfx::Changed,
    ) -> Result<u32, common::PresentErr> {
        self.0.present(pic, full, changed)
    }
}

impl Serve for Silent {
    fn serve(&mut self, _: u16, _: &[u8], reply: &mut [u8]) -> Reply {
        while !self.0.stop.is_set() {
            std::thread::sleep(Duration::from_millis(1));
        }
        reply[0] = 2;
        Reply { status: 0, len: 1 }
    }
}

#[test]
fn an_app_that_waits_for_an_answer_can_be_stopped() {
    let stop = std::sync::Arc::new(StopFlag::new());
    let options = Options {
        limit: Duration::from_millis(50),
        ..Options::default()
    };
    let src = [Source {
        name: "main.lua",
        text: b"while true do pcall(store.get, 'k') log('after') end",
    }];
    let host = Silent(Script::new(&stop));
    let mut ran = run_serving(&src, &options, &stop, host).expect("it loads");
    assert_eq!(ran.end, End::Stopped);
    assert!(ran.stopped_in.expect("by the clock") < Duration::from_millis(200));
    assert_eq!(ran.host.0.take_log(), "");
}

/// The firmware decides what an app may do: without any permission the calls still reach it.
#[test]
fn the_app_side_refuses_nothing_by_itself() {
    let stop = std::sync::Arc::new(StopFlag::new());
    let options = Options {
        permissions: Permissions::default(),
        ..Options::default()
    };
    let src = [Source {
        name: "main.lua",
        text: b"for _, f in ipairs{contacts.list, channels.list, messages.list, messages.since} do pcall(f) end
                pcall(messages.on, log) pcall(send.ask, {})",
    }];
    let mut host = Script::new(&stop);
    host.answers = [Answer::new(Status::Denied.code(), &[])].into();
    host.answers_again = true;
    let ran = run_serving(&src, &options, &stop, host).expect("it loads");
    assert_eq!((ran.end, ran.host.asked.len()), (End::Finished, 6));
}

#[test]
fn the_script_of_all_calls_runs() {
    let main = include_str!("scripts/calls.lua");
    let ran = app(&[("main.lua", main)], &Options::default(), |_| {});
    assert_eq!(ran.end, End::Finished, "without a firmware");
    let ran = asking(main, &[yes()], |h| h.answers_again = true);
    assert_eq!(ran.end, End::Stopped, "its page waits");
    assert!(ran.host.asked.len() >= 20);
}
