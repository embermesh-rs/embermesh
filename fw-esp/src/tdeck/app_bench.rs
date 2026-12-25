//! Bench builds only (feature `lua-bench`, never in an image for use): `lua ...` lines on the USB
//! console open the built-in test apps, stop them and report figures.
//!
//! Some of the apps ask to send a message, and `lua click` or `lua key` can answer "Send". Nothing goes
//! out: this image never transmits ([`em_radio::TX_LOCKED`]). The port refuses every frame, and the
//! node's `get radio.active` counts them. The apps' names on the screen begin with "TX off". Should an
//! image be built without that lock, no `lua` line gives an input while the user is asked.
//!
//! | line | does |
//! |---|---|
//! | `lua list` | the built-in apps |
//! | `lua open <app> [KiB]` | opens one, as if the user had allowed it everything |
//! | `lua deny <app>` | opens one that may do nothing that needs the user's permission |
//! | `lua hold` | what holding the trackball for two seconds does: raises the same signal |
//! | `lua kill <app or all> <n>` | `n` times: opens it and deletes its thread at a random moment without telling the app |
//! | `lua key <character>`, `lua click`, `lua ball <dx> <dy>`, `lua touch <x> <y>` | an input event; the touch is a tap that goes the way of a real one |
//! | `lua stat` | memory, the arbiter's state and the stacks' lowest marks |
//! | `lua check` | how long the page about a message takes to look whether the contacts and channels still say the same, as they are and as for [`FULL`] contacts |
//! | `lua times` | logs the longest times since the last report ([`super::app_times`]); so does the end of an app |
//! | `lua sound play <Hz> <ms> <level> [watch or stall]` | one tone at level 0 (off) to 3, which stays set. It is played as in every image; the log says whether the hardware was idle at the end, and the free internal memory before, during and after. `watch` looks every 0.5 ms and says when the hardware ended it, `stall` too, and holds up the main thread until then |
//! | `lua sound seq <level> <Hz>:<ms> ... [watch or stall]` | a sequence, the same way, each tone by itself; 0 Hz is a pause |
//! | `lua sound stop` | stops it, and logs how long [`super::sound::silence`] took. Done by the UI task, so only while no app is open |
//! | `lua sound cut <count>` | plays a tone and silences it at a random point, that many times: how often the DMA channel came to rest, the longest time that took, and the free internal memory before and after. Done by the UI task, as `stop`; the screen stands still meanwhile |
//! | `lua sound stat` | the level, whether the hardware is held, whether it was given up, and the free internal memory |
//! | `lua reset` | forgets the lowest mark of the app's stack |

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicUsize, Ordering};

use em_app::ui_bridge::UI_BRIDGE;
use em_lua::vm::{End, Permissions};
use em_ui::app::app_api::{Note, Notes};
use em_ui::model::{ConvId, UiNode as _};
use em_ui::screens::sendpage::draft;
use em_ui::{InputEvent, Key};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use esp_alloc::MemoryCapability;
use log::{info, warn};
use meshcore::rng::Rng as _;

use super::apps::{self, Closed, OpenRequest, Session, internal_free};
use super::input;
use super::sound::{self, bench::Mode};
use crate::pure::app_tone;

/// A built-in app: its name, the start of its source, and what follows how often.
struct Script {
    name: &'static str,
    text: &'static str,
    /// Repeated before and after `text`, to make sources too deep to write down.
    nested: Option<(&'static str, &'static str, usize)>,
}

macro_rules! scripts {
    ($($name:literal),* $(,)?) => {
        &[
            $(Script {
                name: $name,
                text: include_str!(concat!("app_scripts/", $name, ".lua")),
                nested: None,
            },)*
            deep("parsefn", "return function() ", " end"),
            deep("parsebrackets", "return (", ")"),
            deep("parsetable", "return {", "}"),
            deep("parsecall", "return f(function() ", " end)"),
            deep("parseblock", "do local x <const> = 1 ", " end"),
        ]
    };
}

/// A source that nests `open` until the parser refuses it.
const fn deep(name: &'static str, open: &'static str, close: &'static str) -> Script {
    Script {
        name,
        text: "",
        nested: Some((open, close, 250)),
    }
}

/// The built-in apps.
const SCRIPTS: &[Script] = scripts![
    "hello",
    "quiet",
    "error",
    "loop",
    "pcall",
    "print",
    "present",
    "dots",
    "timers",
    "busytimer",
    "handler",
    "handlers",
    "pattern",
    "bigprint",
    "callself",
    "format",
    "gsubs",
    "leaves",
    "unpack",
    "sort",
    "badsort",
    "fullheap",
    "collect",
    "gc",
    "spoof",
    "pages",
    "dialogs",
    "calls",
    "flood",
    "ask",
    "askpic",
    "askloop",
    "askend",
    "askagain",
    "news",
];

impl Script {
    fn request(&self, block_kib: u16, fullscreen: bool) -> OpenRequest {
        let mut text = String::new();
        if let Some((open, close, n)) = self.nested {
            // An expression after `return` nests without a second `return`.
            let (first, more) = match open.strip_prefix("return ") {
                Some(rest) if !rest.contains("function") => ("return ", rest),
                _ => ("", open),
            };
            text.push_str(first);
            for _ in 0..n {
                text.push_str(more);
            }
            for _ in 0..n {
                text.push_str(close);
            }
        } else {
            text.push_str(self.text);
        }
        let mut name = heapless::String::new();
        // The names above are short.
        let _ = name.push_str(self.name);
        OpenRequest {
            name,
            label: self.name,
            from_card: false,
            files: Vec::from([("main.lua".into(), text.into_bytes())]),
            block_kib,
            permissions: Permissions { fullscreen },
        }
    }
}

/// Where the keys went since the last `lua reset`: to the app, to the UI, to nobody. Only counted:
/// a key is text.
static KEYS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

fn count(to: usize, ev: &InputEvent) {
    if matches!(ev, InputEvent::Key(_)) {
        KEYS[to].fetch_add(1, Ordering::Relaxed);
    }
}

/// The app was sent this input.
pub(super) fn to_app(ev: &InputEvent) {
    count(0, ev);
}

/// The UI acted on this input.
pub(super) fn to_ui(ev: &InputEvent) {
    count(1, ev);
}

/// Nobody got this input.
pub(super) fn dropped(events: impl IntoIterator<Item = InputEvent>) {
    events.into_iter().for_each(|ev| count(2, &ev));
}

/// `lua kill`: which app (`None`: all in turn) and how often.
static KILL: Signal<CriticalSectionRawMutex, (Option<usize>, u32)> = Signal::new();
/// `lua sound stop`.
static HUSH: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// `lua sound cut`: how often.
static CUT: Signal<CriticalSectionRawMutex, u32> = Signal::new();
/// The least stack an app left since the last `lua reset`, bytes.
static LEAST_LEFT: AtomicUsize = AtomicUsize::new(usize::MAX);

fn external_free() -> usize {
    esp_alloc::HEAP.free_caps(MemoryCapability::External.into())
}

/// Notes and logs an app's figures after it is closed. The text of an error of an app from the card can
/// hold what the app has read, so it is left out.
pub(super) fn note(closed: &Closed, from_card: bool) {
    let end = match &closed.end {
        Some(End::Error(_)) if from_card => "an error",
        Some(End::Error(text)) => text.as_str(),
        Some(End::Finished) => "finished",
        Some(End::Stopped) => "stopped",
        Some(End::NoMemory) => "no memory",
        None => "none",
    };
    let left = closed.stack_left.unwrap_or(usize::MAX);
    let least = LEAST_LEFT.fetch_min(left, Ordering::Relaxed).min(left);
    info!(
        "bench: end: {end}, forced {}, stack left {left} (least {least}), internal {} external {}",
        closed.forced,
        internal_free(),
        external_free()
    );
    super::app_times::report();
}

/// The UI task's turn: does what `lua sound stop`, `lua sound cut` and `lua kill` asked for.
pub(super) async fn turn() {
    if HUSH.try_take().is_some() {
        sound::bench::time_silence().await;
    }
    if let Some(rounds) = CUT.try_take() {
        sound::bench::cut(rounds).await;
    }
    let Some((which, rounds)) = KILL.try_take() else {
        return;
    };
    let before = (internal_free(), external_free());
    let (mut done, mut ended, mut low, mut least) = (0, 0, usize::MAX, usize::MAX);
    for i in 0..rounds {
        let script = &SCRIPTS[which.unwrap_or(i as usize % SCRIPTS.len())];
        let session = match Session::open(script.request(0, true)).await {
            Ok(s) => s,
            Err(e) => {
                warn!("bench: round {i} did not open: {e:?}");
                break;
            }
        };
        let mut random = [0; 2];
        crate::RNG.rng().fill_bytes(&mut random);
        Timer::after_micros(1_000 + u64::from(u16::from_le_bytes(random))).await;
        let closed = session.kill();
        done += 1;
        ended += u32::from(!closed.forced);
        least = least.min(closed.stack_left.unwrap_or(usize::MAX));
        low = low.min(internal_free());
    }
    LEAST_LEFT.fetch_min(least, Ordering::Relaxed);
    info!(
        "bench: KILL END {done} of {rounds} threads deleted ({ended} had ended by themselves), internal and external free before {before:?} after {:?}, lowest internal {low}, least stack left {least}",
        (internal_free(), external_free())
    );
}

/// `lua sound ...` without the `sound`.
fn sound_command<'a>(
    words: &mut impl Iterator<Item = &'a str>,
    r: &mut heapless::String<240>,
) -> core::fmt::Result {
    const USAGE: &str = "ERR lua sound: play <Hz> <ms> <0-3> [watch|stall], seq <0-3> <Hz>:<ms> ... [watch|stall], stop, cut <1-1000>, stat";
    let level = |w: Option<&str>| app_tone::Level::from_number(w?.parse().ok()?);
    let note = |hz: &str, ms: &str| {
        Some(Note {
            hz: hz.parse().ok()?,
            ms: ms.parse().ok()?,
        })
    };
    let mut notes = Notes::new();
    let (at, mode) = match words.next() {
        Some("play") => {
            let one = words.next().zip(words.next());
            let Some(one) = one.and_then(|(hz, ms)| note(hz, ms)) else {
                return r.write_str(USAGE);
            };
            // It is empty.
            let _ = notes.push(one);
            let at = level(words.next());
            match words.next() {
                None => (at, Mode::Plain),
                Some("watch") => (at, Mode::Watch),
                Some("stall") => (at, Mode::Stall),
                Some(_) => return r.write_str(USAGE),
            }
        }
        Some("seq") => {
            let at = level(words.next());
            let mut mode = Mode::Plain;
            while let Some(w) = words.next() {
                mode = match w {
                    "watch" => Mode::Watch,
                    "stall" => Mode::Stall,
                    _ => Mode::Plain,
                };
                if mode != Mode::Plain {
                    // It is the last word.
                    if words.next().is_some() {
                        return r.write_str(USAGE);
                    }
                    break;
                }
                let one = w.split_once(':').and_then(|(hz, ms)| note(hz, ms));
                if one.is_none_or(|n| notes.push(n).is_err()) {
                    return r.write_str(USAGE);
                }
            }
            (at, mode)
        }
        Some("stop") => {
            HUSH.signal(());
            apps::nudge();
            return r.write_str("OK (see the log)");
        }
        Some("cut") => {
            let rounds = words.next().and_then(|w| w.parse().ok());
            let Some(rounds) = rounds.filter(|n| (1..=sound::bench::CUTS_MAX).contains(n)) else {
                return r.write_str(USAGE);
            };
            let (level, _, broken) = sound::bench::state();
            if broken || level == app_tone::Level::Off {
                return write!(r, "ERR level {level:?} broken {broken}");
            }
            CUT.signal(rounds);
            apps::nudge();
            return r.write_str("OK (see the log)");
        }
        Some("stat") => {
            let (level, held, broken) = sound::bench::state();
            let free = internal_free();
            return write!(
                r,
                "sound: {level:?} held {held} broken {broken} internal {free}"
            );
        }
        _ => return r.write_str(USAGE),
    };
    let Some(at) = at else {
        return r.write_str(USAGE);
    };
    if let Err(e) = app_tone::check(&notes) {
        return write!(r, "ERR {e:?}");
    }
    if sound::bench::state().2 {
        return r.write_str("ERR broken: the DMA did not rest once; restart the device");
    }
    sound::set_level(at);
    if at == app_tone::Level::Off {
        return r.write_str("OK off: nothing is played");
    }
    sound::bench::play(notes, mode);
    r.write_str("OK (see the log)")
}

/// The contacts of a full table, for `lua check`.
const FULL: usize = 350;

/// `lua check`: times [`SendDraft::still_true`](em_ui::screens::sendpage::SendDraft::still_true), which
/// draws the name of every contact, on the node's own tables. With fewer than [`FULL`] contacts it is done
/// as often as it takes to pass that many. Nothing is asked or sent.
fn check(r: &mut heapless::String<240>) -> core::fmt::Result {
    let node = UI_BRIDGE.handle();
    let mut chat = None;
    node.for_each_channel(&mut |c| {
        chat.get_or_insert(ConvId::Channel(c.idx));
    });
    let mut contacts = 0;
    node.for_each_contact(&mut |_| contacts += 1);
    let Some(chat) = chat else {
        return r.write_str("ERR no channel");
    };
    let draft = match draft(&node, chat, b"check") {
        Ok(d) => d,
        Err(e) => return write!(r, "ERR {e:?}"),
    };
    let times = FULL.div_ceil(contacts.max(1)).min(FULL);
    let began = Instant::now();
    let same = draft.still_true(&node);
    let one = began.elapsed().as_micros();
    for _ in 1..times {
        core::hint::black_box(draft.still_true(&node));
    }
    let all = began.elapsed().as_micros();
    write!(
        r,
        "check: {contacts} contacts {one} us; {} contacts in {times} checks {all} us; same {same}",
        contacts * times
    )
}

/// The largest block of internal memory, to 1 KiB (0: less).
#[allow(unsafe_code)] // A heap probe, see the SAFETY comments.
fn largest_internal() -> usize {
    use core::alloc::GlobalAlloc as _;
    let fits = |size: &usize| {
        let Ok(layout) = Layout::from_size_align(*size, 16) else {
            return false;
        };
        // SAFETY: the heap's own call with a layout that is not empty.
        let p = unsafe { esp_alloc::HEAP.alloc_caps(MemoryCapability::Internal.into(), layout) };
        if !p.is_null() {
            // SAFETY: allocated just above with this layout, and not used.
            unsafe { esp_alloc::HEAP.dealloc(p, layout) };
        }
        !p.is_null()
    };
    (1..=128)
        .rev()
        .map(|kib| kib * 1024)
        .find(fits)
        .unwrap_or(0)
}

/// A `lua ...` line without its `lua `; returns the reply.
pub fn command(cmd: &str) -> heapless::String<240> {
    let mut words = cmd.split_ascii_whitespace();
    let (verb, a, b) = (words.next().unwrap_or(""), words.next(), words.next());
    let number = |w: Option<&str>| w.and_then(|w| w.parse::<i32>().ok());
    let script = || {
        let i = SCRIPTS.iter().position(|s| Some(s.name) == a)?;
        Some((i, &SCRIPTS[i]))
    };
    let mut r = heapless::String::new();
    // What does not fit the reply is cut off.
    let input = |ev: InputEvent| {
        if !em_radio::TX_LOCKED && apps::paused() {
            // Only the user's own hand may press "Send" where that sends something.
            "ERR the user is asked, and this image can transmit"
        } else if input::queue(ev) {
            "OK"
        } else {
            "ERR input queue full"
        }
    };
    let _ = match verb {
        "list" => SCRIPTS.iter().try_for_each(|s| write!(r, "{} ", s.name)),
        "open" | "deny" if script().is_some() => {
            let kib = number(b).and_then(|n| u16::try_from(n).ok()).unwrap_or(0);
            if let Some((_, s)) = script() {
                apps::open(s.request(kib, verb == "open"));
            }
            r.write_str("OK")
        }
        "hold" => {
            apps::hold();
            r.write_str("OK")
        }
        "kill" if a == Some("all") || script().is_some() => {
            let rounds = number(b).and_then(|n| u32::try_from(n).ok()).unwrap_or(1);
            KILL.signal((script().map(|s| s.0), rounds));
            apps::nudge();
            r.write_str("OK (see the log)")
        }
        "key" => match a.and_then(|a| Key::from_keyboard_byte(*a.as_bytes().first()?)) {
            Some(k) => r.write_str(input(InputEvent::Key(k))),
            None => r.write_str("ERR lua key <character>"),
        },
        "click" => r.write_str(input(InputEvent::Click)),
        "ball" => {
            let step = |w| number(w).unwrap_or(0).clamp(-127, 127) as i8;
            let (dx, dy) = (step(a), step(b));
            r.write_str(input(InputEvent::Ball { dx, dy }))
        }
        "touch" => {
            let at = |w, max| number(w).unwrap_or(0).clamp(0, max) as u16;
            input::BENCH_TAP.signal((at(a, 319), at(b, 239)));
            r.write_str("OK")
        }
        "check" => check(&mut r),
        "sound" => sound_command(&mut cmd.split_ascii_whitespace().skip(1), &mut r),
        "times" => {
            super::app_times::report();
            r.write_str("OK (see the log)")
        }
        "reset" => {
            LEAST_LEFT.store(usize::MAX, Ordering::Relaxed);
            KEYS.iter().for_each(|k| k.store(0, Ordering::Relaxed));
            r.write_str("OK")
        }
        "keys" => {
            let [app, ui, nobody] = KEYS.each_ref().map(|k| k.load(Ordering::Relaxed));
            write!(r, "keys: app {app} ui {ui} nobody {nobody}")
        }
        "stat" => {
            let (gate, fits) = (apps::state(), apps::thread_fits());
            let (main_size, main_left) = crate::chip::sysmem::main_stack().unwrap_or((0, 0));
            write!(
                r,
                "transmit locked off: {} internal {} largest {} external {} gate {gate:?} thread fits {fits} app stack left at least {} main stack {main_size} left at least {main_left}",
                em_radio::TX_LOCKED,
                internal_free(),
                largest_internal(),
                external_free(),
                LEAST_LEFT.load(Ordering::Relaxed) as isize
            )
        }
        _ => r.write_str(
            "ERR lua: list, open, deny, hold, kill, key, click, ball, touch, keys, stat, check, sound, times, reset",
        ),
    };
    r
}
