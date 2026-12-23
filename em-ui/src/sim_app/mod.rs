//! Lua apps in the simulator: run with the real interpreter, drawn with the UI's font as on the
//! device. [`play`] runs one source without anything around it, `device` an app's folder with
//! all that the firmware does for it.

use std::string::{String, ToString};
use std::sync::Arc;
use std::vec::Vec;

use em_lua::gfx::{BYTES, Changed, Region};
use em_lua::host::{Event, Host, PresentErr, Wait};
use em_lua::std_run::{Options, Script, run};
use em_lua::vm::{End, Source, StopFlag};

use crate::app::app_page::draw_app_text;

#[cfg(feature = "apps")]
pub mod card;
#[cfg(feature = "apps")]
pub mod device;
#[cfg(all(test, feature = "apps"))]
mod tests;

/// The sample app's source.
pub const SAMPLE: &str = include_str!("bouncer.lua");

/// Plays events to an app and keeps the last picture it showed.
struct Screen {
    script: Script,
    picture: Vec<u8>,
}

impl Host for Screen {
    fn now_ms(&self) -> u64 {
        self.script.now_ms()
    }

    fn log(&mut self, text: &[u8]) {
        self.script.log(text);
    }

    fn wait(&mut self, until_ms: Option<u64>) -> Wait {
        self.script.wait(until_ms)
    }

    fn text(&mut self, pic: &mut [u8], x: i32, y: i32, s: &str, color: u16) -> Option<Region> {
        let r = draw_app_text(pic, x, y, s, color)?;
        Region::clip(r.x.into(), r.y.into(), r.w.into(), r.h.into())
    }

    fn present(&mut self, pic: &[u8], full: bool, changed: &Changed) -> Result<u32, PresentErr> {
        let sent = self.script.present(pic, full, changed)?;
        self.picture.copy_from_slice(pic);
        Ok(sent)
    }
}

/// Runs `source` with `events`, 100 ms apart. The last picture shown, and the app's end.
///
/// # Panics
///
/// When the app cannot be loaded.
pub fn play(source: &str, events: &[Event]) -> (Vec<u8>, End) {
    let stop = Arc::new(StopFlag::new());
    let mut script = Script::new(&stop);
    let times = (1..).map(|i| script.now + i * 100);
    script.events = times.zip(events.iter().copied()).collect();
    let host = Screen {
        script,
        picture: std::vec![0; BYTES],
    };
    let main = Source {
        name: "main.lua",
        text: source.as_bytes(),
    };
    let ran = run(&[main], &Options::default(), &stop, host).expect("the app loads");
    (ran.host.picture, ran.end)
}

/// The sample app after a few turns of the trackball.
pub fn sample_picture() -> Vec<u8> {
    play(SAMPLE, &[Event::Ball { dx: 5, dy: 3 }; 3]).0
}

/// The sample app's error after a click.
///
/// # Panics
///
/// When it ends in another way.
pub fn sample_error() -> String {
    match play(SAMPLE, &[Event::Click]).1 {
        End::Error(e) => e.to_string(),
        end => panic!("the sample app ended with {end:?}"),
    }
}
