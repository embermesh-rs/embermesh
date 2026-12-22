//! Runs any bytes as an app. The first two bytes choose the block, the stack, the permission, the
//! events and the firmware's answers; NUL bytes split the rest into `main.lua`, `b.lua` and answers.
//! An answer is a status, a length (2) and so many bytes; behind those of the input come random ones.
//!
//! What would be a finding: a memory error (AddressSanitizer), undefined behaviour in C, a failed
//! check inside Lua or of the memory block, a panic, an app that does not end after its stop, and
//! any call to the host after it.
#![no_main]

use std::sync::Arc;
use std::time::Duration;

use em_lua::host::{Event, Phase, PresentErr};
use em_lua::std_run::{Answer, Options, Script, run, run_serving};
use em_lua::vm::{Permissions, Source, StopFlag};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&[how, more], text)) = data.split_first_chunk::<2>() else {
        return;
    };
    let (main, b) = match text.iter().position(|&b| b == 0) {
        Some(at) => (&text[..at], &text[at + 1..]),
        None => (text, &[][..]),
    };
    let (b, mut given) = match b.iter().position(|&b| b == 0) {
        Some(at) => (&b[..at], &b[at + 1..]),
        None => (b, &[][..]),
    };
    let src = [("main.lua", main), ("b.lua", b)].map(|(name, text)| Source { name, text });
    let options = Options {
        block: [64, 128, 256, 1024][usize::from(how & 3)] * 1024,
        // Sanitised frames are several times larger than those of the device.
        stack: [64, 128, 256, 768][usize::from(how >> 2 & 3)] * 1024,
        permissions: Permissions {
            fullscreen: how & 16 == 0,
        },
        picture: how & 32 == 0,
        fuel: Some(50),
        limit: Duration::from_millis(200),
        seed: more.into(),
    };
    let stop = Arc::new(StopFlag::new());
    let mut host = Script::new(&stop);
    if how & 64 != 0 {
        host.stop_in_call = Some(u32::from(more % 16) + 1);
    }
    host.refuse = [PresentErr::Screen].into();
    host.events = [
        (1005, Event::Key(more)),
        (1010, Event::Redraw),
        (1020, Event::Ball { dx: -1, dy: 127 }),
        (
            1021,
            Event::Touch {
                x: 319,
                y: 65535,
                phase: Phase::Up,
            },
        ),
        (1100, Event::Click),
        (1100, Event::News),
        (1100, Event::Answer { code: more % 5 }),
    ]
    .into();
    // Pages are numbered from 1.
    for (page, item) in [(1, 1), (1, 2), (2, 254), (2, 255), (3, 3), (3, 4), (4, 1), (5, 255)] {
        let arg = u16::from(more % 3);
        host.events.push_back((1200, Event::Ui { page, item, arg }));
    }
    while let Some((&[status, a, b], rest)) = given.split_first_chunk::<3>() {
        let len = usize::from(u16::from_le_bytes([a, b]));
        let mut answer = Answer::new(status, &rest[..len.min(rest.len())]);
        answer.reply.len = len;
        host.answers.push_back(answer);
        given = rest.get(len..).unwrap_or_default();
    }
    // Nothing but the input decides, so that a crash comes again.
    let mut state = data
        .iter()
        .fold(u64::from(more) + 1, |s, &b| (s ^ u64::from(b)).wrapping_mul(0x100_0000_01B3))
        | 1;
    let mut below = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 16) as usize % n.max(1)
    };
    for _ in 0..12 {
        host.answers.push_back(match below(3) {
            0 => Answer::new(0, &[2]),
            _ => Answer::random(&mut below),
        });
    }
    host.answers_again = true;
    let ran = if how & 128 == 0 {
        run_serving(&src, &options, &stop, host)
    } else {
        run(&src, &options, &stop, host)
    };
    if let Ok(ran) = ran {
        // By the clock: one call may have been on its way. By the app's own thread: none.
        let on_the_way = u32::from(ran.stopped_in.is_some());
        assert!(ran.host.calls_after_stop <= on_the_way);
    }
});
