//! A T-Deck around one app: the clock, the input, the screen and the card, with the real shelf,
//! dispatcher, widgets and interpreter between them. The user is a list of [`Step`]s.
//!
//! While the user is asked whether to send a message, the app is held back as [`crate::app::app_api`]
//! says. What the user confirms goes on air at once, to nobody.
//!
//! What is not as on the device: the clock moves only while the app waits, so an app is never too
//! slow; the only limit is on the real time of a run. The app's memory fills sooner here, because its
//! values take more room with 64 bits.

use std::collections::VecDeque;
use std::string::{String, ToString};
use std::sync::Arc;
use std::vec::Vec;

use em_appkit::cfg::Perms;
use em_appkit::shelf::ShelfState;
use em_lua::gfx::{BYTES, Changed, Region, W};
use em_lua::host::{Event, Host, LogRing, Phase, PresentErr, Reply, Wait};
use em_lua::std_run::{LOG, Options, Serve, run_serving};
use em_lua::vm::{End, Permissions, Source, StopFlag};

use super::card::Card;
use crate::app::Ui;
use crate::app::app_api::{
    ASSET_WAIT_MS, Answer, AppApi, AssetErr, DataState, Served, SoundCmd, chat_id, parse_chat,
};
use crate::app::app_page::{AppEnd, EndCause, NOTICE_MS, draw_app_text};
use crate::canvas::Canvas;
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{AppCmd, ConvId, GpsStatus, TEXT_MAX, UiNode};
use crate::paint::Paint;
use crate::screens::appui::{AppUi, Outcome};
use crate::screens::sendpage::{LIT_MS, QUIET_MS, RESULT_MS, SendDraft};
use crate::sim::{FakeNode, SAMPLE_GPS_FIX, SAMPLE_NOW, render_full};
use crate::sim_shelf::Folder;

/// When the app starts, ms.
const START_MS: u64 = 10_000;
/// Between two steps.
const STEP_MS: u64 = 100;
/// The one card there is.
const CARD: [u8; 16] = [1; 16];
/// How long the device takes to refuse a picture while the app does not have the screen.
const DARK_MS: u64 = 20;
/// All that an app can be allowed.
const SERVED: Perms = Perms::FULLSCREEN
    .with(Perms::CONTACTS)
    .with(Perms::CHANNELS)
    .with(Perms::MSG_READ)
    .with(Perms::MSG_SEND)
    .with(Perms::SOUND)
    .with(Perms::LOCATION);
/// How old the position of the simulated GPS is whenever an app asks, ms.
const GPS_AGE_MS: u32 = 12_000;

/// What the simulated GPS is doing; the step `gps` ([`Step::HELP`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gps {
    /// Switched off. The receiver keeps its last position, as the real one does.
    Off,
    /// Switched on and searching; the last position stays.
    NoFix,
    /// Switched on, searching, and never had a position.
    Cold,
    /// A fix at this position, millionths of a degree (latitude, longitude).
    At(i32, i32),
}

impl Gps {
    /// Reads `off`, `nofix`, `cold` or `LAT LON` in degrees, as `48.1173 11.5167`.
    fn parse(rest: &str) -> Option<Self> {
        let degrees = |s: &str, most: f64| {
            let d: f64 = s.parse().ok()?;
            // Not NaN or infinite, and a place on the earth.
            (d.abs() <= most).then(|| (d * 1e6).round() as i32)
        };
        Some(match rest {
            "off" => Self::Off,
            "nofix" => Self::NoFix,
            "cold" => Self::Cold,
            _ => {
                let (lat, lon) = rest.split_once(' ')?;
                Self::At(degrees(lat, 90.0)?, degrees(lon, 180.0)?)
            }
        })
    }

    /// The receiver after this, from what it was.
    fn apply(self, old: GpsStatus) -> GpsStatus {
        match self {
            Self::Off => GpsStatus {
                on: false,
                fix: false,
                sats: 0,
                ..old
            },
            Self::NoFix => GpsStatus {
                on: true,
                fix: false,
                sats: 2,
                ..old
            },
            Self::Cold => GpsStatus {
                on: true,
                fix: false,
                sats: 0,
                position_e6: None,
                alt_m: None,
                pos_at_ms: None,
                ..old
            },
            Self::At(lat, lon) => GpsStatus {
                on: true,
                fix: true,
                sats: 9,
                position_e6: Some((lat, lon)),
                alt_m: old.alt_m.or(Some(0)),
                pos_at_ms: Some(0),
                ..old
            },
        }
    }
}

/// Something the user does, or that happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// A key, the trackball or a finger.
    Input(InputEvent),
    /// Nothing for so many ms, besides the [`STEP_MS`] of every step.
    Wait(u64),
    /// Keeps the picture on the screen under this name.
    Shot(String),
    /// A message comes in.
    Message(ConvId, String),
    /// Holds the trackball for 2 seconds, or presses one of the keys that do the same, which closes the
    /// app.
    Hold,
    /// Takes the card out.
    CardOut,
    /// Puts it back.
    CardIn,
    /// The GPS changes: it is switched off or on, loses its fix, or gets one.
    Gps(Gps),
}

impl Step {
    /// Reads what a user does from words, see [`Step::HELP`].
    ///
    /// # Errors
    ///
    /// The words, when they are not in that list.
    pub fn parse(s: &str) -> Result<Vec<Self>, String> {
        let bad = || std::format!("no such step: {s:?}\n{}", Self::HELP);
        let (word, rest) = s.split_once(' ').unwrap_or((s, ""));
        let key = |k| Self::Input(InputEvent::Key(k));
        // Turns to a button of the page that asks whether to send, and presses it, as soon as the page
        // takes it.
        let answer = |dx| {
            std::vec![
                Self::Wait(LIT_MS.into()),
                Self::Input(InputEvent::Ball { dx, dy: 0 }),
                Self::Wait(QUIET_MS.into()),
                key(Key::Enter),
            ]
        };
        let ball = |dx, dy| {
            let times = match rest {
                "" => Ok(1),
                n => n.parse::<u8>().map_err(|_| bad()),
            };
            let one = Self::Input(InputEvent::Ball { dx, dy });
            times.map(|n| std::vec![one; n.into()])
        };
        let one = match word {
            "up" => return ball(0, -1),
            "down" => return ball(0, 1),
            "left" => return ball(-1, 0),
            "right" => return ball(1, 0),
            "type" if !rest.is_empty() => {
                let keys = rest.bytes().map(Key::from_keyboard_byte);
                return Ok(keys.flatten().map(key).collect());
            }
            "tap" => {
                let (x, y) = rest.split_once(' ').ok_or_else(bad)?;
                let (Ok(x), Ok(y)) = (x.parse(), y.parse()) else {
                    return Err(bad());
                };
                let touch = |phase| Self::Input(InputEvent::Touch { x, y, phase });
                return Ok(std::vec![touch(TouchPhase::Down), touch(TouchPhase::Up)]);
            }
            "message" => {
                let (chat, text) = rest.split_once(' ').ok_or_else(bad)?;
                let chat = parse_chat(chat.as_bytes()).ok_or_else(bad)?;
                if !(1..=TEXT_MAX).contains(&text.len()) {
                    return Err(bad());
                }
                Self::Message(chat, text.into())
            }
            "wait" => Self::Wait(rest.parse().map_err(|_| bad())?),
            "shot" if !rest.is_empty() && !rest.contains(['/', '\\']) => Self::Shot(rest.into()),
            _ => match s {
                "click" => Self::Input(InputEvent::Click),
                "enter" => key(Key::Enter),
                "bksp" => key(Key::Backspace),
                "cancel" => return Ok(answer(-1)),
                "send" => {
                    // Then the page shows for a moment how it went.
                    let shown = Self::Wait(RESULT_MS.into());
                    return Ok([answer(1), std::vec![shown]].concat());
                }
                "hold" | "shift+$" | "alt+bksp" => Self::Hold,
                "card out" => Self::CardOut,
                "card in" => Self::CardIn,
                _ if word == "gps" => Self::Gps(Gps::parse(rest).ok_or_else(bad)?),
                _ => return Err(bad()),
            },
        };
        Ok(std::vec![one])
    }

    /// The words of [`Step::parse`].
    pub const HELP: &str = "\
  up, down, left, right [N]   the trackball, N times
  click, enter, bksp          a key
  type TEXT                   types it
  tap X Y                     touches the screen
  cancel, send                answers the page that asks whether to send a message
  message CHAT TEXT           a message comes in; CHAT is as apps know it, such as #0
  wait MS                     lets time pass; the screen is dark after a minute
  shot NAME                   keeps a picture
  card out, card in           takes the card out, puts it back
  gps off, gps nofix          the GPS is switched off, or on and searching (it keeps its last position)
  gps cold                    the GPS is on and has never had a position
  gps LAT LON                 the GPS has a fix there, in degrees, such as 48.1173 11.5167
  hold, shift+$, alt+bksp     closes the app";
}

/// How a run went.
#[derive(Debug)]
pub struct Played {
    /// The pictures (RGB565), by name. The last one, `end`, is the app's last or the page about it.
    pub shots: Vec<(String, Vec<u8>)>,
    /// What the app was allowed.
    pub perms: Perms,
    /// The app's end; [`End::Stopped`] also when the steps were over, which closes it.
    pub end: End,
    /// The end of the app's output.
    pub log: String,
    /// How often the app's data was saved.
    pub saves: u32,
    /// What went on air: the chat, as apps know it, and the text.
    pub sent: Vec<(String, String)>,
    /// What the sound driver was given, and when, in ms from the start of the app.
    pub sounds: Vec<(u64, SoundCmd)>,
}

/// The device, on the app's thread.
struct Device {
    now: u64,
    steps: VecDeque<(u64, Step)>,
    /// What the app gets next.
    events: VecDeque<Event>,
    /// These come before all others.
    redraw: bool,
    answer: Option<u8>,
    news: bool,
    /// Where the finger is that the app saw touch its picture.
    finger: Option<(u16, u16)>,
    /// The app's name.
    name: String,
    ui: Ui,
    node: FakeNode,
    app_ui: AppUi,
    api: AppApi,
    card: Card,
    card_in: bool,
    /// How long the card takes to read an asset.
    card_ms: u64,
    /// The app's picture, while it has the screen.
    picture: Option<Vec<u8>>,
    shots: Vec<(String, Vec<u8>)>,
    log: LogRing<LOG>,
    saves: u32,
    sounds: Vec<(u64, SoundCmd)>,
    stop: Arc<StopFlag>,
}

impl Device {
    /// The clock of the UI, which wraps.
    fn ui_now(&self) -> u32 {
        self.now as u32
    }

    /// What the user sees.
    fn screen(&self) -> Vec<u8> {
        if !self.ui.screen_on() {
            return std::vec![0; BYTES];
        }
        if self.ui.prompt_active() {
            return render_full(&self.ui);
        }
        let mut pic = match &self.picture {
            Some(p) => p.clone(),
            None => render_full(&self.ui),
        };
        if self.ui.app_notice_over(self.ui_now()) {
            let mut c = Canvas::new(Rect::SCREEN, &mut pic);
            self.app_ui.paint(&mut Paint::Draw(&mut c));
        }
        pic
    }

    /// Moves the clock to `to`, and does all that is due until then. Ends early at the app's stop.
    fn pass_until(&mut self, to: u64) {
        while !self.stop.is_set() {
            let step = self.steps.front().map(|s| s.0).filter(|at| *at <= to);
            let next = step.unwrap_or(to);
            let prompt = self.prompt_due().filter(|at| *at < next);
            self.now = self.now.max(prompt.unwrap_or(next));
            self.turn();
            if prompt.is_some() {
                continue;
            }
            if step.is_none() {
                return;
            }
            if let Some((_, step)) = self.steps.pop_front() {
                self.step(step);
                self.turn();
            }
        }
    }

    /// What the device does in every turn of its loop.
    fn turn(&mut self) {
        let now = self.ui_now();
        // A position of the same age whenever the app asks, so a run does not depend on its timing.
        if let Some(g) = &mut self.node.status.gps
            && g.pos_at_ms.is_some()
        {
            g.pos_at_ms = Some(now.wrapping_sub(GPS_AGE_MS));
        }
        self.node.mesh_step();
        self.ui.tick(&mut self.node, now);
        if let Some(end) = self.ui.prompt_poll(&self.node, now)
            && let Some(code) = self.api.prompt_ended(end, self.now)
        {
            self.redraw = true;
            self.answer = Some(code);
        }
        self.news |= self.api.news(&self.node);
        self.save();
    }

    /// What the app gets now, if there is something.
    fn next_event(&mut self) -> Option<Event> {
        if std::mem::take(&mut self.redraw) {
            return Some(Event::Redraw);
        }
        if let Some(code) = self.answer.take() {
            return Some(Event::Answer { code });
        }
        if std::mem::take(&mut self.news) {
            return Some(Event::News);
        }
        self.events.pop_front()
    }

    /// Asks the user whether to send this.
    fn ask(&mut self, draft: SendDraft) {
        // The finger is not the app's any more.
        self.app_ui.let_go();
        if let Some((x, y)) = self.finger.take() {
            let phase = Phase::Up;
            self.events.push_back(Event::Touch { x, y, phase });
        }
        let now = self.ui_now();
        self.ui.prompt_open(&self.name, draft, now);
        if self.ui.screen_on() {
            self.ui.prompt_seen(now);
        }
    }

    /// When the page that asks the user has something to do.
    fn prompt_due(&self) -> Option<u64> {
        let left = self.ui.prompt_deadline()?.wrapping_sub(self.ui_now());
        // One that has passed is due now.
        let left = if left > u32::MAX / 2 { 0 } else { left };
        Some(self.now + u64::from(left))
    }

    /// Saves what is due.
    fn save(&mut self) {
        while let Some(s) = self.api.take_save(self.now) {
            let ok = self.card.save(&s.table);
            self.saves += u32::from(ok);
            self.api.save_done(s.ticket, ok, self.now);
        }
    }

    fn step(&mut self, step: Step) {
        match step {
            Step::Input(ev) => self.input(ev),
            Step::Wait(_) => {}
            Step::Shot(name) => {
                let pic = self.screen();
                self.shots.push((name, pic));
            }
            Step::Message(chat, text) => {
                let known = match chat {
                    ConvId::Dm(p) => self.node.contacts.iter().find(|c| c.prefix == p),
                    ConvId::Channel(_) => None,
                };
                let from = known.map_or("Bob".into(), |c| c.name.to_string());
                let time = SAMPLE_NOW + (self.now / 1000) as u32;
                self.node.arrive(chat, &from, &text, time);
            }
            Step::Hold => self.stop.set(),
            Step::CardOut => {
                self.card_in = false;
                self.api.card_gone();
            }
            Step::CardIn => {
                self.card_in = true;
                self.api.card_back(CARD);
            }
            Step::Gps(gps) => {
                self.node.status.gps = self.node.status.gps.map(|g| gps.apply(g));
                self.node.touch_status();
            }
        }
    }

    fn input(&mut self, ev: InputEvent) {
        let now = self.ui_now();
        if self.ui.prompt_active() {
            let dark = !self.ui.screen_on();
            self.ui.prompt_input(ev, &mut self.node, now);
            if dark {
                self.ui.prompt_seen(now);
            }
            return;
        }
        if !self.ui.app_input(&mut self.node, now) {
            // It only lights the screen, which has lost the picture.
            self.redraw |= self.picture.is_some();
            return;
        }
        if !self.ui.app_notice_over(now) {
            return;
        }
        if self.app_ui.grabs_input() {
            if self.app_ui.input(ev, now) == Outcome::Close {
                self.stop.set();
            }
            while let Some(e) = self.app_ui.take_event() {
                self.events.push_back(Event::Ui {
                    page: e.page,
                    item: e.item,
                    arg: e.arg,
                });
            }
        } else if self.picture.is_some() {
            if let InputEvent::Touch { x, y, phase } = ev {
                let goes_on = phase != TouchPhase::Down;
                if goes_on && self.finger.is_none() {
                    // It did not go down in the app.
                    return;
                }
                self.finger = (phase != TouchPhase::Up).then_some((x, y));
            }
            self.events.push_back(match ev {
                InputEvent::Key(Key::Char(b) | Key::Other(b)) => Event::Key(b),
                InputEvent::Key(Key::Enter) => Event::Key(b'\r'),
                InputEvent::Key(Key::Backspace) => Event::Key(8),
                InputEvent::Ball { dx, dy } => Event::Ball { dx, dy },
                InputEvent::Click => Event::Click,
                InputEvent::Touch { x, y, phase } => Event::Touch {
                    x,
                    y,
                    phase: match phase {
                        TouchPhase::Down => Phase::Down,
                        TouchPhase::Move => Phase::Move,
                        TouchPhase::Up => Phase::Up,
                    },
                },
            });
        }
    }
}

impl Host for Device {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn log(&mut self, text: &[u8]) {
        self.log.push(text);
    }

    fn wait(&mut self, until_ms: Option<u64>) -> Wait {
        loop {
            if self.stop.is_set() {
                return Wait::Stop;
            }
            // The app is held back while the user is asked something about it.
            let held = self.ui.prompt_active();
            if !held && let Some(e) = self.next_event() {
                return Wait::Event(e);
            }
            // The next step, or a moment for the saving and the screen.
            let Some(step) = self.steps.front().map(|s| s.0) else {
                self.stop.set();
                return Wait::Stop;
            };
            let due = [self.api.next_due(self.now), self.prompt_due()];
            let next = due.into_iter().flatten().fold(step, u64::min);
            if let Some(until) = until_ms.filter(|u| !held && *u < next) {
                self.pass_until(until);
                return Wait::Due;
            }
            self.pass_until(next);
        }
    }

    fn text(&mut self, pic: &mut [u8], x: i32, y: i32, s: &str, color: u16) -> Option<Region> {
        let r = draw_app_text(pic, x, y, s, color)?;
        Region::clip(r.x.into(), r.y.into(), r.w.into(), r.h.into())
    }

    fn present(&mut self, pic: &[u8], full: bool, changed: &Changed) -> Result<u32, PresentErr> {
        if !self.ui.app_notice_over(self.ui_now()) {
            self.pass_until(START_MS + u64::from(NOTICE_MS));
        }
        if self.stop.is_set() {
            return Err(PresentErr::Stopped);
        }
        if !self.ui.screen_on() || self.ui.prompt_active() {
            self.pass_until(self.now + DARK_MS);
            return Ok(0);
        }
        self.app_ui.clear();
        // Only what is sent gets to the panel.
        let panel = self.picture.get_or_insert_with(|| std::vec![0; BYTES]);
        let regions = if full {
            std::slice::from_ref(&Region::FULL)
        } else {
            changed.rects()
        };
        let mut sent = 0;
        for r in regions {
            sent += r.area();
            for y in usize::from(r.y)..usize::from(r.y + r.h) {
                let row = (y * W + usize::from(r.x)) * 2..(y * W + usize::from(r.x + r.w)) * 2;
                panel[row.clone()].copy_from_slice(&pic[row]);
            }
        }
        Ok(sent)
    }
}

impl Serve for Device {
    fn serve(&mut self, op: u16, request: &[u8], reply: &mut [u8]) -> Reply {
        let answer = loop {
            let now = self.now;
            match (self.api).serve(op, request, reply, &self.node, &mut self.app_ui, now) {
                Served::Done(a) => break a,
                Served::Again { at_ms } => self.pass_until(at_ms),
                Served::Drop => self.stop.set(),
                Served::Read(r) => {
                    // The card is slow, or too slow.
                    self.pass_until(now + self.card_ms.min(ASSET_WAIT_MS));
                    if self.stop.is_set() {
                        self.api.end();
                    }
                    if let Some(late) = self.api.overdue(self.now) {
                        break late.answer;
                    }
                    let bytes = if self.card_in {
                        self.card.asset(&r)
                    } else {
                        Err(AssetErr::NoCard)
                    };
                    let bytes = bytes.as_deref().map_err(|e| *e);
                    if let Some(a) = self.api.asset_done(r.ticket, bytes, reply) {
                        break a;
                    }
                }
            }
            if self.stop.is_set() {
                // Nobody reads this.
                break Answer {
                    status: em_appkit::call::Status::Off,
                    len: 0,
                };
            }
        };
        if op == em_appkit::call::UI_PAGE && answer.status == em_appkit::call::Status::Ok {
            self.picture = None;
        }
        if let Some(draft) = self.api.take_prompt() {
            self.ask(draft);
        }
        if let Some(c) = self.api.take_sound()
            && !(self.stop.is_set() && matches!(c, SoundCmd::Play(_)))
        {
            self.sounds.push((self.now - START_MS, c));
        }
        Reply {
            status: answer.status.code(),
            len: answer.len,
        }
    }
}

/// How to run an app.
#[derive(Clone, Copy, Debug)]
pub struct Play {
    /// The seed of its random numbers.
    pub seed: u32,
    /// How long the card takes to read an asset, ms.
    pub card_ms: u64,
}

impl Default for Play {
    fn default() -> Self {
        Self {
            seed: 1,
            card_ms: 10,
        }
    }
}

/// Opens the app on `card` as the device does, allows what it asks for, runs it, and does the
/// steps, [`STEP_MS`] apart from when it may draw. After the last one the app is closed.
///
/// # Errors
///
/// Words for the user when the app does not open.
pub fn play(card: Card, steps: Vec<Step>, how: Play) -> Result<Played, String> {
    let mut node = FakeNode::sample();
    let id = card.id();
    let saved = card
        .load()
        .map_err(|e| std::format!("the saved data: {e}"))?;
    node.shelf_on = true;
    node.shelf.serve(SERVED);
    // A receiver with a fix at the sample position; the steps `gps ...` change it.
    node.status.gps = Some(SAMPLE_GPS_FIX);
    node.shelf.put(
        id,
        match card.files() {
            Ok(files) => Folder::Files(files),
            Err(why) => Folder::Broken(why),
        },
    );
    if let Some(table) = &saved {
        node.shelf.save_bytes(id.as_str(), table.len() as u32);
    }
    // The owner opens the app, reads the pages about it and says yes.
    let mut start = None;
    for cmd in [AppCmd::Open(id), AppCmd::Allow { delete_data: false }] {
        node.app_cmd(cmd).map_err(|e| std::format!("{e:?}"))?;
        if let ShelfState::Failed(_, why) = node.shelf.shelf.state() {
            return Err(std::format!("the app does not open: {why:?}"));
        }
        start = node.shelf.take_start();
    }
    let (package, perms) = start.ok_or("the app did not start")?;
    let name = String::from(package.cfg().name.as_str());
    let block = usize::from(package.cfg().memory_kib) * 1024;
    let fullscreen = perms.has(Perms::FULLSCREEN);

    let mut ui = crate::sim::booted(&mut node);
    ui.app_started_with(&name, fullscreen, START_MS as u32);
    let stop = Arc::new(StopFlag::new());
    let mut at = START_MS + u64::from(NOTICE_MS);
    let steps = steps.into_iter().map(|step| {
        at += STEP_MS;
        if let Step::Wait(ms) = step {
            at += ms;
        }
        (at, step)
    });
    let device = Device {
        now: START_MS,
        steps: steps.collect(),
        events: VecDeque::new(),
        redraw: false,
        answer: None,
        news: false,
        finger: None,
        name: name.clone(),
        ui,
        node,
        app_ui: AppUi::new(&name, fullscreen),
        api: AppApi::new(id, perms, DataState::loaded(saved), CARD),
        card,
        card_in: true,
        card_ms: how.card_ms,
        picture: None,
        shots: Vec::new(),
        log: LogRing::new(),
        saves: 0,
        sounds: Vec::new(),
        stop: Arc::clone(&stop),
    };
    let sources = package.into_sources();
    let sources: Vec<Source> = sources
        .iter()
        .map(|(name, text)| Source { name, text })
        .collect();
    let options = Options {
        block,
        permissions: Permissions { fullscreen },
        picture: fullscreen,
        seed: how.seed,
        ..Options::default()
    };
    let ran = run_serving(&sources, &options, &stop, device)
        .map_err(|e| std::format!("the app does not load: {e:?}"))?;

    let mut d = ran.host;
    if ran.end != End::Stopped {
        // It ended by itself.
        d.ui.prompt_drop();
    }
    let last = d.screen();
    d.api.end();
    d.ui.prompt_drop();
    // What the user has confirmed goes out all the same.
    d.node.mesh_step();
    d.save();
    debug_assert!(d.api.is_over(), "this card answers at once");
    let end = match &ran.end {
        End::Error(text) => AppEnd::Error(text),
        End::NoMemory => AppEnd::Cause(EndCause::NoMemory),
        End::Stopped if ran.stopped_in.is_some() => AppEnd::Cause(EndCause::TooLong),
        End::Stopped | End::Finished => AppEnd::Quiet,
    };
    let quiet = end == AppEnd::Quiet;
    let now = d.ui_now();
    d.ui.app_ended(&name, end, now);
    let last = if quiet { last } else { render_full(&d.ui) };
    d.shots.push(("end".to_string(), last));
    let mut log = std::vec![0; d.log.len()];
    d.log.pop(&mut log);
    Ok(Played {
        shots: d.shots,
        perms,
        end: ran.end,
        log: String::from_utf8_lossy(&log).into_owned(),
        saves: d.saves,
        sent: (d.node.on_air.iter())
            .map(|(to, text)| (chat_id(to.conv).to_string(), text.clone()))
            .collect(),
        sounds: d.sounds,
    })
}
