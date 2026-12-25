//! A running app and the screen: the part of the UI task that opens an app, shows its pictures and
//! pages, answers its calls, hands it the input, and closes it.
//!
//! An app has the screen from its opening until it ends or the user leaves it, and [`turn`] does not return
//! before. Until
//! the app has shown something the UI draws a page with its name; the UI itself is covered, but goes
//! on reading the node and keeps the screen's timeout ([`em_ui::app::app_page`]). Then the user sees
//! either the app's picture, or a page that the app describes and the firmware draws under its own
//! bar ([`AppUi`]). Input goes to the app or its page only while the user sees that
//! ([`crate::pure::app_view`]).
//!
//! An app that may take the whole screen shows nothing before the notice about it was up for a moment
//! ([`Ui::app_notice_over`]).
//!
//! Every turn first asks whether the app has to be closed, and only then does something for it: at most
//! one picture is shown and one call served. So an app that shows pictures, prints or asks without
//! pause cannot put off its own end, nor hold up the other tasks for longer than one of these takes.
//!
//! # Asking to send
//!
//! An app sends nothing itself. When it asks to, it is held back from the answer to its call on
//! ([`apps::pause`]), and the UI's page asks the user ([`em_ui::app::prompt`]). That page covers all of
//! the app and has all input but the hold of the trackball. Before each input it is asked again
//! whether the app has to be closed, so nothing can be confirmed for an app that is over. When the app
//! is closed the page goes, and nothing is sent that the user has not confirmed.
//!
//! # Sound
//!
//! What an app plays goes to [`super::sound`] right after its call was served, unless the app has to be
//! closed by then. A dark screen changes nothing about it. Whoever takes the screen from an app silences
//! it first ([`quiet`], or [`leave`]).
//!
//! # In the background
//!
//! An app that the owner has allowed that goes on when the user leaves it ([`leave`]). The UI task keeps it
//! then ([`App`]) and calls [`look_after`] in every turn of its own loop, also with a dark screen: that ends
//! the app when it has to be, serves one call at most, and gives it nothing of the screen, the input or the
//! loudspeaker. When the user wants it back, [`turn`] gives it the screen again. Its calls learn of that only
//! when the page that says so is on the panel.
//!
//! There is one app at a time, wherever it is: while one is kept, [`turn`] opens no other.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;

use em_app::ui_bridge::UI_BRIDGE;
use em_appkit::cfg::{AppId, Perms};
use em_lua::gfx::Region;
use em_lua::host::Event;
use em_lua::vm::{End, LoadErr, Permissions};
use em_ui::app::app_api::DataState;
use em_ui::app::app_page::{AppEnd, EndCause, Shown};
use em_ui::app::back::LeftApp;
use em_ui::paint::{self, Cell, Paint};
use em_ui::screens::appui::{AppUi, Outcome};
use em_ui::screens::sendpage::{PromptEnd, SendDraft};
use em_ui::update_node::WithUpdate;
use em_ui::{Canvas, DirtyList, InputEvent, Key, Rect, StripPlan, Ui};
use embassy_futures::select::{Either4, select, select4};
use embassy_time::{Instant, Timer};
use esp_hal::dma::DmaTxBuf;
use log::{info, warn};

use super::app_card;
use super::app_shelf::{BUILT_IN, CardApps, Tasks};
use super::app_times::{self, What};
use super::apps::{self, Closed, OpenErr, OpenRequest, Request, Session, Why};
use super::backlight::Backlight;
use super::input::{INPUT, waits_since_ms};
use super::sound;
use super::st7789::St7789;
use super::ui_task::{Node, now_ms, sync_or_tick, update_poll};
use crate::chip::shared_spi::{STRIP_PIXELS, Window};
use crate::pure::app_back::{Around, Sight, ends};
use crate::pure::app_call::Call;
use crate::pure::app_events::{Input, is_late, plain_name};
use crate::pure::app_run::{Mail, Running, Saved};
use crate::pure::app_shelf::{StartApp, StartData};
use crate::pure::app_view::{Retry, Step, Turned, View, Widgets, uncovers};
use crate::pure::tdeck_power::is_dark_touch;

/// How often the UI task looks after a running app, at the least, ms.
const TURN_MS: u32 = 100;
/// The most output of an app that goes to the log per [`TURN_MS`], bytes.
const LOG_PER_TURN: usize = 256;
/// How long an app waits for a picture nobody sees: the screen is off.
const DARK_MS: u64 = 20;
/// How often the update flow is read while it wants to be, ms (as the UI loop does).
const UPDATE_POLL_MS: u32 = 1_000;

/// The app that was asked for, if any, as a future that opens it or brings it back, gives it the screen until
/// it is closed or the user leaves it, and returns [`After`]. Without one the strip buffer comes back at
/// once. `kept` is the app in the background, which is taken out when it comes back. Call [`look_after`]
/// right before. `light` is pending while the panel is awake but does not show its memory; the UI then has
/// to light it, before and after an app.
///
/// The future is about 5 KiB, and in the UI task it would take that much internal memory for good. It
/// is on the heap, whose first region is the PSRAM, and only while there is an app. No DMA reaches it:
/// the panel's commands and pixels go through internal buffers.
pub fn turn<'a>(
    kept: &mut Option<Box<App>>,
    lcd: &'a mut St7789,
    ui: &'a mut Ui,
    node: &'a mut Node,
    strips: DmaTxBuf,
    backlight: &'a mut Backlight,
    light: &'a mut Retry,
) -> Result<Pin<Box<impl Future<Output = After> + use<'a>>>, DmaTxBuf> {
    let start = if kept.is_some() {
        take_back(kept, ui, node).map(Start::Again)
    } else {
        take_app(node).map(|app| Start::New(Box::new(app)))
    };
    match start {
        Some(start) => Ok(Box::pin(run(
            start, lcd, ui, node, strips, backlight, light,
        ))),
        None => Err(strips),
    }
}

/// What comes back from an app that had the screen: the strip buffer, what came of it, and the app if the
/// user has left it.
type After = (DmaTxBuf, Turned, Option<Box<App>>);

/// An app that gets the screen.
enum Start {
    /// It is to open.
    New(Box<Opening>),
    /// It was in the background. The UI knows that it is back.
    Again(Box<App>),
}

/// The app in the background, if the user wants it back and that can be now.
fn take_back(kept: &mut Option<Box<App>>, ui: &mut Ui, node: &mut Node) -> Option<Box<App>> {
    if apps::take_open().is_some() {
        warn!("apps: one app at a time; the request is dropped");
    }
    let app = kept.as_ref()?;
    // One that is to end is ended in the next turn.
    if !node.port.apps.back().take_show() || app.session.over().is_some() || pairing() {
        return None;
    }
    if !ui.app_may_open() {
        ui.app_put_off(now_ms());
        return None;
    }
    if !ui.app_returned(app.shown.run, now_ms()) {
        return None;
    }
    node.port.apps.back().clear();
    let mut app = kept.take()?;
    app.pages.ui.returned(now_ms());
    apps::see(ui.app_sight());
    info!("apps: the app has the screen again");
    Some(app)
}

/// See [`turn`].
async fn run(
    start: Start,
    lcd: &mut St7789,
    ui: &mut Ui,
    node: &mut Node,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
    light: &mut Retry,
) -> After {
    let mut app = match start {
        Start::Again(app) => *app,
        Start::New(app) => match open(*app, ui, node).await {
            Some(app) => app,
            None => return (strips, Turned::NotOpened, None),
        },
    };
    let gone;
    (strips, gone) = screen(&mut app, lcd, ui, node, strips, backlight, light).await;
    let (turned, kept) = match gone {
        Gone::Left => (Turned::Left, Some(Box::new(app))),
        Gone::Over(why) => {
            end(app, why, true, ui, node).await;
            (Turned::Closed, None)
        }
    };
    sync_or_tick(ui, node, &UI_BRIDGE, now_ms());
    if kept.is_some() {
        // The change that was read just now may be the last one for long.
        tell_news(node);
    }
    // One that came while this app had the screen must not open now, unexpectedly.
    if apps::take_open().is_some() {
        warn!("apps: one app at a time; the request is dropped");
    }
    (strips, turned, kept)
}

/// Opens an app. `None`: it did not open, and the user knows.
async fn open(app: Opening, ui: &mut Ui, node: &mut Node) -> Option<App> {
    let label = app.request.label;
    let name = shown_name(&app.request.name);
    // The PIN of a pairing is looked up in the settings.
    if !ui.app_may_open() || pairing() {
        info!("apps: \"{label}\" did not open: the user is at something else");
        node.port.apps.not_begun();
        ui.app_put_off(now_ms());
        return None;
    }
    let shown = app.run.shown();
    #[cfg(feature = "lua-bench")]
    let from_card = app.request.from_card;
    let session = match Session::open(app.request).await {
        Ok(session) => session,
        Err(e) => {
            info!("apps: \"{label}\" did not open: {e:?}");
            node.port.apps.not_begun();
            ui.app_not_opened(&name, refusal(e), now_ms());
            return None;
        }
    };
    info!("apps: \"{label}\" opened");
    node.port.apps.began(app.run);
    sound::new_session();
    #[cfg(feature = "lua-bench")]
    app_times::reset();
    ui.app_started(&name, shown, now_ms());
    if app.older_data {
        ui.app_data_damaged(now_ms());
    }
    apps::see(ui.app_sight());
    let mut pages = Pages::new(&name, shown.fullscreen);
    pages.ui.set_leaves(shown.background);
    Some(App {
        session,
        pages,
        name,
        shown,
        call: None,
        input: Input::default(),
        behind: false,
        #[cfg(feature = "lua-bench")]
        from_card,
    })
}

/// Ends an app, in front or in the background, and tells the user why.
async fn end(app: App, why: Why, front: bool, ui: &mut Ui, node: &mut Node) {
    let run = app.shown.run;
    // It cannot be brought back any more, but is still there until all of it is gone.
    node.port.apps.back().closing();
    // Before anything waits: the app does nothing more, the last changes are saved, no call is answered
    // any more, what it still wanted to play is dropped, and nothing can be confirmed for it.
    app.session.stop();
    node.port.apps.ended();
    if front {
        ui.prompt_drop();
        // In the background it plays nothing, and what sounds is the device's.
        quiet().await;
    }
    let closed = app.session.close(why).await;
    #[cfg(feature = "lua-bench")]
    super::app_bench::note(&closed, app.from_card);
    if front && apps::take_keyed() {
        // The user's doing, as the press of the trackball is: it lights a dark screen, and nothing more.
        super::note_input();
        ui.app_input(node, now_ms());
    }
    ui.app_ended(run, end_page(why, &closed), now_ms());
    apps::see(ui.app_sight());
    // Now another one may load its data, once this one's is saved.
    node.port.apps.back().clear();
    node.port.apps.poll();
}

// --- in the background ------------------------------------------------------------------------------------

/// The rest of the device, for the app that the user leaves.
struct Leaving<'a> {
    app: &'a mut App,
    /// `None` after a factory reset.
    run: Option<&'a mut Running>,
    /// It has to be closed.
    closes: bool,
}

impl LeftApp for Leaving<'_> {
    fn stays(&self) -> bool {
        self.closes || self.app.pages.draft.is_some() || apps::paused()
    }

    fn to_background(&mut self) -> bool {
        let goes = self.run.as_mut().is_some_and(|r| r.set_background(true));
        if goes {
            apps::set_back(true);
            self.app.behind = true;
        }
        goes
    }

    fn silence(&mut self) {
        // What it asked for last is replaced by the end of what it plays.
        if let Some(c) = self.run.as_mut().and_then(|r| r.take_sound(true)) {
            sound::command(c);
        }
    }

    fn drop_input(&mut self) {
        discard_input();
        apps::leave(self.app.input.cancel());
    }

    fn pages(&mut self) -> &mut AppUi {
        &mut self.app.pages.ui
    }
}

/// The user leaves the app, if it does not have to be closed and may go on. Whether it is so. Nothing waits
/// here: no other task sees anything half done.
fn leave(app: &mut App, ui: &mut Ui, node: &mut Node) -> bool {
    let closes = must_close(&app.session, ui).is_some();
    let run = node.port.apps.running();
    let mut leaving = Leaving { app, run, closes };
    if !ui.app_leave(&mut leaving, now_ms()) {
        // It may have been covered.
        apps::send(Event::Redraw);
        return false;
    }
    app.pages.leave();
    node.port.apps.back().left(app.shown.run);
    apps::see(ui.app_sight());
    info!("apps: the app goes on in the background");
    true
}

/// Does what there is to do for the app in the background, at most one call. When it has to end, the future
/// that does that. Call it in every turn of the UI, and at least once a second.
///
/// The future is on the heap for the reason that [`turn`] gives.
pub fn look_after<'a>(
    kept: &mut Option<Box<App>>,
    ui: &'a mut Ui,
    node: &'a mut Node,
) -> Option<Pin<Box<impl Future<Output = ()> + use<'a>>>> {
    let why = must_end(kept.as_deref()?, ui, node);
    if let Some(why) = why {
        let app = *kept.take()?;
        return Some(Box::pin(end(app, why, false, ui, node)));
    }
    let app = kept.as_deref_mut()?;
    node.port.apps.poll();
    // One from before the user has left it.
    if let Some(request) = apps::take_request() {
        apps::answer(&request, Some(0));
    }
    serve(app, ui, node);
    pass_events(&mut app.pages);
    app.session.drain(LOG_PER_TURN);
    None
}

/// Why the app in the background has to end now, if it has to.
fn must_end(app: &App, ui: &Ui, node: &mut Node) -> Option<Why> {
    let over = app.session.over();
    if over == Some(Why::Ended) {
        return over;
    }
    let apps = &mut node.port.apps;
    // After a factory reset nothing is said.
    let allowed = CardApps::may_stay(app.shown.run.id);
    let around = Around {
        user: allowed && (over == Some(Why::Held) || apps.back().wants_close()),
        wifi: over == Some(Why::Wifi),
        update: ui.fw_sheet_open(),
        not_allowed: !allowed,
        replaced: apps.wants_room(),
    };
    match ends(around) {
        Some(AppEnd::User) => Some(Why::Held),
        Some(AppEnd::Cause(EndCause::WifiOn)) => Some(Why::Wifi),
        Some(AppEnd::Cause(_)) => Some(Why::Ui),
        Some(_) => Some(Why::Replaced),
        None if pairing() => Some(Why::Pairing),
        None => over,
    }
}

/// Ends what the app plays, within about 50 ms.
async fn quiet() {
    // Without silence it goes on all the same. After a lost buffer the answer is `false` for good, though
    // nothing plays; else the tone has its own end, and nothing of the app is in the driver.
    let _ = sound::silence().await;
}

/// The app's name on the firmware's pages. In an image that cannot transmit it says that too, so that
/// nobody takes a message for sent there.
fn shown_name(name: &str) -> heapless::String<32> {
    if em_radio::TX_LOCKED {
        let mut out = heapless::String::new();
        // What does not fit is cut off.
        let _ = out.push_str("TX off - ");
        for c in plain_name::<32>(name).chars() {
            let _ = out.push(c);
        }
        out
    } else {
        plain_name(name)
    }
}

/// An app that is to open.
struct Opening {
    request: OpenRequest,
    run: Running,
    /// Some of its saved data was damaged, and it goes on from an older copy.
    older_data: bool,
}

/// The app that is to open, if any: one from the card, or one that was asked for with [`apps::open`].
fn take_app(node: &mut Node) -> Option<Opening> {
    if let Some(app) = node.port.apps.take_start() {
        return Some(from_card(app));
    }
    // Not over the last app's saving, as with one from the card.
    if node.port.apps.running().is_some() {
        return None;
    }
    let request = apps::take_open()?;
    let perms = if request.permissions.fullscreen {
        // Not the position: the bench image logs what its apps print, and a built-in app that
        // read the position could print it.
        BUILT_IN
    } else {
        Perms::NONE
    };
    Some(Opening {
        // It has no folder on the card, and nothing saved.
        run: Running::new(AppId::new(b"BUILT-IN")?, perms, None, app_card::losses()),
        request,
        older_data: false,
    })
}

fn from_card(app: StartApp) -> Opening {
    let StartApp {
        package,
        perms,
        data,
        store,
    } = app;
    let cfg = package.cfg();
    let (data, older_data) = match data {
        StartData::Table { data, older } => (DataState::loaded(data.map(|d| d.0)), older),
        StartData::Damaged => (DataState::Damaged, false),
    };
    let saved = Some(Saved { data, store });
    let run = Running::new(cfg.id, perms, saved, app_card::losses());
    let request = OpenRequest {
        // An app's name is shorter than that.
        name: heapless::String::try_from(cfg.name.as_str()).unwrap_or_default(),
        label: "an app from the card",
        from_card: true,
        block_kib: cfg.memory_kib,
        permissions: Permissions {
            fullscreen: perms.has(Perms::FULLSCREEN),
        },
        files: package.into_sources(),
    };
    Opening {
        request,
        run,
        older_data,
    }
}

/// A phone is being paired: the user may need the PIN from the settings.
fn pairing() -> bool {
    crate::BLE.pairing_active(now_ms())
}

/// What the user reads about an app that did not open.
fn refusal(e: OpenErr) -> &'static str {
    match e {
        OpenErr::WifiOn => "Apps cannot run while the WiFi is on. Turn the WiFi off first.",
        OpenErr::NoMemory => {
            "There is not enough free memory now. Restart the T-Deck and try again."
        }
        OpenErr::Load(LoadErr::NoMain) => "It has no main.lua.",
        OpenErr::Load(LoadErr::TooBig) => "It is too big.",
        OpenErr::Load(LoadErr::BadName) => "One of its files has a name that cannot be used.",
    }
}

/// What the user reads about an app that is closed.
fn end_page(why: Why, closed: &Closed) -> AppEnd<'_> {
    AppEnd::Cause(match (why, &closed.end) {
        (Why::Ended, Some(End::Error(text))) => return AppEnd::Error(text),
        (Why::Ended, Some(End::NoMemory)) => EndCause::NoMemory,
        (Why::TimeLimit, _) => EndCause::TooLong,
        (Why::Wifi, _) => EndCause::WifiOn,
        (Why::Ui, _) => EndCause::NeededScreen,
        (Why::Pairing, _) => EndCause::Pairing,
        (Why::Held, _) => return AppEnd::User,
        (Why::Replaced, _) => return AppEnd::Quiet,
        (Why::Ended, _) => return AppEnd::Finished,
    })
}

/// The app that runs, in front or in the background. It ends only with [`end`]: lost otherwise, its memory
/// would be lost too.
pub struct App {
    session: Session,
    pages: Pages,
    /// Its name on the firmware's pages.
    name: heapless::String<32>,
    /// Which run it is, and what the owner has allowed it.
    shown: Shown,
    /// The call that is open.
    call: Option<Call>,
    /// The finger that it sees on the screen.
    input: Input,
    /// Its calls take it for being in the background: from leaving it until it is back and the page that says
    /// so is on the panel.
    behind: bool,
    #[cfg(feature = "lua-bench")]
    from_card: bool,
}

impl core::fmt::Debug for App {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("App")
            .field("behind", &self.behind)
            .finish_non_exhaustive()
    }
}

/// Why an app does not have the screen any more.
enum Gone {
    /// The user has left it.
    Left,
    /// It has to be closed.
    Over(Why),
}

/// The app's page and dialog, and what of them is painted.
struct Pages {
    ui: AppUi,
    /// They may be shown: the notice about a full-screen app is over.
    open: bool,
    /// `open` has changed since they were painted.
    opened: bool,
    /// What was painted.
    cells: Vec<Cell>,
    /// The message the user is to be asked about, until the page for that opens.
    draft: Option<SendDraft>,
    /// That page is up, or the one about the held trackball: nothing of the app is shown.
    covered: bool,
}

impl Pages {
    fn new(name: &str, fullscreen: bool) -> Self {
        Self {
            ui: AppUi::new(name, fullscreen),
            open: false,
            opened: false,
            cells: Vec::new(),
            draft: None,
            covered: false,
        }
    }

    /// The user has left the app: nothing of it is painted.
    fn leave(&mut self) {
        self.open = false;
        self.covered = false;
        self.cells = Vec::new();
    }

    /// Whether something may look different than when this was last asked.
    fn take_redraw(&mut self) -> bool {
        self.ui.take_redraw() | core::mem::take(&mut self.opened)
    }

    /// What of it is to be on the screen.
    fn widgets(&self) -> Widgets {
        if !self.open || self.covered {
            Widgets::None
        } else if self.ui.has_page() {
            Widgets::Page
        } else if self.ui.has_dialog() {
            Widgets::Dialog
        } else {
            Widgets::None
        }
    }

    /// Paints it, over whatever is there.
    fn paint(&self, p: &mut Paint<'_, '_>) {
        if self.open && !self.covered {
            self.ui.paint(p);
        }
    }

    /// The cells it consists of now, and those before.
    fn renew(&mut self) -> Vec<Cell> {
        let mut new = Vec::with_capacity(self.cells.len() + 4);
        self.paint(&mut Paint::Collect(&mut new));
        core::mem::replace(&mut self.cells, new)
    }
}

/// Gives the app the screen until it has to be closed or the user leaves it. Returns the strip buffer and
/// which it is.
async fn screen(
    app: &mut App,
    lcd: &mut St7789,
    ui: &mut Ui,
    node: &mut Node,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
    light: &mut Retry,
) -> (DmaTxBuf, Gone) {
    // Meant for what was on the screen before.
    discard_input();
    let mut view = View::new(ui.screen_on() && !lcd.is_asleep() && !light.pending());
    let mut leaves = false;
    let (mut drained, mut polled) = (now_ms(), now_ms());
    loop {
        apps::see(sight(ui, &view));
        // Before anything is done for the app. To close it comes before to leave it.
        let gone = if let Some(why) = must_close(&app.session, ui) {
            Some(Gone::Over(why))
        } else {
            leaves |= apps::ball(|b| b.take_leave(app.shown.run));
            (core::mem::take(&mut leaves) && leave(app, ui, node)).then_some(Gone::Left)
        };
        if let Some(gone) = gone {
            // An unlit panel is lit when the UI is on it.
            *light = if view.is_lit() || lcd.is_asleep() {
                Retry::default()
            } else {
                Retry::at_once(now_ms())
            };
            return (strips, gone);
        }
        ball_held(app, ui);
        // The answers of the card, and what is to be saved.
        node.port.apps.poll();
        if !app.pages.open && !app.behind && ui.app_notice_over(now_ms()) {
            app.pages.open = true;
            app.pages.opened = true;
        }

        // One picture or one call. An app waits in one of them, so there is never both.
        if let Some(request) = app.pages.open.then(apps::take_request).flatten() {
            strips = present(app, &mut view, lcd, strips, &request).await;
        } else {
            serve(app, ui, node);
        }
        ask_user(&app.name, &mut app.pages, &mut view, ui, node);
        let App { pages, input, .. } = &mut *app;
        if (pages.ui.grabs_input() || apps::paused())
            && let Some(lift) = input.cancel()
        {
            // The finger is the page's from now on.
            apps::send(lift);
        }
        view.set_widgets(pages.widgets());

        strips = follow(&mut view, input, lcd, ui, pages, strips, backlight).await;
        strips = refresh(&mut view, lcd, ui, pages, strips).await;
        // What the trackball does goes by what is on the panel now.
        apps::see(sight(ui, &view));
        if app.behind && view.firmware() {
            in_front(app, node);
        }
        if view.begins() {
            // Typed while the picture or page was on its way, before the user could see it.
            discard_input();
        }
        if view.question() && ui.prompt_unseen() {
            // From now on the time runs after which input counts.
            ui.prompt_seen(now_ms());
        }
        if view.is_lit() {
            backlight.set_pct(UI_BRIDGE.backlight_pct());
        }
        let now = now_ms();
        if now.wrapping_sub(drained) >= TURN_MS {
            drained = now;
            app.session.drain(LOG_PER_TURN);
        }
        // What is asked for, and the card's answers, wake this at once.
        match select4(
            INPUT.receive(),
            UI_BRIDGE.changed(),
            select(apps::wake(), super::app_shelf::wake()),
            Timer::after_millis(wait_ms(ui, node)),
        )
        .await
        {
            Either4::First(ev) => leaves = take_input(app, &view, ui, node, ev),
            Either4::Second(()) => {
                sync_or_tick(ui, node, &UI_BRIDGE, now_ms());
                tell_news(node);
            }
            Either4::Third(_) | Either4::Fourth(()) => {}
        }
        // What comes after the key that leaves the app is not for it.
        while !leaves && let Ok(ev) = INPUT.try_receive() {
            leaves = take_input(app, &view, ui, node, ev);
        }
        pass_events(&mut app.pages);
        let now = now_ms();
        if update_poll(ui, node) && now.wrapping_sub(polled) >= UPDATE_POLL_MS {
            polled = now;
            sync_or_tick(ui, node, &UI_BRIDGE, now);
        } else if ui
            .next_deadline()
            .is_some_and(|d| d.wrapping_sub(now) as i32 <= 0)
        {
            ui.tick(node, now);
        }
    }
}

/// What the user has before them. The page about the held trackball counts once it can be read.
fn sight(ui: &Ui, view: &View) -> Sight {
    let s = ui.app_sight();
    Sight {
        told: s.told && view.question(),
        ..s
    }
}

/// Has the page about the held trackball come and go.
fn ball_held(app: &mut App, ui: &mut Ui) {
    if let Some(leaves) = apps::ball(|b| b.take_page(app.shown.run))
        && ui.app_held(leaves, now_ms())
    {
        // The finger is not the app's any more.
        app.pages.ui.let_go();
        if let Some(lift) = app.input.cancel() {
            apps::send(lift);
        }
    }
    if !apps::ball(|b| b.is_held()) && ui.app_hold_over() {
        apps::send(Event::Redraw);
    }
}

/// The page that says that the app is back is on the panel: from now on it is in front.
fn in_front(app: &mut App, node: &mut Node) {
    if node
        .port
        .apps
        .running()
        .is_some_and(|r| r.set_background(false))
    {
        app.behind = false;
        apps::set_back(false);
        apps::send(Event::Redraw);
    }
}

/// Hands the app what the user did on its page or dialog. That is not dropped: it waits there while the
/// app's queue is full.
fn pass_events(pages: &mut Pages) {
    while apps::has_room()
        && let Some(e) = pages.ui.take_event()
    {
        apps::send(Event::Ui {
            page: e.page,
            item: e.item,
            arg: e.arg,
        });
    }
}

/// Why the app has to be closed now, if it has to.
fn must_close(app: &Session, ui: &Ui) -> Option<Why> {
    app.over()
        .or_else(|| ui.app_must_yield().then_some(Why::Ui))
        .or_else(|| pairing().then_some(Why::Pairing))
}

/// Opens the page about a message the app wants to send, moves it on, and lets the app go on when it
/// has ended.
fn ask_user(name: &str, pages: &mut Pages, view: &mut View, ui: &mut Ui, node: &mut Node) {
    let now = Instant::now().as_millis();
    // The clock of the UI, which wraps.
    let ui_now = now as u32;
    // Not over the notice about a full-screen app, which the user has to see.
    if pages.open
        && let Some(draft) = pages.draft.take()
    {
        info!("apps: the user is asked about a message of the app");
        ui.prompt_open(name, draft, ui_now);
        // Meant for what was on the screen before.
        discard_input();
    }
    if let Some(end) = ui.prompt_poll(node, ui_now) {
        info!("apps: the question about the message has ended: {end:?}");
        // After a factory reset there is nobody to tell; the app is closed in the next turn.
        let code = node
            .port
            .apps
            .running()
            .and_then(|run| run.prompt_ended(end, now));
        if let Some(code) = code {
            apps::send(Event::Redraw);
            apps::send(Event::Answer { code });
        }
        apps::pause(false);
    }
    pages.covered = ui.prompt_active() || ui.app_hold_shown();
    view.ask(pages.covered, ui_now);
}

/// Tells the app when there are new messages, if it wants to know.
pub fn tell_news(node: &mut Node) {
    let WithUpdate { node, port } = node;
    if port.apps.running().is_some_and(|run| run.news(node)) {
        apps::send(Event::News);
    }
}

/// How long to wait for something to happen, ms.
fn wait_ms(ui: &Ui, node: &Node) -> u64 {
    let now = now_ms();
    let question = ui.prompt_deadline().map(|at| {
        let left = at.wrapping_sub(now);
        // One that has passed is due now.
        if left > u32::MAX / 2 { 0 } else { left }
    });
    [node.port.apps.wait_ms(), question]
        .into_iter()
        .flatten()
        .fold(TURN_MS, u32::min)
        .into()
}

/// Shows a picture that the app has asked for, if anybody would see it, and answers.
async fn present(
    app: &mut App,
    view: &mut View,
    lcd: &mut St7789,
    mut strips: DmaTxBuf,
    request: &Request,
) -> DmaTxBuf {
    let App {
        session: app,
        pages,
        ..
    } = app;
    if !app.may_draw {
        // The runtime asks for nothing then. This does not rely on it.
        apps::answer(request, None);
    } else if view.dark() || apps::paused() || pages.covered {
        // Nobody sees it: the user is asked something, or reads what the held trackball does.
        Timer::after_millis(DARK_MS).await;
        apps::answer(request, Some(0));
    } else {
        let full = request.full || view.needs_full();
        let sent;
        (strips, sent) = show(app, lcd, strips, request, full).await;
        view.sent(sent, full, now_ms());
        if sent {
            pages.ui.clear();
            pages.cells.clear();
        } else if pages.ui.grabs_input() {
            // A part of it may lie over the page.
            view.spoiled(now_ms());
        }
    }
    strips
}

/// Goes on with the call that is open, or takes the next one.
fn serve(app: &mut App, ui: &Ui, node: &mut Node) {
    let App {
        session: app,
        pages,
        call: open,
        behind,
        ..
    } = app;
    let WithUpdate { node, port } = node;
    // After a factory reset nobody answers; the app is closed in the next turn.
    let Some(run) = port.apps.running() else {
        return;
    };
    if open.is_none() {
        *open = apps::take_call();
        if open.is_some() {
            run.called();
        }
    }
    let began = Instant::now();
    let now = began.as_millis();
    let Some(call) = open.as_ref().filter(|_| run.due(now)) else {
        return;
    };
    let (request, reply) = app.mailbox(call);
    let mail = Mail {
        op: call.op,
        request,
        reply,
    };
    let reply = run.serve(mail, node, &mut pages.ui, &mut Tasks, now);
    app_times::note(What::Call, began);
    if reply.is_some()
        && let Some(draft) = run.take_prompt()
    {
        if *behind {
            // The calls refuse this before. The user is not there to be asked.
            if let Some(code) = run.prompt_ended(PromptEnd::Changed, now) {
                apps::send(Event::Answer { code });
            }
        } else {
            // Before the app hears of it, so that nothing gets to it until the user has answered.
            apps::pause(true);
            pages.ui.let_go();
            pages.draft = Some(draft);
        }
    }
    // It may have to be closed only since this turn began. In the background nothing of it gets there.
    if !*behind && let Some(c) = run.take_sound(must_close(app, ui).is_some()) {
        sound::command(c);
    }
    if let Some(reply) = reply
        && let Some(call) = open.take()
    {
        apps::answer_call(call, reply);
    }
}

/// Does what the panel needs now. Returns the strip buffer.
async fn follow(
    view: &mut View,
    input: &mut Input,
    lcd: &mut St7789,
    ui: &mut Ui,
    pages: &mut Pages,
    mut strips: DmaTxBuf,
    backlight: &mut Backlight,
) -> DmaTxBuf {
    while let Some(step) = view.follow(ui.screen_on(), now_ms()) {
        match step {
            Step::Sleep => {
                if let Some(lift) = input.cancel() {
                    apps::send(lift);
                }
                super::set_screen_on(false);
                backlight.off();
                if let Err(e) = lcd.sleep().await {
                    warn!("apps: the panel did not go to sleep: {e:?}");
                }
                info!("apps: the screen is dark");
            }
            Step::Wake => {
                let woke = lcd.wake().await;
                view.woke(woke.is_ok(), now_ms());
                match woke {
                    Ok(()) => {
                        apps::send(Event::Redraw);
                        super::set_screen_on(true);
                    }
                    Err(e) => warn!("apps: the panel did not leave its sleep: {e:?}"),
                }
            }
            Step::Page => {
                // All of both is painted, so no change is left over.
                let _ = ui.take_dirty();
                let _ = pages.take_redraw();
                pages.renew();
                let failed;
                (strips, failed) = paint_page(lcd, ui, pages, strips, &DirtyList::full()).await;
                view.painted(true, failed == 0, now_ms());
            }
            Step::Light => {
                let lit = lcd.display_on().await;
                view.lit(lit.is_ok(), now_ms());
                match lit {
                    Ok(()) if view.page() => info!("apps: the screen is lit with the app's page"),
                    Ok(()) => info!("apps: the screen is lit with the app's picture"),
                    Err(e) => warn!("apps: the panel did not turn on: {e:?}"),
                }
            }
            Step::Ask => apps::send(Event::Redraw),
        }
    }
    strips
}

/// Paints what has changed of the firmware's page (the battery and the clock in the bar, too) and of the
/// app's page or dialog on it. Of the app's picture nothing: a dialog alone is painted over it.
async fn refresh(
    view: &mut View,
    lcd: &mut St7789,
    ui: &mut Ui,
    pages: &mut Pages,
    strips: DmaTxBuf,
) -> DmaTxBuf {
    // Under a picture or in the dark nothing of the UI is painted. Its page is painted whole, when it
    // comes.
    let mut dirty = ui.take_dirty();
    if !view.page() {
        dirty.clear();
    }
    if (view.page() || pages.widgets() == Widgets::Dialog)
        && !view.dark()
        && (pages.take_redraw() || !dirty.is_empty())
    {
        let old = pages.renew();
        if !view.page() && uncovers(&old, &pages.cells) {
            // What was under it is the app's, and not to be had now.
            view.spoiled(now_ms());
            apps::nudge();
            return strips;
        }
        paint::diff(&old, &pages.cells, &mut dirty);
    }
    if dirty.is_empty() {
        return strips;
    }
    let (strips, failed) = paint_page(lcd, ui, pages, strips, &dirty).await;
    if view.page() {
        view.painted(false, failed == 0, now_ms());
    } else if failed > 0 {
        view.spoiled(now_ms());
    }
    strips
}

/// Draws the rectangles of `dirty`, strip by strip: the firmware's page, and the app's page or dialog on
/// it. Returns the buffer and the number of strips that failed to send.
async fn paint_page(
    lcd: &mut St7789,
    ui: &Ui,
    pages: &Pages,
    mut strips: DmaTxBuf,
    dirty: &DirtyList,
) -> (DmaTxBuf, u32) {
    let began = Instant::now();
    let mut failed = 0;
    for r in StripPlan::new(dirty, STRIP_PIXELS) {
        draw(ui, pages, r, &mut strips);
        let window = Window {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        };
        let (buf, result) = lcd.write_window(window, strips).await;
        strips = buf;
        failed += u32::from(result.is_err());
        // The bus is free here: let the other tasks run between strips.
        embassy_futures::yield_now().await;
    }
    app_times::note(What::Page, began);
    (strips, failed)
}

/// Renders a strip of the page.
fn draw(ui: &Ui, pages: &Pages, r: Rect, buf: &mut DmaTxBuf) {
    let len = r.area() as usize * 2;
    if let Some(bytes) = buf.as_mut_slice().get_mut(..len) {
        let mut canvas = Canvas::new(r, bytes);
        ui.draw(&mut canvas);
        pages.paint(&mut Paint::Draw(&mut canvas));
    }
}

/// Drops what is queued.
pub(super) fn discard_input() {
    #[cfg(feature = "lua-bench")]
    super::app_bench::dropped(core::iter::from_fn(|| INPUT.try_receive().ok()));
    #[cfg(not(feature = "lua-bench"))]
    INPUT.clear();
}

/// Hands an input to the app, or to its page or dialog, if the user sees that. In every case it counts
/// as the user's doing for the screen's timeout, and wakes a dark screen. While the user is asked about a
/// message, all of it is for that. Returns whether the user leaves the app with it.
#[must_use = "the user may leave the app"]
fn take_input(app: &mut App, view: &View, ui: &mut Ui, node: &mut Node, ev: InputEvent) -> bool {
    let App {
        session: app,
        pages,
        shown,
        input,
        ..
    } = app;
    if is_dark_touch(&ev, ui.screen_on()) {
        // From before the screen went dark.
        return false;
    }
    super::note_input();
    if ui.prompt_active() {
        let now = now_ms();
        let late = is_late(now, waits_since_ms());
        #[cfg(feature = "lua-bench")]
        super::app_bench::to_ui(&ev);
        if must_close(app, ui).is_some() {
            // Nothing is confirmed for an app that is over.
        } else if ui.screen_on() && (late || !view.question()) {
            // It waited, or the user does not see the page as it is now.
            ui.prompt_ignore(now);
        } else {
            // On a dark screen it only wakes that.
            ui.prompt_input(ev, node, now);
        }
        return false;
    }
    let now = now_ms();
    let lit = ui.app_input(node, now);
    let bksp = ev == InputEvent::Key(Key::Backspace);
    if bksp && lit && view.bksp_closes(now) {
        // It shows nothing, as one that only waits for messages, or has not drawn yet.
        if shown.background {
            return true;
        }
        if !app.may_draw {
            apps::hold();
        }
    }
    let mine = lit && view.takes(bksp, now) && pages.open;
    #[cfg(feature = "lua-bench")]
    if mine {
        super::app_bench::to_app(&ev);
    } else {
        super::app_bench::dropped([ev]);
    }
    let on_page = pages.ui.grabs_input();
    let mut leaves = false;
    if mine && on_page {
        match pages.ui.input(ev, now_ms()) {
            Outcome::Used => {}
            // As when the trackball is held.
            Outcome::Close => apps::hold(),
            Outcome::Leave => leaves = true,
        }
    }
    if let Some(ev) = input.event(ev, mine && !on_page) {
        apps::send(ev);
    }
    leaves
}

/// Sends the picture, or the regions that the app says have changed, strip by strip, and answers.
/// Whether all of it was sent.
async fn show(
    app: &Session,
    lcd: &mut St7789,
    mut strips: DmaTxBuf,
    request: &Request,
    full: bool,
) -> (DmaTxBuf, bool) {
    let regions = if full {
        core::slice::from_ref(&Region::FULL)
    } else {
        request.changed.rects()
    };
    let mut sent = Some(0);
    for r in regions.iter().flat_map(|r| r.strips(STRIP_PIXELS)) {
        let len = r.area() as usize * 2;
        if let Some(out) = strips.as_mut_slice().get_mut(..len) {
            r.read(app.picture(request), out);
        }
        let window = Window {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        };
        let (buf, result) = lcd.write_window(window, strips).await;
        strips = buf;
        sent = match result {
            Ok(()) => sent.map(|n| n + r.area()),
            Err(_) => None,
        };
        // The bus is free here: let the other tasks run between strips.
        embassy_futures::yield_now().await;
    }
    apps::answer(request, sent);
    (strips, sent.is_some())
}
