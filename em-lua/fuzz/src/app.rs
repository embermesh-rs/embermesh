//! Runs any bytes as an app. The first two bytes choose the block, the stack, the permission and
//! the events; a NUL byte splits the rest into `main.lua` and `b.lua`.
//!
//! What would be a finding: a memory error (AddressSanitizer), undefined behaviour in C, a failed
//! check inside Lua or of the memory block, a panic, an app that does not end after its stop, and
//! any call to the host after it.
#![no_main]

use std::sync::Arc;
use std::time::Duration;

use em_lua::host::{Event, Phase, PresentErr};
use em_lua::std_run::{Options, Script, run};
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
    ]
    .into();
    if let Ok(ran) = run(&src, &options, &stop, host) {
        // By the clock: one call may have been on its way. By the app's own thread: none.
        let on_the_way = u32::from(ran.stopped_in.is_some());
        assert!(ran.host.calls_after_stop <= on_the_way);
    }
});
