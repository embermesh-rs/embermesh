//! A running app over the real queue of requests ([`Jobs`]) and em-ui's real dispatcher; only what is
//! on the card is made up.

use std::vec;

use em_appkit::call;
use em_appkit::kv::{Kv, SAVE_QUIET_MS};
use em_appkit::value::{REPLY_MAX, Reader, Value, Writer};
use em_ui::app::app_api::{ASSET_WAIT_MS, SAVE_RETRY_MS, SAVE_WAIT_MS};
use em_ui::model::{
    AdvertKind, ChannelSummary, ContactSummary, ConvId, ConvSummary, Message, MsgId, NodeEvent,
    NodeStatus, Revisions, SendError,
};
use zeroize::Zeroizing;

use super::*;
use crate::pure::app_jobs::Jobs;

const CARD: CardId = [7; 16];
const OTHER: CardId = [8; 16];
const OK: u8 = call::Status::Ok.code();
const NO_CARD: u8 = call::Status::NoCard.code();
const BUSY: u8 = call::Status::Busy.code();

fn id() -> AppId {
    AppId::new(b"NOTES").unwrap()
}

/// None of the calls here asks the node for anything.
struct NoNode;

impl UiNode for NoNode {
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
}

struct Fake {
    jobs: Jobs,
    closed: u32,
}

impl Card for Fake {
    fn ask(&mut self, r: Request) -> Result<u32, CardErr> {
        self.jobs.ask(r).map_err(|e| e.0)
    }
    fn cancel(&mut self, ticket: u32) {
        self.jobs.cancel(ticket);
    }
    fn store(&self) -> Option<(Store, bool)> {
        self.jobs.store()
    }
    fn waits(&self, ticket: u32) -> bool {
        self.jobs.waits(ticket)
    }
    fn losses(&self) -> u32 {
        self.jobs.losses()
    }
    fn app_closed(&mut self) {
        self.closed += 1;
        self.jobs.app_closed();
    }
}

/// What the card answers to a load.
#[derive(Clone, Copy, PartialEq)]
enum Has {
    Table,
    Damaged,
    Broken,
}

struct Bench {
    /// Until it was finished.
    run: Option<Running>,
    ui: AppUi,
    card: Fake,
    has: Has,
    /// The kinds of requests that find a bad place on the card: the store closes, and is open again at the
    /// next turn.
    bad: &'static [&'static str],
    /// How often the store was lost so.
    losses: u32,
    /// The user was told about changes that are not saved.
    told: bool,
    /// The tables that were saved, by card, as the number of their bytes.
    saves: Vec<(CardId, usize)>,
    loads: u32,
    reply: Vec<u8>,
    now: u64,
}

impl Bench {
    fn new() -> Self {
        let mut card = Fake {
            jobs: Jobs::new(),
            closed: 0,
        };
        let store = card.jobs.opened(CARD);
        // As the shelf does before a start.
        let t = card.ask(Request::Load(id())).unwrap();
        card.jobs.next(true).unwrap();
        card.jobs.finish(Ok(Answer::Loaded(Loaded::Nothing, store)));
        assert_eq!(card.jobs.take_done().unwrap().0, t);
        Self {
            run: Some(Running::new(
                id(),
                Perms::NONE,
                Some(Saved {
                    data: DataState::loaded(None),
                    store,
                }),
                0,
            )),
            ui: AppUi::new("Notes", false),
            card,
            has: Has::Table,
            bad: &[],
            losses: 0,
            told: false,
            saves: Vec::new(),
            loads: 0,
            reply: vec![0; REPLY_MAX],
            now: 50_000,
        }
    }

    fn run(&mut self) -> &mut Running {
        self.run.as_mut().unwrap()
    }

    /// The storage task: runs one request to its end, if the store is open.
    fn work(&mut self) -> bool {
        let Some(r) = self.card.jobs.next(true) else {
            return false;
        };
        let (store, _) = self.card.jobs.store().unwrap();
        let kind = match r {
            Request::Load(_) => "load",
            Request::Save(..) => "save",
            _ => "asset",
        };
        if self.bad.contains(&kind) {
            self.losses += 1;
            self.card.jobs.lost();
            self.card.jobs.closed();
            self.card.jobs.opened(CARD);
            return true;
        }
        let answer = match r {
            Request::Load(_) => {
                self.loads += 1;
                match self.has {
                    Has::Table => {
                        let data = SecretBytes(Zeroizing::new(Kv::new().encoded().to_vec()));
                        let older = false;
                        Ok(Answer::Loaded(Loaded::Table { data, older }, store))
                    }
                    Has::Damaged => Ok(Answer::Loaded(Loaded::Damaged, store)),
                    Has::Broken => Err(CardErr::Card),
                }
            }
            Request::Save(app, table) => {
                assert_eq!(app, id());
                self.saves.push((store.card, table.0.len()));
                Ok(Answer::Saved)
            }
            Request::Asset { len, .. } => Ok(Answer::Asset(vec![b'x'; len.into()])),
            other => panic!("not asked for by an app: {other:?}"),
        };
        self.card.jobs.finish(answer);
        true
    }

    /// A turn of the UI task, `ms` later.
    fn turn(&mut self, ms: u64) {
        self.now += ms;
        let Some(run) = self.run.as_mut() else {
            return;
        };
        while let Some(d) = self.card.jobs.take_done() {
            // What comes back is an answer nobody waits for.
            run.answer(d, self.now);
        }
        run.keep(&mut self.card, self.now);
        if run.is_over() {
            self.told |= run.changes_lost();
            self.run.take().unwrap().finish(&mut self.card);
        }
    }

    /// Turns and work until nothing more happens at this time.
    fn settle(&mut self) {
        self.turn(0);
        for _ in 0..10 {
            self.work();
            self.turn(0);
        }
    }

    fn serve(&mut self, op: u16, request: &[u8]) -> Option<Reply> {
        let mail = Mail {
            op,
            request,
            reply: &mut self.reply,
        };
        let run = self.run.as_mut().unwrap();
        run.serve(mail, &NoNode, &mut self.ui, &mut self.card, self.now)
    }

    /// A call that is answered at once.
    fn call(&mut self, op: u16, args: &[Value<'_>]) -> u8 {
        self.run().called();
        self.serve(op, &request(args)).expect("an answer").status
    }

    fn set(&mut self, value: &[u8]) {
        let args = [Value::Str(b"k"), Value::Str(value)];
        assert_eq!(self.call(call::STORE_SET, &args), OK);
    }

    fn is_saved(&mut self) -> bool {
        assert_eq!(self.call(call::STORE_SAVED, &[]), OK);
        Reader::new(&self.reply).value().unwrap() == Value::Bool(true)
    }

    fn end(&mut self) {
        self.run.as_mut().unwrap().end(&mut self.card);
    }

    fn eject(&mut self) {
        self.card.jobs.closed();
    }
}

fn request(args: &[Value<'_>]) -> Vec<u8> {
    let mut buf = vec![0; 8192];
    let mut w = Writer::new(&mut buf);
    let list = w.begin_array().unwrap();
    for a in args {
        w.value(*a).unwrap();
    }
    w.end_array(list, args.len() as u16);
    w.written().to_vec()
}

fn asset() -> Vec<u8> {
    request(&[Value::Str(b"a.txt"), Value::Nil, Value::Int(10)])
}

#[test]
fn a_change_is_saved_after_a_while_and_at_the_end() {
    let mut b = Bench::new();
    b.settle();
    assert_eq!((b.saves.len(), b.loads), (0, 0));
    b.set(b"one");
    assert!(!b.is_saved());
    b.turn(SAVE_QUIET_MS);
    assert!(b.run().is_saving());
    b.settle();
    assert_eq!(b.saves.len(), 1);
    assert!(b.is_saved() && !b.run().is_saving());
    b.set(b"two");
    b.end();
    // The save is on its way, so no other app may start.
    b.turn(0);
    assert!(b.run.is_some());
    assert_eq!(b.card.closed, 0);
    b.settle();
    assert!(b.run.is_none());
    assert_eq!((b.saves.len(), b.card.closed), (2, 1));
}

#[test]
fn an_app_that_changed_nothing_is_over_at_once() {
    let mut b = Bench::new();
    b.end();
    b.turn(0);
    assert!(b.run.is_none());
    assert_eq!((b.saves.len(), b.card.closed), (0, 1));
}

#[test]
fn after_an_opening_of_the_store_the_data_is_loaded_before_a_save() {
    let mut b = Bench::new();
    b.set(b"one");
    b.eject();
    b.turn(SAVE_QUIET_MS);
    b.set(b"two");
    b.turn(SAVE_QUIET_MS);
    assert!(!b.is_saved() && b.saves.is_empty(), "in memory");
    b.card.jobs.opened(CARD);
    b.turn(0);
    assert!(!b.run().is_saving(), "not before the load");
    b.settle();
    assert_eq!((b.loads, b.saves.len()), (1, 1));
    assert!(b.is_saved());
    // Also when nobody saw that it was away.
    b.set(b"three");
    b.eject();
    b.card.jobs.opened(CARD);
    b.now += SAVE_QUIET_MS;
    b.settle();
    assert_eq!((b.loads, b.saves.len()), (2, 2));
}

#[test]
fn a_save_that_was_under_way_when_the_card_went_does_not_count() {
    let mut b = Bench::new();
    b.set(b"one");
    b.turn(SAVE_QUIET_MS);
    assert!(b.run().is_saving());
    b.eject();
    b.turn(0);
    assert!(!b.run().is_saving());
    b.card.jobs.opened(CARD);
    b.settle();
    // One save, after the load.
    assert_eq!((b.loads, b.saves.len()), (1, 1));
    assert!(b.is_saved());
}

#[test]
fn another_card_gets_nothing() {
    let mut b = Bench::new();
    b.set(b"one");
    b.eject();
    b.turn(0);
    b.card.jobs.opened(OTHER);
    b.now += SAVE_QUIET_MS;
    b.settle();
    assert!(b.saves.is_empty() && !b.is_saved());
    b.run().called();
    let r = b.serve(call::ASSETS_READ, &asset());
    assert_eq!(r.unwrap().status, NO_CARD, "nor are its files the app's");
    b.eject();
    b.card.jobs.opened(CARD);
    b.settle();
    assert_eq!(b.saves.iter().map(|s| s.0).collect::<Vec<_>>(), [CARD]);
}

#[test]
fn nothing_is_saved_where_the_load_failed_or_found_damage() {
    for has in [Has::Damaged, Has::Broken] {
        let mut b = Bench::new();
        b.set(b"one");
        b.eject();
        b.card.jobs.opened(CARD);
        b.has = has;
        b.now += SAVE_QUIET_MS;
        b.settle();
        b.now += SAVE_QUIET_MS;
        b.settle();
        assert_eq!((b.loads, b.saves.len()), (1, 0), "asked once");
        // The next opening is another chance.
        b.eject();
        b.card.jobs.opened(CARD);
        b.has = Has::Table;
        b.settle();
        assert_eq!((b.loads, b.saves.len()), (2, 1));
        // The end does not wait for what cannot be.
        b.set(b"two");
        b.eject();
        b.card.jobs.opened(CARD);
        b.has = has;
        b.settle();
        b.end();
        b.settle();
        assert!(b.run.is_none());
        assert_eq!(b.saves.len(), 1);
    }
}

#[test]
fn damaged_data_at_the_start_is_never_touched() {
    let mut b = Bench::new();
    let (store, _) = b.card.jobs.store().unwrap();
    let data = DataState::Damaged;
    let saved = Some(Saved { data, store });
    b.run = Some(Running::new(id(), Perms::NONE, saved, 0));
    let args = [Value::Str(b"k"), Value::Str(b"v")];
    let failed = call::Status::Failed.code();
    assert_eq!(b.call(call::STORE_SET, &args), failed);
    b.eject();
    b.card.jobs.opened(CARD);
    b.now += SAVE_QUIET_MS;
    b.settle();
    b.end();
    b.settle();
    assert!(b.run.is_none() && b.saves.is_empty());
    assert_eq!(b.loads, 0);
}

#[test]
fn an_app_that_is_not_from_a_card_leaves_the_card_alone() {
    let mut b = Bench::new();
    b.run = Some(Running::new(id(), Perms::NONE, None, 0));
    assert_eq!(b.call(call::STORE_GET, &[Value::Str(b"k")]), NO_CARD);
    b.eject();
    b.card.jobs.opened(CARD);
    b.settle();
    assert_eq!(b.loads, 0);
    b.end();
    b.turn(0);
    assert!(b.run.is_none());
}

#[test]
fn the_card_comes_back_while_the_app_ends() {
    let mut b = Bench::new();
    b.set(b"one");
    b.eject();
    b.turn(0);
    b.card.jobs.opened(CARD);
    b.turn(0);
    b.end();
    b.turn(0);
    assert!(b.run.is_some(), "the load is on its way");
    b.settle();
    assert!(b.run.is_none());
    assert_eq!(b.saves.len(), 1);
}

#[test]
fn a_halt_while_the_data_is_loaded_again_loses_nothing() {
    // The load waits, or runs already.
    for runs in [false, true] {
        let mut b = Bench::new();
        b.set(b"one");
        b.eject();
        b.turn(0);
        b.card.jobs.opened(CARD);
        b.turn(0);
        let running = runs.then(|| b.card.jobs.next(true).expect("the load"));
        b.card.jobs.halt();
        b.end();
        b.turn(0);
        assert!(b.run.is_some() && b.saves.is_empty());
        if running.is_some() {
            assert!(b.card.jobs.halt_goes_on());
            let store = b.card.jobs.store().unwrap().0;
            b.card
                .jobs
                .finish(Ok(Answer::Loaded(Loaded::Nothing, store)));
        }
        b.settle();
        assert!(b.run.is_none(), "it is over");
        assert_eq!((b.saves.len(), b.told), (1, false));
        // Without the halt's leave nothing else starts.
        assert_eq!(b.card.ask(Request::Load(id())), Err(CardErr::Busy));
    }
}

#[test]
fn a_store_that_opens_during_a_halt_still_gets_the_last_changes() {
    let mut b = Bench::new();
    b.set(b"one");
    b.eject();
    b.turn(0);
    b.card.jobs.halt();
    b.card.jobs.opened(CARD);
    b.turn(0);
    b.end();
    b.settle();
    assert!(b.run.is_none());
    assert_eq!(b.saves.len(), 1);
}

#[test]
fn without_a_card_the_end_waits_for_nothing() {
    let mut b = Bench::new();
    b.set(b"one");
    b.turn(SAVE_QUIET_MS);
    b.eject();
    b.end();
    b.turn(0);
    assert!(b.run.is_none());
    assert_eq!(b.card.closed, 1);
    // The next app's data can be loaded, and nothing of the last one comes after it.
    b.card.jobs.opened(CARD);
    b.card.ask(Request::Load(id())).unwrap();
    assert!(b.work() && !b.work());
    assert!(b.saves.is_empty());
}

#[test]
fn a_card_that_does_not_answer_holds_up_the_next_app_for_a_time_only() {
    let mut b = Bench::new();
    b.set(b"one");
    b.end();
    b.turn(0);
    // The save has begun and hangs.
    b.card.jobs.next(true).unwrap();
    b.turn(100);
    b.turn(SAVE_WAIT_MS - 1);
    assert!(b.run.is_some());
    b.turn(1);
    assert!(b.run.is_none());
    assert_eq!(b.card.closed, 1);
    assert!(b.told);
}

#[test]
fn the_last_save_waits_for_a_backup() {
    let mut b = Bench::new();
    b.set(b"one");
    b.card.jobs.set_working(true);
    b.end();
    for _ in 0..100 {
        b.turn(SAVE_WAIT_MS);
        let now = b.now;
        assert!(b.run().next_due(now).is_some_and(|at| at <= now + 1000));
    }
    b.card.jobs.set_working(false);
    b.settle();
    assert_eq!(b.saves.len(), 1);
    assert!(b.run.is_none() && !b.told);
}

/// An hour of an app that changes something and reads an asset all the time.
fn an_hour(b: &mut Bench) {
    for i in 0..36_000u32 {
        b.set(&i.to_le_bytes());
        b.run().called();
        for _ in 0..3 {
            b.turn(0);
            b.work();
            b.turn(0);
            if b.serve(call::ASSETS_READ, &asset()).is_some() {
                break;
            }
        }
        b.turn(100);
    }
}

#[test]
fn an_app_costs_the_message_history_two_openings_at_most() {
    for bad in [
        &["load"][..],
        &["save"],
        &["asset"],
        &["load", "save", "asset"],
    ] {
        let mut b = Bench::new();
        b.bad = bad;
        if bad == ["load"] {
            // It has to be loaded again only after an opening.
            b.eject();
            b.card.jobs.opened(CARD);
        }
        an_hour(&mut b);
        assert_eq!(b.losses, LOSSES_MAX, "{bad:?}");
        let failed = call::Status::Failed.code();
        b.now += 1000;
        b.run().called();
        let asset = b.serve(call::ASSETS_READ, &asset());
        assert_eq!(asset.map(|r| r.status), Some(failed));
        // It goes on in memory, and the owner reads that the last changes are gone.
        assert!(!b.is_saved());
        b.end();
        b.settle();
        assert!(b.run.is_none() && b.told);
        assert_eq!(b.losses, LOSSES_MAX);
    }
    // On a good card all of it goes on.
    let mut b = Bench::new();
    an_hour(&mut b);
    assert!(b.saves.len() > 300 && b.losses == 0);
    b.end();
    b.settle();
    assert!(b.run.is_none() && !b.told);
}

#[test]
fn a_failure_that_nobody_waits_for_any_more_counts_too() {
    let mut b = Bench::new();
    for _ in 0..LOSSES_MAX {
        b.run().called();
        assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
        // The card takes longer than an app waits, and fails then.
        b.card.jobs.next(true).unwrap();
        b.turn(ASSET_WAIT_MS);
        assert_eq!(b.serve(call::ASSETS_READ, &asset()).unwrap().status, BUSY);
        b.card.jobs.lost();
        b.card.jobs.closed();
        b.card.jobs.opened(CARD);
        b.turn(0);
        b.settle();
    }
    b.run().called();
    assert!(b.serve(call::ASSETS_READ, &asset()).is_some());
}

#[test]
fn a_save_that_failed_is_not_tried_again_at_once_after_an_opening() {
    let mut b = Bench::new();
    b.set(b"one");
    b.turn(SAVE_QUIET_MS);
    b.bad = &["save"];
    b.settle();
    assert_eq!(b.losses, 1);
    b.bad = &[];
    b.turn(SAVE_RETRY_MS - 1);
    b.settle();
    assert!(b.saves.is_empty());
    b.turn(1);
    b.settle();
    assert_eq!(b.saves.len(), 1);
    assert!(b.is_saved());
}

#[test]
fn debug_output_has_only_lengths() {
    let mut reply = [104; 6];
    let mail = Mail {
        op: 1,
        request: &[104; 5],
        reply: &mut reply,
    };
    let shown = std::format!("{mail:?}");
    assert!(shown.contains('5') && shown.contains('6') && !shown.contains("104"));
    // An asset of ten bytes that has come and was not taken yet.
    let mut b = Bench::new();
    b.run().called();
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    b.work();
    b.turn(0);
    let shown = std::format!("{:?}", b.run());
    assert!(shown.contains("Some(Ok(10))"), "{shown}");
    assert!(!shown.contains("120, 120"), "{shown}");
}

#[test]
fn a_save_that_takes_too_long_is_cancelled_before_the_next() {
    let mut b = Bench::new();
    b.set(b"one");
    b.turn(SAVE_QUIET_MS);
    // It has begun and hangs.
    b.card.jobs.next(true).unwrap();
    b.turn(100);
    assert!(b.run().is_saving());
    b.turn(SAVE_WAIT_MS);
    for _ in 0..200 {
        b.turn(100);
    }
    assert!(b.run().is_saving(), "the next one");
    b.card.jobs.finish(Err(CardErr::Full));
    b.settle();
    assert_eq!(b.saves.len(), 1);
    assert!(b.is_saved());
}

#[test]
fn an_asset_keeps_the_call_open_until_the_card_answers() {
    let mut b = Bench::new();
    b.run().called();
    let now = b.now;
    assert!(b.run().due(now));
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    assert!(!b.run().due(now));
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None, "asked once");
    assert!(b.work() && !b.work());
    b.turn(0);
    assert!(b.run().due(now));
    let r = b.serve(call::ASSETS_READ, &asset()).unwrap();
    assert_eq!(r.status, OK);
    let got = Reader::new(&b.reply[..r.len]).value().unwrap();
    assert_eq!(got, Value::Str(b"xxxxxxxxxx"));
    assert!(!b.run().due(now + 60_000), "it is over");
}

#[test]
fn an_asset_that_takes_too_long_is_not_waited_for() {
    let mut b = Bench::new();
    b.run().called();
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    b.turn(ASSET_WAIT_MS);
    let now = b.now;
    assert!(b.run().due(now));
    assert_eq!(b.serve(call::ASSETS_READ, &asset()).unwrap().status, BUSY);
    assert!(!b.work(), "it was cancelled");
    // Its answer is not that of the next call.
    b.run().called();
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    b.turn(0);
    let now = b.now;
    assert!(!b.run().due(now));
    // Without a card there is an answer at once.
    b.eject();
    b.turn(0);
    assert_eq!(
        b.serve(call::ASSETS_READ, &asset()).unwrap().status,
        NO_CARD
    );
    b.run().called();
    assert_eq!(
        b.serve(call::ASSETS_READ, &asset()).unwrap().status,
        NO_CARD
    );
}

#[test]
fn an_app_that_asks_too_fast_waits_in_its_call() {
    let mut b = Bench::new();
    // Not a page, but it counts.
    let page = request(&[]);
    let mut waits = 0;
    for _ in 0..6 {
        b.run().called();
        while b.serve(call::UI_PAGE, &page).is_none() {
            waits += 1;
            let now = b.now;
            assert!(!b.run().due(now));
            assert_eq!(b.serve(call::UI_PAGE, &page), None, "not before its time");
            let at = b.run().next_due(now).unwrap();
            assert!(at > now && at <= now + 100);
            b.now = at;
            assert!(b.run().due(at));
        }
    }
    assert!((3..=6).contains(&waits), "{waits}");
}

#[test]
fn waiting_for_a_file_in_the_background_is_a_rest() {
    let mut b = left();
    let mut waits = 0;
    for _ in 0..10 {
        b.run().called();
        assert!(!b.run().rests(), "it has just asked");
        while b.serve(call::ASSETS_READ, &asset()).is_none() {
            if b.run().rests() {
                waits += 1;
                let now = b.now;
                b.now = b.run().next_due(now).unwrap();
                assert!(b.run().rests(), "until it is served");
            } else {
                b.settle();
            }
        }
        assert!(!b.run().rests());
    }
    assert!(waits > 5, "{waits}");
    // In front, and with any other call, the wait is the app's own time.
    let mut b = Bench::new();
    let mut waits = 0;
    for _ in 0..10 {
        b.run().called();
        while b.serve(call::ASSETS_READ, &asset()).is_none() {
            assert!(!b.run().rests());
            if b.run().open == Open::Asset {
                b.settle();
            } else {
                waits += 1;
                let now = b.now;
                b.now = b.run().next_due(now).unwrap();
            }
        }
    }
    assert!(waits > 5, "{waits}");
    let mut b = left();
    let page = request(&[]);
    for _ in 0..6 {
        b.run().called();
        while b.serve(call::UI_PAGE, &page).is_none() {
            assert!(!b.run().rests());
            let now = b.now;
            b.now = b.run().next_due(now).unwrap();
        }
    }
}

#[test]
fn a_dead_call_is_never_answered() {
    let mut b = Bench::new();
    b.run().called();
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    b.set_unsaved_and_end();
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    let now = b.now + 10 * ASSET_WAIT_MS;
    assert!(!b.run().due(now));
    b.run().called();
    assert_eq!(b.serve(call::NODE_INFO, &request(&[])), None);
}

impl Bench {
    /// Ends the app with something to save, so that the run is still there.
    fn set_unsaved_and_end(&mut self) {
        // Asked over the call that is open: only a broken app's thread could do that.
        self.set(b"one");
        self.end();
        self.turn(0);
    }
}

#[test]
fn letting_go_leaves_nothing_behind() {
    let mut b = Bench::new();
    b.set(b"one");
    b.turn(SAVE_QUIET_MS);
    b.run().called();
    assert_eq!(b.serve(call::ASSETS_READ, &asset()), None);
    b.run.take().unwrap().finish(&mut b.card);
    assert!(!b.work(), "all of it was cancelled");
    assert_eq!(b.card.closed, 1);
    // Also while the data is loaded again.
    let mut b = Bench::new();
    b.eject();
    b.card.jobs.opened(CARD);
    b.turn(0);
    b.run.take().unwrap().finish(&mut b.card);
    assert!(!b.work());
}

#[test]
fn answers_for_somebody_else_come_back() {
    let mut b = Bench::new();
    let t = b.card.ask(Request::Scan).unwrap();
    let done = (t, Ok(Answer::Apps(Vec::new(), false)));
    let now = b.now;
    assert!(b.run().answer(done, now).is_some_and(|d| d.0 == t));
}

// ---- sound --------------------------------------------------------------------------------------

/// `sound.play({{440, 100}})`.
fn play() -> Vec<u8> {
    let mut buf = vec![0; 64];
    let mut w = Writer::new(&mut buf);
    for v in [
        Value::Array(1),
        Value::Array(1),
        Value::Array(2),
        Value::Int(440),
        Value::Int(100),
    ] {
        w.value(v).unwrap();
    }
    w.written().to_vec()
}

/// An app whose first sound was served, and is not at the driver yet.
fn with_sound() -> Bench {
    let mut b = Bench::new();
    b.run = Some(Running::new(id(), Perms::SOUND, None, 0));
    b.run().called();
    let reply = b.serve(call::SOUND_PLAY, &play()).expect("an answer");
    assert_eq!(reply.status, OK);
    b
}

#[test]
fn what_an_app_plays_gets_to_the_driver_once() {
    let mut b = with_sound();
    assert!(matches!(b.run().take_sound(false), Some(SoundCmd::Play(_))));
    assert_eq!(b.run().take_sound(false), None);
}

#[test]
fn an_app_that_is_being_closed_plays_nothing() {
    // It is noticed after the call was served.
    let mut b = with_sound();
    assert_eq!(b.run().take_sound(true), None);
    assert_eq!(b.run().take_sound(false), None, "it does not come later");
    // To stop is no harm.
    assert_eq!(b.call(call::SOUND_STOP, &[]), OK);
    assert_eq!(b.run().take_sound(true), Some(SoundCmd::Stop));
    // The app has ended before anybody asked.
    let mut b = with_sound();
    b.end();
    assert_eq!(b.run().take_sound(false), None);
}

#[test]
fn a_play_that_is_put_off_is_dropped_with_the_app() {
    let mut b = with_sound();
    loop {
        b.run().called();
        if b.serve(call::SOUND_PLAY, &play()).is_none() {
            break;
        }
    }
    let _ = b.run().take_sound(false);
    let now = b.now;
    let at = b.run().next_due(now).expect("it waits");
    assert!(at > now && !b.run().due(now) && b.run().due(at));
    b.end();
    b.now = at;
    assert!(!b.run().due(at));
    assert_eq!(b.serve(call::SOUND_PLAY, &play()), None);
    assert_eq!(b.run().take_sound(false), None);
}

/// An app that may run in the background, with sound, and was left.
fn left() -> Bench {
    let mut b = Bench::new();
    let store = b.card.jobs.store().unwrap().0;
    let saved = Saved {
        data: DataState::loaded(None),
        store,
    };
    let perms = Perms::BACKGROUND.with(Perms::SOUND);
    b.run = Some(Running::new(id(), perms, Some(saved), 0));
    assert!(b.run().set_background(true));
    b
}

#[test]
fn an_app_in_the_background_is_served_and_saved_but_not_heard() {
    let mut b = left();
    assert!(b.run().in_background());
    assert_eq!(b.run().take_sound(false), Some(SoundCmd::Stop));
    b.run().called();
    let reply = b.serve(call::SOUND_PLAY, &play()).expect("an answer");
    assert_eq!(reply.status, BUSY);
    assert_eq!(b.run().take_sound(false), None);
    // For an hour it changes its data every second.
    for i in 0..3600u32 {
        b.set(&i.to_be_bytes());
        b.turn(1000);
        b.work();
        b.turn(0);
    }
    assert!((11..=13).contains(&b.saves.len()), "{}", b.saves.len());
    // Before a restart, and when the user is back: at once.
    for back in [false, true] {
        let n = b.saves.len();
        b.set(&[1, u8::from(back)]);
        assert!(!b.run().is_saved());
        if back {
            assert!(b.run().set_background(false));
        } else {
            b.run().save_now();
        }
        b.settle();
        assert!(b.run().is_saved());
        assert_eq!(b.saves.len(), n + 1);
    }
}

#[test]
fn an_app_without_the_permission_is_not_left() {
    let mut b = with_sound();
    assert!(!b.run().set_background(true) && !b.run().in_background());
    assert!(matches!(b.run().take_sound(false), Some(SoundCmd::Play(_))));
}

#[test]
fn an_app_that_ends_in_the_background_saves_what_is_left() {
    let mut b = left();
    b.set(b"1");
    b.settle();
    let n = b.saves.len();
    b.set(b"2");
    b.end();
    assert!(b.run.is_some());
    b.settle();
    assert!(b.run.is_none() && !b.told);
    assert_eq!((b.saves.len(), b.card.closed), (n + 1, 1));
}

#[test]
fn runs_are_told_apart() {
    let (mut a, mut b) = (left(), left());
    let (a, b) = (a.run().run(), b.run().run());
    assert_eq!(a.id, b.id);
    assert_ne!(a.number, b.number);
}
