//! Contacts, channels, messages and the asking to send: permissions, limits, ids from nowhere, tables
//! that change between two calls, and every end of a prompt.

use em_appkit::send_gate::WAIT_MS;

use super::*;
use crate::app::app_api::mesh::{chat_id, parse_chat};
use crate::model::*;
use crate::sim::SAMPLE_PREFIX_AMELIE;

/// A value with all it holds.
#[derive(Clone, Debug, PartialEq)]
enum V {
    Nil,
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<V>),
    Map(Vec<(String, V)>),
}

impl V {
    fn read(r: &mut Reader<'_>) -> Self {
        let text = |s: &[u8]| String::from_utf8(s.to_vec()).expect("text");
        match r.value().expect("a value") {
            Value::Nil => Self::Nil,
            Value::Bool(b) => Self::Bool(b),
            Value::Int(i) => Self::Int(i),
            Value::Str(s) => Self::Str(text(s)),
            Value::Array(n) => Self::List((0..n).map(|_| Self::read(r)).collect()),
            Value::Map(n) => {
                let entry = |r: &mut Reader<'_>| (text(r.key().expect("a key")), Self::read(r));
                Self::Map((0..n).map(|_| entry(r)).collect())
            }
        }
    }

    fn list(&self) -> &[V] {
        match self {
            Self::List(l) => l,
            other => panic!("no list: {other:?}"),
        }
    }

    fn get(&self, key: &str) -> &V {
        match self {
            Self::Map(m) => &m.iter().find(|e| e.0 == key).expect("the entry").1,
            other => panic!("no map: {other:?}"),
        }
    }

    fn int(&self) -> i64 {
        match self {
            Self::Int(i) => *i,
            other => panic!("no number: {other:?}"),
        }
    }
}

fn text(s: &str) -> V {
    V::Str(s.into())
}

fn name(s: &str) -> Name {
    Name::try_from(s).expect("a name")
}

fn bench() -> Bench {
    Bench::with(ALL, DataState::loaded(None))
}

const AMELIE: ConvId = ConvId::Dm(SAMPLE_PREFIX_AMELIE);

impl Bench {
    /// The result of a call that works.
    fn get_v(&mut self, op: u16, values: &[Value<'_>]) -> V {
        let (status, reply) = self.call(op, values);
        assert_eq!(status, Status::Ok);
        let mut r = Reader::new(&reply);
        let v = V::read(&mut r);
        r.finish().expect("nothing more");
        v
    }

    fn list(&mut self, chat: ConvId, before: Value<'_>) -> Vec<i64> {
        let id = chat_id(chat);
        let v = self.get_v(call::MESSAGES_LIST, &[S(id.as_bytes()), before]);
        let ids = v.list().iter().map(|m| m.get("id").int());
        ids.collect()
    }

    /// The ids, the next id, and whether some are lost.
    fn since(&mut self, id: Value<'_>) -> (Vec<i64>, i64, bool) {
        let v = self.get_v(call::MESSAGES_SINCE, &[id]);
        let [list, last, lost] = v.list() else {
            panic!("no three results")
        };
        let ids = list.list().iter().map(|m| m.get("id").int()).collect();
        (ids, last.int(), *lost == V::Bool(true))
    }

    fn ask(&mut self, chat: &[u8], text: &[u8]) -> Status {
        self.call(call::SEND_ASK, &[S(chat), S(text)]).0
    }

    /// Asks for something that can be sent, and lets the page about it end.
    fn ask_and(&mut self, end: PromptEnd) -> Option<u8> {
        assert_eq!(self.ask(b"#0", b"hello"), Status::Ok);
        assert!(self.api.take_prompt().is_some());
        self.api.prompt_ended(end, self.now)
    }

    /// A history of `n` messages in the public channel only, the first one with the id `first`.
    fn fill(&mut self, first: u32, n: u32) {
        let id = self
            .node
            .push_in(ConvId::Channel(0), "Bob", "hello", 1, Route::Direct, None);
        let one = self.node.message(id).expect("just pushed");
        let with = |id| Message {
            id: MsgId(id),
            ..one.clone()
        };
        self.node.msgs = (0..n).map(|i| with(first + i)).collect();
    }
}

// ---- permissions ------------------------------------------------------------------------------

/// A node that nobody may ask anything.
struct Untouchable;

impl UiNode for Untouchable {
    fn revisions(&self) -> Revisions {
        unreachable!()
    }
    fn status(&self) -> NodeStatus {
        unreachable!()
    }
    fn for_each_conversation(&self, _: &mut dyn FnMut(&ConvSummary)) {
        unreachable!()
    }
    fn for_each_contact(&self, _: &mut dyn FnMut(&ContactSummary)) {
        unreachable!()
    }
    fn for_each_channel(&self, _: &mut dyn FnMut(&ChannelSummary)) {
        unreachable!()
    }
    fn messages(
        &self,
        _: ConvId,
        _: Option<MsgId>,
        _: usize,
        _: &mut dyn FnMut(&Message),
    ) -> usize {
        unreachable!()
    }
    fn message(&self, _: MsgId) -> Option<Message> {
        unreachable!()
    }
    fn max_text_bytes(&self, _: ConvId) -> usize {
        unreachable!()
    }
    fn take_event(&mut self) -> Option<NodeEvent> {
        unreachable!()
    }
    fn send_text(&mut self, _: ConvId, _: &str) -> Result<MsgId, SendError> {
        unreachable!()
    }
    fn retry(&mut self, _: MsgId) -> Result<(), SendError> {
        unreachable!()
    }
    fn mark_read(&mut self, _: ConvId) {
        unreachable!()
    }
    fn send_advert(&mut self, _: AdvertKind) {
        unreachable!()
    }
    fn send_target(&self, _: ConvId) -> Option<SendTarget> {
        unreachable!()
    }
    fn message_range(&self) -> Option<(MsgId, MsgId)> {
        unreachable!()
    }
}

#[test]
fn without_its_permission_an_operation_looks_at_nothing() {
    let all = [
        Perms::FULLSCREEN,
        Perms::CONTACTS,
        Perms::CHANNELS,
        Perms::MSG_READ,
        Perms::MSG_SEND,
    ];
    let chat = S(b"#0");
    let calls = [
        (call::CONTACTS_LIST, vec![Value::Nil]),
        (call::CHANNELS_LIST, vec![]),
        (call::MESSAGES_LIST, vec![chat, Value::Nil]),
        (call::MESSAGES_SINCE, vec![Value::Int(0)]),
        (call::MESSAGES_ON, vec![Value::Bool(true)]),
        (call::SEND_ASK, vec![chat, S(b"hi")]),
    ];
    for missing in all {
        let others = all.iter().filter(|p| **p != missing);
        let perms = others.fold(Perms::NONE, |sum, p| sum.with(*p));
        for (op, values) in &calls {
            let mut b = Bench::with(perms, DataState::loaded(None));
            if call::permission(*op) != Some(missing) {
                assert_eq!(b.call(*op, values).0, Status::Ok, "{op:#06x}");
                continue;
            }
            // Not even its rate is counted: the refusal says nothing of what is there.
            for _ in 0..20 {
                let got = b.api.serve(
                    *op,
                    &array(values),
                    &mut b.reply,
                    &Untouchable,
                    &mut b.ui,
                    T,
                );
                assert_eq!(got, Served::Done(Answer::without_reply(Status::Denied)));
            }
            assert!(!b.api.news(&Untouchable));
            assert_eq!(b.api.take_prompt(), None);
        }
    }
}

#[test]
fn wrong_arguments_are_told() {
    let (nil, one, text) = (Value::Nil, Value::Int(1), S(b"#0"));
    for (op, bad) in [
        (call::CONTACTS_LIST, vec![one]),
        (call::CONTACTS_LIST, vec![text]),
        (call::CONTACTS_LIST, vec![]),
        (call::CHANNELS_LIST, vec![nil]),
        (call::MESSAGES_LIST, vec![nil, nil]),
        (call::MESSAGES_LIST, vec![S(b"0"), nil]),
        (call::MESSAGES_LIST, vec![text, text]),
        (call::MESSAGES_SINCE, vec![text]),
        (call::MESSAGES_ON, vec![nil]),
        (call::SEND_ASK, vec![nil, text]),
        (call::SEND_ASK, vec![text, nil]),
        (call::SEND_ASK, vec![S(b"Public"), text]),
    ] {
        assert_eq!(bench().call(op, &bad), no(Status::BadArgument), "{op:#06x}");
    }
}

#[test]
fn chat_ids_are_read_back_and_nothing_else_is_one() {
    for conv in [
        AMELIE,
        ConvId::Dm([0; 6]),
        ConvId::Dm([0xFF; 6]),
        ConvId::Channel(0),
        ConvId::Channel(255),
    ] {
        assert_eq!(parse_chat(chat_id(conv).as_bytes()), Some(conv));
    }
    assert_eq!(
        chat_id(ConvId::Dm([0xA1, 0xB2, 3, 4, 5, 6])),
        "@a1b203040506"
    );
    assert_eq!(chat_id(ConvId::Channel(12)), "#12");
    for bad in [
        &b""[..],
        b"@",
        b"#",
        b"#256",
        b"#+1",
        b"#-1",
        b"# 1",
        b"@a1b20304050",
        b"@a1b2030405061",
        b"@+1b203040506",
        b"@a1b20304050g",
        b"a1b203040506",
        b"#\xFF",
        b"@\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF",
    ] {
        assert_eq!(parse_chat(bad), None, "{bad:?}");
    }
}

// ---- contacts and channels --------------------------------------------------------------------

#[test]
fn a_contact_has_a_short_id_and_no_key() {
    let mut b = bench();
    let v = b.get_v(call::CONTACTS_LIST, &[Value::Nil]);
    let [list, next] = v.list() else {
        panic!("no two results")
    };
    assert_eq!(*next, V::Nil);
    assert_eq!(list.list().len(), b.node.contacts.len());
    let id = chat_id(AMELIE);
    let of = |c: &&V| *c.get("chat") == text(&id);
    let c = b
        .node
        .contacts
        .iter()
        .find(|c| c.prefix == SAMPLE_PREFIX_AMELIE);
    let c = c.expect("in the sample");
    let hops = match c.path {
        PathInfo::Direct => V::Int(0),
        PathInfo::Hops(n) => V::Int(n.into()),
        PathInfo::Unknown => V::Nil,
    };
    // All of it: whoever adds something thinks of the key.
    let want = V::Map(vec![
        ("chat".into(), text(&id)),
        ("name".into(), text(&c.name)),
        ("kind".into(), text("companion")),
        (
            "heard".into(),
            V::Int(c.last_heard_age_s.expect("heard").into()),
        ),
        ("hops".into(), hops),
        ("can_chat".into(), V::Bool(true)),
    ]);
    assert_eq!(list.list().iter().find(of), Some(&want));
    let never = list
        .list()
        .iter()
        .find(|c| *c.get("name") == text("Kowalski"));
    let never = never.expect("in the sample");
    assert_eq!((never.get("heard"), never.get("hops")), (&V::Nil, &V::Nil));
}

#[test]
fn channels_have_a_number_and_a_name() {
    let mut b = bench();
    b.node.salts.push((2, 99));
    let entry =
        |id: &str, name: &str| V::Map(vec![("chat".into(), text(id)), ("name".into(), text(name))]);
    let want = V::List(vec![
        entry("#0", "Public"),
        entry("#1", "#trailcrew"),
        entry("#2", "Ops Net"),
        entry("#3", "#emergency"),
    ]);
    assert_eq!(b.get_v(call::CHANNELS_LIST, &[]), want);
    b.node.channels.clear();
    assert_eq!(b.get_v(call::CHANNELS_LIST, &[]), V::List(vec![]));
}

/// One of the many contacts of a full table.
fn nth(like: &ContactSummary, i: usize) -> ContactSummary {
    let mut prefix = [0; 6];
    // Spread, as real keys are.
    prefix[..4].copy_from_slice(&(i as u32).wrapping_mul(0x9E37_79B1).to_be_bytes());
    ContactSummary {
        prefix,
        name: name(&alloc::format!("contact {i}")),
        ..like.clone()
    }
}

#[test]
fn every_contact_is_on_one_page_while_the_table_changes() {
    let mut rng = Rng(7);
    for total in [0, 1, 31, 32, 33, 64, 65, 350] {
        let mut b = bench();
        let like = b.node.contacts[0].clone();
        b.node.contacts = (0..total).map(|i| nth(&like, i)).collect();
        let mut seen: Vec<String> = Vec::new();
        let (mut from, mut pages) = (None::<String>, 0);
        loop {
            let v = b.get_v(
                call::CONTACTS_LIST,
                &[from.as_deref().map_or(Value::Nil, |f| S(f.as_bytes()))],
            );
            let [list, next] = v.list() else {
                panic!("no two results")
            };
            assert!(list.list().len() <= CONTACTS_MAX);
            seen.extend(list.list().iter().map(|c| match c.get("name") {
                V::Str(name) => name.clone(),
                other => panic!("no name: {other:?}"),
            }));
            pages += 1;
            assert!(pages <= total / 16 + 2, "it comes to an end");
            match next {
                V::Nil => break,
                V::Str(s) => from = Some(s.clone()),
                other => panic!("no id: {other:?}"),
            }
            // Somebody is heard, somebody new comes, and one who came is gone again.
            for _ in 0..20 {
                let at = rng.below(b.node.contacts.len());
                let c = b.node.contacts.remove(at);
                b.node.contacts.insert(0, c);
            }
            b.node.contacts.push(nth(&like, 1000 + pages));
            b.node
                .contacts
                .retain(|c| c.name.as_str() != alloc::format!("contact {}", 999 + pages));
        }
        seen.retain(|n| n.len() < "contact 1000".len());
        seen.sort();
        let mut want: Vec<_> = (0..total).map(|i| alloc::format!("contact {i}")).collect();
        want.sort();
        assert_eq!(seen, want, "{total}");
    }
}

#[test]
fn contacts_with_one_id_are_one_and_pages_end_where_they_should() {
    let mut b = bench();
    let like = b.node.contacts[0].clone();
    b.node.contacts = (0..33).map(|i| nth(&like, i)).collect();
    let mut twin = b.node.contacts[5].clone();
    twin.name = name("twin");
    b.node.contacts.push(twin);
    let first = b.get_v(call::CONTACTS_LIST, &[Value::Nil]);
    assert_eq!(first.list()[0].list().len(), 32);
    assert!(
        first.list()[0]
            .list()
            .iter()
            .all(|c| *c.get("name") != text("twin"))
    );
    // From an id that no contact has: those after it.
    let v = b.get_v(call::CONTACTS_LIST, &[S(b"@ffffffffffff")]);
    assert_eq!(v, V::List(vec![V::List(vec![]), V::Nil]));
    let v = b.get_v(call::CONTACTS_LIST, &[S(b"@000000000000")]);
    assert_eq!(v.list()[0].list().len(), 32);
    assert_eq!(
        v.list()[1],
        V::Nil,
        "32 are left: contact 0 has this very id"
    );
}

#[test]
fn the_longest_answers_fit() {
    let long = name(&"\u{e9}".repeat(16));
    let mut b = bench();
    let like = b.node.contacts[0].clone();
    b.node.contacts = (0..64)
        .map(|i| ContactSummary {
            name: long.clone(),
            ..nth(&like, i)
        })
        .collect();
    let v = b.get_v(call::CONTACTS_LIST, &[Value::Nil]);
    assert_eq!(v.list()[0].list().len(), CONTACTS_MAX);
    b.node.channels = (0..=255)
        .map(|idx| ChannelSummary {
            idx,
            name: long.clone(),
            ..b.node.channels[0].clone()
        })
        .collect();
    assert_eq!(b.get_v(call::CHANNELS_LIST, &[]).list().len(), 256);
    b.fill(1, 8);
    for m in &mut b.node.msgs {
        m.sender = long.clone();
        m.text = heapless::String::try_from("x".repeat(TEXT_MAX).as_str()).expect("room");
    }
    assert_eq!(b.list(ConvId::Channel(0), Value::Nil).len(), MESSAGES_MAX);
    assert_eq!(b.since(Value::Int(0)).0.len(), MESSAGES_MAX);
}

// ---- messages ---------------------------------------------------------------------------------

#[test]
fn a_message_says_what_an_app_needs() {
    let mut b = bench();
    let got = b
        .node
        .push_in(ConvId::Channel(0), "Bob", "hi all", 77, Route::Direct, None);
    let message = |b: &mut Bench, id: MsgId| {
        let v = b.get_v(call::MESSAGES_SINCE, &[Value::Int(i64::from(id.0) - 1)]);
        v.list()[0].list()[0].clone()
    };
    let want = |id: MsgId, chat: &str, from: &str, out, time, body: &str, state| {
        V::Map(vec![
            ("id".into(), V::Int(id.0.into())),
            ("chat".into(), text(chat)),
            ("from".into(), text(from)),
            ("out".into(), V::Bool(out)),
            ("time".into(), V::Int(time)),
            ("text".into(), text(body)),
            ("state".into(), state),
        ])
    };
    assert_eq!(
        message(&mut b, got),
        want(got, "#0", "Bob", false, 77, "hi all", V::Nil)
    );
    let chat = chat_id(AMELIE);
    for (state, word) in [
        (Delivery::Sending, "sending"),
        (Delivery::Sent, "sent"),
        (Delivery::Repeated, "sent"),
        (Delivery::Acked, "acked"),
        (Delivery::Failed, "failed"),
    ] {
        let id = b.node.push_out(AMELIE, "yes", 78, state, false);
        assert_eq!(
            message(&mut b, id),
            want(id, &chat, "", true, 78, "yes", text(word))
        );
    }
}

#[test]
fn a_chat_is_read_backwards_to_its_start() {
    let mut b = bench();
    let conv = ConvId::Channel(3);
    let mut want = Vec::new();
    for i in 0..500 {
        // Much of another chat in between.
        let to = if i % 25 == 0 { conv } else { AMELIE };
        let id = b.node.push_in(to, "Bob", "x", i, Route::Direct, None);
        if to == conv {
            want.push(i64::from(id.0));
        }
    }
    let (mut got, mut before) = (Vec::new(), Value::Nil);
    loop {
        let page = b.list(conv, before);
        assert!(page.len() <= MESSAGES_MAX && page.is_sorted());
        let Some(first) = page.first() else { break };
        before = Value::Int(*first);
        got.splice(0..0, page);
    }
    assert_eq!(got, want);
}

#[test]
fn ids_from_nowhere_lead_nowhere() {
    let mut b = bench();
    let conv = ConvId::Channel(0);
    // A full history, whose first messages are gone.
    b.fill(5_001, 1_000);
    let last: Vec<i64> = (5_993..=6_000).collect();
    for beyond in [6_001, 6_002, i64::from(u32::MAX), 1 << 32, i64::MAX] {
        assert_eq!(b.list(conv, Value::Int(beyond)), last, "{beyond}");
        assert_eq!(b.since(Value::Int(beyond)), (vec![], 6_000, false));
    }
    for older in [5_001, 5_000, 0, -1, i64::MIN] {
        assert_eq!(b.list(conv, Value::Int(older)), [], "{older}");
    }
    assert_eq!(b.list(conv, Value::Int(5_003)), [5_001, 5_002]);
    let first: Vec<i64> = (5_001..=5_008).collect();
    for older in [4_999, 1, 0, -1, i64::MIN] {
        assert_eq!(b.since(Value::Int(older)), (first.clone(), 5_008, true));
    }
    assert_eq!(b.since(Value::Int(5_000)), (first, 5_008, false));

    // Chats that are not there have no messages, and are not told apart from empty ones.
    for none in [ConvId::Dm([9; 6]), ConvId::Channel(200), ConvId::Channel(3)] {
        assert_eq!(b.list(none, Value::Nil), []);
    }

    // Up to the last id there can be.
    b.fill(u32::MAX - 2, 3);
    let max = i64::from(u32::MAX);
    assert_eq!(
        b.since(Value::Int(0)),
        (vec![max - 2, max - 1, max], max, true)
    );
    assert_eq!(b.since(Value::Int(max)), (vec![], max, false));
    assert_eq!(b.since(Value::Int(i64::MAX)), (vec![], max, false));

    // Nothing at all.
    b.node.msgs.clear();
    assert_eq!(b.list(conv, Value::Nil), []);
    for id in [Value::Nil, Value::Int(0), Value::Int(9), Value::Int(-9)] {
        assert_eq!(b.since(id), (vec![], 0, false));
    }
}

#[test]
fn new_messages_come_in_order_and_lost_ones_are_told() {
    let mut b = bench();
    b.fill(1, 1_000);
    let (none, mut last, lost) = b.since(Value::Nil);
    assert_eq!((none, last, lost), (vec![], 1_000, false));
    // 20 new ones, and the 20 oldest are gone: nothing is lost for this app.
    b.fill(21, 1_000);
    let mut got = Vec::new();
    loop {
        let (ids, next, lost) = b.since(Value::Int(last));
        assert!(!lost);
        assert_eq!(next, ids.last().copied().unwrap_or(last));
        last = next;
        if ids.is_empty() {
            break;
        }
        got.extend(ids);
    }
    assert_eq!(got, (1_001..=1_020).collect::<Vec<_>>());
    // It slept for too long.
    b.fill(3_001, 1_000);
    let (ids, next, lost) = b.since(Value::Int(last));
    assert_eq!((ids[0], next, lost), (3_001, 3_008, true));
    assert!(!b.since(Value::Int(next)).2, "told once");
}

#[test]
fn messages_that_go_while_they_are_read_are_lost_and_cost_no_more() {
    let mut b = bench();
    b.fill(1, 100);
    // The range still has them.
    b.node.msgs.retain(|m| m.id.0 == 1 || m.id.0 > 50);
    let (ids, next, lost) = b.since(Value::Int(1));
    assert_eq!(
        (ids, next, lost),
        (vec![], 33, true),
        "it looks at 32 at most"
    );
    let (ids, next, lost) = b.since(Value::Int(next));
    assert_eq!((ids[0], next, lost), (51, 58, true));
}

#[test]
fn an_app_is_told_of_news_once_however_many_there_are() {
    let mut b = bench();
    let conv = ConvId::Channel(0);
    let push = |b: &mut Bench| {
        b.node.arrive(conv, "Bob", "x", 1);
    };
    push(&mut b);
    assert!(!b.api.news(&b.node), "it has no function");
    assert_eq!(
        b.call(call::MESSAGES_ON, &[Value::Bool(true)]),
        ok(Value::Bool(true))
    );
    assert!(!b.api.news(&b.node), "nothing new since then");
    (0..3).for_each(|_| push(&mut b));
    assert!(b.api.news(&b.node));
    assert!(!b.api.news(&b.node));
    // One that comes before another function takes the place of the last is not missed.
    push(&mut b);
    b.call(call::MESSAGES_ON, &[Value::Bool(true)]);
    assert!(b.api.news(&b.node));
    // What else changes is no news, nor is a history that is gone.
    b.node.contacts.clear();
    b.node.msgs.pop();
    assert!(!b.api.news(&b.node));
    b.node.msgs.clear();
    assert!(!b.api.news(&b.node));
    push(&mut b);
    assert!(b.api.news(&b.node));
    // Reading is not news either, and leaves the chat unread.
    let unread = b.node.status().unread_total;
    b.since(Value::Int(0));
    b.list(conv, Value::Nil);
    assert_eq!(b.node.status().unread_total, unread);
    // Off, and at the end.
    push(&mut b);
    b.call(call::MESSAGES_ON, &[Value::Bool(false)]);
    assert!(!b.api.news(&b.node));
    b.call(call::MESSAGES_ON, &[Value::Bool(true)]);
    push(&mut b);
    b.api.end();
    assert!(!b.api.news(&b.node));
}

#[test]
fn lists_and_requests_share_one_limit_and_refused_ones_pay() {
    let ops = [
        call::CONTACTS_LIST,
        call::CHANNELS_LIST,
        call::MESSAGES_LIST,
        call::MESSAGES_SINCE,
        call::SEND_ASK,
    ];
    let mut b = bench();
    let (mut at_once, mut calls) = (0, 0);
    for op in ops.iter().cycle() {
        if b.now >= T + 10_000 {
            break;
        }
        match b.raw(*op, &[0xFF]) {
            Served::Again { at_ms, .. } => {
                assert!(at_ms > b.now && at_ms - b.now <= LIST_COST_MS);
                b.now = at_ms;
                assert!(matches!(b.raw(*op, &[0xFF]), Served::Done(_)));
            }
            Served::Done(_) if b.now == T => at_once += 1,
            other => panic!("{other:?}"),
        }
        calls += 1;
    }
    assert_eq!(at_once, 4);
    assert!((200..=205).contains(&calls), "{calls}");
    // Nothing else has to wait for that.
    let now = b.now;
    assert_eq!(b.set(b"k", b"1"), Status::Ok);
    assert_eq!(
        b.call(call::MESSAGES_ON, &[Value::Bool(true)]).0,
        Status::Ok
    );
    assert_eq!(b.now, now);
}

// ---- asking to send ---------------------------------------------------------------------------

#[test]
fn a_request_is_shown_once_and_sends_nothing_itself() {
    let mut b = bench();
    assert_eq!(b.api.take_prompt(), None);
    let id = chat_id(AMELIE);
    let got = b.call(call::SEND_ASK, &[S(id.as_bytes()), S(b"See you at six")]);
    assert_eq!(got, ok(Value::Bool(true)));
    assert!(
        !alloc::format!("{:?}", b.api).contains("six"),
        "not in a log"
    );
    let draft = b.api.take_prompt().expect("a message to ask about");
    assert_eq!(
        (draft.to.conv, draft.text.as_str()),
        (AMELIE, "See you at six")
    );
    assert!(!alloc::format!("{draft:?}").contains("six"));
    assert_eq!(b.api.take_prompt(), None, "once");
    assert!(b.node.on_air.is_empty() && b.node.bound_pending.is_empty());
}

#[test]
fn what_cannot_be_sent_is_refused_without_a_page() {
    let mut b = bench();
    let room = nth(&b.node.contacts[1], 1);
    b.node.contacts.push(ContactSummary {
        kind: ContactKind::Room,
        ..room.clone()
    });
    let room = chat_id(ConvId::Dm(room.prefix));
    let long = "x".repeat(161);
    // A channel message starts with the node's name.
    let name = b.node.status().name.len() + 2;
    let amelie = chat_id(AMELIE);
    for (chat, body, want) in [
        (&amelie[..], "", Status::Text),
        (&amelie, " x", Status::Text),
        (&amelie, "a  b", Status::Text),
        (&amelie, "a\u{202e}b", Status::Text),
        (&amelie, &long, Status::TooBig),
        (&amelie, &long[1..], Status::Ok),
        ("#0", &long[name..], Status::TooBig),
        ("#0", &long[name + 1..], Status::Ok),
        ("#9", "hello", Status::NotFound),
        ("@000000000000", "hello", Status::NotFound),
        (&room, "hello", Status::NotFound),
    ] {
        assert_eq!(b.ask(chat.as_bytes(), body.as_bytes()), want, "{chat}");
        let shown = b.api.take_prompt().is_some();
        assert_eq!(shown, want == Status::Ok);
        if shown {
            b.api.prompt_ended(PromptEnd::Sent, b.now);
        }
        b.now += u64::from(WAIT_MS);
    }
    assert_eq!(b.ask(b"#0", &[0xFF]), Status::Text, "no UTF-8");
    b.node.status.radio.state = RadioState::TxOff;
    assert_eq!(b.ask(b"#0", b"hello"), Status::Off);
    b.node.status.radio.state = RadioState::Ok;
    assert_eq!(
        b.ask(b"#0", b"hello"),
        Status::Ok,
        "off for the radio is not for good"
    );
}

#[test]
fn an_app_cannot_try_which_chats_there_are() {
    let mut b = bench();
    // A bad text says the same for both.
    assert_eq!(b.ask(b"#0", b" "), Status::Text);
    assert_eq!(b.ask(b"#9", b" "), Status::Text);
    for _ in 0..5 {
        assert_eq!(b.ask(b"#9", b"hello"), Status::NotFound);
        assert_eq!(b.ask(b"#0", b"hello"), Status::Wait);
        assert_eq!(b.ask(b"#9", b"hello"), Status::Wait);
        b.now += u64::from(WAIT_MS);
    }
    assert_eq!(
        b.ask(b"#0", b"hello"),
        Status::Ok,
        "and it is never off for that"
    );
}

#[test]
fn every_end_of_a_prompt_is_told_and_counted() {
    let mut b = bench();
    // "Send" lets the app ask again at once, also when the message then failed.
    for _ in 0..5 {
        assert_eq!(b.ask_and(PromptEnd::Sent), Some(0));
        assert_eq!(b.ask_and(PromptEnd::Failed), Some(1));
    }
    // A page that ended because the tables changed counts as a refusal, and the app may be told
    // "failed": three of them in a row, and sending is off.
    let wait = u64::from(WAIT_MS);
    for _ in 0..2 {
        assert_eq!(b.ask_and(PromptEnd::Changed), Some(1));
        assert_eq!(b.ask(b"#0", b"hello"), Status::Wait);
        b.now += wait;
    }
    assert_eq!(b.ask_and(PromptEnd::Changed), Some(1));
    assert_eq!(b.ask(b"#0", b"hello"), Status::Off);
    let mut b = bench();
    assert_eq!(b.ask_and(PromptEnd::Sent), Some(0));
    // The clock of the gate wraps.
    b.now = (1 << 32) - 1_000;
    for (end, code) in [(PromptEnd::Cancelled, 2), (PromptEnd::TimedOut, 3)] {
        assert_eq!(b.ask_and(end), Some(code));
        assert_eq!(b.ask(b"#0", b"hello"), Status::Wait);
        b.now += u64::from(WAIT_MS) - 100;
        assert_eq!(b.ask(b"#0", b"hello"), Status::Wait);
        b.now += 100;
        assert_eq!(b.ask_and(PromptEnd::Sent), Some(0));
    }
}

#[test]
fn after_three_refusals_in_a_row_the_app_may_not_ask_any_more() {
    let mut b = bench();
    let wait = u64::from(WAIT_MS);
    b.ask_and(PromptEnd::Cancelled);
    b.now += wait;
    b.ask_and(PromptEnd::TimedOut);
    b.now += wait;
    b.ask_and(PromptEnd::Sent);
    for end in [
        PromptEnd::Cancelled,
        PromptEnd::Cancelled,
        PromptEnd::TimedOut,
    ] {
        assert!(b.ask_and(end).is_some());
        b.now += wait;
    }
    for _ in 0..3 {
        assert_eq!(b.ask(b"#0", b"hello"), Status::Off);
        assert_eq!(b.api.take_prompt(), None);
        b.now += 3_600_000;
    }
    // It goes on with all else, and the next run starts anew.
    assert_eq!(b.since(Value::Nil).0, []);
    assert_eq!(bench().ask(b"#0", b"hello"), Status::Ok);
}

#[test]
fn there_is_one_request_at_a_time() {
    let mut b = bench();
    assert_eq!(b.ask(b"#0", b"first"), Status::Ok);
    assert_eq!(b.ask(b"#1", b"second"), Status::Busy, "not shown yet");
    let draft = b.api.take_prompt().expect("the first");
    assert_eq!(draft.text, "first");
    assert_eq!(b.ask(b"#1", b"second"), Status::Busy, "shown");
    assert_eq!(b.api.take_prompt(), None);
    // All else goes on meanwhile.
    assert_eq!(b.set(b"k", b"1"), Status::Ok);
    assert_eq!(b.api.prompt_ended(PromptEnd::Sent, b.now), Some(0));
    assert_eq!(
        b.api.prompt_ended(PromptEnd::Sent, b.now),
        None,
        "told once"
    );
    assert_eq!(b.ask(b"#1", b"second"), Status::Ok);
}

#[test]
fn an_app_that_ends_takes_its_request_with_it() {
    // Before the page is shown.
    let mut b = bench();
    assert_eq!(b.ask(b"#0", b"hello"), Status::Ok);
    b.api.end();
    assert_eq!(b.api.take_prompt(), None);
    // While it is up: nobody is told, whatever the owner does.
    let mut b = bench();
    assert_eq!(b.ask(b"#0", b"hello"), Status::Ok);
    assert!(b.api.take_prompt().is_some());
    b.api.end();
    assert_eq!(b.api.prompt_ended(PromptEnd::Sent, b.now), None);
    assert_eq!(
        b.raw(call::SEND_ASK, &array(&[S(b"#0"), S(b"x")])),
        Served::Drop
    );
    assert!(b.api.is_over());
}
