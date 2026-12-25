//! A T-Deck around one app: the clock, the input, the screen and the card, with the real shelf,
//! dispatcher, widgets and interpreter between them. The user is a list of [`Step`]s.
//!
//! While the user is asked whether to send a message, the app is held back as [`crate::app::app_api`]
//! says. What the user confirms goes on air at once, to nobody.
//!
//! An app that may run in the background goes on when the user leaves it, and the steps then go to the
//! UI. There the user can come back to it, close it, or open another of the apps on the card.
//!
//! What is not as on the device: the clock moves only while the app waits, so an app is never too
//! slow; the only limit is on the real time of a run. The app's memory fills sooner here, because its
//! values take more room with 64 bits.

use std::collections::VecDeque;
use std::string::{String, ToString};
use std::sync::Arc;
use std::vec::Vec;

use em_appkit::cfg::Perms;
use em_appkit::package::Package;
use em_appkit::shelf::ShelfState;
use em_lua::gfx::{BYTES, Changed, Region, W};
use em_lua::host::{Event, Host, LogRing, Phase, PresentErr, Reply, Wait};
use em_lua::std_run::{LOG, Options, Serve, run_serving};
use em_lua::vm::{End, Permissions, Source, StopFlag};
use zeroize::Zeroizing;

use super::card::Card;
use crate::app::Ui;
use crate::app::app_api::{
    ASSET_WAIT_MS, Answer, AppApi, AssetErr, DataState, Served, SoundCmd, chat_id, parse_chat,
};
use crate::app::app_page::{AppEnd, EndCause, NOTICE_MS, draw_app_text};
use crate::app::back::LeftApp;
use crate::app::back_rules::{CLOSE_MS, Held, Place, Press, SERVE_MS, next_start};
use crate::canvas::Canvas;
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{AppCmd, AppId, AppRun, ConvId, GpsStatus, TEXT_MAX, UiNode};
use crate::paint::Paint;
use crate::screens::appui::{AppUi, ITEM_DIALOG, Outcome};
use crate::screens::sendpage::{LIT_MS, QUIET_MS, RESULT_MS, SendDraft};
use crate::sim::{FakeNode, SAMPLE_GPS_FIX, SAMPLE_NOW, render_full};
use crate::sim_shelf::Folder;
use crate::update::{UpdateView, WifiView};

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
    .with(Perms::LOCATION)
    .with(Perms::BACKGROUND);
/// How long the press of the step `leave` is.
const LEAVE_PRESS_MS: u64 = 1_000;
/// How long the UI ignores input after an app had the screen: the step `return` waits for it.
const GUARD_MS: u64 = 1_500;
/// How long the firmware's page takes to the panel when the app comes back, longer than a step: until then
/// it is still in the background.
const PAGE_MS: u64 = 150;
/// A place on the mark of the app in the background.
const MARK_AT: (u16, u16) = (112, 8);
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
    /// One of the keys that close the app that has the screen. Without one they do nothing.
    CloseKey,
    /// The trackball goes down, and stays down.
    Press,
    /// The trackball is let go.
    Release,
    /// The WiFi is switched on, which ends the app.
    WifiOn,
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
        let press = |ms: u64| {
            let held = ms.saturating_sub(2 * STEP_MS);
            std::vec![Self::Press, Self::Wait(held), Self::Release]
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
            "press" if !rest.is_empty() => {
                let ms = rest.parse().ok().filter(|ms| *ms >= 2 * STEP_MS);
                return ms.map(press).ok_or_else(bad);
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
                "hold" => return Ok(press(u64::from(CLOSE_MS) + STEP_MS)),
                "shift+$" | "alt+bksp" => Self::CloseKey,
                "press" => Self::Press,
                "release" => Self::Release,
                "leave" => return Ok(press(LEAVE_PRESS_MS)),
                "return" => {
                    let (x, y) = MARK_AT;
                    let tap = |phase| Self::Input(InputEvent::Touch { x, y, phase });
                    let (down, up) = (tap(TouchPhase::Down), tap(TouchPhase::Up));
                    return Ok(std::vec![Self::Wait(GUARD_MS), down, up]);
                }
                "wifi on" => Self::WifiOn,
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
  hold                        holds the trackball for 2 s, which closes the app: press 2100
  shift+$, alt+bksp           closes the app that has the screen
  press MS                    holds the trackball so long, from 200
  press, release              the trackball goes down, is let go
  leave                       leaves an app that may run in the background: press 1000
  return                      a tap on the mark APP: brings that app back
  wifi on                     switches the WiFi on, which ends the app";
}

/// How a run went.
#[derive(Debug)]
pub struct Played {
    /// The pictures (RGB565), by name. The last one, `end`, is the app's last or the page about it, or
    /// the UI when the user had left the app.
    pub shots: Vec<(String, Vec<u8>)>,
    /// What the first app was allowed.
    pub perms: Perms,
    /// The end of the last app that ran; [`End::Stopped`] also when the steps were over, which closes it.
    pub end: End,
    /// The apps that ran before it, by id, and how they ended.
    pub before: Vec<(AppId, End)>,
    /// The end of the app's output.
    pub log: String,
    /// How often the app's data was saved.
    pub saves: u32,
    /// What went on air: the chat, as apps know it, and the text.
    pub sent: Vec<(String, String)>,
    /// What the sound driver was given, and when, in ms from the start of the app.
    pub sounds: Vec<(u64, SoundCmd)>,
    /// What the UI has said in toasts: the title and the text.
    pub said: Vec<(String, String)>,
}

/// The device, on the app's thread.
struct Device {
    now: u64,
    /// The run of the app; `None` while none runs.
    run: Option<AppRun>,
    /// What the owner has allowed it.
    perms: Perms,
    /// The user has left it.
    back: bool,
    /// The user wants it back: when the page that says so is on the panel.
    returning: Option<u64>,
    /// Why it is to end, once that is decided.
    why: Option<AppEnd<'static>>,
    /// The trackball, while it is down.
    press: Option<Press>,
    /// When the last callback of the app began, and ended.
    began: u64,
    ended: Option<u64>,
    /// So much of the time since then the device has made it rest.
    rested: u64,
    /// All apps on the card.
    cards: Vec<Card>,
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
    said: Vec<(String, String)>,
    stop: Arc<StopFlag>,
}

/// What the device does with the app that the user leaves.
struct Leaves<'a> {
    api: &'a mut AppApi,
    app_ui: &'a mut AppUi,
    events: &'a mut VecDeque<Event>,
    finger: &'a mut Option<(u16, u16)>,
    sounds: &'a mut Vec<(u64, SoundCmd)>,
    now: u64,
    closing: bool,
}

impl LeftApp for Leaves<'_> {
    fn stays(&self) -> bool {
        self.closing
    }

    fn to_background(&mut self) -> bool {
        self.api.set_background(true)
    }

    fn silence(&mut self) {
        let last = self.api.take_sound();
        self.sounds.extend(last.map(|c| (self.now - START_MS, c)));
    }

    fn drop_input(&mut self) {
        // Nothing the user did last reaches the app any more, but for what it waits for.
        let answers = |e: &Event| matches!(e, Event::Ui { item, .. } if *item == ITEM_DIALOG);
        self.events.retain(answers);
        lift(self.finger, self.events);
    }

    fn pages(&mut self) -> &mut AppUi {
        self.app_ui
    }
}

/// The finger is not the app's any more.
fn lift(finger: &mut Option<(u16, u16)>, events: &mut VecDeque<Event>) {
    if let Some((x, y)) = finger.take() {
        let phase = Phase::Up;
        events.push_back(Event::Touch { x, y, phase });
    }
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
        if !self.in_front() || self.ui.prompt_active() || self.ui.app_hold_shown() {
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

    /// The app has the screen, or is about to have it back.
    fn in_front(&self) -> bool {
        matches!(self.ui.app_sight().place, Place::Front { .. })
    }

    /// Ends the app, for this reason unless there is one already.
    fn finish(&mut self, why: AppEnd<'static>) {
        if self.run.is_some() {
            self.why.get_or_insert(why);
            self.stop.set();
            self.node.shelf.kept_closes();
        }
    }

    /// The user leaves the app, if that can be now.
    fn leave(&mut self) {
        let mut app = Leaves {
            api: &mut self.api,
            app_ui: &mut self.app_ui,
            events: &mut self.events,
            finger: &mut self.finger,
            sounds: &mut self.sounds,
            now: self.now,
            closing: self.stop.is_set(),
        };
        let now = self.now as u32;
        self.redraw |= self.ui.app_hold_shown();
        if self.ui.app_leave(&mut app, now) {
            self.back = true;
            self.returning = None;
            self.picture = None;
            self.node.shelf.set_kept(self.run);
        }
    }

    /// The user wants the app back. It gets the screen when the page that says so is on the panel.
    fn show(&mut self, run: AppRun) {
        let now = self.ui_now();
        if self.ui.app_returned(run, now) {
            self.node.shelf.set_kept(None);
            self.app_ui.returned(now);
            self.returning = Some(self.now + PAGE_MS);
        }
    }

    /// That page is on the panel.
    fn shown(&mut self) {
        if self.returning.take_if(|at| *at <= self.now).is_some() {
            self.back = !self.api.set_background(false);
            self.redraw = true;
        }
    }

    /// Does what the user wants of the app in the background, and makes room for another.
    fn asked(&mut self) {
        while let Some(cmd) = self.node.shelf.take_asked() {
            match cmd {
                AppCmd::Show(run) => {
                    self.show(run);
                    return;
                }
                AppCmd::Close(_) => self.finish(AppEnd::User),
                _ => {}
            }
        }
        if self.node.shelf.wants_slot() {
            self.finish(AppEnd::Quiet);
        }
    }

    /// Does what has come of the trackball that is down.
    fn held(&mut self, what: Option<Held>) {
        match what {
            None => {}
            Some(Held::Click) => self.input(InputEvent::Click),
            Some(Held::Notice { leaves }) => {
                let now = self.ui_now();
                if self.ui.app_held(leaves, now) {
                    self.app_ui.let_go();
                    lift(&mut self.finger, &mut self.events);
                }
            }
            Some(Held::Leave) => self.leave(),
            Some(Held::Close) => self.finish(AppEnd::User),
        }
    }

    /// Takes the page about the held trackball away.
    fn unhold(&mut self) {
        self.redraw |= self.ui.app_hold_over();
    }

    /// When the trackball that is down has been held long enough for the next thing.
    fn press_due(&self) -> Option<u64> {
        let at = self.press.as_ref()?.next_ms()?;
        Some(self.when(at))
    }

    /// A time of the UI's clock. One that has passed is now.
    fn when(&self, at: u32) -> u64 {
        let left = at.wrapping_sub(self.ui_now());
        let left = if left > u32::MAX / 2 { 0 } else { left };
        self.now + u64::from(left)
    }

    /// When something is due besides the steps and what the app does.
    fn ui_due(&self) -> Option<u64> {
        let due = [self.prompt_due(), self.press_due(), self.returning];
        due.into_iter().flatten().min()
    }

    /// Lets time pass for an app in the background; less when the user comes back to it.
    fn rest_until(&mut self, at: u64) {
        let from = self.now;
        while self.back && self.now < at && !self.stop.is_set() {
            let step = self.steps.front().map_or(at, |s| s.0);
            self.pass_until(step.clamp(self.now, at));
        }
        self.rested += self.now - from;
    }

    /// Keeps what the sound driver is given.
    fn take_sound(&mut self) {
        if let Some(c) = self.api.take_sound()
            && !(self.stop.is_set() && matches!(c, SoundCmd::Play(_)))
        {
            self.sounds.push((self.now - START_MS, c));
        }
    }

    /// Moves the clock to `to`, and does all that is due until then. Ends early at the app's stop.
    fn pass_until(&mut self, to: u64) {
        while !self.stop.is_set() {
            let step = self.steps.front().map(|s| s.0).filter(|at| *at <= to);
            let next = step.unwrap_or(to);
            let due = self.ui_due().filter(|at| *at < next);
            self.now = self.now.max(due.unwrap_or(next));
            self.turn();
            if due.is_some() {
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
        self.shown();
        let sight = self.ui.app_sight();
        let held = self.press.as_mut().and_then(|p| p.held(sight, now));
        self.held(held);
        if !self.in_front() {
            self.ui.sync(&mut self.node, now);
            if self.ui.screen_on() {
                self.ui.seen_after_app(now);
            }
            self.asked();
        }
        let toast = self.ui.toast.as_ref();
        let toast = toast.map(|t| (t.title.to_string(), t.text.to_string()));
        if toast.is_some() && self.said.last() != toast.as_ref() {
            self.said.extend(toast);
        }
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
        lift(&mut self.finger, &mut self.events);
        let now = self.ui_now();
        self.ui.prompt_open(&self.name, draft, now);
        if self.ui.screen_on() {
            self.ui.prompt_seen(now);
        }
    }

    /// When the page that asks the user has something to do.
    fn prompt_due(&self) -> Option<u64> {
        Some(self.when(self.ui.prompt_deadline()?))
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
            Step::CloseKey => {
                if self.in_front() {
                    self.finish(AppEnd::User);
                }
            }
            Step::Press => {
                let (press, now) = Press::begin(self.ui.app_sight(), self.ui_now());
                self.press = Some(press);
                self.held(now);
            }
            Step::Release => {
                let (sight, now) = (self.ui.app_sight(), self.ui_now());
                let what = self.press.take().and_then(|p| p.release(sight, now));
                self.held(what);
                self.unhold();
            }
            Step::WifiOn => {
                self.node.update.get_or_insert(UpdateView::idle("0.9.2"));
                let ip = [192, 0, 2, 50];
                self.node.set_update(|v| v.wifi = WifiView::Station { ip });
                self.finish(AppEnd::Cause(EndCause::WifiOn));
            }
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
        if !self.in_front() {
            self.ui.input(ev, &mut self.node, now);
            return;
        }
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
        if self.returning.is_some() || self.ui.app_hold_shown() {
            return;
        }
        let shown = self.api.shown();
        if ev == InputEvent::Key(Key::Backspace)
            && self.picture.is_none()
            && !self.app_ui.grabs_input()
        {
            // It shows nothing. Without the background only an app that never draws ends so.
            if shown.background {
                self.leave();
            } else if !shown.fullscreen {
                self.finish(AppEnd::User);
            }
            return;
        }
        if !self.ui.app_notice_over(now) {
            return;
        }
        if self.app_ui.grabs_input() {
            match self.app_ui.input(ev, now) {
                Outcome::Used => {}
                Outcome::Close => self.finish(AppEnd::User),
                Outcome::Leave => {
                    self.leave();
                    return;
                }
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

    fn callback_start(&mut self) {
        // Two can follow each other without a wait between them.
        let ended = self.ended.take().unwrap_or(self.now);
        self.rest_until(next_start(self.began, ended, self.rested));
        self.began = self.now;
        self.rested = 0;
    }

    fn wait(&mut self, until_ms: Option<u64>) -> Wait {
        self.ended.get_or_insert(self.now);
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
                self.finish(AppEnd::Quiet);
                return Wait::Stop;
            };
            let due = [self.api.next_due(self.now), self.ui_due()];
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
        if self.back {
            self.rest_until(self.now + u64::from(SERVE_MS));
            return if self.stop.is_set() {
                Err(PresentErr::Stopped)
            } else {
                Ok(0)
            };
        }
        if let Some(at) = self.ui.app_notice_deadline() {
            self.pass_until(self.when(at));
        }
        if self.stop.is_set() {
            return Err(PresentErr::Stopped);
        }
        let covered = self.ui.prompt_active() || self.ui.app_hold_shown();
        if !self.ui.screen_on() || covered {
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
        self.rest_until(self.now + u64::from(SERVE_MS));
        let answer = loop {
            let now = self.now;
            match (self.api).serve(op, request, reply, &self.node, &mut self.app_ui, now) {
                Served::Done(a) => break a,
                Served::Again { at_ms, rest } => {
                    self.pass_until(at_ms);
                    if rest {
                        self.rested += self.now - now;
                    }
                }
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
        self.take_sound();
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
/// steps, [`STEP_MS`] apart from when it may draw. After the last one the app is closed. When an app
/// ends before that, the steps go on without it only if it may run in the background.
///
/// # Errors
///
/// Words for the user when the app does not open.
pub fn play(card: Card, steps: Vec<Step>, how: Play) -> Result<Played, String> {
    play_all(std::vec![card], steps, how)
}

/// Like [`play`] with more apps on the card. The first one is opened; the user has allowed the others,
/// and opens them from the Apps list.
///
/// # Errors
///
/// Words for the user when an app does not open.
pub fn play_all(cards: Vec<Card>, steps: Vec<Step>, how: Play) -> Result<Played, String> {
    let mut node = FakeNode::sample();
    node.shelf_on = true;
    node.shelf.serve(SERVED);
    // A receiver with a fix at the sample position; the steps `gps ...` change it.
    node.status.gps = Some(SAMPLE_GPS_FIX);
    for card in &cards {
        let folder = match card.files() {
            Ok(files) => Folder::Files(files),
            Err(why) => Folder::Broken(why),
        };
        node.shelf.put(card.id(), folder);
        if let Some(table) = load(card)? {
            let id = card.id();
            node.shelf.save_bytes(id.as_str(), table.len() as u32);
        }
    }
    let first = cards.first().cloned().ok_or("no app")?;
    for card in &cards[1..] {
        let id = card.id();
        let ok = node.shelf.package(id);
        ok.map_err(|why| std::format!("{}: {why:?}", id.as_str()))?;
        node.shelf.allow(id.as_str());
    }
    // The owner opens the app, reads the pages about it and says yes.
    let mut start = None;
    for cmd in [
        AppCmd::Open(first.id()),
        AppCmd::Allow { delete_data: false },
    ] {
        node.app_cmd(cmd).map_err(|e| std::format!("{e:?}"))?;
        if let ShelfState::Failed(_, why) = node.shelf.shelf.state() {
            return Err(std::format!("the app does not open: {why:?}"));
        }
        start = node.shelf.take_start();
    }
    let mut next = start.ok_or("the app did not start")?;
    let perms = next.1;
    let others = cards.len() > 1;

    let mut ui = crate::sim::booted(&mut node);
    // The app is opened from the Apps list.
    crate::sim::key(&mut ui, &mut node, b'a', START_MS as u32);
    let mut at = START_MS + u64::from(NOTICE_MS);
    let steps = steps.into_iter().map(|step| {
        at += STEP_MS;
        if let Step::Wait(ms) = step {
            at += ms;
        }
        (at, step)
    });
    let mut d = Device {
        now: START_MS,
        run: None,
        perms,
        back: false,
        returning: None,
        why: None,
        press: None,
        began: START_MS,
        ended: None,
        rested: 0,
        cards,
        steps: steps.collect(),
        events: VecDeque::new(),
        redraw: false,
        answer: None,
        news: false,
        finger: None,
        name: String::new(),
        ui,
        node,
        app_ui: AppUi::new("", false),
        api: AppApi::new(first.id(), perms, DataState::loaded(None), CARD),
        card: first,
        card_in: true,
        card_ms: how.card_ms,
        picture: None,
        shots: Vec::new(),
        log: LogRing::new(),
        saves: 0,
        sounds: Vec::new(),
        said: Vec::new(),
        stop: Arc::new(StopFlag::new()),
    };
    let mut before = Vec::new();
    let (end, last) = loop {
        let (package, perms) = next;
        let id = package.cfg().id;
        d.open(id, &package.cfg().name, perms)?;
        let block = usize::from(package.cfg().memory_kib) * 1024;
        let fullscreen = perms.has(Perms::FULLSCREEN);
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
        let stop = Arc::clone(&d.stop);
        let ran = run_serving(&sources, &options, &stop, d)
            .map_err(|e| std::format!("the app does not load: {e:?}"))?;
        d = ran.host;
        let last = d.close(&ran.end, ran.stopped_in.is_some());
        if !others && !d.api.shown().background || d.steps.is_empty() {
            break (ran.end, last);
        }
        match d.idle() {
            Some(start) => {
                before.push((id, ran.end));
                next = start;
            }
            None => break (ran.end, d.screen()),
        }
    };
    d.shots.push(("end".to_string(), last));
    let mut log = std::vec![0; d.log.len()];
    d.log.pop(&mut log);
    Ok(Played {
        shots: d.shots,
        perms,
        end,
        before,
        log: String::from_utf8_lossy(&log).into_owned(),
        saves: d.saves,
        sent: (d.node.on_air.iter())
            .map(|(to, text)| (chat_id(to.conv).to_string(), text.clone()))
            .collect(),
        sounds: d.sounds,
        said: d.said,
    })
}

/// What the app on `card` has saved, or words for the user.
fn load(card: &Card) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
    let saved = card.load();
    saved.map_err(|e| std::format!("the saved data: {e}"))
}

impl Device {
    /// The app `id` gets the screen, with what the owner has allowed.
    fn open(&mut self, id: AppId, name: &str, perms: Perms) -> Result<(), String> {
        let card = self.cards.iter().find(|c| c.id() == id);
        self.card = card.cloned().ok_or("no such app")?;
        self.name = name.into();
        self.perms = perms;
        self.app_ui = AppUi::new(name, perms.has(Perms::FULLSCREEN));
        // Read only now: the app before it has saved.
        self.api = AppApi::new(id, perms, DataState::loaded(load(&self.card)?), CARD);
        if !self.card_in {
            self.api.card_gone();
        }
        let shown = self.api.shown();
        self.app_ui.set_leaves(shown.background);
        self.run = Some(shown.run);
        self.back = false;
        self.returning = None;
        self.why = None;
        self.began = self.now;
        self.ended = None;
        self.rested = 0;
        self.events.clear();
        self.redraw = false;
        self.answer = None;
        self.news = false;
        self.finger = None;
        self.picture = None;
        self.stop = Arc::new(StopFlag::new());
        let now = self.ui_now();
        self.ui.app_started(name, shown, now);
        Ok(())
    }

    /// The app is over. Saves what is left, and says why. Returns the last picture.
    fn close(&mut self, end: &End, too_long: bool) -> Vec<u8> {
        if *end != End::Stopped {
            // It ended by itself.
            self.ui.prompt_drop();
        }
        let last = self.screen();
        self.api.end();
        self.ui.prompt_drop();
        // What the user has confirmed goes out all the same.
        self.node.mesh_step();
        self.save();
        debug_assert!(self.api.is_over(), "this card answers at once");
        let why = self.why.take();
        let now = self.ui_now();
        let end = match end {
            End::Error(text) => AppEnd::Error(text),
            End::NoMemory => AppEnd::Cause(EndCause::NoMemory),
            End::Finished => AppEnd::Finished,
            End::Stopped if too_long => AppEnd::Cause(EndCause::TooLong),
            End::Stopped => why.unwrap_or(AppEnd::Quiet),
        };
        let front = self.in_front();
        if let Some(run) = self.run.take() {
            self.ui.app_ended(run, end, now);
        }
        self.back = false;
        self.returning = None;
        // Only now: another app may wait for this.
        self.node.shelf.set_kept(None);
        // A trackball that closed it is let go, and nothing comes of that.
        if self.press.is_some() && matches!(self.steps.front(), Some((_, Step::Release))) {
            self.press = None;
            self.steps.pop_front();
        }
        if front && !self.ui.app_page_open() {
            last
        } else {
            render_full(&self.ui)
        }
    }

    /// Goes on without an app until the user has opened one, or the steps are over.
    fn idle(&mut self) -> Option<(Package, Perms)> {
        self.stop = Arc::new(StopFlag::new());
        loop {
            if let Some(start) = self.node.shelf.take_start() {
                return Some(start);
            }
            let at = self.steps.front()?.0;
            // One step at a time: it may be the one that opens an app.
            self.now = self.now.max(at);
            self.turn();
            if let Some((_, step)) = self.steps.pop_front() {
                self.step(step);
                self.turn();
            }
        }
    }
}
