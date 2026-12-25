//! An app that the user has left: what it gets and what it does not, and how often it is saved.

use super::*;

const BACK: Perms = Perms::ALL;

fn left() -> Bench {
    let mut b = Bench::with(BACK, DataState::loaded(None));
    assert!(b.api.set_background(true));
    b
}

fn ask(b: &mut Bench) -> (Status, Vec<u8>) {
    b.call(call::SEND_ASK, &[S(b"#0"), S(b"hello")])
}

/// `sound.play({{440, 200}})`.
fn notes() -> Vec<u8> {
    let note = [Value::Array(2), Value::Int(440), Value::Int(200)];
    [enc(&[Value::Array(1), Value::Array(1)]), enc(&note)].concat()
}

fn play(b: &mut Bench) -> Status {
    loop {
        match b.raw(call::SOUND_PLAY, &notes()) {
            Served::Done(a) => return a.status,
            Served::Again { at_ms, .. } => b.now = at_ms,
            other => panic!("not answered: {other:?}"),
        }
    }
}

#[test]
fn only_an_app_that_was_allowed_can_be_left() {
    let without = Perms::ALL.added(Perms::BACKGROUND);
    assert!(!without.has(Perms::BACKGROUND) && without.has(Perms::SOUND));
    let mut b = Bench::with(without, DataState::loaded(None));
    assert!(!b.api.set_background(true));
    assert!(!b.api.in_background());
    assert_eq!(play(&mut b), Status::Ok, "nothing has changed");

    let mut b = left();
    assert!(b.api.in_background());
    assert!(b.api.set_background(false) && !b.api.in_background());
    b.api.end();
    assert!(!b.api.set_background(true), "it is over");
}

#[test]
fn it_plays_nothing_and_asks_nothing() {
    let mut b = left();
    let _ = b.api.take_sound();
    assert_eq!(play(&mut b), Status::Busy);
    assert_eq!(ask(&mut b), no(Status::Busy));
    assert!(b.api.take_prompt().is_none() && !b.api.is_asking());
    // Stopping what does not play is no error, and nothing for the driver.
    assert_eq!(b.call(call::SOUND_STOP, &[]).0, Status::Ok);
    assert_eq!(b.api.take_sound(), None);
    // It tells nothing about chats: one that does not exist gets the same answer.
    let nobody = b.call(call::SEND_ASK, &[S(b"@000000000000"), S(b"hello")]);
    assert_eq!(nobody, no(Status::Busy));

    // Back in front, all of it works.
    assert!(b.api.set_background(false));
    assert_eq!(b.api.take_sound(), None);
    assert_eq!(play(&mut b), Status::Ok);
    assert!(matches!(b.api.take_sound(), Some(SoundCmd::Play(_))));
    b.now += 60_000;
    let _ = ask(&mut b);
    assert!(b.api.take_prompt().is_some() && b.api.is_asking());
}

#[test]
fn without_the_permission_it_is_denied_and_not_busy() {
    let mut b = Bench::with(Perms::BACKGROUND, DataState::loaded(None));
    assert!(b.api.set_background(true));
    assert_eq!(b.api.take_sound(), None, "there is nothing to stop");
    assert_eq!(play(&mut b), Status::Denied);
    assert_eq!(ask(&mut b), no(Status::Denied));
}

#[test]
fn leaving_stops_the_sound_also_one_that_has_not_begun() {
    let mut b = Bench::with(BACK, DataState::loaded(None));
    assert_eq!(play(&mut b), Status::Ok);
    assert!(b.api.set_background(true));
    assert_eq!(b.api.take_sound(), Some(SoundCmd::Stop));
    assert_eq!(b.api.take_sound(), None);
    // Saying it again changes nothing.
    assert!(b.api.set_background(true));
    assert_eq!(b.api.take_sound(), None);
}

#[test]
fn an_app_with_an_open_request_stays_in_front() {
    let mut b = Bench::with(BACK, DataState::loaded(None));
    let _ = ask(&mut b);
    for _ in 0..2 {
        // The first time the page is not even up.
        assert!(b.api.is_asking());
        assert!(!b.api.set_background(true) && !b.api.in_background());
        let _ = b.api.take_prompt();
    }
    let end = crate::screens::sendpage::PromptEnd::Cancelled;
    assert!(b.api.prompt_ended(end, b.now).is_some());
    assert!(b.api.set_background(true));
}

#[test]
fn the_rest_works_and_reading_files_costs_more() {
    let mut b = left();
    assert_eq!(b.set(b"k", b"v"), Status::Ok);
    assert_eq!(b.get(b"k"), ok(S(b"v")));
    for op in [
        call::NODE_INFO,
        call::CONTACTS_LIST,
        call::CHANNELS_LIST,
        call::LOCATION_GET,
    ] {
        let status = b.call(op, &[]).0;
        assert!(!matches!(status, Status::Busy | Status::Denied), "{op}");
    }
    // The time between two reads of the same size.
    let gap = |b: &mut Bench| {
        let args = [S(b"A.BIN"), Value::Int(0), Value::Int(4096)];
        let (mut last, mut gap) = (b.now, 0);
        for _ in 0..20 {
            let r = b.read(&args);
            let failed = b
                .api
                .asset_done(r.ticket, Err(AssetErr::NotFound), &mut b.reply);
            assert!(failed.is_some());
            gap = b.now - core::mem::replace(&mut last, b.now);
        }
        gap
    };
    let mut front = Bench::with(BACK, DataState::loaded(None));
    let (back, front) = (gap(&mut b), gap(&mut front));
    assert!(
        front > 0 && back == front * BACK_ASSET_FACTOR,
        "{front} {back}"
    );
}

/// The times of the saves of an app that writes every second for an hour.
fn writes_for_an_hour(b: &mut Bench) -> Vec<u64> {
    let mut saves = Vec::new();
    for i in 0..3600u32 {
        b.now = T + u64::from(i) * 1000;
        b.set(b"k", &i.to_be_bytes());
        if let Some(s) = b.api.take_save(b.now) {
            saves.push(b.now);
            b.api.save_done(s.ticket, true, b.now);
        }
    }
    saves
}

#[test]
fn an_app_that_writes_all_day_is_saved_every_five_minutes() {
    let saves = writes_for_an_hour(&mut left());
    assert!((11..=13).contains(&saves.len()), "{}", saves.len());
    for w in saves.windows(2) {
        assert!(w[1] - w[0] >= BACK_SAVE_MS, "{w:?}");
    }
    let mut front = Bench::with(BACK, DataState::loaded(None));
    assert!(writes_for_an_hour(&mut front).len() > 100);
}

#[test]
fn a_save_that_only_waits_for_its_time_wakes_nobody() {
    let mut b = left();
    b.set(b"k", b"1");
    let s = b.api.take_save(T + SAVE_LATEST_MS).expect("the first");
    let began = T + SAVE_LATEST_MS;
    b.api.save_done(s.ticket, true, began);
    b.now = began + 1000;
    b.set(b"k", b"2");
    let next = began + BACK_SAVE_MS;
    assert_eq!(b.api.next_due(b.now), Some(next));
    assert_eq!(b.api.take_save(next - 1), None);
    assert!(b.api.take_save(next).is_some());
}

#[test]
fn leaving_returning_a_restart_and_the_end_save_at_once() {
    let mut b = Bench::with(BACK, DataState::loaded(None));
    let mut now = T;
    let mut change = |b: &mut Bench, how: &mut dyn FnMut(&mut AppApi)| {
        now += 10;
        b.now = now;
        b.set(b"k", &now.to_be_bytes());
        assert!(b.api.take_save(b.now).is_none(), "it has not rested");
        how(&mut b.api);
        assert_eq!(b.api.next_due(b.now), Some(b.now));
        let s = b.api.take_save(b.now).expect("at once");
        assert!(b.api.take_save(b.now).is_none(), "once");
        b.api.save_done(s.ticket, true, b.now);
        assert_eq!(b.api.next_due(b.now), None, "all of it is saved");
        now = b.now;
    };
    change(&mut b, &mut |a| assert!(a.set_background(true)));
    change(&mut b, &mut |a| a.save_now());
    change(&mut b, &mut |a| assert!(a.set_background(false)));
    change(&mut b, &mut |a| assert!(a.set_background(true)));
    change(&mut b, &mut AppApi::end);

    // With nothing to save it is forgotten, and does not hurry the next change.
    let mut b = left();
    assert_eq!(b.api.take_save(T), None);
    b.set(b"k", b"1");
    assert_eq!(b.api.take_save(b.now), None);

    // A card that is gone, or a save under way, still comes first.
    let mut b = left();
    b.set(b"k", b"1");
    b.api.card_gone();
    b.api.save_now();
    assert_eq!((b.api.take_save(T), b.api.next_due(T)), (None, None));
    b.api.card_back(CARD);
    let s = b.api.take_save(b.now).expect("now it can be");
    b.set(b"k", b"2");
    b.api.save_now();
    assert_eq!(b.api.take_save(b.now), None);
    b.api.save_done(s.ticket, true, b.now);
    assert!(b.api.take_save(b.now).is_some());
}

#[test]
fn the_five_minutes_count_from_a_save_that_worked() {
    let mut b = left();
    b.set(b"k", b"1");
    // The card fails, then answers late.
    let mut now = T + SAVE_LATEST_MS;
    for _ in 0..3 {
        let s = b.api.take_save(now).expect("due");
        b.api.save_done(s.ticket, false, now);
        assert_eq!(b.api.take_save(now + SAVE_RETRY_MS - 1), None);
        now += SAVE_RETRY_MS;
    }
    let s = b.api.take_save(now).expect("tried again");
    let done = now + 700;
    b.api.save_done(s.ticket, true, done);
    b.now = done + 10;
    b.set(b"k", b"2");
    assert_eq!(b.api.take_save(done + BACK_SAVE_MS - 1), None);
    assert!(b.api.take_save(done + BACK_SAVE_MS).is_some());
}

#[test]
fn a_save_that_is_wanted_stays_wanted_when_the_card_fails() {
    // It was saved a moment ago, so that nothing but the wish makes it due.
    let saved = || {
        let mut b = left();
        b.set(b"k", b"1");
        let s = b.api.take_save(T + SAVE_LATEST_MS).expect("due");
        b.api.save_done(s.ticket, true, T + SAVE_LATEST_MS);
        b.now = T + SAVE_LATEST_MS + 10;
        b.set(b"k", b"2");
        b.api.save_now();
        b
    };
    let mut b = saved();
    let mut now = b.now;
    for _ in 0..3 {
        let s = b.api.take_save(now).expect("at once");
        b.api.save_done(s.ticket, false, now);
        assert_eq!(b.api.next_due(now), Some(now + SAVE_RETRY_MS));
        assert_eq!(b.api.take_save(now + SAVE_RETRY_MS - 1), None);
        now += SAVE_RETRY_MS;
    }
    // Asked for once more, it does not wait.
    let s = b.api.take_save(now).expect("tried again");
    b.api.save_done(s.ticket, false, now);
    b.api.save_now();
    let s = b.api.take_save(now + 1).expect("at once");
    b.api.save_done(s.ticket, true, now + 1);
    assert!(b.api.is_saved());

    // No answer, and a store that was opened again meanwhile.
    let mut b = saved();
    let s = b.api.take_save(b.now).expect("at once");
    b.api.save_began(s.ticket, b.now);
    let late = b.now + SAVE_WAIT_MS;
    assert_eq!(b.api.take_save(late), None);
    assert!(b.api.take_save(late + SAVE_RETRY_MS).is_some());
    let mut b = saved();
    assert!(b.api.take_save(b.now).is_some());
    b.api.card_gone();
    b.api.card_back(CARD);
    assert!(b.api.take_save(b.now).is_some());
}

#[test]
fn one_answer_says_what_the_app_may_do() {
    for perms in [Perms::NONE, Perms::BACKGROUND, Perms::FULLSCREEN, BACK] {
        let mut b = Bench::with(perms, DataState::loaded(None));
        let shown = b.api.shown();
        assert_eq!(shown.run.number, b.api.run());
        assert_eq!(shown.fullscreen, perms.has(Perms::FULLSCREEN));
        assert_eq!(shown.background, perms.has(Perms::BACKGROUND));
        assert_eq!(b.api.set_background(true), shown.background);
    }
}

#[test]
fn runs_have_numbers_of_their_own() {
    let (a, b) = (left(), left());
    assert_ne!(a.api.run(), b.api.run());
}
