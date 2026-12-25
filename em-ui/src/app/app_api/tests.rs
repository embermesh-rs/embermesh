//! Tests of the dispatcher: every operation at and beyond its limits, random bytes, permissions, late
//! answers, and the saving.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use em_appkit::kv::{ENTRIES_MAX, KEY_MAX, SAVE_LATEST_MS, SAVE_QUIET_MS, VALUE_MAX};
use em_appkit::value::REPLY_MAX;

use super::*;
use crate::input::{InputEvent, Key};
use crate::model::Battery;
use crate::sim::FakeNode;

mod mesh;

const T: u64 = 100_000;
const CARD: [u8; 16] = [7; 16];

const ALL: Perms = Perms::ALL;

/// The operations of `api=2` that are not built yet: they answer `Unsupported` to an app that may
/// ask for them.
const NOT_BUILT: [u16; 3] = [call::LOCATION_GET, call::SOUND_PLAY, call::SOUND_STOP];

const OPS: [u16; 18] = [
    call::UI_PAGE,
    call::UI_DIALOG,
    call::UI_VALUE,
    call::STORE_GET,
    call::STORE_SET,
    call::STORE_KEYS,
    call::STORE_SAVED,
    call::ASSETS_READ,
    call::NODE_INFO,
    call::CONTACTS_LIST,
    call::CHANNELS_LIST,
    call::MESSAGES_LIST,
    call::MESSAGES_SINCE,
    call::MESSAGES_ON,
    call::SEND_ASK,
    call::LOCATION_GET,
    call::SOUND_PLAY,
    call::SOUND_STOP,
];

/// An app, its pages and the node.
struct Bench {
    api: AppApi,
    ui: AppUi,
    node: FakeNode,
    reply: Vec<u8>,
    now: u64,
}

impl Bench {
    fn with(perms: Perms, data: DataState) -> Self {
        Self {
            api: AppApi::new(AppId::new(b"TEST").expect("an id"), perms, data, CARD),
            ui: AppUi::new("Test", false),
            node: FakeNode::sample(),
            reply: vec![0xEE; REPLY_MAX],
            now: T,
        }
    }

    fn new() -> Self {
        Self::with(Perms::NONE, DataState::loaded(None))
    }

    fn raw(&mut self, op: u16, request: &[u8]) -> Served {
        self.api.serve(
            op,
            request,
            &mut self.reply,
            &self.node,
            &mut self.ui,
            self.now,
        )
    }

    /// A call that is answered at once, but for the waiting that the app does not notice. The status,
    /// and the bytes of the reply.
    fn call(&mut self, op: u16, values: &[Value<'_>]) -> (Status, Vec<u8>) {
        let request = array(values);
        loop {
            match self.raw(op, &request) {
                Served::Done(a) => return (a.status, self.reply[..a.len].to_vec()),
                Served::Again { at_ms } => {
                    assert!(at_ms > self.now && at_ms - self.now <= SET_WAIT_MAX_MS);
                    self.now = at_ms;
                }
                other => panic!("not answered: {other:?}"),
            }
        }
    }

    fn read(&mut self, values: &[Value<'_>]) -> AssetRead {
        loop {
            match self.raw(call::ASSETS_READ, &array(values)) {
                Served::Read(r) => return r,
                Served::Again { at_ms } => {
                    assert!(at_ms > self.now && at_ms - self.now <= ASSET_WAIT_MAX_MS);
                    self.now = at_ms;
                }
                other => panic!("no read: {other:?}"),
            }
        }
    }

    fn set(&mut self, key: &[u8], value: &[u8]) -> Status {
        self.call(call::STORE_SET, &[Value::Str(key), Value::Str(value)])
            .0
    }

    fn get(&mut self, key: &[u8]) -> (Status, Vec<u8>) {
        self.call(call::STORE_GET, &[Value::Str(key)])
    }

    fn saved(&mut self) -> bool {
        let (status, reply) = self.call(call::STORE_SAVED, &[]);
        assert_eq!(status, Status::Ok);
        reply == enc(&[Value::Bool(true)])
    }
}

/// The values one after the other.
fn enc(values: &[Value<'_>]) -> Vec<u8> {
    let mut buf = vec![0; 70_000];
    let mut w = Writer::new(&mut buf);
    for v in values {
        w.value(*v).expect("room");
    }
    w.written().to_vec()
}

fn array(values: &[Value<'_>]) -> Vec<u8> {
    [enc(&[Value::Array(values.len() as u16)]), enc(values)].concat()
}

fn ok(v: Value<'_>) -> (Status, Vec<u8>) {
    (Status::Ok, enc(&[v]))
}

fn no(s: Status) -> (Status, Vec<u8>) {
    (s, Vec::new())
}

const S: fn(&[u8]) -> Value<'_> = |s| Value::Str(s);

// ---- permissions ------------------------------------------------------------------------------

#[test]
fn what_the_owner_did_not_allow_is_refused_before_anything_is_read() {
    for op in OPS {
        let needs = call::permission(op).expect("an operation");
        let mut b = Bench::with(Perms::NONE, DataState::loaded(None));
        // Bytes that are no request: the refusal does not depend on them.
        let refused = b.raw(op, &[0xFF; 9]) == Served::Done(Answer::without_reply(Status::Denied));
        assert_eq!(refused, needs != Perms::NONE, "{op:#06x}");
        // All the other permissions are no help.
        let mut others = Perms::NONE;
        for bit in 0..16 {
            if let Some(p) = Perms::from_bits(1 << bit)
                && p != needs
            {
                others = others.with(p);
            }
        }
        let mut b = Bench::with(others, DataState::loaded(None));
        let refused = b.raw(op, &[0xFF; 9]) == Served::Done(Answer::without_reply(Status::Denied));
        assert_eq!(refused, needs != Perms::NONE, "{op:#06x}");
    }
}

#[test]
fn only_unknown_operations_and_those_not_built_are_unsupported() {
    let mut b = Bench::with(ALL, DataState::loaded(None));
    for op in 0..=u16::MAX {
        let there = call::permission(op).is_some() && !NOT_BUILT.contains(&op);
        let answer = b.raw(op, &array(&[]));
        let unsupported = answer == Served::Done(Answer::without_reply(Status::Unsupported));
        assert_eq!(unsupported, !there, "{op:#06x}");
    }
}

#[test]
fn the_operations_of_api_2_need_their_permissions() {
    // Without the permission it is a refusal, whether or not the operation is built.
    for (op, needs) in [
        (call::LOCATION_GET, Perms::LOCATION),
        (call::SOUND_PLAY, Perms::SOUND),
        (call::SOUND_STOP, Perms::SOUND),
    ] {
        assert_eq!(call::permission(op), Some(needs));
        for given in [Perms::NONE, Perms::BACKGROUND, Perms::ALL.added(needs)] {
            let mut b = Bench::with(given, DataState::loaded(None));
            let denied = Served::Done(Answer::without_reply(Status::Denied));
            assert_eq!(b.raw(op, &array(&[])), denied, "{op:#06x} with {given:?}");
        }
    }
    // `background` has no call of its own.
    assert!((0..=u16::MAX).all(|op| call::permission(op) != Some(Perms::BACKGROUND)));
}

// ---- pages ------------------------------------------------------------------------------------

#[test]
fn pages_and_dialogs_reach_the_widgets() {
    let mut b = Bench::new();
    let mut buf = [0; 256];
    let mut w = Writer::new(&mut buf);
    for v in [
        Value::Array(3),
        Value::Int(7),
        Value::Bool(true),
        Value::Array(1),
        Value::Map(2),
    ] {
        w.value(v).expect("room");
    }
    for (k, v) in [("kind", "field"), ("id", "f")] {
        w.key(k.as_bytes()).expect("room");
        w.value(S(v.as_bytes())).expect("room");
    }
    let page = w.written().to_vec();
    let done = Served::Done(Answer {
        status: Status::Ok,
        len: 1,
    });
    assert_eq!(b.raw(call::UI_PAGE, &page), done);
    assert_eq!(b.reply[0], enc(&[Value::Bool(true)])[0]);
    assert!(b.ui.has_page());

    assert_eq!(b.call(call::UI_VALUE, &[S(b"f")]), ok(S(b"")));
    b.ui.input(InputEvent::Key(Key::Char(b'x')), 1);
    assert_eq!(b.call(call::UI_VALUE, &[S(b"f")]), ok(S(b"x")));
    assert_eq!(b.call(call::UI_VALUE, &[S(b"g")]), no(Status::NotFound));
    for bad in [
        &[][..],
        &[Value::Nil],
        &[Value::Int(1)],
        &[S(b"f"), S(b"f")],
    ] {
        assert_eq!(b.call(call::UI_VALUE, bad), no(Status::BadArgument));
    }

    let dialog = [
        enc(&[Value::Array(3), Value::Int(8), S(b"Sure?")]),
        array(&[S(b"Yes")]),
    ]
    .concat();
    assert_eq!(b.raw(call::UI_DIALOG, &dialog), done);
    assert!(b.ui.has_dialog());
    b.now += 1000;
    // Refused: what is shown stays.
    let bad = Served::Done(Answer::without_reply(Status::BadArgument));
    assert_eq!(b.raw(call::UI_PAGE, &dialog), bad);
    assert_eq!(b.raw(call::UI_DIALOG, &page), bad);
    assert!(b.ui.has_page() && b.ui.has_dialog());
    let four = [
        enc(&[Value::Array(3), Value::Int(8), S(b"Sure?")]),
        array(&[S(b"a"); 4]),
    ]
    .concat();
    let big = Served::Done(Answer::without_reply(Status::TooBig));
    assert_eq!(b.raw(call::UI_DIALOG, &four), big);
}

// ---- store ------------------------------------------------------------------------------------

#[test]
fn store_keeps_values_and_their_limits() {
    let mut b = Bench::new();
    let (key, value) = ([b'k'; KEY_MAX + 1], [7; VALUE_MAX + 1]);
    assert_eq!(b.get(b"a"), ok(Value::Nil));
    assert_eq!(b.set(b"a", b""), Status::Ok);
    assert_eq!(b.get(b"a"), ok(S(b"")));
    assert_eq!(b.set(&key[..KEY_MAX], &value[..VALUE_MAX]), Status::Ok);
    assert_eq!(b.get(&key[..KEY_MAX]), ok(S(&value[..VALUE_MAX])));
    assert_eq!(b.set(&key, b"1"), Status::BadArgument);
    assert_eq!(b.set(b"", b"1"), Status::BadArgument);
    assert_eq!(b.set(b"a", &value), Status::TooBig);
    assert_eq!(b.get(b"a"), ok(S(b"")), "as it was");
    let set = |b: &mut Bench, values: &[Value<'_>]| b.call(call::STORE_SET, values);
    assert_eq!(set(&mut b, &[S(b"a"), Value::Nil]), ok(Value::Bool(true)));
    assert_eq!(b.get(b"a"), ok(Value::Nil));
    for bad in [
        &[][..],
        &[S(b"a")],
        &[S(b"a"), Value::Int(1)],
        &[S(b"a"), Value::Bool(true)],
        &[Value::Nil, S(b"a")],
        &[S(b"a"), Value::Array(0)],
        &[S(b"a"), Value::Map(0)],
        &[S(b"a"), S(b"b"), S(b"c")],
    ] {
        assert_eq!(set(&mut b, bad), no(Status::BadArgument), "{bad:?}");
    }
    for op in [call::STORE_KEYS, call::STORE_SAVED, call::NODE_INFO] {
        assert_eq!(b.call(op, &[Value::Nil]), no(Status::BadArgument));
    }
}

#[test]
fn a_full_store_says_so_and_all_its_keys_fit_the_reply() {
    let mut b = Bench::new();
    let keys: Vec<[u8; KEY_MAX]> = (0..ENTRIES_MAX as u32)
        .map(|i| {
            let mut k = [b'k'; KEY_MAX];
            k[..4].copy_from_slice(&i.to_be_bytes());
            k
        })
        .collect();
    for k in &keys {
        assert_eq!(b.set(k, b""), Status::Ok);
    }
    assert_eq!(b.set(b"one more", b""), Status::Full);
    let want: Vec<Value<'_>> = keys.iter().map(|k| S(k)).collect();
    assert_eq!(b.call(call::STORE_KEYS, &[]), (Status::Ok, array(&want)));
    // A reply that is too short is no reply.
    let short = b.api.serve(
        call::STORE_KEYS,
        &array(&[]),
        &mut [0; 100],
        &b.node,
        &mut b.ui,
        b.now,
    );
    assert_eq!(short, Served::Done(Answer::without_reply(Status::TooBig)));
}

#[test]
fn damaged_data_and_a_card_that_could_not_say_answer_for_the_whole_run() {
    let damaged = DataState::loaded(Some(Zeroizing::new(vec![9, 9])));
    for (data, status) in [
        (damaged, Status::Failed),
        (DataState::NoCard, Status::NoCard),
    ] {
        let mut b = Bench::with(Perms::NONE, data);
        assert_eq!(b.get(b"a"), no(status));
        assert_eq!(b.set(b"a", b"1"), status);
        assert_eq!(b.call(call::STORE_KEYS, &[]), no(status));
        assert_eq!(b.call(call::STORE_SAVED, &[]), no(status));
        b.api.card_back(CARD);
        assert_eq!(b.set(b"a", b"1"), status);
        assert_eq!(b.api.next_due(T), None);
        b.api.end();
        assert_eq!(b.api.take_save(u64::MAX), None);
        assert!(b.api.is_over());
    }
}

#[test]
fn an_app_that_stores_without_pause_gets_a_share_of_the_time() {
    // The most expensive table: nearly full, and its first entry changes.
    let mut b = Bench::new();
    for k in 0..15 {
        assert_eq!(b.set(&[k], &[k; VALUE_MAX]), Status::Ok);
    }
    b.now += 10_000;
    let from = b.now;
    let (mut at_once, mut sets) = (0, 0);
    while b.now < from + 10_000 {
        assert_eq!(b.set(&[0], &[sets as u8; VALUE_MAX]), Status::Ok);
        sets += 1;
        if b.now == from {
            at_once += 1;
        }
    }
    assert_eq!(at_once, 3, "a burst");
    // 60 KiB of table, 4 of request and 4 at least: 70 ms each.
    assert!((143..=150).contains(&sets), "{sets}");

    // A small one hardly notices.
    let mut b = Bench::new();
    for i in 0..50u8 {
        assert_eq!(b.set(b"n", &[i]), Status::Ok);
    }
    assert_eq!(b.now, T);
    // Every value of a full table one after the other, within the time of one handler.
    for i in 0..=255u8 {
        assert_eq!(b.set(&[i], &[i; 16]), Status::Ok);
    }
    assert!(b.now - T < 2_500, "{}", b.now - T);
}

#[test]
fn a_call_that_was_put_off_has_changed_nothing_yet() {
    let mut b = Bench::new();
    // Something else uses up the share.
    let other = array(&[S(b"other"), S(&[2; VALUE_MAX])]);
    while matches!(b.raw(call::STORE_SET, &other), Served::Done(_)) {}
    let request = array(&[S(b"k"), S(&[1; VALUE_MAX])]);
    let Served::Again { at_ms: again } = b.raw(call::STORE_SET, &request) else {
        panic!("there is nothing left of the share");
    };
    assert_eq!(b.get(b"k"), ok(Value::Nil));
    b.now = again;
    assert!(matches!(b.raw(call::STORE_SET, &request), Served::Done(_)));
    assert_eq!(b.get(b"k"), ok(S(&[1; VALUE_MAX])));
}

// ---- assets -----------------------------------------------------------------------------------

#[test]
fn an_asset_is_read_in_the_apps_own_folder() {
    let mut b = Bench::new();
    let r = b.read(&[S(b"tiles.bin"), Value::Nil, Value::Nil]);
    assert_eq!(
        (r.app.as_str(), r.name.as_str(), r.offset, r.len),
        ("TEST", "TILES.BIN", 0, ASSET_READ_MAX)
    );
    let r = b.read(&[S(b"A"), Value::Int(5), Value::Int(1)]);
    assert_eq!((r.name.as_str(), r.offset, r.len), ("A", 5, 1));
    let r = b.read(&[S(b"A"), Value::Int(i64::MAX), Value::Int(16_384)]);
    assert_eq!((r.offset, r.len), (u32::MAX, 16_384));
    for name in [
        "",
        ".",
        "..",
        "A.",
        ".BIN",
        "A.B.C",
        "A.BINS",
        "ABCDEFGHI",
        "../X",
        "A/B",
        "A\\B",
        "A\0",
        "A B",
        "_A",
        "\u{e9}.BIN",
        "APP.CFG",
        "app.cfg",
        "MAIN.LUA",
        "x.lua",
        "ABCDEFGH.BINX",
    ] {
        let got = b.call(
            call::ASSETS_READ,
            &[S(name.as_bytes()), Value::Nil, Value::Nil],
        );
        assert_eq!(got, no(Status::NotFound), "{name:?}");
    }
    let name = S(b"A");
    for bad in [
        &[name][..],
        &[name, Value::Nil],
        &[Value::Nil, Value::Nil, Value::Nil],
        &[name, Value::Int(-1), Value::Nil],
        &[name, S(b"0"), Value::Nil],
        &[name, Value::Nil, Value::Int(0)],
        &[name, Value::Nil, Value::Int(16_385)],
        &[name, Value::Nil, Value::Int(-1)],
        &[name, Value::Nil, Value::Bool(true)],
    ] {
        assert_eq!(b.call(call::ASSETS_READ, bad), no(Status::BadArgument));
    }
}

#[test]
fn the_card_answers_the_call_that_is_open() {
    let ask = [S(b"A"), Value::Nil, Value::Int(3)];
    let mut b = Bench::new();
    for (bytes, want) in [(&b"abc"[..], &b"abc"[..]), (b"", b""), (b"abcdef", b"abc")] {
        let r = b.read(&ask);
        let a = b.api.asset_done(r.ticket, Ok(bytes), &mut b.reply);
        let a = a.expect("an answer");
        assert_eq!((a.status, b.reply[..a.len].to_vec()), ok(S(want)));
        assert_eq!(b.api.asset_done(r.ticket, Ok(bytes), &mut b.reply), None);
    }
    for (e, status) in [
        (AssetErr::NotFound, Status::NotFound),
        (AssetErr::TooBig, Status::TooBig),
        (AssetErr::NoCard, Status::NoCard),
        (AssetErr::Busy, Status::Busy),
        (AssetErr::Failed, Status::Failed),
    ] {
        let r = b.read(&ask);
        let a = b.api.asset_done(r.ticket, Err(e), &mut b.reply);
        assert_eq!(a, Some(Answer::without_reply(status)));
    }
    // As much as there can be fits.
    let r = b.read(&[S(b"A"), Value::Nil, Value::Nil]);
    let all = vec![5; ASSET_READ_MAX.into()];
    let a = b.api.asset_done(r.ticket, Ok(&all), &mut b.reply);
    assert_eq!(a.map(|a| a.status), Some(Status::Ok));
}

#[test]
fn late_answers_are_dropped() {
    let ask = [S(b"A"), Value::Nil, Value::Nil];
    let mut b = Bench::new();
    let late = |b: &mut Bench, t: Ticket| {
        b.reply.fill(0xEE);
        assert_eq!(b.api.asset_done(t, Ok(b"late"), &mut b.reply), None);
        assert!(b.reply.iter().all(|x| *x == 0xEE), "nothing is written");
    };
    // After the time is up.
    let r = b.read(&ask);
    assert_eq!(b.api.next_due(T), Some(T + ASSET_WAIT_MS));
    assert_eq!(b.api.overdue(T + ASSET_WAIT_MS - 1), None);
    let busy = Overdue {
        answer: Answer::without_reply(Status::Busy),
        cancel: r.ticket,
    };
    assert_eq!(b.api.overdue(T + ASSET_WAIT_MS), Some(busy));
    assert_eq!(b.api.overdue(T + ASSET_WAIT_MS), None, "once");
    late(&mut b, r.ticket);
    // For an older read, while the next one is open.
    let new = b.read(&ask);
    late(&mut b, r.ticket);
    assert!(
        b.api
            .asset_done(new.ticket, Ok(b""), &mut b.reply)
            .is_some()
    );
    // When the app asked for something else.
    let r = b.read(&ask);
    b.get(b"a");
    late(&mut b, r.ticket);
    // After the end of the app, and in the next run.
    let r = b.read(&ask);
    b.api.end();
    late(&mut b, r.ticket);
    assert_eq!(b.api.overdue(u64::MAX), None);
    for op in OPS {
        assert_eq!(
            b.raw(op, &array(&[])),
            Served::Drop,
            "no answer to a dead call"
        );
    }
    let app = AppId::new(b"TEST").expect("an id");
    b.api = AppApi::new(app, Perms::NONE, DataState::loaded(None), CARD);
    let second = b.read(&ask);
    late(&mut b, r.ticket);
    assert!(
        b.api
            .asset_done(second.ticket, Ok(b""), &mut b.reply)
            .is_some()
    );
}

// ---- node -------------------------------------------------------------------------------------

/// The entries of a map of plain values, with those of a map inside it.
fn entries(bytes: &[u8]) -> Vec<(String, String)> {
    let mut r = Reader::new(bytes);
    let mut out = Vec::new();
    let mut left = match r.value() {
        Ok(Value::Map(n)) => usize::from(n),
        other => panic!("no map: {other:?}"),
    };
    while left > 0 {
        left -= 1;
        let key = String::from_utf8(r.key().expect("a key").to_vec()).expect("text");
        let value = r.value().expect("a value");
        if let Value::Map(n) = value {
            left += usize::from(n);
        }
        let value = match value {
            Value::Str(s) => String::from_utf8_lossy(s).into_owned(),
            other => alloc::format!("{other:?}"),
        };
        out.push((key, value));
    }
    r.finish().expect("nothing more");
    out
}

#[test]
fn node_info_tells_only_what_it_says() {
    let mut b = Bench::new();
    let (status, reply) = b.call(call::NODE_INFO, &[]);
    assert_eq!(status, Status::Ok);
    let got = entries(&reply);
    let keys: Vec<&str> = got.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(
        keys,
        [
            "name",
            "battery",
            "battery_mv",
            "charging",
            "time",
            "uptime",
            "radio",
            "state",
            "freq_khz",
            "bw_hz",
            "sf",
            "cr",
            "tx_dbm"
        ]
    );
    assert_eq!(got[0].1, b.node.status.name.as_str());
    // What must not get out is not in it.
    b.node.status.pub_key = [0xA7; 32];
    b.node.status.ble.pin = Some(0x5B5B_5B5B);
    let (_, reply) = b.call(call::NODE_INFO, &[]);
    assert!(!reply.windows(3).any(|w| w == [0xA7; 3] || w == [0x5B; 3]));
}

#[test]
fn node_info_leaves_out_what_is_not_known() {
    let mut b = Bench::new();
    let value = |b: &mut Bench, key: &str| {
        let (_, reply) = b.call(call::NODE_INFO, &[]);
        let all = entries(&reply);
        all.into_iter().find(|e| e.0 == key).expect("the key").1
    };
    let reading = Battery {
        mv: 4000,
        percent: 77,
        charging: Some(true),
        source: BatterySource::Cell,
    };
    b.node.status.battery = Some(reading);
    assert_eq!(value(&mut b, "battery"), "Int(77)");
    // On USB the percentage means nothing.
    for source in [BatterySource::External, BatterySource::Settling] {
        b.node.status.battery = Some(Battery { source, ..reading });
        assert_eq!(value(&mut b, "battery"), "Nil");
        assert_eq!(value(&mut b, "battery_mv"), "Int(4000)");
        assert_eq!(value(&mut b, "charging"), "Bool(true)");
    }
    b.node.status.battery = None;
    b.node.status.clock = None;
    for key in ["battery", "battery_mv", "charging", "time"] {
        assert_eq!(value(&mut b, key), "Nil");
    }
    for (state, word) in [
        (RadioState::Starting, "starting"),
        (RadioState::Ok, "ok"),
        (RadioState::TxOff, "tx off"),
        (RadioState::Fault, "fault"),
    ] {
        b.node.status.radio.state = state;
        assert_eq!(value(&mut b, "state"), word);
    }
}

// ---- random requests --------------------------------------------------------------------------

/// xorshift, so that a failure comes back.
struct Rng(u32);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize % n
    }
}

fn random_value(rng: &mut Rng, depth: usize, out: &mut Vec<u8>) {
    let tag = rng.below(if depth < 3 { 8 } else { 5 });
    out.push(tag as u8);
    match tag {
        3 => out.extend((rng.below(20_000) as i64 - 100).to_le_bytes()),
        4 => {
            let s = [
                &b"a"[..],
                b"kind",
                b"label",
                b"A.BIN",
                b"",
                b"field",
                &[0xFF; 40],
            ][rng.below(7)];
            out.extend((s.len() as u16).to_le_bytes());
            out.extend(s);
        }
        5 => {
            let n = rng.below(5);
            out.extend((n as u16).to_le_bytes());
            (0..n).for_each(|_| random_value(rng, depth + 1, out));
        }
        6 => {
            let n = rng.below(5);
            out.push(n as u8);
            for _ in 0..n {
                let key = [&b"kind"[..], b"id", b"text", b"max", b"x"][rng.below(5)];
                out.push(key.len() as u8);
                out.extend(key);
                random_value(rng, depth + 1, out);
            }
        }
        _ => {}
    }
}

#[test]
fn random_requests_never_panic_and_every_reply_is_a_value() {
    let mut rng = Rng(0x1234_5678);
    let mut b = Bench::with(ALL, DataState::loaded(None));
    let mut good = 0;
    for round in 0..60_000 {
        let mut request = Vec::new();
        if round % 3 == 0 {
            let len = rng.below(60);
            request.extend((0..len).map(|_| rng.below(256) as u8));
        } else {
            let n = rng.below(4);
            request.extend([5, n as u8, 0]);
            (0..n).for_each(|_| random_value(&mut rng, 1, &mut request));
            if rng.below(4) == 0 {
                let at = rng.below(request.len());
                request[at] = rng.below(256) as u8;
            }
        }
        b.now += 100;
        match b.raw(OPS[rng.below(OPS.len())], &request) {
            Served::Done(a) => {
                assert!(a.len <= REPLY_MAX);
                assert_eq!(a.status == Status::Ok, a.len > 0);
                if a.status == Status::Ok {
                    good += 1;
                    let mut r = Reader::new(&b.reply[..a.len]);
                    r.skip().and_then(|()| r.finish()).expect("one value");
                }
            }
            Served::Read(r) => {
                good += 1;
                assert!((1..=ASSET_READ_MAX).contains(&r.len));
            }
            Served::Again { .. } | Served::Drop => panic!("there was time"),
        }
    }
    assert!(good > 1_000, "{good}");
    let long = vec![0; REQUEST_MAX + 1];
    for op in OPS {
        assert_eq!(
            b.raw(op, &long),
            Served::Done(Answer::without_reply(Status::TooBig))
        );
    }
}

// ---- saving -----------------------------------------------------------------------------------

#[test]
fn a_change_is_saved_once_it_rests() {
    let mut b = Bench::new();
    assert!(b.saved());
    assert_eq!((b.api.take_save(T), b.api.next_due(T)), (None, None));
    b.set(b"k", b"1");
    assert!(!b.saved());
    assert!(b.api.next_due(T).is_some_and(|at| at > T));
    assert_eq!(b.api.take_save(T + SAVE_QUIET_MS - 1), None);
    let now = T + SAVE_QUIET_MS;
    let save = b.api.take_save(now).expect("it is due");
    assert!(!alloc::format!("{save:?}").contains("table"), "no content");
    assert!(!b.saved(), "not before the card says so");
    b.api.save_done(save.ticket, true, now);
    assert!(b.saved());
    assert_eq!(b.api.take_save(u64::MAX), None);
    // The next run finds it.
    let mut b = Bench::with(Perms::NONE, DataState::loaded(Some(save.table)));
    assert_eq!(b.get(b"k"), ok(S(b"1")));
    assert!(b.saved());
}

#[test]
fn there_is_one_save_at_a_time() {
    let mut b = Bench::new();
    b.set(b"k", b"1");
    let first = b.api.take_save(T + SAVE_QUIET_MS).expect("due");
    // The card takes long, and the app goes on.
    b.now = T + SAVE_QUIET_MS + 100;
    b.set(b"k", b"2");
    assert_eq!(b.api.take_save(b.now + SAVE_LATEST_MS), None);
    let look = b.now + SAVE_LOOK_MS;
    assert_eq!(b.api.next_due(b.now), Some(look), "has the card begun?");
    b.api.save_began(first.ticket, b.now);
    let card = b.now + SAVE_WAIT_MS;
    assert_eq!(b.api.next_due(b.now), Some(card), "it waits for the card");
    b.api.save_done(first.ticket, true, b.now);
    assert!(!b.saved(), "the change since then is not on the card");
    let second = b.api.take_save(b.now + SAVE_QUIET_MS).expect("due");
    // The answer to the first one again.
    b.api.save_done(first.ticket, true, b.now);
    assert!(!b.saved());
    b.api.save_done(second.ticket, true, b.now);
    assert!(b.saved());
}

#[test]
fn an_app_that_goes_on_changing_is_saved_every_ten_seconds() {
    let mut b = Bench::new();
    let mut saves = Vec::new();
    for i in 0..60 {
        b.now = T + i * 1000;
        b.set(b"k", &[i as u8]);
        if let Some(s) = b.api.take_save(b.now) {
            saves.push(i);
            b.api.save_done(s.ticket, true, b.now);
        }
    }
    assert_eq!(saves.len(), 5, "{saves:?}");
    assert_eq!(saves[0], 10);
}

#[test]
fn a_failed_save_is_tried_again_later() {
    let mut b = Bench::new();
    b.set(b"k", b"1");
    let mut now = T + SAVE_QUIET_MS;
    for _ in 0..3 {
        let s = b.api.take_save(now).expect("due");
        b.api.save_done(s.ticket, false, now);
        assert!(!b.saved());
        assert_eq!(b.api.next_due(now), Some(now + SAVE_RETRY_MS));
        assert_eq!(b.api.take_save(now + SAVE_RETRY_MS - 1), None);
        now += SAVE_RETRY_MS;
    }
    assert!(b.api.take_save(now).is_some());
}

#[test]
fn without_a_card_the_store_goes_on_in_memory() {
    let mut b = Bench::new();
    b.set(b"k", b"1");
    let old = b.api.take_save(T + SAVE_QUIET_MS).expect("due");
    b.api.card_gone();
    b.api.save_done(old.ticket, true, T);
    assert!(!b.saved(), "that card is not here any more");
    assert_eq!(b.set(b"k", b"2"), Status::Ok);
    assert_eq!(b.get(b"k"), ok(S(b"2")));
    assert_eq!((b.api.take_save(u64::MAX), b.api.next_due(T)), (None, None));
    b.api.card_back(CARD);
    let s = b.api.take_save(T + SAVE_QUIET_MS).expect("due");
    b.api.save_done(s.ticket, true, T);
    assert!(b.saved());
    // Nobody waits for a card that is gone at the end.
    b.set(b"k", b"3");
    b.api.card_gone();
    b.api.end();
    assert!(b.api.is_over() && b.api.changes_lost());
}

#[test]
fn a_card_that_comes_back_does_not_hurry_the_next_try() {
    let mut b = Bench::new();
    b.set(b"k", b"1");
    let mut now = T + SAVE_QUIET_MS;
    for _ in 0..3 {
        let s = b.api.take_save(now).expect("due");
        // The save itself has closed the store, which is open again soon.
        b.api.save_done(s.ticket, false, now);
        b.api.card_gone();
        b.api.card_back(CARD);
        assert_eq!(b.api.take_save(now + SAVE_RETRY_MS - 1), None);
        now += SAVE_RETRY_MS;
    }
    assert!(b.api.take_save(now).is_some());
}

#[test]
fn the_end_saves_what_is_left() {
    // Nothing is left.
    let mut b = Bench::new();
    assert!(!b.api.is_over(), "it runs");
    b.api.end();
    assert!(b.api.is_over());

    // A change that has not rested yet.
    let mut b = Bench::new();
    b.set(b"k", b"1");
    b.api.end();
    assert!(!b.api.is_over());
    assert_eq!(b.api.next_due(T), Some(T));
    let s = b.api.take_save(T).expect("at once");
    assert!(!b.api.is_over(), "the card still works");
    assert_eq!(b.api.take_save(T), None);
    b.api.save_began(s.ticket, T);
    assert_eq!(b.api.next_due(T), Some(T + SAVE_WAIT_MS));
    b.api.save_done(s.ticket, true, T);
    assert!(b.api.is_over() && !b.api.changes_lost());

    // During a save, with a newer change: that one first, whatever becomes of it.
    for ok in [true, false] {
        let mut b = Bench::new();
        b.set(b"k", b"1");
        let first = b.api.take_save(T + SAVE_QUIET_MS).expect("due");
        b.set(b"k", b"2");
        b.api.end();
        assert_eq!(b.api.take_save(T), None);
        b.api.save_done(first.ticket, ok, T);
        assert!(!b.api.is_over());
        let last = b.api.take_save(T).expect("the last one");
        let mut again = Kv::parse(last.table).expect("a table");
        assert_eq!(again.get(b"k"), Some(&b"2"[..]));
        assert_eq!(again.set(b"k", None, 0), Ok(()));
        // One try, and no more.
        assert!(!b.api.changes_lost(), "not yet");
        b.api.save_done(last.ticket, false, T);
        assert!(b.api.is_over() && b.api.changes_lost());
        assert_eq!(b.api.take_save(u64::MAX), None);
    }
}

#[test]
fn another_card_never_gets_the_table() {
    let other = [8; 16];
    // Taken out and changed, or changed without a word about it; during a save and without one.
    for (gone, during) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut b = Bench::new();
        b.set(b"k", b"1");
        let old = during.then(|| b.api.take_save(T + SAVE_QUIET_MS).expect("due"));
        if gone {
            b.api.card_gone();
        }
        b.api.card_back(other);
        if let Some(old) = old {
            b.api.save_done(old.ticket, true, T);
        }
        assert!(!b.saved());
        assert_eq!((b.api.take_save(u64::MAX), b.api.next_due(T)), (None, None));
        assert_eq!(b.get(b"k"), ok(S(b"1")), "it goes on in memory");
        // The right one comes back.
        b.api.card_gone();
        b.api.card_back(CARD);
        assert!(b.api.take_save(T + SAVE_QUIET_MS).is_some());
        // At the end the wrong one is no reason to wait.
        b.api.card_back(other);
        b.api.end();
        assert_eq!(b.api.take_save(u64::MAX), None);
        assert!(b.api.is_over());
    }
}

#[test]
fn a_save_without_an_answer_has_failed_after_a_while() {
    let mut b = Bench::new();
    b.set(b"k", b"1");
    let from = T + SAVE_QUIET_MS;
    let first = b.api.take_save(from).expect("due");
    // The card does something else for an hour, and then begins.
    let from = from + 3_600_000;
    assert_eq!(b.api.take_save(from), None);
    b.api.save_began(first.ticket, from);
    b.api.save_began(first.ticket, from + 1000);
    assert_eq!(b.api.take_save(from + SAVE_WAIT_MS - 1), None);
    let now = from + SAVE_WAIT_MS;
    assert_eq!(b.api.take_save(now), None, "it failed; the next one waits");
    b.api.save_done(first.ticket, true, now);
    assert!(!b.saved(), "too late");
    let now = now + SAVE_RETRY_MS;
    let second = b.api.take_save(now).expect("due again");
    b.api.save_began(first.ticket, now);
    assert_eq!(b.api.take_save(now + SAVE_WAIT_MS), None, "not that one");
    b.api.save_began(second.ticket, now);

    // A card that never answers does not hold up the end for ever.
    b.api.end();
    let now = now + SAVE_WAIT_MS;
    let last = b.api.take_save(now).expect("the last try");
    b.api.save_began(last.ticket, now);
    assert!(!b.api.is_over());
    assert_eq!(b.api.take_save(now + SAVE_WAIT_MS), None);
    assert!(b.api.is_over() && b.api.changes_lost());
}

#[test]
fn an_app_that_reads_without_pause_leaves_the_card_time() {
    for (len, burst, per_second) in [(1, 2, 47), (1024, 2, 45), (16_384, 1, 19)] {
        let mut b = Bench::new();
        let ask = [S(b"A"), Value::Nil, Value::Int(len)];
        let (mut at_once, mut reads) = (0, 0);
        while b.now < T + 10_000 {
            let r = b.read(&ask);
            assert_eq!(i64::from(r.len), len);
            at_once += u32::from(b.now == T);
            reads += 1;
        }
        assert_eq!(at_once, burst, "{len}");
        assert!(
            (per_second * 10..=per_second * 10 + 10).contains(&reads),
            "{len}: {reads}"
        );
    }
    // What never gets to the card is free, and so is everything else.
    let mut b = Bench::new();
    b.read(&[S(b"A"), Value::Nil, Value::Nil]);
    for _ in 0..100 {
        let got = b.call(call::ASSETS_READ, &[S(b"../x"), Value::Nil, Value::Nil]);
        assert_eq!(got, no(Status::NotFound));
    }
    assert_eq!(b.set(b"k", b"1"), Status::Ok);
    assert_eq!(b.now, T);
}

#[test]
fn pages_and_dialogs_share_one_limit_and_refused_ones_pay() {
    let page = [
        enc(&[Value::Array(3), Value::Int(1), Value::Nil]),
        array(&[]),
    ]
    .concat();
    let dialog = [
        enc(&[Value::Array(3), Value::Int(2), Value::Nil]),
        array(&[S(b"OK")]),
    ]
    .concat();
    let requests = [
        (call::UI_PAGE, page),
        (call::UI_DIALOG, dialog),
        (call::UI_PAGE, vec![0xFF; 9]),
        (call::UI_DIALOG, Vec::new()),
    ];
    let mut b = Bench::new();
    let (mut at_once, mut calls) = (0, 0);
    for (op, request) in requests.iter().cycle() {
        if b.now >= T + 10_000 {
            break;
        }
        match b.raw(*op, request) {
            Served::Again { at_ms } => {
                assert!(at_ms > b.now && at_ms - b.now <= PAGE_COST_MS);
                b.now = at_ms;
                assert!(matches!(b.raw(*op, request), Served::Done(_)), "it is time");
            }
            Served::Done(_) if b.now == T => at_once += 1,
            other => panic!("{other:?}"),
        }
        calls += 1;
    }
    assert_eq!(at_once, 3);
    assert!((100..=104).contains(&calls), "{calls}");
    // Nothing else has to wait for that.
    assert_eq!(b.set(b"k", b"1"), Status::Ok);
    assert_eq!(b.call(call::NODE_INFO, &[]).0, Status::Ok);
}

#[test]
fn a_page_that_has_to_wait_is_not_shown_yet() {
    let mut b = Bench::new();
    while matches!(b.raw(call::UI_PAGE, &[]), Served::Done(_)) {}
    let page = [
        enc(&[Value::Array(3), Value::Int(1), Value::Nil]),
        array(&[]),
    ]
    .concat();
    assert!(matches!(b.raw(call::UI_PAGE, &page), Served::Again { .. }));
    assert!(!b.ui.has_page());
}
