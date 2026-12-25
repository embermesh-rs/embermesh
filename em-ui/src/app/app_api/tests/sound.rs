//! `sound.play` and `sound.stop`: the limits of a sequence, tables that are none, the permission, the
//! rate, and what is left for the driver.

use super::*;

fn bench() -> Bench {
    Bench::with(Perms::SOUND, DataState::loaded(None))
}

/// The request of `sound.play(notes)`.
fn request(notes: &[(i64, i64)]) -> Vec<u8> {
    let mut values = vec![Value::Array(1), Value::Array(notes.len() as u16)];
    for (hz, ms) in notes {
        values.extend([Value::Array(2), Value::Int(*hz), Value::Int(*ms)]);
    }
    enc(&values)
}

/// A call that is served once it is not too soon.
fn play(b: &mut Bench, request: &[u8]) -> Status {
    for _ in 0..2 {
        match b.raw(call::SOUND_PLAY, request) {
            Served::Done(a) => {
                let reply = if a.status == Status::Ok {
                    enc(&[Value::Bool(true)])
                } else {
                    Vec::new()
                };
                assert_eq!(b.reply[..a.len], reply[..]);
                return a.status;
            }
            Served::Again { at_ms, .. } => {
                assert!(at_ms > b.now && at_ms - b.now <= PLAY_COST_MS);
                b.now = at_ms;
            }
            other => panic!("not answered: {other:?}"),
        }
    }
    panic!("put off twice");
}

#[test]
fn notes_at_their_limits_get_to_the_driver() {
    for notes in [
        &[(440, 200)][..],
        &[(100, 10), (0, 2_000), (4_000, 2_000)],
        &[(0, 10)],
        &[(440, 312); NOTES_MAX],
        // Exactly the longest there may be.
        &[(440, 2_000); 5],
    ] {
        let mut b = bench();
        assert_eq!(b.api.take_sound(), None);
        assert_eq!(play(&mut b, &request(notes)), Status::Ok, "{notes:?}");
        let want: Notes = notes
            .iter()
            .map(|&(hz, ms)| Note {
                hz: hz as u16,
                ms: ms as u16,
            })
            .collect();
        assert_eq!(b.api.take_sound(), Some(SoundCmd::Play(want)));
        assert_eq!(b.api.take_sound(), None, "once");
    }
}

#[test]
fn notes_beyond_their_limits_are_bad_arguments() {
    let mut longer = vec![(440, 2_000); 5];
    longer.push((0, 10));
    for notes in [
        &[][..],
        &[(440, 10); NOTES_MAX + 1],
        &[(1, 100)],
        &[(99, 100)],
        &[(4_001, 100)],
        &[(-440, 100)],
        &[(440, 0)],
        &[(440, 9)],
        &[(440, 2_001)],
        &[(0, 9)],
        &[(0, 2_001)],
        &[(440, -100)],
        // Would be 440 Hz and 100 ms in 16 bits, or in 32.
        &[(65_536 + 440, 100)],
        &[(440, 65_536 + 100)],
        &[((1 << 32) + 440, 100)],
        &[(i64::MIN, 100)],
        &[(440, i64::MAX)],
        // The last one is as wrong as the first.
        &[(440, 100), (440, 100), (99, 100)],
        &longer,
    ] {
        let mut b = bench();
        let status = play(&mut b, &request(notes));
        assert_eq!(status, Status::BadArgument, "{notes:?}");
        assert_eq!(b.api.take_sound(), None, "{notes:?}");
    }
}

#[test]
fn what_is_no_list_of_notes_is_a_bad_argument() {
    use Value::{Array, Bool, Int, Map, Nil};
    let good = request(&[(440, 100), (0, 100)]);
    let mut bad: Vec<Vec<u8>> = [
        &[][..],
        &[Nil],
        &[Array(0)],
        &[Array(1)],
        &[Array(1), Nil],
        &[Array(1), Int(440)],
        &[Array(1), S(b"440")],
        &[Array(1), Map(0)],
        &[Array(1), Array(1), Int(440)],
        // The notes without the list around them.
        &[Array(1), Array(2), Int(440), Int(100)],
        &[Array(2), Int(440), Int(100)],
        &[Array(1), Array(1), Array(0)],
        &[Array(1), Array(1), Array(1), Int(440)],
        &[Array(1), Array(1), Array(3), Int(440), Int(100), Int(1)],
        &[Array(1), Array(1), Map(2)],
        &[Array(1), Array(1), Array(2), Int(440), Nil],
        &[Array(1), Array(1), Array(2), S(b"440"), S(b"100")],
        &[Array(1), Array(1), Array(2), Bool(true), Int(100)],
        &[Array(1), Array(1), Array(2), Array(0), Int(100)],
        // A second argument.
        &[Array(2), Array(1), Array(2), Int(440), Int(100), Nil],
        &[Array(1), Array(1), Array(2), Int(440), Int(100), Nil],
        // Says that it has more than it has.
        &[Array(1), Array(2), Array(2), Int(440), Int(100)],
        &[Array(1), Array(u16::MAX)],
        &[Array(u16::MAX)],
    ]
    .iter()
    .map(|values| enc(values))
    .collect();
    // Cut off anywhere.
    bad.extend((0..good.len()).map(|n| good[..n].to_vec()));
    // The fullest request there is.
    let mut full = request(&[(440, 10); 400]);
    full.resize(REQUEST_MAX, 0);
    bad.extend([full, vec![0xFF; REQUEST_MAX], vec![0; REQUEST_MAX]]);
    for request in &bad {
        let mut b = bench();
        assert_eq!(play(&mut b, request), Status::BadArgument, "{request:?}");
        assert_eq!(b.api.take_sound(), None);
    }
    let mut b = bench();
    assert_eq!(play(&mut b, &vec![0; REQUEST_MAX + 1]), Status::TooBig);
}

#[test]
fn without_the_permission_nothing_is_played_or_stopped() {
    let mut b = Bench::with(Perms::ALL.added(Perms::SOUND), DataState::loaded(None));
    let denied = Served::Done(Answer::without_reply(Status::Denied));
    // Nor is it ever put off.
    for _ in 0..20 {
        assert_eq!(b.raw(call::SOUND_PLAY, &request(&[(440, 100)])), denied);
        assert_eq!(b.raw(call::SOUND_STOP, &array(&[])), denied);
    }
    assert_eq!(b.api.take_sound(), None);
}

#[test]
fn the_newest_command_takes_the_place_of_the_last() {
    let mut b = bench();
    assert_eq!(play(&mut b, &request(&[(440, 100)])), Status::Ok);
    assert_eq!(play(&mut b, &request(&[(880, 100)])), Status::Ok);
    let Some(SoundCmd::Play(notes)) = b.api.take_sound() else {
        panic!("nothing to play");
    };
    assert_eq!(notes[..], [Note { hz: 880, ms: 100 }]);

    assert_eq!(play(&mut b, &request(&[(440, 100)])), Status::Ok);
    assert_eq!(b.call(call::SOUND_STOP, &[]), ok(Value::Bool(true)));
    assert_eq!(b.api.take_sound(), Some(SoundCmd::Stop));
    // Also when nothing plays that it knows of.
    assert_eq!(b.call(call::SOUND_STOP, &[]), ok(Value::Bool(true)));
    assert_eq!(b.api.take_sound(), Some(SoundCmd::Stop));

    // One that is refused leaves the one before it.
    assert_eq!(play(&mut b, &request(&[(440, 100)])), Status::Ok);
    assert_eq!(play(&mut b, &request(&[(1, 1)])), Status::BadArgument);
    let bad = b.call(call::SOUND_STOP, &[Value::Nil]);
    assert_eq!(bad, no(Status::BadArgument));
    assert!(matches!(b.api.take_sound(), Some(SoundCmd::Play(_))));
}

#[test]
fn an_app_that_plays_all_the_time_waits() {
    // Refused ones count the same.
    for (notes, status) in [
        (&[(440, 10)][..], Status::Ok),
        (&[(1, 1)], Status::BadArgument),
    ] {
        let mut b = bench();
        let request = request(notes);
        let start = b.now;
        let mut served = 0;
        while b.now < start + 10_000 {
            match b.raw(call::SOUND_PLAY, &request) {
                Served::Done(a) => {
                    assert_eq!(a.status, status);
                    served += 1;
                }
                Served::Again { at_ms, .. } => {
                    assert!(at_ms > b.now && at_ms - b.now <= PLAY_COST_MS);
                    // What waits has not got to the driver.
                    let _ = b.api.take_sound();
                    let again = Served::Again { at_ms, rest: false };
                    assert_eq!(b.raw(call::SOUND_PLAY, &request), again);
                    assert_eq!(b.api.take_sound(), None);
                    // A stop never waits, and costs nothing.
                    assert_eq!(b.call(call::SOUND_STOP, &[]), ok(Value::Bool(true)));
                    b.now = at_ms;
                }
                other => panic!("{other:?}"),
            }
        }
        let steady = 10_000 / PLAY_COST_MS;
        assert_eq!(served, steady + PLAY_BURST_MS / PLAY_COST_MS - 1);
    }
}

#[test]
fn nothing_is_played_after_the_end() {
    let mut b = bench();
    assert_eq!(play(&mut b, &request(&[(440, 100)])), Status::Ok);
    b.api.end();
    assert_eq!(b.api.take_sound(), None);
    b.now += 10_000;
    let late = b.raw(call::SOUND_PLAY, &request(&[(440, 100)]));
    assert_eq!(late, Served::Drop);
    assert_eq!(b.api.take_sound(), None);
}
