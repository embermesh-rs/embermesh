//! Tests of the widgets of apps: the wire form (with byte vectors for the C side to compare), every
//! limit at and beyond its edge, random requests, focus, scrolling, typing, touch, stale events, and
//! what the painting may and may not touch. Set `EM_APPUI_CAPTURES` to a folder to get PNGs.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::*;
use crate::input::TouchPhase::{Down, Move, Up};
use crate::paint::Cell;
use crate::theme::STATUS;

// ---- an encoder, written here so that the tests do not trust the decoder's own crate -----------

#[derive(Clone, Debug)]
enum V {
    Nil,
    Bool(bool),
    Int(i64),
    Str(Vec<u8>),
    Arr(Vec<V>),
    Map(Vec<(&'static str, V)>),
}

fn s(t: &str) -> V {
    V::Str(t.as_bytes().to_vec())
}

fn enc(v: &V, out: &mut Vec<u8>) {
    match v {
        V::Nil => out.push(0),
        V::Bool(false) => out.push(1),
        V::Bool(true) => out.push(2),
        V::Int(i) => {
            out.push(3);
            out.extend(i.to_le_bytes());
        }
        V::Str(b) => {
            out.push(4);
            out.extend(
                u16::try_from(b.len())
                    .expect("a short string")
                    .to_le_bytes(),
            );
            out.extend(b);
        }
        V::Arr(a) => {
            out.push(5);
            out.extend(u16::try_from(a.len()).expect("a short array").to_le_bytes());
            a.iter().for_each(|v| enc(v, out));
        }
        V::Map(m) => {
            out.push(6);
            out.push(u8::try_from(m.len()).expect("a small map"));
            for (k, v) in m {
                out.push(k.len() as u8);
                out.extend(k.as_bytes());
                enc(v, out);
            }
        }
    }
}

fn bytes(v: &V) -> Vec<u8> {
    let mut out = Vec::new();
    enc(v, &mut out);
    out
}

fn page_v(n: i64, back: bool, items: Vec<V>) -> V {
    V::Arr(vec![V::Int(n), V::Bool(back), V::Arr(items)])
}

fn page(n: i64, back: bool, items: Vec<V>) -> Vec<u8> {
    bytes(&page_v(n, back, items))
}

fn dialog(n: i64, text: &str, buttons: &[&str]) -> Vec<u8> {
    bytes(&V::Arr(vec![
        V::Int(n),
        s(text),
        V::Arr(buttons.iter().map(|b| s(b)).collect()),
    ]))
}

fn label(t: &str) -> V {
    V::Map(vec![("kind", s("label")), ("text", s(t))])
}

fn styled(t: &str, style: &str) -> V {
    V::Map(vec![
        ("kind", s("label")),
        ("text", s(t)),
        ("style", s(style)),
    ])
}

fn field(id: &str, t: &str, max: i64, enter: bool) -> V {
    let mut m = vec![
        ("kind", s("field")),
        ("id", s(id)),
        ("text", s(t)),
        ("max", V::Int(max)),
    ];
    if enter {
        m.push(("on_enter", V::Bool(true)));
    }
    V::Map(m)
}

fn button(t: &str, click: bool) -> V {
    let mut m = vec![("kind", s("button")), ("text", s(t))];
    if click {
        m.push(("on_click", V::Bool(true)));
    }
    V::Map(m)
}

fn list(rows: &[&str], pick: bool) -> V {
    let mut m = vec![
        ("kind", s("list")),
        ("items", V::Arr(rows.iter().map(|r| s(r)).collect())),
    ];
    if pick {
        m.push(("on_pick", V::Bool(true)));
    }
    V::Map(m)
}

fn with_id(v: V, id: &str) -> V {
    match v {
        V::Map(mut m) => {
            m.push(("id", s(id)));
            V::Map(m)
        }
        other => other,
    }
}

fn ui() -> AppUi {
    AppUi::new("Notes", false)
}

fn shown(ui: &mut AppUi, items: Vec<V>) {
    ui.set_page(&page(1, false, items)).expect("a good page");
}

fn press(ui: &mut AppUi, k: Key) -> Outcome {
    ui.input(InputEvent::Key(k), 10_000)
}

fn down(ui: &mut AppUi) {
    ui.input(InputEvent::Ball { dx: 0, dy: 1 }, 10_000);
}

fn up(ui: &mut AppUi) {
    ui.input(InputEvent::Ball { dx: 0, dy: -1 }, 10_000);
}

fn typed(ui: &mut AppUi, t: &str) {
    for b in t.bytes() {
        press(ui, Key::Char(b));
    }
}

fn touch(ui: &mut AppUi, x: u16, y: u16, phase: TouchPhase, now: u32) {
    ui.input(InputEvent::Touch { x, y, phase }, now);
}

fn tap(ui: &mut AppUi, x: u16, y: u16, now: u32) {
    touch(ui, x, y, Down, now);
    touch(ui, x, y, Up, now + 50);
}

fn events(ui: &mut AppUi) -> Vec<UiEvent> {
    core::iter::from_fn(|| ui.take_event()).collect()
}

fn ev(page: u8, item: u8, arg: u16) -> UiEvent {
    UiEvent { page, item, arg }
}

fn page_of(ui: &AppUi) -> &Page {
    ui.page.as_ref().expect("a page")
}

fn focus(ui: &AppUi) -> Option<(usize, usize)> {
    page_of(ui).focus.map(|u| (u.item, u.row))
}

// ---- rendering --------------------------------------------------------------------------------

fn render_on(ui: &AppUi, fill: u8) -> Vec<u8> {
    let mut buf = vec![fill; 320 * 240 * 2];
    let mut c = Canvas::new(Rect::SCREEN, &mut buf);
    ui.paint(&mut Paint::Draw(&mut c));
    buf
}

fn render(ui: &AppUi) -> Vec<u8> {
    render_on(ui, 0)
}

fn cells(ui: &AppUi) -> Vec<Cell> {
    let mut v = Vec::new();
    ui.paint(&mut Paint::Collect(&mut v));
    v
}

fn rows(buf: &[u8], y0: usize, y1: usize) -> &[u8] {
    &buf[y0 * 640..y1 * 640]
}

// ---- the wire form -----------------------------------------------------------------------------

/// The page of the wire form's documentation, byte by byte: `[1, true, [label, button]]`.
#[rustfmt::skip]
const PAGE_BYTES: [u8; 77] = [
    0x05, 0x03, 0x00,                                           // array of 3
    0x03, 1, 0, 0, 0, 0, 0, 0, 0,                               // the page's number, 1
    0x02,                                                       // there is a `back`
    0x05, 0x02, 0x00,                                           // two items
    0x06, 0x02,                                                 // a map of 2
    0x04, b'k', b'i', b'n', b'd',                               //   key "kind"
    0x04, 0x05, 0x00, b'l', b'a', b'b', b'e', b'l',             //   "label"
    0x04, b't', b'e', b'x', b't',                               //   key "text"
    0x04, 0x02, 0x00, b'H', b'i',                               //   "Hi"
    0x06, 0x03,                                                 // a map of 3
    0x04, b'k', b'i', b'n', b'd',                               //   key "kind"
    0x04, 0x06, 0x00, b'b', b'u', b't', b't', b'o', b'n',       //   "button"
    0x04, b't', b'e', b'x', b't',                               //   key "text"
    0x04, 0x02, 0x00, b'G', b'o',                               //   "Go"
    0x08, b'o', b'n', b'_', b'c', b'l', b'i', b'c', b'k',       //   key "on_click"
    0x02,                                                       //   true
];

/// The dialog of the documentation: `[2, "Save?", ["Yes", "No"]]`.
#[rustfmt::skip]
const DIALOG_BYTES: [u8; 34] = [
    0x05, 0x03, 0x00,                                           // array of 3
    0x03, 2, 0, 0, 0, 0, 0, 0, 0,                               // the dialog's number, 2
    0x04, 0x05, 0x00, b'S', b'a', b'v', b'e', b'?',             // the text
    0x05, 0x02, 0x00,                                           // two buttons
    0x04, 0x03, 0x00, b'Y', b'e', b's',
    0x04, 0x02, 0x00, b'N', b'o',
];

#[test]
fn the_documented_page_bytes_are_what_the_encoder_makes_and_what_is_decoded() {
    let items = vec![label("Hi"), button("Go", true)];
    assert_eq!(page(1, true, items), PAGE_BYTES);
    let mut u = ui();
    u.set_page(&PAGE_BYTES).expect("the documented page");
    let p = page_of(&u);
    assert_eq!((p.number, p.back, p.items.len()), (1, true, 2));
    assert!(matches!(&p.items[0].body, Body::Label { text, style: Style::Normal } if text == "Hi"));
    assert!(matches!(&p.items[1].body, Body::Button { text, click: true } if text == "Go"));
    // The first unit that can have the focus is the button, and Enter on it is an event for item 2.
    assert_eq!(focus(&u), Some((1, 0)));
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(1, 2, 0)]);
}

#[test]
fn the_documented_dialog_bytes_are_what_the_encoder_makes_and_what_is_decoded() {
    assert_eq!(dialog(2, "Save?", &["Yes", "No"]), DIALOG_BYTES);
    let mut u = ui();
    u.set_dialog(&DIALOG_BYTES, 0)
        .expect("the documented dialog");
    press_at(&mut u, Key::Enter, 1_000);
    assert_eq!(events(&mut u), [ev(2, ITEM_DIALOG, 1)]);
    assert!(!u.has_dialog());
}

fn press_at(ui: &mut AppUi, k: Key, now: u32) {
    ui.input(InputEvent::Key(k), now);
}

#[test]
fn every_field_an_item_may_have_decodes() {
    let item = V::Map(vec![
        ("kind", s("field")),
        ("id", s("name")),
        ("text", s("abc")),
        ("style", s("bold")),
        ("max", V::Int(10)),
        ("items", V::Arr(vec![s("x")])),
        ("on_enter", V::Bool(true)),
        ("on_click", V::Bool(false)),
        ("on_pick", V::Bool(true)),
        ("unknown", V::Arr(vec![V::Nil])),
    ]);
    let mut u = ui();
    shown(&mut u, vec![item]);
    assert_eq!(u.value(b"name"), Some("abc"));
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(1, 1, 0)]);
}

#[test]
fn a_page_with_no_items_and_a_nil_back_is_a_page() {
    let r = bytes(&V::Arr(vec![V::Int(7), V::Nil, V::Arr(vec![])]));
    let mut u = ui();
    u.set_page(&r).expect("an empty page");
    assert!(u.has_page() && u.grabs_input());
    assert_eq!(focus(&u), None);
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Close);
}

#[test]
fn bad_shapes_are_bad_arguments() {
    let item = || label("x");
    let cases: Vec<(&str, V)> = vec![
        ("not an array", V::Int(1)),
        ("two elements", V::Arr(vec![V::Int(1), V::Arr(vec![])])),
        (
            "four elements",
            V::Arr(vec![V::Int(1), V::Bool(false), V::Arr(vec![]), V::Nil]),
        ),
        (
            "number is a string",
            V::Arr(vec![s("1"), V::Bool(false), V::Arr(vec![])]),
        ),
        ("number 0", page_v(0, false, vec![])),
        ("number 256", page_v(256, false, vec![])),
        ("number -1", page_v(-1, false, vec![])),
        (
            "back is a number",
            V::Arr(vec![V::Int(1), V::Int(1), V::Arr(vec![])]),
        ),
        (
            "items is a map",
            V::Arr(vec![V::Int(1), V::Bool(false), V::Map(vec![])]),
        ),
        ("item is a string", page_v(1, false, vec![s("label")])),
        ("item is nil", page_v(1, false, vec![V::Nil])),
        (
            "no kind",
            page_v(1, false, vec![V::Map(vec![("text", s("x"))])]),
        ),
        (
            "kind is nil",
            page_v(1, false, vec![V::Map(vec![("kind", V::Nil)])]),
        ),
        (
            "kind is a number",
            page_v(1, false, vec![V::Map(vec![("kind", V::Int(1))])]),
        ),
        (
            "unknown kind",
            page_v(1, false, vec![V::Map(vec![("kind", s("gauge"))])]),
        ),
        (
            "kind in other case",
            page_v(1, false, vec![V::Map(vec![("kind", s("Label"))])]),
        ),
        (
            "kind twice",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("label")), ("kind", s("label"))])],
            ),
        ),
        (
            "text is a number",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("label")), ("text", V::Int(5))])],
            ),
        ),
        (
            "text is a bool",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("label")), ("text", V::Bool(true))])],
            ),
        ),
        ("style unknown", page_v(1, false, vec![styled("x", "huge")])),
        (
            "style in other case",
            page_v(1, false, vec![styled("x", "Bold")]),
        ),
        (
            "style is a number",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("label")), ("style", V::Int(1))])],
            ),
        ),
        (
            "id is a number",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("field")), ("id", V::Int(1))])],
            ),
        ),
        ("id is empty", page_v(1, false, vec![with_id(item(), "")])),
        (
            "max is a string",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("field")), ("max", s("9"))])],
            ),
        ),
        ("max is 0", page_v(1, false, vec![field("a", "", 0, false)])),
        (
            "max is -5",
            page_v(1, false, vec![field("a", "", -5, false)]),
        ),
        (
            "handler is a number",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("button")), ("on_click", V::Int(1))])],
            ),
        ),
        (
            "handler is nil",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("button")), ("on_click", V::Nil)])],
            ),
        ),
        (
            "items is a string",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("list")), ("items", s("abc"))])],
            ),
        ),
        (
            "a row is a number",
            page_v(
                1,
                false,
                vec![V::Map(vec![
                    ("kind", s("list")),
                    ("items", V::Arr(vec![V::Int(1)])),
                ])],
            ),
        ),
        (
            "a row is an array",
            page_v(
                1,
                false,
                vec![V::Map(vec![
                    ("kind", s("list")),
                    ("items", V::Arr(vec![V::Arr(vec![])])),
                ])],
            ),
        ),
        (
            "items on a label is checked too",
            page_v(
                1,
                false,
                vec![V::Map(vec![("kind", s("label")), ("items", V::Int(3))])],
            ),
        ),
        (
            "the same id twice",
            page_v(
                1,
                false,
                vec![with_id(item(), "a"), with_id(button("b", true), "a")],
            ),
        ),
    ];
    for (what, v) in cases {
        let mut u = ui();
        assert_eq!(u.set_page(&bytes(&v)), Err(Refused::BadArgument), "{what}");
        assert!(!u.has_page(), "{what}");
    }
}

#[test]
fn bytes_that_are_no_value_or_have_more_after_it_are_bad_arguments() {
    let good = page(
        1,
        false,
        vec![
            label("x"),
            field("f", "ab", 5, true),
            list(&["a", "b"], true),
        ],
    );
    let mut u = ui();
    u.set_page(&good).expect("the whole of it");
    // Cut at any point, and with one byte more.
    for n in 0..good.len() {
        assert_eq!(
            ui().set_page(&good[..n]),
            Err(Refused::BadArgument),
            "cut at {n}"
        );
    }
    let mut more = good.clone();
    more.push(0);
    assert_eq!(ui().set_page(&more), Err(Refused::BadArgument));
    // An unknown tag where a value is.
    let mut tag = good.clone();
    tag[0] = 9;
    assert_eq!(ui().set_page(&tag), Err(Refused::BadArgument));
    assert_eq!(ui().set_page(&[]), Err(Refused::BadArgument));
    assert_eq!(ui().set_dialog(&[], 0), Err(Refused::BadArgument));
    // A count that promises more than the bytes hold.
    let mut lies = good.clone();
    lies[12] = 0xFF;
    lies[13] = 0xFF;
    assert!(ui().set_page(&lies).is_err());
}

#[test]
fn a_map_nested_too_deep_is_refused() {
    // The call (1), the items (2), an item (3), a list's items (4): one level more is too deep.
    let deeper = V::Map(vec![
        ("kind", s("list")),
        ("items", V::Arr(vec![V::Arr(vec![s("x")])])),
    ]);
    assert_eq!(
        ui().set_page(&page(1, false, vec![deeper])),
        Err(Refused::BadArgument)
    );
    let unknown = V::Map(vec![
        ("kind", s("label")),
        ("zzz", V::Arr(vec![V::Arr(vec![V::Nil])])),
    ]);
    assert_eq!(
        ui().set_page(&page(1, false, vec![unknown])),
        Err(Refused::BadArgument)
    );
}

#[test]
fn refusals_have_their_statuses() {
    assert_eq!(Refused::BadArgument.status(), Status::BadArgument);
    assert_eq!(Refused::TooBig.status(), Status::TooBig);
}

// ---- limits -----------------------------------------------------------------------------------

fn x(n: usize) -> String {
    "x".repeat(n)
}

#[test]
fn items_per_page_at_and_beyond_the_edge() {
    for (n, ok) in [
        (0, true),
        (1, true),
        (29, true),
        (30, true),
        (31, false),
        (253, false),
    ] {
        let items = (0..n).map(|_| label("a")).collect();
        let r = ui().set_page(&page(1, false, items));
        assert_eq!(r.is_ok(), ok, "{n} items");
        if !ok {
            assert_eq!(r, Err(Refused::TooBig));
        }
    }
    // A count that lies is refused before anything is read for it.
    let mut b = page(1, false, vec![]);
    let n = b.len();
    b[n - 2] = 31;
    assert_eq!(ui().set_page(&b), Err(Refused::TooBig));
}

#[test]
fn label_text_at_and_beyond_the_edge() {
    for (n, ok) in [
        (0, true),
        (1, true),
        (199, true),
        (200, true),
        (201, false),
        (5000, false),
    ] {
        let r = ui().set_page(&page(1, false, vec![label(&x(n))]));
        assert_eq!(r.is_ok(), ok, "{n}");
        assert!(ok || r == Err(Refused::TooBig));
    }
    // Characters, not bytes: 200 of three bytes are fine, 201 are not.
    let wide = |n| "\u{20ac}".repeat(n);
    assert!(
        ui().set_page(&page(1, false, vec![label(&wide(200))]))
            .is_ok()
    );
    assert_eq!(
        ui().set_page(&page(1, false, vec![label(&wide(201))])),
        Err(Refused::TooBig)
    );
    // A byte that is no UTF-8 is one character that shows as `?`, and counts as one.
    let mut bad = V::Str(vec![0xFF; 200]);
    let item = |t: V| V::Map(vec![("kind", s("label")), ("text", t)]);
    assert!(
        ui().set_page(&page(1, false, vec![item(bad.clone())]))
            .is_ok()
    );
    bad = V::Str(vec![0xFF; 201]);
    assert_eq!(
        ui().set_page(&page(1, false, vec![item(bad)])),
        Err(Refused::TooBig)
    );
}

#[test]
fn field_max_and_text_at_and_beyond_the_edge() {
    for (max, ok) in [
        (1, true),
        (63, true),
        (64, true),
        (65, false),
        (1 << 40, false),
    ] {
        let r = ui().set_page(&page(1, false, vec![field("a", "", max, false)]));
        assert_eq!(r.is_ok(), ok, "max {max}");
        assert!(ok || r == Err(Refused::TooBig));
    }
    // The default is 64.
    let item = V::Map(vec![("kind", s("field")), ("text", s(&x(64)))]);
    assert!(ui().set_page(&page(1, false, vec![item])).is_ok());
    let item = V::Map(vec![("kind", s("field")), ("text", s(&x(65)))]);
    assert_eq!(
        ui().set_page(&page(1, false, vec![item])),
        Err(Refused::TooBig)
    );
    // The text may fill `max` and no more.
    assert!(
        ui().set_page(&page(1, false, vec![field("a", &x(9), 9, false)]))
            .is_ok()
    );
    assert_eq!(
        ui().set_page(&page(1, false, vec![field("a", &x(10), 9, false)])),
        Err(Refused::TooBig)
    );
    assert!(
        ui().set_page(&page(1, false, vec![field("a", &x(64), 64, false)]))
            .is_ok()
    );
}

#[test]
fn button_and_list_text_at_and_beyond_the_edge() {
    for (n, ok) in [(0, true), (40, true), (41, false)] {
        assert_eq!(
            ui().set_page(&page(1, false, vec![button(&x(n), true)]))
                .is_ok(),
            ok,
            "{n}"
        );
    }
    for (n, ok) in [
        (0, true),
        (1, true),
        (99, true),
        (100, true),
        (101, false),
        (3000, false),
    ] {
        let rows: Vec<V> = (0..n).map(|_| s("r")).collect();
        let item = V::Map(vec![("kind", s("list")), ("items", V::Arr(rows))]);
        let r = ui().set_page(&page(1, false, vec![item]));
        assert_eq!(r.is_ok(), ok, "{n} rows");
        assert!(ok || r == Err(Refused::TooBig));
    }
    for (n, ok) in [(1, true), (40, true), (41, false)] {
        let r = ui().set_page(&page(1, false, vec![list(&[&x(n)], false)]));
        assert_eq!(r.is_ok(), ok, "row of {n}");
        assert!(ok || r == Err(Refused::TooBig));
    }
}

#[test]
fn all_lists_of_a_page_have_at_most_200_rows_together() {
    let rows = |n: usize| list(&vec!["r"; n], false);
    for (lists, ok) in [
        (vec![100, 100], true),
        (vec![100, 100, 0], true),
        (vec![100, 100, 1], false),
        (vec![67, 67, 67], false),
        (vec![100; 20], false),
    ] {
        let r = ui().set_page(&page(1, false, lists.iter().map(|n| rows(*n)).collect()));
        assert_eq!(
            r,
            if ok { Ok(()) } else { Err(Refused::TooBig) },
            "{lists:?}"
        );
    }
    // Rows on an item that is no list count too.
    let odd = |n: usize| {
        V::Map(vec![
            ("kind", s("label")),
            ("items", V::Arr(vec![s("r"); n])),
        ])
    };
    let r = ui().set_page(&page(1, false, vec![odd(100), odd(100), rows(1)]));
    assert_eq!(r, Err(Refused::TooBig));
}

#[test]
fn debug_shows_nothing_of_the_app_or_the_user() {
    let mut u = ui();
    shown(
        &mut u,
        vec![label("secret-1"), field("f", "secret-2", 20, true)],
    );
    u.set_dialog(&dialog(2, "secret-3", &["secret-4"]), 0)
        .expect("a dialog");
    let text = alloc::format!("{u:?}");
    assert!(!text.contains("secret") && !text.contains("115"), "{text}");
    assert_eq!(Refused::NoMemory.status(), Status::Full);
}

#[test]
fn ids_at_and_beyond_the_edge() {
    for (n, ok) in [(1, true), (32, true), (33, false), (255, false)] {
        let r = ui().set_page(&page(1, false, vec![field(&x(n), "", 5, false)]));
        assert_eq!(r.is_ok(), ok, "id of {n}");
        assert!(ok || r == Err(Refused::BadArgument));
    }
    // Different ids are fine, also on different kinds.
    let items = vec![
        with_id(label("a"), "one"),
        with_id(button("b", true), "two"),
        field("three", "", 5, false),
    ];
    assert!(ui().set_page(&page(1, false, items)).is_ok());
}

#[test]
fn dialog_text_and_buttons_at_and_beyond_the_edge() {
    for (n, ok) in [
        (0, true),
        (1, true),
        (200, true),
        (201, false),
        (8000, false),
    ] {
        let r = ui().set_dialog(&dialog(1, &x(n), &["Ok"]), 0);
        assert_eq!(r.is_ok(), ok, "text of {n}");
        assert!(ok || r == Err(Refused::TooBig));
    }
    assert!(
        ui().set_dialog(&dialog(1, &"\u{20ac}".repeat(200), &["Ok"]), 0)
            .is_ok()
    );
    assert_eq!(
        ui().set_dialog(&dialog(1, &"\u{20ac}".repeat(201), &["Ok"]), 0),
        Err(Refused::TooBig)
    );
    assert_eq!(
        ui().set_dialog(&dialog(1, "t", &[]), 0),
        Err(Refused::BadArgument)
    );
    for n in 1..=3 {
        let names = ["a", "b", "c"];
        assert!(
            ui().set_dialog(&dialog(1, "t", &names[..n]), 0).is_ok(),
            "{n} buttons"
        );
    }
    assert_eq!(
        ui().set_dialog(&dialog(1, "t", &["a", "b", "c", "d"]), 0),
        Err(Refused::TooBig)
    );
    for (n, ok) in [(1, true), (16, true), (17, false)] {
        let r = ui().set_dialog(&dialog(1, "t", &[&x(n)]), 0);
        assert_eq!(r.is_ok(), ok, "button of {n}");
        assert!(ok || r == Err(Refused::TooBig));
    }
    // A button that looks empty says nothing.
    for name in ["", " ", "   "] {
        assert_eq!(
            ui().set_dialog(&dialog(1, "t", &[name]), 0),
            Err(Refused::BadArgument)
        );
    }
    // A nil text is the empty text; any other type is refused.
    let nil = bytes(&V::Arr(vec![V::Int(1), V::Nil, V::Arr(vec![s("Ok")])]));
    assert!(ui().set_dialog(&nil, 0).is_ok());
    let num = bytes(&V::Arr(vec![V::Int(1), V::Int(3), V::Arr(vec![s("Ok")])]));
    assert_eq!(ui().set_dialog(&num, 0), Err(Refused::BadArgument));
    for n in [0, 256, -3] {
        assert_eq!(
            ui().set_dialog(&dialog(n, "t", &["Ok"]), 0),
            Err(Refused::BadArgument)
        );
    }
    let not_buttons = bytes(&V::Arr(vec![V::Int(1), s("t"), s("Ok")]));
    assert_eq!(ui().set_dialog(&not_buttons, 0), Err(Refused::BadArgument));
    let number_button = bytes(&V::Arr(vec![V::Int(1), s("t"), V::Arr(vec![V::Int(1)])]));
    assert_eq!(
        ui().set_dialog(&number_button, 0),
        Err(Refused::BadArgument)
    );
}

// ---- text ------------------------------------------------------------------------------------

#[test]
fn text_of_the_app_is_made_plain() {
    let mut u = ui();
    let evil = "a\u{202e}b\u{200b}c\u{feff}d\x07e\tf\u{85}g\u{2028}h\u{ad}i";
    let t = V::Str(evil.as_bytes().to_vec());
    let bad = V::Str(b"x\xFFy\xC3z".to_vec());
    shown(
        &mut u,
        vec![
            V::Map(vec![("kind", s("label")), ("text", t.clone())]),
            V::Map(vec![("kind", s("label")), ("text", bad)]),
            V::Map(vec![
                ("kind", s("field")),
                ("id", s("f")),
                ("text", t.clone()),
            ]),
            V::Map(vec![("kind", s("button")), ("text", t.clone())]),
            V::Map(vec![("kind", s("list")), ("items", V::Arr(vec![t]))]),
        ],
    );
    let texts: Vec<&str> = page_of(&u)
        .items
        .iter()
        .flat_map(|it| match &it.body {
            Body::Label { text, .. } | Body::Field { text, .. } | Body::Button { text, .. } => {
                vec![text.as_str()]
            }
            Body::List { rows, .. } => rows.iter().map(String::as_str).collect(),
        })
        .collect();
    assert_eq!(texts[0], "a?b?c?d?e?f?g?h?i");
    assert_eq!(texts[1], "x?y??z".replace("??", "?"), "a bad run is one ?");
    for t in &texts[2..] {
        assert_eq!(*t, "a?b?c?d?e?f?g?h?i");
    }
    assert_eq!(u.value(b"f"), Some("a?b?c?d?e?f?g?h?i"));
}

#[test]
fn a_label_and_a_dialog_keep_line_breaks_and_nothing_else_does() {
    let mut u = ui();
    shown(
        &mut u,
        vec![
            label("one\ntwo"),
            field("f", "a\nb", 9, false),
            button("c\nd", false),
        ],
    );
    let p = page_of(&u);
    assert!(matches!(&p.items[0].body, Body::Label { text, .. } if text == "one\ntwo"));
    assert_eq!(u.value(b"f"), Some("a?b"));
    assert!(matches!(&p.items[2].body, Body::Button { text, .. } if text == "c?d"));
    // Two lines high, not one.
    assert!(p.items[0].h > ui_line(Face::Body) * 2 - 1);
    u.set_dialog(&dialog(3, "x\ny\u{202e}", &["a\nb"]), 0)
        .expect("a dialog");
    let d = u.dialog.as_ref().expect("a dialog");
    assert_eq!((d.text.as_str(), d.buttons[0].as_str()), ("x\ny?", "a?b"));
}

fn ui_line(face: Face) -> i32 {
    line_h(face)
}

#[test]
fn the_name_is_quoted_cut_and_plain() {
    assert_eq!(clean_name("Snake"), "Snake");
    assert_eq!(clean_name("Sn\"ake"), "Sn'ake");
    assert_eq!(clean_name("a\u{202e}b\nc"), "a?b?c");
    assert_eq!(clean_name(&x(24)).len(), 24);
    assert_eq!(clean_name(&x(25)), std::format!("{}\u{2026}", x(23)));
    assert_eq!(clean_name(&"\u{20ac}".repeat(30)).chars().count(), 24);
    assert_eq!(clean_name(""), "");
    assert_eq!(AppUi::new("A\"B", true).name(), "A'B");
}

// ---- value, replace, focus kept ----------------------------------------------------------------

#[test]
fn value_is_the_text_of_the_field_with_that_id() {
    let mut u = ui();
    assert_eq!(u.value(b"f"), None, "no page");
    shown(
        &mut u,
        vec![
            with_id(label("L"), "l"),
            field("f", "ab", 9, false),
            field("g", "", 9, false),
        ],
    );
    assert_eq!(u.value(b"f"), Some("ab"));
    assert_eq!(u.value(b"g"), Some(""));
    assert_eq!(u.value(b"l"), None, "a label has no value");
    assert_eq!(u.value(b"zz"), None);
    assert_eq!(u.value(b""), None);
    // The field with the focus is the first one.
    assert_eq!(focus(&u), Some((1, 0)));
    typed(&mut u, "cd");
    assert_eq!(u.value(b"f"), Some("abcd"));
    assert_eq!(u.value(b"g"), Some(""));
    u.clear();
    assert_eq!(u.value(b"f"), None);
}

#[test]
fn a_refused_page_leaves_the_old_one() {
    let mut u = ui();
    shown(&mut u, vec![field("f", "keep", 9, true), button("b", true)]);
    typed(&mut u, "!");
    down(&mut u);
    assert!(u.take_redraw());
    assert!(!u.take_redraw());
    let before = page_of(&u).clone();
    assert_eq!(
        u.set_page(&page(2, false, vec![label(&x(201))])),
        Err(Refused::TooBig)
    );
    assert_eq!(u.set_page(&[1, 2, 3]), Err(Refused::BadArgument));
    assert!(*page_of(&u) == before);
    assert!(!u.take_redraw(), "nothing changed, nothing to paint");
    assert_eq!(
        u.set_dialog(&dialog(0, "t", &["a"]), 0),
        Err(Refused::BadArgument)
    );
    assert!(!u.has_dialog());
}

#[test]
fn focus_stays_on_the_item_with_the_same_id() {
    let mut u = ui();
    shown(
        &mut u,
        vec![
            with_id(button("one", true), "one"),
            with_id(button("two", true), "two"),
            with_id(button("three", true), "three"),
        ],
    );
    down(&mut u);
    down(&mut u);
    assert_eq!(focus(&u), Some((2, 0)));
    // The same ids, in another order and with one more in front.
    let items = vec![
        label("new"),
        with_id(button("three", true), "three"),
        with_id(button("one", true), "one"),
    ];
    u.set_page(&page(2, false, items)).expect("a page");
    assert_eq!(focus(&u), Some((1, 0)));
    // An id that is gone: the first item that can have the focus.
    u.set_page(&page(
        3,
        false,
        vec![label("x"), button("a", true), button("b", true)],
    ))
    .expect("a page");
    assert_eq!(focus(&u), Some((1, 0)));
    // A page that had no focused id does not carry one over.
    down(&mut u);
    assert_eq!(focus(&u), Some((2, 0)));
    u.set_page(&page(4, false, vec![button("a", true), button("b", true)]))
        .expect("a page");
    assert_eq!(focus(&u), Some((0, 0)));
}

#[test]
fn a_list_keeps_its_row_and_the_scroll_with_the_same_id() {
    let rows: Vec<String> = (0..100).map(|i| std::format!("row {i}")).collect();
    let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
    let items = || vec![with_id(list(&refs, true), "rows")];
    let mut u = ui();
    shown(&mut u, items());
    for _ in 0..40 {
        down(&mut u);
    }
    assert_eq!(focus(&u), Some((0, 40)));
    let scroll = page_of(&u).scroll;
    assert!(scroll > 0);
    u.set_page(&page(2, false, items())).expect("a page");
    assert_eq!(focus(&u), Some((0, 40)));
    assert_eq!(page_of(&u).scroll, scroll);
    assert!(page_of(&u).visible(page_of(&u).focus.expect("focus")));
    // A shorter list under the same id: the last row.
    u.set_page(&page(
        3,
        false,
        vec![with_id(list(&refs[..10], true), "rows")],
    ))
    .expect("a page");
    assert_eq!(focus(&u), Some((0, 9)));
    assert!(page_of(&u).visible(page_of(&u).focus.expect("focus")));
    // An empty list cannot have the focus.
    u.set_page(&page(
        4,
        false,
        vec![with_id(list(&[], true), "rows"), button("b", true)],
    ))
    .expect("a page");
    assert_eq!(focus(&u), Some((1, 0)));
}

#[test]
fn a_new_page_drops_the_events_of_the_old_one_and_the_dialog() {
    let mut u = ui();
    shown(&mut u, vec![button("a", true), field("f", "", 5, true)]);
    press(&mut u, Key::Enter);
    down(&mut u);
    press(&mut u, Key::Enter);
    assert_eq!(u.events.len(), 2);
    u.set_dialog(&dialog(5, "t", &["Ok"]), 0).expect("a dialog");
    assert!(u.has_dialog());
    u.set_page(&page(9, false, vec![button("b", true)]))
        .expect("a page");
    assert!(!u.has_dialog(), "a page takes the dialog's place too");
    assert_eq!(events(&mut u), []);
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(9, 1, 0)]);
}

#[test]
fn a_new_dialog_drops_the_answers_to_the_old_one_but_not_the_page_events() {
    let mut u = ui();
    shown(&mut u, vec![button("a", true)]);
    press(&mut u, Key::Enter);
    u.set_dialog(&dialog(5, "t", &["Ok", "No"]), 0)
        .expect("a dialog");
    press_at(&mut u, Key::Enter, 5_000);
    assert_eq!(u.events.len(), 2);
    u.set_dialog(&dialog(6, "t2", &["Ok"]), 5_000)
        .expect("a dialog");
    assert_eq!(events(&mut u), [ev(1, 1, 0)]);
}

#[test]
fn clear_ends_page_dialog_and_events() {
    let mut u = ui();
    shown(&mut u, vec![button("a", true)]);
    press(&mut u, Key::Enter);
    u.set_dialog(&dialog(5, "t", &["Ok"]), 0).expect("a dialog");
    u.take_redraw();
    u.clear();
    assert!(!u.has_page() && !u.has_dialog() && !u.grabs_input());
    assert_eq!(events(&mut u), []);
    assert!(u.take_redraw());
    assert_eq!(press(&mut u, Key::Enter), Outcome::Used);
    assert_eq!(events(&mut u), []);
}

// ---- keys --------------------------------------------------------------------------------------

#[test]
fn buttons_fields_and_rows_send_their_events_and_labels_do_not() {
    let mut u = ui();
    shown(
        &mut u,
        vec![
            label("title"),
            button("go", true),
            button("silent", false),
            field("f", "", 9, true),
            field("g", "", 9, false),
            list(&["a", "b", "c"], true),
            list(&["x", "y"], false),
        ],
    );
    let mut got = Vec::new();
    for _ in 0..8 {
        press(&mut u, Key::Enter);
        got.extend(events(&mut u));
        down(&mut u);
    }
    // Item numbers count from 1 and include the label; the silent ones send nothing.
    assert_eq!(
        got,
        [
            ev(1, 2, 0),
            ev(1, 4, 0),
            ev(1, 6, 1),
            ev(1, 6, 2),
            ev(1, 6, 3)
        ]
    );
    // The trackball's click is Enter.
    let mut u = ui();
    shown(&mut u, vec![button("go", true)]);
    u.input(InputEvent::Click, 0);
    assert_eq!(events(&mut u), [ev(1, 1, 0)]);
}

#[test]
fn up_and_down_do_not_wrap() {
    let mut u = ui();
    shown(&mut u, vec![button("a", true), button("b", true)]);
    up(&mut u);
    assert_eq!(focus(&u), Some((0, 0)));
    down(&mut u);
    down(&mut u);
    down(&mut u);
    assert_eq!(focus(&u), Some((1, 0)));
    up(&mut u);
    assert_eq!(focus(&u), Some((0, 0)));
    // Left and right do nothing on a page.
    u.input(InputEvent::Ball { dx: 1, dy: 0 }, 0);
    u.input(InputEvent::Ball { dx: -1, dy: 0 }, 0);
    assert_eq!(focus(&u), Some((0, 0)));
}

#[test]
fn typing_goes_to_the_field_up_to_max_and_backspace_erases() {
    let mut u = ui();
    shown(&mut u, vec![field("f", "", 4, true), button("b", true)]);
    typed(&mut u, "abcdef");
    assert_eq!(u.value(b"f"), Some("abcd"));
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Used);
    assert_eq!(u.value(b"f"), Some("abc"));
    for _ in 0..5 {
        assert_eq!(
            press(&mut u, Key::Backspace),
            Outcome::Used,
            "an empty field keeps the app"
        );
    }
    assert_eq!(u.value(b"f"), Some(""));
    // Keys that are no characters do nothing.
    for k in [
        Key::Other(0x1B),
        Key::Other(0x7F),
        Key::Char(0x1F),
        Key::Char(0x7F),
        Key::Char(0x80),
    ] {
        press(&mut u, k);
    }
    assert_eq!(u.value(b"f"), Some(""));
    // With the focus elsewhere typing goes nowhere.
    down(&mut u);
    typed(&mut u, "zz");
    assert_eq!(u.value(b"f"), Some(""));
    assert_eq!(events(&mut u), []);
}

#[test]
fn a_field_that_starts_full_takes_no_more() {
    let mut u = ui();
    shown(&mut u, vec![field("f", "abc", 3, false)]);
    typed(&mut u, "d");
    assert_eq!(u.value(b"f"), Some("abc"));
    press(&mut u, Key::Backspace);
    typed(&mut u, "de");
    assert_eq!(u.value(b"f"), Some("abd"));
}

#[test]
fn backspace_closes_runs_back_or_does_nothing() {
    // No field, no back: the app closes.
    let mut u = ui();
    shown(&mut u, vec![button("b", true)]);
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Close);
    assert_eq!(events(&mut u), []);
    // With a back function: its event, and no close.
    let mut u = ui();
    u.set_page(&page(4, true, vec![button("b", true)]))
        .expect("a page");
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Used);
    assert_eq!(events(&mut u), [ev(4, ITEM_BACK, 0)]);
    // A field with the focus keeps the Backspace.
    u.set_page(&page(5, true, vec![field("f", "a", 3, false)]))
        .expect("a page");
    press(&mut u, Key::Backspace);
    assert_eq!(events(&mut u), []);
    assert_eq!(u.value(b"f"), Some(""));
    // A dialog is modal: no close, no back.
    u.set_dialog(&dialog(6, "t", &["Ok"]), 0).expect("a dialog");
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Used);
    assert!(u.has_dialog());
    assert_eq!(events(&mut u), []);
    // Nothing on the screen: nothing happens.
    let mut u = ui();
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Used);
}

// ---- the dialog --------------------------------------------------------------------------------

#[test]
fn a_dialog_moves_and_picks_and_never_wraps() {
    let mut u = ui();
    u.set_dialog(&dialog(8, "Sure?", &["Yes", "No", "Maybe"]), 0)
        .expect("a dialog");
    let now = 1_000;
    assert_eq!(u.dialog.as_ref().expect("d").sel, 0);
    u.input(InputEvent::Ball { dx: 0, dy: -1 }, now);
    assert_eq!(u.dialog.as_ref().expect("d").sel, 0);
    u.input(InputEvent::Ball { dx: 0, dy: 1 }, now);
    u.input(InputEvent::Ball { dx: 1, dy: 0 }, now);
    u.input(InputEvent::Ball { dx: 1, dy: 0 }, now);
    assert_eq!(u.dialog.as_ref().expect("d").sel, 2);
    u.input(InputEvent::Ball { dx: -1, dy: 0 }, now);
    assert_eq!(u.dialog.as_ref().expect("d").sel, 1);
    u.input(InputEvent::Click, now);
    assert_eq!(events(&mut u), [ev(8, ITEM_DIALOG, 2)]);
    assert!(!u.has_dialog());
    // It is over: another Enter is no answer.
    u.input(InputEvent::Click, now);
    assert_eq!(events(&mut u), []);
}

#[test]
fn a_dialog_ignores_enter_and_touch_for_a_moment() {
    let mut u = ui();
    u.set_dialog(&dialog(1, "t", &["Ok"]), 1_000)
        .expect("a dialog");
    for now in [1_000, 1_001, 1_000 + DIALOG_GUARD_MS - 1] {
        press_at(&mut u, Key::Enter, now);
        assert_eq!(events(&mut u), [], "at {now}");
        assert!(u.has_dialog());
    }
    let b = u.dialog.as_ref().expect("d").button_rect(0);
    let (bx, by) = (b.x + 5, b.y + 5);
    tap(&mut u, bx, by, 1_100);
    assert_eq!(events(&mut u), []);
    press_at(&mut u, Key::Enter, 1_000 + DIALOG_GUARD_MS);
    assert_eq!(events(&mut u), [ev(1, ITEM_DIALOG, 1)]);
    // The clock wraps.
    u.set_dialog(&dialog(2, "t", &["Ok"]), u32::MAX - 10)
        .expect("a dialog");
    press_at(&mut u, Key::Enter, 5);
    assert_eq!(events(&mut u), []);
    press_at(&mut u, Key::Enter, DIALOG_GUARD_MS);
    assert_eq!(events(&mut u), [ev(2, ITEM_DIALOG, 1)]);
}

#[test]
fn a_dialog_stays_when_the_app_is_too_busy_to_hear_it() {
    let mut u = ui();
    shown(&mut u, vec![button("b", true)]);
    for _ in 0..EVENTS_MAX + 5 {
        press(&mut u, Key::Enter);
    }
    assert_eq!(u.events.len(), EVENTS_MAX, "the rest was dropped");
    u.set_dialog(&dialog(2, "t", &["Ok"]), 0).expect("a dialog");
    press_at(&mut u, Key::Enter, 5_000);
    assert!(u.has_dialog(), "there was no room for its answer");
    assert_eq!(events(&mut u).len(), EVENTS_MAX);
    press_at(&mut u, Key::Enter, 5_000);
    assert_eq!(events(&mut u), [ev(2, ITEM_DIALOG, 1)]);
    assert!(!u.has_dialog());
}

#[test]
fn a_dialog_over_a_page_takes_the_input_and_the_page_gets_none() {
    let mut u = ui();
    shown(&mut u, vec![field("f", "", 5, true), button("b", true)]);
    u.set_dialog(&dialog(2, "t", &["Ok"]), 0).expect("a dialog");
    typed(&mut u, "abc");
    down(&mut u);
    assert_eq!(u.value(b"f"), Some(""));
    assert_eq!(focus(&u), Some((0, 0)));
    tap(&mut u, 20, 60, 9_000);
    assert_eq!(events(&mut u), []);
    assert!(u.has_dialog());
}

#[test]
fn a_dialog_with_no_page_grabs_input_too() {
    let mut u = AppUi::new("Pic", true);
    assert!(!u.grabs_input());
    u.set_dialog(&dialog(2, "t", &["Ok"]), 0).expect("a dialog");
    assert!(u.grabs_input() && !u.has_page());
    assert_eq!(press(&mut u, Key::Backspace), Outcome::Used);
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(2, ITEM_DIALOG, 1)]);
    assert!(!u.grabs_input());
}

// ---- scrolling ---------------------------------------------------------------------------------

#[test]
fn thirty_buttons_can_all_be_reached_and_the_focus_is_always_in_view_after_a_press() {
    let items: Vec<V> = (0..30)
        .map(|i| button(&std::format!("b{i}"), true))
        .collect();
    let mut u = ui();
    shown(&mut u, items);
    assert_eq!(page_of(&u).items.len(), 30);
    assert!(page_of(&u).total > VIEW_H);
    let mut last = 0;
    for presses in 0..200 {
        let f = focus(&u).expect("a focus");
        assert!(f.0 >= last, "the focus never goes back on Down");
        last = f.0;
        assert!(
            page_of(&u).visible(page_of(&u).focus.expect("focus")),
            "after {presses}"
        );
        if f.0 == 29 {
            break;
        }
        down(&mut u);
    }
    assert_eq!(focus(&u), Some((29, 0)));
    down(&mut u);
    assert_eq!(page_of(&u).scroll, page_of(&u).max_scroll());
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(1, 30, 0)]);
    // And back up to the top.
    for _ in 0..200 {
        up(&mut u);
    }
    assert_eq!(focus(&u), Some((0, 0)));
    assert_eq!(page_of(&u).scroll, 0);
}

#[test]
fn a_hundred_rows_are_all_reachable_and_the_last_row_sends_100() {
    let rows: Vec<String> = (1..=100).map(|i| std::format!("row {i}")).collect();
    let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
    let mut u = ui();
    shown(&mut u, vec![list(&refs, true)]);
    for want in 0..100 {
        assert_eq!(focus(&u), Some((0, want)));
        assert!(page_of(&u).visible(page_of(&u).focus.expect("focus")));
        down(&mut u);
    }
    assert_eq!(focus(&u), Some((0, 99)));
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(1, 1, 100)]);
    assert_eq!(page_of(&u).scroll, page_of(&u).max_scroll());
    for _ in 0..99 {
        up(&mut u);
    }
    assert_eq!(focus(&u), Some((0, 0)));
    // One more press shows the 4 px above the first row.
    up(&mut u);
    assert_eq!(page_of(&u).scroll, 0);
    // As many rows as a page can have.
    let one = list(&refs, true);
    let mut u = ui();
    u.set_page(&page(1, false, vec![one.clone(), one]))
        .expect("a page");
    assert_eq!(page_of(&u).total, PAD * 2 + 200 * ROW_H + GAP);
}

#[test]
fn a_long_label_between_two_buttons_is_scrolled_through_not_jumped_over() {
    let long: Vec<V> = (0..8)
        .map(|i| label(&std::format!("paragraph {i} {}", "word ".repeat(30))))
        .collect();
    let mut items = vec![button("top", true)];
    items.extend(long);
    items.push(button("bottom", true));
    let mut u = ui();
    shown(&mut u, items);
    let mut seen_scrolls = Vec::new();
    for _ in 0..100 {
        down(&mut u);
        seen_scrolls.push(page_of(&u).scroll);
        if focus(&u) == Some((9, 0)) {
            break;
        }
    }
    assert_eq!(focus(&u), Some((9, 0)));
    // Every step moved the text by at most SCROLL_STEP, so every part of it was in view at some time.
    let mut prev = 0;
    for sc in seen_scrolls {
        assert!(sc - prev <= SCROLL_STEP, "{prev} -> {sc}");
        prev = sc;
    }
    assert!(page_of(&u).total > 3 * VIEW_H);
}

#[test]
fn a_page_with_only_labels_scrolls_with_up_and_down() {
    let items: Vec<V> = (0..10)
        .map(|i| label(&std::format!("line {i} {}", "w ".repeat(60))))
        .collect();
    let mut u = ui();
    shown(&mut u, items);
    assert_eq!(focus(&u), None);
    let max = page_of(&u).max_scroll();
    assert!(max > 0);
    let mut n = 0;
    while page_of(&u).scroll < max && n < 100 {
        down(&mut u);
        n += 1;
    }
    assert_eq!(page_of(&u).scroll, max);
    for _ in 0..100 {
        up(&mut u);
    }
    assert_eq!(page_of(&u).scroll, 0);
    // Enter and typing do nothing.
    press(&mut u, Key::Enter);
    typed(&mut u, "a");
    assert_eq!(events(&mut u), []);
}

#[test]
fn the_first_unit_is_the_focus_only_if_it_is_in_view() {
    let mut items: Vec<V> = (0..6)
        .map(|i| label(&std::format!("p{i} {}", "word ".repeat(38))))
        .collect();
    items.push(button("far", true));
    let mut u = ui();
    shown(&mut u, items);
    assert!(page_of(&u).span(Unit { item: 6, row: 0 }).expect("span").0 > VIEW_H);
    assert_eq!(focus(&u), None, "it is below the fold");
    // Typing does not reach anything, and Enter sends nothing.
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), []);
    for _ in 0..100 {
        down(&mut u);
        if focus(&u).is_some() {
            break;
        }
    }
    assert_eq!(focus(&u), Some((6, 0)));
    assert!(page_of(&u).visible(Unit { item: 6, row: 0 }));
}

#[test]
fn typing_brings_a_field_that_was_scrolled_away_back_into_view() {
    let mut items = vec![field("f", "", 20, false)];
    items.extend((0..10).map(|i| label(&std::format!("p{i} {}", "word ".repeat(30)))));
    let mut u = ui();
    shown(&mut u, items);
    for _ in 0..100 {
        down(&mut u);
    }
    assert!(page_of(&u).scroll > 0);
    assert!(!page_of(&u).visible(Unit { item: 0, row: 0 }));
    typed(&mut u, "a");
    assert_eq!(u.value(b"f"), Some("a"));
    assert!(page_of(&u).visible(Unit { item: 0, row: 0 }));
}

// ---- touch -------------------------------------------------------------------------------------

/// The middle of unit `(item, row)` on the screen at the current scroll.
fn centre(u: &AppUi, item: usize, row: usize) -> (u16, u16) {
    let p = page_of(u);
    let (y, h) = p.span(Unit { item, row }).expect("a unit");
    let sy = i32::from(CONTENT.y) + y - p.scroll + h / 2;
    (100, u16::try_from(sy).expect("on the screen"))
}

#[test]
fn a_tap_on_a_button_a_field_and_a_row_acts() {
    let mut u = ui();
    shown(
        &mut u,
        vec![
            button("a", true),
            field("f", "", 5, true),
            list(&["x", "y", "z"], true),
        ],
    );
    let (bx, by) = centre(&u, 0, 0);
    tap(&mut u, bx, by, 1_000);
    let (fx, fy) = centre(&u, 1, 0);
    tap(&mut u, fx, fy, 2_000);
    let (rx, ry) = centre(&u, 2, 1);
    tap(&mut u, rx, ry, 3_000);
    assert_eq!(events(&mut u), [ev(1, 1, 0), ev(1, 2, 0), ev(1, 3, 2)]);
    // The tap moved the focus.
    assert_eq!(focus(&u), Some((2, 1)));
}

#[test]
fn a_touch_that_starts_on_one_item_and_ends_on_another_does_nothing() {
    let mut u = ui();
    shown(
        &mut u,
        vec![
            button("a", true),
            button("b", true),
            list(&["x", "y"], true),
        ],
    );
    let (ax, ay) = centre(&u, 0, 0);
    let (bx, by) = centre(&u, 1, 0);
    touch(&mut u, ax, ay, Down, 1_000);
    touch(&mut u, bx, by, Move, 1_020);
    touch(&mut u, bx, by, Up, 1_040);
    assert_eq!(events(&mut u), []);
    // Within the slop but across the edge between two rows of a list.
    let (rx, ry) = centre(&u, 2, 0);
    let ry = ry + ROW_H as u16 / 2 - 1;
    touch(&mut u, rx, ry, Down, 2_000);
    touch(&mut u, rx, ry + 3, Up, 2_020);
    assert_eq!(events(&mut u), []);
    // Down in a gap or on a label, up on a button.
    let (cx, cy) = centre(&u, 0, 0);
    touch(&mut u, cx, cy - 20, Down, 3_000);
    touch(&mut u, cx, cy, Up, 3_020);
    assert_eq!(events(&mut u), []);
    // And a tap that stays on its item is a tap.
    touch(&mut u, ax, ay, Down, 4_000);
    touch(&mut u, ax + 3, ay + 3, Up, 4_020);
    assert_eq!(events(&mut u), [ev(1, 1, 0)]);
}

#[test]
fn a_drag_scrolls_and_is_no_tap() {
    let items: Vec<V> = (0..12)
        .map(|i| button(&std::format!("b{i}"), true))
        .collect();
    let mut u = ui();
    shown(&mut u, items);
    let (x0, y0) = centre(&u, 0, 0);
    touch(&mut u, x0, y0, Down, 1_000);
    touch(&mut u, x0, y0 - 20, Move, 1_050);
    touch(&mut u, x0, y0 - 60, Move, 1_100);
    assert_eq!(page_of(&u).scroll, 60);
    touch(&mut u, x0, y0 - 60, Up, 1_150);
    assert_eq!(events(&mut u), []);
    // Further than the page goes: it stops at the end, and the other way at the top.
    touch(&mut u, 100, 200, Down, 2_000);
    touch(&mut u, 100, 100, Move, 2_050);
    touch(&mut u, 100, 40, Move, 2_100);
    assert_eq!(page_of(&u).scroll, 220);
    touch(&mut u, 100, 40, Up, 2_150);
    for k in 0..30 {
        touch(&mut u, 100, 50, Down, 3_000 + k * 400);
        touch(&mut u, 100, 200, Move, 3_050 + k * 400);
        touch(&mut u, 100, 200, Up, 3_100 + k * 400);
    }
    assert_eq!(page_of(&u).scroll, 0);
    assert_eq!(events(&mut u), []);
}

#[test]
fn a_slow_touch_a_touch_in_the_bar_and_one_with_no_start_do_nothing() {
    let mut u = ui();
    shown(&mut u, vec![button("a", true)]);
    let (x, y) = centre(&u, 0, 0);
    touch(&mut u, x, y, Down, 1_000);
    touch(&mut u, x, y, Up, 1_000 + TAP_MAX_MS + 1);
    assert_eq!(events(&mut u), []);
    // An Up with no Down.
    touch(&mut u, x, y, Up, 5_000);
    assert_eq!(events(&mut u), []);
    // The bar, the hint line and the scrollbar column.
    for (tx, ty) in [
        (100, 30),
        (100, 21),
        (100, 230),
        (100, 224),
        (318, y),
        (100, 43),
    ] {
        tap(&mut u, tx, ty, 6_000);
    }
    assert_eq!(events(&mut u), []);
    // The edge of the body counts.
    tap(&mut u, x, y, 7_000);
    assert_eq!(events(&mut u), [ev(1, 1, 0)]);
}

#[test]
fn a_touch_that_began_on_a_page_that_is_gone_does_nothing() {
    let mut u = ui();
    shown(&mut u, vec![button("a", true)]);
    let (x, y) = centre(&u, 0, 0);
    touch(&mut u, x, y, Down, 1_000);
    u.set_page(&page(2, false, vec![button("new", true)]))
        .expect("a page");
    touch(&mut u, x, y, Up, 1_050);
    assert_eq!(events(&mut u), [], "the new button was not pressed down on");
    // The same for a dialog that came in between, and for one that went.
    touch(&mut u, x, y, Down, 2_000);
    u.set_dialog(&dialog(3, "t", &["Ok"]), 0).expect("a dialog");
    touch(&mut u, x, y, Up, 2_050);
    assert_eq!(events(&mut u), []);
    assert!(u.has_dialog());
    let b = u.dialog.as_ref().expect("d").button_rect(0);
    touch(&mut u, b.x + 4, b.y + 4, Down, 5_000);
    u.clear();
    touch(&mut u, b.x + 4, b.y + 4, Up, 5_050);
    assert_eq!(events(&mut u), []);
    // A key during a touch ends the touch.
    shown(&mut u, vec![button("a", true)]);
    touch(&mut u, x, y, Down, 8_000);
    down(&mut u);
    touch(&mut u, x, y, Up, 8_050);
    assert_eq!(events(&mut u), []);
}

#[test]
fn a_dialog_is_picked_by_a_tap_on_its_button_only() {
    let mut u = ui();
    u.set_dialog(&dialog(4, "Sure?", &["Yes", "No", "Maybe"]), 0)
        .expect("a dialog");
    let panel = u.dialog.as_ref().expect("d").panel();
    // Outside the panel and on its text: nothing.
    tap(&mut u, 2, 2, 2_000);
    tap(&mut u, panel.x + 20, panel.y + 30, 2_000);
    assert_eq!(events(&mut u), []);
    // Down on one button, up on another.
    let (a, b) = {
        let d = u.dialog.as_ref().expect("d");
        (d.button_rect(0), d.button_rect(1))
    };
    touch(&mut u, a.x + 3, a.y + 3, Down, 3_000);
    touch(&mut u, b.x + 3, b.y + 3, Up, 3_030);
    assert_eq!(events(&mut u), []);
    assert!(u.has_dialog());
    tap(&mut u, b.x + 3, b.y + 3, 4_000);
    assert_eq!(events(&mut u), [ev(4, ITEM_DIALOG, 2)]);
    assert!(!u.has_dialog());
}

// ---- stale events and the queue ---------------------------------------------------------------

#[test]
fn events_wait_in_order_and_at_most_eight() {
    let mut u = ui();
    shown(&mut u, vec![list(&["a", "b", "c"], true)]);
    press(&mut u, Key::Enter);
    down(&mut u);
    press(&mut u, Key::Enter);
    down(&mut u);
    press(&mut u, Key::Enter);
    assert_eq!(events(&mut u), [ev(1, 1, 1), ev(1, 1, 2), ev(1, 1, 3)]);
    for _ in 0..50 {
        press(&mut u, Key::Enter);
    }
    assert_eq!(events(&mut u).len(), EVENTS_MAX);
    assert_eq!(u.take_event(), None);
}

// ---- painting ---------------------------------------------------------------------------------

#[test]
fn the_bar_and_hint_line_are_the_firmware_s_whatever_the_page_says() {
    let evil = [
        page(1, false, vec![label(&"W".repeat(200)); 30]),
        page(
            2,
            false,
            (0..30).map(|i| label(&"\n".repeat(i + 1))).collect(),
        ),
        page(3, true, vec![list(&["\u{202e}evil", "\u{200b}"], true); 5]),
        page(
            4,
            false,
            vec![
                button(&"M".repeat(40), true),
                field("f", &"W".repeat(64), 64, true),
            ],
        ),
    ];
    // The same bar for the same name, and the same hint line, whatever is on the page.
    let reference = {
        let mut u = ui();
        shown(&mut u, vec![button("x", true)]);
        render(&u)
    };
    let typing_reference = {
        let mut u = ui();
        shown(&mut u, vec![field("x", "", 5, true)]);
        render(&u)
    };
    for req in evil {
        let mut u = ui();
        u.set_page(&req).expect("a page");
        for step in 0..60 {
            let buf = render_on(&u, 0xA5);
            assert_eq!(
                rows(&buf, 0, STATUS.h as usize),
                vec![0xA5; 640 * 20],
                "status bar, step {step}"
            );
            assert_eq!(
                rows(&buf, HEADER.y as usize, 44),
                rows(&reference, HEADER.y as usize, 44),
                "bar, step {step}"
            );
            let want = if u.page.as_ref().is_some_and(Page::field_has_focus) {
                &typing_reference
            } else {
                &reference
            };
            assert_eq!(
                rows(&buf, HINT.y as usize, 240),
                rows(want, HINT.y as usize, 240),
                "hint, step {step}"
            );
            down(&mut u);
        }
    }
}

#[test]
fn a_dialog_over_a_page_leaves_the_bar_and_the_hint_line_alone_too() {
    let mut u = ui();
    shown(&mut u, vec![label("x"), button("b", true)]);
    let reference = render(&u);
    for texts in [
        dialog(2, &"W".repeat(200), &["Wwwwwwwwwwwwwwww"; 3]),
        dialog(3, &"\n".repeat(150), &["a", "b", "c"]),
        dialog(4, "", &["a"]),
    ] {
        u.set_dialog(&texts, 0).expect("a dialog");
        let buf = render_on(&u, 0xA5);
        assert_eq!(rows(&buf, 0, 20), vec![0xA5; 640 * 20]);
        assert_eq!(rows(&buf, 20, 44), rows(&reference, 20, 44));
        assert_eq!(rows(&buf, 224, 240), rows(&reference, 224, 240));
    }
}

#[test]
fn no_cell_leaves_the_screen_and_the_page_stays_in_the_body() {
    let mut u = ui();
    let items: Vec<V> = (0..30)
        .map(|i| match i % 3 {
            0 => button(&"b".repeat(40), true),
            1 => list(&["row"; 20], true),
            _ => label(&"word ".repeat(38)),
        })
        .collect();
    u.set_page(&page(1, false, items)).expect("a page");
    for step in 0..400 {
        let cs = cells(&u);
        assert!(cs.len() <= 40, "{} cells at step {step}", cs.len());
        for c in &cs {
            let r = c.rect;
            assert!(r.right() <= 320 && r.bottom() <= 240, "{r:?}");
            let is_bar = r == HEADER;
            let is_hint = r == HINT;
            let in_body = r.y >= CONTENT.y && r.bottom() <= CONTENT.bottom();
            assert!(is_bar || is_hint || in_body, "{r:?} at step {step}");
        }
        down(&mut u);
    }
}

#[test]
fn a_dialog_is_inside_the_body_and_never_hides_its_buttons() {
    let names = [
        &["a"][..],
        &["a", "b"],
        &["Yes", "No", "Cancel"],
        &["Wwwwwwwwwwwwwwww"],
        &["Wwwwwwwwwwwwwwww", "Wwwwwwwwwwwwwwww"],
        &["Wwwwwwwwwwwwwwww", "Wwwwwwwwwwwwwwww", "Wwwwwwwwwwwwwwww"],
    ];
    for text in [
        "",
        "short",
        &"W".repeat(200),
        &"\n".repeat(200),
        &"ab cd ".repeat(33),
    ] {
        for b in names {
            let mut u = ui();
            u.set_dialog(&dialog(1, text, b), 0).expect("a dialog");
            let d = u.dialog.as_ref().expect("d");
            let p = d.panel();
            assert!(
                p.y >= CONTENT.y && p.bottom() <= CONTENT.bottom(),
                "{p:?} for {text:.5} {b:?}"
            );
            assert!(p.x > 0 && p.right() < 320);
            for i in 0..b.len() {
                let r = d.button_rect(i);
                assert!(r.y > p.y && r.bottom() < p.bottom() && r.x > p.x && r.right() < p.right());
                assert!(r.h >= 28, "a touch target");
                for j in 0..i {
                    assert!(d.button_rect(j).intersect(&r).is_none(), "buttons overlap");
                }
            }
            // The text is above the buttons.
            let text_bottom = i32::from(p.y) + DLG_TOP + DLG_TITLE_H + d.lines * body_lh();
            assert!(text_bottom <= i32::from(d.button_rect(0).y));
            let buf = render_on(&u, 0xA5);
            assert_eq!(
                rows(&buf, 0, 44),
                rows(
                    &render_on(
                        &{
                            let mut v = ui();
                            v.set_dialog(&dialog(1, "x", &["a"]), 0).expect("a dialog");
                            v
                        },
                        0xA5
                    ),
                    0,
                    44
                ),
                "the bar is the same"
            );
        }
    }
}

#[test]
fn a_dialog_over_a_picture_paints_its_panel_only() {
    let mut u = AppUi::new("Game", true);
    assert!(cells(&u).is_empty());
    u.set_dialog(&dialog(1, "Quit the game?", &["Yes", "No"]), 0)
        .expect("a dialog");
    let cs = cells(&u);
    assert_eq!(cs.len(), 1);
    let panel = cs[0].rect;
    let buf = render_on(&u, 0x5A);
    for y in 0..240usize {
        for x in 0..320usize {
            let inside = panel.contains(x as i32, y as i32);
            let px = &buf[(y * 320 + x) * 2..][..2];
            if !inside {
                assert_eq!(px, [0x5A, 0x5A], "({x}, {y}) is outside the panel");
            }
        }
    }
    // A page of a fullscreen app has the bar.
    let mut v = AppUi::new("Game", true);
    shown(&mut v, vec![button("b", true)]);
    assert!(cells(&v).iter().any(|c| c.rect == HEADER));
    // A dialog of an app without the screen has bar, body, panel and hint.
    let mut w = ui();
    w.set_dialog(&dialog(1, "t", &["Ok"]), 0).expect("a dialog");
    let rs: Vec<Rect> = cells(&w).iter().map(|c| c.rect).collect();
    assert!(rs.contains(&HEADER) && rs.contains(&HINT) && rs.contains(&CONTENT) && rs.len() == 4);
}

#[test]
fn nothing_on_the_screen_when_there_is_nothing() {
    let u = ui();
    assert!(cells(&u).is_empty());
    assert_eq!(render_on(&u, 7), vec![7; 320 * 240 * 2]);
}

#[test]
fn the_hint_line_warns_while_a_field_has_the_focus() {
    let mut u = ui();
    shown(&mut u, vec![field("f", "", 5, false), button("b", true)]);
    let typing = render(&u);
    down(&mut u);
    let plain = render(&u);
    assert_ne!(rows(&typing, 224, 240), rows(&plain, 224, 240));
    up(&mut u);
    assert_eq!(rows(&typing, 224, 240), rows(&render(&u), 224, 240));
    // Under a dialog the field has no focus to show.
    u.set_dialog(&dialog(2, "t", &["Ok"]), 0).expect("a dialog");
    assert_eq!(rows(&plain, 224, 240), rows(&render(&u), 224, 240));
}

#[test]
fn what_is_painted_changes_only_when_the_state_does() {
    let mut u = ui();
    shown(&mut u, vec![field("f", "", 9, false), button("b", true)]);
    assert!(u.take_redraw());
    assert!(!u.take_redraw());
    let a = cells(&u);
    assert_eq!(a, cells(&u));
    typed(&mut u, "a");
    assert!(u.take_redraw());
    let b = cells(&u);
    assert_ne!(a, b);
    // Only the field's cell and the hint-free rest are the same.
    let mut dirty = crate::dirty::DirtyList::new();
    crate::paint::diff(&a, &b, &mut dirty);
    assert!(!dirty.is_empty());
    // A press that changes nothing needs no redraw.
    press(&mut u, Key::Other(3));
    up(&mut u);
    u.input(InputEvent::Ball { dx: 1, dy: 0 }, 0);
    assert!(!u.take_redraw());
    down(&mut u);
    assert!(u.take_redraw());
    down(&mut u);
    assert!(!u.take_redraw(), "no row below");
    // Enter with no handler: nothing to paint either.
    press(&mut u, Key::Enter);
    u.set_dialog(&dialog(1, "t", &["Ok"]), 0).expect("a dialog");
    assert!(u.take_redraw());
    u.input(InputEvent::Ball { dx: 0, dy: 1 }, 5_000);
    assert!(!u.take_redraw(), "one button, nowhere to go");
}

#[test]
fn strips_render_what_the_whole_screen_does() {
    let mut u = ui();
    shown(
        &mut u,
        vec![
            label("A title that is long enough to wrap onto a second line of the page, maybe."),
            field("f", "typed text", 20, false),
            list(&["one", "two", "three", "four"], true),
            button("A button", true),
        ],
    );
    down(&mut u);
    down(&mut u);
    let whole = render(&u);
    let mut out = vec![0u8; 320 * 240 * 2];
    for strip in crate::dirty::StripPlan::new(&crate::dirty::DirtyList::full(), crate::STRIP_PIXELS)
    {
        let mut buf = vec![0u8; strip.area() as usize * 2];
        let mut c = Canvas::new(strip, &mut buf);
        u.paint(&mut Paint::Draw(&mut c));
        for row in 0..strip.h as usize {
            let src = row * strip.w as usize * 2;
            let dst = ((strip.y as usize + row) * 320 + strip.x as usize) * 2;
            out[dst..dst + strip.w as usize * 2]
                .copy_from_slice(&buf[src..src + strip.w as usize * 2]);
        }
    }
    assert!(whole == out, "strips and whole differ");
}

#[test]
fn worst_requests_lay_out_and_paint_at_once() {
    // Thirty labels of the longest text, in the widest letters, with no space to break at, and of
    // nothing but breaks; a hundred rows of the longest text.
    let wide = "W".repeat(200);
    let breaks = "\n".repeat(200);
    let mixed = "W ".repeat(100);
    let mut items = Vec::new();
    for i in 0..30 {
        items.push(match i % 3 {
            0 => label(&wide),
            1 => label(&breaks),
            _ => label(&mixed),
        });
    }
    let mut u = ui();
    u.set_page(&page(1, false, items)).expect("a page");
    let p = page_of(&u);
    assert!(p.total > 30 * 100, "{}", p.total);
    for _ in 0..50 {
        down(&mut u);
        let _ = render(&u);
    }
    let rows: Vec<String> = (0..100).map(|_| "M".repeat(40)).collect();
    let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
    shown(
        &mut u,
        vec![list(&refs, true), field("f", &"W".repeat(64), 64, true)],
    );
    for _ in 0..120 {
        down(&mut u);
        let _ = render(&u);
    }
    typed(&mut u, "x");
}

// ---- random ------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const KEYS: [&str; 14] = [
    "kind", "id", "text", "style", "max", "items", "on_enter", "on_click", "on_pick", "x", "kind",
    "text", "items", "id",
];
const KINDS: [&str; 5] = ["label", "field", "button", "list", "gauge"];

fn random_string(r: &mut Rng) -> V {
    // Mostly within the limits, now and then at or beyond one.
    let n = if r.below(15) == 0 {
        [41, 65, 201][r.below(3)]
    } else {
        [1, 1, 3, 8, 12, 16, 30, 40][r.below(8)]
    };
    let pool: &[&str] = &[
        "a",
        "W",
        " ",
        "\n",
        "\u{202e}",
        "\u{20ac}",
        "\u{200b}",
        "\u{1F600}",
        "m",
    ];
    let mut b = Vec::new();
    for _ in 0..n {
        if r.below(40) == 0 {
            b.push(r.next() as u8);
        } else {
            b.extend(pool[r.below(pool.len())].as_bytes());
        }
    }
    V::Str(b)
}

fn random_value(r: &mut Rng, depth: usize) -> V {
    match r.below(if depth >= 3 { 6 } else { 8 }) {
        0 => V::Nil,
        1 => V::Bool(r.below(2) == 0),
        2 => V::Int([0, 1, 5, 64, 65, -1, i64::MAX, i64::MIN, 255, 256][r.below(10)]),
        3..=5 => random_string(r),
        6 => V::Arr(
            (0..r.below(4))
                .map(|_| random_value(r, depth + 1))
                .collect(),
        ),
        _ => V::Map(
            (0..r.below(4))
                .map(|_| (KEYS[r.below(KEYS.len())], random_value(r, depth + 1)))
                .collect(),
        ),
    }
}

fn random_item(r: &mut Rng) -> V {
    let mut m = vec![(
        "kind",
        s(KINDS[r.below(5).min(if r.below(12) == 0 { 4 } else { 3 })]),
    )];
    for _ in 0..r.below(6) {
        let k = KEYS[r.below(KEYS.len())];
        let v = match k {
            "id" => s(&std::format!("id{}", r.below(40))),
            "max" => V::Int([9, 40, 64, 64, 12, 0, 65][r.below(7)]),
            "on_enter" | "on_click" | "on_pick" => V::Bool(r.below(3) != 0),
            "items" => V::Arr(
                (0..[0, 1, 5, 20, 100, 101][r.below(6)])
                    .map(|_| random_string(r))
                    .collect(),
            ),
            "style" => s(["normal", "small", "bold", "small", "bold", "x"][r.below(6)]),
            _ => random_string(r),
        };
        if !m.iter().any(|(mk, _)| *mk == k) {
            m.push((k, v));
        }
    }
    V::Map(m)
}

fn random_request(r: &mut Rng) -> Vec<u8> {
    match r.below(6) {
        0 => {
            let n = r.below(200);
            (0..n).map(|_| r.next() as u8).collect()
        }
        1 => bytes(&random_value(r, 0)),
        2 => bytes(&V::Arr(vec![
            V::Int(1 + r.below(255) as i64),
            V::Bool(true),
            random_value(r, 1),
        ])),
        3 => {
            let items = (0..r.below(12)).map(|_| random_item(r)).collect();
            page(1 + r.below(255) as i64, r.below(2) == 0, items)
        }
        4 => {
            let items = (0..r.below(8)).map(|_| random_item(r)).collect();
            let mut b = page(1 + r.below(255) as i64, r.below(2) == 0, items);
            // Damage it.
            for _ in 0..1 + r.below(3) {
                if !b.is_empty() {
                    let i = r.below(b.len());
                    b[i] = r.next() as u8;
                }
            }
            b
        }
        _ => {
            let buttons = (0..1 + r.below(3)).map(|_| random_string(r)).collect();
            bytes(&V::Arr(vec![
                V::Int(r.below(300) as i64),
                random_string(r),
                V::Arr(buttons),
            ]))
        }
    }
}

/// What must hold of any state.
fn check(u: &AppUi) {
    if let Some(p) = &u.page {
        assert!(p.items.len() <= PAGE_ITEMS_MAX);
        assert!(p.number != 0);
        assert!(
            (0..=p.max_scroll()).contains(&p.scroll),
            "{} of {}",
            p.scroll,
            p.max_scroll()
        );
        let mut y = PAD;
        for it in &p.items {
            assert_eq!(it.top, y);
            assert_eq!(it.h, it.body.height());
            y += it.h + GAP;
            if let Some(id) = &it.id {
                assert!((1..=ID_MAX).contains(&id.len()));
                assert_eq!(
                    p.items.iter().filter(|o| o.id.as_ref() == Some(id)).count(),
                    1
                );
            }
            match &it.body {
                Body::Label { text, .. } => assert!(text.chars().count() <= LABEL_MAX),
                Body::Field { text, max, .. } => {
                    assert!((1..=FIELD_MAX).contains(max) && text.chars().count() <= *max);
                }
                Body::Button { text, .. } => assert!(text.chars().count() <= BUTTON_TEXT_MAX),
                Body::List { rows, .. } => {
                    assert!(rows.len() <= LIST_ROWS_MAX);
                    assert!(rows.iter().all(|r| r.chars().count() <= ROW_TEXT_MAX));
                }
            }
        }
        assert_eq!(p.total, y - GAP + PAD);
        if let Some(f) = p.focus {
            assert!(p.span(f).is_some(), "{f:?}");
            let it = &p.items[f.item];
            assert!(f.row < it.body.units());
        }
    }
    if let Some(d) = &u.dialog {
        assert!((1..=DIALOG_BUTTONS_MAX).contains(&d.buttons.len()));
        assert!(d.sel < d.buttons.len());
        assert!(d.text.chars().count() <= DIALOG_TEXT_MAX);
        let p = d.panel();
        assert!(p.y >= CONTENT.y && p.bottom() <= CONTENT.bottom());
    }
    assert!(u.events.len() <= EVENTS_MAX);
}

#[test]
fn random_requests_never_panic_and_leave_a_sound_state() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut u = ui();
    let (mut pages, mut dialogs) = (0, 0);
    for round in 0..6000 {
        let req = random_request(&mut r);
        let now = (round * 37) as u32;
        let ok = if r.below(4) == 0 {
            u.set_dialog(&req, now).is_ok().then(|| dialogs += 1)
        } else {
            u.set_page(&req).is_ok().then(|| pages += 1)
        };
        let _ = ok;
        check(&u);
        for _ in 0..r.below(12) {
            let ev = match r.below(9) {
                0 => InputEvent::Key(Key::Enter),
                1 => InputEvent::Key(Key::Backspace),
                2 => InputEvent::Key(Key::Char(r.next() as u8)),
                3 => InputEvent::Key(Key::Other(r.next() as u8)),
                4 => InputEvent::Ball {
                    dx: r.next() as i8,
                    dy: r.next() as i8,
                },
                5 => InputEvent::Click,
                _ => InputEvent::Touch {
                    x: r.below(330) as u16,
                    y: r.below(250) as u16,
                    phase: [Down, Move, Up][r.below(3)],
                },
            };
            u.input(ev, now.wrapping_add(r.below(2000) as u32));
            check(&u);
        }
        if round % 10 == 0 {
            let _ = render(&u);
        } else {
            let _ = cells(&u);
        }
        while u.take_event().is_some() {}
        if r.below(500) == 0 {
            u.clear();
        }
    }
    assert!(
        pages > 300 && dialogs > 30,
        "{pages} pages and {dialogs} dialogs decoded"
    );
}

#[test]
fn random_bytes_and_every_prefix_of_good_requests_never_panic() {
    let mut r = Rng(12345);
    for _ in 0..20_000 {
        let n = r.below(120);
        let b: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
        let _ = ui().set_page(&b);
        let _ = ui().set_dialog(&b, 0);
    }
    let good = [
        page(
            3,
            true,
            vec![
                label("hello"),
                field("g", "t", 9, true),
                list(&["a", "b"], true),
                button("ok", true),
            ],
        ),
        dialog(4, "Sure?", &["Yes", "No"]),
    ];
    for g in &good {
        for n in 0..=g.len() {
            let _ = ui().set_page(&g[..n]);
            let _ = ui().set_dialog(&g[..n], 0);
        }
        // Every single byte changed to every value.
        for i in 0..g.len() {
            for v in [0u8, 1, 2, 3, 4, 5, 6, 7, 0x7F, 0x80, 0xFF] {
                let mut m = g.clone();
                m[i] = v;
                let mut u = ui();
                let _ = u.set_page(&m);
                let _ = u.set_dialog(&m, 0);
                check(&u);
                let _ = cells(&u);
            }
        }
    }
}

// ---- captures ----------------------------------------------------------------------------------

fn save(dir: &str, name: &str, u: &AppUi, back: u8) {
    let px = render_on(u, back);
    std::fs::create_dir_all(dir).expect("the folder");
    std::fs::write(std::format!("{dir}/{name}.png"), crate::sim::to_png(&px, 1)).expect("a file");
    std::fs::write(
        std::format!("{dir}/{name}@3x.png"),
        crate::sim::to_png(&px, 3),
    )
    .expect("a file");
}

/// A status bar like the firmware's, so that a capture shows the whole screen. Not part of the tests'
/// checks: the widgets never draw there.
fn captured(u: &AppUi, dir: &str, name: &str) {
    save(dir, name, u, 0);
}

#[test]
fn captures() {
    let Ok(dir) = std::env::var("EM_APPUI_CAPTURES") else {
        return;
    };
    let dir = dir.as_str();
    let rows: Vec<String> = (1..=100)
        .map(|i| std::format!("Entry number {i}"))
        .collect();
    let refs: Vec<&str> = rows.iter().map(String::as_str).collect();

    let mut u = AppUi::new("Notes", false);
    shown(
        &mut u,
        vec![
            styled("New note", "bold"),
            label("Type a title, then pick a folder. The note is kept on the card."),
            field("title", "Shopping", 40, true),
            styled("Folders", "small"),
            list(&["Home", "Work", "Ideas"], true),
            button("Save", true),
        ],
    );
    captured(&u, dir, "page-focus-field");
    down(&mut u);
    captured(&u, dir, "page-focus-row");
    for _ in 0..3 {
        down(&mut u);
    }
    captured(&u, dir, "page-scrolled-end");

    let mut u = AppUi::new("Notes", false);
    shown(&mut u, vec![with_id(list(&refs, true), "all")]);
    for _ in 0..8 {
        down(&mut u);
    }
    captured(&u, dir, "list-100-rows");
    for _ in 0..91 {
        down(&mut u);
    }
    captured(&u, dir, "list-100-rows-end");

    let mut u = AppUi::new("A very long name of an app that goes on", false);
    shown(
        &mut u,
        vec![
            label(&"Wide words wrap on the page and the longest are cut. ".repeat(3)),
            label(&"W".repeat(60)),
            styled("small print: a line of small text", "small"),
            field(
                "f",
                "typed a long line into a field and keep typing on",
                64,
                false,
            ),
            button("Wide button text that is cut at the end ", true),
        ],
    );
    typed(&mut u, "x");
    captured(&u, dir, "page-long-name-and-text");

    let mut u = AppUi::new("Notes", false);
    shown(
        &mut u,
        vec![label("Delete this note?"), button("Open", true)],
    );
    u.set_dialog(
        &dialog(
            2,
            "Delete the note \"Shopping\"? It cannot be undone.",
            &["Delete", "Keep"],
        ),
        0,
    )
    .expect("a dialog");
    captured(&u, dir, "dialog-two-buttons");
    u.input(InputEvent::Ball { dx: 1, dy: 0 }, 5_000);
    captured(&u, dir, "dialog-second-focused");

    let mut u = AppUi::new("Notes", false);
    shown(&mut u, vec![label("Pick one"), button("Open", true)]);
    u.set_dialog(
        &dialog(
            2,
            "Which of these should the app use for the new file?",
            &["Wwwwwwwwwwwwwwww", "Second choice", "Third"],
        ),
        0,
    )
    .expect("a dialog");
    captured(&u, dir, "dialog-three-stacked");
    u.set_dialog(
        &dialog(
            3,
            &"A long text that goes on and on. ".repeat(6),
            &["Yes", "No", "Maybe"],
        ),
        0,
    )
    .expect("a dialog");
    captured(&u, dir, "dialog-long-text-cut");
    u.set_dialog(&dialog(4, "", &["Ok"]), 0).expect("a dialog");
    captured(&u, dir, "dialog-no-text");
    u.set_dialog(
        &dialog(
            5,
            &"Wide letters take room and the text is cut. ".repeat(4),
            &["Wwwwwwwwwwwwwwww", "Second choice", "Third"],
        ),
        0,
    )
    .expect("a dialog");
    captured(&u, dir, "dialog-stacked-text-cut");

    let mut u = AppUi::new("Snake \"v2\"\u{202e}", false);
    u.set_dialog(
        &dialog(
            5,
            "Game over. \u{202e}Play again?\u{200b}",
            &["Again", "Quit"],
        ),
        0,
    )
    .expect("a dialog");
    captured(&u, dir, "dialog-plain-and-no-page");

    let mut u = AppUi::new("Rogue", true);
    u.set_dialog(&dialog(6, "Quit the game?", &["Yes", "No"]), 0)
        .expect("a dialog");
    // Over a picture of the app's own, here a grid.
    let mut buf = vec![0u8; 320 * 240 * 2];
    for (i, px) in buf.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let (x, y) = (i % 320, i / 320);
        let v = if (x / 16 + y / 16) % 2 == 0 {
            [0x20, 0x84]
        } else {
            [0x08, 0x42]
        };
        px.copy_from_slice(&v);
    }
    let mut c = Canvas::new(Rect::SCREEN, &mut buf);
    u.paint(&mut Paint::Draw(&mut c));
    std::fs::write(
        std::format!("{dir}/dialog-over-picture.png"),
        crate::sim::to_png(&buf, 1),
    )
    .expect("a file");
    std::fs::write(
        std::format!("{dir}/dialog-over-picture@3x.png"),
        crate::sim::to_png(&buf, 3),
    )
    .expect("a file");

    let mut u = AppUi::new("Notes", false);
    shown(&mut u, vec![label("Nothing else on this page.")]);
    captured(&u, dir, "page-only-a-label");
    let mut u = AppUi::new("Notes", false);
    shown(&mut u, vec![]);
    captured(&u, dir, "page-empty");
}

#[test]
fn typed_text_stays_in_a_field_the_new_page_gives_no_text() {
    let bare = |id: &str, max: i64| {
        V::Map(vec![
            ("kind", s("field")),
            ("id", s(id)),
            ("max", V::Int(max)),
        ])
    };
    let mut u = ui();
    shown(
        &mut u,
        vec![
            field("a", "init", 20, false),
            field("b", "", 20, false),
            field("c", "", 20, false),
        ],
    );
    typed(&mut u, "XY");
    down(&mut u);
    typed(&mut u, "hello");
    assert_eq!(
        (u.value(b"a"), u.value(b"b")),
        (Some("initXY"), Some("hello"))
    );
    // No text: kept. Text given (also empty): replaces. Smaller max: cut. New id: empty.
    u.set_page(&page(
        2,
        false,
        vec![
            bare("a", 4),
            field("b", "", 20, false),
            bare("c", 20),
            bare("d", 9),
        ],
    ))
    .expect("a page");
    assert_eq!(u.value(b"a"), Some("init"));
    assert_eq!(u.value(b"b"), Some(""));
    assert_eq!(u.value(b"c"), Some(""));
    assert_eq!(u.value(b"d"), Some(""));
    // Typing goes on at the end; the focus stayed on b.
    assert_eq!(focus(&u), Some((1, 0)));
    typed(&mut u, "z");
    assert_eq!(u.value(b"b"), Some("z"));
    // Kept again on the next page, and a nil text counts as none.
    let nil = V::Map(vec![("kind", s("field")), ("id", s("b")), ("text", V::Nil)]);
    u.set_page(&page(3, false, vec![nil])).expect("a page");
    assert_eq!(u.value(b"b"), Some("z"));
    typed(&mut u, "y");
    assert_eq!(u.value(b"b"), Some("zy"));
    // An id that is a label's or has no field before it carries nothing.
    u.set_page(&page(
        4,
        false,
        vec![with_id(label("x"), "b"), bare("e", 5)],
    ))
    .expect("a page");
    assert_eq!(u.value(b"e"), Some(""));
    // A refused page keeps the typing too.
    assert!(u.set_page(&[0]).is_err());
}
